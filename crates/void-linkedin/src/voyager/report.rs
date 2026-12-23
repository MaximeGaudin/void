//! What the checks of [`super::contract`] found, kept next to the cookies
//! file so that `void doctor` and `void inbox` can show it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use super::contract::{Issue, Severity};
use super::shape::shape;

const NOTICE_DAYS: i64 = 7;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiReport {
    /// Findings of another version of void say nothing about this one.
    version: String,
    /// By response, field and problem.
    findings: BTreeMap<String, Finding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Finding {
    endpoint: String,
    severity: Severity,
    first_seen: i64,
    last_seen: i64,
}

impl ApiReport {
    pub fn load(cookies_file: &Path) -> Self {
        std::fs::read_to_string(sidecar(cookies_file, "api.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .filter(|report| report.version == VERSION)
            .unwrap_or_default()
    }

    pub fn is_breaking(&self) -> bool {
        let breaking = |f: &Finding| f.severity == Severity::Breaking;
        self.findings.values().any(breaking)
    }

    /// One line for the user, or `None` when LinkedIn answers as expected.
    pub fn warning(&self) -> Option<String> {
        let breaking = self.is_breaking();
        let shown: Vec<_> = self
            .findings
            .iter()
            .filter(|(_, f)| (f.severity == Severity::Breaking) == breaking)
            .map(|(key, _)| key.as_str())
            .collect();
        let first = shown.first()?;
        let more = match shown.len() {
            1 => String::new(),
            n => format!(" (+{} more)", n - 1),
        };
        Some(if breaking {
            format!(
                "LinkedIn changed its API, messages, comments or invitations may be missing until void is updated: \
                 {first}{more}"
            )
        } else {
            format!("LinkedIn's API changed slightly, messages are still read: {first}{more}")
        })
    }

    /// Record the check of one response. `conclusive` is false when it held
    /// nothing to check. Returns the findings that are new.
    fn update(
        &mut self,
        endpoint: &str,
        issues: &[Issue],
        conclusive: bool,
        now: i64,
    ) -> Vec<String> {
        let current: BTreeMap<_, _> = issues
            .iter()
            .map(|i| (format!("{endpoint}: {} {}", i.path, i.problem), i.severity))
            .collect();
        self.findings.retain(|key, f| {
            current.contains_key(key)
                || match f.severity {
                    Severity::Breaking => f.endpoint != endpoint || !conclusive,
                    // Tied to some messages only: absent from the next page.
                    Severity::Notice => now - f.last_seen < NOTICE_DAYS * 86_400,
                }
        });
        let mut new = Vec::new();
        for (key, severity) in current {
            self.findings
                .entry(key.clone())
                .and_modify(|f| f.last_seen = now)
                .or_insert_with(|| {
                    new.push(key);
                    Finding {
                        endpoint: endpoint.to_string(),
                        severity,
                        first_seen: now,
                        last_seen: now,
                    }
                });
        }
        new
    }
}

/// Records checks and the shape of the responses that failed them.
pub(super) struct Recorder {
    cookies_file: Option<PathBuf>,
    /// Save the shape of every response here, for new fixtures.
    pub(super) capture_dir: Option<PathBuf>,
    pub(super) report: ApiReport,
}

impl Recorder {
    pub(super) fn new(cookies_file: Option<&Path>) -> Self {
        let mut report = cookies_file.map(ApiReport::load).unwrap_or_default();
        report.version = VERSION.to_string();
        Self {
            cookies_file: cookies_file.map(Path::to_path_buf),
            capture_dir: None,
            report,
        }
    }

    pub(super) fn capture(&self, endpoint: &str, response: &Value) {
        if let Some(dir) = &self.capture_dir {
            write_json(&dir.join(format!("{endpoint}.json")), &shape(response));
        }
    }

    /// `response` is only given when it may have to be saved.
    pub(super) fn record(
        &mut self,
        endpoint: &str,
        issues: &[Issue],
        conclusive: bool,
        response: Option<&Value>,
    ) {
        let now = chrono::Utc::now().timestamp();
        let new = self.report.update(endpoint, issues, conclusive, now);
        for finding in &new {
            warn!(finding, "LinkedIn's API is not what void expects");
        }
        if let Some(file) = &self.cookies_file {
            write_json(&sidecar(file, "api.json"), &self.report);
            if let Some(response) = response.filter(|_| !new.is_empty()) {
                let name = format!("shape.{endpoint}.json");
                write_json(&sidecar(file, &name), &shape(response));
            }
        }
        if !new.is_empty() {
            if let Some(warning) = self.report.warning() {
                void_core::status!("[linkedin] ⚠ {warning}");
            }
        }
    }
}

/// Every file void may keep next to a cookies file, in a fixed order.
pub fn sidecar_files(cookies_file: &Path) -> Vec<PathBuf> {
    [
        "renewed.json",
        "limits.json",
        "api.json",
        "pending.json",
        "shape.me.json",
        "shape.conversations.json",
        "shape.messages.json",
        "shape.previous_messages.json",
        "shape.older_conversations.json",
        "shape.other_conversations.json",
        "shape.archived_conversations.json",
        "shape.posts.json",
        "shape.comments.json",
        "shape.invitations.json",
        "limits.lock",
    ]
    .iter()
    .map(|suffix| sidecar(cookies_file, suffix))
    .collect()
}

pub(super) fn sidecar(cookies_file: &Path, suffix: &str) -> PathBuf {
    let mut name = cookies_file.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Write a file that other processes may be reading: they see it as it was, or
/// as it becomes, never a part of it.
pub(super) fn replace_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, content).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn write_json(path: &Path, value: &impl Serialize) {
    let written = serde_json::to_vec_pretty(value)
        .map_err(std::io::Error::from)
        .and_then(|json| replace_file(path, &json));
    if let Err(e) = written {
        warn!(path = %path.display(), error = %e, "cannot save the LinkedIn API check");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(severity: Severity, path: &str) -> Issue {
        Issue::new(severity, path, "missing")
    }

    #[test]
    fn a_finding_is_new_once_and_breaking_ones_end_with_a_good_response() {
        let mut r = ApiReport::default();
        let broken = [issue(Severity::Breaking, "entityUrn")];
        assert_eq!(r.update("messages", &broken, true, 0).len(), 1);
        assert!(r.update("messages", &broken, true, 1).is_empty());
        assert!(r.is_breaking());
        // Neither another endpoint nor an empty page proves it is over.
        r.update("conversations", &[], true, 2);
        r.update("messages", &[], false, 3);
        assert!(r.warning().unwrap().contains("messages: entityUrn missing"));
        r.update("messages", &[], true, 4);
        assert!(r.warning().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn a_reader_never_sees_a_part_of_a_file() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.json");
        replace_file(&path, b"before").unwrap();
        let mut reader = std::fs::File::open(&path).unwrap();
        replace_file(&path, b"after").unwrap();
        let mut seen = String::new();
        reader.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "before");
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn notices_last_a_week() {
        let mut r = ApiReport::default();
        r.update("messages", &[issue(Severity::Notice, "x")], true, 0);
        r.update("messages", &[], true, 86_400);
        assert!(!r.is_breaking());
        assert!(r.warning().unwrap().contains("still read"));
        r.update("messages", &[], true, NOTICE_DAYS * 86_400);
        assert!(r.warning().is_none());
    }

    #[test]
    fn the_report_is_saved_for_other_processes_of_the_same_version() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cookies.txt");
        let mut recorder = Recorder::new(Some(&file));
        let response = serde_json::json!({"body": {"text": "secret"}});
        let issues = [issue(Severity::Breaking, "x")];
        recorder.record("messages", &issues, true, Some(&response));
        assert!(ApiReport::load(&file).is_breaking());
        let saved = std::fs::read_to_string(sidecar(&file, "shape.messages.json")).unwrap();
        assert!(saved.contains("body") && !saved.contains("secret"));

        recorder.report.version = "0.0.0".into();
        recorder.record("messages", &issues, true, None);
        assert!(ApiReport::load(&file).warning().is_none());
    }
}
