use schemars::JsonSchema;
use serde::Deserialize;

use rmcp::transport::stdio;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerConfig},
    tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt,
};

use crate::commands::archive::{ArchiveArgs, UnarchiveArgs};
use crate::commands::calendar::ListArgs;
use crate::commands::channels::ChannelsArgs;
use crate::commands::contacts::ContactsArgs;
use crate::commands::delete::DeleteArgs;
use crate::commands::forward::ForwardArgs;
use crate::commands::inbox::{ConversationsArgs, InboxArgs};
use crate::commands::members::MembersArgs;
use crate::commands::messages::MessagesArgs;
use crate::commands::mute::{resolve::resolve_all, MuteArgs};
use crate::commands::react::ReactArgs;
use crate::commands::read::{ReadArgs, UnreadArgs};
use crate::commands::reply::ReplyArgs;
use crate::commands::search::SearchArgs;
use crate::commands::send::SendArgs;
use crate::commands::slack::{EditArgs, SlackArgs, SlackCommand};
use crate::output::resolve_connector_filter;
use crate::service::exec::{self, ExecParams};
use crate::service::health;
use crate::service::reads::{self, SlackSavedQuery};
use crate::service::writes::{self, MuteParams, OutboundResult};
use crate::Command;

#[derive(Clone)]
pub struct VoidMcpServer {
    #[allow(dead_code)]
    tool_router: rmcp::handler::server::tool::ToolRouter<Self>,
}

impl VoidMcpServer {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema, Default)]
struct HealthToolParams {}

// The write tools take the CLI's own parameter structs too (CLI-23):
// `SendArgs`, `ReplyArgs`, `ReactArgs`, `ForwardArgs`, `EditArgs`, `ArchiveArgs`,
// `UnarchiveArgs` and `MuteArgs`. CLI-only fields are `#[serde(skip)]`, and `cc`/`bcc` keep the
// tools' comma-separated string.

#[derive(Debug, Deserialize, JsonSchema)]
struct SlackSavedToolParams {
    connection: Option<String>,
    #[serde(default = "default_size", alias = "limit")]
    size: i64,
    #[serde(default = "default_page")]
    page: i64,
    /// Put names in place of the mentions in the bodies; default true
    #[serde(default = "default_true")]
    resolve_mentions: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RunToolParams {
    /// void CLI arguments after the binary name (e.g. ["slack", "saved", "-n", "10"])
    args: Vec<String>,
    #[serde(default)]
    no_context: bool,
    /// Kill the command after this many seconds (default 120, at most 600)
    timeout_secs: Option<u64>,
}

/// `?` for tool handlers: an `Err(CallToolResult)` is the tool's answer.
macro_rules! tool_try {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => return Ok(err),
        }
    };
}

/// The context for this tool call: re-read when `config.toml` changed (and
/// in remote mode when the snapshot may be stale), so a long-running server
/// applies the current `[mcp]` rules and connections.
fn live() -> Result<std::sync::Arc<void_core::store::ResolvedContext>, CallToolResult> {
    crate::context::current().map_err(tool_failure)
}

fn require_local_store_for_writes() -> Option<CallToolResult> {
    if live().is_ok_and(|ctx| ctx.is_remote()) {
        Some(tool_err(
            "MCP write tools require local store mode; run `void mcp` on the machine that hosts the sync daemon",
        ))
    } else {
        None
    }
}

fn exec_to_tool_result(result: exec::ExecResult) -> CallToolResult {
    if result.exit_code != 0 {
        // Items of a batch failed: the envelope says which, and has the rest.
        if let Ok(envelope) = serde_json::from_str::<serde_json::Value>(result.stdout.trim()) {
            if envelope["data"].is_array() && envelope["error"].is_string() {
                return json_result(envelope);
            }
        }
        let mut msg = result.stdout.trim().to_string();
        if !result.stderr.trim().is_empty() {
            if !msg.is_empty() {
                msg.push('\n');
            }
            msg.push_str(result.stderr.trim());
        }
        if msg.is_empty() {
            msg = format!("void exited with code {}", result.exit_code);
        }
        return tool_err(msg);
    }

    let stdout = result.stdout.trim();
    if stdout.is_empty() {
        // Success with no stdout — omit informational stderr so agents don't
        // treat status lines as failures.
        return tool_ok(serde_json::json!({ "stdout": "" }));
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout) {
        // CLI JSON envelopes already carry errors in-band; drop stderr noise.
        return json_result(val);
    }

    let mut wrap = serde_json::json!({ "stdout": stdout });
    let stderr = result.stderr.trim();
    if !stderr.is_empty() {
        wrap["stderr"] = serde_json::Value::String(stderr.to_string());
    }
    tool_ok(wrap)
}

/// `--store` for a `run` child. Locally it is the store in use. In remote
/// mode the child reads `--store` as the path on the remote host, so only the
/// user's own `--store` may be forwarded, never the local cache directory
/// that [`crate::context::store_path`] returns there.
fn child_store_arg(
    remote: bool,
    user_override: Option<std::path::PathBuf>,
    resolved: std::path::PathBuf,
) -> Option<std::path::PathBuf> {
    if remote {
        user_override
    } else {
        Some(resolved)
    }
}

/// Run a tool as `command`: checked against the hook's permissions and
/// recorded in its journal like the command itself.
async fn recorded<T>(
    command: &Command,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let open = || Ok(crate::context::current()?.open_database_writable()?);
    crate::service::journal::recorded(command, open, fut).await
}

/// [`recorded`] for a tool that reads, given as the command line it stands for.
async fn read_as(
    command_line: &[&str],
    fut: impl std::future::Future<Output = anyhow::Result<serde_json::Value>>,
) -> CallToolResult {
    use clap::Parser;
    let argv = std::iter::once(&"void").chain(command_line);
    let parsed = crate::cli::Cli::try_parse_from(argv).map(|cli| cli.command);
    match parsed {
        Ok(Some(command)) => service_result(recorded(&command, fut).await),
        _ => tool_err(format!("internal error: no command {command_line:?}")),
    }
}

fn open_db() -> Result<void_core::db::Database, CallToolResult> {
    live()?.open_database().map_err(tool_err)
}

// The read tools take the CLI's own parameter structs (CLI-23): one
// definition per command, so names and defaults cannot drift between
// `void <command>` and the MCP tool. `enrich_context` is the MCP spelling
// of the CLI's global `--no-context`.

#[derive(Debug, Deserialize, JsonSchema)]
struct InboxToolParams {
    #[serde(flatten)]
    args: InboxArgs,
    /// Attach related messages (thread/context); default true
    #[serde(default = "default_true")]
    enrich_context: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MessagesToolParams {
    #[serde(flatten)]
    args: MessagesArgs,
    /// Attach related messages (thread/context); default true
    #[serde(default = "default_true")]
    enrich_context: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchToolParams {
    #[serde(flatten)]
    args: SearchArgs,
    /// Attach related messages (thread/context); default true
    #[serde(default = "default_true")]
    enrich_context: bool,
}

use crate::output::default_true;

fn default_size() -> i64 {
    50
}

fn default_page() -> i64 {
    1
}

fn json_result(value: serde_json::Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|e| {
        format!("{{\"data\": null, \"error\": \"failed to serialize response: {e}\"}}")
    });
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn tool_ok<T: serde::Serialize>(data: T) -> CallToolResult {
    json_result(serde_json::json!({ "data": data, "error": serde_json::Value::Null }))
}

fn tool_err(err: impl std::fmt::Display) -> CallToolResult {
    json_result(serde_json::json!({ "data": serde_json::Value::Null, "error": err.to_string() }))
}

/// [`tool_err`] with the causes, as the CLI prints them.
fn tool_failure(err: anyhow::Error) -> CallToolResult {
    let mut text = err.to_string();
    for cause in err.chain().skip(1).map(|c| c.to_string()) {
        // Many errors quote their cause already.
        if !text.contains(&cause) {
            text.push_str(": ");
            text.push_str(&cause);
        }
    }
    tool_err(text)
}

fn service_result(result: anyhow::Result<serde_json::Value>) -> CallToolResult {
    match result {
        Ok(value) => json_result(value),
        Err(e) => tool_failure(e),
    }
}

#[tool_router]
impl VoidMcpServer {
    #[tool(
        description = "Show recent messages across all connectors (void inbox)",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn inbox(&self, params: Parameters<InboxToolParams>) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        let p = params.0;
        Ok(read_as(&["inbox"], async {
            reads::inbox(&db, &p.args.query(), p.enrich_context)
        })
        .await)
    }

    #[tool(
        description = "List conversations across all connectors",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn conversations(
        &self,
        params: Parameters<ConversationsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(read_as(&["conversations"], async {
            reads::conversations(&db, &params.0.query())
        })
        .await)
    }

    #[tool(
        description = "Show messages in a conversation or for a connector. order=desc starts with the newest; before / after / around page from a message id; thread reads the whole thread of a message, and live first completes it from Slack or Gmail",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn messages(
        &self,
        params: Parameters<MessagesToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let ctx = tool_try!(live());
        let p = params.0;
        let args = &p.args;
        let list = async {
            let db = if args.live {
                if ctx.is_remote() {
                    anyhow::bail!(
                        "live requires local store mode: use the `run` tool, whose \
                         `void messages --thread <id> --live` runs on the server"
                    );
                }
                ctx.open_database_writable()?
            } else {
                ctx.open_database()?
            };
            args.execute(&db, ctx.config(), &ctx.store_path(), p.enrich_context)
                .await
        };
        // The arguments themselves: `live` has a rule of its own for hooks.
        Ok(service_result(
            recorded(&Command::Messages(args.clone()), list).await,
        ))
    }

    #[tool(
        description = "Search synced messages by text, subject, sender, conversation, file name, date, attachment or link. \
                       Filters combine and work without a query. Each result has `matched` \
                       (body, subject, file, sender, recipient or conversation) and `snippet` (text around the match). `corrections` lists the words that no message \
                       has and those searched instead. `partial` is true when nothing has every word: \
                       the results have most of them. `events` has the calendar events found",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(
        &self,
        params: Parameters<SearchToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        let p = params.0;
        Ok(read_as(&["search", "-"], async {
            reads::search(&db, &p.args.query(), p.enrich_context)
        })
        .await)
    }

    #[tool(
        description = "List contacts across all connectors",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn contacts(&self, params: Parameters<ContactsArgs>) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(read_as(&["contacts"], async {
            reads::contacts(&db, &params.0.query())
        })
        .await)
    }

    #[tool(
        description = "Who the user is on each connection: their own ids, name and picture. Messages say it too, in is_from_me.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn me(&self) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(read_as(&["me"], async { reads::me(&db) }).await)
    }

    #[tool(
        description = "List channels and groups (excluding DMs)",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn channels(&self, params: Parameters<ChannelsArgs>) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(read_as(&["channels"], async {
            reads::channels(&db, &params.0.query())
        })
        .await)
    }

    #[tool(
        description = "List who is in a conversation (id, name, handle, avatar_url, is_me): Slack, WhatsApp, Telegram, LinkedIn and iMessage. The id is what `mention` of send and reply takes, except on LinkedIn and iMessage, where void does not mention.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn members(&self, params: Parameters<MembersArgs>) -> Result<CallToolResult, McpError> {
        let ctx = tool_try!(live());
        let args = params.0;
        let list = async {
            if ctx.is_remote() {
                anyhow::bail!(
                    "members requires local store mode: use the `run` tool, whose \
                     `void members <id>` runs on the server"
                );
            }
            let db = ctx.open_database()?;
            let store_path = ctx.store_path();
            crate::service::members::members(&db, ctx.config(), &store_path, &args.conversation)
                .await
        };
        Ok(service_result(
            recorded(&Command::Members(args.clone()), list).await,
        ))
    }

    #[tool(
        description = "List calendar events from the local sync cache",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn calendar(&self, params: Parameters<ListArgs>) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let ctx = tool_try!(live());
        let list = async {
            let db = if p.refresh {
                if ctx.is_remote() {
                    anyhow::bail!(
                        "calendar refresh requires local store mode; the remote daemon keeps the calendar in sync"
                    );
                }
                let db = ctx.open_database_writable()?;
                let store_path = ctx.store_path();
                let connection = p.connection.as_deref();
                for warning in
                    reads::refresh_calendars(ctx.config(), &store_path, &db, connection).await
                {
                    tracing::warn!("{warning}");
                }
                db
            } else {
                ctx.open_database()?
            };
            // `week` honours the connection filters too (CLI-12).
            reads::calendar_list(&db, &p.query())
        };
        Ok(read_as(&["calendar", "list"], list).await)
    }

    #[tool(
        description = "Check connectivity health for all configured connections",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn health(
        &self,
        _params: Parameters<HealthToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let store_path = ctx.store_path();
        let db = open_db().ok();
        Ok(read_as(&["doctor"], async {
            let statuses = health::check_connections(cfg, &store_path, db.as_ref()).await;
            Ok(crate::output::json_wrap(statuses))
        })
        .await)
    }

    #[tool(
        description = "List Slack messages saved for later (void slack saved)",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn slack_saved(
        &self,
        params: Parameters<SlackSavedToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        let p = params.0;
        Ok(read_as(&["slack", "saved"], async {
            reads::slack_saved(
                &db,
                &SlackSavedQuery {
                    connection: p.connection.as_deref(),
                    size: p.size,
                    page: p.page,
                    resolve_mentions: p.resolve_mentions,
                },
            )
        })
        .await)
    }

    #[tool(
        description = "Run any void CLI subcommand with full parity (e.g. args=[\"slack\",\"saved\"], [\"gmail\",\"search\",\"from:alice\"], [\"hook\",\"list\"]). Blocks setup, mcp, update, remote update, every sync form except --status, and hook subcommands other than list/show/log. The command is killed after timeout_secs (default 120).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn run(&self, params: Parameters<RunToolParams>) -> Result<CallToolResult, McpError> {
        let p = params.0;
        if p.args.is_empty() {
            return Ok(tool_err("args must include a void subcommand"));
        }
        let ctx = tool_try!(live());
        let store = child_store_arg(
            ctx.is_remote(),
            crate::context::store_override(),
            ctx.store_path(),
        );
        let config = ctx.client_config_path().to_path_buf();
        match exec::run_subcommand(&ExecParams {
            args: &p.args,
            store: store.as_deref(),
            config: Some(config.as_path()),
            no_context: p.no_context,
            timeout: p
                .timeout_secs
                .map(std::time::Duration::from_secs)
                .unwrap_or(exec::DEFAULT_RUN_TIMEOUT)
                .min(exec::MAX_RUN_TIMEOUT),
        })
        .await
        {
            Ok(result) => Ok(exec_to_tool_result(result)),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Send a new message via a connector. With `at`, it leaves later: read data.warnings, and see the run tool with [\"scheduled\",\"list\"], edit, cancel or send",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn send(&self, params: Parameters<SendArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Send(params.0.clone());
        match recorded(
            &command,
            params.0.execute(&db, ctx.config(), &ctx.store_path()),
        )
        .await
        {
            Ok(result) => Ok(json_result(result.envelope())),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Reply to a message. With `at`, it leaves later: read data.warnings, and see the run tool with [\"scheduled\",\"list\"], edit, cancel or send",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn reply(&self, params: Parameters<ReplyArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Reply(params.0.clone());
        match recorded(
            &command,
            params.0.execute(&db, ctx.config(), &ctx.store_path()),
        )
        .await
        {
            Ok(result) => Ok(json_result(result.envelope())),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Add an emoji reaction to a message, or remove yours with remove=true. Slack, WhatsApp, Telegram and LinkedIn. On LinkedIn, remote_pending means that void sync makes it later: do not call again.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn react(&self, params: Parameters<ReactArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::React(params.0.clone());
        match recorded(
            &command,
            params.0.execute(&db, ctx.config(), &ctx.store_path()),
        )
        .await
        {
            Ok(data) => Ok(tool_ok(data)),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Edit a message you sent, on Slack, WhatsApp (within 15 minutes) or Telegram. Accepts void message IDs or Slack permalinks. `connection` is for Slack only.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn edit(&self, params: Parameters<EditArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let args = params.0;
        // A Slack message is edited as `slack edit`, which a hook allowed to
        // use `edit` may run too: this tool was that command only.
        let slack_ts = crate::commands::resolve::resolve_message(&db, &args.message_id)
            .ok()
            .filter(|m| m.connector == void_slack::CONNECTOR_ID)
            .map(|m| void_slack::connector::ids::message_ts(&m.external_id).to_string());
        let (action, command) = if slack_ts.is_some() {
            let command = SlackCommand::Edit(args.clone());
            ("slack edit", Command::Slack(SlackArgs { command }))
        } else {
            let edit = crate::commands::edit::EditArgs {
                message_id: args.message_id.clone(),
                message: args.message.clone(),
            };
            ("edit", Command::Edit(edit))
        };
        let edit = writes::EditParams {
            message_id: &args.message_id,
            message: &args.message,
            connection: args.connection.as_deref(),
            action,
        };
        let store_path = ctx.store_path();
        match recorded(&command, writes::edit(&db, ctx.config(), &store_path, edit)).await {
            // `message_id` has always been the `ts` of the Slack message.
            Ok(msg) => {
                let mut data = serde_json::json!({
                    "id": msg.id,
                    "message_id": slack_ts.as_deref().unwrap_or(&msg.id),
                });
                if let Some(ts) = &slack_ts {
                    data["ts"] = ts.as_str().into();
                }
                Ok(tool_ok(data))
            }
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Delete a message you sent, for everyone: Slack, WhatsApp (within 2 days and 12 hours) or Telegram. for_me=true deletes it only for you, in Telegram private chats and small groups. This cannot be undone.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn delete(&self, params: Parameters<DeleteArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Delete(params.0.clone());
        match recorded(
            &command,
            params.0.execute(&db, ctx.config(), &ctx.store_path()),
        )
        .await
        {
            Ok(data) => Ok(tool_ok(data)),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Forward a message to another recipient",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn forward(&self, params: Parameters<ForwardArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Forward(params.0.clone());
        match recorded(
            &command,
            params.0.execute(&db, ctx.config(), &ctx.store_path()),
        )
        .await
        {
            Ok(id) => Ok(json_result(OutboundResult::immediate(id).envelope())),
            Err(e) => Ok(tool_failure(e)),
        }
    }

    #[tool(
        description = "Mark conversations as read up to a message, here and on the service (Slack, Gmail, Telegram, WhatsApp, LinkedIn). Only when the user asks for it: on WhatsApp the sender sees a blue tick, unless read receipts are off in the account. On LinkedIn the whole conversation is marked, and remote_pending means that void sync does it later: do not call again.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn read(&self, params: Parameters<ReadArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Read(params.0.clone());
        let store = ctx.store_path();
        let read = params.0.execute(&db, ctx.config(), &store);
        Ok(service_result(recorded(&command, read).await))
    }

    #[tool(
        description = "Mark conversations as unread from a message on, here and on the service (Slack, Gmail, Telegram)",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn unread(&self, params: Parameters<UnreadArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Unread(params.0.clone());
        let store = ctx.store_path();
        let unread = params.0.execute(&db, ctx.config(), &store);
        Ok(service_result(recorded(&command, unread).await))
    }

    #[tool(
        description = "Archive one or more messages, or bulk-archive before a date",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn archive(&self, params: Parameters<ArchiveArgs>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Archive(params.0.clone());
        Ok(service_result(
            recorded(
                &command,
                params.0.execute(&db, ctx.config(), &ctx.store_path()),
            )
            .await,
        ))
    }

    #[tool(
        description = "Put archived messages back in the inbox (undoes archive)",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn unarchive(
        &self,
        params: Parameters<UnarchiveArgs>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let db = tool_try!(open_db());
        let command = Command::Unarchive(params.0.clone());
        let store = ctx.store_path();
        let unarchive = writes::unarchive(&db, ctx.config(), &store, &params.0.message_ids);
        Ok(service_result(recorded(&command, unarchive).await))
    }

    #[tool(
        description = "Mute or unmute conversations/channels",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn mute(&self, params: Parameters<MuteArgs>) -> Result<CallToolResult, McpError> {
        // The client profile of a remote store has no connections and its
        // snapshot is read-only: `void mute` is proxied, this tool cannot be.
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let command = Command::Mute(params.0.clone());
        let p = params.0.targets;
        if p.targets.is_empty() {
            return Ok(tool_err("at least one target is required"));
        }
        let config_path = tool_try!(live()).client_config_path().to_path_buf();
        let mut cfg = match void_core::config::VoidConfig::load(&config_path) {
            Ok(c) => c,
            Err(e) => return Ok(tool_err(format!("Cannot load config: {e}"))),
        };
        let db = tool_try!(open_db());
        let mute = async {
            let connection = p.filter.connection.as_deref();
            let connector = resolve_connector_filter(p.filter.connector.as_deref())?;
            let ids = resolve_all(&db, &p.targets, connection, connector.as_deref(), false)?;
            writes::mute(
                &db,
                &mut cfg,
                &config_path,
                MuteParams {
                    targets: &ids,
                    unmute: params.0.unmute,
                    connection: p.filter.connection.as_deref(),
                    connector: p.filter.connector.as_deref(),
                },
            )
        };
        Ok(service_result(recorded(&command, mute).await))
    }
}

#[tool_handler]
impl ServerHandler for VoidMcpServer {
    fn get_info(&self) -> ServerConfig {
        // Prefer the binary/product name over CARGO_CRATE_NAME ("void-cli").
        ServerConfig::default().with_server_info(rmcp::model::Implementation::new(
            "void",
            env!("CARGO_PKG_VERSION"),
        ))
    }
}

pub async fn run_server() -> anyhow::Result<()> {
    // Write tools (and `run` subprocesses) apply `[mcp] allowed_recipients`.
    crate::service::guard::mark_mcp_server();
    let server = VoidMcpServer::new();
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::search::{HasArg, KindArg};

    #[test]
    fn void_mcp_server_tool_router_has_catalog() {
        let server = VoidMcpServer::new();
        let tools = server.tool_router.list_all();
        let names: Vec<_> = tools.iter().map(|t| t.name.as_ref()).collect();
        for expected in [
            "inbox",
            "conversations",
            "messages",
            "search",
            "contacts",
            "me",
            "channels",
            "members",
            "calendar",
            "health",
            "slack_saved",
            "run",
            "send",
            "reply",
            "react",
            "edit",
            "delete",
            "forward",
            "read",
            "unread",
            "archive",
            "unarchive",
            "mute",
        ] {
            assert!(
                names.contains(&expected),
                "missing tool {expected}, got {names:?}"
            );
        }
    }

    /// CLI-23: the read tools take the CLI's parameter structs; their
    /// parameter names, required fields and defaults are unchanged.
    #[test]
    fn read_tool_parameters_keep_names_and_defaults() {
        let server = VoidMcpServer::new();
        let tools = server.tool_router.list_all();
        let schema = |name: &str| {
            let t = tools.iter().find(|t| t.name == name).unwrap();
            serde_json::Value::Object((*t.input_schema).clone())
        };
        for (tool, params, required) in [
            (
                "inbox",
                &[
                    "connection",
                    "connector",
                    "size",
                    "page",
                    "all",
                    "include_muted",
                    "unread",
                    "mentions_me",
                    "resolve_mentions",
                    "enrich_context",
                ][..],
                &[] as &[&str],
            ),
            (
                "conversations",
                &[
                    "connection",
                    "connector",
                    "size",
                    "page",
                    "include_muted",
                    "unread",
                ][..],
                &[][..],
            ),
            (
                "messages",
                &[
                    "target",
                    "since",
                    "until",
                    "size",
                    "page",
                    "order",
                    "before",
                    "after",
                    "around",
                    "thread",
                    "live",
                    "resolve_mentions",
                    "enrich_context",
                ][..],
                // Or one of the message ids: checked when the tool runs.
                &[][..],
            ),
            (
                "search",
                &[
                    "query",
                    "prefix",
                    "connection",
                    "connector",
                    "from",
                    "from_me",
                    "conversation",
                    "since",
                    "until",
                    "has",
                    "file_name",
                    "archived",
                    "inbox",
                    "kind",
                    "sort",
                    "size",
                    "page",
                    "include_muted",
                    "resolve_mentions",
                    "enrich_context",
                ][..],
                &[][..],
            ),
            (
                "contacts",
                &["search", "connection", "connector", "size", "page"][..],
                &[][..],
            ),
            (
                "channels",
                &[
                    "search",
                    "connection",
                    "connector",
                    "size",
                    "page",
                    "include_muted",
                ][..],
                &[][..],
            ),
            ("members", &["conversation"][..], &["conversation"][..]),
            (
                "calendar",
                &[
                    "week",
                    "day",
                    "from",
                    "to",
                    "connection",
                    "connector",
                    "size",
                    "page",
                    "refresh",
                ][..],
                &[][..],
            ),
        ] {
            let s = schema(tool);
            let props = s["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{tool}: {s}"));
            for p in params {
                assert!(props.contains_key(*p), "{tool} lost parameter {p}: {s}");
            }
            assert!(!props.contains_key("all") || tool == "inbox", "{tool}: {s}");
            let mut req: Vec<&str> = s["required"]
                .as_array()
                .map(|a| a.iter().map(|v| v.as_str().unwrap()).collect())
                .unwrap_or_default();
            req.sort();
            assert_eq!(req, required, "{tool} required");
        }

        // Defaults: what an empty call gets, as before.
        let inbox: InboxToolParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!((inbox.args.size, inbox.args.page), (50, 1));
        assert!(inbox.enrich_context && !inbox.args.all && !inbox.args.include_muted);
        let conv: ConversationsArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(conv.size, 50);
        let msgs: MessagesToolParams =
            serde_json::from_value(serde_json::json!({"target": "c1"})).unwrap();
        assert_eq!((msgs.args.size, msgs.args.page), (100, 1));
        assert!(msgs.enrich_context);
        let search: SearchToolParams =
            serde_json::from_value(serde_json::json!({"query": "x"})).unwrap();
        assert_eq!(search.args.size, 50);
        assert_eq!(search.args.query.as_deref(), Some("x"));
        assert!(!search.args.query().archived && search.args.sort.is_none());
        let filters: SearchToolParams = serde_json::from_value(serde_json::json!({
            "from": "Alice", "has": ["file", "link"], "kind": "self", "sort": "date",
        }))
        .unwrap();
        assert_eq!(filters.args.has, [HasArg::File, HasArg::Link]);
        assert_eq!(filters.args.kind, Some(KindArg::SelfChat));
        let contacts: ContactsArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(contacts.size, 100);
        let channels: ChannelsArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(channels.size, 100);
        let cal: ListArgs = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(cal, ListArgs::default());
        assert_eq!(cal.size, 200);
        // The CLI spelling of the page size is accepted too.
        let limit: ContactsArgs = serde_json::from_value(serde_json::json!({"limit": 7})).unwrap();
        assert_eq!(limit.size, 7);
        let saved: SlackSavedToolParams =
            serde_json::from_value(serde_json::json!({"limit": 7})).unwrap();
        assert_eq!(saved.size, 7);
    }

    /// CLI-23: the write tools take the CLI's parameter structs. Every
    /// parameter of the schemas published before (captured in
    /// `testdata/write_tool_schemas_v1.json`) keeps its name, type, default
    /// and required-ness, and no CLI-only field leaks into a tool.
    #[test]
    fn write_tool_schemas_match_the_published_ones() {
        let before: serde_json::Value =
            serde_json::from_str(include_str!("testdata/write_tool_schemas_v1.json")).unwrap();
        let server = VoidMcpServer::new();
        let tools = server.tool_router.list_all();
        for (tool, old) in before.as_object().unwrap() {
            let t = tools.iter().find(|t| t.name == tool.as_str()).unwrap();
            let s = serde_json::Value::Object((*t.input_schema).clone());
            let props = s["properties"].as_object().unwrap();
            let old_props = old["properties"].as_object().unwrap();
            let mut names: Vec<&String> = props.keys().collect();
            names.sort();
            let mut old_names: Vec<&String> = old_props.keys().collect();
            old_names.sort();
            assert_eq!(names, old_names, "{tool} parameter names: {s}");
            for (name, o) in old_props {
                let n = &props[name];
                assert_eq!(n["type"], o["type"], "{tool}.{name} type: {s}");
                assert_eq!(n.get("default"), o.get("default"), "{tool}.{name} default");
                assert_eq!(n.get("items"), o.get("items"), "{tool}.{name} items");
            }
            let mut req: Vec<&str> = s["required"]
                .as_array()
                .map(|a| a.iter().map(|v| v.as_str().unwrap()).collect())
                .unwrap_or_default();
            req.sort();
            let old_req: Vec<&str> = old["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(req, old_req, "{tool} required");
        }
    }

    /// CLI-23: payloads an MCP client sent before the write tools shared the
    /// CLI structs still deserialise to the same parameters.
    #[test]
    fn write_tool_payloads_still_deserialise() {
        use serde_json::json;

        let send: SendArgs = serde_json::from_value(json!({
            "via": "gmail", "connection": "work", "to": "a@x.com",
            "message": "hi", "subject": "S", "signature": true,
            "signature_from": "me@x.com", "cc": "b@x.com, c@x.com", "bcc": "d@x.com",
            "file": "/tmp/f.pdf", "at": "tomorrow 9:00"
        }))
        .unwrap();
        assert_eq!(send.via, "gmail");
        assert_eq!(send.connection.as_deref(), Some("work"));
        assert_eq!(send.recipient.to.as_deref(), Some("a@x.com"));
        assert_eq!(send.recipient.conversation, None);
        assert_eq!(send.message, "hi");
        assert_eq!(send.subject.as_deref(), Some("S"));
        assert!(send.signature);
        assert_eq!(send.signature_from.as_deref(), Some("me@x.com"));
        // The comma-separated string reaches the service unchanged.
        assert_eq!(
            crate::output::join_list(&send.cc).as_deref(),
            Some("b@x.com, c@x.com")
        );
        assert_eq!(
            crate::output::join_list(&send.bcc).as_deref(),
            Some("d@x.com")
        );
        assert_eq!(send.files.file, ["/tmp/f.pdf"]);
        assert_eq!(send.at.as_deref(), Some("tomorrow 9:00"));
        // Minimal payload: optional fields absent or null, defaults as before.
        let send: SendArgs = serde_json::from_value(json!({
            "via": "slack", "conversation": "c1", "message": "m", "cc": null
        }))
        .unwrap();
        assert_eq!(send.recipient.conversation.as_deref(), Some("c1"));
        assert!(!send.signature && send.cc.is_empty() && send.bcc.is_empty());
        assert!(serde_json::from_value::<SendArgs>(json!({"via": "slack"})).is_err());

        let reply: ReplyArgs = serde_json::from_value(json!({
            "message_id": "m1", "message": "ok", "file": "f", "in_thread": true,
            "signature": true, "signature_from": "s", "cc": "c@x", "bcc": "b@x",
            "at": "14:00"
        }))
        .unwrap();
        assert_eq!(
            (reply.message_id.as_str(), reply.message.as_str()),
            ("m1", "ok")
        );
        assert_eq!(reply.files.file, ["f"]);
        assert!(reply.in_thread && reply.signature);
        assert_eq!(reply.signature_from.as_deref(), Some("s"));
        assert_eq!(
            (reply.cc.clone(), reply.bcc.clone()),
            (vec!["c@x".to_string()], vec!["b@x".to_string()])
        );
        assert_eq!(reply.at.as_deref(), Some("14:00"));
        let reply: ReplyArgs =
            serde_json::from_value(json!({"message_id": "m1", "message": "ok"})).unwrap();
        assert!(!reply.in_thread && !reply.signature && reply.cc.is_empty());

        let fwd: ForwardArgs = serde_json::from_value(json!({
            "message_id": "m1", "to": "x@y", "comment": "fyi", "signature": true,
            "signature_from": "s", "cc": "c@x", "bcc": "b@x"
        }))
        .unwrap();
        assert_eq!((fwd.message_id.as_str(), fwd.to.as_str()), ("m1", "x@y"));
        assert_eq!(fwd.comment.as_deref(), Some("fyi"));
        assert!(fwd.signature);
        assert_eq!(fwd.signature_from.as_deref(), Some("s"));
        assert_eq!(fwd.cc, vec!["c@x".to_string()]);
        assert_eq!(fwd.bcc, vec!["b@x".to_string()]);
        // The CLI-only hidden `--connection` is not a tool parameter.
        let fwd: ForwardArgs =
            serde_json::from_value(json!({"message_id": "m1", "to": "x@y", "connection": "other"}))
                .unwrap();
        assert_eq!(fwd.connection, None);
        assert!(!fwd.signature && fwd.cc.is_empty());

        let edit: EditArgs = serde_json::from_value(
            json!({"message_id": "m1", "message": "new", "connection": "slack"}),
        )
        .unwrap();
        assert_eq!(
            (
                edit.message_id.as_str(),
                edit.message.as_str(),
                edit.connection.as_deref()
            ),
            ("m1", "new", Some("slack"))
        );
        let edit: EditArgs =
            serde_json::from_value(json!({"message_id": "m1", "message": "new"})).unwrap();
        assert_eq!(edit.connection, None);

        let archive: ArchiveArgs = serde_json::from_value(
            json!({"message_ids": ["a", "b"], "before": "2026-01-01", "connector": "gmail"}),
        )
        .unwrap();
        assert_eq!(archive.message_ids, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(archive.before.as_deref(), Some("2026-01-01"));
        assert_eq!(archive.connector.as_deref(), Some("gmail"));
        let archive: ArchiveArgs = serde_json::from_value(json!({})).unwrap();
        assert!(archive.message_ids.is_empty() && archive.before.is_none());

        let mute: MuteArgs = serde_json::from_value(json!({
            "targets": ["general"], "unmute": true, "connection": "work", "connector": "slack"
        }))
        .unwrap();
        assert_eq!(mute.targets.targets, vec!["general".to_string()]);
        assert!(mute.unmute);
        assert_eq!(mute.targets.filter.connection.as_deref(), Some("work"));
        assert_eq!(mute.targets.filter.connector.as_deref(), Some("slack"));
        assert!(!mute.targets.all_matches && !mute.list && mute.command.is_none());
        let mute: MuteArgs = serde_json::from_value(json!({"targets": []})).unwrap();
        assert!(!mute.unmute);
        assert!(serde_json::from_value::<MuteArgs>(json!({})).is_err());
    }

    /// CLI-23: the CLI parses to the same defaults the MCP tools use.
    #[test]
    fn cli_and_mcp_defaults_agree() {
        use clap::Parser;
        let cli = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(args)
                .unwrap()
                .command
                .unwrap()
        };
        match cli(&["void", "inbox"]) {
            crate::Command::Inbox(a) => {
                let m: InboxToolParams = serde_json::from_value(serde_json::json!({})).unwrap();
                assert_eq!((a.size, a.page), (m.args.size, m.args.page));
                // The one default that differs: an agent reads the text, a
                // program replaces the mentions itself.
                assert!(!a.resolve_mentions && m.args.resolve_mentions);
            }
            other => panic!("{other:?}"),
        }
        match cli(&["void", "messages", "c1"]) {
            crate::Command::Messages(a) => assert_eq!(a.size, 100),
            other => panic!("{other:?}"),
        }
        match cli(&["void", "contacts"]) {
            crate::Command::Contacts(a) => assert_eq!(a.size, 100),
            other => panic!("{other:?}"),
        }
        match cli(&["void", "conversations", "--all"]) {
            crate::Command::Conversations(a) => assert_eq!(a.size, 50),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tools_declare_safety_annotations() {
        let server = VoidMcpServer::new();
        let tools = server.tool_router.list_all();
        let annotations = |name: &str| {
            tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
                .annotations
                .clone()
                .unwrap_or_else(|| panic!("tool {name} has no annotations"))
        };
        for name in [
            "inbox",
            "conversations",
            "messages",
            "search",
            "contacts",
            "me",
            "channels",
            "members",
            "calendar",
            "health",
            "slack_saved",
        ] {
            let a = annotations(name);
            assert_eq!(a.read_only_hint, Some(true), "{name} read_only_hint");
            assert_ne!(a.destructive_hint, Some(true), "{name} destructive_hint");
        }
        for name in [
            "send", "reply", "react", "forward", "edit", "delete", "read", "archive", "mute", "run",
        ] {
            let a = annotations(name);
            assert_eq!(a.read_only_hint, Some(false), "{name} read_only_hint");
            assert_eq!(a.destructive_hint, Some(true), "{name} destructive_hint");
        }
        for name in [
            "send", "reply", "react", "edit", "delete", "forward", "read", "unread", "run",
        ] {
            assert_eq!(
                annotations(name).open_world_hint,
                Some(true),
                "{name} open_world_hint"
            );
        }
        // Every tool declares annotations.
        for t in &tools {
            assert!(t.annotations.is_some(), "{} has no annotations", t.name);
        }
        // And they reach clients in the serialized tool list.
        let json = serde_json::to_value(&tools).unwrap();
        let send = json
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "send")
            .unwrap();
        assert_eq!(send["annotations"]["destructiveHint"], true);
        assert_eq!(send["annotations"]["readOnlyHint"], false);
    }

    #[test]
    fn run_child_never_gets_the_remote_cache_as_store() {
        use std::path::PathBuf;
        let cache = PathBuf::from("/Users/me/.cache/void/host");
        assert_eq!(child_store_arg(true, None, cache.clone()), None);
        assert_eq!(
            child_store_arg(true, Some("/srv/void".into()), cache.clone()),
            Some(PathBuf::from("/srv/void"))
        );
        assert_eq!(
            child_store_arg(false, None, "/local/store".into()),
            Some(PathBuf::from("/local/store"))
        );
    }

    #[test]
    fn a_failure_says_why_once() {
        let text = |err| {
            let result = serde_json::to_value(tool_failure(err)).unwrap();
            let envelope = result["content"][0]["text"].as_str().unwrap();
            let envelope: serde_json::Value = serde_json::from_str(envelope).unwrap();
            envelope["error"].as_str().unwrap().to_string()
        };
        let missing = || std::io::Error::other("no such file");
        assert_eq!(
            text(anyhow::Error::from(missing()).context("failed to stat file x")),
            "failed to stat file x: no such file"
        );
        let quoted = void_core::error::ConfigError::from(missing());
        assert_eq!(text(quoted.into()), "I/O error: no such file");
    }

    #[test]
    fn server_info_uses_product_name_void() {
        let info = VoidMcpServer::new().get_info();
        assert_eq!(info.server_info.name, "void");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    }
}
