//! Run a hook's agent in a container (`[runner] type = "container"`).
//!
//! Two containers of the same image per run, and one in-memory volume that
//! holds two Unix sockets:
//!
//! - the **agent**, with no network at all (`--network none`) and nothing of
//!   the host: the sockets are its only way out;
//! - the **gateway** (`void-hook-client`), which connects to the hosts of the
//!   allow-list, and relays the agent's void commands over its own stdin and
//!   stdout, held by this process.
//!
//! So nothing listens on the host nor on a network, and no socket crosses the
//! boundary of the virtual machine that Docker Desktop, OrbStack and Podman
//! use on macOS and Windows.
//!
//! A step that fails fails the run: nothing here falls back to the host.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use void_hook_client::protocol;

use super::agents::AgentKind;
use super::execute::{drain, run_agent, spawn_reader, HookExecResult, Reader};
use super::model::{Hook, RunStatus};
use super::runner_config::ContainerRunner;

/// Marks what void created, with the run's ID: nothing else is ever removed.
const LABEL: &str = "dev.void.hook";
/// `gateway` or `agent`.
const ROLE_LABEL: &str = "dev.void.hook.role";
/// Process ID of the void that started the run.
const PID_LABEL: &str = "dev.void.hook.pid";

/// Limit for one command of the container runtime.
const RUNTIME_TIMEOUT: Duration = Duration::from_secs(60);
const GATEWAY_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for the removal of a run's containers when void is stopping.
const CANCELLED_CLEANUP: Duration = Duration::from_secs(3);

/// Void commands of one run executed at the same time.
const MAX_CONCURRENT_COMMANDS: usize = 4;

/// An unprivileged user that no image gives files to.
const USER: &str = "65532:65532";

/// Shortest value of an `env` variable hidden in the agent's output: a
/// shorter one is not a secret, and could match anywhere.
const MIN_SECRET_LEN: usize = 8;

/// Longest account of a run's refused connections in the logs.
const MAX_NETWORK_CHARS: usize = 1000;

/// What a void command run for a hook printed.
#[derive(Debug, Default)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// The command did not run.
    pub fn refused(why: impl std::fmt::Display) -> Self {
        Self {
            code: 1,
            stderr: format!("Error: {why}\n").into_bytes(),
            ..Self::default()
        }
    }
}

/// Runs the void commands that an agent asks for from its container.
///
/// `hook` and `run_id` come from the run's channel, never from the agent, and
/// `args` are not checked at all: the implementation applies the guardrails,
/// the hook's permissions and the journal, and never opens a path in `args`.
#[async_trait]
pub trait HookCommands: Send + Sync {
    async fn run(&self, hook: &str, run_id: &str, args: Vec<String>) -> CommandOutput;
}

/// Run `hook`'s agent with `prompt` in a container.
pub(crate) async fn execute(
    hook: &Hook,
    runner: &ContainerRunner,
    prompt: &str,
    run_id: &str,
    commands: Option<&Arc<dyn HookCommands>>,
    cancel: &CancellationToken,
) -> anyhow::Result<HookExecResult> {
    // Hook files can be edited by hand.
    hook.validate()
        .map_err(|e| anyhow::anyhow!("refusing to run hook: {e}"))?;
    let commands =
        commands.ok_or_else(|| anyhow::anyhow!("this void cannot run hooks in containers"))?;
    let run = Run {
        hook,
        runner,
        run_id,
        runtime: runtime(runner).await?,
        token: uuid::Uuid::new_v4().simple().to_string(),
        secrets: secrets(&runner.env)?,
    };
    let result = run.execute(prompt, commands, cancel).await;
    if cancel.is_cancelled() {
        // Void is stopping and waits a few seconds for the run to be recorded.
        // The runtime finishes what it was asked; the next daemon the rest.
        let _ = tokio::time::timeout(CANCELLED_CLEANUP, run.remove()).await;
    } else {
        run.remove().await;
    }
    result.map(|result| run.redact(result))
}

struct Run<'a> {
    hook: &'a Hook,
    runner: &'a ContainerRunner,
    run_id: &'a str,
    /// The runtime's program.
    runtime: String,
    /// What the agent proves with each command that it belongs to this run.
    token: String,
    /// Names and values of `env`.
    secrets: Vec<(&'a str, OsString)>,
}

/// Value of every variable of `names`, which void's environment must have.
fn secrets(names: &[String]) -> anyhow::Result<Vec<(&str, OsString)>> {
    let value = |name: &str| {
        std::env::var_os(name).ok_or_else(|| {
            anyhow::anyhow!(
                "the variable {name}, listed in `env` of the hook's [runner], is not set in the \
                 environment of void (for the sync daemon: where it was started)"
            )
        })
    };
    names.iter().map(|n| Ok((n.as_str(), value(n)?))).collect()
}

impl Run<'_> {
    fn volume(&self) -> String {
        format!("void-hook-{}", self.run_id)
    }

    fn container(&self, role: &str) -> String {
        format!("{}-{role}", self.volume())
    }

    async fn execute(
        &self,
        prompt: &str,
        commands: &Arc<dyn HookCommands>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult> {
        let agent = &self.hook.agent;
        let setup = async {
            let gateway = self.start_gateway(commands).await?;
            self.create_agent().await?;
            anyhow::Ok(gateway)
        };
        let gateway = tokio::select! {
            gateway = setup => gateway?,
            _ = cancel.cancelled() => return Ok(HookExecResult {
                input_prompt: prompt.to_string(),
                raw_output: String::new(),
                result_summary: String::new(),
                status: RunStatus::Interrupted,
                error: Some(format!("{agent} was not started: void is shutting down")),
            }),
        };
        let mut start = Command::new(&self.runtime);
        start.args(["start", "--attach", "--interactive"]);
        start.arg(self.container("agent"));
        let mut result = run_agent(
            start,
            agent,
            AgentKind::for_agent(agent),
            prompt,
            self.hook.timeout(),
            cancel,
        )
        .await?;
        let network = gateway.stop().await;
        let network: BTreeSet<&str> = network.lines().map(str::trim).collect();
        // The agent chooses the names it asks for: they may hold a secret, and
        // be many.
        let mut network = hide(&self.secrets, Vec::from_iter(network).join(", "));
        if let Some((end, _)) = network.char_indices().nth(MAX_NETWORK_CHARS) {
            network.truncate(end);
            network.push('…');
        }
        if !network.is_empty() {
            info!(hook = %self.hook.name, "connections of the hook's container: {network}");
            if let (RunStatus::Failed, Some(error)) = (result.status, &mut result.error) {
                error.push_str(&format!(" (network: {network})"));
            }
        }
        Ok(result)
    }

    /// Options common to both containers.
    fn create(&self, role: &str, memory: &str, pids: &str) -> Command {
        let mut cmd = Command::new(&self.runtime);
        cmd.args(["create", "--interactive", "--rm", "--pull", "never"]);
        cmd.args(["--name", &self.container(role)]);
        cmd.args(["--label", &format!("{LABEL}={}", self.run_id)]);
        cmd.args(["--label", &format!("{ROLE_LABEL}={role}")]);
        cmd.args(["--label", &pid_label()]);
        cmd.args(["--user", USER, "--read-only", "--cap-drop", "ALL"]);
        cmd.args(["--security-opt", "no-new-privileges"]);
        cmd.args(["--pids-limit", pids, "--memory", memory]);
        // The same value for memory and swap together: no swap.
        cmd.args(["--memory-swap", memory]);
        // What the agent prints is private: the runtime must not keep it.
        cmd.args(["--log-driver", "none", "--no-healthcheck"]);
        cmd.args(["--entrypoint", "void"]);
        cmd
    }

    async fn start_gateway(&self, commands: &Arc<dyn HookCommands>) -> anyhow::Result<Gateway> {
        let volume = self.volume();
        let uid = USER.split(':').next().unwrap_or_default();
        let options = format!("o=uid={uid},gid={uid},mode=0700,size=1m");
        let mut create = Command::new(&self.runtime);
        create.args(["volume", "create", "--driver", "local"]);
        create.args(["--label", &format!("{LABEL}={}", self.run_id)]);
        create.args(["--label", &pid_label()]);
        create.args(["--opt", "type=tmpfs", "--opt", "device=tmpfs"]);
        create.args(["--opt", &options, &volume]);
        succeed(create, "cannot create the volume of the hook's container").await?;

        let mut create = self.create("gateway", "512m", "256");
        if self.runner.network.is_empty() {
            create.args(["--network", "none"]);
        }
        create.args(["--volume", &format!("{volume}:{}", protocol::SOCKET_DIR)]);
        create.args([&self.runner.image, "hook-gateway"]);
        create.args(self.runner.hosts());
        succeed(create, &self.cannot_create()).await?;

        let mut start = Command::new(&self.runtime);
        start.args(["start", "--attach", "--interactive"]);
        start.arg(self.container("gateway"));
        start.stdin(Stdio::piped());
        start.stdout(Stdio::piped());
        start.stderr(Stdio::piped());
        start.kill_on_drop(true);
        // Ctrl+C in the terminal of `void hook test` is for void.
        #[cfg(unix)]
        start.process_group(0);
        let mut process = start.spawn()?;
        let stderr = spawn_reader(process.stderr.take());
        let (Some(stdin), Some(mut stdout)) = (process.stdin.take(), process.stdout.take()) else {
            anyhow::bail!("internal error: no pipe to the gateway");
        };

        let mut greeting = [0; protocol::GREETING.len()];
        let read = tokio::time::timeout(GATEWAY_TIMEOUT, stdout.read_exact(&mut greeting)).await;
        if !matches!(read, Ok(Ok(_))) || greeting != protocol::GREETING {
            let _ = process.kill().await;
            let said = drain(stderr).await;
            anyhow::bail!(
                "the gateway of the hook's container did not start: the `void` of the image '{}' \
                 must be the void-hook-client of this version of void (see docs/hooks.md). {}",
                self.runner.image,
                said.trim()
            );
        }
        let end = Channel {
            hook: self.hook.name.clone(),
            run_id: self.run_id.to_string(),
            token: self.token.clone(),
            commands: Arc::clone(commands),
        };
        let mut channel = JoinSet::new();
        channel.spawn(end.serve(stdin, stdout));
        Ok(Gateway {
            channel,
            process,
            stderr,
        })
    }

    async fn create_agent(&self) -> anyhow::Result<()> {
        let mut create = self.create("agent", &self.runner.memory, "512");
        create.args(["--network", "none", "--workdir", "/tmp"]);
        create.args(["--tmpfs", "/tmp:rw,nosuid,nodev", "--env", "HOME=/tmp"]);
        let sockets = format!("{}:{}:ro", self.volume(), protocol::SOCKET_DIR);
        create.args(["--volume", &sockets]);
        // Names only: the runtime takes the values from its environment, and
        // a command line is visible to every local user.
        create.args(["--env", protocol::TOKEN_ENV_VAR]);
        create.env(protocol::TOKEN_ENV_VAR, &self.token);
        for (name, value) in &self.secrets {
            create.args(["--env", name]).env(name, value);
        }
        create.args([&self.runner.image, "hook-agent"]);
        if !self.runner.network.is_empty() {
            create.arg("--proxy");
        }
        let agent = &self.hook.agent;
        create.arg("--").arg(agent);
        create.args(
            AgentKind::for_agent(agent).command_line(self.hook.max_turns, &self.hook.extra_args),
        );
        succeed(create, &self.cannot_create()).await?;
        Ok(())
    }

    fn cannot_create(&self) -> String {
        format!(
            "cannot create a container of the image '{}' (void never downloads it: build or pull \
             it first)",
            self.runner.image
        )
    }

    /// Remove the containers, with every process in them, and the volume.
    async fn remove(&self) {
        let containers = ["agent", "gateway"].map(|role| self.container(role));
        remove(&self.runtime, &containers, &self.volume()).await;
    }

    /// Hide the values of `env`, which an agent can print, from what is
    /// logged.
    fn redact(&self, mut result: HookExecResult) -> HookExecResult {
        let texts = [&mut result.raw_output, &mut result.result_summary];
        for text in texts.into_iter().chain(&mut result.error) {
            *text = hide(&self.secrets, std::mem::take(text));
        }
        result
    }
}

/// `text` with the name of each of `secrets` in place of its value.
fn hide(secrets: &[(&str, OsString)], mut text: String) -> String {
    for (name, value) in secrets {
        let value = value.to_string_lossy();
        if value.len() < MIN_SECRET_LEN {
            continue;
        }
        // Agents print JSON, where a quote or a new line of the value is
        // escaped, twice when a tool's own JSON is quoted in it.
        let once = json_escaped(&value);
        let twice = json_escaped(&once);
        for form in [twice.as_str(), once.as_str(), &value] {
            text = text.replace(form, &format!("[{name}]"));
        }
    }
    text
}

/// `text` as in a JSON string, without the quotes around it.
fn json_escaped(text: &str) -> String {
    let json = serde_json::Value::from(text).to_string();
    json[1..json.len() - 1].to_string()
}

/// A running gateway. Dropping it ends the channel, and the commands that
/// run for it.
struct Gateway {
    channel: JoinSet<()>,
    process: tokio::process::Child,
    stderr: Reader,
}

impl Gateway {
    /// Stop it and return what it said: the connections it refused.
    async fn stop(mut self) -> String {
        self.channel.abort_all();
        let _ = self.process.kill().await;
        drain(self.stderr).await
    }
}

/// The void side of a run's channel.
struct Channel {
    hook: String,
    run_id: String,
    token: String,
    commands: Arc<dyn HookCommands>,
}

impl Channel {
    /// Answer the gateway's requests until it goes away.
    async fn serve(self, stdin: ChildStdin, mut stdout: ChildStdout) {
        let channel = Arc::new(self);
        let stdin = Arc::new(Mutex::new(stdin));
        let slots = Arc::new(Semaphore::new(MAX_CONCURRENT_COMMANDS));
        // Aborted with this task.
        let mut running = JoinSet::new();
        loop {
            let mut header = [0; protocol::HEADER_LEN];
            if stdout.read_exact(&mut header).await.is_err() {
                return;
            }
            let Some((id, len)) = protocol::parse_header(header, protocol::MAX_REQUEST) else {
                warn!(hook = %channel.hook, "the hook's container sent a request that is too long");
                return;
            };
            // Waiting here leaves further requests in the pipe.
            let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                return;
            };
            let mut request = vec![0; len];
            if stdout.read_exact(&mut request).await.is_err() {
                return;
            }
            let (channel, stdin) = (Arc::clone(&channel), Arc::clone(&stdin));
            running.spawn(async move {
                let output = channel.answer(&request).await;
                let answer = protocol::encode([
                    &output.code.to_be_bytes()[..],
                    &output.stdout,
                    &output.stderr,
                ]);
                let mut stdin = stdin.lock().await;
                let _ = stdin.write_all(&protocol::header(id, answer.len())).await;
                let _ = stdin.write_all(&answer).await;
                let _ = stdin.flush().await;
                drop(slot);
            });
            while running.try_join_next().is_some() {}
        }
    }

    async fn answer(&self, request: &[u8]) -> CommandOutput {
        let fields = protocol::decode(request).unwrap_or_default();
        let Some((token, args)) = fields.split_first() else {
            return CommandOutput::refused("malformed request");
        };
        if !same(token, self.token.as_bytes()) {
            warn!(hook = %self.hook, "a void command without the run's token was refused");
            return CommandOutput::refused("this command does not come from the hook's agent");
        }
        let args: Result<Vec<String>, _> = args
            .iter()
            .map(|arg| String::from_utf8(arg.to_vec()))
            .collect();
        let Ok(args) = args else {
            return CommandOutput::refused("the arguments are not valid UTF-8");
        };
        let output = self.commands.run(&self.hook, &self.run_id, args).await;
        if output.stdout.len() + output.stderr.len() + 64 > protocol::MAX_ANSWER {
            return CommandOutput::refused("the result is too large for the hook's container");
        }
        output
    }
}

/// Compare without telling where the difference is.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// The runtime to use: the one of the hook, else docker, else podman.
async fn runtime(runner: &ContainerRunner) -> anyhow::Result<String> {
    let candidates: Vec<&str> = match &runner.runtime {
        Some(runtime) => vec![runtime],
        None => vec!["docker", "podman"],
    };
    for candidate in &candidates {
        let mut version = Command::new(candidate);
        version.arg("--version");
        match output(version).await {
            Ok(_) => return Ok(candidate.to_string()),
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e.context(format!("cannot run '{candidate}'"))),
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    anyhow::bail!(
        "this hook runs in a container and {} was not found in PATH ({}). Install a container \
         runtime, or set `runtime` in the hook's [runner] to its absolute path",
        candidates.join(" or "),
        path.to_string_lossy()
    )
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Run a command of the runtime to its end.
async fn output(mut cmd: Command) -> anyhow::Result<(ExitStatus, String, String)> {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let output = tokio::time::timeout(RUNTIME_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("no answer after {}s", RUNTIME_TIMEOUT.as_secs()))??;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    Ok((output.status, text(&output.stdout), text(&output.stderr)))
}

/// Run a command of the runtime that has to succeed; `what` starts the error.
async fn succeed(cmd: Command, what: &str) -> anyhow::Result<String> {
    let (status, stdout, stderr) = output(cmd)
        .await
        .map_err(|e| anyhow::anyhow!("{what}: {e}"))?;
    if !status.success() {
        anyhow::bail!("{what}: {stderr}");
    }
    Ok(stdout)
}

async fn remove(runtime: &str, containers: &[String], volume: &str) {
    if !containers.is_empty() {
        let mut rm = Command::new(runtime);
        rm.args(["rm", "--force", "--volumes"]).args(containers);
        // They remove themselves when they end: not finding one is normal.
        if let Err(e) = succeed(rm, "containers of a hook run").await {
            debug!("{e}");
        }
    }
    for attempt in 0..5 {
        let mut rm = Command::new(runtime);
        rm.args(["volume", "rm", "--force", volume]);
        match succeed(rm, "cannot remove the volume of a hook's container").await {
            Ok(_) => return,
            // A container being removed still holds it.
            Err(e) if attempt == 4 => warn!("{e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

fn pid_label() -> String {
    format!("{PID_LABEL}={}", std::process::id())
}

/// Remove what a void that crashed left behind. A run is over when its
/// gateway does not run and the void that started it is gone, for which
/// `is_alive` is asked: the runs of other void processes are left alone,
/// those whose gateway is not started yet included.
///
/// Does nothing unless one of `hooks` runs in a container.
pub async fn remove_leftover_containers(hooks: &[Hook], is_alive: impl Fn(u32) -> bool) {
    let mut seen = Vec::new();
    for runner in hooks.iter().filter_map(|h| h.runner.container()) {
        let Ok(runtime) = runtime(runner).await else {
            continue;
        };
        if seen.contains(&runtime) {
            continue;
        }
        if let Err(e) = remove_leftovers(&runtime, &is_alive).await {
            warn!("cannot look for leftover hook containers: {e}");
        }
        seen.push(runtime);
    }
}

async fn remove_leftovers(runtime: &str, is_alive: &impl Fn(u32) -> bool) -> anyhow::Result<()> {
    let filter = format!("label={LABEL}");
    let mut list = Command::new(runtime);
    let label = |name: &str| format!("{{{{.Label \"{name}\"}}}}");
    let format = [
        label(LABEL),
        label(ROLE_LABEL),
        "{{.State}}".into(),
        "{{.ID}}".into(),
        label(PID_LABEL),
    ];
    let format = format.join("|");
    list.args(["ps", "--all", "--filter", &filter, "--format", &format]);
    let containers = succeed(list, "cannot list containers").await?;
    // Run, role, state, ID and void's process of each.
    let containers: Vec<[&str; 5]> = containers
        .lines()
        .filter_map(|line| {
            let fields = line.split('|').map(str::trim);
            fields.collect::<Vec<_>>().try_into().ok()
        })
        .collect();
    let mut list = Command::new(runtime);
    list.args(["volume", "ls", "--filter", &filter]);
    list.args(["--format", "{{.Name}}"]);
    let volumes = succeed(list, "cannot list volumes").await?;

    let mut runs: Vec<&str> = volumes
        .lines()
        .filter_map(|name| name.trim().strip_prefix("void-hook-"))
        .chain(containers.iter().map(|c| c[0]))
        .collect();
    runs.sort_unstable();
    runs.dedup();
    for run in runs {
        let of_run: Vec<_> = containers.iter().filter(|c| c[0] == run).collect();
        if of_run.iter().any(|c| c[1..3] == ["gateway", "running"]) {
            continue;
        }
        let volume = format!("void-hook-{run}");
        // Only the volume exists at the very start of a run.
        let pid = match of_run.first() {
            Some(container) => container[4].to_string(),
            None => {
                let mut inspect = Command::new(runtime);
                let format = format!("{{{{index .Labels \"{PID_LABEL}\"}}}}");
                inspect.args(["volume", "inspect", "--format", &format, &volume]);
                succeed(inspect, "cannot inspect a volume")
                    .await
                    .unwrap_or_default()
            }
        };
        if pid.parse().is_ok_and(is_alive) {
            continue;
        }
        let ids: Vec<String> = of_run.iter().map(|c| c[3].to_string()).collect();
        remove(runtime, &ids, &volume).await;
        info!(run, "removed the leftover containers of a hook run");
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::hooks::{Runner, Trigger};

    /// A `docker` that notes its command lines in the `log` next to it, then
    /// runs `script`.
    struct FakeRuntime(tempfile::TempDir);

    impl FakeRuntime {
        fn new(script: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let fake = Self(tempfile::tempdir().unwrap());
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n{script}\n",
                fake.0.path().join("log").display()
            );
            // Renamed, not written in place: another test may fork while the
            // file is open for writing, which makes it impossible to run.
            let tmp = fake.0.path().join("tmp");
            std::fs::write(&tmp, script).unwrap();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(tmp, fake.path()).unwrap();
            fake
        }

        fn path(&self) -> std::path::PathBuf {
            self.0.path().join("docker")
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.0.path().join("log")).unwrap_or_default()
        }

        fn hook(&self) -> Hook {
            let mut hook = Hook::new("boxed", Trigger::new_message(None), "p");
            hook.runner = Runner::Container(ContainerRunner {
                runtime: Some(self.path().to_str().unwrap().into()),
                ..ContainerRunner::new("image")
            });
            hook
        }
    }

    #[test]
    fn a_secret_is_hidden_as_json_writes_it_too() {
        let key = "{\"key\": \"a\\nb\"}\n";
        let secrets = [
            ("KEY", OsString::from(key)),
            ("ID", OsString::from("short")),
        ];
        let line = |text: &str| serde_json::json!({ "result": text }).to_string();
        let shown = line(&format!("raw {key} short"));
        let quoted = line(&shown);
        for (text, expected) in [
            (key.to_string(), "[KEY]".to_string()),
            (shown, line("raw [KEY] short")),
            (quoted, line(&line("raw [KEY] short"))),
        ] {
            assert_eq!(hide(&secrets, text), expected);
        }
    }

    struct NoCommands;

    #[async_trait]
    impl HookCommands for NoCommands {
        async fn run(&self, _: &str, _: &str, _: Vec<String>) -> CommandOutput {
            CommandOutput::default()
        }
    }

    /// Void waits 5 seconds for its hooks when it stops, whatever the runtime
    /// is busy with: here, both the creation and the removal hang.
    #[tokio::test]
    async fn a_run_that_is_starting_can_be_cancelled() {
        let fake = FakeRuntime::new("case $1 in create|rm) exec sleep 60 ;; esac");
        let hook = fake.hook();
        let runner = hook.runner.container().unwrap();
        let commands: Arc<dyn HookCommands> = Arc::new(NoCommands);
        let cancel = CancellationToken::new();
        let stop = async {
            while !fake.log().contains("hook-gateway") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
            std::time::Instant::now()
        };
        let run = execute(&hook, runner, "p", "run1", Some(&commands), &cancel);
        let (result, stopped) = tokio::join!(run, stop);
        assert_eq!(result.unwrap().status, RunStatus::Interrupted);
        assert!(stopped.elapsed() < Duration::from_secs(5));
        assert!(fake
            .log()
            .contains("rm --force --volumes void-hook-run1-agent"));
    }

    /// The run of a live void is left alone, also before its gateway runs.
    #[tokio::test]
    async fn only_the_runs_of_a_void_that_is_gone_are_leftovers() {
        let fake = FakeRuntime::new(
            r#"case "$*" in
  "ps "*) printf '%s\n' 'starting|gateway|created|id1|1' 'crashed|agent|running|id2|2' \
          'running|gateway|running|id3|2' 'old|gateway|exited|id4|' ;;
  "volume ls "*) printf 'void-hook-%s\n' starting crashed running old first lost ;;
  "volume inspect "*void-hook-first) echo 1 ;;
  "volume inspect "*) echo 2 ;;
esac"#,
        );
        remove_leftover_containers(&[fake.hook()], |pid| pid == 1).await;
        let log = fake.log();
        let removed: Vec<&str> = log.lines().filter(|l| l.contains("rm --force")).collect();
        assert_eq!(
            removed,
            [
                "rm --force --volumes id2",
                "volume rm --force void-hook-crashed",
                "volume rm --force void-hook-lost",
                "rm --force --volumes id4",
                "volume rm --force void-hook-old",
            ]
        );
    }
}
