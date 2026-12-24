# Configuration

`void setup` creates and maintains the configuration for you — you rarely need to edit it by hand. This page documents the full schema for when you do.

- [File location](#file-location)
- [Full example](#full-example)
- [`[store]`](#store)
- [`[sync]`](#sync)
- [`[hooks]`](#hooks)
- [`[mcp]`](#mcp)
- [`[[connections]]`](#connections)
- [`ignore_conversations`](#ignore_conversations)
- [Data storage layout](#data-storage-layout)

## File location

| Platform | Path |
|----------|------|
| Linux | `~/.config/void/config.toml` |
| macOS | `~/.config/void/config.toml` if it exists, otherwise `~/Library/Application Support/void/config.toml` |
| Windows | `%APPDATA%\void\config.toml` |

Override with the global `--config <path>` flag. Void keeps backward compatibility with existing Unix-style paths when those directories already exist, and automatically migrates legacy `[[accounts]]` sections to `[[connections]]` on load.

The sync daemon follows `config.toml` while it runs (it looks at the file every 2 seconds): mute lists (`ignore_conversations`) apply in place, `retention_days` at the next daily prune, and a change to `[[connections]]` or `[sync]` (a connection added or removed by `void setup`, `void hn keywords add`, a new poll interval) restarts the connectors in-process within a few seconds. A connection that fails its check then is tried again, at most every 5 minutes, and `void sync status` says why. There is no need to run `void sync restart` after editing the file. An edit that does not parse is reported in the daemon log and ignored; the daemon keeps the last good configuration. Unknown sections or keys, typos (`alow_send`), wrong types and out-of-range values are listed in the daemon log at start-up and on each reload, and by `void doctor`; void uses the default for each of them.

Commands that change the config (`void mute`, `void hn/gn/reddit …`, `void setup`, the sync daemon when Slack rotates its token) edit only the keys they change: your comments, key order, commented-out examples and sections void does not know are kept. Writers take an advisory lock on `config.toml.lock` next to the file, and each one applies its own change to the file as it is on disk, so two writers do not undo each other. A config file that no longer parses is never overwritten; the command fails instead. The file is written owner-only (`0600`).

## Full example

```toml
[store]
path = "~/.local/share/void"

[sync]
gmail_poll_interval_secs = 30
calendar_poll_interval_secs = 60
hackernews_poll_interval_secs = 3600
reddit_poll_interval_secs = 3600
linkedin_poll_interval_secs = 1800
linkedin_backfill_days = 15
linkedin_full_comment_walk_hours = 6
retention_days = 15
scheduled_max_late_minutes = 60
github_poll_interval_secs = 120
circleback_poll_interval_secs = 900
googlenews_poll_interval_secs = 3600
withings_poll_interval_secs = 3600

[hooks]
# allow_send = false   # absent: hooks decide for the recipients they list
allowed_recipients = []
log_retention_days = 0

[mcp]
allowed_recipients = []

[[connections]]
id = "whatsapp"
type = "whatsapp"
ignore_conversations = ["noisy-group@g.us", "spam"]

[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-..."
user_token = "xoxp-..."
ignore_conversations = ["random", "social"]

[[connections]]
id = "telegram"
type = "telegram"

[[connections]]
id = "you@gmail.com"
type = "gmail"
credentials_file = "~/.config/void/google-credentials.json"

[[connections]]
id = "you@gmail.com-calendar"
type = "calendar"
credentials_file = "~/.config/void/google-credentials.json"
calendar_ids = ["primary"]

[[connections]]
id = "hackernews"
type = "hackernews"
keywords = ["rust", "ai", "startup"]
min_score = 100

[[connections]]
id = "reddit"
type = "reddit"
client_id = "your-reddit-app-client-id"
client_secret = "your-reddit-app-client-secret"
refresh_token = "stored-by-setup-when-commenting-enabled"
subreddits = ["rust", "programming"]
keywords = ["ai", "startup"]
min_score = 50

[[connections]]
id = "linkedin"
type = "linkedin"
api_key = "your-unipile-api-key"
dsn = "https://api1.unipile.com:13111"
account_id = "your-unipile-account-id"

[[connections]]
id = "github"
type = "github"
token = "ghp_..."
username = "your-github-handle"
ignore_conversations = ["facebook/react"]

[[connections]]
id = "alerts"
type = "ntfy"
topic = "<long random topic>"
```

## `[store]`

| Field | Default | Description |
|-------|---------|-------------|
| `path` | `~/.local/share/void` (Unix), `%APPDATA%\void` (Windows) | Where the database, sessions, and tokens live |
| `mode` | `"local"` | `"local"` or `"remote"` — see the [Remote store guide](remote-store.md) for `[store.remote]`, `[store.remote.ssh]`, and `[store.remote.cache]` |

## `[sync]`

Polling intervals for connectors that poll (push-based connectors — WhatsApp, Telegram, Slack — receive events over persistent connections and don't poll).

An interval below 10 seconds (including `0`) is raised to 10 seconds, with a warning in the daemon log.

`retention_days` is how long a message stays in the local database. On each sync start, and once a day after that, void deletes messages older than this and removes their cached files, along with hook logs (which hold the triggering message and the agent output, see [`log_retention_days`](#hooks)) and snoozes whose messages are gone. Saved messages, snoozed ones (until `retention_days` after they are back in the inbox), mail still in the Gmail inbox and unanswered LinkedIn message requests and invitations are kept. `0` disables the cutoff. The database file shrinks on the next sync start.

| Field | Default |
|-------|---------|
| `gmail_poll_interval_secs` | 30 |
| `calendar_poll_interval_secs` | 60 |
| `hackernews_poll_interval_secs` | 3600 |
| `reddit_poll_interval_secs` | 3600 |
| `linkedin_poll_interval_secs` | 1800 |
| `linkedin_backfill_days` | 15 (raising it later reads the missing period; messages older than `retention_days` are then deleted by the daily cleanup) |
| `linkedin_full_comment_walk_hours` | 6 (a LinkedIn post whose comment count did not change is not re-read between two full walks; `0` re-reads every post on every poll) |
| `retention_days` | 15 |
| `scheduled_max_late_minutes` | 60 (how late a [scheduled message](commands.md#scheduled-messages) that void holds may leave; after that it is `missed`. `0`: not even a minute, so a short restart is enough to miss one) |
| `github_poll_interval_secs` | 120 (GitHub's `X-Poll-Interval` wins when it is longer) |
| `circleback_poll_interval_secs` | 900 |
| `googlenews_poll_interval_secs` | 3600 |
| `withings_poll_interval_secs` | 3600 |

The poll-based connectors (LinkedIn, Reddit, GitHub, Circleback, Hacker News, Google News,
Withings) have no push channel a local daemon can use without a public endpoint, so they poll.
A failed poll is retried with a growing delay (up to 30 minutes, never shorter than the interval),
and `void doctor` shows each connection's last successful poll, and the last error while polls fail.

## `[hooks]`

What agents spawned by [hooks](hooks.md) may do. Hook agents read untrusted inbound messages, so by default they cannot send: `void send`, `void reply`, `void forward`, `void gmail forward`, `void gmail draft send`, `void slack forward`, `void slack schedule`, `void edit` (and `void slack edit`), `void scheduled edit`, `send` and `cancel`, `void delete`, `void telegram forward`, `void linkedin invitations accept` and `ignore`, `void calendar create --attendees`, `void calendar update`, `void calendar delete` and `void calendar respond --comment` (Google e-mails the guests) (and the MCP tools of the same name) fail when the `VOID_HOOK` environment variable, which void sets on every hook agent, is present. `void gmail draft create` works. A hook can narrow these settings, and send to the recipients it lists, with its own [`[permissions]`](hooks.md#permissions), which can also let it [delete messages you sent](hooks.md#deleting-sent-messages) or [answer LinkedIn invitations](hooks.md#sorting-linkedin-invitations) unless `allow_send = false` here. See [Security: hooks and sending](hooks.md#security-hooks-and-sending).

| Field | Default | Description |
|-------|---------|-------------|
| `allow_send` | absent | `true`: every hook's agent may send, reply, forward and edit. `false`: none may, nor delete, nor [unsubscribe](hooks.md#unsubscribing), whatever its hook says. Absent: only those whose hook allows it, to the recipients it lists |
| `allowed_recipients` | `[]` | When non-empty, every recipient (including `cc` / `bcc`) must be on this list. Entries match an email address, phone number, Slack channel or user ID, or a void or connector-side conversation ID, case-insensitively, or an ntfy topic, exactly. Empty allows any recipient |
| `log_retention_days` | `0` | Drop the prompt and the raw output of hook runs after this many days, and keep the rest (summary, error, actions) four times longer. `0`: whole runs are deleted after `[sync] retention_days` |

## `[mcp]`

Guardrails for the [MCP server](mcp.md).

| Field | Default | Description |
|-------|---------|-------------|
| `allowed_recipients` | `[]` | When non-empty, the MCP `send`, `reply`, `forward`, `edit` and `delete` tools (and the matching commands through `run`) may only reach these recipients, matched as for `[hooks]`. The web request of `gmail unsubscribe` is then refused. Empty keeps the default: any recipient |

In [remote store mode](remote-store.md), commands are proxied over SSH before recipients can be resolved, so a send from a hook agent or MCP fails when the matching `allowed_recipients` list is set. Run the agent on the host that holds the store.

## `[[connections]]`

Each connection is one account on one service. Every connection has:

| Field | Required | Description |
|-------|----------|-------------|
| `id` | yes | Unique name you choose — used by `--connection <id>`. Letters, digits and `. _ @ + -` only, unique across all connections whatever their type. `void doctor` reports duplicates. (Calendar keeps its OAuth token in `{id}-calendar-token.json`; earlier versions used `{id}-token.json`, the Gmail file name, and the token is copied to the new name on first use) |
| `type` | yes | One of `whatsapp`, `telegram`, `slack`, `gmail`, `calendar`, `hackernews`, `googlenews`, `linkedin`, `reddit`, `github`, `circleback`, `withings`, `imessage`, `ntfy` |
| `ignore_conversations` | no | List of conversations to auto-mute (see below) |

Per-type fields:

| Type | Required fields | Optional fields |
|------|-----------------|-----------------|
| `whatsapp` | — | — |
| `telegram` | — | `api_id`, `api_hash` (custom Telegram API credentials) |
| `slack` | `app_token` (`xapp-…`), `user_token` (`xoxp-…`) | `app_id`, `config_refresh_token` |
| `gmail` | — | `credentials_file` (custom Google OAuth client), `push` (`"imap_idle"` for instant new mail over IMAP IDLE, needs re-running `void setup`; default off, see [Gmail push](connectors.md#instant-new-mail-imap-idle-push-opt-in)), `push_poll_interval_secs` (API safety-net poll while push is connected, default 300) |
| `calendar` | — | `credentials_file`, `calendar_ids` (default: primary), `push_url` + `push_listen` (opt-in push notifications for a daemon reachable from the internet: public `https://` URL Google calls, and the local `host:port` the reverse proxy forwards it to; push is on when `push_url` is set, which needs `push_listen`; see [Calendar push notifications](deployment.md#calendar-push-notifications-optional)) |
| `hackernews` | — | `keywords` (default: `[]`), `min_score` (default: 0) |
| `googlenews` | — | `keywords`, `when`, `language`, `country` |
| `reddit` | `client_id`, `client_secret` | `refresh_token` (optional, enables commenting), `subreddits` (default: `[]`), `keywords` (default: `[]`), `min_score` (default: 0) |
| `linkedin` | `api_key`, `dsn`, `account_id` (Unipile), or `mode = "browser"` alone, which `void setup` writes with the session it needs (see [Without Unipile](connectors.md#without-unipile-beta)) | — |
| `github` | `token`, `username` | `reasons` (default: `["mention", "team_mention", "assign", "author", "comment"]`, see [GitHub](connectors.md#github)), `archive_marks_done` (default: `true`; `false` keeps the archive of void and the notifications of GitHub apart) |
| `circleback` | `api_key` | `backfill_days` (default: 365), `include_transcript` (default: `true`) |
| `withings` | `client_id`, `client_secret` | `streams` (default: all of `measures`, `activity`, `sleep`, `workouts`, `heart`, `devices`), `backfill_days` (default: 365) |
| `imessage` | — (macOS only) | `db_path` (default: `~/Library/Messages/chat.db`), `backfill_days` (history imported by the first sync, default: 15) |
| `ntfy` | `topic` | `server` (default: `https://ntfy.sh`), `token` (for protected topics), `default_priority` (`min`, `low`, `default`, `high` or `urgent`; default: `default`), `allow_http` (default: `false`; `true` accepts a server without HTTPS on your own network) |

You can declare multiple connections of the same type (two Slack workspaces, several Gmail accounts, …) — give each a distinct `id`.

## `ignore_conversations`

Any connection can include an `ignore_conversations` list. Matching conversations are auto-muted (case-insensitive substring match on name or external ID). The sync daemon follows `config.toml`: a conversation that matches is muted the moment it is first stored, and an edit to the list (by hand or with `void mute`) is applied to existing conversations within a few seconds, without restarting the daemon. Useful for permanently silencing noisy groups or channels:

```toml
[[connections]]
id = "whatsapp"
type = "whatsapp"
ignore_conversations = ["noisy-group@g.us", "spam", "social"]
```

You can also mute/unmute interactively with `void mute` — see the [command reference](commands.md#acting).

## Data storage layout

Everything lives locally under `store.path` — no external database, no Docker:

| File | Content |
|------|---------|
| `void.db` | Main SQLite database (WAL mode), plus `void.db-shm` / `void.db-wal` |
| `whatsapp-<connection-id>.db` | WhatsApp session |
| `telegram-<connection-id>.json` | Telegram session |
| `linkedin-<connection-id>.cookies` | LinkedIn session, without Unipile, with a few files of the same name |
| `<connection-id>-token.json` | OAuth2 token cache of Gmail |
| `<connection-id>-calendar-token.json` | OAuth2 token cache of Calendar |
| `<connection-id>-withings-token.json` | OAuth2 token cache of Withings |
| `files/` | Files downloaded by the sync daemon (Slack) |
| `downloads/` | Where the agents of hooks and MCP clients may save what they download |
| `staging/` | Files in transit from and to the clients of a [remote store](remote-store.md) |
| `void-sync.log` | Log of the daemon started with `void sync start --daemon`. Past 20 MB it is moved to `void-sync.log.1`, which replaces the previous one. The log file of a launchd or systemd service is limited the same way, next to itself |
| `LOCK` | Single-instance lock: the running sync daemon holds an OS advisory lock on it (and writes its PID in it). A file left behind by a crash is harmless |

The config file lives at the platform config path (above), separate from the store.
