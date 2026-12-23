use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::models::{Conversation, Message};

use super::filter::{MessageFilter, Rejection};
use super::permissions::HookPermissions;
use super::runner_config::Runner;

/// How a run stands, as stored in `hook_logs.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Success,
    Failed,
    /// Killed at the hook's `timeout_secs`.
    Timeout,
    /// Stopped with void, or void stopped before recording the end.
    Interrupted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn parse(s: &str) -> Self {
        [
            Self::Running,
            Self::Success,
            Self::Timeout,
            Self::Interrupted,
        ]
        .into_iter()
        .find(|status| status.as_str() == s)
        .unwrap_or(Self::Failed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookLog {
    pub id: i64,
    /// Links the run to its actions; `None` for runs of older versions.
    pub run_id: Option<String>,
    pub hook_name: String,
    pub trigger_type: String,
    pub started_at: i64,
    /// `0` while the run is in progress.
    pub duration_ms: i64,
    pub status: RunStatus,
    /// `status` is [`RunStatus::Success`] (kept for older clients).
    pub success: bool,
    pub result: Option<String>,
    pub error: Option<String>,
    pub message_id: Option<String>,
    pub input_prompt: Option<String>,
    pub raw_output: Option<String>,
}

/// Latest execution of one hook, aggregated from `hook_logs` (tests left out).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookRunSummary {
    pub hook_name: String,
    pub last_started_at: i64,
    pub last_status: RunStatus,
    pub runs: i64,
}

/// A run that is over, inserted in one go (see also [`HookRunStart`]).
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

/// A run that starts now: recorded as [`RunStatus::Running`].
#[derive(Debug)]
pub struct HookRunStart<'a> {
    pub run_id: &'a str,
    pub hook_name: &'a str,
    pub trigger_type: &'a str,
    pub started_at: i64,
    pub message_id: Option<&'a str>,
    pub input_prompt: &'a str,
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
    /// End time (exclusive), format "HH:MM" in 24h; `24:00` (or `23:59`)
    /// means midnight. Earlier than `start` wraps past midnight.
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

/// Minutes in a day: an end time of `24:00` (or `23:59`) means midnight.
const DAY_MINUTES: u32 = 24 * 60;

/// Largest accepted `utc_offset_hours`, either side of UTC.
const MAX_UTC_OFFSET_HOURS: i32 = 14;

impl ActiveWindow {
    /// Returns true if the current time falls within this active window.
    pub fn is_active_now(&self) -> bool {
        self.is_active_at(Utc::now())
    }

    /// Returns true if `now` falls within this active window.
    ///
    /// The window covers `[start, end)` on each listed day. `start == end`
    /// means the whole day; `end` of `24:00` or `23:59` means midnight. When
    /// `start > end` the window wraps midnight and its after-midnight part
    /// belongs to the day it started (a Friday 22:00–06:00 window covers
    /// Saturday 02:00, not Monday 02:00). An invalid window (bad time or
    /// offset) is never active.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        let Some((weekday, minute)) = self.local_minute(now) else {
            return false;
        };
        let (Some(start), Some(end)) = (parse_start(&self.start), parse_end(&self.end)) else {
            return false;
        };
        let listed = |day: chrono::Weekday| self.days.iter().any(|d| d.matches_chrono(day));
        if start == end {
            return listed(weekday);
        }
        if start < end {
            listed(weekday) && minute >= start && minute < end
        } else {
            (listed(weekday) && minute >= start) || (listed(weekday.pred()) && minute < end)
        }
    }

    /// Weekday and minute of the day of `now` in the window's zone.
    fn local_minute(&self, now: DateTime<Utc>) -> Option<(chrono::Weekday, u32)> {
        let (weekday, hour, minute) = match self.utc_offset_hours {
            Some(hours) => {
                if hours.abs() > MAX_UTC_OFFSET_HOURS {
                    return None;
                }
                let now = now.with_timezone(&chrono::FixedOffset::east_opt(hours * 3600)?);
                (now.weekday(), now.hour(), now.minute())
            }
            None => {
                let now = now.with_timezone(&Local);
                (now.weekday(), now.hour(), now.minute())
            }
        };
        Some((weekday, hour * 60 + minute))
    }

    /// Check the times and the offset; the error says what is wrong.
    pub fn validate(&self) -> Result<(), String> {
        if parse_start(&self.start).is_none() {
            return Err(format!(
                "invalid active window start '{}': expected HH:MM between 00:00 and 23:59",
                self.start
            ));
        }
        if parse_end(&self.end).is_none() {
            return Err(format!(
                "invalid active window end '{}': expected HH:MM between 00:01 and 24:00",
                self.end
            ));
        }
        if let Some(hours) = self.utc_offset_hours {
            if hours.abs() > MAX_UTC_OFFSET_HOURS {
                return Err(format!(
                    "invalid active window utc_offset_hours {hours}: expected -{MAX_UTC_OFFSET_HOURS} to {MAX_UTC_OFFSET_HOURS}"
                ));
            }
        }
        if self.days.is_empty() {
            return Err("active window lists no day: the hook would never run".into());
        }
        Ok(())
    }
}

/// `HH:MM` as minutes since midnight, `00:00`..=`23:59`.
fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn parse_start(s: &str) -> Option<u32> {
    parse_hhmm(s)
}

/// End times also accept `24:00`; `23:59` is read as midnight so the last
/// minute of the day is included.
fn parse_end(s: &str) -> Option<u32> {
    if s.trim() == "24:00" {
        return Some(DAY_MINUTES);
    }
    match parse_hhmm(s)? {
        m if m == DAY_MINUTES - 1 => Some(DAY_MINUTES),
        0 => Some(DAY_MINUTES),
        m => Some(m),
    }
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
    /// Where the agent runs.
    #[serde(default, skip_serializing_if = "Runner::is_host")]
    pub runner: Runner,
    /// Optional time window restricting when this hook can fire.
    /// If absent, the hook can fire at any time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<ActiveWindow>,
    /// What the agent may do through void; empty restricts nothing.
    #[serde(default, skip_serializing_if = "HookPermissions::is_empty")]
    pub permissions: HookPermissions,
    pub trigger: Trigger,
    pub prompt: PromptConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Trigger {
    NewMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connector: Option<String>,
        #[serde(flatten)]
        filter: MessageFilter,
    },
    Schedule {
        cron: String,
    },
}

impl Trigger {
    /// A `new_message` trigger without filters, for one connector or all.
    pub fn new_message(connector: Option<&str>) -> Self {
        Self::NewMessage {
            connector: connector.map(str::to_string),
            filter: MessageFilter::default(),
        }
    }

    /// Why a `new_message` trigger does not accept `msg` (`None` when it
    /// does): its connector, then its filters. An invalid filter accepts
    /// nothing. `Err` for a trigger that messages do not fire.
    pub fn message_rejection(
        &self,
        msg: &Message,
        conversation: Option<&Conversation>,
    ) -> Result<Option<Rejection>, String> {
        let Self::NewMessage { connector, filter } = self else {
            return Err("this hook is not triggered by messages".into());
        };
        if let Some(wanted) = connector.as_deref().filter(|c| *c != msg.connector) {
            return Ok(Some(Rejection {
                filter: "connector",
                reason: format!("the message comes from '{}', not '{wanted}'", msg.connector),
            }));
        }
        Ok(filter.compile()?.rejection(msg, conversation))
    }

    /// Check the trigger's filters or its cron expression.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::NewMessage { filter, .. } => filter.validate(),
            Self::Schedule { cron } => <croner::Cron as std::str::FromStr>::from_str(cron)
                .map(|_| ())
                .map_err(|e| format!("Invalid cron expression '{cron}': {e}")),
        }
    }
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
            runner: Runner::Host,
            active_window: None,
            permissions: HookPermissions::default(),
            trigger,
            prompt: PromptConfig {
                text: prompt.into(),
            },
        }
    }

    /// Problems that stop this hook from running as written: an agent that
    /// cannot be spawned, an invalid runner, permissions, active window, filter
    /// or cron expression.
    pub fn validate(&self) -> Result<(), String> {
        self.runner.validate(&self.agent)?;
        self.validate_permissions()?;
        if let Some(window) = &self.active_window {
            window.validate()?;
        }
        self.trigger.validate()
    }

    /// The part of [`Self::validate`] about `[permissions]`.
    pub fn validate_permissions(&self) -> Result<(), String> {
        self.permissions.validate()?;
        if matches!(self.trigger, Trigger::Schedule { .. })
            && self.permissions.answer_invitations.is_some()
            && self.permissions.max_actions.is_none()
        {
            return Err(
                "[permissions] answer_invitations of a schedule hook needs max_actions next to \
                 it: no invitation starts the run, so nothing else limits the answers"
                    .into(),
            );
        }
        Ok(())
    }

    /// Whether `msg`, already in the store, was an event for this hook when
    /// it was stored (its active window and `enabled` left aside).
    pub(crate) fn accepts_stored(
        &self,
        msg: &Message,
        conversation: Option<&Conversation>,
    ) -> bool {
        !is_own_message(msg)
            && !conversation.is_some_and(|c| c.is_muted)
            && !self.too_old(msg, msg.synced_at.unwrap_or(msg.timestamp))
            && matches!(self.trigger.message_rejection(msg, conversation), Ok(None))
    }

    /// Whether `msg` is older at `now` than `max_message_age_secs` allows.
    pub(crate) fn too_old(&self, msg: &Message, now: i64) -> bool {
        self.max_message_age_secs > 0
            && now.saturating_sub(msg.timestamp) > self.max_message_age_secs as i64
    }

    /// The run time limit, `None` when disabled (`timeout_secs = 0`).
    pub fn timeout(&self) -> Option<std::time::Duration> {
        (self.timeout_secs > 0).then(|| std::time::Duration::from_secs(self.timeout_secs))
    }
}

/// Whether `msg` was written by the account owner: `is_from_me`, or for a
/// message void could not decide on, `sender = "me"` or an `is_from_me` /
/// `from_me` metadata flag.
pub(crate) fn is_own_message(msg: &Message) -> bool {
    if msg.is_from_me == Some(true) || msg.sender == "me" {
        return true;
    }
    let flag = |key: &str| {
        msg.metadata
            .as_ref()
            .and_then(|m| m.get(key))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    flag("is_from_me") || flag("from_me")
}

pub(crate) fn default_agent() -> String {
    "claude".to_string()
}

/// Agent CLIs a hook may name by bare name (resolved through `PATH`). Each
/// one has an adapter ([`super::agents::AgentKind`]) that builds the command
/// line its documented headless mode accepts and reads its output.
pub const SUPPORTED_AGENTS: &[&str] = &["claude", "codex", "gemini"];

/// Agent CLIs void knows but cannot drive: their official documentation does
/// not establish a headless mode that reads the prompt from stdin (void never
/// puts message content on a command line) with a documented machine-readable
/// result. Named in the error to explain the wrapper-script route.
const UNSUPPORTED_KNOWN_AGENTS: &[&str] = &["cursor-agent", "opencode"];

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
            "unsupported hook agent '{agent}': its documented headless mode does not read the \
             prompt from stdin, which void requires (message content is never put on a command \
             line). Use one of {}, or an absolute path to a wrapper script that accepts \
             `-p --verbose --output-format stream-json --max-turns <N>`, reads the prompt on \
             stdin and runs {agent}",
            SUPPORTED_AGENTS.join(", ")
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
