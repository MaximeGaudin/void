use schemars::JsonSchema;
use serde::Deserialize;

use rmcp::transport::stdio;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerConfig},
    tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler, ServiceExt,
};

use crate::commands::calendar::ListArgs;
use crate::commands::channels::ChannelsArgs;
use crate::commands::contacts::ContactsArgs;
use crate::commands::inbox::{ConversationsArgs, InboxArgs};
use crate::commands::messages::MessagesArgs;
use crate::commands::search::SearchArgs;
use crate::service::exec::{self, ExecParams};
use crate::service::health;
use crate::service::reads::{self, SlackSavedQuery};
use crate::service::writes::{
    self, ArchiveParams, EditParams, ForwardParams, MuteParams, ReplyParams, SendParams,
};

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

#[derive(Debug, Deserialize, JsonSchema)]
struct SendToolParams {
    via: String,
    connection: Option<String>,
    to: Option<String>,
    conversation: Option<String>,
    message: String,
    subject: Option<String>,
    #[serde(default)]
    signature: bool,
    signature_from: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
    file: Option<String>,
    at: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReplyToolParams {
    message_id: String,
    message: String,
    file: Option<String>,
    #[serde(default)]
    in_thread: bool,
    #[serde(default)]
    signature: bool,
    signature_from: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
    at: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ForwardToolParams {
    message_id: String,
    to: String,
    comment: Option<String>,
    #[serde(default)]
    signature: bool,
    signature_from: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditToolParams {
    /// Void message ID (`{connection}-{channel}-{ts}`) or Slack permalink
    message_id: String,
    /// Replacement message text
    message: String,
    /// Slack connection id (defaults to the message's connection)
    connection: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ArchiveToolParams {
    #[serde(default)]
    message_ids: Vec<String>,
    before: Option<String>,
    connector: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MuteToolParams {
    targets: Vec<String>,
    #[serde(default)]
    unmute: bool,
    connection: Option<String>,
    connector: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SlackSavedToolParams {
    connection: Option<String>,
    #[serde(default = "default_size")]
    size: i64,
    #[serde(default = "default_page")]
    page: i64,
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
    crate::context::current().map_err(tool_err)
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

fn default_size() -> i64 {
    50
}

fn default_page() -> i64 {
    1
}

fn default_true() -> bool {
    true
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

fn service_result(result: anyhow::Result<serde_json::Value>) -> CallToolResult {
    match result {
        Ok(value) => json_result(value),
        Err(e) => tool_err(e),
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
        Ok(service_result(reads::inbox(
            &db,
            &p.args.query(),
            p.enrich_context,
        )))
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
        Ok(service_result(reads::conversations(&db, &params.0.query())))
    }

    #[tool(
        description = "Show messages in a conversation or for a connector",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn messages(
        &self,
        params: Parameters<MessagesToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        let p = params.0;
        Ok(service_result(reads::messages(
            &db,
            &p.args.query(),
            p.enrich_context,
        )))
    }

    #[tool(
        description = "Full-text search across synced messages",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search(
        &self,
        params: Parameters<SearchToolParams>,
    ) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        let p = params.0;
        Ok(service_result(reads::search(
            &db,
            &p.args.query(),
            p.enrich_context,
        )))
    }

    #[tool(
        description = "List contacts across all connectors",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn contacts(&self, params: Parameters<ContactsArgs>) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(service_result(reads::contacts(&db, &params.0.query())))
    }

    #[tool(
        description = "List channels and groups (excluding DMs)",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn channels(&self, params: Parameters<ChannelsArgs>) -> Result<CallToolResult, McpError> {
        let db = tool_try!(open_db());
        Ok(service_result(reads::channels(&db, &params.0.query())))
    }

    #[tool(
        description = "List calendar events from the local sync cache",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn calendar(&self, params: Parameters<ListArgs>) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let db = if p.refresh {
            let ctx = tool_try!(live());
            if ctx.is_remote() {
                return Ok(tool_err(
                    "calendar refresh requires local store mode; the remote daemon keeps the calendar in sync",
                ));
            }
            let db = tool_try!(ctx.open_database_writable().map_err(tool_err));
            for warning in reads::refresh_calendars(
                ctx.config(),
                &ctx.store_path(),
                &db,
                p.connection.as_deref(),
            )
            .await
            {
                tracing::warn!("{warning}");
            }
            db
        } else {
            tool_try!(open_db())
        };
        // `week` honours the connection filters too (CLI-12).
        Ok(service_result(reads::calendar_list(&db, &p.query())))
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
        let statuses = health::check_connections(cfg, &store_path).await;
        Ok(tool_ok(statuses))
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
        Ok(service_result(reads::slack_saved(
            &db,
            &SlackSavedQuery {
                connection: p.connection.as_deref(),
                size: p.size,
                page: p.page,
            },
        )))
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
            Err(e) => Ok(tool_err(e)),
        }
    }

    #[tool(
        description = "Send a new message via a connector",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn send(&self, params: Parameters<SendToolParams>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let db = tool_try!(open_db());
        let store_path = ctx.store_path();
        let p = params.0;
        match writes::send(
            &db,
            cfg,
            &store_path,
            SendParams {
                via: &p.via,
                connection: p.connection.as_deref(),
                to: p.to.as_deref(),
                conversation: p.conversation.as_deref(),
                message: &p.message,
                subject: p.subject.as_deref(),
                signature: p.signature,
                signature_from: p.signature_from.as_deref(),
                cc: p.cc.as_deref(),
                bcc: p.bcc.as_deref(),
                file: p.file.as_deref(),
                at: p.at.as_deref(),
            },
        )
        .await
        {
            Ok(result) => Ok(json_result(result.envelope())),
            Err(e) => Ok(tool_err(e)),
        }
    }

    #[tool(
        description = "Reply to a message",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn reply(&self, params: Parameters<ReplyToolParams>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let db = tool_try!(open_db());
        let store_path = ctx.store_path();
        let p = params.0;
        match writes::reply(
            &db,
            cfg,
            &store_path,
            ReplyParams {
                message_id: &p.message_id,
                message: &p.message,
                file: p.file.as_deref(),
                in_thread: p.in_thread,
                signature: p.signature,
                signature_from: p.signature_from.as_deref(),
                cc: p.cc.as_deref(),
                bcc: p.bcc.as_deref(),
                at: p.at.as_deref(),
            },
        )
        .await
        {
            Ok(result) => Ok(json_result(result.envelope())),
            Err(e) => Ok(tool_err(e)),
        }
    }

    #[tool(
        description = "Edit a Slack message you sent (chat.update). Accepts void message IDs or Slack permalinks. Slack-only.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn edit(&self, params: Parameters<EditToolParams>) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let db = tool_try!(open_db());
        let p = params.0;
        match writes::edit(
            &db,
            cfg,
            EditParams {
                message_id: &p.message_id,
                message: &p.message,
                connection: p.connection.as_deref(),
            },
        )
        .await
        {
            Ok(ts) => Ok(tool_ok(serde_json::json!({ "message_id": ts }))),
            Err(e) => Ok(tool_err(e)),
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
    async fn forward(
        &self,
        params: Parameters<ForwardToolParams>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let db = tool_try!(open_db());
        let store_path = ctx.store_path();
        let p = params.0;
        match writes::forward(
            &db,
            cfg,
            &store_path,
            ForwardParams {
                message_id: &p.message_id,
                to: &p.to,
                comment: p.comment.as_deref(),
                signature: p.signature,
                signature_from: p.signature_from.as_deref(),
                cc: p.cc.as_deref(),
                bcc: p.bcc.as_deref(),
            },
        )
        .await
        {
            Ok(message_id) => Ok(tool_ok(serde_json::json!({ "message_id": message_id }))),
            Err(e) => Ok(tool_err(e)),
        }
    }

    #[tool(
        description = "Archive one or more messages, or bulk-archive before a date",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn archive(
        &self,
        params: Parameters<ArchiveToolParams>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let ctx = tool_try!(live());
        let cfg = ctx.config();
        let db = tool_try!(open_db());
        let store_path = ctx.store_path();
        let p = params.0;
        Ok(service_result(
            writes::archive(
                &db,
                cfg,
                &store_path,
                ArchiveParams {
                    message_ids: &p.message_ids,
                    before: p.before.as_deref(),
                    connector: p.connector.as_deref(),
                },
            )
            .await,
        ))
    }

    #[tool(
        description = "Mute or unmute conversations/channels",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn mute(&self, params: Parameters<MuteToolParams>) -> Result<CallToolResult, McpError> {
        // The client profile of a remote store has no connections and its
        // snapshot is read-only: `void mute` is proxied, this tool cannot be.
        if let Some(err) = require_local_store_for_writes() {
            return Ok(err);
        }
        let p = params.0;
        if p.targets.is_empty() {
            return Ok(tool_err("at least one target is required"));
        }
        let config_path = tool_try!(live()).client_config_path().to_path_buf();
        let mut cfg = match void_core::config::VoidConfig::load(&config_path) {
            Ok(c) => c,
            Err(e) => return Ok(tool_err(format!("Cannot load config: {e}"))),
        };
        let db = tool_try!(open_db());
        Ok(service_result(writes::mute(
            &db,
            &mut cfg,
            &config_path,
            MuteParams {
                targets: &p.targets,
                unmute: p.unmute,
                connection: p.connection.as_deref(),
                connector: p.connector.as_deref(),
            },
        )))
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
            "channels",
            "calendar",
            "health",
            "slack_saved",
            "run",
            "send",
            "reply",
            "edit",
            "forward",
            "archive",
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
                    "enrich_context",
                ][..],
                &[][..],
            ),
            (
                "conversations",
                &["connection", "connector", "size", "page", "include_muted"][..],
                &[][..],
            ),
            (
                "messages",
                &["target", "since", "until", "size", "page", "enrich_context"][..],
                &["target"][..],
            ),
            (
                "search",
                &[
                    "query",
                    "connection",
                    "connector",
                    "size",
                    "page",
                    "include_muted",
                    "enrich_context",
                ][..],
                &["query"][..],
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
            "channels",
            "calendar",
            "health",
            "slack_saved",
        ] {
            let a = annotations(name);
            assert_eq!(a.read_only_hint, Some(true), "{name} read_only_hint");
            assert_ne!(a.destructive_hint, Some(true), "{name} destructive_hint");
        }
        for name in ["send", "reply", "forward", "edit", "archive", "mute", "run"] {
            let a = annotations(name);
            assert_eq!(a.read_only_hint, Some(false), "{name} read_only_hint");
            assert_eq!(a.destructive_hint, Some(true), "{name} destructive_hint");
        }
        for name in ["send", "reply", "forward", "run"] {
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
    fn server_info_uses_product_name_void() {
        let info = VoidMcpServer::new().get_info();
        assert_eq!(info.server_info.name, "void");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    }
}
