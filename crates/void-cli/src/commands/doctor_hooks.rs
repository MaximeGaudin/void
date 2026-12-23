//! `void doctor` Hooks section: configured hooks, last execution, staleness.

use std::str::FromStr;

use void_core::db::Database;
use void_core::hooks::{Hook, HookRunSummary, RunStatus, Trigger};

use crate::ui::{self, say};

/// An enabled hook is stale when it has not run for this long while its
/// trigger fired (new messages arrived, or a cron slot passed).
const STALE_AFTER_SECS: i64 = 24 * 3600;
/// Hooks restricted to an active window may legitimately skip days
/// (weekends, nights): be more lenient before flagging them.
const STALE_AFTER_WINDOWED_SECS: i64 = 72 * 3600;
/// Grace period after a missed cron slot before a schedule hook is stale.
const SCHEDULE_GRACE_SECS: i64 = 3600;
/// How far back to look for a cron slot when a schedule hook never ran.
const NEVER_RAN_LOOKBACK_SECS: i64 = 7 * 24 * 3600;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Ok,
    Disabled,
    /// Never ran, and its first run is not due yet (a hook created just now).
    NotYet(String),
    Stale(String),
}

/// Where the hooks run.
pub(crate) enum Host<'a> {
    /// On this machine, with the files that define no hook and why.
    Here(&'a [(std::path::PathBuf, String)]),
    /// On the remote host: its agents cannot be looked up from here.
    Remote,
}

/// Print the Hooks section. Returns the number of issues found.
///
/// `hooks` is `Err` when the hook list could not be read (e.g. remote SSH
/// failure). `db` is the store holding `hook_logs` (in remote mode, the
/// synced snapshot of the remote daemon's database). `created_at` gives a
/// hook's creation time (its file's mtime) when known, so a hook that has
/// never run is only judged on what happened since it was created.
pub(crate) fn report(
    hooks: Result<Vec<Hook>, String>,
    source: &str,
    db: Option<&Database>,
    created_at: &dyn Fn(&str) -> Option<i64>,
    host: Host<'_>,
) -> usize {
    if ui::styled() {
        ui::section("Hooks");
    } else {
        eprintln!();
    }
    let hooks = match hooks {
        Ok(hooks) => hooks,
        Err(e) => {
            say!("[!!] Hooks: cannot list hooks from {source}: {e}");
            return 1;
        }
    };
    let mut issues = 0;
    if let Host::Here(invalid) = host {
        for (path, error) in invalid {
            issues += 1;
            say!("[!!] Hook file ignored: {}", path.display());
            for line in error.lines().filter(|l| !l.trim().is_empty()) {
                ui::detail(7, line);
            }
        }
    }
    if hooks.is_empty() && issues == 0 {
        say!("[--] Hooks: none configured in {source}");
        return 0;
    }

    let runs = db
        .and_then(|db| db.hook_last_runs().ok())
        .unwrap_or_default();
    let now = chrono::Utc::now().timestamp();
    let enabled = hooks.iter().filter(|h| h.enabled).count();
    say!(
        "Hooks: {} configured ({enabled} enabled) in {source}:",
        hooks.len()
    );

    for hook in &hooks {
        let last = runs.iter().find(|r| r.hook_name == hook.name);
        let verdict = assess(hook, last, created_at(&hook.name), now, |since| {
            db.and_then(|db| db.count_messages_for_hook(hook, since).ok())
                .unwrap_or(0)
        });
        let tag = match verdict {
            Verdict::Ok => "[OK]",
            Verdict::Disabled | Verdict::NotYet(_) => "[--]",
            Verdict::Stale(_) => {
                issues += 1;
                "[!!]"
            }
        };
        say!(
            "  {tag} {} ({}) — {}",
            hook.name,
            trigger_label(&hook.trigger),
            last_run_label(last)
        );
        match verdict {
            Verdict::Stale(reason) | Verdict::NotYet(reason) => ui::detail(7, &reason),
            Verdict::Disabled => ui::detail(7, "disabled"),
            Verdict::Ok => {}
        }
        if hook.enabled && hook.permissions.is_empty() {
            say!("  [warn] {}: no [permissions]", hook.name);
            ui::detail(
                7,
                "its agent may run nearly every void command, on every account: see \
                 `void hook edit --help` (--allow-command, --allow-connection)",
            );
        }
        let mut problems = permission_problems(hook);
        if hook.enabled {
            problems.extend(start_problems(hook, matches!(host, Host::Here(_))));
        }
        for problem in problems {
            issues += 1;
            say!("  [!!] {}: {problem}", hook.name);
        }
    }
    issues
}

/// What stops an enabled hook from ever running, besides its trigger and its
/// permissions; its agent is checked when it runs on this machine.
fn start_problems(hook: &Hook, here: bool) -> Vec<String> {
    let agent = match here {
        true => hook.runner.validate(&hook.agent).err(),
        false => None,
    };
    let window = hook.active_window.as_ref().and_then(|w| w.validate().err());
    let problems = agent.into_iter().chain(window);
    problems.map(|e| format!("never runs: {e}")).collect()
}

/// Mistakes in the `[permissions]` of a hand-written hook file.
fn permission_problems(hook: &Hook) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = hook.validate_permissions() {
        problems.push(format!("never runs: {e}"));
    }
    for name in hook.permissions.commands.iter().flatten() {
        if !name.trim().is_empty() && crate::service::describe::known_command(name).is_none() {
            problems.push(format!(
                "[permissions] commands: void has no command '{name}'"
            ));
        }
    }
    problems
}

/// `messages_since` counts the messages the hook should have run for (its
/// filters applied) since a time.
pub(crate) fn assess(
    hook: &Hook,
    last: Option<&HookRunSummary>,
    created_at: Option<i64>,
    now: i64,
    messages_since: impl Fn(i64) -> i64,
) -> Verdict {
    if !hook.enabled {
        return Verdict::Disabled;
    }
    let stale_after = if hook.active_window.is_some() {
        STALE_AFTER_WINDOWED_SECS
    } else {
        STALE_AFTER_SECS
    };
    let last_at = last.map(|r| r.last_started_at);

    match &hook.trigger {
        Trigger::NewMessage { connector, filter } => {
            if let Err(e) = filter.validate() {
                return Verdict::Stale(format!("never runs: {e}"));
            }
            if last_at.is_some_and(|t| now - t < stale_after) {
                return Verdict::Ok;
            }
            // A hook that never ran is only accountable for messages that
            // arrived after it was created.
            let since = last_at.unwrap_or_else(|| {
                created_at.map_or(now - stale_after, |c| c.max(now - stale_after))
            });
            let pending = messages_since(since);
            if pending == 0 {
                return Verdict::Ok;
            }
            let matching = if filter.is_empty() { "" } else { "matching " };
            let scope = format!(
                "{matching}{}",
                connector.as_deref().unwrap_or("any connector")
            );
            Verdict::Stale(match last_at {
                Some(t) => format!(
                    "no run for {}h while {pending} new {scope} message(s) arrived — is the sync daemon loading this hook?",
                    (now - t) / 3600
                ),
                None => format!(
                    "never ran while {pending} new {scope} message(s) arrived in the last {}h — is the sync daemon loading this hook?",
                    stale_after / 3600
                ),
            })
        }
        Trigger::Schedule { cron } => {
            let parsed = match croner::Cron::from_str(cron) {
                Ok(c) => c,
                Err(e) => return Verdict::Stale(format!("invalid cron expression '{cron}': {e}")),
            };
            let lookback = now - NEVER_RAN_LOOKBACK_SECS;
            let reference =
                last_at.unwrap_or_else(|| created_at.map_or(lookback, |c| c.max(lookback)));
            let Some(reference) = chrono::DateTime::from_timestamp(reference, 0) else {
                return Verdict::Ok;
            };
            // Same evaluation as the daemon: cron fields in local time.
            let Some(expected) = void_core::hooks::next_cron_fire(&parsed, reference) else {
                return Verdict::Ok;
            };
            let grace = if hook.active_window.is_some() {
                stale_after
            } else {
                SCHEDULE_GRACE_SECS
            };
            if expected.timestamp() + grace >= now {
                return match last_at {
                    Some(_) => Verdict::Ok,
                    None => Verdict::NotYet(format!(
                        "never ran yet; first run due {}",
                        expected.format("%Y-%m-%d %H:%M UTC")
                    )),
                };
            }
            Verdict::Stale(format!(
                "missed scheduled run due {} — is the sync daemon loading this hook?",
                expected
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M %:z")
            ))
        }
    }
}

fn trigger_label(trigger: &Trigger) -> String {
    match trigger {
        Trigger::NewMessage { connector, filter } => {
            let connector = connector.as_deref().map(|c| format!(":{c}"));
            let filtered = if filter.is_empty() { "" } else { ", filtered" };
            format!("new_message{}{filtered}", connector.unwrap_or_default())
        }
        Trigger::Schedule { cron } => format!("schedule '{cron}'"),
    }
}

fn last_run_label(last: Option<&HookRunSummary>) -> String {
    let Some(run) = last else {
        return "never ran".into();
    };
    let when = chrono::DateTime::from_timestamp(run.last_started_at, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| run.last_started_at.to_string());
    let status = match run.last_status {
        RunStatus::Success => "ok",
        other => other.as_str(),
    };
    format!("last run {when} ({status}, {} run(s) logged)", run.runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::hooks::{ActiveWindow, MessageFilter, PromptConfig, Weekday};

    const NOW: i64 = 1_790_000_000;

    fn hook(trigger: Trigger) -> Hook {
        Hook {
            name: "slack-triage".into(),
            enabled: true,
            max_turns: 3,
            timeout_secs: 600,
            max_message_age_secs: 3600,
            agent: "claude".into(),
            extra_args: Vec::new(),
            runner: Default::default(),
            active_window: None,
            permissions: Default::default(),
            trigger,
            prompt: PromptConfig { text: "x".into() },
        }
    }

    fn slack() -> Trigger {
        Trigger::new_message(Some("slack"))
    }

    fn run_at(t: i64) -> HookRunSummary {
        HookRunSummary {
            hook_name: "slack-triage".into(),
            last_started_at: t,
            last_status: RunStatus::Success,
            runs: 4,
        }
    }

    #[test]
    fn disabled_hook_is_not_assessed() {
        let mut h = hook(slack());
        h.enabled = false;
        assert_eq!(assess(&h, None, None, NOW, |_| 100), Verdict::Disabled);
    }

    #[test]
    fn message_hook_recent_run_is_ok() {
        let last = run_at(NOW - 3600);
        assert_eq!(
            assess(&hook(slack()), Some(&last), None, NOW, |_| 500),
            Verdict::Ok
        );
    }

    #[test]
    fn message_hook_stale_when_messages_pile_up() {
        let last = run_at(NOW - 12 * 24 * 3600);
        let seen = std::cell::Cell::new(None);
        let verdict = assess(&hook(slack()), Some(&last), None, NOW, |since| {
            seen.set(Some(since));
            1551
        });
        assert!(matches!(verdict, Verdict::Stale(ref r) if r.contains("1551 new slack")));
        assert_eq!(seen.take(), Some(NOW - 12 * 24 * 3600));
    }

    #[test]
    fn invalid_filter_is_flagged_even_without_messages() {
        let mut h = hook(slack());
        h.trigger = Trigger::NewMessage {
            connector: None,
            filter: MessageFilter {
                pattern: Some("(".into()),
                ..Default::default()
            },
        };
        let verdict = assess(&h, Some(&run_at(NOW - 60)), None, NOW, |_| 0);
        assert!(matches!(verdict, Verdict::Stale(ref r) if r.contains("invalid regex")));
        assert_eq!(trigger_label(&h.trigger), "new_message, filtered");
    }

    #[test]
    fn message_hook_never_ran_with_traffic_is_stale() {
        let verdict = assess(&hook(slack()), None, None, NOW, |_| 3);
        assert!(matches!(verdict, Verdict::Stale(ref r) if r.contains("never ran")));
    }

    #[test]
    fn message_hook_idle_without_messages_is_ok() {
        let last = run_at(NOW - 5 * 24 * 3600);
        assert_eq!(
            assess(&hook(slack()), Some(&last), None, NOW, |_| 0),
            Verdict::Ok
        );
    }

    #[test]
    fn windowed_hook_gets_longer_grace() {
        let mut h = hook(slack());
        h.active_window = Some(ActiveWindow {
            days: vec![Weekday::Mon],
            start: "08:00".into(),
            end: "18:00".into(),
            utc_offset_hours: Some(0),
        });
        let last = run_at(NOW - 48 * 3600);
        assert_eq!(assess(&h, Some(&last), None, NOW, |_| 10), Verdict::Ok);
    }

    #[test]
    fn schedule_hook_missed_slot_is_stale() {
        let h = hook(Trigger::Schedule {
            cron: "0 * * * *".into(),
        });
        let last = run_at(NOW - 5 * 3600);
        assert!(matches!(
            assess(&h, Some(&last), None, NOW, |_| 0),
            Verdict::Stale(_)
        ));
        let recent = run_at(NOW - 30 * 60);
        assert_eq!(assess(&h, Some(&recent), None, NOW, |_| 0), Verdict::Ok);
    }

    #[test]
    fn schedule_hook_invalid_cron_is_stale() {
        let h = hook(Trigger::Schedule {
            cron: "not a cron".into(),
        });
        assert!(matches!(
            assess(&h, None, None, NOW, |_| 0),
            Verdict::Stale(_)
        ));
    }

    #[test]
    fn new_daily_hook_is_not_flagged_before_its_first_slot() {
        let h = hook(Trigger::Schedule {
            cron: "0 9 * * *".into(),
        });
        // Created one hour ago; the next 09:00 slot is still ahead or within
        // grace, whatever NOW's time of day.
        let verdict = assess(&h, None, Some(NOW - 60), NOW, |_| 0);
        assert!(matches!(verdict, Verdict::NotYet(_)), "{verdict:?}");
        // Unknown creation time keeps the old 7-day lookback.
        assert!(matches!(
            assess(&h, None, None, NOW, |_| 0),
            Verdict::Stale(_)
        ));
    }

    #[test]
    fn new_message_hook_only_counts_messages_since_creation() {
        let seen = std::cell::Cell::new(0);
        let verdict = assess(&hook(slack()), None, Some(NOW - 60), NOW, |since| {
            seen.set(since);
            0
        });
        assert_eq!(verdict, Verdict::Ok);
        assert_eq!(seen.get(), NOW - 60);
    }

    #[test]
    fn report_counts_stale_hooks_and_handles_empty() {
        let db = Database::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let unknown = |_: &str| None;
        assert_eq!(
            report(Ok(Vec::new()), "test", Some(&db), &unknown, Host::Here(&[])),
            0
        );
        assert_eq!(
            report(
                Err("ssh down".into()),
                "test",
                Some(&db),
                &unknown,
                Host::Here(&[])
            ),
            1
        );
        let hourly = hook(Trigger::Schedule {
            cron: "0 * * * *".into(),
        });
        // Created just now: not stale.
        let just_created = move |_: &str| Some(now);
        assert_eq!(
            report(
                Ok(vec![hourly.clone()]),
                "test",
                Some(&db),
                &just_created,
                Host::Here(&[])
            ),
            0
        );
        // Created a week ago and never ran: stale.
        assert_eq!(
            report(
                Ok(vec![hourly]),
                "test",
                Some(&db),
                &unknown,
                Host::Here(&[])
            ),
            1
        );
    }

    #[test]
    fn what_never_runs_is_an_issue() {
        let count = |hooks: Vec<Hook>, host| report(Ok(hooks), "test", None, &|_| Some(NOW), host);
        let invalid = [("bad.toml".into(), "line 3\nunknown field".to_string())];
        assert_eq!(count(Vec::new(), Host::Here(&invalid)), 1);

        let mut no_agent = hook(slack());
        no_agent.agent = "/not/a/program".into();
        assert_eq!(count(vec![no_agent.clone()], Host::Here(&[])), 1);
        assert_eq!(count(vec![no_agent.clone()], Host::Remote), 0);
        no_agent.enabled = false;
        assert_eq!(count(vec![no_agent], Host::Here(&[])), 0);

        let mut no_window = hook(slack());
        no_window.active_window = Some(ActiveWindow {
            days: vec![Weekday::Mon],
            start: "25:00".into(),
            end: "09:00".into(),
            utc_offset_hours: None,
        });
        assert_eq!(count(vec![no_window], Host::Remote), 1);
    }

    #[test]
    fn mistakes_in_permissions_are_issues() {
        let mut h = hook(slack());
        h.permissions.commands = Some(vec!["gmail draft".into(), "inbx".into()]);
        let problems = permission_problems(&h);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("'inbx'"));
        h.permissions.commands = Some(Vec::new());
        assert!(permission_problems(&h)[0].contains("never runs"));
        let mut h = hook(Trigger::Schedule {
            cron: "0 8 * * *".into(),
        });
        h.permissions.answer_invitations = Some(vec![void_core::hooks::InvitationAnswer::Accept]);
        assert!(permission_problems(&h)[0].contains("max_actions"));
    }
}
