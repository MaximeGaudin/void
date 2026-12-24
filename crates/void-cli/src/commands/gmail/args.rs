use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct GmailArgs {
    #[command(subcommand)]
    pub command: GmailCommand,
}

#[derive(Debug, Subcommand)]
pub enum GmailCommand {
    /// Search emails using Gmail query syntax (e.g. "newer_than:7d", "from:alice")
    Search(SearchArgs),
    /// View a full email thread
    Thread(ThreadArgs),
    /// Generate Gmail web URL for a thread
    Url(UrlArgs),
    /// List Gmail labels
    Labels(LabelsArgs),
    /// Modify labels on a thread or message
    Label(LabelModifyArgs),
    /// Batch modify labels on multiple messages
    BatchModify(BatchModifyArgs),
    /// Unsubscribe from the mailing list that sent a message
    Unsubscribe(UnsubscribeArgs),
    /// List drafts (hidden: `void gmail draft list`)
    #[command(hide = true)]
    Drafts(DraftsArgs),
    /// Drafts: list, create, update, delete, send
    Draft(DraftCommand),
    /// Download an attachment by id (hidden: use `void download <id> --index N`)
    #[command(hide = true)]
    Attachment(AttachmentArgs),
    /// Forward a message (hidden alias of `void forward`)
    #[command(hide = true)]
    Forward(ForwardArgs),
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Gmail search query (e.g. "newer_than:7d", "from:alice@example.com")
    pub query: String,
    /// Maximum number of results to return
    #[arg(short = 'n', long = "limit", alias = "max", default_value = "20")]
    pub max: u32,
    /// Skip the local store and hit the Gmail API for every message.
    ///
    /// Default reads hydrate from the INBOX mirror when a usable body is already
    /// stored (`in:sent`, drafts, and unsynced mail still go to the API).
    #[arg(long)]
    pub live: bool,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct ThreadArgs {
    /// Thread ID
    pub thread_id: String,
    /// Skip the local store and fetch the live Gmail thread.
    #[arg(long)]
    pub live: bool,
    /// Add the HTML body of each message as `html`, and `content_id` / `inline`
    /// to the attachments. Read live from Gmail (implies --live).
    ///
    /// The HTML is what the sender wrote, not cleaned: show it in a sandbox,
    /// without scripts.
    #[arg(long)]
    pub html: bool,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct UrlArgs {
    /// Thread ID
    pub thread_id: String,
}

#[derive(Debug, Args)]
pub struct LabelsArgs {
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct LabelModifyArgs {
    /// Thread ID to modify
    pub thread_id: String,
    /// Labels to add (comma-separated, e.g. "STARRED,IMPORTANT")
    #[arg(long)]
    pub add: Option<String>,
    /// Labels to remove (comma-separated, e.g. "INBOX,UNREAD")
    #[arg(long)]
    pub remove: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct BatchModifyArgs {
    /// Message IDs to modify
    pub message_ids: Vec<String>,
    /// Labels to add (comma-separated)
    #[arg(long)]
    pub add: Option<String>,
    /// Labels to remove (comma-separated)
    #[arg(long)]
    pub remove: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

/// Follows the List-Unsubscribe header of the message: a one-click request, or
/// else an email, when Gmail verified who wrote the header. Otherwise gives
/// the link to open yourself (`status: "manual"`).
#[derive(Debug, Args)]
pub struct UnsubscribeArgs {
    /// ID of a message of the list
    pub message_id: String,
    /// Then archive the messages of the same list that are in the inbox
    /// (same List-Id, or same sender when there is none)
    #[arg(long)]
    pub archive_all: bool,
    /// Only show what would be done
    #[arg(long)]
    pub dry_run: bool,
    /// Gmail connection to use, for a message that is not in the store
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub struct DraftsArgs {
    /// Maximum number of results (paginates past Gmail's 500-per-page limit)
    #[arg(short = 'n', long = "limit", alias = "max", default_value = "20")]
    pub max: u32,
    /// Only drafts matching this Gmail query (e.g. "to:alice", "subject:invoice")
    #[arg(long, short = 'q')]
    pub query: Option<String>,
    /// Only draftId / messageId / threadId: one list call, no per-draft fetch.
    /// Fastest way to know which threads already carry a draft.
    #[arg(long)]
    pub ids_only: bool,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DraftCommand {
    #[command(subcommand)]
    pub action: DraftAction,
}

#[derive(Debug, Subcommand)]
pub enum DraftAction {
    /// List drafts
    List(DraftsArgs),
    /// Create a new draft
    Create(DraftCreateArgs),
    /// Update an existing draft
    Update(DraftUpdateArgs),
    /// Delete a draft
    Delete(DraftDeleteArgs),
    /// Send a draft as it is in Gmail (thread, attachments, formatting)
    Send(DraftSendArgs),
}

#[derive(Debug, Args)]
pub struct DraftCreateArgs {
    /// Recipient email(s), comma-separated. Optional when --reply-to is set (defaults to reply-all).
    #[arg(long)]
    pub to: Option<String>,
    /// Cc recipient(s), comma-separated
    #[arg(long)]
    pub cc: Option<String>,
    /// Bcc recipient(s), comma-separated
    #[arg(long)]
    pub bcc: Option<String>,
    /// Email subject
    #[arg(long)]
    pub subject: String,
    /// Email body
    #[arg(long = "message", alias = "body")]
    pub body: String,
    /// File to attach. Repeat to attach several files (`--file a.pdf --file b.png`).
    #[arg(long)]
    pub file: Vec<String>,
    /// Message ID to reply to — associates the draft with the thread and sets In-Reply-To headers.
    #[arg(long)]
    pub reply_to: Option<String>,
    /// Append the account's Gmail signature (fetched via users.settings.sendAs).
    /// Pass a body without an existing signature — re-appending doubles it.
    #[arg(long)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature). Defaults to the account default/primary.
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DraftUpdateArgs {
    /// Draft ID to update
    pub draft_id: String,
    /// Recipient email(s), comma-separated
    #[arg(long)]
    pub to: String,
    /// Cc recipient(s), comma-separated
    #[arg(long)]
    pub cc: Option<String>,
    /// Bcc recipient(s), comma-separated
    #[arg(long)]
    pub bcc: Option<String>,
    /// Email subject
    #[arg(long)]
    pub subject: String,
    /// Email body
    #[arg(long = "message", alias = "body")]
    pub body: String,
    /// File to attach. Repeat to attach several files. Replaces the draft's existing
    /// attachments; without it they are kept.
    #[arg(long)]
    pub file: Vec<String>,
    /// Message ID to reply to. Without it the draft keeps its current thread and reply headers.
    #[arg(long)]
    pub reply_to: Option<String>,
    /// Append the account's Gmail signature (fetched via users.settings.sendAs).
    /// Not idempotent: pass a `--message` without an existing signature or it will be duplicated.
    #[arg(long)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature). Defaults to the account default/primary.
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DraftDeleteArgs {
    /// Draft ID to delete
    pub draft_id: String,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DraftSendArgs {
    /// Draft ID to send
    pub draft_id: String,
    /// Only send if the draft still has this message ID (`messageId` of
    /// `gmail draft list`): Gmail gives it a new one at each change.
    #[arg(long, value_name = "MESSAGE_ID")]
    pub if_unchanged: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Message ID (void internal ID)
    pub message_id: String,
    /// Recipient email address
    #[arg(long)]
    pub to: String,
    /// Optional comment to include above the forwarded message
    #[arg(long)]
    pub comment: Option<String>,
    /// Append the account's Gmail signature (fetched via users.settings.sendAs).
    /// Placed between the comment and the forwarded quote (Gmail UI order).
    #[arg(long)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature). Defaults to the account default/primary.
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Cc recipient(s), comma-separated
    #[arg(long)]
    pub cc: Option<String>,
    /// Bcc recipient(s), comma-separated
    #[arg(long)]
    pub bcc: Option<String>,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct AttachmentArgs {
    /// Message ID containing the attachment
    pub message_id: String,
    /// Attachment ID
    pub attachment_id: String,
    /// Output file path (`-` or `/dev/stdout` for stdout)
    #[arg(long)]
    pub out: String,
    /// Gmail connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

impl ForwardArgs {
    /// The `void forward` command this hidden alias stands for.
    pub fn generic(&self) -> crate::commands::forward::ForwardArgs {
        let split = |list: &Option<String>| -> Vec<String> {
            list.iter()
                .flat_map(|s| s.split(','))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        };
        crate::commands::forward::ForwardArgs {
            message_id: self.message_id.clone(),
            to: self.to.clone(),
            comment: self.comment.clone(),
            signature: self.signature,
            signature_from: self.signature_from.clone(),
            cc: split(&self.cc),
            bcc: split(&self.bcc),
            connection: self.connection.clone(),
        }
    }
}
