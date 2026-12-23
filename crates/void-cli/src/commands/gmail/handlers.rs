use void_core::connector::Connector;

use crate::commands::connector_factory::build_gmail_connector;

use super::{
    to_gmail_id, AttachmentArgs, BatchModifyArgs, DraftAction, DraftCommand, DraftSendArgs,
    DraftsArgs, ForwardArgs, GmailArgs, GmailCommand, LabelModifyArgs, LabelsArgs, SearchArgs,
    ThreadArgs, UrlArgs,
};

/// Print `data` in the standard `{"data": ..., "error": null}` envelope.
fn print_data<T: serde::Serialize>(data: T) -> anyhow::Result<()> {
    println!(
        "{}",
        crate::service::render(&crate::output::json_wrap(data))?
    );
    Ok(())
}

/// Split a comma-separated label list, dropping empty entries so `"A,"` or
/// `""` never sends an empty label id to Gmail.
fn split_labels(list: Option<&str>) -> Vec<&str> {
    list.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

pub(super) async fn dispatch(args: &GmailArgs) -> anyhow::Result<()> {
    match &args.command {
        GmailCommand::Search(a) => run_search(a).await,
        GmailCommand::Thread(a) => run_thread(a).await,
        GmailCommand::Url(a) => run_url(a),
        GmailCommand::Labels(a) => run_labels(a).await,
        GmailCommand::Label(a) => run_label_modify(a).await,
        GmailCommand::BatchModify(a) => run_batch_modify(a).await,
        GmailCommand::Unsubscribe(a) => super::unsubscribe::run(a).await,
        GmailCommand::Drafts(a) => run_drafts(a).await,
        GmailCommand::Draft(a) => run_draft(a).await,
        GmailCommand::Attachment(a) => run_attachment(a).await,
        GmailCommand::Forward(a) => run_forward(a).await,
    }
}

async fn run_search(args: &SearchArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;
    let messages = connector
        .search_api(&args.query, args.max, args.live)
        .await?;

    let items: Vec<_> = messages
        .iter()
        .map(void_gmail::api::MessageView::summary)
        .collect();
    print_data(items)?;
    Ok(())
}

async fn run_thread(args: &ThreadArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;
    let thread_id = to_gmail_id(&args.thread_id, connector.connection_id());
    let thread = connector
        .get_thread(thread_id, args.live || args.html)
        .await?;

    let messages = thread.messages.iter().flatten();
    let msgs: Vec<_> = if args.html {
        messages
            .zip(connector.thread_html(&thread).await?)
            .map(|(m, html)| void_gmail::api::MessageView::with_html(m, html))
            .collect()
    } else {
        messages.map(void_gmail::api::MessageView::full).collect()
    };
    print_data(serde_json::json!({
        "threadId": thread.id,
        "messages": msgs,
    }))?;
    Ok(())
}

fn run_url(args: &UrlArgs) -> anyhow::Result<()> {
    let url = void_gmail::connector::GmailConnector::gmail_url(to_gmail_id(&args.thread_id, ""));
    println!("{url}");
    Ok(())
}

async fn run_labels(args: &LabelsArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;
    let labels = connector.list_labels().await?;

    let items: Vec<serde_json::Value> = labels
        .iter()
        .map(|l| {
            serde_json::json!({
                "id": l.id,
                "name": l.name,
                "type": l.label_type,
                "messagesTotal": l.messages_total,
                "messagesUnread": l.messages_unread,
            })
        })
        .collect();
    print_data(items)?;
    Ok(())
}

async fn run_label_modify(args: &LabelModifyArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;

    let add_labels = split_labels(args.add.as_deref());
    let remove_labels = split_labels(args.remove.as_deref());

    if add_labels.is_empty() && remove_labels.is_empty() {
        anyhow::bail!("Specify at least --add or --remove labels.");
    }

    let thread_id = to_gmail_id(&args.thread_id, connector.connection_id());
    connector
        .modify_thread_labels(thread_id, &add_labels, &remove_labels)
        .await?;

    eprintln!(
        "Thread {} labels modified (added: {:?}, removed: {:?}).",
        args.thread_id, add_labels, remove_labels
    );
    Ok(())
}

async fn run_batch_modify(args: &BatchModifyArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;

    let add_labels = split_labels(args.add.as_deref());
    let remove_labels = split_labels(args.remove.as_deref());

    if add_labels.is_empty() && remove_labels.is_empty() {
        anyhow::bail!("Specify at least --add or --remove labels.");
    }

    let ids: Vec<&str> = args
        .message_ids
        .iter()
        .map(|s| to_gmail_id(s, connector.connection_id()))
        .collect();
    connector
        .batch_modify(&ids, &add_labels, &remove_labels)
        .await?;

    eprintln!(
        "Batch modified {} messages (added: {:?}, removed: {:?}).",
        ids.len(),
        add_labels,
        remove_labels
    );
    Ok(())
}

async fn run_drafts(args: &DraftsArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;
    let query = args.query.as_deref();

    let items: Vec<serde_json::Value> = if args.ids_only {
        connector
            .list_draft_refs(args.max, query)
            .await?
            .iter()
            .map(|r| {
                serde_json::json!({
                    "draftId": r.id,
                    "messageId": r.message.as_ref().map(|m| m.id.as_str()),
                    "threadId": r.message.as_ref().map(|m| m.thread_id.as_str()),
                })
            })
            .collect()
    } else {
        connector
            .list_drafts(args.max, query)
            .await?
            .iter()
            .map(|d| {
                let msg = d.message.as_ref();
                serde_json::json!({
                    "draftId": d.id,
                    "messageId": msg.and_then(|m| m.id.as_deref()),
                    "threadId": msg.and_then(|m| m.thread_id.as_deref()),
                    "to": msg.and_then(|m| m.get_header("To")),
                    "cc": msg.and_then(|m| m.get_header("Cc")),
                    "bcc": msg.and_then(|m| m.get_header("Bcc")),
                    "subject": msg.and_then(|m| m.get_header("Subject")),
                    "snippet": msg.and_then(|m| m.snippet.clone()),
                })
            })
            .collect()
    };
    print_data(items)?;
    Ok(())
}

/// `{draftId, messageId, threadId}` for create/update: the message and thread
/// ids are what a caller needs next (open the draft in Gmail, find it in a
/// thread), and Gmail already returns them in the same response.
fn draft_ids_json(draft: &void_gmail::api::GmailDraft) -> serde_json::Value {
    if let Some(id) = &draft.id {
        crate::service::journal::object(id);
    }
    let msg = draft.message.as_ref();
    serde_json::json!({
        "draftId": draft.id.as_deref().unwrap_or("?"),
        "messageId": msg.and_then(|m| m.id.as_deref()),
        "threadId": msg.and_then(|m| m.thread_id.as_deref()),
    })
}

async fn run_draft(args: &DraftCommand) -> anyhow::Result<()> {
    match &args.action {
        DraftAction::List(a) => run_drafts(a).await,
        DraftAction::Create(a) => {
            let connector = build_gmail_connector(a.connection.as_deref())?;
            let files: Vec<&std::path::Path> = a.file.iter().map(std::path::Path::new).collect();
            let reply_to = a
                .reply_to
                .as_deref()
                .map(|id| to_gmail_id(id, connector.connection_id()));
            let draft = connector
                .create_draft(
                    void_gmail::connector::DraftRecipients {
                        to: a.to.as_deref(),
                        cc: a.cc.as_deref(),
                        bcc: a.bcc.as_deref(),
                    },
                    &a.subject,
                    &a.body,
                    reply_to,
                    &files,
                    void_gmail::connector::ComposeSignature::from_flags(
                        a.signature,
                        a.signature_from.as_deref(),
                    ),
                )
                .await?;

            print_data(draft_ids_json(&draft))?;
            Ok(())
        }
        DraftAction::Update(a) => {
            let connector = build_gmail_connector(a.connection.as_deref())?;
            let files: Vec<&std::path::Path> = a.file.iter().map(std::path::Path::new).collect();
            let reply_to = a
                .reply_to
                .as_deref()
                .map(|id| to_gmail_id(id, connector.connection_id()));
            let draft = connector
                .update_draft(
                    &a.draft_id,
                    void_gmail::connector::ComposeRecipients {
                        to: &a.to,
                        cc: a.cc.as_deref(),
                        bcc: a.bcc.as_deref(),
                    },
                    &a.subject,
                    &a.body,
                    reply_to,
                    &files,
                    void_gmail::connector::ComposeSignature::from_flags(
                        a.signature,
                        a.signature_from.as_deref(),
                    ),
                )
                .await?;

            print_data(draft_ids_json(&draft))?;
            Ok(())
        }
        DraftAction::Delete(a) => {
            let connector = build_gmail_connector(a.connection.as_deref())?;
            connector.delete_draft(&a.draft_id).await?;

            print_data(serde_json::json!({ "deleted": true }))?;
            Ok(())
        }
        DraftAction::Send(a) => run_draft_send(a).await,
    }
}

/// A draft sent by an agent is a message it sends: same guard, on the
/// recipients the draft has in Gmail.
async fn run_draft_send(args: &DraftSendArgs) -> anyhow::Result<()> {
    use crate::service::{guard, journal};

    const ACTION: &str = "gmail draft send";
    let cfg = crate::context::config();
    let agent = guard::AgentContext::detect();
    guard::ensure_agent_may_send(cfg, &agent, ACTION)?;

    let connector = build_gmail_connector(args.connection.as_deref())?;
    journal::connection(connector.connection_id());
    let if_unchanged = args
        .if_unchanged
        .as_deref()
        .map(|id| to_gmail_id(id, connector.connection_id()));
    let limited = guard::has_recipient_list(cfg, &agent);
    let draft = connector
        .draft_to_send(&args.draft_id, if_unchanged, limited)
        .await?;
    journal::recipient(&draft.shown_recipients);
    if let Some(subject) = &draft.subject {
        journal::subject(subject);
    }
    // Without a list they are not read one by one; a list then refuses.
    let recipients: Vec<_> = draft
        .recipients()
        .unwrap_or_default()
        .iter()
        .map(|address| guard::Recipient::new([address]))
        .collect();
    guard::check_recipients(cfg, &agent, ACTION, &recipients)?;

    let sent = connector.send_draft(&draft).await?;
    journal::object(&sent.id);
    print_data(serde_json::json!({
        "id": sent.id,
        "thread_id": sent.thread_id,
        "status": "sent",
    }))
}

/// `void gmail forward`: hidden alias of `void forward`.
async fn run_forward(args: &ForwardArgs) -> anyhow::Result<()> {
    crate::commands::forward::run_for("gmail", &args.generic()).await
}

async fn run_attachment(args: &AttachmentArgs) -> anyhow::Result<()> {
    let connector = build_gmail_connector(args.connection.as_deref())?;
    let data = connector
        .get_attachment_data(
            to_gmail_id(&args.message_id, connector.connection_id()),
            &args.attachment_id,
        )
        .await?;

    crate::commands::write_download(&args.out, &data)?;
    eprintln!("Attachment saved to {} ({} bytes).", args.out, data.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_labels;

    #[test]
    fn split_labels_drops_empty_entries() {
        assert_eq!(split_labels(Some("STARRED, INBOX")), ["STARRED", "INBOX"]);
        assert_eq!(split_labels(Some("STARRED,")), ["STARRED"]);
        assert!(split_labels(Some("")).is_empty());
        assert!(split_labels(Some(" , ")).is_empty());
        assert!(split_labels(None).is_empty());
    }
}
