use clap::Args;
use tracing::info;

use crate::service::writes::{self, ForwardParams};

#[derive(Debug, Default, Args)]
pub struct ForwardArgs {
    /// Message ID to forward
    pub message_id: String,
    /// Recipient (email address, Slack channel/user ID, etc.)
    #[arg(long)]
    pub to: String,
    /// Optional comment to include above the forwarded message
    #[arg(long)]
    pub comment: Option<String>,
    /// Append the account's Gmail signature (gmail only).
    /// Pass a comment/body without an existing signature — re-appending doubles it.
    #[arg(long)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature; gmail only).
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Cc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    pub cc: Vec<String>,
    /// Bcc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    pub bcc: Vec<String>,
    /// Must be the message's own connection (kept for the former
    /// `void slack|telegram|gmail forward --connection`; a message is always
    /// forwarded from its own account)
    #[arg(long, hide = true)]
    pub connection: Option<String>,
}

/// The connector-specific spellings (`void slack|telegram|gmail forward`,
/// hidden aliases): the generic forward, for a message of `connector`.
/// `--connection` may only name the message's own connection.
pub(crate) async fn run_for(connector: &str, args: &ForwardArgs) -> anyhow::Result<()> {
    // Guard first, as `void forward` does: no lookup for a refused agent.
    crate::service::guard::check_outbound_lists(
        crate::context::void_config(),
        "forward",
        &[
            Some(&args.to),
            crate::output::join_list(&args.cc).as_deref(),
            crate::output::join_list(&args.bcc).as_deref(),
        ],
    )?;
    let db = crate::context::open_db()?;
    super::download::message_for(&db, &args.message_id, connector)?;
    run(args).await
}

/// Telegram forwards carry no text: refuse `--comment` instead of dropping
/// it, so the caller does not believe a note was delivered.
fn check_comment_supported(connector: &str) -> anyhow::Result<()> {
    if connector == "telegram" {
        anyhow::bail!(
            "Telegram forwards cannot carry a comment: forward without --comment, then send the note with `void send --via telegram`."
        );
    }
    Ok(())
}

pub async fn run(args: &ForwardArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, to = %args.to, "forward");
    let cfg = crate::context::void_config();
    let db = crate::context::open_db()?;
    let store_path = crate::context::store_path();
    if args.comment.is_some() || args.connection.is_some() {
        let msg = super::resolve::resolve_message(&db, &args.message_id)?;
        if args.comment.is_some() {
            check_comment_supported(&msg.connector)?;
        }
        if let Some(c) = args
            .connection
            .as_deref()
            .filter(|c| *c != msg.connection_id)
        {
            anyhow::bail!(
                "Message {} belongs to connection '{}', not '{c}': a message is forwarded from its own account.",
                args.message_id,
                msg.connection_id
            );
        }
    }

    let cc = crate::output::join_list(&args.cc);
    let bcc = crate::output::join_list(&args.bcc);
    let params = ForwardParams {
        message_id: &args.message_id,
        to: &args.to,
        comment: args.comment.as_deref(),
        signature: args.signature,
        signature_from: args.signature_from.as_deref(),
        cc: cc.as_deref(),
        bcc: bcc.as_deref(),
    };

    let fwd_id = writes::forward(&db, cfg, &store_path, params).await?;
    eprintln!("Message forwarded (id: {fwd_id})");
    crate::output::emit(crate::output::outbound_data(&fwd_id, None))
}

#[cfg(test)]
mod tests {
    use super::check_comment_supported;

    #[test]
    fn a_comment_is_refused_where_it_would_be_dropped() {
        assert!(check_comment_supported("telegram").is_err());
        assert!(check_comment_supported("gmail").is_ok());
        assert!(check_comment_supported("slack").is_ok());
    }
}
