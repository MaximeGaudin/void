//! Self-update: download and install the latest GitHub release binary.

use std::path::Path;
use std::time::Duration;

use clap::Args;
use sha2::{Digest, Sha256};

use crate::commands::setup::prompt::{back_is_no, confirm_default_yes};
use crate::ui::{self, say, UiArgs};

const GITHUB_API_BASE: &str = "https://api.github.com";
const CHECKSUMS_ASSET_NAME: &str = "checksums.txt";
/// Raw Ed25519 signature of `checksums.txt`, made by the release workflow
/// when the `RELEASE_SIGNING_KEY` secret is set.
const SIGNATURE_ASSET_NAME: &str = "checksums.txt.sig";

/// Hex of the raw 32-byte Ed25519 public key that signs `checksums.txt`.
///
/// `None` until the maintainer provisions a signing key (see SECURITY.md,
/// "Release signing"); while it is `None` only the checksum is verified.
/// Once set, every update requires a valid `checksums.txt.sig`, so an
/// attacker who can replace release assets can no longer forge both the
/// archive and its checksum.
const RELEASE_SIGNING_PUBLIC_KEY: Option<&str> = None;

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Only check whether a newer version is available; do not install it
    #[arg(long)]
    pub check: bool,
    /// Install without prompting for confirmation
    #[arg(long, short = 'y')]
    pub yes: bool,
    #[command(flatten)]
    pub(crate) ui: UiArgs,
}

#[derive(Debug, serde::Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, serde::Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// `owner/repo`, parsed from this crate's `repository` URL so it can't drift
/// from the actual GitHub project.
fn repo_slug() -> &'static str {
    env!("CARGO_PKG_REPOSITORY")
        .trim_end_matches('/')
        .rsplit("github.com/")
        .next()
        .unwrap_or("MaximeGaudin/void")
}

fn http_client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("void-cli/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()?)
}

async fn fetch_latest_release(timeout: Duration) -> anyhow::Result<GithubRelease> {
    let url = format!("{GITHUB_API_BASE}/repos/{}/releases/latest", repo_slug());
    let release = http_client(timeout)?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json::<GithubRelease>()
        .await?;
    Ok(release)
}

/// Best-effort "a newer version exists" check for `void doctor`. Never blocks
/// long or fails the caller — a network hiccup just means no note is printed.
pub async fn check_for_update() -> Option<String> {
    check_newer_than(env!("CARGO_PKG_VERSION")).await
}

/// Same check against an arbitrary "current" version, for checking a remote
/// host's `void` (over cached `void remote status` output) rather than this
/// local build.
pub async fn check_newer_than(current: &str) -> Option<String> {
    let release = fetch_latest_release(Duration::from_secs(2)).await.ok()?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    is_newer(&latest, current).then_some(latest)
}

/// Parses `[v]major.minor[.patch][-pre][+build]` into a comparable key.
/// The last field is `true` for a final release, so `0.13.0` sorts after
/// `0.13.0-rc1` (an rc build is told when the final is out). Unparseable
/// input (including numeric overflow) can't be compared, so callers treat it
/// as "not newer" rather than nagging on garbled version strings.
fn parse_semver(version: &str) -> Option<(u64, u64, u64, bool)> {
    let version = version.trim().trim_start_matches('v');
    let without_build = version.split('+').next().unwrap_or(version);
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre.is_none()))
}

/// Whether `candidate` is a strictly newer release than `current`. A locally
/// built binary that is *ahead* of the latest published release (e.g. built
/// from `main` before tagging) must not be reported as outdated, so this is
/// a real version compare, not a string inequality.
fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

/// Whether `exe_path` lives inside a Homebrew/Linuxbrew Cellar (i.e. this
/// `void` was installed with `brew install` — the README's recommended macOS
/// path). Homebrew tracks the exact bytes it put there; overwriting them in
/// place leaves `brew` unaware of the swap, corrupting its bookkeeping on the
/// next `brew upgrade`/`uninstall`. Detected generically via the `Cellar`
/// path component so it also covers Linuxbrew, not just `/opt/homebrew`.
fn is_homebrew_managed(exe_path: &std::path::Path) -> bool {
    exe_path.components().any(|c| c.as_os_str() == "Cellar")
}

/// The real file behind `path`. On macOS `current_exe()` returns the path the
/// process was launched through, so Homebrew's `<prefix>/bin/void` symlink is
/// not resolved into the Cellar; canonicalise before checking or replacing.
fn resolve_exe(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// This process's executable with symlinks resolved.
fn current_exe_resolved() -> anyhow::Result<std::path::PathBuf> {
    Ok(resolve_exe(&std::env::current_exe()?))
}

/// Best-effort Homebrew check for `void doctor`'s note, using this process's
/// own executable rather than a hypothetical path.
pub fn current_exe_is_homebrew_managed() -> bool {
    current_exe_resolved()
        .map(|p| is_homebrew_managed(&p))
        .unwrap_or(false)
}

fn platform_asset_name() -> Option<&'static str> {
    asset_name_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Maps a (OS, arch) pair to the matching artifact name from `release.yml`'s
/// build matrix. Kept as a pure function so every mapping is unit-testable
/// regardless of which platform runs the test.
fn asset_name_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("void-darwin-arm64.tar.gz"),
        ("macos", "x86_64") => Some("void-darwin-amd64.tar.gz"),
        ("linux", "x86_64") => Some("void-linux-amd64.tar.gz"),
        ("linux", "aarch64") => Some("void-linux-arm64.tar.gz"),
        ("windows", "x86_64") => Some("void-windows-amd64.zip"),
        _ => None,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Find `asset_name`'s expected hash in a `sha256sum`-style checksums file
/// (`<hash>  <filename>` per line, GNU or BSD `*`-binary-marker form).
fn find_checksum(checksums: &str, asset_name: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts
            .next()?
            .trim_start_matches('*')
            .trim_start_matches("./");
        (name == asset_name).then(|| hash.to_lowercase())
    })
}

/// A private scratch directory for the download, removed on drop.
///
/// Created inside the install directory (which must be writable anyway, and
/// keeps the final rename on one filesystem) with a random name, mode 0700,
/// and `create_dir` rather than `create_dir_all`, so a directory planted in
/// advance by another user can never be reused.
struct WorkDir(std::path::PathBuf);

impl WorkDir {
    fn create_in(parent: &Path) -> std::io::Result<Self> {
        let path = parent.join(format!(".void-update-{}", uuid::Uuid::new_v4().simple()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let hex = hex.trim();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Verify a downloaded archive before anything is written to disk.
///
/// Fails closed: a release without `checksums.txt` (or without an entry for
/// the asset) is refused, never installed with a warning. When a release
/// public key is pinned, `checksums.txt` must also carry a valid Ed25519
/// signature from that key.
fn verify_release(
    asset_name: &str,
    archive: &[u8],
    checksums: Option<&str>,
    signature: Option<&[u8]>,
    public_key_hex: Option<&str>,
) -> anyhow::Result<()> {
    let checksums = checksums.ok_or_else(|| {
        anyhow::anyhow!(
            "release has no {CHECKSUMS_ASSET_NAME}; refusing to install a binary that cannot be verified"
        )
    })?;
    if let Some(key_hex) = public_key_hex {
        let key = hex_decode(key_hex)
            .filter(|k| k.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("invalid pinned release public key"))?;
        let signature = signature.ok_or_else(|| {
            anyhow::anyhow!(
                "release has no {SIGNATURE_ASSET_NAME}; refusing to install an unsigned release"
            )
        })?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key)
            .verify(checksums.as_bytes(), signature)
            .map_err(|_| {
                anyhow::anyhow!("{CHECKSUMS_ASSET_NAME} signature does not match the release key")
            })?;
    }
    let expected = find_checksum(checksums, asset_name)
        .ok_or_else(|| anyhow::anyhow!("{CHECKSUMS_ASSET_NAME} has no entry for {asset_name}"))?;
    let mut hasher = Sha256::new();
    hasher.update(archive);
    let actual = hex_encode(&hasher.finalize());
    if actual != expected {
        anyhow::bail!("checksum mismatch for {asset_name}: expected {expected}, got {actual}");
    }
    Ok(())
}

async fn download_asset(
    client: &reqwest::Client,
    release: &GithubRelease,
    name: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(asset) = release.assets.iter().find(|a| a.name == name) else {
        return Ok(None);
    };
    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(Some(bytes.to_vec()))
}

fn extract_archive(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .status()
        .map_err(|e| {
            anyhow::anyhow!("failed to run `tar` to extract {}: {e}", archive.display())
        })?;
    if !status.success() {
        anyhow::bail!("`tar` failed to extract {}", archive.display());
    }
    Ok(())
}

/// The new binary copied next to the install target, ready to be renamed
/// over it. Copying it there first proves the directory is writable before
/// anything (the daemon) is stopped. Removed on drop unless installed.
struct StagedBinary(std::path::PathBuf);

impl StagedBinary {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedBinary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn stage_binary(new_bin: &Path, target: &Path) -> anyhow::Result<StagedBinary> {
    let dir = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve install directory"))?;
    let staged = StagedBinary(dir.join(format!(".void.tmp.{}", std::process::id())));
    std::fs::copy(new_bin, staged.path())
        .map_err(|e| anyhow::anyhow!("cannot write the new binary into {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))?;
        if cfg!(target_os = "macos") {
            let _ = std::process::Command::new("xattr")
                .arg("-cr")
                .arg(staged.path())
                .status();
        }
    }
    Ok(staged)
}

/// Whether `void --version` output names exactly `expected`.
fn version_output_matches(output: &str, expected: &str) -> bool {
    output
        .split_whitespace()
        .any(|tok| tok.trim_start_matches('v') == expected)
}

/// Run the staged binary once before it replaces the current one, so a
/// broken artifact (wrong architecture, truncated) never bricks the install.
fn check_binary_version(bin: &Path, expected: &str) -> anyhow::Result<()> {
    let out = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .map_err(|e| anyhow::anyhow!("the downloaded binary does not run: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !version_output_matches(&stdout, expected) {
        anyhow::bail!(
            "the downloaded binary reports `{}` instead of void {expected}; not installing it",
            stdout.trim()
        );
    }
    Ok(())
}

/// Replace `target` with the staged binary.
///
/// Unix allows renaming over a running process's file (it keeps the old
/// inode alive for the process using it); Windows does not allow overwriting
/// an open executable's *contents*, but does allow renaming it out of the
/// way first, which is the standard self-update trick on that platform. If
/// the copy then fails, the old executable is renamed back.
fn install_binary(staged: StagedBinary, target: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        std::fs::rename(staged.path(), target)?;
    }

    #[cfg(windows)]
    {
        let old = target.with_extension("exe.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old)?;
        if let Err(e) = std::fs::copy(staged.path(), target) {
            let _ = std::fs::remove_file(target);
            std::fs::rename(&old, target)?;
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&old);
    }

    drop(staged);
    Ok(())
}

/// How the running sync daemon was started, so `void update` can restart it
/// the same way.
#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonLaunch {
    connectors: Option<String>,
    allow_broken: bool,
    verbose: bool,
}

/// Read `--connectors`, `--allow-broken` and `--verbose` back from the
/// daemon's command line (`void [--verbose] ... sync --daemon-inner ...`).
fn daemon_launch_from_argv(argv: &[String]) -> DaemonLaunch {
    let mut launch = DaemonLaunch::default();
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--verbose" | "-v" => launch.verbose = true,
            "--allow-broken" => launch.allow_broken = true,
            "--connectors" => launch.connectors = iter.next().cloned(),
            other => {
                if let Some(v) = other.strip_prefix("--connectors=") {
                    launch.connectors = Some(v.to_string());
                }
            }
        }
    }
    launch
}

/// The live daemon's launch arguments, or `None` when no daemon runs (a stale
/// LOCK file left by a crash does not count).
fn running_daemon(store_path: &Path) -> Option<DaemonLaunch> {
    if !void_core::sync::daemon_running(store_path) {
        return None;
    }
    let pid = void_core::sync::daemon_pid(store_path)?;
    let argv: Vec<String> = sysinfo::System::new_all()
        .ok()
        .and_then(|sys| {
            sys.process(sysinfo::Pid::from_u32(pid)).map(|p| {
                p.cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            })
        })
        .unwrap_or_default();
    if argv.is_empty() {
        say!("[warn] could not read the daemon's arguments; it will restart with defaults");
    }
    Some(daemon_launch_from_argv(&argv))
}

fn restart_daemon(launch: &DaemonLaunch) -> anyhow::Result<()> {
    say!("Restarting sync daemon...");
    let sync_args = crate::commands::sync::SyncArgs {
        connectors: launch.connectors.clone(),
        daemon: false,
        // Under launchd or systemd one already runs, from the old binary.
        restart: true,
        clear: false,
        clear_connector: None,
        stop: false,
        status: false,
        allow_broken: launch.allow_broken,
        daemon_inner: false,
    };
    crate::commands::sync::daemonize(&sync_args, launch.verbose)
}

pub async fn run(args: &UpdateArgs) -> anyhow::Result<()> {
    ui::title("update");
    let current = env!("CARGO_PKG_VERSION");
    say!("Current version: {current}");

    let release = ui::busy(
        "Looking for the latest release…",
        fetch_latest_release(Duration::from_secs(10)),
    )
    .await?;
    let latest = release.tag_name.trim_start_matches('v').to_string();

    if latest == current {
        ui::done("Already up to date.");
        return Ok(());
    }
    if !is_newer(&latest, current) {
        say!(
            "Running {current}, which is newer than the latest published release ({latest}). Nothing to do."
        );
        return Ok(());
    }

    say!("New version available: {latest}");

    if is_homebrew_managed(&current_exe_resolved()?) {
        say!(
            "This void was installed via Homebrew. Run `brew upgrade void` instead of `void update`: \
             self-replacing a Homebrew-managed binary in place would leave `brew` thinking it still has \
             {current} installed, corrupting its bookkeeping on the next `brew upgrade`/`uninstall`."
        );
        return Ok(());
    }

    if args.check {
        say!("Run `void update` to install it.");
        return Ok(());
    }

    if !args.yes && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!(
            "stdin is not a terminal, so the update cannot be confirmed; re-run with `void update -y`"
        );
    }
    if !args.yes
        && !back_is_no(confirm_default_yes(&format!(
            "Update void {current} -> {latest}?"
        )))?
    {
        say!("Update cancelled.");
        return Ok(());
    }

    let asset_name = platform_asset_name().ok_or_else(|| {
        anyhow::anyhow!(
            "no prebuilt binary for this platform ({}-{})",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| anyhow::anyhow!("release {latest} has no asset named {asset_name}"))?;

    if !ui::styled() {
        eprintln!("Downloading {asset_name}...");
    }
    let client = http_client(Duration::from_secs(120))?;
    let download = async {
        let response = client.get(&asset.browser_download_url).send().await?;
        response.error_for_status()?.bytes().await
    };
    let archive_bytes = ui::busy(&format!("Downloading {asset_name}…"), download).await?;

    let checksums = download_asset(&client, &release, CHECKSUMS_ASSET_NAME)
        .await?
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let signature = match RELEASE_SIGNING_PUBLIC_KEY {
        Some(_) => download_asset(&client, &release, SIGNATURE_ASSET_NAME).await?,
        None => None,
    };
    verify_release(
        asset_name,
        &archive_bytes,
        checksums.as_deref(),
        signature.as_deref(),
        RELEASE_SIGNING_PUBLIC_KEY,
    )?;
    if RELEASE_SIGNING_PUBLIC_KEY.is_some() {
        ui::done("Signature and checksum verified.");
    } else {
        ui::done("Checksum verified.");
    }

    let install_dir = current_exe_resolved()?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve install directory"))?
        .to_path_buf();
    let work_dir = WorkDir::create_in(&install_dir).map_err(|e| {
        anyhow::anyhow!(
            "cannot create a work directory in {}: {e}",
            install_dir.display()
        )
    })?;
    let archive_path = work_dir.path().join(asset_name);
    std::fs::write(&archive_path, &archive_bytes)?;
    extract_archive(&archive_path, work_dir.path())?;

    let bin_name = if cfg!(windows) { "void.exe" } else { "void" };
    let extracted_bin = work_dir.path().join(bin_name);
    if !extracted_bin.exists() {
        anyhow::bail!("extracted archive did not contain {bin_name}");
    }

    // Everything that can fail without side effects happens first: stage the
    // new binary next to the target (proves the directory is writable) and
    // run it once. Only then is the daemon stopped.
    let target = current_exe_resolved()?;
    let staged = stage_binary(&extracted_bin, &target)?;
    check_binary_version(staged.path(), &latest)?;

    let daemon = running_daemon(&crate::context::store_path());
    if daemon.is_some() {
        crate::commands::sync::stop_daemon()?;
    }

    let installed = install_binary(staged, &target);
    drop(work_dir);
    if installed.is_ok() {
        ui::done(&format!("Updated to void {latest}."));
    }

    // Restart on every path: after a failed install the old binary is still
    // in place and must keep syncing.
    if let Some(launch) = daemon {
        if let Err(e) = restart_daemon(&launch) {
            say!("[warn] could not restart the sync daemon: {e}");
            say!("       Start it again with `void sync start --daemon`.");
        }
    }

    installed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_slug_parses_github_url() {
        assert_eq!(repo_slug(), "MaximeGaudin/void");
    }

    #[test]
    fn is_newer_only_true_for_a_strictly_greater_version() {
        assert!(is_newer("0.13.0", "0.12.1"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.12.1", "0.13.0"));
        assert!(!is_newer("0.13.0", "0.13.0"));
    }

    #[test]
    fn is_newer_ignores_pre_release_and_build_metadata() {
        assert!(is_newer("0.13.0", "0.12.1-rc1"));
        assert!(!is_newer("0.13.0+abc1234", "0.13.0"));
    }

    #[test]
    fn final_release_is_newer_than_its_release_candidate() {
        assert!(is_newer("0.13.0", "0.13.0-rc1"));
        assert!(!is_newer("0.13.0-rc1", "0.13.0"));
        assert!(!is_newer("0.13.0-rc2", "0.13.0-rc1"));
    }

    #[test]
    fn parse_semver_accepts_v_prefix_and_two_components() {
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3, true)));
        assert_eq!(parse_semver("1.2"), Some((1, 2, 0, true)));
        assert_eq!(parse_semver("1.2.3.4"), None);
        assert_eq!(parse_semver("99999999999999999999.0.0"), None);
        assert!(is_newer("v0.17.0", "0.16.0"));
    }

    #[test]
    fn find_checksum_handles_crlf_dot_slash_and_uppercase() {
        let checksums = "ABC123  ./void-linux-amd64.tar.gz\r\ndef456  void-darwin-arm64.tar.gz\r\n";
        assert_eq!(
            find_checksum(checksums, "void-linux-amd64.tar.gz").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            find_checksum(checksums, "void-darwin-arm64.tar.gz").as_deref(),
            Some("def456")
        );
    }

    #[test]
    fn is_newer_treats_unparseable_versions_as_not_newer() {
        assert!(!is_newer("not-a-version", "0.12.1"));
        assert!(!is_newer("0.13.0", "not-a-version"));
    }

    #[test]
    fn is_homebrew_managed_detects_cellar_on_macos_and_linuxbrew() {
        assert!(is_homebrew_managed(std::path::Path::new(
            "/opt/homebrew/Cellar/void/0.13.1/bin/void"
        )));
        assert!(is_homebrew_managed(std::path::Path::new(
            "/home/linuxbrew/.linuxbrew/Cellar/void/0.13.1/bin/void"
        )));
    }

    #[test]
    fn is_homebrew_managed_false_for_plain_installs() {
        assert!(!is_homebrew_managed(std::path::Path::new(
            "/Users/mgaudin/bin/void"
        )));
        assert!(!is_homebrew_managed(std::path::Path::new(
            "/usr/local/bin/void"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_detected_through_bin_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Cellar/void/1.0.0/bin");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("void"), b"bin").unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let link = dir.path().join("bin/void");
        std::os::unix::fs::symlink(real.join("void"), &link).unwrap();

        assert!(!is_homebrew_managed(&link));
        assert!(is_homebrew_managed(&resolve_exe(&link)));
    }

    #[test]
    fn work_dir_is_private_random_and_removed_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let wd = WorkDir::create_in(parent.path()).unwrap();
        let path = wd.path().to_path_buf();
        assert!(path.starts_with(parent.path()));
        assert_ne!(
            path.file_name().unwrap().to_string_lossy(),
            format!("void-update-{}", std::process::id())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let other = WorkDir::create_in(parent.path()).unwrap();
        assert_ne!(other.path(), path.as_path());
        drop(wd);
        assert!(!path.exists());
    }

    #[test]
    fn daemon_launch_reads_connectors_allow_broken_and_verbose() {
        let argv: Vec<String> = [
            "/bin/void",
            "--verbose",
            "--config",
            "/c.toml",
            "sync",
            "--daemon-inner",
            "--connectors",
            "slack,gmail",
            "--allow-broken",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            daemon_launch_from_argv(&argv),
            DaemonLaunch {
                connectors: Some("slack,gmail".into()),
                allow_broken: true,
                verbose: true,
            }
        );
        let plain: Vec<String> = ["void", "sync", "--daemon-inner", "--connectors=slack"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            daemon_launch_from_argv(&plain),
            DaemonLaunch {
                connectors: Some("slack".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn stale_lock_is_not_a_running_daemon() {
        let store = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("LOCK"), "pid=4294967").unwrap();
        assert_eq!(running_daemon(store.path()), None);
    }

    #[test]
    fn version_output_must_name_the_expected_version() {
        assert!(version_output_matches("void 0.17.0\n", "0.17.0"));
        assert!(!version_output_matches("void 0.16.0\n", "0.17.0"));
        assert!(!version_output_matches("void 0.17.01\n", "0.17.0"));
    }

    #[test]
    fn install_replaces_target_and_removes_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("void");
        std::fs::write(&target, b"old").unwrap();
        let new_bin = dir.path().join("new");
        std::fs::write(&new_bin, b"new").unwrap();

        let staged = stage_binary(&new_bin, &target).unwrap();
        let staged_path = staged.path().to_path_buf();
        install_binary(staged, &target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!staged_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn staging_into_readonly_dir_fails_and_keeps_original() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir(&bin_dir).unwrap();
        let target = bin_dir.join("void");
        std::fs::write(&target, b"old").unwrap();
        let new_bin = dir.path().join("new");
        std::fs::write(&new_bin, b"new").unwrap();
        std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = stage_binary(&new_bin, &target);

        std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if is_root() {
            return; // root ignores directory permissions
        }
        assert!(result.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
    }

    #[cfg(unix)]
    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    const ASSET: &str = "void-linux-amd64.tar.gz";

    fn checksums_for(archive: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(archive);
        format!("{}  {ASSET}\n", hex_encode(&hasher.finalize()))
    }

    fn keypair() -> (ring::signature::Ed25519KeyPair, String) {
        use ring::signature::KeyPair;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let hex = hex_encode(kp.public_key().as_ref());
        (kp, hex)
    }

    #[test]
    fn verify_release_refuses_missing_checksums() {
        let err = verify_release(ASSET, b"bin", None, None, None).unwrap_err();
        assert!(err.to_string().contains("refusing"), "{err}");
    }

    #[test]
    fn verify_release_checksum_only_when_no_key_pinned() {
        let sums = checksums_for(b"bin");
        assert!(verify_release(ASSET, b"bin", Some(&sums), None, None).is_ok());
        assert!(verify_release(ASSET, b"tampered", Some(&sums), None, None).is_err());
        assert!(verify_release("other.zip", b"bin", Some(&sums), None, None).is_err());
    }

    #[test]
    fn verify_release_with_pinned_key() {
        let (kp, key_hex) = keypair();
        let sums = checksums_for(b"bin");
        let sig = kp.sign(sums.as_bytes());

        assert!(verify_release(
            ASSET,
            b"bin",
            Some(&sums),
            Some(sig.as_ref()),
            Some(&key_hex)
        )
        .is_ok());
        // Tampered archive.
        assert!(verify_release(
            ASSET,
            b"evil",
            Some(&sums),
            Some(sig.as_ref()),
            Some(&key_hex)
        )
        .is_err());
        // Tampered checksums (attacker recomputed them for their archive).
        let forged = checksums_for(b"evil");
        assert!(verify_release(
            ASSET,
            b"evil",
            Some(&forged),
            Some(sig.as_ref()),
            Some(&key_hex)
        )
        .is_err());
        // Missing signature.
        assert!(verify_release(ASSET, b"bin", Some(&sums), None, Some(&key_hex)).is_err());
        // Signature from another key.
        let (other, _) = keypair();
        let other_sig = other.sign(sums.as_bytes());
        assert!(verify_release(
            ASSET,
            b"bin",
            Some(&sums),
            Some(other_sig.as_ref()),
            Some(&key_hex)
        )
        .is_err());
    }

    // A Windows checkout may turn the workflows' line endings into CRLF:
    // normalise so the multi-line assertions hold on every OS.
    static RELEASE_YML: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        include_str!("../../../../.github/workflows/release.yml").replace("\r\n", "\n")
    });
    static CI_YML: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        include_str!("../../../../.github/workflows/ci.yml").replace("\r\n", "\n")
    });

    #[test]
    fn workflows_pin_every_action_to_a_commit_sha() {
        for (name, yml) in [
            ("release.yml", RELEASE_YML.as_str()),
            ("ci.yml", CI_YML.as_str()),
        ] {
            for line in yml
                .lines()
                .filter(|l| l.trim_start().starts_with("- uses:"))
            {
                let reference = line.split('@').nth(1).unwrap_or("");
                let sha = reference.split_whitespace().next().unwrap_or("");
                assert!(
                    sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                    "{name}: action not pinned to a commit SHA: {line}"
                );
            }
        }
    }

    #[test]
    fn release_workflow_never_interpolates_inputs_into_scripts() {
        for line in RELEASE_YML.lines().filter(|l| l.contains("inputs.")) {
            let t = line.trim();
            assert!(
                t == "TAG: ${{ inputs.tag }}" || t == "ref: refs/tags/${{ inputs.tag }}",
                "inputs used outside env/ref: {line}"
            );
        }
    }

    #[test]
    fn release_workflow_is_gated_locked_and_least_privilege() {
        assert!(RELEASE_YML.contains("permissions: {}"));
        assert!(RELEASE_YML.contains("cargo build --release --locked"));
        assert!(RELEASE_YML.contains("cargo test --locked"));
        assert!(RELEASE_YML.contains("needs: verify"));
        assert!(!RELEASE_YML.contains("--clobber"));
        assert!(!RELEASE_YML.contains("rust-cache"));
        assert!(CI_YML.contains("permissions:\n  contents: read"));
    }

    #[test]
    fn release_matrix_produces_every_update_asset() {
        for (os, arch) in [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("windows", "x86_64"),
        ] {
            let asset = asset_name_for(os, arch).unwrap();
            let stem = asset.trim_end_matches(".tar.gz").trim_end_matches(".zip");
            assert!(
                RELEASE_YML.contains(&format!("artifact: {stem}\n")),
                "release.yml does not build {asset}"
            );
        }
    }

    #[test]
    fn asset_name_matches_release_yml_matrix() {
        assert_eq!(
            asset_name_for("macos", "aarch64"),
            Some("void-darwin-arm64.tar.gz")
        );
        assert_eq!(
            asset_name_for("macos", "x86_64"),
            Some("void-darwin-amd64.tar.gz")
        );
        assert_eq!(
            asset_name_for("linux", "x86_64"),
            Some("void-linux-amd64.tar.gz")
        );
        assert_eq!(
            asset_name_for("linux", "aarch64"),
            Some("void-linux-arm64.tar.gz")
        );
        assert_eq!(
            asset_name_for("windows", "x86_64"),
            Some("void-windows-amd64.zip")
        );
        assert_eq!(asset_name_for("freebsd", "x86_64"), None);
    }

    #[test]
    fn find_checksum_matches_gnu_and_bsd_formats() {
        let checksums = "abc123  void-linux-amd64.tar.gz\ndef456 *void-darwin-arm64.tar.gz\n";
        assert_eq!(
            find_checksum(checksums, "void-linux-amd64.tar.gz").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            find_checksum(checksums, "void-darwin-arm64.tar.gz").as_deref(),
            Some("def456")
        );
        assert_eq!(find_checksum(checksums, "void-windows-amd64.zip"), None);
    }

    #[test]
    fn hex_encode_matches_known_sha256() {
        let mut hasher = Sha256::new();
        hasher.update(b"");
        assert_eq!(
            hex_encode(&hasher.finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
