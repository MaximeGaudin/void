use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::config::expand_tilde;
use crate::error::ConfigError;

use super::remote::{shell_quote, SshTarget, REMOTE_PATH_PREFIX};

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

/// Upload every staged file (one SSH session each). If one fails, the
/// directories already created are removed before the error is returned.
pub fn upload_all(ssh: &SshTarget, uploads: &[StagedUpload]) -> Result<(), ConfigError> {
    for (i, upload) in uploads.iter().enumerate() {
        if let Err(e) = ssh.upload(&upload.local_path, &upload.remote_path) {
            let dirs: Vec<String> = uploads[..=i]
                .iter()
                .map(|u| u.remote_dir().to_string())
                .collect();
            cleanup_remote_staging(ssh, &dirs);
            return Err(e);
        }
    }
    Ok(())
}

/// The single shell line that runs a proxied command on the server.
///
/// It runs `void` from the remote `PATH` against the remote config and
/// store, creates the staging directory a download needs, and removes the
/// staged uploads when the command ends (even when it is interrupted) and a
/// failed download's file. The command's own exit code is the script's.
pub fn proxied_command_script(
    remote_config_path: &str,
    remote_store_path: &str,
    plan: &ProxyFileTransferPlan,
) -> String {
    let command = void_command(remote_config_path, remote_store_path, &plan.args);

    let mut script = format!("{REMOTE_PATH_PREFIX}; ");
    if !plan.uploads.is_empty() {
        let dirs = plan
            .uploads
            .iter()
            .map(|u| shell_quote(u.remote_dir()))
            .collect::<Vec<_>>()
            .join(" ");
        script.push_str(&format!(
            "trap 'rm -rf {}' EXIT HUP INT TERM; ",
            dirs.replace('\'', "'\\''")
        ));
    }
    if let Some(download) = &plan.download {
        script.push_str(&format!(
            "(umask 077; mkdir -p {}) || exit 1; ",
            shell_quote(parent_dir(&download.remote_path))
        ));
    }
    script.push_str(&format!("{command}; rc=$?; "));
    if let Some(download) = &plan.download {
        script.push_str(&format!(
            "[ $rc -eq 0 ] || rm -rf {}; ",
            shell_quote(&download.remote_path)
        ));
    }
    script.push_str("exit $rc");
    script
}

/// The server's `void`, on its own store, with `args`.
fn void_command(remote_config_path: &str, remote_store_path: &str, args: &[String]) -> String {
    let globals = [
        "void",
        "--config",
        remote_config_path,
        "--local-store",
        "--store",
        remote_store_path,
    ];
    globals
        .into_iter()
        .chain(args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shell line of a command that lasts: `void` takes the place of the shell, so
/// that nothing stands between it and the end of the connection.
pub fn streamed_command_script(
    remote_config_path: &str,
    remote_store_path: &str,
    args: &[String],
) -> String {
    let command = void_command(remote_config_path, remote_store_path, args);
    format!("{REMOTE_PATH_PREFIX}; exec {command}")
}

/// Pull a staged download back to its local `--out` path and delete it on
/// the server (one SSH session).
pub fn execute_proxy_download(
    ssh: &SshTarget,
    download: &StagedDownload,
) -> Result<(), ConfigError> {
    ssh.download(&download.remote_path, &download.local_out, true)
}

/// Remove staged paths on the server in one SSH session (best effort).
///
/// Every path is one void generated under `<store>/staging/<uuid>…`, so a
/// recursive remove is safe.
pub fn cleanup_remote_staging(ssh: &SshTarget, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let quoted = paths
        .iter()
        .map(|p| shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = ssh.run_remote(&format!("rm -rf {quoted}"));
}

impl StagedUpload {
    /// The per-upload directory created under `staging/` for this file.
    pub fn remote_dir(&self) -> &str {
        parent_dir(&self.remote_path)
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

/// Whether `out` is where a client asked for the download it will pull back,
/// one file (see [`staging_path`]).
pub fn is_staged_download(out: &str) -> bool {
    let mut parts = out.rsplit('/');
    let name = parts.next().unwrap_or_default();
    let id = name.get(..36).filter(|_| name[36..].starts_with('-'));
    parts.next() == Some("staging") && id.is_some_and(|id| Uuid::parse_str(id).is_ok())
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
            | Some(("download", _))
    )
}

/// Extra advice when pulling a staged download back failed.
///
/// `slack download` without `--file-index` writes a *directory* when the
/// message has several files; only single files are pulled back.
pub fn download_failure_hint(args: &[String]) -> Option<&'static str> {
    let slack = matches!(
        proxy_command_verb(args),
        Some(("slack", "download")) | Some(("download", _))
    );
    let indexed = args.iter().any(|a| {
        ["--file-index", "--index"]
            .iter()
            .any(|f| a == f || a.starts_with(&format!("{f}=")))
    });
    (slack && !indexed).then_some(
        "in remote store mode a message with several files is downloaded one file \
         at a time: pass --index N",
    )
}

fn proxy_command_verb(args: &[String]) -> Option<(&str, &str)> {
    let first = args.first().map(|s| s.as_str())?;
    let second = args.get(1).map(|s| s.as_str())?;
    Some((first, second))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_download_out_is_staged_and_pulled_back() {
        let args: Vec<String> = ["download", "m1", "--index", "0", "--out", "/tmp/x.pdf"]
            .into_iter()
            .map(String::from)
            .collect();
        let plan = plan_proxy_file_transfer("/store", &args).unwrap();
        assert!(plan.download.is_some());
        assert!(download_failure_hint(&["download".into(), "m1".into()]).is_some());
        assert!(download_failure_hint(&args).is_none());
    }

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
        assert!(is_staged_download(&download.remote_path));
        assert!(!is_staged_download("/store/staging/photo.jpg"));
        assert!(!is_staged_download("/tmp/photo.jpg"));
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
}
