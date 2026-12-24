# Void CLI

![void banner](docs/assets/readme-banner.svg)

[![CI](https://github.com/MaximeGaudin/void/actions/workflows/ci.yml/badge.svg)](https://github.com/MaximeGaudin/void/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/MaximeGaudin/void)](https://github.com/MaximeGaudin/void/releases/latest)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.99%2B-orange.svg)](Cargo.toml)

**One inbox for everything.** `void` unifies WhatsApp, iMessage, Telegram, Slack, Gmail, Google Calendar, LinkedIn, GitHub, Circleback, Withings, Hacker News, Google News, and Reddit into a single local-first command-line tool — one inbox, one search index, one set of commands. It also sends push notifications to your phone through [ntfy](docs/connectors.md#ntfy).

It is built for terminals, shell scripts, and AI agents:

- **One inbox** — `void inbox` shows every unprocessed message across all your accounts
- **Local-first** — a background daemon syncs everything into SQLite; reads are instant and work offline
- **Full-text search** — FTS5 across every message on every service
- **Inbox Zero** — triage, act, snooze, archive; muted noise stays out of sight
- **Agent hooks** — run Claude Code (or any agent CLI) on new messages or cron schedules
- **MCP server** — `void mcp` exposes inbox read/write tools and full CLI parity via `run` over stdio ([docs/mcp.md](docs/mcp.md))
- **Remote mode** — sync on a home server, drive it from any laptop over plain SSH
- **Tiny footprint** — one binary, no runtime, no database server: the daemon uses around 20 MB of memory with 8 accounts syncing and 21,000 messages (measured on Apple Silicon)

**Start here:** [Install](docs/install.md) · [Commands](docs/commands.md) · [MCP server](docs/mcp.md) · [Connector setup](docs/connectors.md) · [Configuration](docs/configuration.md) · [Hooks](docs/hooks.md) · [Remote store](docs/remote-store.md)

## Install

```bash
# macOS (Homebrew) — recommended
brew install MaximeGaudin/tap/void

# macOS (Apple Silicon, direct)
curl -fsSL https://github.com/MaximeGaudin/void/releases/latest/download/void-darwin-arm64.tar.gz | sudo tar xz -C /usr/local/bin

# Linux (x86_64)
curl -fsSL https://github.com/MaximeGaudin/void/releases/latest/download/void-linux-amd64.tar.gz | sudo tar xz -C /usr/local/bin
```

macOS Intel, Linux ARM64, Windows, and build-from-source: see [Install](docs/install.md).

## Quick start

```bash
void setup            # interactive wizard — connect WhatsApp, Slack, Gmail, ...
void sync start --daemon    # start the background sync daemon

void inbox                                            # everything unprocessed, all services
void search "quarterly report"                        # full-text search across all of it
void search --from alice --has file                   # or by sender, date, attachment...
void watch                                            # changes as they happen, as JSON lines
void reply <id> --message "On it — sending today."    # reply from where you are
void archive <id>                                     # done; on to the next one
void snooze <id> --until tomorrow                     # not now; back at 08:00
```

WhatsApp and Telegram connect by scanning a QR code. iMessage reads the Messages app of the Mac it runs on, once you grant Full Disk Access. Gmail and Calendar ship with built-in OAuth credentials — no Google Cloud project required. Slack, Reddit, GitHub, Circleback and Withings need credentials you register once with that service, which takes a few minutes the first time; LinkedIn asks for a request copied from your browser, or a Unipile account. Step-by-step per service: [Connector setup](docs/connectors.md).

## The Inbox Zero loop

Void follows an **Inbox Zero** model: every unprocessed message from every service lands in a single inbox, and the goal is to empty it.

1. **Triage** — `void inbox` shows all unarchived messages across every connector
2. **Act** — reply, react, forward, draft, or just read
3. **Archive** — `void archive <id>` marks the item as processed
4. **Done** — when `void inbox` returns nothing, you're at Inbox Zero

Noise never reaches the inbox in the first place: `void mute` (or `ignore_conversations` in the config) silences groups and channels permanently. `void inbox --all` reviews what's been archived.

## Everyday examples

### Messaging

```bash
# Send anywhere through one interface
void send --via slack --to "#general" --message "Hello team"
void send --via whatsapp --to "+33612345678" --message "Running 5 min late"
void send --via telegram --to "#Notes" --message "Screenshot" --file ./screenshot.png   # a chat, by its name
cat photo.jpg | void reply <id> --message "Here it is" --file - --file-name photo.jpg
void send --via imessage --to "+33612345678" --message "On my way"
void send --via ntfy --message "Build done" --priority high    # push notification

# Threads, reactions, edits, scheduled messages
void reply <id> --message "Agreed" --in-thread
void members <conversation>            # who is there, with the IDs for --mention
void reply <id> --message "@{U012AB3CD} your turn" --mention U012AB3CD
void read <id>                       # clears the badge in the official app; a blue tick on WhatsApp
void react <id> --emoji 🚀             # --remove takes it back; Slack, WhatsApp, Telegram, LinkedIn
void edit <id> --message "Fixed typo"  # your own messages; Slack, WhatsApp, Telegram
void delete <id>                      # for everyone
void send --via slack --to "#standup" --message "OOO today" --at "2026-06-12 09:00"
void reply <id> --message "Any news?" --at "fri 10:00" --unless-reply   # Slack, Gmail, WhatsApp, Telegram, LinkedIn, iMessage
void scheduled list                   # also edit, cancel, send (now)

# Forward an email, save an attachment
void forward <id> --to bob@x.com --comment "FYI"
void download <id> --out ./contract.pdf

# Bulk-archive an old backlog
void archive --before 2026-05-01 --connector slack
```

### Gmail

Docs: [commands](docs/commands.md#gmail) · [setup](docs/connectors.md#gmail--google-calendar)

```bash
void gmail search "from:boss newer_than:7d"
void gmail thread <id>              # --html adds the HTML of each message

# Send, reply, or draft (optional --cc / --bcc / --signature)
void send --via gmail --to alice@x.com --subject "Q3" --message "LGTM."
void reply <id> --message "Agreed — shipping Friday."
void gmail draft create --reply-to <id> --subject "Re: Q3" --message "LGTM, approved."
void gmail draft send <draft-id>

# Leave a mailing list, and archive what it sent
void gmail unsubscribe <id> --archive-all

# Archive in Gmail by removing the INBOX label, in bulk
void gmail batch-modify <id1> <id2> --remove INBOX
```

`void inbox` is the Inbox Zero surface for Gmail's `INBOX` label: after every sync it reconciles its archive state with Gmail, so mail you archive in the Gmail web UI disappears from `void inbox` (and vice versa). It lists one item per **thread** — the thread's latest unarchived message — while `void gmail search 'in:inbox'` lists individual **messages**; archiving the shown item removes that message's `INBOX` label and the thread's next message surfaces until the thread is fully out of Gmail's inbox.

### Calendar

Docs: [commands](docs/commands.md#calendar)

```bash
void calendar list                  # today
void calendar list --week           # this week
void calendar list --day tomorrow
void calendar create --title "1:1 Alice" --start "2026-06-16T14:00" --meet   # ends +30min by default
void calendar availability --attendees alice@x.com,bob@x.com --from 2026-06-15T09:00 --to 2026-06-15T18:00
void calendar respond <id> --status accepted
```

### GitHub

Review requests, assignments, @mentions and updates on your issues and pull requests land in your inbox, one conversation per repository. Needs a classic token with the `notifications` scope ([setup](docs/connectors.md#github)).

```bash
void inbox --connector github
void mute owner/noisy-repo
```

### Hacker News

Keyword-watched stories land in your inbox, one conversation per story:

```bash
void config add hackernews keywords rust local-first
void config set hackernews min_score 100
```

### Reddit

Keyword- and score-filtered posts from watched subreddits land in your inbox like any other message. Enable commenting during `void setup` to sync thread comments and reply from the CLI (browser OAuth, stores `refresh_token`).

```bash
void config add reddit subreddits rust programming
void config add reddit keywords ai llm
void config set reddit min_score 50
void config get reddit
void reply <message-id> --message "Thanks!"
```

### Circleback

Meetings recorded by [Circleback](https://circleback.ai) sync read-only into the same inbox: one conversation per meeting, holding the notes, the action items, and every transcript turn attributed to its speaker. Past meetings become searchable next to your messages.

```bash
void inbox --connector circleback
void search "pricing objection" --connector circleback
void messages <conversation-id>
```

### Withings

Health data from [Withings](https://www.withings.com) scales, blood-pressure monitors and watches syncs read-only into the same inbox: one conversation per stream — body measurements, daily activity, sleep, workouts, heart/ECG, devices — and one message per measurement group, day, night, session or recording.

```bash
void inbox --connector withings
void messages withings-sleep
void search "weight" --connector withings
```

### Google News

Keyword-watched articles from the public Google News RSS feed land in your inbox — one search per keyword, filtered by recency:

```bash
void config add googlenews keywords "intelligence artificielle" startup
void config set googlenews when 7d          # only articles from the last 7 days
void config set googlenews language fr      # hl parameter
void config set googlenews country FR       # gl parameter
```

### Automation with hooks

Hooks run an AI agent on new messages or cron schedules — and since the agent can call `void` itself, it can triage, draft, and notify on your behalf. Docs: [Hooks](docs/hooks.md)

```bash
# Get pinged on Telegram when an important email lands
void hook create --name email-triage --trigger new_message --connector gmail \
  --allow-send --allow-recipient "<id of your Notes chat>" \
  --prompt 'New email: {message}. If important and actionable, run: void send --via telegram --conversation "<id of your Notes chat>" --message "<one-line summary>". Otherwise do nothing.'

# Weekday-morning digest
void hook create --name digest --trigger schedule --cron "0 8 * * mon-fri" \
  --prompt-file ~/.config/void/prompts/digest.md --max-turns 10
```

## How it works

A background daemon keeps a local SQLite database in sync with every connected service. Read commands hit the local database — instant, offline-capable. Write commands call the service APIs directly.

```
            reads (instant, offline)          writes (direct API)
  void ◄──────────► SQLite (FTS5) ◄────── sync daemon ──────► services
                                              │
        WhatsApp │ Telegram │ Slack │ iMessage ──── push (WebSocket / MTProto / file events)
        Gmail │ Calendar ──── polling, or push (opt-in)
        LinkedIn │ GitHub │ Reddit │ HN │ Google News │ Circleback │ Withings ──── polling
        ntfy ──── send only
```

Senders come with names and profile pictures wherever the service offers them, so a client built on the JSON output can show them. Edits to `config.toml` apply to the running daemon within seconds, without a restart.

| Crate | Role |
|-------|------|
| `void-core` | Config, database, models, hooks, `Connector` trait, sync engine |
| `void-hook-client` | The `void` command inside a hook's container |
| `void-cli` | The `void` binary: clap commands, output formatting |
| `void-slack`, `void-gmail`, `void-calendar`, `void-whatsapp`, `void-imessage`, `void-telegram`, `void-hackernews`, `void-googlenews`, `void-linkedin`, `void-github`, `void-reddit`, `void-circleback`, `void-withings`, `void-ntfy` | One crate per connector |

All data stays on your machine in `~/.local/share/void` — no external database, no Docker, no cloud. Layout details: [Configuration](docs/configuration.md#data-storage-layout).

### Two ways to run it

| | **Local mode** (default) | **Remote mode** |
|---|---|---|
| Where sync runs | your machine | an always-on server |
| Setup | nothing beyond `void setup` | one server + a 4-line client config |
| When your laptop is off | sync and hooks pause | sync and hooks keep running 24/7 |
| Multiple machines | one database per machine | any laptop, over plain SSH |

**Local mode** is the zero-infrastructure default: daemon, database, and credentials all live on your machine. The only catch is that sync follows your laptop — closed lid means a stale inbox and silent hooks until it wakes.

**Remote mode** moves the daemon (and your credentials) to a home server or VPS. Your laptop keeps a cached snapshot for instant, offline-capable reads, and proxies writes to the server over plain SSH — no extra service, no open ports beyond SSH.

Details, trade-offs, and migration: [Deployment modes](docs/deployment.md) · config reference: [Remote store](docs/remote-store.md)

## Documentation

- [Install](docs/install.md) — all platforms, build from source
- [Command reference](docs/commands.md) — every command and flag
- [Connector setup](docs/connectors.md) — credentials and onboarding per service
- [Configuration](docs/configuration.md) — full `config.toml` schema, data layout
- [MCP server](docs/mcp.md) — tools for AI agents over stdio
- [Hooks](docs/hooks.md) — LLM automation: triggers, placeholders, agent contract
- [Deployment modes](docs/deployment.md) — local vs remote sync: trade-offs, architecture, migration
- [Remote store](docs/remote-store.md) — server-side sync over SSH
- [Adding a connector](docs/adding-a-connector.md) — wire in a new service
- [Testing](docs/testing.md) — suite layout, conventions, coverage gaps

## Development

```bash
./scripts/check.sh       # fmt + clippy + tests, same as CI
cargo build --release
```

Contributions welcome — read [CONTRIBUTING.md](CONTRIBUTING.md), and [Adding a connector](docs/adding-a-connector.md) is the best place to start. Security reports: [SECURITY.md](SECURITY.md). Release notes: [CHANGELOG.md](CHANGELOG.md).

## License

Copyright (C) 2026 Maxime Gaudin

Free software under the [GNU Affero General Public License v3.0](https://www.gnu.org/licenses/agpl-3.0.html). See [LICENSE](LICENSE) for the full text.
