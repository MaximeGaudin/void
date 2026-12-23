//! What a parsed command is: its canonical path (`gmail draft create`,
//! whatever the spelling used) and, when it changes something, the actions it
//! asks for. The matches are exhaustive on purpose: a new command does not
//! compile until someone decides what it changes.

use void_core::hooks::HookAction;

use crate::Command;

/// The command's path, as in `void --help`; the hidden former spellings give
/// the path of the command they stand for.
pub fn path(command: &Command) -> &'static str {
    use crate::commands::calendar::CalendarCommand as Cal;
    use crate::commands::gmail::{DraftAction, GmailCommand as Gmail};
    use crate::commands::hook::HookCommand as Hook;
    use crate::commands::linkedin::{
        InvitationsCommand as Invitations, LinkedInCommand as Linkedin,
    };
    use crate::commands::mute::MuteAction;
    use crate::commands::remote::RemoteCommand as Remote;
    use crate::commands::scheduled::ScheduledCommand as Scheduled;
    use crate::commands::slack::SlackCommand as Slack;
    use crate::commands::telegram::TelegramCommand as Telegram;

    match command {
        Command::Setup(_) => "setup",
        Command::Sync(a) => {
            let a = a.to_args();
            if a.status {
                "sync status"
            } else if a.stop {
                "sync stop"
            } else if a.clear || a.clear_connector.is_some() {
                "sync clear"
            } else if a.restart {
                "sync restart"
            } else {
                "sync start"
            }
        }
        Command::Doctor(_) => "doctor",
        Command::Inbox(_) => "inbox",
        Command::Conversations(_) => "conversations",
        Command::Messages(_) => "messages",
        Command::Message(_) => "message",
        Command::Watch(_) => "watch",
        Command::Contacts(_) => "contacts",
        Command::Me => "me",
        Command::Channels(_) => "channels",
        Command::Members(_) => "members",
        Command::Search(_) => "search",
        Command::Send(_) => "send",
        Command::Reply(_) => "reply",
        Command::Scheduled(a) => match &a.command {
            Scheduled::List(_) => "scheduled list",
            Scheduled::Edit(_) => "scheduled edit",
            Scheduled::Cancel(_) => "scheduled cancel",
            Scheduled::Send(_) => "scheduled send",
        },
        Command::React(_) => "react",
        Command::Edit(_) => "edit",
        Command::Delete(_) => "delete",
        Command::Forward(_) => "forward",
        Command::Download(_) => "download",
        Command::Avatar(_) => "avatar",
        Command::Read(_) => "read",
        Command::Unread(_) => "unread",
        Command::Archive(_) => "archive",
        Command::Unarchive(_) => "unarchive",
        Command::Snooze(a) if a.is_list() => "snooze list",
        Command::Snooze(_) => "snooze",
        Command::Unsnooze(_) => "unsnooze",
        Command::Mute(a) => match a.action() {
            MuteAction::List(_) => "mute list",
            MuteAction::Change { unmute: true, .. } => "unmute",
            MuteAction::Change { .. } | MuteAction::MigrateLegacy => "mute",
        },
        Command::Unmute(_) => "unmute",
        Command::Gmail(a) => match &a.command {
            Gmail::Search(_) => "gmail search",
            Gmail::Thread(_) => "gmail thread",
            Gmail::Url(_) => "gmail url",
            Gmail::Labels(_) => "gmail labels",
            Gmail::Label(_) => "gmail label",
            Gmail::BatchModify(_) => "gmail batch-modify",
            Gmail::Unsubscribe(_) => "gmail unsubscribe",
            Gmail::Drafts(_) => "gmail draft list",
            Gmail::Draft(d) => match &d.action {
                DraftAction::List(_) => "gmail draft list",
                DraftAction::Create(_) => "gmail draft create",
                DraftAction::Update(_) => "gmail draft update",
                DraftAction::Delete(_) => "gmail draft delete",
                DraftAction::Send(_) => "gmail draft send",
            },
            Gmail::Attachment(_) => "download",
            Gmail::Forward(_) => "forward",
        },
        Command::Config(_) | Command::Hn(_) | Command::Gn(_) | Command::Reddit(_) => {
            use crate::commands::config::Edit;
            match config_request(command).and_then(|r| r.edit) {
                None => "config get",
                Some(Edit::Set(_)) => "config set",
                Some(Edit::Add(_)) => "config add",
                Some(Edit::Remove(_)) => "config remove",
                Some(Edit::Clear) => "config clear",
            }
        }
        Command::Slack(a) => match &a.command {
            Slack::React(_) => "slack react",
            Slack::Edit(_) => "slack edit",
            Slack::Schedule(_) => "slack schedule",
            Slack::Open(_) => "slack open",
            Slack::Forward(_) => "forward",
            Slack::Saved(_) => "slack saved",
            Slack::Emoji(_) => "slack emoji",
            Slack::Download(_) => "download",
        },
        Command::Whatsapp(_) => "download",
        Command::Linkedin(a) => match &a.command {
            Linkedin::Invitations(i) => match &i.command {
                Invitations::List(_) => "linkedin invitations list",
                Invitations::Accept(_) => "linkedin invitations accept",
                Invitations::Ignore(_) => "linkedin invitations ignore",
            },
            Linkedin::Download(_) => "download",
        },
        Command::Telegram(a) => match &a.command {
            Telegram::Download(_) => "download",
            Telegram::Forward(_) => "forward",
        },
        Command::Calendar(a) => match &a.command {
            None | Some(Cal::List(_) | Cal::Week) => "calendar list",
            Some(Cal::Create(_)) => "calendar create",
            Some(Cal::Search(_)) => "calendar search",
            Some(Cal::Calendars) => "calendar calendars",
            Some(Cal::Update(_)) => "calendar update",
            Some(Cal::Respond(_)) => "calendar respond",
            Some(Cal::Delete(_)) => "calendar delete",
            Some(Cal::Availability(_)) => "calendar availability",
        },
        Command::Hook(a) => match &a.command {
            Hook::List => "hook list",
            Hook::Create { .. } => "hook create",
            Hook::Edit(_) => "hook edit",
            Hook::Show { .. } => "hook show",
            Hook::Delete { .. } => "hook delete",
            Hook::Enable { .. } => "hook enable",
            Hook::Disable { .. } => "hook disable",
            Hook::Test { .. } => "hook test",
            Hook::Push { .. } => "hook push",
            Hook::Log { .. } => "hook log",
        },
        Command::Remote(a) => match a.command {
            Remote::Status => "remote status",
            Remote::Refresh => "remote refresh",
            Remote::Update => "remote update",
        },
        Command::Mcp(_) => "mcp",
        Command::Update(_) => "update",
    }
}

/// `name`, with single spaces, when it is a command of `void --help` or a
/// group of commands (`gmail draft`).
pub fn known_command(name: &str) -> Option<String> {
    use clap::CommandFactory;

    let words: Vec<&str> = name.split_whitespace().collect();
    let words = words.strip_prefix(&["void"]).unwrap_or(&words);
    let root = crate::cli::Cli::command();
    let mut current = &root;
    for word in words {
        current = current
            .get_subcommands()
            .find(|c| c.get_name() == *word && !c.is_hide_set())?;
    }
    (!words.is_empty()).then(|| words.join(" "))
}

/// When a message is sent and whom it notifies.
fn sending(
    at: &Option<String>,
    mentions: &crate::service::mentions::MentionArgs,
) -> Option<String> {
    let parts = [
        at.as_ref().map(|at| format!("at {at}")),
        mentions.describe(),
    ];
    join(&parts.into_iter().flatten().collect::<Vec<_>>())
}

fn config_request(command: &Command) -> Option<crate::commands::config::Request> {
    match command {
        Command::Config(a) => Some(a.request()),
        Command::Hn(a) => Some(a.request()),
        Command::Gn(a) => Some(a.request()),
        Command::Reddit(a) => Some(a.request()),
        _ => None,
    }
}

/// The actions the command asks for, one per message, draft, event…; empty
/// when it only reads. Never holds the text of a message.
pub fn changes(command: &Command) -> Vec<HookAction> {
    use crate::commands::calendar::CalendarCommand as Cal;
    use crate::commands::gmail::{DraftAction, GmailCommand as Gmail};
    use crate::commands::hook::HookCommand as Hook;
    use crate::commands::linkedin::{
        InvitationsCommand as Invitations, LinkedInCommand as Linkedin,
    };
    use crate::commands::mute::MuteAction;
    use crate::commands::scheduled::ScheduledCommand as Scheduled;
    use crate::commands::slack::SlackCommand as Slack;
    use crate::commands::telegram::TelegramCommand as Telegram;

    let one = |action: &str, rest: HookAction| {
        vec![HookAction {
            action: action.into(),
            ..rest
        }]
    };
    // One per message sent, see `service::attach`.
    let several =
        |count: usize, action: &str, rest: HookAction| vec![one(action, rest); count].concat();
    let each_message = |action: &str, ids: &[String], detail: Option<String>| {
        ids.iter()
            .map(|id| HookAction {
                action: action.into(),
                message_id: Some(id.clone()),
                detail: detail.clone(),
                ..Default::default()
            })
            .collect::<Vec<_>>()
    };
    let forward = |a: crate::commands::forward::ForwardArgs| {
        let recipients = [Some(a.to), join(&a.cc), join(&a.bcc)];
        one(
            "forward",
            HookAction {
                message_id: Some(a.message_id),
                recipient: join(&recipients.into_iter().flatten().collect::<Vec<_>>()),
                ..Default::default()
            },
        )
    };
    let mute = |action: MuteAction<'_>| match action {
        MuteAction::List(_) => Vec::new(),
        MuteAction::MigrateLegacy => one("mute", HookAction::default()),
        MuteAction::Change { targets, unmute } => targets
            .targets
            .iter()
            .map(|t| HookAction {
                action: if unmute { "unmute" } else { "mute" }.into(),
                conversation_id: Some(t.clone()),
                ..Default::default()
            })
            .collect(),
    };

    match command {
        Command::Send(a) => several(
            a.files
                .max_messages(crate::connectors::by_alias_or_id(&a.via).and_then(|p| p.files)),
            "send",
            HookAction {
                conversation_id: a.recipient.conversation.clone(),
                connection_id: a.connection.clone(),
                recipient: join(
                    &[a.shown_recipient(), join(&a.cc), join(&a.bcc)]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>(),
                ),
                subject: a.subject.clone(),
                detail: sending(&a.at, &a.mentions),
                ..Default::default()
            },
        ),
        Command::Reply(a) => several(
            a.files.max_messages(None),
            "reply",
            HookAction {
                message_id: Some(a.message_id.clone()),
                detail: sending(&a.at, &a.mentions),
                ..Default::default()
            },
        ),
        Command::Scheduled(a) => {
            let (id, detail) = match &a.command {
                Scheduled::List(_) => return Vec::new(),
                Scheduled::Edit(e) => (&e.id, e.at.as_ref().map(|at| format!("at {at}"))),
                Scheduled::Cancel(i) | Scheduled::Send(i) => (&i.id, None),
            };
            one(
                &path(command).replace(' ', "_"),
                HookAction {
                    object_id: Some(id.clone()),
                    detail,
                    ..Default::default()
                },
            )
        }
        Command::React(a) => one(
            "react",
            HookAction {
                message_id: Some(a.message_id.clone()),
                detail: Some(match (&a.emoji, a.remove) {
                    (Some(emoji), false) => emoji.clone(),
                    (Some(emoji), true) => format!("remove {emoji}"),
                    (None, _) => "remove".into(),
                }),
                ..Default::default()
            },
        ),
        Command::Edit(a) => one(
            "edit",
            HookAction {
                message_id: Some(a.message_id.clone()),
                ..Default::default()
            },
        ),
        Command::Delete(a) => one(
            "delete",
            HookAction {
                message_id: Some(a.message_id.clone()),
                detail: a.for_me.then(|| "for me".into()),
                ..Default::default()
            },
        ),
        Command::Forward(a) => forward(a.clone()),
        Command::Read(a) => each_message("read", &a.ids, None),
        Command::Unread(a) => each_message("unread", &a.ids, None),
        Command::Archive(a) => match &a.before {
            Some(before) => one(
                "archive",
                HookAction {
                    detail: Some(match &a.connector {
                        Some(c) => format!("before {before}, {c} only"),
                        None => format!("before {before}"),
                    }),
                    ..Default::default()
                },
            ),
            None => each_message("archive", &a.message_ids, None),
        },
        Command::Unarchive(a) => each_message("unarchive", &a.message_ids, None),
        Command::Snooze(a) if a.is_list() => Vec::new(),
        Command::Snooze(a) => {
            let until = a.until.as_ref().map(|u| format!("until {u}"));
            each_message("snooze", &a.message_ids, until)
        }
        Command::Unsnooze(a) => each_message("unsnooze", &a.message_ids, None),
        Command::Mute(a) => mute(a.action()),
        Command::Unmute(a) => mute(a.action()),
        Command::Gmail(a) => match &a.command {
            Gmail::Label(l) => one(
                "label",
                HookAction {
                    conversation_id: Some(l.thread_id.clone()),
                    detail: labels(&l.add, &l.remove),
                    ..Default::default()
                },
            ),
            Gmail::BatchModify(l) => {
                each_message("label", &l.message_ids, labels(&l.add, &l.remove))
            }
            Gmail::Unsubscribe(u) if u.dry_run => Vec::new(),
            // The messages archived with it are added as they are known.
            Gmail::Unsubscribe(u) => one(
                "unsubscribe",
                HookAction {
                    message_id: Some(u.message_id.clone()),
                    ..Default::default()
                },
            ),
            Gmail::Draft(d) => match &d.action {
                DraftAction::List(_) => Vec::new(),
                DraftAction::Create(c) => one(
                    "draft_create",
                    HookAction {
                        message_id: c.reply_to.clone(),
                        recipient: join(&flatten([&c.to, &c.cc, &c.bcc])),
                        subject: Some(c.subject.clone()),
                        ..Default::default()
                    },
                ),
                DraftAction::Update(u) => one(
                    "draft_update",
                    HookAction {
                        object_id: Some(u.draft_id.clone()),
                        message_id: u.reply_to.clone(),
                        recipient: join(&flatten([&Some(u.to.clone()), &u.cc, &u.bcc])),
                        subject: Some(u.subject.clone()),
                        ..Default::default()
                    },
                ),
                DraftAction::Delete(d) => one(
                    "draft_delete",
                    HookAction {
                        object_id: Some(d.draft_id.clone()),
                        ..Default::default()
                    },
                ),
                // `object_id` becomes the message sent.
                DraftAction::Send(s) => one(
                    "draft_send",
                    HookAction {
                        detail: Some(format!("draft {}", s.draft_id)),
                        ..Default::default()
                    },
                ),
            },
            Gmail::Forward(f) => forward(f.generic()),
            Gmail::Search(_)
            | Gmail::Thread(_)
            | Gmail::Url(_)
            | Gmail::Labels(_)
            | Gmail::Drafts(_)
            | Gmail::Attachment(_) => Vec::new(),
        },
        Command::Slack(a) => match &a.command {
            Slack::React(r) => one(
                "react",
                HookAction {
                    message_id: Some(r.message_id.clone()),
                    detail: Some(r.emoji.clone()),
                    ..Default::default()
                },
            ),
            Slack::Edit(e) => one(
                "edit",
                HookAction {
                    message_id: Some(e.message_id.clone()),
                    ..Default::default()
                },
            ),
            Slack::Schedule(s) => one(
                "send",
                HookAction {
                    recipient: Some(s.channel.clone()),
                    detail: sending(&Some(s.at.clone()), &s.mentions),
                    ..Default::default()
                },
            ),
            Slack::Open(o) => one(
                "conversation_open",
                HookAction {
                    recipient: join(&o.users),
                    ..Default::default()
                },
            ),
            Slack::Forward(f) => forward(f.generic()),
            Slack::Saved(_) | Slack::Emoji(_) | Slack::Download(_) => Vec::new(),
        },
        Command::Telegram(a) => match &a.command {
            Telegram::Forward(f) => forward(f.generic()),
            Telegram::Download(_) => Vec::new(),
        },
        Command::Linkedin(a) => {
            let (action, id) = match &a.command {
                Linkedin::Invitations(i) => match &i.command {
                    Invitations::List(_) => return Vec::new(),
                    Invitations::Accept(a) => ("invitation_accept", &a.id),
                    Invitations::Ignore(a) => ("invitation_ignore", &a.id),
                },
                Linkedin::Download(_) => return Vec::new(),
            };
            one(
                action,
                HookAction {
                    conversation_id: Some(id.clone()),
                    ..Default::default()
                },
            )
        }
        Command::Calendar(a) => match &a.command {
            Some(Cal::Create(c)) => one(
                "calendar_create",
                HookAction {
                    recipient: join(&c.attendees),
                    subject: Some(c.title.clone()),
                    ..Default::default()
                },
            ),
            Some(Cal::Update(u)) => one(
                "calendar_update",
                HookAction {
                    object_id: Some(u.event_id.clone()),
                    subject: u.title.clone(),
                    ..Default::default()
                },
            ),
            Some(Cal::Respond(r)) => one(
                "calendar_respond",
                HookAction {
                    object_id: Some(r.event_id.clone()),
                    detail: Some(r.status.as_str().into()),
                    ..Default::default()
                },
            ),
            Some(Cal::Delete(d)) => one(
                "calendar_delete",
                HookAction {
                    object_id: Some(d.event_id.clone()),
                    ..Default::default()
                },
            ),
            // `list --refresh` only brings the store up to date.
            None
            | Some(
                Cal::List(_) | Cal::Week | Cal::Search(_) | Cal::Calendars | Cal::Availability(_),
            ) => Vec::new(),
        },
        Command::Config(_) | Command::Hn(_) | Command::Gn(_) | Command::Reddit(_) => {
            match config_request(command) {
                Some(r) if r.edit.is_some() => one(
                    &path(command).replace(' ', "_"),
                    HookAction {
                        connection_id: Some(r.connection),
                        detail: r.key,
                        ..Default::default()
                    },
                ),
                _ => Vec::new(),
            }
        }
        Command::Hook(a) => {
            let detail = match &a.command {
                Hook::List | Hook::Show { .. } | Hook::Log { .. } => return Vec::new(),
                Hook::Create { name, .. }
                | Hook::Delete { name }
                | Hook::Enable { name }
                | Hook::Disable { name }
                | Hook::Test { name, .. } => Some(name.clone()),
                Hook::Edit(e) => Some(e.hook.clone()),
                Hook::Push { names } => join(names),
            };
            one(
                &path(command).replace(' ', "_"),
                HookAction {
                    detail,
                    ..Default::default()
                },
            )
        }
        Command::Setup(_) | Command::Update(_) => one(path(command), HookAction::default()),
        Command::Sync(a) if a.is_status() => Vec::new(),
        Command::Sync(_) => one(&path(command).replace(' ', "_"), HookAction::default()),
        Command::Remote(a) => match a.command {
            crate::commands::remote::RemoteCommand::Update => {
                one("remote_update", HookAction::default())
            }
            _ => Vec::new(),
        },
        Command::Doctor(_)
        | Command::Inbox(_)
        | Command::Conversations(_)
        | Command::Messages(_)
        | Command::Message(_)
        | Command::Watch(_)
        | Command::Contacts(_)
        | Command::Me
        | Command::Channels(_)
        | Command::Members(_)
        | Command::Search(_)
        | Command::Download(_)
        | Command::Avatar(_)
        | Command::Whatsapp(_)
        | Command::Mcp(_) => Vec::new(),
    }
}

fn join(values: &[String]) -> Option<String> {
    (!values.is_empty()).then(|| values.join(", "))
}

fn flatten<const N: usize>(values: [&Option<String>; N]) -> Vec<String> {
    values.into_iter().flatten().cloned().collect()
}

/// `+STARRED -INBOX`.
fn labels(add: &Option<String>, remove: &Option<String>) -> Option<String> {
    let signed = |sign: char, list: &Option<String>| -> Vec<String> {
        list.iter()
            .flat_map(|l| l.split(','))
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| format!("{sign}{l}"))
            .collect()
    };
    let all = [signed('+', add), signed('-', remove)].concat();
    (!all.is_empty()).then(|| all.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(line: &str) -> Command {
        let argv = std::iter::once("void").chain(line.split(' '));
        let cli = crate::cli::Cli::try_parse_from(argv);
        cli.unwrap_or_else(|e| panic!("{line}: {e}"))
            .command
            .unwrap()
    }

    /// Command line, path, actions it asks for.
    const SAMPLES: &[(&str, &str, &[&str])] = &[
        ("setup", "setup", &["setup"]),
        ("sync start --daemon", "sync start", &["sync_start"]),
        ("sync --stop", "sync stop", &["sync_stop"]),
        ("sync restart", "sync restart", &["sync_restart"]),
        ("sync status", "sync status", &[]),
        ("sync clear", "sync clear", &["sync_clear"]),
        ("doctor", "doctor", &[]),
        ("inbox", "inbox", &[]),
        ("conversations", "conversations", &[]),
        ("messages c1", "messages", &[]),
        ("message m1", "message", &[]),
        ("watch", "watch", &[]),
        ("contacts", "contacts", &[]),
        ("me", "me", &[]),
        ("channels", "channels", &[]),
        ("members c1", "members", &[]),
        ("search x", "search", &[]),
        ("send --via slack --to C1 --message x", "send", &["send"]),
        ("reply m1 --message x", "reply", &["reply"]),
        ("scheduled list", "scheduled list", &[]),
        (
            "scheduled edit s1 --message x",
            "scheduled edit",
            &["scheduled_edit"],
        ),
        (
            "scheduled cancel s1",
            "scheduled cancel",
            &["scheduled_cancel"],
        ),
        ("scheduled send s1", "scheduled send", &["scheduled_send"]),
        ("react m1 --emoji eyes", "react", &["react"]),
        ("react m1 --remove", "react", &["react"]),
        ("edit m1 --message x", "edit", &["edit"]),
        ("delete m1", "delete", &["delete"]),
        ("delete m1 --for-me", "delete", &["delete"]),
        ("forward m1 --to a@x.com", "forward", &["forward"]),
        ("gmail forward m1 --to a@x.com", "forward", &["forward"]),
        ("slack forward m1 --to C1", "forward", &["forward"]),
        ("telegram forward m1 --to 1", "forward", &["forward"]),
        ("download m1 --out -", "download", &[]),
        ("whatsapp download m1 --out -", "download", &[]),
        ("linkedin download m1 --out -", "download", &[]),
        (
            "linkedin invitations list",
            "linkedin invitations list",
            &[],
        ),
        (
            "linkedin invitations accept 1",
            "linkedin invitations accept",
            &["invitation_accept"],
        ),
        (
            "linkedin invitations ignore 1",
            "linkedin invitations ignore",
            &["invitation_ignore"],
        ),
        ("gmail attachment m1 a1 --out -", "download", &[]),
        ("avatar void-avatar:x --out -", "avatar", &[]),
        ("read m1 c1", "read", &["read", "read"]),
        ("unread m1", "unread", &["unread"]),
        ("archive m1 m2", "archive", &["archive", "archive"]),
        ("archive --before 2024-01-01", "archive", &["archive"]),
        ("unarchive m1 m2", "unarchive", &["unarchive", "unarchive"]),
        ("snooze m1 --until 2099-01-01", "snooze", &["snooze"]),
        ("snooze --list", "snooze list", &[]),
        ("unsnooze m1", "unsnooze", &["unsnooze"]),
        ("mute a b", "mute", &["mute", "mute"]),
        ("mute list", "mute list", &[]),
        ("mute --unmute a", "unmute", &["unmute"]),
        ("unmute a", "unmute", &["unmute"]),
        ("gmail search x", "gmail search", &[]),
        ("gmail thread t1", "gmail thread", &[]),
        ("gmail thread t1 --html", "gmail thread", &[]),
        ("gmail url t1", "gmail url", &[]),
        ("gmail labels", "gmail labels", &[]),
        ("gmail label t1 --add A", "gmail label", &["label"]),
        (
            "gmail batch-modify m1 m2 --remove A",
            "gmail batch-modify",
            &["label", "label"],
        ),
        (
            "gmail unsubscribe m1 --archive-all",
            "gmail unsubscribe",
            &["unsubscribe"],
        ),
        ("gmail unsubscribe m1 --dry-run", "gmail unsubscribe", &[]),
        ("gmail drafts", "gmail draft list", &[]),
        (
            "gmail draft create --to a@x.com --subject s --body b",
            "gmail draft create",
            &["draft_create"],
        ),
        (
            "gmail draft update d1 --to a@x.com --subject s --body b",
            "gmail draft update",
            &["draft_update"],
        ),
        (
            "gmail draft delete d1",
            "gmail draft delete",
            &["draft_delete"],
        ),
        (
            "gmail draft send d1 --if-unchanged m1",
            "gmail draft send",
            &["draft_send"],
        ),
        ("config get hn", "config get", &[]),
        ("config set hn min_score 3", "config set", &["config_set"]),
        ("config add hn keywords a", "config add", &["config_add"]),
        (
            "config remove hn keywords a",
            "config remove",
            &["config_remove"],
        ),
        (
            "config clear hn keywords",
            "config clear",
            &["config_clear"],
        ),
        ("slack react m1 --emoji eyes", "slack react", &["react"]),
        ("slack edit m1 --message x", "slack edit", &["edit"]),
        (
            "slack schedule --to C1 --message x --at 2099-01-01",
            "slack schedule",
            &["send"],
        ),
        ("slack open --to U1", "slack open", &["conversation_open"]),
        ("slack saved", "slack saved", &[]),
        ("slack emoji --search x", "slack emoji", &[]),
        ("calendar", "calendar list", &[]),
        ("calendar week", "calendar list", &[]),
        (
            "calendar create --title t --start 2099-01-01",
            "calendar create",
            &["calendar_create"],
        ),
        ("calendar search x", "calendar search", &[]),
        ("calendar calendars", "calendar calendars", &[]),
        (
            "calendar update e1 --title t",
            "calendar update",
            &["calendar_update"],
        ),
        (
            "calendar respond e1 --status declined",
            "calendar respond",
            &["calendar_respond"],
        ),
        (
            "calendar delete e1",
            "calendar delete",
            &["calendar_delete"],
        ),
        (
            "calendar availability --attendees a@x.com --from 2099-01-01 --to 2099-01-02",
            "calendar availability",
            &[],
        ),
        ("hook list", "hook list", &[]),
        (
            "hook create --name h --trigger new_message --prompt p",
            "hook create",
            &["hook_create"],
        ),
        ("hook edit h --prompt p", "hook edit", &["hook_edit"]),
        ("hook show h", "hook show", &[]),
        ("hook delete h", "hook delete", &["hook_delete"]),
        ("hook enable h", "hook enable", &["hook_enable"]),
        ("hook disable h", "hook disable", &["hook_disable"]),
        ("hook test h", "hook test", &["hook_test"]),
        ("hook push", "hook push", &["hook_push"]),
        ("hook log", "hook log", &[]),
        ("remote status", "remote status", &[]),
        ("remote refresh", "remote refresh", &[]),
        ("remote update", "remote update", &["remote_update"]),
        ("mcp", "mcp", &[]),
        ("update", "update", &["update"]),
    ];

    #[test]
    fn every_command_has_its_path_and_actions() {
        for (line, expected, actions) in SAMPLES {
            let command = parse(line);
            assert_eq!(path(&command), *expected, "{line}");
            let asked: Vec<_> = changes(&command).into_iter().map(|a| a.action).collect();
            assert_eq!(asked, *actions, "{line}");
        }
        for leaf in crate::service::guard::leaf_commands() {
            assert!(
                SAMPLES.iter().any(|(_, path, _)| *path == leaf),
                "add a sample of `void {leaf}`"
            );
        }
    }

    #[test]
    fn actions_hold_no_message_text() {
        for line in [
            "send --via slack --to C1 --message SECRET",
            "reply m1 --message SECRET",
            "forward m1 --to a@x.com --comment SECRET",
            "slack edit m1 --message SECRET",
            "edit m1 --message SECRET",
            "gmail draft create --to a@x.com --subject s --body SECRET",
            "calendar create --title t --start 2099-01-01 --description SECRET",
            "calendar respond e1 --status declined --comment SECRET",
            "config set hn api_key SECRET",
        ] {
            let actions = format!("{:?}", changes(&parse(line)));
            assert!(!actions.contains("SECRET"), "{line}: {actions}");
        }
    }

    #[test]
    fn known_commands_are_those_of_the_help() {
        let known = known_command;
        assert_eq!(
            known("gmail  draft create").as_deref(),
            Some("gmail draft create")
        );
        assert_eq!(known("void inbox").as_deref(), Some("inbox"));
        assert_eq!(known("gmail draft").as_deref(), Some("gmail draft"));
        for unknown in [
            "",
            "void",
            "inbx",
            "gmail drafts",
            "gmail draft crate",
            "inbox x",
        ] {
            assert_eq!(known(unknown), None, "{unknown}");
        }
        for leaf in crate::service::guard::leaf_commands() {
            assert!(known(&leaf).is_some(), "{leaf}");
        }
    }

    #[test]
    fn label_changes_are_summed_up() {
        let command = parse("gmail label t1 --add STARRED,A --remove INBOX,");
        let action = &changes(&command)[0];
        assert_eq!(action.detail.as_deref(), Some("+STARRED +A -INBOX"));
    }

    #[test]
    fn an_ntfy_topic_is_redacted() {
        let command = parse("send --via ntfy --to alerts-0123456789abcdef --message x");
        let recipient = changes(&command)[0].recipient.clone().unwrap();
        assert!(!recipient.contains("0123456789"), "{recipient}");
    }
}
