use std::process::Stdio;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// Environment variable set on every agent process a hook spawns, holding the
/// hook's name. `void send` / `reply` / `forward` read it to refuse sending
/// from hook agents unless `[hooks] allow_send = true` (prompt-injection guard).
pub const HOOK_ENV_VAR: &str = "VOID_HOOK";

#[derive(Debug, Clone)]
pub struct HookExecResult {
    pub input_prompt: String,
    pub raw_output: String,
    pub result_summary: String,
    pub success: bool,
    pub error: Option<String>,
}

/// Runtime configuration for a single hook execution.
#[derive(Debug, Clone, Default)]
pub struct HookExecOptions {
    /// Extra CLI arguments forwarded verbatim to the agent process, appended
    /// after the framework-managed flags (`-p`, `--verbose`, `--output-format`,
    /// `--max-turns`). The prompt itself is written to the agent's stdin. Each entry becomes a single argv slot (no shell
    /// splitting). Use this to pass agent-specific flags — `void` does not
    /// interpret the contents.
    pub extra_args: Vec<String>,
    /// Hook name exported to the agent as [`HOOK_ENV_VAR`]. Empty falls back
    /// to `"1"` so the marker is always present.
    pub hook_name: String,
    /// Wall-clock limit for the agent process. `None` waits forever. On
    /// expiry the agent (and every process it started) is killed and the run
    /// is reported as failed.
    pub timeout: Option<Duration>,
}

/// How long to wait for the agent's output pipes to close after it exited
/// or was killed (a grandchild may still hold them open).
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Run a hook's agent synchronously (for `void hook test`).
///
/// Must be called from inside a multi-threaded tokio runtime or from a plain
/// thread; it never times out unless `opts.timeout` is set.
pub fn execute_hook_public(
    agent: &str,
    prompt: &str,
    max_turns: usize,
    opts: &HookExecOptions,
) -> anyhow::Result<HookExecResult> {
    let cancel = CancellationToken::new();
    let fut = execute_hook(agent, prompt, max_turns, opts, &cancel);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fut),
    }
}

/// Spawn the agent, wait for it with `opts.timeout` and `cancel`, and parse
/// its stream-json output.
///
/// The agent runs in its own process group (Unix) so a timeout or a
/// cancellation kills the agent together with the tools it started.
pub(crate) async fn execute_hook(
    agent: &str,
    prompt: &str,
    max_turns: usize,
    opts: &HookExecOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<HookExecResult> {
    // Hook files can be edited by hand: re-check the agent before spawning it.
    super::model::validate_agent(agent)
        .map_err(|e| anyhow::anyhow!("refusing to run hook: {e}"))?;

    let mut cmd = tokio::process::Command::new(agent);
    // The prompt goes on stdin, not in argv: argv is readable by every local
    // user (`ps`) and a single argument is capped at 128 KiB on Linux.
    cmd.arg("-p");
    cmd.args(["--verbose"]);
    cmd.args(["--output-format", "stream-json"]);
    cmd.args(["--max-turns", &max_turns.to_string()]);

    if !opts.extra_args.is_empty() {
        cmd.args(&opts.extra_args);
    }

    let marker = if opts.hook_name.is_empty() {
        "1"
    } else {
        opts.hook_name.as_str()
    };
    cmd.env(HOOK_ENV_VAR, marker);

    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn()?;
    let stdin_writer = child.stdin.take().map(|mut stdin| {
        let prompt = prompt.as_bytes().to_vec();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // An agent that exits without reading closes the pipe: not an error.
            let _ = stdin.write_all(&prompt).await;
            let _ = stdin.shutdown().await;
        })
    });
    let stdout_reader = spawn_reader(child.stdout.take());
    let stderr_reader = spawn_reader(child.stderr.take());

    let timeout = async {
        match opts.timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let ended = tokio::select! {
        status = child.wait() => Ended::Exited(status?),
        _ = timeout => Ended::TimedOut,
        _ = cancel.cancelled() => Ended::Cancelled,
    };
    if !matches!(ended, Ended::Exited(_)) {
        kill_process_tree(&mut child).await;
    }

    if let Some(writer) = stdin_writer {
        writer.abort();
    }
    let stdout = drain(stdout_reader).await;
    let stderr = drain(stderr_reader).await;

    let status = match ended {
        Ended::Exited(status) => status,
        Ended::TimedOut | Ended::Cancelled => {
            let reason = match ended {
                Ended::TimedOut => format!(
                    "{agent} timed out after {}s and was killed",
                    opts.timeout.unwrap_or_default().as_secs()
                ),
                _ => format!("{agent} was killed: the sync daemon is shutting down"),
            };
            return Ok(HookExecResult {
                input_prompt: prompt.to_string(),
                raw_output: if stdout.is_empty() { stderr } else { stdout },
                result_summary: String::new(),
                success: false,
                error: Some(reason),
            });
        }
    };

    if !status.success() {
        // Most agents (including claude) report the actual failure on stdout
        // inside a stream-json `result` record and leave stderr empty. Prefer
        // that over the raw stderr so operators see "HTTP 429: rate limited"
        // instead of a blank error message.
        let detail = extract_error_from_stream(&stdout)
            .or_else(|| {
                let s = stderr.trim();
                (!s.is_empty()).then(|| s.to_string())
            })
            .unwrap_or_else(|| "no output".to_string());
        let error_msg = format!("{} exited with {}: {}", agent, status, detail);
        return Ok(HookExecResult {
            input_prompt: prompt.to_string(),
            raw_output: if stdout.is_empty() {
                stderr.clone()
            } else {
                stdout
            },
            result_summary: String::new(),
            success: false,
            error: Some(error_msg),
        });
    }

    // Exit status 0 is not enough: the agent reports a failed run (turn
    // limit, API error) in its `result` record.
    if let Some(error) = extract_error_from_stream(&stdout) {
        return Ok(HookExecResult {
            input_prompt: prompt.to_string(),
            result_summary: extract_result_from_stream(&stdout),
            raw_output: stdout,
            success: false,
            error: Some(format!("{agent} reported an error: {error}")),
        });
    }

    let result_summary = extract_result_from_stream(&stdout);

    Ok(HookExecResult {
        input_prompt: prompt.to_string(),
        raw_output: stdout,
        result_summary,
        success: true,
        error: None,
    })
}

enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

fn spawn_reader<R>(pipe: Option<R>) -> tokio::task::JoinHandle<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            use tokio::io::AsyncReadExt;
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    })
}

/// Collect what a reader task got, without waiting forever for a pipe that a
/// surviving grandchild keeps open.
async fn drain(reader: tokio::task::JoinHandle<Vec<u8>>) -> String {
    match tokio::time::timeout(PIPE_DRAIN_GRACE, reader).await {
        Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        _ => String::new(),
    }
}

/// Kill the agent and, on Unix, every process in its process group.
async fn kill_process_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // The agent leads its own group (`process_group(0)`), so its pid is
        // the group id. SAFETY: killpg only sends a signal.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}

/// Pull a human-readable error message out of a stream-json stdout stream.
///
/// Handles the common agent (e.g. Claude) failure modes:
/// - a terminal `result` record with `is_error: true` and/or `api_error_status`
/// - a standalone `rate_limit_event` record
///
/// Returns `None` if no structured error can be found.
pub(crate) fn extract_error_from_stream(stream: &str) -> Option<String> {
    // Prefer the last `result` record — that's the authoritative outcome.
    for line in stream.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if json.get("type").and_then(|t| t.as_str()) != Some("result") {
            continue;
        }
        let is_error = json
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let api_status = json.get("api_error_status").and_then(|v| v.as_i64());
        if !is_error && api_status.is_none() {
            return None;
        }
        let result_text = json
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        let mut tags = Vec::new();
        if let Some(status) = api_status {
            tags.push(format!("HTTP {status}"));
        }
        if let Some(kind) = json
            .pointer("/rate_limit_info/rateLimitType")
            .and_then(|v| v.as_str())
        {
            tags.push(format!("rate_limit={kind}"));
        }
        let prefix = if tags.is_empty() {
            String::new()
        } else {
            format!("[{}] ", tags.join(", "))
        };
        let body = if result_text.is_empty() {
            "agent reported is_error=true".to_string()
        } else {
            result_text.to_string()
        };
        return Some(format!("{prefix}{body}"));
    }

    // Fallback: a bare rate_limit_event without a result record.
    for line in stream.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if json.get("type").and_then(|t| t.as_str()) != Some("rate_limit_event") {
            continue;
        }
        let status = json
            .pointer("/rate_limit_info/status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let kind = json
            .pointer("/rate_limit_info/rateLimitType")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        return Some(format!("rate limited ({status}, {kind})"));
    }

    None
}

/// The run's summary: the text of the last `result` record, else the last
/// non-empty text an assistant message produced.
pub(crate) fn extract_result_from_stream(stream: &str) -> String {
    let mut result: Option<String> = None;
    let mut last_text: Option<String> = None;
    for line in stream.lines() {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        match json.get("type").and_then(|t| t.as_str()) {
            Some("result") => {
                if let Some(r) = json.get("result").and_then(|v| v.as_str()) {
                    result = Some(r.to_string());
                }
            }
            Some("assistant") => {
                let mut texts = json
                    .pointer("/message/content")
                    .and_then(|c| c.as_array())
                    .into_iter()
                    .flatten()
                    .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                    .filter(|t| !t.is_empty());
                if let Some(text) = texts.next_back() {
                    last_text = Some(text.to_string());
                }
            }
            _ => {}
        }
    }
    result.or(last_text).unwrap_or_default()
}
