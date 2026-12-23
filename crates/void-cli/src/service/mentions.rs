//! Mentions in what `send`, `reply` and `slack schedule` write.
//!
//! Nobody is notified unless `--mention` or `--mention-everyone` says so. A
//! text can be written by an agent, or copied from a stranger's message, and
//! Slack and Telegram read mentions in it: those that were not asked for are
//! sent as plain text, with a warning. WhatsApp never does.

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;

use void_core::db::Database;
use void_core::mentions::{contains_mention, placeholder, slack_mentions, MentionKind};
use void_core::models::Message;
use void_slack::connector as slack;
use void_telegram::mentions as telegram;

use crate::service::guard::{self, AgentContext, Recipient};

/// Who a message notifies, for the CLI and the MCP tools.
#[derive(Debug, Clone, Default, Args, Deserialize, JsonSchema)]
pub struct MentionArgs {
    /// Notify this person (repeatable): Slack user or user group ID, phone
    /// number or JID on WhatsApp, @username or numeric ID on Telegram. Its
    /// place in the text is @{<id>}, else it goes first
    #[arg(long, value_name = "ID")]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<Vec<String>>", transform = crate::output::no_schema_default)]
    pub mention: Vec<String>,
    /// Notify everyone in the channel, or only those active (here); Slack only.
    /// Its place in the text is @{channel}, @{here} or @{everyone}
    #[arg(long, value_name = "WHO", value_parser = ["channel", "here", "everyone"])]
    pub mention_everyone: Option<String>,
}

const EVERYONE: &[&str] = &["channel", "here", "everyone"];

/// A text ready to send.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outgoing {
    pub text: String,
    /// People the connector itself must notify: their place in `text` is
    /// still `@{<id>}`.
    pub notify: Vec<String>,
    pub warnings: Vec<String>,
}

impl Outgoing {
    /// The people `text`, one of the messages of a send, notifies.
    pub fn notified_in(&self, text: &str) -> Vec<String> {
        let placed = |id: &&String| text.contains(&placeholder(id));
        self.notify.iter().filter(placed).cloned().collect()
    }
}

impl MentionArgs {
    /// For the journal: `mentions U1, everyone`.
    pub fn describe(&self) -> Option<String> {
        let everyone = self.mention_everyone.as_ref().map(|who| format!("@{who}"));
        let all: Vec<String> = self.mention.iter().cloned().chain(everyone).collect();
        (!all.is_empty()).then(|| format!("mentions {}", all.join(", ")))
    }

    fn ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        for id in self.mention.iter().map(|id| id.trim()) {
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// Refuse what `connector` cannot do and what the agent may not.
    pub fn check(&self, ctx: &AgentContext, connector: &str) -> anyhow::Result<()> {
        if let Some(who) = &self.mention_everyone {
            anyhow::ensure!(
                EVERYONE.contains(&who.as_str()),
                "invalid --mention-everyone '{who}': channel, here or everyone"
            );
            guard::ensure_agent_may_mention_everyone(ctx)?;
            anyhow::ensure!(
                connector == void_slack::CONNECTOR_ID,
                "--mention-everyone is only supported for Slack, not for {connector}"
            );
        }
        for id in self.ids() {
            match connector {
                void_slack::CONNECTOR_ID => slack::parse_mention_id(id).map(drop)?,
                void_whatsapp::CONNECTOR_ID => void_whatsapp::connector::check_mention(id)?,
                void_telegram::CONNECTOR_ID => telegram::parse_person(id).map(drop)?,
                _ => anyhow::bail!(
                    "--mention is only supported for Slack, WhatsApp and Telegram, not for {connector}"
                ),
            }
        }
        Ok(())
    }

    /// The people mentioned, for the allow-lists: a message reaches them as it
    /// reaches its recipient.
    pub fn recipients(
        &self,
        db: &Database,
        connector: &str,
        connection_id: &str,
    ) -> anyhow::Result<Vec<Recipient>> {
        let mut recipients = Vec::new();
        for id in self.ids() {
            let mut aliases = vec![id.to_string()];
            match connector {
                void_slack::CONNECTOR_ID => aliases.push(slack::parse_mention_id(id)?.1),
                void_whatsapp::CONNECTOR_ID => {
                    let jid = void_whatsapp::connector::normalize_recipient(id)?.to_string();
                    let alias = db.get_sync_state(&format!("{connection_id}/jid-alias"), &jid)?;
                    for jid in [Some(jid), alias].into_iter().flatten() {
                        if let Some(phone) = jid.strip_suffix("@s.whatsapp.net") {
                            aliases.extend([phone.to_string(), format!("+{phone}")]);
                        }
                        aliases.push(jid);
                    }
                }
                void_telegram::CONNECTOR_ID => {
                    let name = id.trim_start_matches('@');
                    if name.parse::<i64>().is_err() {
                        aliases.extend([name.to_string(), format!("@{name}")]);
                    }
                }
                _ => {}
            }
            recipients.push(Recipient::new(aliases));
        }
        Ok(recipients)
    }

    /// `text` as it must be sent. Call [`Self::check`] first.
    pub fn render(&self, connector: &str, text: &str) -> anyhow::Result<Outgoing> {
        match connector {
            void_slack::CONNECTOR_ID => {
                let ids = self.ids();
                let people: Vec<(MentionKind, String)> = ids
                    .into_iter()
                    .map(slack::parse_mention_id)
                    .collect::<anyhow::Result<_>>()?;
                let rendered =
                    slack::render_mentions(text, &people, self.mention_everyone.as_deref(), &[]);
                Ok(Outgoing {
                    text: rendered.text,
                    notify: Vec::new(),
                    warnings: plain_text_warning(&rendered.neutralized, true),
                })
            }
            void_telegram::CONNECTOR_ID => {
                let people: Vec<(String, telegram::Person)> = self
                    .ids()
                    .into_iter()
                    .map(|id| Ok((id.to_string(), telegram::parse_person(id)?)))
                    .collect::<anyhow::Result<_>>()?;
                let (text, plain) = telegram::render_mentions(text, &people);
                let numeric = people
                    .into_iter()
                    .filter(|(_, person)| matches!(person, telegram::Person::Id(_)))
                    .map(|(id, _)| id)
                    .collect();
                Ok(placed(text, numeric, plain_text_warning(&plain, false)))
            }
            _ => Ok(placed(
                text.to_string(),
                self.ids().into_iter().map(str::to_string).collect(),
                Vec::new(),
            )),
        }
    }
}

/// `text` with a place for each of `notify`, so that the one message of a send
/// that carries the text is the one that notifies.
fn placed(text: String, notify: Vec<String>, warnings: Vec<String>) -> Outgoing {
    let first: Vec<String> = notify
        .iter()
        .map(|id| placeholder(id))
        .filter(|place| !text.contains(place))
        .collect();
    let first = first.join(" ");
    let text = match (first.is_empty(), text.is_empty()) {
        (true, _) => text,
        (_, true) => first,
        _ => format!("{first} {text}"),
    };
    Outgoing {
        text,
        notify,
        warnings,
    }
}

fn plain_text_warning(neutralized: &[String], slack: bool) -> Vec<String> {
    if neutralized.is_empty() {
        return Vec::new();
    }
    let how = if slack {
        "--mention <id>, or --mention-everyone for @channel, @here and @everyone"
    } else {
        "--mention <id>"
    };
    vec![format!(
        "sent as plain text, nobody is notified by it: {}. To notify someone, use {how}",
        neutralized.join(", ")
    )]
}

pub fn warn(warnings: &[String]) {
    for warning in warnings {
        eprintln!("Warning: {warning}");
    }
}

/// The comment of a forward: it mentions nobody.
pub fn plain_comment(connector: &str, comment: &str) -> anyhow::Result<Outgoing> {
    MentionArgs::default().render(connector, comment)
}

/// The new text of `msg`. The mentions the message already has can stay; an
/// edit adds none.
pub fn render_edit(msg: &Message, text: &str) -> Outgoing {
    let body = msg.body.as_deref().unwrap_or_default();
    match msg.connector.as_str() {
        void_slack::CONNECTOR_ID => {
            let kept = slack_mentions(body);
            let rendered = slack::render_mentions(text, &[], None, &kept);
            Outgoing {
                text: rendered.text,
                notify: Vec::new(),
                warnings: edit_warning(&rendered.neutralized),
            }
        }
        void_telegram::CONNECTOR_ID => {
            let (before, after) = (body.to_lowercase(), text.to_lowercase());
            let kept: Vec<(String, telegram::Person)> = telegram::render_mentions(text, &[])
                .1
                .into_iter()
                .filter(|name| {
                    let name = name.to_lowercase();
                    contains_mention(&before, &name) && contains_mention(&after, &name)
                })
                .map(|name| (name.clone(), telegram::Person::Username(name)))
                .collect();
            let (text, plain) = telegram::render_mentions(text, &kept);
            Outgoing {
                text,
                notify: Vec::new(),
                warnings: edit_warning(&plain),
            }
        }
        _ => Outgoing {
            text: text.to_string(),
            ..Outgoing::default()
        },
    }
}

fn edit_warning(neutralized: &[String]) -> Vec<String> {
    if neutralized.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "written as plain text: {}. An edit does not add mentions: send a new message with --mention",
        neutralized.join(", ")
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(mention: &[&str], everyone: Option<&str>) -> MentionArgs {
        MentionArgs {
            mention: mention.iter().map(|id| id.to_string()).collect(),
            mention_everyone: everyone.map(str::to_string),
        }
    }

    #[test]
    fn slack_markup_is_written_only_when_asked_for() {
        let typed = "hi <@U0AAA> <!channel>";
        let out = args(&[], None).render("slack", typed).unwrap();
        assert_eq!(out.text, "hi &lt;@U0AAA> &lt;!channel>");
        assert_eq!(out.warnings.len(), 1);
        let out = args(&["U0AAA"], Some("here"))
            .render("slack", "@{here} ask @{U0AAA}")
            .unwrap();
        assert_eq!(out.text, "<!here> ask <@U0AAA>");
        assert!(out.warnings.is_empty() && out.notify.is_empty());
    }

    #[test]
    fn whatsapp_and_numeric_telegram_ids_are_left_to_the_connector() {
        let out = args(&["+33 6 12 34 56 78"], None)
            .render("whatsapp", "hello @33999999999")
            .unwrap();
        assert_eq!(out.text, "@{+33 6 12 34 56 78} hello @33999999999");
        assert_eq!(out.notified_in(&out.text), ["+33 6 12 34 56 78"]);
        // The other files of the same send carry no text.
        assert!(out.notified_in("").is_empty());

        let out = args(&["42", "@bobby"], None)
            .render("telegram", "@{42}, @{@bobby} and @alice")
            .unwrap();
        assert_eq!(out.text, "@{42}, @bobby and @\u{2060}alice");
        assert_eq!(out.notify, ["42"]);
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn other_connectors_refuse_mentions() {
        let me = AgentContext::default();
        for connector in ["gmail", "linkedin", "imessage", "reddit"] {
            assert!(args(&["U0AAA"], None).check(&me, connector).is_err());
            args(&[], None).check(&me, connector).unwrap();
            let out = args(&[], None).render(connector, "@alice <@U1>").unwrap();
            assert_eq!(out.text, "@alice <@U1>");
        }
        assert!(args(&[], Some("channel")).check(&me, "whatsapp").is_err());
        assert!(args(&["Alice"], None).check(&me, "slack").is_err());
        args(&["U0AAA", "S0BBB"], Some("channel"))
            .check(&me, "slack")
            .unwrap();
    }

    #[test]
    fn an_edit_keeps_mentions_and_adds_none() {
        let mut msg: Message = serde_json::from_value(serde_json::json!({
            "id": "m", "conversation_id": "c", "connection_id": "s", "connector": "slack",
            "external_id": "e", "sender": "U0ME", "body": "<@U0AAA> hi", "timestamp": 1,
            "synced_at": null, "is_archived": false, "is_saved": false
        }))
        .unwrap();
        let out = render_edit(&msg, "<@U0AAA> <@U0BBB>");
        assert_eq!(out.text, "<@U0AAA> &lt;@U0BBB>");
        assert_eq!(out.warnings.len(), 1);
        msg.connector = "telegram".into();
        msg.body = Some("@Alice hi".into());
        let out = render_edit(&msg, "@alice @bobby");
        assert_eq!(out.text, "@alice @\u{2060}bobby");
        assert_eq!(render_edit(&msg, "bye").text, "bye");
    }

    #[test]
    fn a_mentioned_person_is_a_recipient_under_each_address() {
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("wa/jid-alias", "77@lid", "33612345678@s.whatsapp.net")
            .unwrap();
        let mentioned = args(&["77@lid"], None);
        let found = mentioned.recipients(&db, "whatsapp", "wa").unwrap();
        let by_phone = Recipient::new(["77@lid", "33612345678", "+33612345678"]);
        assert_eq!(found.len(), 1);
        for listed in ["+33612345678", "33612345678@s.whatsapp.net", "77@lid"] {
            assert!(found[0].is(listed), "{listed}");
        }
        assert!(!found[0].is("+33999999999"));
        assert!(by_phone.is("77@LID"));
    }
}
