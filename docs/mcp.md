# MCP server

Void exposes a [Model Context Protocol](https://modelcontextprotocol.io/) (MCP) server so AI agents can drive the same unified inbox as the CLI — reads, writes, connector-specific commands, hooks, and more — over stdio.

## Running

The MCP server uses **stdio** transport. Your agent (Cursor, Claude Desktop, a custom harness) spawns:

```bash
void mcp
```

Optional globals work as for any command:

```bash
void --store /path/to/store --config /path/to/config.toml mcp
```

**Important:** stdout is reserved for the JSON-RPC stream. Do not wrap `void mcp` in scripts that print to stdout.

Ensure `void sync start --daemon` is running so the local SQLite cache stays current.

## Client configuration

### Cursor (`~/.cursor/mcp.json`)

```json
{
  "mcpServers": {
    "void": {
      "command": "void",
      "args": ["mcp"]
    }
  }
}
```

Use the full path to the `void` binary if it is not on the agent's `PATH`.

## Example agent system prompt

Void does not ship opinionated MCP prompts — workflows belong in **your** agent config so you can tweak them without a release. One common pattern is interactive Inbox Zero triage; copy and adapt the sample below into:

- a Cursor rule (e.g. `.cursor/rules/void-triage.mdc`)
- Claude Desktop / other client system prompt
- a hook `--prompt-file` (e.g. `~/.config/void/prompts/triage.md`) for scheduled or event-driven runs

This is one workflow among many (batch-by-connector, search-first, archive-first, headless auto-reply, etc.). Drop or rewrite rules that do not fit your setup — especially confirmation and “read before act” if you run unattended hooks.

```markdown
You are triaging the user's unified inbox via the Void MCP server.
Void aggregates configured connectors (WhatsApp, Telegram, Slack, Gmail,
Calendar, LinkedIn, GitHub, HN, Google News, Reddit, …) into one local inbox.

## Loop
1. **Triage** — call `inbox` for unprocessed messages. Scope with
   `connector`/`connection`, or use `search` for a topic.
2. **Understand** — call `messages` with the conversation id when you need
   thread context; use `conversations` / `contacts` / `channels` to orient.
3. **Act** — `reply`, `send`, `edit`, or `forward` when a response is needed,
   `react` when an emoji is enough (Slack, WhatsApp, Telegram, LinkedIn). Draft email via
   `run` (e.g. `["gmail","draft","create",...]`), and once the user approves it,
   send it with `["gmail","draft","send",<id>,"--if-unchanged",<messageId>]`. Use named `edit` to revise a
   Slack message you already sent (void ID or Slack permalink).
4. **Archive** — after handling, `archive` so the item leaves the inbox.
   Use `mute` for noisy channels you never want to see.
5. **Done** — when `inbox` returns nothing, you are at Inbox Zero.

## Rules (interactive triage)
- Read the thread before replying.
- Confirm with the user before sending external messages or deleting anything.
- For commands without a named tool, use `run` with a CLI args array
  (e.g. `["calendar","create",...]`, `["hook","list"]`).
- Reads come from a local cache kept fresh by `void sync start --daemon`.

Start by calling `inbox` and summarize what needs attention.
Optional focus: prioritize anything related to <connector or topic>.
```

## Full CLI parity: the `run` tool

The **`run`** tool executes any void CLI subcommand by re-invoking the same binary with your `--store` / `--config` globals. This is the escape hatch for **everything** the CLI supports: `void slack saved`, `void gmail search`, `void hook list`, `void hn keywords list`, media downloads, calendar API calls, and any future command.

Example tool call:

```json
{
  "args": ["slack", "saved", "-n", "20"],
  "no_context": false
}
```

Another:

```json
{
  "args": ["gmail", "search", "from:alice newer_than:7d", "--max", "10"]
}
```

Each command runs as a separate process that does not block other tool calls, and is killed after `timeout_secs` (tool parameter, default 120, at most 600), when it prints more than 64 MB or when the client cancels the call; a killed command is reported as a tool error.

Successful commands return the same JSON envelope printed by the CLI (`{ "data", "error" }` or paginated). So does a batch where some items failed (`archive`, `snooze`, `message`, `download`…): `error` is set and `data` still has a row for each item. Non-JSON stdout is wrapped as `{ "stdout": "..." }` with optional `stderr` when present. On success, informational stderr is omitted when stdout is already a JSON envelope (agents should not treat status lines as failures).

Do **not** pass global CLI flags (`--store`, `--config`, `--verbose`/`-v`, `--no-context`, `--local-store`) inside `run` args — the server already injects `--store`/`--config`, and `no_context` is a tool parameter.

**Blocked via `run`:** `void mcp` (recursion), `void watch` (it never ends, and a tool call has one answer), `void setup` (interactive wizard), `void update` and `void remote update` (they replace a binary), every form of `void sync` except `void sync status` (a foreground `sync start` never returns; `start --daemon`, `stop`, `restart` and `clear`, and their old `--daemon`, `--stop`, `--restart`, `--clear` spellings, act on your daemon and data), and every `void hook` subcommand except `list`, `show` and `log`. A hook spawns an agent process on future messages, so `hook create`, `edit`, `delete`, `enable`, `disable`, `test` and `push` must be run from a terminal. A new top-level command is refused until it is added to the allow-list. The arguments are parsed with the CLI's own definition before anything runs, so the check sees the command the child would run: no flag order gets around it, and free text that happens to be `hook`, `setup` or `mcp` (`["search", "hook"]`, `--message mcp`) is not mistaken for a subcommand.

**Unsubscribing.** `["gmail","unsubscribe","<id>"]` works through `run` and has no named tool. With `[mcp] allowed_recipients`, a list left by email needs its address there, and one left by a web request is refused. See [Unsubscribing](commands.md#unsubscribing).

**Downloads by agents.** A download writes bytes chosen by whoever sent the message, so an agent (through `run`, or a hook agent with `VOID_HOOK` set) may only use `--out -` (stdout) or a **new** file under `<store>/downloads/` or the user's temporary directory (an existing directory there is fine for multi-file Slack downloads). Existing files, `..`, symlinks out of those directories, the directory holding `config.toml` and the hooks directory are refused. Before, an injected `["gmail","attachment",…,"--out","~/.config/void/hooks/x.toml"]` could plant a hook that runs any program, or overwrite `config.toml`.

## Named tools (convenience)

These call the shared service layer in-process (faster, typed schemas). Prefer **`run`** when no named tool exists.

### Read tools

| Tool | CLI equivalent | Description |
|------|----------------|-------------|
| `inbox` | `void inbox` | Recent unarchived messages. `unread: true` keeps those not read, `mentions_me: true` those that mention you |
| `conversations` | `void conversations` | List conversations. `unread: true` keeps those with something not read |
| `messages` | `void messages` | Messages in a conversation or connector. `order: "desc"` starts with the newest; `before`, `after`, `around` and `thread` take a message ID, and `target` is then not needed; `live: true` with `thread` completes the thread from Slack or Gmail first (local store only). See [Reading a conversation](commands.md#reading-a-conversation) |
| — (use `run`: `["message", "<id>"]`) | `void message` | Messages by ID, whatever their state |
| `search` | `void search` | Search messages by text, or with the same filters as the command: `from`, `from_me`, `conversation`, `since`, `until`, `has` (list), `file_name`, `archived`, `inbox`, `kind`, `sort`, `prefix`. `query` is optional with a filter. See [Search](commands.md#search) |
| `contacts` | `void contacts` | List contacts |
| `me` | `void me` | Who the user is on each connection: ids, name, picture |
| `channels` | `void channels` | List channels/groups |
| `members` | `void members` | Who is in a conversation (`conversation`, its ID). **Live network I/O**, local store only: with a remote store, use `run`. See [Members](commands.md#members) |
| `slack_saved` | `void slack saved` | Slack Later / saved-for-later messages |
| `calendar` | `void calendar list` | Events from local sync cache (`size` default 200, `page`; `pagination.has_more` when more are left; `refresh: true` asks Google Calendar for changes first) |
| `health` | `void doctor` (connectivity subset) | Per-connection health checks, with how the last polls of the daemon went in `last_poll` (**live network I/O**, unlike the DB-only read tools) |

In `inbox`, `messages`, `search` and `slack_saved`, names take the place of [mentions](commands.md#mentions) in `body`, unlike with the commands. `resolve_mentions: false` keeps the text of the service. Through `run`, add `--resolve-mentions`.

### Write tools

| Tool | CLI equivalent | Description |
|------|----------------|-------------|
| `send` | `void send` | Send a message. Optional Gmail-only `cc` / `bcc` (comma-separated) and `signature` / `signature_from` (append the account HTML send-as signature). With `via: "ntfy"`, `to` is optional and `priority`, `click` and `tags` are available |
| `reply` | `void reply` | Reply to a message. Same optional Gmail `cc` / `bcc` and `signature` / `signature_from` |
| `react` | `void react` | Add an emoji reaction (`emoji`), or remove yours (`remove: true`, with `emoji` on Slack and LinkedIn). Slack, WhatsApp, Telegram and LinkedIn; an error on other services. On LinkedIn, `remote_pending: true` means that `void sync` makes it later |
| `edit` | `void edit` | Edit a message you sent on Slack, WhatsApp or Telegram. Accepts void message IDs or Slack permalinks; `connection` is for Slack only. Returns `id`, the void ID, and `message_id`, which is the `ts` of a Slack message. For a hook, a Slack message needs `edit` or `slack edit` in `commands`, any other `edit` |
| `delete` | `void delete` | Delete a message you sent on Slack, WhatsApp or Telegram, for everyone, or only for you with `for_me: true` (Telegram private chats and small groups) |
| `forward` | `void forward` | Forward a message. Same optional Gmail `cc` / `bcc` and `signature` / `signature_from` (signature sits between comment and quote) |
| `read` | `void read` | Mark conversations as read up to a message, here and in the official app. On WhatsApp the sender sees a blue tick. See [Read and unread](commands.md#read-and-unread) |
| `unread` | `void unread` | Mark as unread again (Slack, Gmail, Telegram) |
| `archive` | `void archive` | Archive by IDs or bulk `--before` |
| `unarchive` | `void unarchive` | Put archived messages back in the inbox |
| `mute` | `void mute` | Mute/unmute conversations |

`file` on `send` / `reply` is a path, or a list of paths for several files (see [Files](commands.md#files)). Stdin (`-`) is refused, also through `run`.

`mention` (a list of IDs) and `mention_everyone` (`channel`, `here` or `everyone`, Slack only) on `send` / `reply` notify people. Mentions typed in `message` do not. See [Notifying people](commands.md#notifying-people).

`cc` / `bcc` and `signature` / `signature_from` on `send` / `reply` / `forward` match the CLI `--cc` / `--bcc` and `--signature` / `--signature-from` flags (Gmail only). Signature requires a prior interactive grant of `gmail.settings.basic` (run one terminal command with `--signature`); the MCP server will not open a browser. Pass a body/comment without an existing signature — append is not idempotent.

`send`, `reply` and `forward` answer with the fields of the command (`id`, `status`, `scheduled_at`) and `message_id`, which equals `id`. `edit` answers with `id`, the ID it was given, and Slack's `ts`; its `message_id` is the `ts` too.

### Tool annotations and send guardrails

Every tool declares MCP [tool annotations](https://modelcontextprotocol.io/specification/2025-06-18/server/tools#tool-annotations) so clients can decide what needs confirmation: read tools are `readOnlyHint: true`; `send`, `reply`, `react`, `forward`, `edit`, `delete`, `read`, `archive`, `mute` and `run` (it can run any subcommand) are `destructiveHint: true`; `unarchive` and `unread` change the inbox but destroy nothing (`readOnlyHint: false`, `destructiveHint: false`). Configure your client to ask before calling destructive tools.

An agent that reads your messages through MCP can be steered by their content (prompt injection). Two guardrails limit what it can send:

- Set `[mcp] allowed_recipients` in `config.toml` to restrict `send`, `reply`, `forward`, `edit`, `delete` (named tools and through `run`), `gmail draft send`, `scheduled edit` / `cancel` / `send` and `linkedin invitations accept` / `ignore` (through `run`) to a list of recipients. People in `mention` must be on it too; `mention_everyone` has no list of its own, since it reaches the members of a conversation that is on it. Empty, the default, allows any recipient. See [`[mcp]`](configuration.md#mcp).
- When `void mcp` runs under a [hook](hooks.md) agent (`VOID_HOOK` set), sending is refused unless the hook or `[hooks]` allows it, a deletion unless the hook has `allow_delete`, `scheduled cancel` unless the hook lists it, `mention_everyone` unless it has `allow_mention_everyone`, an answer to a LinkedIn invitation follows [`answer_invitations`](hooks.md#sorting-linkedin-invitations) of the hook, and every tool, named or through `run`, applies the hook's [permissions](hooks.md#permissions) (`health` counts as `doctor`). See [Security: hooks and sending](hooks.md#security-hooks-and-sending).

The server reads `config.toml` again when it changes (and, in remote store mode, re-checks the snapshot at most every 30 seconds, and after each write made through `run`), so a new `[mcp] allowed_recipients`, a new connection or a fresher remote snapshot applies to the next tool call without restarting the MCP client. An edit that does not parse is ignored and the last good configuration stays in force.

In-process write tools (`send`, `reply`, `react`, `edit`, `delete`, `forward`, `read`, `unread`, `archive`, `unarchive`, `mute`) require **local store mode**. Use **`run`** instead when on a remote client — it follows the same SSH proxy path as the CLI.

## Architecture

```
Agent ──stdio JSON-RPC──► void mcp ──┬── named tools ──► service/ ──► void.db
                                     └── run tool ──► void subprocess (full CLI)
```

Named tools and the CLI share `void-cli/src/service/` so behavior stays in lockstep.
