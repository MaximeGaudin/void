use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::config::expand_tilde;
use crate::error::ConfigError;

use super::remote::{fetch_remote_file, SshTarget};

/// Upload local paths referenced by `--file` / `--prompt-file` before SSH proxy; pull `--out` / `--output`
/// downloads back to the local machine after a successful proxied command.
#[derive(Debug, Clone)]
pub struct ProxyFileTransferPlan {
    pub args: Vec<String>,
    pub uploads: Vec<StagedUpload>,
    pub download: Option<StagedDownload>,
}

#[derive(Debug, Clone)]
pub struct StagedUpload {
    pub local_path: PathBuf,
    pub remote_path: String,
}

#[derive(Debug, Clone)]
pub struct StagedDownload {
    pub remote_path: String,
    pub local_out: PathBuf,
}

/// Flags whose value is a local file uploaded to the remote staging dir.
const UPLOAD_FLAGS: [&str; 2] = ["--file", "--prompt-file"];

pub fn plan_proxy_file_transfer(
    remote_store_path: &str,
    args: &[String],
) -> Result<ProxyFileTransferPlan, ConfigError> {
    let staging_dir = format!("{remote_store_path}/staging");
    let mut rewritten = args.to_vec();
    let mut uploads = Vec::new();
    let mut download = None;

    let mut i = 0;
    while i < rewritten.len() {
        match rewritten[i].as_str() {
            flag @ ("--file" | "--prompt-file") => {
                if let Some(path) = take_flag_value(&rewritten, i).filter(|p| *p != "-") {
                    let upload = stage_upload(&staging_dir, flag, path)?;
                    rewritten[i + 1] = upload.remote_path.clone();
                    uploads.push(upload);
                    i += 2;
                    continue;
                }
            }
            arg if upload_flag_with_value(arg).is_some() => {
                let (flag, path) = upload_flag_with_value(arg).expect("checked by the guard");
                if path != "-" {
                    let upload = stage_upload(&staging_dir, flag, path)?;
                    rewritten[i] = format!("{flag}={}", upload.remote_path);
                    uploads.push(upload);
                }
            }
            "--out" if is_download_command(args) => {
                if let Some(path) = take_flag_value(&rewritten, i).map(str::to_string) {
                    if let Some(value) = plan_download_out(&staging_dir, args, &path, &mut download)
                    {
                        rewritten[i + 1] = value;
                    }
                    i += 2;
                    continue;
                }
            }
            arg if arg.starts_with("--out=") && is_download_command(args) => {
                let path = arg["--out=".len()..].to_string();
                if let Some(value) = plan_download_out(&staging_dir, args, &path, &mut download) {
                    rewritten[i] = format!("--out={value}");
                }
            }
            _ => {}
        }
        i += 1;
    }

    Ok(ProxyFileTransferPlan {
        args: rewritten,
        uploads,
        download,
    })
}

/// `--file=<path>` / `--prompt-file=<path>` split into flag and value.
fn upload_flag_with_value(arg: &str) -> Option<(&str, &str)> {
    let (flag, value) = arg.split_once('=')?;
    UPLOAD_FLAGS.contains(&flag).then_some((flag, value))
}

fn stage_upload(staging_dir: &str, flag: &str, path: &str) -> Result<StagedUpload, ConfigError> {
    let local_path = expand_tilde(path);
    if !local_path.is_file() {
        return Err(ConfigError::Remote(format!(
            "local file not found for {flag}: {}",
            local_path.display()
        )));
    }
    let remote_path = upload_staging_path(staging_dir, &local_path);
    Ok(StagedUpload {
        local_path,
        remote_path,
    })
}

/// Plan one `--out` value of a download command; returns the value the
/// remote command gets, or `None` to keep it as is.
///
/// Stdout targets (`-`, `/dev/stdout`) are never staged: the remote command
/// writes the bytes to its own stdout, relayed raw by the proxy (issue #155).
/// They are spelled `/dev/stdout` remotely so an older remote `void` that does
/// not know `-` still streams instead of creating a file named `-`.
fn plan_download_out(
    staging_dir: &str,
    args: &[String],
    path: &str,
    download: &mut Option<StagedDownload>,
) -> Option<String> {
    if is_stdout_path(path) {
        return Some(STDOUT_PATH.to_string());
    }
    if !is_download_proxy_command(args) {
        return None;
    }
    let local_out = expand_tilde(path);
    let remote_path = staging_path(staging_dir, &local_out);
    *download = Some(StagedDownload {
        remote_path: remote_path.clone(),
        local_out,
    });
    Some(remote_path)
}

const STDOUT_PATH: &str = "/dev/stdout";

/// `--out` values that mean "write to stdout".
pub fn is_stdout_path(path: &str) -> bool {
    path == "-" || path == STDOUT_PATH
}

/// Rewrite staged `~` paths to absolute remote paths for the proxied `void` command.
pub fn resolve_staged_paths_for_remote(
    ssh: &SshTarget,
    plan: &mut ProxyFileTransferPlan,
) -> Result<(), ConfigError> {
    for upload in &plan.uploads {
        let resolved = resolve_remote_path(ssh, &upload.remote_path)?;
        for flag in UPLOAD_FLAGS {
            replace_flag_value(&mut plan.args, flag, &upload.remote_path, &resolved);
        }
    }
    if let Some(download) = &plan.download {
        let resolved = resolve_remote_path(ssh, &download.remote_path)?;
        replace_flag_value(&mut plan.args, "--out", &download.remote_path, &resolved);
    }
    Ok(())
}

pub fn execute_proxy_uploads(ssh: &SshTarget, uploads: &[StagedUpload]) -> Result<(), ConfigError> {
    for upload in uploads {
        ensure_remote_dir(ssh, parent_dir(&upload.remote_path))?;
        ssh.scp_to(&upload.local_path, &upload.remote_path)?;
    }
    Ok(())
}

/// Create the remote staging directory ahead of a staged download.
/// Uploads create it themselves in [`execute_proxy_uploads`]; download-only
/// commands need it to exist before the proxied `void` writes its `--out` file.
pub fn ensure_remote_staging(ssh: &SshTarget, remote_store_path: &str) -> Result<(), ConfigError> {
    ensure_remote_dir(ssh, &format!("{remote_store_path}/staging"))
}

pub fn execute_proxy_download(
    ssh: &SshTarget,
    download: &StagedDownload,
) -> Result<(), ConfigError> {
    if let Some(parent) = download.local_out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    fetch_remote_file(ssh, &download.remote_path, &download.local_out)?;
    Ok(())
}

/// Remove staged files, then the per-upload directories that held them.
///
/// Every path is one void generated under `<store>/staging/<uuid>…`, so a
/// recursive remove is safe; it also clears a directory written by a
/// multi-file download.
pub fn cleanup_remote_staging(ssh: &SshTarget, paths: &[String], dirs: &[String]) {
    for path in paths {
        let resolved = match resolve_remote_path(ssh, path) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let escaped = shell_escape_path(&resolved);
        let _ = ssh.run_remote(&format!("rm -rf {escaped}"));
    }
    for dir in dirs {
        let resolved = match resolve_remote_path(ssh, dir) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let escaped = shell_escape_path(&resolved);
        let _ = ssh.run_remote(&format!("rmdir {escaped}"));
    }
}

impl StagedUpload {
    /// The per-upload directory created under `staging/` for this file.
    pub fn remote_dir(&self) -> &str {
        parent_dir(&self.remote_path)
    }
}

fn ensure_remote_dir(ssh: &SshTarget, dir: &str) -> Result<(), ConfigError> {
    let resolved = if dir.starts_with('~') {
        ssh.resolve_path_on_host(dir)?
    } else {
        dir.to_string()
    };
    let escaped = shell_escape_path(&resolved);
    let output = ssh.run_remote(&format!("mkdir -p {escaped}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(ConfigError::Remote(format!(
            "failed to create remote staging directory ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

fn resolve_remote_path(ssh: &SshTarget, path: &str) -> Result<String, ConfigError> {
    if path.starts_with('~') {
        ssh.resolve_path_on_host(path)
    } else {
        Ok(path.to_string())
    }
}

fn replace_flag_value(args: &mut [String], flag: &str, old: &str, new: &str) {
    let joined = format!("{flag}={old}");
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && args.get(i + 1).is_some_and(|v| v == old) {
            args[i + 1] = new.to_string();
            return;
        }
        if args[i] == joined {
            args[i] = format!("{flag}={new}");
            return;
        }
        i += 1;
    }
}

/// Uploads keep their original basename inside a unique directory, because
/// connectors name the attachment after the staged file.
fn upload_staging_path(staging_dir: &str, local_path: &Path) -> String {
    let basename = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    format!("{staging_dir}/{}/{basename}", Uuid::new_v4())
}

fn parent_dir(remote_path: &str) -> &str {
    remote_path
        .rsplit_once('/')
        .map_or(remote_path, |(dir, _)| dir)
}

fn staging_path(staging_dir: &str, local_path: &Path) -> String {
    let basename = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    format!("{staging_dir}/{}-{basename}", Uuid::new_v4())
}

fn take_flag_value(args: &[String], flag_index: usize) -> Option<&str> {
    let value_index = flag_index + 1;
    // A lone `-` is a value (stdout), not a flag.
    if value_index < args.len() && (args[value_index] == "-" || !args[value_index].starts_with('-'))
    {
        Some(args[value_index].as_str())
    } else {
        None
    }
}

/// Every command taking a download `--out`.
fn is_download_command(args: &[String]) -> bool {
    is_download_proxy_command(args)
}

/// Download commands whose `--out` file is staged remotely and pulled back.
fn is_download_proxy_command(args: &[String]) -> bool {
    matches!(
        proxy_command_verb(args),
        Some(("gmail", "attachment"))
            | Some(("whatsapp", "download"))
            | Some(("telegram", "download"))
            | Some(("linkedin", "download"))
            | Some(("slack", "download"))
    )
}

/// Extra advice when pulling a staged download back failed.
///
/// `slack download` without `--file-index` writes a *directory* when the
/// message has several files; only single files are pulled back.
pub fn download_failure_hint(args: &[String]) -> Option<&'static str> {
    let slack = matches!(proxy_command_verb(args), Some(("slack", "download")));
    let indexed = args
        .iter()
        .any(|a| a == "--file-index" || a.starts_with("--file-index="));
    (slack && !indexed).then_some(
        "in remote store mode a Slack message with several files is downloaded one file \
         at a time: pass --file-index N",
    )
}

fn proxy_command_verb(args: &[String]) -> Option<(&str, &str)> {
    let first = args.first().map(|s| s.as_str())?;
    let second = args.get(1).map(|s| s.as_str())?;
    Some((first, second))
}

fn shell_escape_path(path: &str) -> String {
    if path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
    {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (issue #155): `--out /dev/stdout` / `--out -` must not be
    /// staged into a file on the remote host; the bytes are streamed back on
    /// the proxied command's stdout instead.
    #[test]
    fn plan_streams_stdout_download_instead_of_staging() {
        for out in ["/dev/stdout", "-"] {
            for args in [
                vec!["whatsapp", "download", "m1", "--out", out],
                vec!["slack", "download", "m1", "--file-index", "0", "--out", out],
            ] {
                let args: Vec<String> = args.into_iter().map(String::from).collect();
                let plan = plan_proxy_file_transfer("/store", &args).unwrap();
                assert!(plan.download.is_none(), "{args:?}");
                let out_arg = plan
                    .args
                    .windows(2)
                    .find(|w| w[0] == "--out")
                    .map(|w| w[1].clone())
                    .unwrap();
                assert_eq!(out_arg, "/dev/stdout", "{args:?}");
            }
        }
    }

    /// `--out=/dev/stdout` (the form in the issue) is the same as `--out /dev/stdout`.
    #[test]
    fn plan_streams_stdout_download_with_equals_form() {
        let args: Vec<String> = ["whatsapp", "download", "m1", "--out=/dev/stdout"]
            .into_iter()
            .map(String::from)
            .collect();
        let plan = plan_proxy_file_transfer("/store", &args).unwrap();
        assert!(plan.download.is_none());
        assert_eq!(plan.args[3], "--out=/dev/stdout");
    }

    /// `--out=<path>` to a real file is staged and pulled back like `--out <path>`.
    #[test]
    fn plan_stages_download_with_equals_form() {
        let args: Vec<String> = ["whatsapp", "download", "m1", "--out=/tmp/photo.jpg"]
            .into_iter()
            .map(String::from)
            .collect();
        let plan = plan_proxy_file_transfer("/store", &args).unwrap();
        let download = plan.download.expect("staged download");
        assert_eq!(download.local_out, PathBuf::from("/tmp/photo.jpg"));
        assert!(download.remote_path.starts_with("/store/staging/"));
        assert_eq!(plan.args[3], format!("--out={}", download.remote_path));
    }

    #[test]
    fn detects_download_proxy_commands() {
        assert!(is_download_proxy_command(&[
            "gmail".into(),
            "attachment".into(),
            "m1".into(),
            "a1".into(),
            "--out".into(),
            "/tmp/x".into(),
        ]));
        assert!(is_download_proxy_command(&[
            "whatsapp".into(),
            "download".into(),
            "m1".into(),
            "--out".into(),
            "/tmp/x".into(),
        ]));
        assert!(!is_download_proxy_command(&[
            "send".into(),
            "--via".into(),
            "gmail".into(),
            "--file".into(),
            "/tmp/x".into(),
        ]));
    }

    #[test]
    fn plan_rewrites_hook_prompt_file_for_upload() {
        let tmp = std::env::temp_dir().join(format!("void-proxy-prompt-{}", Uuid::new_v4()));
        std::fs::write(&tmp, b"triage slack").unwrap();

        let plan = plan_proxy_file_transfer(
            "~/.local/share/void",
            &[
                "hook".into(),
                "create".into(),
                "--name".into(),
                "slack-triage".into(),
                "--prompt-file".into(),
                tmp.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();

        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].local_path, tmp);
        let prompt_arg = plan
            .args
            .windows(2)
            .find(|w| w[0] == "--prompt-file")
            .map(|w| w[1].clone())
            .unwrap();
        assert_eq!(prompt_arg, plan.uploads[0].remote_path);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn plan_rewrites_file_for_upload() {
        let tmp = std::env::temp_dir().join(format!("void-proxy-upload-{}", Uuid::new_v4()));
        std::fs::write(&tmp, b"hi").unwrap();

        let plan = plan_proxy_file_transfer(
            "~/.local/share/void",
            &[
                "send".into(),
                "--via".into(),
                "gmail".into(),
                "--to".into(),
                "a@b.com".into(),
                "--message".into(),
                "hi".into(),
                "--file".into(),
                tmp.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();

        assert_eq!(plan.uploads.len(), 1);
        assert!(plan.uploads[0]
            .remote_path
            .starts_with("~/.local/share/void/staging/"));
        assert!(plan.download.is_none());
        let file_arg = plan
            .args
            .windows(2)
            .find(|w| w[0] == "--file")
            .map(|w| w[1].clone())
            .unwrap();
        assert_eq!(file_arg, plan.uploads[0].remote_path);

        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn plan_keeps_original_basename_in_unique_staging_dir() {
        let dir = std::env::temp_dir().join(format!("void-proxy-name-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("report.pdf");
        std::fs::write(&a, b"a").unwrap();
        let args = vec!["--file".to_string(), a.to_string_lossy().into_owned()];

        let first = plan_proxy_file_transfer("/store", &args).unwrap();
        let second = plan_proxy_file_transfer("/store", &args).unwrap();

        let upload = &first.uploads[0];
        assert!(upload.remote_path.ends_with("/report.pdf"));
        assert!(upload.remote_dir().starts_with("/store/staging/"));
        assert_ne!(upload.remote_dir(), "/store/staging");
        assert_ne!(upload.remote_dir(), second.uploads[0].remote_dir());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_rewrites_each_repeated_file_for_upload() {
        let dir = std::env::temp_dir().join(format!("void-proxy-multi-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.pdf");
        let b = dir.join("b.png");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let plan = plan_proxy_file_transfer(
            "~/.local/share/void",
            &[
                "gmail".into(),
                "draft".into(),
                "create".into(),
                "--file".into(),
                a.to_string_lossy().into_owned(),
                "--file".into(),
                b.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();

        assert_eq!(plan.uploads.len(), 2);
        assert_eq!(plan.uploads[0].local_path, a);
        assert_eq!(plan.uploads[1].local_path, b);
        let file_args: Vec<&String> = plan
            .args
            .windows(2)
            .filter(|w| w[0] == "--file")
            .map(|w| &w[1])
            .collect();
        assert_eq!(
            file_args,
            [&plan.uploads[0].remote_path, &plan.uploads[1].remote_path]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_rewrites_out_for_download() {
        let plan = plan_proxy_file_transfer(
            "~/.local/share/void",
            &[
                "gmail".into(),
                "attachment".into(),
                "m1".into(),
                "a1".into(),
                "--out".into(),
                "~/Downloads/file.pdf".into(),
            ],
        )
        .unwrap();

        assert!(plan.uploads.is_empty());
        let download = plan.download.as_ref().unwrap();
        assert!(download
            .remote_path
            .starts_with("~/.local/share/void/staging/"));
        assert_eq!(download.local_out, expand_tilde("~/Downloads/file.pdf"));
        let out_arg = plan
            .args
            .windows(2)
            .find(|w| w[0] == "--out")
            .map(|w| w[1].clone())
            .unwrap();
        assert_eq!(out_arg, download.remote_path);
    }

    #[test]
    fn plan_errors_when_local_file_missing() {
        let err = plan_proxy_file_transfer(
            "~/.local/share/void",
            &[
                "reply".into(),
                "m1".into(),
                "--message".into(),
                "hi".into(),
                "--file".into(),
                "/no/such/file.pdf".into(),
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("local file not found"));
    }

    #[test]
    fn plan_rewrites_download_for_all_connectors() {
        for (verb, sub) in [
            ("gmail", "attachment"),
            ("whatsapp", "download"),
            ("telegram", "download"),
            ("linkedin", "download"),
        ] {
            let plan = plan_proxy_file_transfer(
                "/store",
                &[
                    verb.into(),
                    sub.into(),
                    "m1".into(),
                    "--out".into(),
                    "/tmp/out.bin".into(),
                ],
            )
            .unwrap();
            assert!(
                plan.download.is_some(),
                "{verb} {sub} should stage download"
            );
        }
    }

    /// `--file=<path>` is uploaded exactly like `--file <path>`.
    #[test]
    fn plan_uploads_equals_form_like_spaced_form() {
        let tmp = std::env::temp_dir().join(format!("void-proxy-eq-{}", Uuid::new_v4()));
        std::fs::write(&tmp, b"x").unwrap();
        let path = tmp.to_string_lossy().into_owned();

        for (flag, args) in [
            ("--file", vec!["send".to_string(), format!("--file={path}")]),
            (
                "--prompt-file",
                vec![
                    "hook".into(),
                    "create".into(),
                    format!("--prompt-file={path}"),
                ],
            ),
        ] {
            let plan = plan_proxy_file_transfer("/store", &args).unwrap();
            assert_eq!(plan.uploads.len(), 1, "{args:?}");
            assert_eq!(plan.uploads[0].local_path, tmp);
            assert_eq!(
                plan.args.last().unwrap(),
                &format!("{flag}={}", plan.uploads[0].remote_path)
            );
        }
        let missing = plan_proxy_file_transfer("/store", &["--file=/no/such/file".into()]);
        assert!(missing.is_err());
        // `--prompt-file=-` reads the caller's stdin, which is forwarded.
        let stdin = plan_proxy_file_transfer("/store", &["--prompt-file=-".into()]).unwrap();
        assert!(stdin.uploads.is_empty());
        let _ = std::fs::remove_file(tmp);
    }

    /// `slack download --out <path>` is staged and pulled back like the others.
    #[test]
    fn plan_stages_slack_download() {
        let args: Vec<String> = [
            "slack",
            "download",
            "m1",
            "--file-index",
            "0",
            "--out",
            "/tmp/a.pdf",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let plan = plan_proxy_file_transfer("/store", &args).unwrap();
        let download = plan.download.expect("staged");
        assert_eq!(download.local_out, PathBuf::from("/tmp/a.pdf"));
        assert!(download_failure_hint(&args).is_none());
        assert!(download_failure_hint(&args[..3]).is_some());
    }

    #[test]
    fn plan_rewrites_gmail_draft_create_file() {
        let tmp = std::env::temp_dir().join(format!("void-proxy-draft-{}", Uuid::new_v4()));
        std::fs::write(&tmp, b"draft").unwrap();

        let plan = plan_proxy_file_transfer(
            "/store",
            &[
                "gmail".into(),
                "draft".into(),
                "create".into(),
                "--to".into(),
                "a@b.com".into(),
                "--subject".into(),
                "s".into(),
                "--body".into(),
                "b".into(),
                "--file".into(),
                tmp.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();

        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].local_path, tmp);
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn plan_preserves_unrelated_args() {
        let plan = plan_proxy_file_transfer(
            "/store",
            &[
                "gmail".into(),
                "attachment".into(),
                "m1".into(),
                "a1".into(),
                "--connection".into(),
                "work@gmail".into(),
                "--out".into(),
                "/tmp/x".into(),
            ],
        )
        .unwrap();
        assert!(plan
            .args
            .windows(2)
            .any(|w| w[0] == "--connection" && w[1] == "work@gmail"));
    }

    #[test]
    fn shell_escape_path_quotes_spaces() {
        assert_eq!(
            shell_escape_path("/path/with spaces/file"),
            "'/path/with spaces/file'"
        );
    }
}
