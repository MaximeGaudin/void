//! `void gmail unsubscribe`: leave the mailing list that sent a message.

use serde_json::{json, Value};
use void_core::config::VoidConfig;
use void_core::connector::Connector;
use void_core::db::Database;
use void_gmail::connector::{
    GmailConnector, ListMessages, OneClickOutcome, UnsubscribeMethod, UnsubscribePlan,
};

use super::{to_gmail_id, UnsubscribeArgs};
use crate::commands::connector_factory::build_gmail_connector;
use crate::service::{guard, journal, writes};

const ACTION: &str = "gmail unsubscribe";

pub(super) async fn run(args: &UnsubscribeArgs) -> anyhow::Result<()> {
    let cfg = crate::context::config();
    let db = crate::context::open_db()?;
    let (connector, gmail_id) = locate(cfg, &db, args)?;
    let plan = connector.unsubscribe_plan(&gmail_id).await?;
    let mut data = describe(&args.message_id, &plan);
    // Before anything is sent: a list that cannot be read stops here.
    let to_archive = match args.archive_all {
        true => Some(connector.inbox_messages_of_list(&db, &plan).await?),
        false => None,
    };
    if args.dry_run {
        data["status"] = json!("dry_run");
        if let Some(list) = to_archive {
            data["would_archive"] = json!(list.message_ids);
            data["archive_matched_by"] = json!(list.matched_by);
        }
        return crate::output::emit_envelope(&json!({ "data": data, "error": null }));
    }

    let error = act(cfg, &connector, &plan, &mut data).await?;
    let error = match (error, to_archive) {
        (None, Some(list)) if data["status"] == "requested" => {
            archive(cfg, &db, list, &mut data).await?
        }
        (error, _) => error,
    };
    crate::output::emit_envelope(&json!({ "data": data, "error": error }))
}

/// The connection that received the message, and its id in Gmail.
fn locate(
    cfg: &VoidConfig,
    db: &Database,
    args: &UnsubscribeArgs,
) -> anyhow::Result<(GmailConnector, String)> {
    let given = args.connection.as_deref();
    let Some(msg) = db.get_message(&args.message_id)? else {
        let connector = build_gmail_connector(given)?;
        let id = to_gmail_id(&args.message_id, connector.connection_id()).to_string();
        return Ok((connector, id));
    };
    if msg.connector != void_gmail::CONNECTOR_ID {
        anyhow::bail!(
            "Message {} is from {}: only Gmail messages can be unsubscribed from",
            args.message_id,
            msg.connector
        );
    }
    let own = writes::connection_of_message(cfg, &msg);
    let connection = match (&own, given) {
        (Ok(own), Some(given)) if own.id != given => anyhow::bail!(
            "Message {} belongs to connection '{}', not '{given}'",
            args.message_id,
            own.id
        ),
        // Stored under the address of the account, not the connection's name.
        (Err(_), Some(given)) => given,
        (Ok(own), _) => &own.id,
        (Err(_), None) => return Err(own.unwrap_err()),
    };
    let connector = build_gmail_connector(Some(connection))?;
    journal::message(0, &msg);
    Ok((connector, msg.external_id))
}

/// What is known of the list and how it can be left.
fn describe(message_id: &str, plan: &UnsubscribePlan) -> Value {
    let mut data = json!({
        "message_id": message_id,
        "status": "manual",
        "method": "manual",
        "url": plan.url,
        "mailto": plan.mailto,
        "reason": null,
        "sender": plan.sender,
        "list_id": plan.list_id,
        "signed_by": plan.signed_by,
    });
    match &plan.method {
        UnsubscribeMethod::OneClick(_) => data["method"] = json!("one_click"),
        UnsubscribeMethod::Mailto(mail) => {
            data["method"] = json!("mailto");
            data["email"] = json!({
                "from": mail.from,
                "to": mail.to,
                "subject": mail.subject,
                "body": mail.body,
            });
        }
        UnsubscribeMethod::Manual(why) => data["reason"] = json!(why),
    }
    data
}

/// Leave the list, and complete `data` with the result. Returns what went
/// wrong once the request was made; an error before that is a refusal.
async fn act(
    cfg: &VoidConfig,
    connector: &GmailConnector,
    plan: &UnsubscribePlan,
    data: &mut Value,
) -> anyhow::Result<Option<String>> {
    let agent = guard::AgentContext::detect();
    match &plan.method {
        UnsubscribeMethod::OneClick(url) => {
            guard::check_unsubscribe_request(cfg, &agent)?;
            journal::recipient(url.host_str().unwrap_or_default());
            let outcome = connector
                .unsubscribe_one_click(url)
                .await
                .map_err(guard::refusal)?;
            if let OneClickOutcome::Failed(why) = outcome {
                data["status"] = json!("failed");
                data["reason"] = json!(why);
                return Ok(Some(format!("the unsubscribe request failed: {why}")));
            }
        }
        UnsubscribeMethod::Mailto(mail) => {
            journal::recipient(&mail.to);
            let to = [guard::Recipient::new([&mail.to])];
            guard::check_recipients(cfg, &agent, ACTION, &to)?;
            let id = connector.send_unsubscribe_mail(mail).await?;
            journal::object(&id);
            data["sent_id"] = json!(id);
        }
        UnsubscribeMethod::Manual(_) => {
            journal::unchanged();
            return Ok(None);
        }
    }
    data["status"] = json!("requested");
    journal::done();
    Ok(None)
}

/// Archive `list` as `void archive` does. The list is already left: what goes
/// wrong here is told next to that, not instead.
async fn archive(
    cfg: &VoidConfig,
    db: &Database,
    list: ListMessages,
    data: &mut Value,
) -> anyhow::Result<Option<String>> {
    data["archive_matched_by"] = json!(list.matched_by);
    data["archived"] = json!([]);
    if list.message_ids.is_empty() {
        return Ok(None);
    }
    let store_path = crate::context::store_path();
    let params = writes::ArchiveParams {
        message_ids: &list.message_ids,
        before: None,
        connector: None,
    };
    let archived = writes::archive(db, cfg, &store_path, params);
    match journal::also("archive", list.message_ids.len(), archived).await {
        Ok(mut result) => {
            data["archived"] = result["data"].take();
            Ok(result["error"].as_str().map(String::from))
        }
        Err(e) => Ok(Some(format!("the messages were not archived: {e:#}"))),
    }
}
