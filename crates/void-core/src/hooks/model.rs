use chrono::{DateTime, Datelike, Local, NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookLog {
    pub id: i64,
    pub hook_name: String,
    pub trigger_type: String,
    pub started_at: i64,
    pub duration_ms: i64,
    pub success: bool,
    pub result: Option<String>,
    pub error: Option<String>,
    pub message_id: Option<String>,
    pub input_prompt: Option<String>,
    pub raw_output: Option<String>,
}

/// Latest execution of one hook, aggregated from `hook_logs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookRunSummary {
    pub hook_name: String,
    pub last_started_at: i64,
    pub last_success: bool,
    pub runs: i64,
}

/// Parameters for inserting a hook log entry. Used to avoid too many function arguments.
#[derive(Debug)]
pub struct HookLogInsert<'a> {
    pub hook_name: &'a str,
    pub trigger_type: &'a str,
    pub started_at: i64,
    pub duration_ms: i64,
    pub success: bool,
    pub result: Option<&'a str>,
    pub error: Option<&'a str>,
    pub message_id: Option<&'a str>,
    pub input_prompt: Option<&'a str>,
    pub raw_output: Option<&'a str>,
}

/// Time window during which a hook is allowed to execute.
///
/// If set on a hook, the hook will only fire when the current local time
/// falls within the specified days and time range. Outside this window,
/// triggers are silently skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWindow {
    /// Days of the week when the hook is active.
    /// Accepted values: "mon", "tue", "wed", "thu", "fri", "sat", "sun".
    pub days: Vec<Weekday>,
    /// Start time (inclusive), format "HH:MM" in 24h.
    pub start: String,
    /// End time (exclusive), format "HH:MM" in 24h.
    pub end: String,
    /// UTC offset in hours (e.g. 2 for UTC+2, -5 for UTC-5).
    /// If omitted, system local time is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_hours: Option<i32>,
}

/// Days of the week for the active window, serialized as lowercase short names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "mon" | "monday" => Some(Self::Mon),
            "tue" | "tuesday" => Some(Self::Tue),
            "wed" | "wednesday" => Some(Self::Wed),
            "thu" | "thursday" => Some(Self::Thu),
            "fri" | "friday" => Some(Self::Fri),
            "sat" | "saturday" => Some(Self::Sat),
            "sun" | "sunday" => Some(Self::Sun),
            _ => None,
        }
    }

    fn matches_chrono(&self, weekday: chrono::Weekday) -> bool {
        matches!(
            (self, weekday),
            (Self::Mon, chrono::Weekday::Mon)
                | (Self::Tue, chrono::Weekday::Tue)
                | (Self::Wed, chrono::Weekday::Wed)
                | (Self::Thu, chrono::Weekday::Thu)
                | (Self::Fri, chrono::Weekday::Fri)
                | (Self::Sat, chrono::Weekday::Sat)
                | (Self::Sun, chrono::Weekday::Sun)
        )
    }
}

fn current_minute_time(hour: u32, minute: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, minute, 0)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).expect("midnight is a valid NaiveTime"))
}

impl ActiveWindow {
    /// Returns true if the current time falls within this active window.
    pub fn is_active_now(&self) -> bool {
        self.is_active_at(Utc::now())
    }

    /// Returns true if `now` falls within this active window.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        let (current_weekday, current_time) = match self.utc_offset_hours {
            Some(offset_hours) => {
                let offset_secs = offset_hours * 3600;
                let offset = chrono::FixedOffset::east_opt(offset_secs).unwrap_or_else(|| {
                    chrono::FixedOffset::east_opt(0).expect("UTC offset is valid")
                });
                let now = now.with_timezone(&offset);
                (now.weekday(), current_minute_time(now.hour(), now.minute()))
            }
            None => {
                let now = now.with_timezone(&Local);
                (now.weekday(), current_minute_time(now.hour(), now.minute()))
            }
        };

        let day_match = self.days.iter().any(|d| d.matches_chrono(current_weekday));
        if !day_match {
            return false;
        }

        let Some(start) = parse_hhmm(&self.start) else {
            return true;
        };
        let Some(end) = parse_hhmm(&self.end) else {
            return true;
        };

        if start <= end {
            current_time >= start && current_time < end
        } else {
            // Wraps midnight (e.g. 22:00 -> 06:00)
            current_time >= start || current_time < end
        }
    }
}

fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 2 {
        return None;
    }
    let h: u32 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    NaiveTime::from_hms_opt(h, m, 0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hook {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Wall-clock limit for one run of the agent, in seconds. When it
    /// expires the agent and the processes it started are killed and the run
    /// is logged as failed. `0` disables the limit.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// `new_message` only: ignore messages older than this many seconds when
    /// they are stored (history backfill, catch-up after a long outage).
    /// `0` accepts any age.
    #[serde(default = "default_max_message_age_secs")]
    pub max_message_age_secs: u64,
    #[serde(default = "default_agent")]
    pub agent: String,
    /// Extra CLI arguments forwarded verbatim to the agent process. Each
    /// entry is appended as a single argv slot (no shell splitting), so a
    /// flag with a value becomes two entries.
    ///
    /// `void` does not interpret the contents — the hook author is expected
    /// to know the target agent's CLI. Common examples for Claude:
    ///
    /// - `["--model", "sonnet"]` — pin a cheaper, less rate-limited model.
    /// - `["--allowedTools", "Bash(void *),Bash(curl *)"]` — custom tool whitelist.
    /// - `["--dangerously-skip-permissions"]` — skip all permission checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Optional time window restricting when this hook can fire.
    /// If absent, the hook can fire at any time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<ActiveWindow>,
    pub trigger: Trigger,
    pub prompt: PromptConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    NewMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connector: Option<String>,
    },
    Schedule {
        cron: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptConfig {
    pub text: String,
}

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn default_max_turns() -> usize {
    3
}

pub(crate) fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

pub(crate) fn default_max_message_age_secs() -> u64 {
    DEFAULT_MAX_MESSAGE_AGE_SECS
}

/// Default [`Hook::max_message_age_secs`]: 1 hour.
pub const DEFAULT_MAX_MESSAGE_AGE_SECS: u64 = 3600;

/// Default [`Hook::timeout_secs`]: 10 minutes.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

impl Hook {
    /// A hook with every optional setting at its default.
    pub fn new(name: impl Into<String>, trigger: Trigger, prompt: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            max_turns: default_max_turns(),
            timeout_secs: default_timeout_secs(),
            max_message_age_secs: default_max_message_age_secs(),
            agent: default_agent(),
            extra_args: Vec::new(),
            active_window: None,
            trigger,
            prompt: PromptConfig {
                text: prompt.into(),
            },
        }
    }

    /// The run time limit, `None` when disabled (`timeout_secs = 0`).
    pub fn timeout(&self) -> Option<std::time::Duration> {
        (self.timeout_secs > 0).then(|| std::time::Duration::from_secs(self.timeout_secs))
    }
}

pub(crate) fn default_agent() -> String {
    "claude".to_string()
}

/// Agent CLIs a hook may name by bare name (resolved through `PATH`).
///
/// Only agents that accept void's command line (`-p --verbose
/// --output-format stream-json --max-turns N`, prompt on stdin) and print
/// Claude's stream-json are listed. Others (cursor-agent, codex, gemini,
/// opencode) reject those flags; run them through an absolute-path wrapper
/// script that implements the contract.
pub const SUPPORTED_AGENTS: &[&str] = &["claude"];

/// Agent CLIs that used to be accepted by name but do not implement the
/// contract; named in the error to explain the wrapper-script route.
const UNSUPPORTED_KNOWN_AGENTS: &[&str] = &["cursor-agent", "codex", "gemini", "opencode"];

/// Check that a hook's `agent` is safe to spawn.
///
/// Accepted: a bare name from [`SUPPORTED_AGENTS`], or an absolute path to an
/// existing executable file. Everything else (relative paths, other bare
/// names, strings with spaces or arguments) is rejected, so a hook cannot be
/// pointed at an arbitrary program such as `sh` or `./evil`.
pub fn validate_agent(agent: &str) -> Result<(), String> {
    if SUPPORTED_AGENTS.contains(&agent) {
        return Ok(());
    }
    if UNSUPPORTED_KNOWN_AGENTS.contains(&agent) {
        return Err(format!(
            "unsupported hook agent '{agent}': it does not accept void's agent command line \
             (-p --verbose --output-format stream-json --max-turns, prompt on stdin). Use \
             `claude`, or an absolute path to a wrapper script that runs {agent} with that contract"
        ));
    }
    let path = std::path::Path::new(agent);
    if !path.is_absolute() {
        return Err(format!(
            "unsupported hook agent '{agent}': use one of {} or an absolute path to an \
             executable file",
            SUPPORTED_AGENTS.join(", ")
        ));
    }
    let meta =
        std::fs::metadata(path).map_err(|e| format!("hook agent '{agent}' cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("hook agent '{agent}' is not a file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!("hook agent '{agent}' is not executable"));
        }
    }
    Ok(())
}
