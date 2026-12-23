use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};

use crate::error::ConfigError;

use super::REMOTE_PATH_PREFIX;

/// What a proxied command needs to know about the remote host, resolved once
/// with [`SshTarget::resolve_proxy_targets`] and cached in the remote cache's
/// `.meta.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProxyTargets {
    /// Remote `$HOME`.
    pub home: String,
    /// Remote config path with `~` expanded.
    pub config_path: String,
    /// `void` on the remote `PATH` (as resolved at that time).
    pub void_bin: String,
    /// Remote `void --version` output (e.g. `void 0.11.1`), if resolvable.
    pub void_version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SshTarget {
    pub host: String,
    pub user: Option<String>,
    pub port: u16,
    pub identity_file: Option<PathBuf>,
    /// Directory for the shared-connection socket (`ControlPath`). `None`
    /// opens one connection per command.
    pub control_dir: Option<PathBuf>,
}

/// Seconds allowed for the TCP + SSH handshake before giving up.
pub const SSH_CONNECT_TIMEOUT_SECS: u32 = 10;
/// How long an idle shared connection stays open after the last command.
const CONTROL_PERSIST_SECS: u32 = 60;
/// Longest Unix socket path that works everywhere (macOS: 104 bytes with the
/// final NUL).
const MAX_SOCKET_PATH_LEN: usize = 103;
/// `/cm-` plus the 40 hex digits of `%C`.
const CONTROL_NAME_LEN: usize = 44;
/// ssh first binds `<ControlPath>.<16 random characters>`, then renames it.
const CONTROL_TEMP_SUFFIX_LEN: usize = 17;
const MAX_CONTROL_DIR_LEN: usize = MAX_SOCKET_PATH_LEN - CONTROL_NAME_LEN - CONTROL_TEMP_SUFFIX_LEN;
/// Used when the cache directory is too long to hold a socket. `%C` hashes the
/// host, port and user, so several remotes can share it.
const SHORT_CONTROL_DIR: &str = "~/.cache/void/ssh";

/// Directory for the shared-connection socket: the cache directory, or a
/// shorter one when the socket path would not fit.
pub(crate) fn control_dir_for(cache_dir: &Path) -> PathBuf {
    if cache_dir.as_os_str().len() <= MAX_CONTROL_DIR_LEN {
        cache_dir.to_path_buf()
    } else {
        crate::config::expand_tilde(SHORT_CONTROL_DIR)
    }
}

/// Exit code of a shell that could not find the command (`void` missing).
pub const COMMAND_NOT_FOUND: i32 = 127;

impl SshTarget {
    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Options shared by every ssh invocation: no prompts, a connect timeout,
    /// keep-alives that detect a dead link, and connection sharing.
    pub(crate) fn ssh_args(&self) -> Vec<String> {
        let mut options = vec![
            "BatchMode=yes".to_string(),
            "StrictHostKeyChecking=accept-new".to_string(),
            format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"),
            "ServerAliveInterval=15".to_string(),
            "ServerAliveCountMax=2".to_string(),
        ];
        if let Some(dir) = self.control_socket_dir() {
            options.push("ControlMaster=auto".to_string());
            options.push(format!("ControlPath={}/cm-%C", dir.display()));
            options.push(format!("ControlPersist={CONTROL_PERSIST_SECS}"));
        }
        let mut args = Vec::new();
        for option in options {
            args.push("-o".to_string());
            args.push(option);
        }
        args.push("-p".to_string());
        args.push(self.port.to_string());
        if let Some(identity) = &self.identity_file {
            args.push("-i".to_string());
            args.push(identity.to_string_lossy().into_owned());
        }
        args
    }

    /// Connection sharing needs a Unix socket in a short, existing directory.
    fn control_socket_dir(&self) -> Option<&Path> {
        if !cfg!(unix) {
            return None;
        }
        let dir = self.control_dir.as_deref()?;
        if dir.as_os_str().len() > MAX_CONTROL_DIR_LEN || std::fs::create_dir_all(dir).is_err() {
            return None;
        }
        Some(dir)
    }

    fn command(&self, remote_command: &str) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.ssh_args());
        cmd.arg(self.destination());
        cmd.arg(remote_command);
        cmd
    }

    /// Resolve `$HOME`, the `void` binary and its version, and the config
    /// path with `~` expanded, in one SSH round trip.
    pub fn resolve_proxy_targets(
        &self,
        config_path: &str,
    ) -> Result<RemoteProxyTargets, ConfigError> {
        let output = self.run_remote(&format!(
            "{REMOTE_PATH_PREFIX}; \
             home=$(printf %s \"$HOME\"); \
             bin=$(command -v void); \
             ver=$(\"$bin\" --version 2>/dev/null | head -n1); \
             printf '%s\n%s\n%s\n' \"$home\" \"$bin\" \"$ver\""
        ))?;
        if !output.status.success() {
            return Err(ConfigError::Remote(format!(
                "failed to resolve remote $HOME and void binary ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|e| ConfigError::Remote(format!("invalid proxy resolve output: {e}")))?;
        let mut lines = stdout.lines().map(str::trim);
        let home = lines
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ConfigError::Remote("remote $HOME is empty".into()))?
            .to_string();
        let void_bin = lines
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(void_not_found)?
            .to_string();
        let void_version = lines.next().filter(|s| !s.is_empty()).map(str::to_string);

        Ok(RemoteProxyTargets {
            config_path: expand_remote_home(config_path, &home),
            home,
            void_bin,
            void_version,
        })
    }

    pub fn run_remote(&self, remote_command: &str) -> Result<Output, ConfigError> {
        self.command(remote_command)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| ConfigError::Remote(format!("ssh failed: {e}")))
    }

    /// Run `remote_command` with the given standard streams (inherit them to
    /// stream a proxied command's input and output live, binary-safe).
    pub fn run_remote_with_stdio(
        &self,
        remote_command: &str,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<ExitStatus, ConfigError> {
        self.command(remote_command)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .status()
            .map_err(|e| ConfigError::Remote(format!("ssh failed: {e}")))
    }

    /// Like [`Self::run_remote_with_stdio`], with all of `input` sent in frames
    /// (see `stdin_frames`).
    pub fn run_remote_with_frames(
        &self,
        remote_command: &str,
        mut input: Box<dyn std::io::Read + Send>,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<ExitStatus, ConfigError> {
        let failed = |e| ConfigError::Remote(format!("ssh failed: {e}"));
        let mut child = self
            .command(remote_command)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .map_err(failed)?;
        let mut to_remote = child.stdin.take().expect("stdin is piped");
        // Not joined: the command can end while `input` still has more, or
        // waits for more. A failure here cuts the frames, and the command says
        // so.
        std::thread::spawn(move || {
            let _ = crate::store::stdin_frames::write_frames(&mut input, &mut to_remote);
        });
        child.wait().map_err(failed)
    }

    /// Run `remote_command` without input, its output on this process's own
    /// streams. On Unix `ssh` replaces this process and nothing returns but an
    /// error.
    pub fn stream(&self, remote_command: &str) -> Result<i32, ConfigError> {
        let mut cmd = self.command(remote_command);
        cmd.stdin(Stdio::null());
        #[cfg(unix)]
        let error = std::os::unix::process::CommandExt::exec(&mut cmd);
        #[cfg(not(unix))]
        let error = match cmd.status() {
            Ok(status) => return Ok(status.code().unwrap_or(1)),
            Err(e) => e,
        };
        Err(ConfigError::Remote(format!("ssh failed: {error}")))
    }

    /// Run `remote_command` with its stdout streamed into `out` (created or
    /// truncated), so a large payload never sits in memory. Returns the exit
    /// status and the captured stderr.
    pub fn run_remote_to_file(
        &self,
        remote_command: &str,
        out: &Path,
    ) -> Result<(ExitStatus, String), ConfigError> {
        let file = std::fs::File::create(out)?;
        let output = self
            .command(remote_command)
            .stdin(Stdio::null())
            .stdout(file)
            .output()
            .map_err(|e| ConfigError::Remote(format!("ssh failed: {e}")))?;
        Ok((
            output.status,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    /// Copy a local file to `remote_path` (absolute, or `~/…`), creating its
    /// parent directory. One SSH session: `mkdir -p` then `cat >` under
    /// `umask 077`, so staged attachments are owner-only on the server, and
    /// the remote shell does all quoting (no scp/SFTP path ambiguity).
    pub fn upload(&self, local_path: &Path, remote_path: &str) -> Result<(), ConfigError> {
        let file = std::fs::File::open(local_path).map_err(|e| {
            ConfigError::Remote(format!("upload: open {}: {e}", local_path.display()))
        })?;
        let dir = match remote_path.rsplit_once('/') {
            Some(("", _)) => "/",
            Some((dir, _)) => dir,
            None => ".",
        };
        let output = self
            .command(&format!(
                "umask 077; mkdir -p {} && cat > {}",
                shell_quote_remote_path(dir),
                shell_quote_remote_path(remote_path)
            ))
            .stdin(file)
            .output()
            .map_err(|e| ConfigError::Remote(format!("ssh upload failed: {e}")))?;
        if output.status.success() {
            return Ok(());
        }
        Err(ConfigError::Remote(format!(
            "ssh upload failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// Copy `remote_path` to `local_path`, streamed to a temporary sibling
    /// and renamed into place, so a failed transfer never leaves a partial
    /// file. With `remove_after`, the remote file is deleted in the same
    /// session once it was read completely.
    pub fn download(
        &self,
        remote_path: &str,
        local_path: &Path,
        remove_after: bool,
    ) -> Result<(), ConfigError> {
        if let Some(parent) = local_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let quoted = shell_quote_remote_path(remote_path);
        let command = if remove_after {
            format!("cat {quoted} && rm -rf {quoted}")
        } else {
            format!("cat {quoted}")
        };
        let mut tmp_name = local_path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "download".into());
        tmp_name.push(format!(".part-{}", uuid::Uuid::new_v4()));
        let tmp = local_path.with_file_name(tmp_name);
        let result = self
            .run_remote_to_file(&command, &tmp)
            .and_then(|(status, stderr)| {
                if status.success() {
                    std::fs::rename(&tmp, local_path).map_err(ConfigError::from)
                } else {
                    Err(ConfigError::Remote(format!(
                        "download of {remote_path} failed ({status}): {}",
                        stderr.trim()
                    )))
                }
            });
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

pub(crate) fn void_not_found() -> ConfigError {
    ConfigError::Remote(
        "void not found on remote host (install to ~/bin/void or ~/.local/bin/void)".into(),
    )
}

/// Replace a leading `~` / `~/` in a remote path with the remote `home`.
pub fn expand_remote_home(path: &str, home: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else if path == "~" {
        home.to_string()
    } else {
        path.to_string()
    }
}

/// Quote one word for a POSIX shell. Safe characters stay bare; anything
/// else is single-quoted with `'` written as `'\''`.
pub(crate) fn shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Quote a remote path for the login shell, keeping a leading `~/`
/// unquoted so the remote `$HOME` still expands. Only the remainder (where
/// config-sourced data lives) is quoted.
pub(crate) fn shell_quote_remote_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("~/{}", shell_quote(rest))
    } else if path == "~" {
        "~".to_string()
    } else {
        shell_quote(path)
    }
}
