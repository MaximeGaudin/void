use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::agents::AgentKind;
use super::model::RunStatus;

/// Environment variable set on every agent process a hook spawns, holding the
/// hook's name. `void send` / `reply` / `forward` read it to refuse sending
/// from hook agents unless `[hooks] allow_send = true` (prompt-injection guard).
pub const HOOK_ENV_VAR: &str = "VOID_HOOK";

/// Environment variable holding the run's ID, set next to [`HOOK_ENV_VAR`].
/// Commands that change something add a row to the run's journal under it.
/// Informative only: an agent with a shell can unset it.
pub const HOOK_RUN_ENV_VAR: &str = "VOID_HOOK_RUN";

/// Environment variable holding the path of the config file in use, set next
/// to [`HOOK_ENV_VAR`]. It is where the agent's void commands find the hook
/// and the `[hooks]` settings; they refuse another `--config`.
pub const HOOK_CONFIG_ENV_VAR: &str = "VOID_HOOK_CONFIG";

/// Environment variable holding the store directory in use, set next to
/// [`HOOK_ENV_VAR`]: the daemon may have been given another one than the
/// config file names. The agent's void commands refuse another `--store`.
pub const HOOK_STORE_ENV_VAR: &str = "VOID_HOOK_STORE";

/// Set by void on the commands it runs for an agent in a container: their
/// arguments must not name a file of this machine.
pub const HOOK_CONTAINER_ENV_VAR: &str = "VOID_HOOK_CONTAINER";

#[derive(Debug, Clone)]
pub struct HookExecResult {
    pub input_prompt: String,
    pub raw_output: String,
    pub result_summary: String,
    /// Never [`RunStatus::Running`].
    pub status: RunStatus,
    pub error: Option<String>,
}

impl HookExecResult {
    pub fn success(&self) -> bool {
        self.status == RunStatus::Success
    }
}

/// Runtime configuration for a single hook execution.
#[derive(Debug, Clone, Default)]
pub struct HookExecOptions {
    /// Extra CLI arguments forwarded verbatim to the agent process, after the
    /// framework-managed flags of its adapter (see [`AgentKind`]). The prompt
    /// itself is written to the agent's stdin. Each entry becomes a single argv slot (no shell
    /// splitting). Use this to pass agent-specific flags — `void` does not
    /// interpret the contents.
    pub extra_args: Vec<String>,
    /// Hook name exported to the agent as [`HOOK_ENV_VAR`]. Empty falls back
    /// to `"1"` so the marker is always present.
    pub hook_name: String,
    /// Run ID exported to the agent as [`HOOK_RUN_ENV_VAR`]; not set when empty.
    pub run_id: String,
    /// Config file exported as [`HOOK_CONFIG_ENV_VAR`]; not set when `None`.
    pub config: Option<std::path::PathBuf>,
    /// Store exported as [`HOOK_STORE_ENV_VAR`]; not set when `None`.
    pub store: Option<std::path::PathBuf>,
    /// Wall-clock limit for the agent process. `None` waits forever. On
    /// expiry the agent (and every process it started) is killed and the run
    /// is reported as failed.
    pub timeout: Option<Duration>,
}

/// How long to wait for the agent's output pipes to close after it exited
/// or was killed (a grandchild may still hold them open).
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Why the agent did not start. A bare name that is not found gets the `PATH`
/// that was searched: under launchd or systemd it is often shorter than the
/// terminal's.
fn spawn_error(agent: &str, e: std::io::Error) -> anyhow::Error {
    let bare = std::path::Path::new(agent).components().count() == 1;
    if bare && e.kind() == std::io::ErrorKind::NotFound {
        let path = std::env::var_os("PATH").unwrap_or_default();
        return anyhow::anyhow!(
            "agent program '{agent}' not found in PATH ({}). Install it, or give its absolute \
             path with `void hook edit <name> --agent /path/to/{agent}`",
            path.to_string_lossy()
        );
    }
    anyhow::anyhow!("cannot start the agent program '{agent}': {e}")
}

/// Run an agent synchronously, outside any runtime (tests).
#[cfg(all(test, unix))]
pub fn execute_hook_public(
    agent: &str,
    prompt: &str,
    max_turns: usize,
    opts: &HookExecOptions,
) -> anyhow::Result<HookExecResult> {
    let cancel = CancellationToken::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(execute_hook(agent, prompt, max_turns, opts, &cancel))
}

/// Run the agent on this machine with its adapter's command line.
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

    let kind = AgentKind::for_agent(agent);
    let mut cmd = tokio::process::Command::new(agent);
    // The prompt goes on stdin, not in argv: argv is readable by every local
    // user (`ps`) and a single argument is capped at 128 KiB on Linux.
    cmd.args(kind.command_line(max_turns, &opts.extra_args));

    let marker = if opts.hook_name.is_empty() {
        "1"
    } else {
        opts.hook_name.as_str()
    };
    cmd.env(HOOK_ENV_VAR, marker);
    if opts.run_id.is_empty() {
        cmd.env_remove(HOOK_RUN_ENV_VAR);
    } else {
        cmd.env(HOOK_RUN_ENV_VAR, &opts.run_id);
    }
    for (name, path) in [
        (HOOK_CONFIG_ENV_VAR, &opts.config),
        (HOOK_STORE_ENV_VAR, &opts.store),
    ] {
        match path {
            Some(path) => cmd.env(name, path),
            None => cmd.env_remove(name),
        };
    }

    run_agent(cmd, agent, kind, prompt, opts.timeout, cancel).await
}

/// Start `cmd`, which runs `agent`, give it the prompt on stdin, wait for it
/// with `timeout` and `cancel`, and parse its output.
pub(super) async fn run_agent(
    mut cmd: tokio::process::Command,
    agent: &str,
    kind: AgentKind,
    prompt: &str,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> anyhow::Result<HookExecResult> {
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|e| {
        let program = cmd.as_std().get_program().to_string_lossy();
        spawn_error(&program, e)
    })?;
    // Unknown once the agent has been waited for.
    let pid = child.id();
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

    let limit = async {
        match timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let ended = tokio::select! {
        status = child.wait() => Ended::Exited(status?),
        _ = limit => Ended::TimedOut,
        _ = cancel.cancelled() => Ended::Cancelled,
    };
    // Also after a normal end: what the agent left in the background must not
    // go on acting for a run that is over.
    kill_group(pid);
    if !matches!(ended, Ended::Exited(_)) {
        let _ = child.kill().await;
    }

    if let Some(writer) = stdin_writer {
        writer.abort();
    }
    let stdout = drain(stdout_reader).await;
    let stderr = drain(stderr_reader).await;

    let status = match ended {
        Ended::Exited(status) => status,
        Ended::TimedOut | Ended::Cancelled => {
            let (status, reason) = match ended {
                Ended::TimedOut => (
                    RunStatus::Timeout,
                    format!(
                        "{agent} timed out after {}s and was killed",
                        timeout.unwrap_or_default().as_secs()
                    ),
                ),
                _ => (
                    RunStatus::Interrupted,
                    format!("{agent} was killed: void is shutting down"),
                ),
            };
            return Ok(HookExecResult {
                input_prompt: prompt.to_string(),
                raw_output: if stdout.is_empty() { stderr } else { stdout },
                result_summary: String::new(),
                status,
                error: Some(reason),
            });
        }
    };

    if !status.success() {
        // Most agents (including claude) report the actual failure on stdout
        // inside a stream-json `result` record and leave stderr empty. Prefer
        // that over the raw stderr so operators see "HTTP 429: rate limited"
        // instead of a blank error message.
        let detail = kind
            .extract_error(&stdout)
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
            status: RunStatus::Failed,
            error: Some(error_msg),
        });
    }

    // Exit status 0 is not enough: the agent reports a failed run (turn
    // limit, API error) in its `result` record.
    if let Some(error) = kind.extract_error(&stdout) {
        return Ok(HookExecResult {
            input_prompt: prompt.to_string(),
            result_summary: kind.extract_result(&stdout),
            raw_output: stdout,
            status: RunStatus::Failed,
            error: Some(format!("{agent} reported an error: {error}")),
        });
    }

    let result_summary = kind.extract_result(&stdout);

    Ok(HookExecResult {
        input_prompt: prompt.to_string(),
        raw_output: stdout,
        result_summary,
        status: RunStatus::Success,
        error: None,
    })
}

enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

/// Output kept per stream: the end, where agents report their result.
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// A task reading one of the agent's output pipes.
pub(super) struct Reader {
    output: Arc<Mutex<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}

pub(super) fn spawn_reader<R>(pipe: Option<R>) -> Reader
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    let task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let Some(mut pipe) = pipe else { return };
        let mut chunk = vec![0u8; 16 * 1024];
        while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
            let mut kept = sink.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend_from_slice(&chunk[..n]);
            if kept.len() > 2 * MAX_OUTPUT_BYTES {
                let extra = kept.len() - MAX_OUTPUT_BYTES;
                kept.drain(..extra);
            }
        }
    });
    Reader { output, task }
}

/// Collect what a reader task got, without waiting forever for a pipe that a
/// surviving grandchild keeps open. The task is stopped: left alone it would
/// hold the pipe, and go on collecting, for as long as that process lives.
pub(super) async fn drain(mut reader: Reader) -> String {
    if tokio::time::timeout(PIPE_DRAIN_GRACE, &mut reader.task)
        .await
        .is_err()
    {
        reader.task.abort();
    }
    let kept = std::mem::take(&mut *reader.output.lock().unwrap_or_else(|e| e.into_inner()));
    let start = kept.len().saturating_sub(MAX_OUTPUT_BYTES);
    String::from_utf8_lossy(&kept[start..]).into_owned()
}

/// Kill every process left in the group of the agent `pid` (Unix).
fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // The agent leads its own group (`process_group(0)`), so its pid is
        // the group id, which is not reused while the group has a process.
        // SAFETY: killpg only sends a signal.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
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

#[cfg(all(test, unix))]
mod reader_tests {
    use super::*;

    /// A process the agent leaves behind keeps the pipe open: its output so
    /// far is returned and nothing keeps reading.
    #[tokio::test]
    async fn a_pipe_held_open_does_not_keep_its_reader() {
        let (mut tx, rx) = tokio::io::duplex(64);
        tokio::io::AsyncWriteExt::write_all(&mut tx, b"done")
            .await
            .unwrap();
        let reader = spawn_reader(Some(rx));
        let task = reader.task.abort_handle();
        tokio::task::yield_now().await;
        tokio::time::pause();
        assert_eq!(drain(reader).await, "done");
        tokio::time::resume();
        for _ in 0..100 {
            if task.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the reader is still running");
    }

    #[tokio::test]
    async fn only_the_end_of_a_huge_output_is_kept() {
        let mut data = vec![b'a'; 5 * MAX_OUTPUT_BYTES];
        data.extend_from_slice(b"result");
        let text = drain(spawn_reader(Some(std::io::Cursor::new(data)))).await;
        assert_eq!(text.len(), MAX_OUTPUT_BYTES);
        assert!(text.ends_with("result"));
    }
}
