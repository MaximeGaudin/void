# Command reference

Complete reference for every `void` command. For per-service credential setup, see [Connector setup](connectors.md).

- [Command tree](#command-tree)
- [Global flags](#global-flags)
- [Common read flags](#common-read-flags)
- [Dates and times](#dates-and-times)
- [Output](#output)
- [Reading](#reading)
- [Acting](#acting)
- [Calendar](#calendar)
- [Gmail](#gmail)
- [Reactions](#reactions)
- [Editing and deleting your messages](#editing-and-deleting-your-messages)
- [Slack](#slack)
- [WhatsApp, Telegram, LinkedIn](#whatsapp-telegram-linkedin)
- [Connection settings](#connection-settings)
- [Hooks](#hooks)
- [System](#system)
- [MCP](#mcp)
- [Remote store](#remote-store)

## Command tree

```
void setup | doctor | update | mcp
void sync start|stop|restart|status|clear
void inbox | conversations | messages <conv> | message <ids…> | search <q> | watch | contacts | me | channels | members <conv>
void send | reply <id> | react <id> | edit <id> | delete <id> | forward <id> | download <id> | avatar <reference>
void read <ids…> | unread <ids…>
void scheduled list|edit|cancel|send
void archive <ids…> | unarchive <ids…> | snooze <ids…> | snooze list | unsnooze <ids…> | mute <targets…> | mute list | unmute <targets…>
void config get|set|add|remove|clear <connection> <key> [values…]
void gmail search|thread|url|labels|label|batch-modify|unsubscribe|draft (list|create|update|delete|send)
void slack react|edit|schedule|open|saved|emoji
void linkedin invitations list|accept|ignore
void calendar list|create|update|respond|delete|search|availability|calendars
void hook list|show|create|edit|delete|enable|disable|test|push|log
void remote status|refresh|update
```

Former spellings are hidden aliases and keep working:

| Former | Now |
|--------|-----|
| `void sync --daemon` / `--status` / `--stop` / `--restart` / `--clear` / `--clear-connector X` | `void sync start --daemon` / `status` / `stop` / `restart` / `clear` / `clear --connector X` |
| `void hn …`, `void gn …`, `void reddit …` (`rd`) | `void config get|set|add|remove|clear <connection> <key>` |
| `void slack forward`, `void telegram forward`, `void gmail forward` | `void forward` |
| `void slack download [--file-index N]`, `void whatsapp download`, `void telegram download`, `void linkedin download` | `void download [--index N]` |
| `void mute --unmute X`, `void mute --list`, `void snooze --list` | `void unmute X`, `void mute list`, `void snooze list` |
| `void calendar [--day/--from/--to]`, `void calendar week` | `void calendar list [--day/--from/--to]`, `void calendar list --week` |
| `void gmail drafts` | `void gmail draft list` |
| `--size`, `--max` | `-n` / `--limit` |
| `gmail draft --body` | `gmail draft --message` |
| `slack schedule --channel`, `slack open --users` | `--to` |

## Global flags

Available on every command:

| Flag | Description |
|------|-------------|
| `--store <path>` | Override store directory |
| `--config <path>` | Override config file path |
| `-v`, `--verbose` | Enable debug logging |
| `--no-context` | `inbox`, `messages`, `search`: leave out the related messages (thread / context group) added to each result. Accepted anywhere, listed only in those commands' help |

## Common read flags

Most read commands accept:

| Flag | Description |
|------|-------------|
| `--connector <type>` | Filter by connector: `slack`, `gmail`, `whatsapp`, `telegram`, `imessage`, `calendar`, `linkedin` (alias: `li`), `github` (alias: `gh`), `hackernews` (alias: `hn`), `googlenews` (alias: `gn`), `reddit` (alias: `rd`), `circleback` (alias: `cb`), `withings`, `ntfy` (send only) |
| `--connection <id>` | Filter by connection ID (when you have several accounts of one type). A connection ID matches that connection only; any other value matches connection IDs that contain it |
| `-n`, `--limit <N>` | Limit number of results, 1 to 10000 (default: 50; 100 for `messages`, `contacts` and `channels`; `--size` still works) |
| `--page <N>` | Page through results |
| `--include-muted` | Include muted conversations |

Paginated commands (`inbox`, `conversations`, `messages`, …) return a `pagination` object next to `data`: `current_page`, `page_size`, `total_elements`, `total_pages` and `has_more`. When `has_more` is `true`, more results wait on `--page <N+1>` — the default page holds only 50 items.

## Dates and times

Every flag that takes a date or a time (`snooze --until`, `send` / `reply` / `slack schedule --at`, `calendar --start` / `--end` / `--day` / `--from` / `--to`, `messages` / `search --since` / `--until`, `archive --before`) uses one parser, in your local time zone:

| Input | Meaning |
|-------|---------|
| `HH:MM`, `HH:MM:SS` | Today at that time |
| `YYYY-MM-DD` | That day (at the flag's default time, see below) |
| `YYYY-MM-DD HH:MM[:SS]`, `YYYY-MM-DDTHH:MM[:SS]` | That local date and time |
| `2026-03-31T17:00:00+02:00`, `…Z` | That exact instant (RFC 3339) |
| `today`, `tomorrow`, `yesterday` `[HH:MM]` | That day |
| `monday`, `mon`, `next fri` `[HH:MM]` | The next such day (never today) |
| `30m`, `3h`, `2d`, `1w` | Now plus the duration |
| `1767225600` | Unix timestamp in seconds (a 13-digit millisecond value is refused) |

A day without a time means 08:00 for `snooze --until`, 09:00 for `--at`, and 00:00 for calendar times. A local time that happens twice (daylight-saving change) is the first one; one that does not exist is an error. `--until` and `--at` must be in the future and at most five years ahead.

## Output

Commands print JSON on stdout in one envelope, pretty-printed: `{"data": …, "error": null}`, plus `pagination` on paginated reads. `void remote status` and `void remote refresh` are the exception: they print the object without the envelope. Human messages ("Message sent …", progress) go to stderr. A failed command prints `Error: …` on stderr and exits non-zero (2 for invalid arguments).

Write commands return what they did: `send`, `reply`, `forward`, `slack schedule` and `slack forward` print `{"id", "status": "sent" | "scheduled", "scheduled_at"}`; downloads print `{"path", "bytes"}` (nothing when `--out -` streams the file to stdout), or a list of them for a message with several files, where a file that failed has `{"index", "name", "error"}` instead and makes the exit code non-zero; `slack open` prints `{"channel_id"}`, `react` prints `{"message_id", "emoji", "removed"}`, `edit` `{"message_id", "edited": true}`, `delete` `{"message_id", "deleted": true, "for_me"}`, `slack react` / `slack edit` the message they changed, `calendar delete` `{"id", "deleted": true}`. `send` and `reply` add `warnings` when a part of the text was changed (see [Notifying people](#notifying-people)), and for a scheduled message `held_by`, with a warning when nothing runs to send it (see [Scheduled messages](#scheduled-messages)).

One spelling per concept: `-n`/`--limit` + `--page` for result limits, `--message` for message text, `--to` for recipients, `--connector` for a connector filter. List flags (`--cc`, `--bcc`, `--tags`, `--attendees`, `slack open --to`, `sync start --connectors`) can be repeated and/or comma-separated. Former spellings remain as hidden aliases: `--size`, `--max` (`-n`/`--limit`), `--body` (`gmail draft --message`), `--channel` (`slack schedule --to`), `--users` (`slack open --to`); `send` also accepts `--connector` for `--via`.

## Reading

| Command | Description |
|---------|-------------|
| `void inbox` | Unarchived messages across all connectors. `--all` includes archived items, `--unread` keeps what you have [not read](#read-and-unread) |
| `void search [query]` | Search all messages by text, sender, conversation, date, attachment... See [Search](#search) |
| `void conversations` | List conversations. `--unread` keeps those with something [not read](#read-and-unread) |
| `void messages <id>` | Messages in a conversation, oldest first. `--since <date>`, `--until <date>` (local days), `--order desc`, `--before` / `--after` / `--around <message-id>`, `--thread <message-id>`. See [Reading a conversation](#reading-a-conversation) |
| `void message <ids...>` | Messages by ID, archived, snoozed and muted ones included. Accepts the same IDs as `void download` (void ID, external ID, Slack link). Same objects as `void inbox` plus `conversation_name`, in the order of the arguments. An ID that is not found gives a `{"message_id", "error"}` entry at its place and a non-zero exit code; the others are still returned |
| `void watch` | Print what changes in the store as it happens, one JSON object per line. See [Watching for changes](#watching-for-changes) |
| `void contacts [search]` | List or search contacts |
| `void me` | Who you are on each connection. See [Your own messages](#your-own-messages) |
| `void channels [search]` | List channels and groups (excluding DMs) |
| `void members <conversation>` | Who is in a conversation. See [Members](#members) |

### Reading a conversation

```bash
void messages <conversation> --order desc -n 50   # the last 50 messages, newest first
void messages --before <message-id> -n 50         # the 50 messages before that one
void messages --after <message-id> -n 50          # the 50 messages after it
void messages --around <message-id> -n 20         # that message, 10 before it and 10 after it
void messages --thread <message-id>               # its whole thread
```

`--before`, `--after` and `--around` take the ID of a message, or a Slack link. Unlike page numbers, they do not shift when messages arrive: read back with `--before` and the oldest ID you have, and no message is missed or listed twice, even among messages of the same second. The conversation is optional, and must be the one of the message. They list oldest first too, unless `--order desc` is given. `--since` and `--until` go with `--before` and `--after`.

- A cursor must still be in the store. When its message was deleted, or removed by `retention_days`, the command fails and says so: start again with `--order desc`, or from another message.
- With `--order desc` or a cursor, each message is a row of its own. By default, `void messages` groups related messages in the row of the newest one, under `context` (`--no-context` gives one row each).
- `pagination` has `has_more_before` (older messages exist) and `has_more_after` (newer ones exist). `has_more` is about the direction you read in; with `--around`, it is about both. With a cursor, `current_page` and `total_pages` are `null`.

**Threads.** `--thread` takes any message of a Slack thread, of a Gmail thread or of the comments of a post (LinkedIn, Reddit, Hacker News), and returns all the messages of the thread, without pages. A message of another kind of conversation is an error. Next to `data`, `thread` has:

- `conversation_id`, and `root_id`, the first message of a Slack thread, even when it is not stored (`null` for other services)
- `complete`: `false` when messages are known to be missing, `true` when none is, `null` when void cannot tell. `missing` is their number, a minimum when the first message itself is missing
- `reply_count` and `last_reply_at` (Slack)
- `live`: what `--live` did, `null` without it

The first message of a Slack thread has `reply_count` and `last_reply_at` in `void messages` and `void message` too. They come from Slack. When Slack never gave the count (a thread that started while `void sync` was running), they are those of the stored replies, and `complete` is `null`.

**`--live`** (with `--thread`) reads the thread from Slack or Gmail first and stores what is missing. What it adds is history: it is stored archived and runs no hook. A message that the sync is still to deliver is not stored, so that it arrives in the inbox and runs its hooks: `left_to_sync` counts them, and `complete` is then `false`. For Gmail, these are the messages that are in the Gmail inbox; drafts, spam and deleted mail are left out. Other services refuse `--live`; for LinkedIn, void keeps the few requests it may make for the sync.

### Mentions

Services write a mention in their own way: `<@U012AB3CD>` or `<!subteam^S045EF>` on Slack, `@33612345678` on WhatsApp. `body` keeps that text, and `mentions` says what it means:

```json
{
  "body": "<@U012AB3CD> can you ask <!subteam^S045EF>?",
  "mentions": [
    {"raw": "<@U012AB3CD>", "kind": "user", "id": "U012AB3CD", "name": "Alice", "is_me": false},
    {"raw": "<!subteam^S045EF>", "kind": "group", "id": "S045EF", "name": "backend", "is_me": true}
  ]
}
```

- `raw` is the exact text to replace in `body`. It is `null` when the service names someone who is not in the text.
- `kind` is `user`, `group` (a Slack user group), `channel`, or `everyone` (`id` is then `channel`, `here` or `everyone`).
- `name` is `null` when void does not know it. Names come from the store: reading never asks the service. `void sync` asks once about an id it does not know, and keeps the answer.
- `is_me` is `true` for you and for a user group you are in, `null` when void cannot tell.
- `mentions` is `[]` when nobody is mentioned, and `null` when void cannot tell: on the other services, and on WhatsApp and Telegram messages stored before void read mentions.

| Service | Kinds |
|---|---|
| Slack | All. User groups need the scope `usergroups:read`, see [Slack](connectors.md#mentions-and-user-groups) |
| WhatsApp | `user`, and `everyone` |
| Telegram | `user`. The name of an `@username` is known once that person wrote in a chat void reads |

`--resolve-mentions` on `inbox`, `messages`, `message`, `search` and `slack saved` puts the names in `body` directly: `@Alice can you ask @backend?`. A mention without a name stays as it is. `snippet` of `search` is never changed. The MCP tools do it unless `resolve_mentions` is `false`, and so do the prompts of [hooks](hooks.md#prompt-placeholders). A name is chosen by the person: void puts it on one line, limits its length, and removes what could be read as another mention.

`void inbox --mentions-me` lists only the messages that mention you, or a user group you are in. `@channel` and `@here` do not count.

To mention someone, see [Notifying people](#notifying-people).

### Members

`void members <conversation>` takes a conversation ID and lists who is in it, in `data`: `{"id", "name", "handle", "avatar_url", "is_me"}`. What the service does not give is `null`. `id` is what `--mention` takes on Slack, WhatsApp and Telegram.

- **Slack, WhatsApp, Telegram, LinkedIn with Unipile** — asked to the service each time, through `void sync` when it runs. A list that is too long (over 20,000 people on Slack, 10,000 on Telegram) is an error.
- **LinkedIn without Unipile** — what `void sync` last read with the conversation. No request is made, so a conversation it has not read again since this version has none.
- **iMessage** — read from the Mac's own database.

WhatsApp gives no names: they are those of the people who wrote, or whom you have a direct chat with. Other services are an error. With a remote store the command runs on the server.

### Your own messages

Every message has `is_from_me`: `true` when you sent it, whatever the device, `false` when someone else did, and `null` when void does not know. Clients should show `null` as unknown, not as `false`. `metadata.is_from_me` is older and only there on some messages: read the top-level field. Calendar events are not messages and do not have it.

It is `null` on messages stored by a version of void without this field, until `void sync` has started once and learnt who you are, and for good on a few old Telegram messages (posts signed by a channel, messages without sender). See [Who you are](connectors.md#who-you-are) for each service.

A message of yours never asks for your attention. It is stored as archived, unless a message of someone else is in the inbox in the same context group (thread, chat or one-hour group): `void archive` then takes both. It does not bring an archived conversation back, and ends neither a snooze nor an archive that waits. It is still in `void messages` and in `context`. Two exceptions: what you write to yourself (your own direct chat on Slack, "Message yourself" on WhatsApp, Saved Messages on Telegram) arrives in the inbox like a message of someone else, and Gmail, where void follows the inbox of the service. A message with `is_from_me: null` is treated as one of someone else.

Answering does not archive what you answer: run `void archive` after `void reply` for that.

`void me` lists your ids on each connection of the store. It makes no network call.

```json
{
  "data": [
    {
      "connection_id": "whatsapp",
      "connector": "whatsapp",
      "ids": ["33600000000@s.whatsapp.net", "94004066660357@lid"],
      "name": "Max",
      "avatar_url": null
    }
  ],
  "error": null
}
```

- `connection_id` — the one of the messages: for Gmail, the address of the account.
- `ids` — every id a message of yours may have as `sender`. `null` when void does not know them yet (start `void sync`), `[]` when the connection has no author on your side (feeds).
- `name`, `avatar_url` — as the service gives them, else those of your latest message, else `null`.

### Search

`void search <query>` looks for messages that contain every word of the query. Each word may be in a different place: the text, the subject of an email, the sender's name, the names of the attached files, the people you sent the email to, or the name of the conversation. `void search "aubin budget"` finds the budget in the DM with Aubin.

- Case, accents, ligatures and HTML entities do not matter: `ete` finds `Été`, `oeuf` finds `œuf`, `R&D` finds the `R&amp;D` that Slack stores. Chinese, Japanese, Korean and Thai words are found inside a sentence, and emoji can be searched.
- Plurals and conjugations are found, in English and in French: `facture` finds `factures`, `deploy` finds `deployed`. Messages with the word as you typed it come first. A word of less than 4 letters, a number, a phrase between quotes, and the last word with `--prefix` stay exact.
- Common synonyms and acronyms are found, in English, in French, and from one to the other: `CNI` finds `carte d'identité`, `RH` finds `ressources humaines`, `rdv` finds `rendez-vous`, `PR` finds `pull request`, `facture` finds `invoice`, and the other way round. They come after the messages with the words as typed, and quotes leave them out. The [list](../crates/void-core/src/db/search_synonyms.txt) only has words with one clear meaning.
- Words that say nothing alone, in English and in French (`the`, `of`, `when`, `de`, `avec`...), are not required when the query has another one: `the budget of the kitchen` asks for `budget` and `kitchen`. They count between quotes, and in capitals: `IT support`.
- A word that is in no message is replaced by the closest ones (one letter wrong, two in a word of 8 letters or more), and `corrections` says so next to `data`: `[{"typed": "inferance", "used": ["inference"]}]`. A word that exists is never replaced, nor what stays exact.
- The name of a person, a user group or a channel finds the messages that [mention](#mentions) them, on Slack, WhatsApp and Telegram, when void knows the name.
- An elided article is left out: `l'équipe` finds `une équipe`.
- The name of a conversation may only start with the word: `gen` finds `general`.
- A word with an `@` or a digit is also searched in the sender's address or ID: `alice@example.com`, `@example.com`, `33612345678`, `U0123ABC`.
- Other spellings are found: `e-mail` and `email`, `follow-up` and `followup`, and a phone number however it is written (`0612345678`, `+33 6 12 34 56 78`).
- When nothing has every word, `partial` is `true` and the results are those that have at least half of them, the most first: a question such as `when is the budget meeting with aubin` finds "the budget meeting is on friday". What is excluded stays out.
- Any other punctuation is ignored.

| In a query | Meaning |
|------------|---------|
| `"weekly report"` | This exact phrase. Curly quotes and « » work too |
| `release -website`, `release -"the api"` | Without this word or phrase, wherever it is. When the query starts with a dash, put it after `--`: `void search -- "-website release"` |
| `invoice OR receipt march` | `march`, with either `invoice` or `receipt`. `OR` is in capitals |

Calendar events are searched too, by title, description, place, calendar and people invited. They come next to `data`, in `events`: `{"data": [...], "total_elements": 3}`, with the fields of `void calendar`. `--limit`, `--page` and `--sort` apply to both lists, and `--since`, `--until`, `--connection` and `--connector` too. `pagination` counts the messages only. The other filters are about messages: with one of them, or without a query, there is no event. `--connector calendar` gives events only.

Filters combine: a message must meet all of them. The query is optional when there is at least one.

| Flag | Keeps the messages |
|------|--------------------|
| `--from <name, address or ID>` | sent by this person: every word is in the name (`--from "alice mar"`), or the value is the address or ID (`alice@example.com`, `U0123ABC`), or a whole part of it (`33612345678`, `@example.com`). Case and accents do not matter |
| `--from-me` | sent by you, on any connector ([`is_from_me`](#your-own-messages) is `true`). Messages whose author void does not know are not found |
| `--to <name, address or ID>` | sent to this person: a recipient (To, Cc, Bcc) of an email, whoever wrote it, or your own messages in a private conversation with them |
| `--conversation <id>` | of this conversation, even if it is muted |
| `--since <date>`, `--until <date>` | of this period, both days included. See [Dates and times](#dates-and-times) |
| `--has file\|image\|link` | with an attached file (images, audio and video too, not stickers), an attached image, or an `http(s)` link in the text. Several (`--has file,link`): all of them |
| `--file-name <text>` | with an attached file whose name contains this text, even in the middle of a word |
| `--archived`, `--inbox` | archived, or not archived |
| `--kind dm\|group\|channel\|thread\|self` | of this kind of conversation |
| `--connector`, `--connection`, `--include-muted` | see [Common read flags](#common-read-flags) |

`--sort relevance` (default with a query) puts the best matches first: the matches in the message before those that need the name of its conversation (the newest first), the words as typed before their other forms, then the messages where the words are frequent, in the subject or side by side. Between similar matches, the recent one comes first. `--sort date` (default without a query) puts the newest first, `--sort oldest` the oldest.

With `--prefix`, the last word of the query may be the start of a longer one, to search while the user types: `void search "invo" --prefix` finds `invoice`. A phrase between quotes stays exact.

```bash
void search --from alice --has file --file-name pdf --since 2026-03-01 --until 2026-03-31
void search invoice --conversation work-C0123ABC --sort date
```

Each result is a message as in `void inbox`, plus:

- `matched`: the first place where a word of the query was found: `"body"`, else `"subject"`, `"file"` (the name of an attached file), `"sender"` (name or address), `"recipient"` (of an email you sent), or `"conversation"` (its name). `null` without a query.
- `snippet`: the part of the text with the most words of the query, at most 160 characters, or the start of the text when nothing matched in it. `null` when the message has no text.

```json
"matched": "body",
"snippet": {
  "text": "Été : la crème brûlée",
  "offset": 0,
  "matches": [{ "start": 9, "end": 14 }]
}
```

`text` is copied from `body` unchanged, starting at `offset`. `matches` are positions in `text`; `end` is the position after the last character. A match covers whole words, also with `--prefix`. All positions count characters (Unicode code points), not bytes: an accented letter is usually 1, a simple emoji 1, an emoji made of several (👩‍👧) more. In JavaScript, use `Array.from(text).slice(start, end)`, since string indexes there count UTF-16 units; Python string indexes work as they are.

### Watching for changes

`void watch` runs until you stop it, and prints one JSON object per line for each change, usually within a quarter of a second. It is made for a client that wants to feel live without listing the inbox again and again. It shows what `void sync` receives and what other void commands do.

```
{"seq":1798040000123000,"type":"ping"}
{"connection_id":"work","connector":"slack","conversation_id":"work-C1","message_id":"work-C1-17.1","seq":1798040003456000,"type":"message.new"}
```

A line says what to read again, not how it changed. Ids that do not apply are left out.

| Type | What happened |
|------|---------------|
| `message.new` | A message was stored. During a first sync or a backfill, old messages too: look at their `timestamp` before you notify anyone |
| `message.edited` | The text changed |
| `message.deleted` | The message was [deleted on its service](#edited-and-deleted-messages) |
| `message.reactions` | Reactions were added or removed |
| `message.archived`, `message.unarchived` | It left the inbox, or came back |
| `message.snoozed` | It was snoozed, or snoozed again. `message.archived` comes first, for each message of its thread |
| `message.resurfaced` | Its snooze ended, by time or by a new message. `message.unarchived` comes first. Only a running `void sync` ends snoozes. `void unsnooze` gives `message.unarchived` alone |
| `message.updated` | Anything else in the message: saved, read or marked as unread, moved to another conversation, files, details in `metadata`, or the [delivery status](#delivery-and-read-status) of one you sent |
| `conversation.updated` | A conversation is new, or its name, mute, unread count, kind or details changed. A new message counts as one only when it changes the unread count |
| `sync.status` | `void sync` started, lost or stopped a connection. A daemon that is killed says nothing |
| `reset` | Load everything again: what you know may be wrong |
| `ping` | Nothing. One comes first, when the watch is on, then after every 30 seconds without a line (`--ping <seconds>`). Without any line for a minute, the connection is dead |

Not told: the name and picture of a sender, the name of someone mentioned when void learns it later, `is_from_me` when void works it out later, `is_read` when void did not know it (`unread_count` then changes), and a new address of the same file, since these change on many messages at once. Messages deleted by `retention_days` are not told either: nobody deleted them, void no longer has them, and `void message` says "not found". Calendar events are not part of the watch.

**Reconnecting.** Keep the `seq` of the last line you handled, pings included, and give it to `--since`: everything after it comes first, once and in order, then the rest live. `seq` always grows, but numbers do not follow each other; take it as it is. void keeps the changes of the last 7 days, at most 200,000. When yours is not kept, or when the database was cleared or replaced by a backup, a `reset` comes instead, and the watch goes on from there. To start without a gap, start the watch first, then load the inbox.

| Option | |
|--------|---|
| `--since <seq>` | Start after this change instead of now |
| `--type <types>` | Only these types (repeat or comma-separate). `reset` and `ping` always come |
| `--connector`, `--connection`, `--conversation <id>` | Only these |
| `--full` | Add `message` (as in `void message`), `conversation` or `status`. It is the state *now*, not at the time of the change; `null` when it is gone |

The watch only reads, and holds no lock. It ends when its reader closes the pipe. On Windows, stop it before `void sync clear`, which cannot delete a database that is open. With a [remote store](remote-store.md) it follows the store of the server. It is not available to [hooks](hooks.md#permissions) nor through [MCP](mcp.md).

## Acting

| Command | Description |
|---------|-------------|
| `void send --via <connector> --to <recipient> --message <text>` | Send a new message. `<recipient>` is what the service knows: a phone number, an email address, a Slack channel or user ID, a Telegram `@username`. `"#name"` is the conversation in void with exactly that name (an error when several have it); a name without `#` is not looked up, and Telegram would take it for a public username. Use `--conversation <id>` instead of `--to` to target an existing void conversation (e.g. WhatsApp notes-to-self / "Message yourself"). `--connection <id>` to pick an account, `--subject` (email), `--cc` / `--bcc` (Gmail only, comma-separated), `--file <path>` to attach (repeat for several, `-` for stdin: see [Files](#files)), `--at <time>` to send it later and `--unless-reply` to drop it if they write first (see [Scheduled messages](#scheduled-messages)), `--signature` / `--signature-from <email>` to append a Gmail send-as signature (Gmail only; not idempotent) |
| `void send --via ntfy --message <text>` | Send a push notification. `--to <topic>` (default: the topic of the connection), `--subject` (title), `--priority min\|low\|default\|high\|urgent`, `--click <url>`, `--tags <list>`, `--at <time>` (up to 3 days ahead). See [ntfy](connectors.md#ntfy) |
| `void reply <id> --message <text>` | Reply to a message. `--in-thread` for a threaded reply (Slack) or a quote (WhatsApp, LinkedIn), `--file` to attach (repeat for several, `-` for stdin: see [Files](#files)), `--at` and `--unless-reply` to send it later (see [Scheduled messages](#scheduled-messages)), `--cc` / `--bcc` / `--signature` / `--signature-from <email>` (Gmail only) |
| `void react <id> --emoji <emoji>` | Add your emoji reaction to a Slack, WhatsApp, Telegram or LinkedIn message; `--remove` takes it back. See [Reactions](#reactions). On another service it is an error |
| `void edit <id> --message <text>` | Change the text of a message you sent on Slack, WhatsApp or Telegram. See [Editing and deleting](#editing-and-deleting-your-messages) |
| `void delete <id>` | Delete, for everyone, a message you sent on Slack, WhatsApp or Telegram. `--for-me`: only for you, on Telegram |
| `void scheduled list` | Messages to send later, and those that did not leave. `edit`, `cancel` and `send` act on one. See [Scheduled messages](#scheduled-messages) |
| `void forward <id> --to <recipient>` | Forward a message. `--comment <text>` to add a note (not on Telegram, whose forwards carry no text), `--cc` / `--bcc` / `--signature` / `--signature-from <email>` (Gmail only; signature sits between comment and quote) |
| `void download <id> --out <path>` | Save a message's media or attachments, whatever its connector (Slack files, Gmail attachments, WhatsApp / Telegram / LinkedIn media, iMessage attachments). `--index <N>` picks one file of a message with several (without it they are all saved into the `--out` directory as `<N>_<name>`); `--out -` streams a single file to stdout. `--convert jpeg` converts HEIC pictures and leaves other files unchanged (iMessage only). Uses the message's own connection unless `--connection` is given |
| `void avatar <reference> --out <path>` | Save a profile picture kept in the store (`--out -` for stdout). `sender_avatar_url` of a message and `metadata.avatar_url` of a conversation hold either an `https://` link, to open directly, or a `void-avatar:...` reference for this command (iMessage, Telegram) |
| `void read <ids...>` | Mark conversations as read, here and in the official app. On WhatsApp **the sender sees a blue tick**. See [Read and unread](#read-and-unread) |
| `void unread <ids...>` | Mark as unread again: Slack, Gmail and Telegram |
| `void archive <ids...>` | Archive one or more messages (mark as processed). Archiving an id dismisses its whole context group — Slack thread, Slack 1-hour channel group, Gmail thread — and reports `archived_count`. `--before <date>` and `--connector <type>` for bulk archiving |
| `void unarchive <ids...>` | Put archived messages back in the inbox, undoing `archive` (Gmail: the `INBOX` label is put back; LinkedIn without Unipile: the conversation leaves the archived list). An id brings back the messages of its group that were archived by the same command, and reports `unarchived_count`; those archived earlier stay archived. A Gmail thread comes back whole, as in Gmail. Messages archived by an earlier version of void come back with all of their group archived then. Ends the snooze of a snoozed message. A message that is not archived is not an error (`unarchived_count` is 0) |
| `void snooze <ids...> --until <time>` | Hide messages from the inbox until `<time>`, then bring them back. Takes the same context group as `archive` (Gmail: the `INBOX` label is removed, and put back on wake-up so the thread is in the Gmail inbox on every device). `--until` takes any [date/time format](#dates-and-times) (`HH:MM` already past is an error). Days without a time wake up at 08:00. A new message of someone else in the group before then brings it back early. Wake-ups are run by the sync daemon (the remote one in remote store mode); while it does not sync the connection of a message, its wake-up waits. `void snooze list` prints active snoozes, soonest first |
| `void unsnooze <ids...>` | Put snoozed messages back in the inbox now |
| `void mute <targets...>` | Mute conversations/channels (hidden from inbox). A target is a conversation id, an exact name (case-insensitive), or part of a name that matches one conversation only; `--all-matches` mutes every match of an ambiguous name. Nothing is changed when a target matches nothing. `--connection`/`--connector` to scope |
| `void unmute <targets...>` | Unmute conversations (same target rules and flags as `mute`) |
| `void mute list` | Show muted conversations. `--connection`/`--connector` to scope |

The options marked "Gmail only", and `--subject` where a message has none, are an error on another service: nothing is sent.

`void archive`, `unarchive`, `snooze`, `unsnooze`, `read` and `unread` say for each id whether the service was updated too: `remote_synced`, with `remote_error` when it was not and will not be. On LinkedIn, a change that cannot be made now has `remote_pending: true` instead, with `remote_retry_at` when it is known and a `note`: it is not an error, `void sync` makes it later. See [LinkedIn changes that wait](connectors.md#linkedin-changes-that-wait).

`void mute --unmute`, `void mute --list` and `void snooze --list` still work (hidden former spellings).

### Notifying people

`send`, `reply` and `slack schedule` notify nobody by their text alone. Say who to notify:

```bash
void send --via slack --to "#ops" --message "@{U012AB3CD} the build is red" --mention U012AB3CD
void send --via whatsapp --to <group> --message "Are you there?" --mention +33612345678
void reply <id> --message "Done" --mention @alice                       # Telegram
void send --via slack --to "#ops" --message "@{here} we are back" --mention-everyone here
```

- `--mention <id>` can be repeated: a user (`U…`) or user group (`S…`) ID on Slack, a phone number or JID on WhatsApp, an `@username` or numeric ID on Telegram. [`void members`](#members) lists the IDs. Other services refuse it.
- `@{<id>}` is the place of the mention in the text. Without it, the mention goes first.
- `--mention-everyone channel|here|everyone` is Slack only. Its place is `@{channel}`, `@{here}` or `@{everyone}`.
- On WhatsApp, a document or an audio file cannot carry a mention: send the text on its own. A photo or a video can.

**What you type stays text.** Slack and Telegram also read mentions in the text itself: `<@U012AB3CD>`, `<!channel>` or `<!subteam^S045EF>` in a Slack message, `@username` in a Telegram one, notify people. Text can come from an agent, or be copied from someone else, so void sends such a part as plain text, and says so in `warnings` and on stderr. To notify, use the flags. Slack links such as `<https://example.com|text>` and `<#C012AB3CD>` still work. On Telegram, an invisible character after the `@` does it, so `@channel_name` is no longer a link either.

An edit adds no mention. Those that the message already has can stay in the new text on Slack, and as an `@username` on Telegram; the others become plain text. The comment of a forward mentions nobody.

For agents of hooks and MCP clients, each person mentioned is checked against `allowed_recipients` like a recipient, and hooks need [a permission of their own](hooks.md#mentioning-people) for `--mention-everyone`.

### Files

`--file` attaches a file to `void send` and `void reply`. Repeat it for several files.

```bash
void reply <id> --message "Here they are" --file a.pdf --file b.pdf
cat photo.jpg | void reply <id> --message "Here it is" --file - --file-name photo.jpg
```

**From stdin.** `--file -` reads the file from stdin. `--file-name` is required and is a plain name, without any folder. `--file-type image/jpeg` gives the MIME type; the default comes from the name. Slack, iMessage and LinkedIn with Unipile find the type themselves and do not use it. Stdin holds one file per command: for several, run one command per file, or use paths for the others. A stdin that is empty or too large is an error, and nothing is sent. Agents of hooks and MCP clients cannot use `--file -`.

void copies stdin to `<store>/outgoing/`, which only you can read, and removes the copy when the command ends, also after an error or Ctrl-C. If void is killed, the next `void` command removes it.

| Service | Files in one message | Largest file |
|---------|----------------------|--------------|
| Slack | 10 | 1 GB |
| Gmail | all | 25 MB for all the files |
| WhatsApp | 1 | 2 GB |
| Telegram | 1 | 2000 MB; an image over 10 MB is sent as a document |
| LinkedIn | 1 | 20 MB; no file in a reply to a comment |
| iMessage | 1 | not checked: the limit is not documented |

WhatsApp shows no text with a document or an audio file: send the text in its own message.

When the files need several messages, the text goes with the first. `id` is the id of the first message, `ids` has them all, and `messages` has one entry per message: `files`, `id` (`null` when not sent), `status` (`sent`, `failed` or `not_sent`) and `error`. The first failure stops the rest. If messages were sent before it, `status` is `partial`, the top-level `error` says why, and the exit code is not 0. void sends nothing twice: run the command again with only the files that are missing.

### Scheduled messages

```bash
void send --via whatsapp --to <chat> --message "Happy birthday" --at "tomorrow 8:00"
void reply <id> --message "Any news?" --at "fri 10:00" --unless-reply
void scheduled list                              # --all: also those sent or cancelled in the last 30 days
void scheduled edit <id> --message "…" --at "11:00"   # one or both
void scheduled cancel <id>
void scheduled send <id>                         # now
```

`--at` works on Slack, Gmail, WhatsApp, Telegram, LinkedIn and iMessage, with files, copies and mentions. [ntfy](connectors.md#ntfy) also has it, but keeps the message itself: it is not in this list and cannot be changed. The time is local to the machine where you type the command, also with a remote store, and stays the same moment if the clock changes for summer time.

**Who sends it.** `held_by` says it:

| Service | `service` | `void` |
|---------|-----------|--------|
| Slack | text, up to 120 days ahead | with files or `--unless-reply`, or later than that |
| Telegram | text, from 1 minute to 364 days ahead | with files, `--unless-reply` or a mention by numeric ID, or outside these times |
| Gmail, WhatsApp, LinkedIn, iMessage | never | always |

A message that void holds leaves **only while `void sync` runs**, on this machine or on the server of a remote store. The command warns when it does not run. void keeps its own copy of the files (2 GB per message), so you may change or delete yours.

**Never twice.** void notes that it is sending before it sends. When it cannot tell whether a message left (the connection dropped, or void was killed at that moment), its status is `unknown` and void does not try again: look in the conversation, then schedule it again or take it off the list with `cancel`. Only a message that surely did not leave is tried again, for as long as it may be late.

**Late messages.** A message may leave up to one hour late, for example after a restart or when the laptop was asleep ([`scheduled_max_late_minutes`](configuration.md#sync)). After that it is `missed`, and does not leave. The same hour applies to a connection that is down and to the [limits of LinkedIn](connectors.md#linkedin-changes-that-wait).

**What went wrong** is in `error`, in `void scheduled list`, in `void sync status` and in `void doctor`, and `void inbox` warns about it on stderr. A `missed` or `failed` message can still be sent: `void scheduled edit <id> --at <time>` or `void scheduled send <id>`. void keeps its files for 7 days, and the message for 90 days.

| `status` | Meaning |
|----------|---------|
| `waiting` | Not sent yet. `retry_at` and `error` when a first try did not leave |
| `sending` | Being sent, or changed on the service |
| `sent` | void sent it; `message_ids` |
| `handed_over` | Its time has passed on Slack or Telegram, which has sent it: void does not check |
| `cancelled` | By you, on the service, or by `--unless-reply` (`error` says which) |
| `missed`, `failed` | It did not leave: too late, or refused by the service |
| `unknown` | It may have left |

`void scheduled list` also has, for each message, `id`, `connector`, `connection_id`, `conversation_id`, `to`, `body`, `files`, `send_at`, `reply_to`, `unless_reply` and, when there are any, `mentions`, `subject`, `cc` and `bcc`.

**`--unless-reply`** cancels the message when someone else writes in the conversation after you scheduled it: anybody in a group, a channel or an email thread. It needs a conversation that void knows. void checks just before it sends, and after a restart it first waits until it has read what came in. It only knows what it has synced: a LinkedIn reply is seen at the next poll (30 minutes by default). A message whose author void does not know (`is_from_me: null`) does not count as a reply. `void scheduled send` does not check it.

**Changing one.** `edit` and `cancel` fail, and say why, once the message is being sent. Slack cannot change a scheduled message, so void deletes it and schedules it again; if Slack refuses the second step, the message is `failed`, its text is kept, and the command says so. Slack also refuses to delete a message in its last minute. A new text notifies the people of the first `--mention`, and nobody else, whatever is typed in it.

**Messages scheduled elsewhere.** Slack gives the messages scheduled with the token of void, also by another program: they are in the list and can be cancelled, not edited, since Slack does not say whether they are in a thread. Slack does not give those written in the Slack app. For Telegram, the list has only the messages scheduled with void; if you change or delete one in the Telegram app, the list follows.

For agents of hooks, scheduling, `edit` and `send` are checked as a send, and `cancel` needs [to be allowed by name](hooks.md#scheduled-messages).

## Calendar

`void calendar list` lists events from the synced calendar (`void calendar` alone lists today's). Flags: `-d`/`--day <date>` (`YYYY-MM-DD`, `today`, `tomorrow`, `yesterday`), `--from <date>`, `--to <date>` (both days included; `--from` alone lists that day, `--to` alone starts today), `--week` (Monday to Sunday), `--connection`, `-n`/`--limit` (default 200), `--page`, and `--refresh` (ask Google Calendar for changes first, one request per calendar, instead of showing what the last background sync stored; on failure a warning is printed and the stored events are shown; in remote store mode the server refreshes). The output carries `pagination` (`total_elements`, `has_more`), so a range with more events than the limit is reported instead of cut silently. The former spellings `void calendar --day …` / `--from` / `--to` and `void calendar week` still work.

Times use the [common date/time formats](#dates-and-times): `2026-03-31T17:00:00`, `2026-03-31 17:00`, `tomorrow 14:00`, or `2026-03-31` (midnight local). Timezone offsets are accepted; without one, local time is assumed.

| Command | Description |
|---------|-------------|
| `void calendar list` | Today's events (`--day`, `--from`/`--to`, `--week`, `--connection`, `--refresh`) |
| `void calendar create --title <t> --start <time>` | Create an event. `--end` (default: start + 30 min), `--description`, `--attendees`, `--meet` (attach a Google Meet link), `--visibility <default\|public\|private\|confidential>`, `--transparency <opaque\|transparent>` (busy / free). Omitted flags are not sent, so the calendar defaults apply |
| `void calendar search <query>` | Search events. `--from`, `--to` |
| `void calendar respond <id> --status <accepted\|declined\|tentative>` | Respond to an invite. `--comment`, `--email` |
| `void calendar update <id>` | Update an event: `--title`, `--description`, `--start`, `--end`, `--visibility`, `--transparency` |
| `void calendar delete <id>` | Delete an event |
| `void calendar availability --attendees <email>... --from <t> --to <t>` | Check attendee availability (FreeBusy) |
| `void calendar calendars` | List available calendars |

## Gmail

All Gmail subcommands accept `--connection <id>` to target a specific account.

Outgoing Gmail compose (`send`, `reply`, `forward`, and draft create/update) accepts `--cc` / `--bcc` (comma-separated) and `--signature` to append the account HTML signature from Gmail send-as settings, and `--signature-from <email>` to pick a specific send-as alias. Pass a body/comment without an existing signature (append is not idempotent). First interactive `--signature` use may open a browser to grant `gmail.settings.basic` (not requested during normal setup). Non-interactive / MCP callers need that grant first — run one interactive command with `--signature` in a terminal; `void setup` re-auth alone does not request this scope.

| Command | Description |
|---------|-------------|
| `void gmail search <query>` | Search with Gmail query syntax (`from:`, `newer_than:7d`, …). `-n`/`--limit <N>` (`--max` still works). Reads the local INBOX store when a usable body is already synced; `--live` forces the Gmail API. `date` / `timestamp` are RFC 3339 UTC (from Gmail `internalDate`) |
| `void gmail thread <id>` | View a full email thread. Serves the local INBOX mirror when it holds every message of the thread (checked with one cheap Gmail call, which also supplies the real labels) and each has a usable stored body; otherwise, or with `--live`, fetches from Gmail. `--html` adds the HTML of each message, see [HTML of a thread](#html-of-a-thread) |
| `void gmail url <id>` | Generate the Gmail web URL for a thread |
| `void gmail labels` | List labels |
| `void gmail label <id> --add <labels> --remove <labels>` | Modify labels on a thread |
| `void gmail batch-modify <ids...> --add <labels> --remove <labels>` | Batch-modify labels on multiple messages |
| `void gmail unsubscribe <id>` | Leave the mailing list that sent a message. `--archive-all`, `--dry-run`, see [Unsubscribing](#unsubscribing) |
| `void gmail draft list` | List drafts (`void gmail drafts` still works). `-n`/`--limit <N>`, `--query <q>` (Gmail search syntax), `--ids-only` (draft / message / thread ids from one list call, no per-draft fetch) |
| `void gmail draft create --subject <s> --message <text>` | Create a draft (does not send it). `--to`, `--cc`, `--bcc`, `--file` to attach (repeat for several files), `--reply-to <id>` to draft a reply (folds original From/To/Cc into `To` when `--to` is omitted; `--cc` / `--bcc` are additive), `--signature` / `--signature-from <email>` |
| `void gmail draft update <id> --to <t> --subject <s> --message <text>` | Update a draft. Same `--cc` / `--bcc` / `--signature` / `--signature-from` flags as create. Keeps the draft's thread and `In-Reply-To` / `References` (`--reply-to <id>` re-targets it) and its existing attachments; `--file` (repeatable) replaces them |
| `void gmail draft delete <id>` | Delete a draft |
| `void gmail draft send <id>` | Send a draft as it is in Gmail: thread, headers, attachments, formatting. Returns `{id, thread_id, status: "sent"}`; the draft is no longer in the drafts. `--if-unchanged <message-id>` refuses when the draft no longer has this `messageId` (from `gmail draft list`, `create` or `update`; Gmail gives a new one at each change). A draft without recipient is refused. It is not sent again when Gmail's answer is lost: the error then says to check the Sent folder |
| `void send --via gmail --to <email> --message <text>` | Send a new email. `--subject`, `--cc`, `--bcc`, `--file`, `--signature` / `--signature-from <email>` |
| `void reply <id> --message <text>` | Reply to a Gmail message. `--cc`, `--bcc`, `--file`, `--signature` / `--signature-from <email>` |
| `void forward <id> --to <email>` | Forward a Gmail message. `--cc`, `--bcc`, `--comment`, `--signature` / `--signature-from <email>` (signature between comment and quote) |
| `void download <id> --out <path>` | Save the attachments (`--index <N>` for one) |

### Unsubscribing

`void gmail unsubscribe <id>` reads the message in Gmail and follows its `List-Unsubscribe` header:

1. `method: "one_click"` — the header accepts the one-click request (RFC 8058): void makes it.
2. `method: "mailto"` — otherwise, if there is an email address: void sends it an email, from the address of the account that received the message. `email` shows `from`, `to`, `subject` and `body`, `sent_id` is the message sent.
3. `method: "manual"` — otherwise, void does nothing. `url` and `mailto` are what the header holds, `reason` says why.

```json
{
  "data": {
    "message_id": "me@example.com-19c9ae5982d4b217",
    "status": "requested",
    "method": "one_click",
    "url": "https://news.example.com/u?id=42",
    "mailto": null,
    "reason": null,
    "sender": "news@example.com",
    "list_id": "news.example.com",
    "signed_by": "example.com"
  },
  "error": null
}
```

`status` is `requested` (the server accepted the request, or the email was sent: the sender may take a few days), `manual`, `failed` (with an `error`, and exit code 1) or `dry_run`. After a failure void does not try the next method.

Options:

- `--dry-run` shows the method and contacts only Gmail. With `--archive-all`, `would_archive` lists messages.
- `--archive-all` then archives the messages of the list that are in the inbox, as `void archive` does (whole threads). They are those with the same `List-Id`, or the same sender when the message has none (`archive_matched_by`); `archived` has the result of each. Nothing is archived when the status is `manual` or `failed`. A message synced before void stored `list_id` is found only if it has the same sender.
- `--connection <id>` for a message that is not in the store.

The header is written by the sender, so void is careful:

- Gmail must have verified a DKIM signature that covers `List-Unsubscribe` (and `List-Unsubscribe-Post` for one-click). Only the result added by Gmail itself counts. Otherwise the status is `manual`. This says who wrote the link (`signed_by`), not that they are honest.
- A message marked as spam is an error: unsubscribing would confirm that the address is read.
- The request goes to an HTTPS host name, on port 443, whose addresses are all public. A private, loopback, link-local or other special address is refused, and the connection goes to the address that was checked. Redirects are not followed: RFC 8058 forbids them. The request has no cookie, proxy or user agent, lasts 15 seconds at most, and the body of the answer is not read. On a network that needs a proxy, or one that only has IPv6 with NAT64, it does not work.
- The email goes to one address. Only the subject (250 characters) and the body (1,000) come from the link; a copy to someone else is left out.

Messages also have what the header offers in `metadata.unsubscribe`: `{"one_click": true, "url": "https://…", "mailto": null}`, not checked, and the list in `metadata.list_id`. Both are absent without the headers, and for messages synced by an older version (`void gmail unsubscribe` works for them too).

Agents: see [hooks](hooks.md#unsubscribing) and [MCP](mcp.md#full-cli-parity-the-run-tool). In remote store mode the server makes the request: update it too.

### HTML of a thread

`void gmail thread <id> --html` is for clients that show an email as its sender designed it. The thread is always read live from Gmail (the local store keeps no HTML), and each message has more fields:

```json
{
  "id": "19c9ae5982d4b217",
  "body": "Your invoice is ready",
  "html": "<p>Your invoice is ready</p><img src=\"cid:logo@shop\">",
  "attachments": [
    { "filename": "logo.png", "mime_type": "image/png", "size": 5120, "attachment_id": "ANGjdJ8...", "content_id": "logo@shop", "inline": true }
  ]
}
```

- `html` — the `text/html` part of the message, converted to UTF-8 from the charset of the part. A `<meta charset>` inside it may still name the old charset. `null` when the message has no HTML part; an attached `.html` file is not one.
- `html_error` — only when the message has an HTML part that could not be read: `html` is then `null` and this field says why. The other messages are not affected.
- `content_id` — the name used by the `cid:` links of the HTML (which may be percent-encoded there), `null` when the part has none. Get the file with `void gmail attachment <message id> <attachment_id> --out <path>`.
- `inline` — whether the part is meant to be shown in the body. Embedded images without a file name are listed too, with an empty `filename`.

**The HTML is untrusted.** It is what the sender wrote, not cleaned: it can hold scripts, forms and misleading links. The client must isolate it, for example in an `<iframe sandbox>` without `allow-scripts`, and with a strict Content-Security-Policy. Remote images tell the sender that the email was opened, so the client must also decide whether to load them.

In remote store mode the server reads the thread: update it too (`void remote update`), older versions do not know `--html`.

## Reactions

```bash
void react <id> --emoji 👍
void react <id> --emoji thumbsup             # the same, by its short name
void react <id> --emoji party_parrot         # a custom emoji, Slack only
void react <id> --remove                     # WhatsApp and Telegram
void react <id> --remove --emoji thumbsup    # Slack and LinkedIn
```

`--emoji` is a character or a [Slack short name](https://github.com/iamcal/emoji-data), with or without colons. A skin tone is kept (`👍🏽`, or `thumbsup::skin-tone-4`), except on Telegram, which refuses it.

- **Slack** — you can have several reactions on one message, so `--remove` needs `--emoji`. Adding a reaction you already have, or removing one you do not have, is not an error.
- **WhatsApp** — a new reaction replaces the previous one. `--remove` ignores `--emoji`.
- **Telegram** — as WhatsApp. Telegram only accepts the emojis of its own list, and fewer in some chats.
- **LinkedIn** — you can have several reactions on one message, so `--remove` needs `--emoji`. The result has `remote_synced`. When LinkedIn cannot take the reaction now, it also has `remote_pending: true`, `remote_retry_at` when the time is known, and `note`: the exit code is 0 and `void sync` makes it later. See [Changes that wait](connectors.md#linkedin-changes-that-wait).

Your reaction shows in `void messages` right away. `metadata.reactions` of a message lists them:

| Service | Entry |
|---------|-------|
| Slack | `{"name": "eyes", "count": 2, "users": ["U…"], "is_from_me": true}`, one per emoji |
| Telegram | `{"emoji": "👍", "count": 2, "users": ["…"], "is_from_me": true}`, one per emoji. `users` has the last people only, when Telegram names them. A custom emoji has `custom_emoji_id` instead of `emoji` |
| LinkedIn | `{"emoji": "👍", "count": 2, "is_from_me": true}`, one per emoji. Who reacted is not known |
| WhatsApp, iMessage | `{"emoji": "👍", "sender": "…", "is_from_me": false}`, one per person (`sender_name` on WhatsApp) |

An entry without `is_from_me` is one void does not know about: stored by an earlier version, or a reaction with too many people for the service to name them all.

## Editing and deleting your messages

```bash
void edit <id> --message "The meeting is at 3 pm"
void delete <id>              # for everyone
void delete <id> --for-me     # only for you, Telegram only
```

`<id>` is a void message ID, or a Slack permalink. Only messages void knows as yours can be changed: void has no moderation, even if you are an admin. When it does not know who wrote a message (one stored by an old version), it refuses.

| Service | Edit | Delete for everyone | `--for-me` |
|---------|------|---------------------|------------|
| Slack | as long as your workspace allows it | as your workspace allows it | no |
| WhatsApp | text messages, for 15 minutes after sending | for 2 days and 12 hours after sending | no |
| Telegram | for 48 hours in most chats | yes, unless the chat forbids it | in private chats and small groups. Channels and large groups have no such thing |

On any other service it is an error. A sent email cannot be changed or taken back, and Messages (iMessage) gives other apps no way to do it. On LinkedIn, use its website or app.

- `--message` replaces the whole text. On Slack and Telegram, the files of the message stay. Formatting that is not in the new text is lost.
- WhatsApp works in direct chats and groups only. A change is made through the connection of the sync daemon when it runs, like a send.
- When it is too late, or when the service refuses, the command fails and says why, and the stored message stays as it was.
- After a success, `void messages` shows the change right away, as described [below](#edited-and-deleted-messages). `--for-me` also leaves a deleted message in void.

An agent started by a hook may edit where it may send, and needs [`allow_delete`](hooks.md#deleting-sent-messages) to delete.

## Edited and deleted messages

When a message changes on its service, void changes its copy. Every message has two fields for it, RFC 3339 times or `null`:

- `edited_at` — the author changed the text. `body` is the new one; the former one is not kept.
- `deleted_at` — the message was deleted. The message stays, so that a conversation keeps its shape, but nothing is left of what it said: `body` and `media_type` are `null`, and the file details, the downloaded files, the reactions and the saved mark are gone. When the service does not say when it was deleted, it is the time void learned of it.

A deleted message is archived, and is neither in `void inbox` nor in `void search`. If it was the last one of its thread, the inbox shows the one before it, or nothing when there is nothing else to handle. It can still be in the `context` of another message and in `void messages`. It cannot be reacted to nor forwarded, and `retention_days` deletes it like any other.

An edit does not bring an archived message back to the inbox, and neither an edit nor a deletion runs a hook. If one arrives before its message, void keeps it for up to 14 days and applies it when the message arrives.

| Service | |
|---------|---|
| WhatsApp | Edits and "delete for everyone", by the author; deletions by the admins of a group too. "Delete for me" is not followed |
| Slack | Live, and at the next start or reconnection for what was changed or deleted in the last days while void was not connected: up to two days before the last message void had read, less in a busy conversation. The edit of a reply is only seen then when its thread has something new |
| Telegram | Live |
| iMessage | Edits and unsent messages |
| LinkedIn | With Unipile, deleted messages, when the chat is read again |

## Read and unread

```bash
void read <message-id>        # read up to this message, included
void read <conversation-id>   # read up to the newest one
void unread <message-id>      # unread from this message on
void inbox --unread           # what you have not read
void inbox --unread --mentions-me   # both filters apply
void conversations --unread
```

`void read` clears the badge in the official app, and what you read there is read in void too. Nothing else marks as read: no listing, archive, reply or sync.

Each id gives a row:

```json
{
  "target": "work-C0123ABC",
  "conversation_id": "work-C0123ABC",
  "message_id": "work-C0123ABC-1700000000.000100",
  "is_read": true,
  "unread_count": 0,
  "remote_synced": true
}
```

- `remote_error` — the service was not told, and void changed nothing. The exit code is not 0.
- `remote_pending` — LinkedIn takes it later, as for an archive. It is already read in void.
- `warning` — it was done, with something you have to know (WhatsApp).
- `note` — why nothing was marked, or why it waits.

Messages have `is_read`, and conversations `unread_count`. Both are **`null` when void does not know**: show that as unknown, not as read. `--unread` leaves out what is unknown. Your own messages are read. `is_read` is what *you* read; whether others read yours is [another field](#delivery-and-read-status).

| Service | `void read` | `void unread` | What you read elsewhere shows |
|---------|-------------|---------------|-------------------------------|
| Slack | yes, [with more scopes](connectors.md#read-state) | yes | in about 2 minutes |
| Gmail | yes, the messages of the thread up to this one | yes | at the next poll |
| Telegram | yes | yes, the whole chat, as "Mark as unread" does | at once |
| WhatsApp | yes, **with a blue tick**, see below | no | at once |
| LinkedIn | yes, the whole conversation | no | at the next poll |
| iMessage | no: Messages gives other apps no way to | no | at the next poll |
| GitHub, feeds, post comments, invitations | no | no | — |

- **WhatsApp** — the sender sees the blue tick when read receipts are on in your WhatsApp settings (**Privacy**). When they are off, only your own devices are told. When void cannot read the setting, it does the same and adds a `warning`: it never sends a blue tick by surprise. void follows the setting in groups too, where the official apps always tell the author.
- **Slack** — replies in threads have a state of their own that Slack does not give: `is_read` is `null`, they are not in `unread_count`, and `void read` refuses them.
- **LinkedIn** — with the id of an older message, nothing is marked when a newer one is unread: LinkedIn would mark that one too. The row has a `note`; give the id of the conversation instead.
- After an update from void 1.6 or earlier, Slack, WhatsApp, Telegram and iMessage conversations start at `null`. They get a count as void hears about them: at the next sync for iMessage, and for the active ones of Slack.

For a hook, [name `read` or `unread` in its permissions](hooks.md#marking-as-read).

## Delivery and read status

A message you sent has a `delivery` field on WhatsApp, Telegram, iMessage and LinkedIn (through Unipile):

```json
"delivery": {
  "status": "read",
  "at": "2026-12-23T10:12:00Z",
  "read_by": [{"id": "33611111111@s.whatsapp.net", "name": "Bob", "at": "2026-12-23T10:12:00Z"}]
}
```

- `status` — `sent` (the service has it), `delivered` (it reached a device of the other person), `read`, or `failed`. In a group, `delivered` and `read` mean at least one person.
- `at` — when it reached that status, `null` when void does not know.
- `read_by` — in groups, who read it, when the service says. The first 100 people only. Absent in direct chats.

**`delivered` does not mean "not read".** Someone who turned read receipts off never shows as having read, and `delivered` stays.

The field is absent when there is nothing to say: messages of others, deleted messages, services without this information (Slack, Gmail, feeds, LinkedIn without Unipile), and messages void knows no status for, such as those stored by a version without this field. Show nothing then, not "sent".

The status only moves forward: a late receipt does not turn `read` into `delivered`. `failed` can become `delivered`, or `sent` on iMessage when the message is sent again. A change runs no hook, and void sends no receipt because of it.

| Service | |
|---------|---|
| WhatsApp | Live, from the receipts of the other people. `at` is when void received the receipt: after `void sync` was stopped, that is later than the reading. When a direct chat is read, the messages before count as read. In a group, one receipt for several messages is only seen for one of them. `failed` only comes from the phone's history |
| Telegram | Live: `sent`, then `read`, never `delivered`. Telegram does not say who read in a group: no `read_by`. Posts in a channel have no status |
| iMessage | From the Messages database, for its latest 5,000 messages. A text message (SMS) usually stays `sent`. No `read_by` |
| LinkedIn | With Unipile, when the chat is read again, which mostly happens when there is a new message in it. In `read_by`, `id` is Unipile's attendee id and `name` is `null` |

## Slack

All Slack subcommands accept `--connection <id>`.

| Command | Description |
|---------|-------------|
| `void slack react <id> --emoji <name>` | Former spelling of [`void react`](#reactions), which can also remove a reaction |
| `void slack edit <id> --message <text>` | Former spelling of [`void edit`](#editing-and-deleting-your-messages), Slack only. `--connection` picks the workspace |
| `void slack schedule --to <channel> --message <m> --at <time>` | Schedule a message. `--at` takes any [date/time format](#dates-and-times) (a day alone means 09:00). `--thread <ts>` for threaded. See [Scheduled messages](#scheduled-messages) |
| `void slack open --to <user>...` | Open a DM or group DM with one or more users |
| `void slack saved` | Messages saved for later (Later view). Synced during background sync; requires `search:read` user scope. Items outside the sync window are fetched on demand. `--connection`, `-n`, `--page` |
| `void slack emoji` | The workspace's own emoji. `--search <text>`, `--connection`, `--standard`. See below |

`void slack emoji` prints every emoji, without pages, as `{"connection_id", "name", "url", "character", "alias_for"}`:

- `name` is the `name` in `metadata.reactions`, and what `void react --emoji` takes.
- `url` is the image. It is a plain link that needs no token.
- `alias_for` is the emoji at the end of the chain when this one is an alias, `null` otherwise. `url` is then the image of that emoji. An alias of a standard emoji has no image: `character` gives it (`👍`).
- `url` and `character` are both `null` for an alias of an emoji that no longer exists, or of itself.

The list comes from the store, never from Slack: see [Custom emoji](connectors.md#custom-emoji) for the scope it needs and when it is read. When it is not there, the command fails and says why.

`--standard` lists the standard emoji instead, in the same form, under every name Slack gives them (`thumbsup` has `alias_for` `+1`). A skin tone is not a separate entry: Slack adds `::skin-tone-2` to `::skin-tone-6` to the name, for the characters U+1F3FB to U+1F3FF, which go after the first character of the emoji.

## WhatsApp, Telegram, LinkedIn

| Command | Description |
|---------|-------------|
| `void linkedin invitations list` | Invitations to connect that wait for an answer, as of the last sync: name, headline, profile, note, date. `--connection` |
| `void linkedin invitations accept <id>` | Accept one, by its `id` or `invitation_id` in the list, or by its message in `void inbox`. `--connection` |
| `void linkedin invitations ignore <id>` | Ignore one, on LinkedIn too. It cannot be undone. `void archive` only takes it out of the inbox |

Both answers have `remote_synced`, and `remote_pending`, `remote_retry_at` and `note` when LinkedIn gets the answer later: see [LinkedIn changes that wait](connectors.md#linkedin-changes-that-wait).

Media and attachments are saved with `void download <id> --out <path>` and messages forwarded with `void forward <id> --to <recipient>`, for every connector.

The former connector-specific spellings still work as hidden aliases: `void gmail forward`, `void slack forward`, `void telegram forward` (same as `void forward`; `--connection` may only name the message's own connection), and `void slack download [--file-index N]`, `void whatsapp download`, `void telegram download`, `void linkedin download` (same as `void download`), `void gmail attachment <id> <attachment-id> --out <path>`.

## Connection settings

Change a connection's settings without editing `config.toml` (comments and layout are kept). `<connection>` is a connection id, or a connector name when you have a single connection of that type (`hn`, `googlenews`, `reddit`, ...). See [Connector setup](connectors.md).

| Command | Description |
|---------|-------------|
| `void config get <connection> [key]` | Show the settings (credentials redacted), or one of them |
| `void config set <connection> <key> <value>...` | Set a value, or replace a list |
| `void config add <connection> <key> <value>...` | Add to a list (several arguments and/or comma-separated; case-insensitive duplicates skipped) |
| `void config remove <connection> <key> <value>...` | Remove from a list (case-insensitive) |
| `void config clear <connection> <key>` | Empty a list, or reset a value to its default |

| Connector | Settings |
|-----------|----------|
| `hackernews` | `keywords` (list), `min_score` (default 0: every story; `void setup` suggests 100) |
| `googlenews` | `keywords` (list), `when` (`24h`, `7d`, ...: a number and `h`/`d`/`m`/`y`; empty = no limit), `language`, `country` |
| `reddit` | `subreddits` (list, at least one), `keywords` (list), `min_score` |
| `github` | `username`, `reasons` (list; `clear` restores the default) |
| `circleback` | `backfill_days` |
| `withings` | `streams` (list), `backfill_days` |
| `ntfy` | `default_priority` |
| `gmail` | `push` (`imap_idle` or `off`; needs the permission granted by `void setup`, see [Gmail push](connectors.md#instant-new-mail-imap-idle-push-opt-in)), `push_poll_interval_secs` (default 300, at least 1) |
| `calendar` | `calendar_ids` (list), `push_listen` then `push_url` (opt-in push, see [Calendar push notifications](deployment.md#calendar-push-notifications-optional); `push_url` needs `push_listen`, so set `push_listen` first and clear `push_url` first) |

`push`, `push_url` and `push_listen` can only be changed from a terminal: an agent (MCP server, hook) is refused.

Examples: `void config add hn keywords rust llm`, `void config set reddit min_score 50`, `void config clear googlenews when`.

The former per-connector commands still work as hidden aliases, now with `--connection <id>` for a second connection of the same type: `void hn config|keywords list|add|remove|set|clear|min-score`, `void gn config|keywords …|when|language|country`, `void reddit` (`rd`) `config|subreddits …|keywords …|min-score`.

## Reddit

Reply to synced Reddit comments (requires OAuth commenting enabled during setup):

| Command | Description |
|---------|-------------|
| `void reply <message-id> --message "..."` | Reply to a post or comment in a Reddit thread |
| `void send --via reddit --to <post-id> --message "..."` | Post a top-level comment on a Reddit post |


## Hooks

LLM automations triggered by new messages or cron schedules. See the full [Hooks guide](hooks.md).

| Command | Description |
|---------|-------------|
| `void hook list` | List all hooks |
| `void hook create --name <n> --trigger <new_message\|schedule> --prompt <text>` | Create a hook. `--prompt-file <path>` instead of inline text, `--connector`, `--connection`, `--from`, `--conversation`, `--kind` and `--match` to [filter messages](hooks.md#filtering-messages), `--cron <expr>` for schedules, `--agent <cli>` (default: `claude`; a supported agent name or an absolute path, see [Choosing the agent](hooks.md#choosing-the-agent)), `--max-turns <N>`, `--max-message-age-secs <N>`, `--extra-arg <arg>` (repeatable) passed to the agent, `--runner container --image <image>` (with `--allow-host`, `--pass-env`, `--memory`, `--runtime`) to [run it in a container](hooks.md#running-the-agent-in-a-container), `--active-days`/`--active-start`/`--active-end`/`--active-utc-offset` to restrict when it fires, `--timeout-secs <N>`, `--force` to replace the hook of that name, `--allow-command`, `--allow-connection`, `--allow-send`, `--allow-recipient`, `--allow-invitation-answer` and `--max-actions` to limit [what its agent may do](hooks.md#permissions) |
| `void hook edit <name>` | Change the given fields and keep the others: `--name`, the flags of `create`, `--clear-connector`, `--clear-filters`, `--clear-extra-args`, `--clear-active-window`, `--clear-permissions`. See [Editing a hook](hooks.md#editing-a-hook) |
| `void hook show <name>` | Show a hook's full configuration, and what its agent may do (`effective_permissions`) |
| `void hook enable <name>` / `void hook disable <name>` | Toggle a hook |
| `void hook delete <name>` | Delete a hook |
| `void hook test <name>` | Run a hook now, with real effects. `--message-id <id>` runs a `new_message` hook against a stored message, or says which filter rejected it |
| `void hook log` | Executions, newest first, with their status and the number of actions they took. `-n/--limit`, `--before <log-id>` for the next page, `--hook <name>`, `--full` for prompts and raw outputs, `--id <log-id>` for one execution in full with [every action](hooks.md#what-a-run-did) |
| `void hook push [<name>...]` | Remote store mode only: copy local hook files to the remote host (all when no name is given). The remote daemon picks them up without a restart |

## System

| Command | Description |
|---------|-------------|
| `void setup` | Interactive wizard — add, configure, and rename connections. Move with the arrow keys, answer with Enter, leave a step with Esc |
| `void sync start` | Run sync in the foreground (Ctrl+C to stop); `void sync` alone does the same. `--daemon` to start the background daemon, `--connectors <list>` to sync only some connectors (repeat or comma-separate), `--allow-broken` to start although a connector fails its check: it is checked again, at most every 5 minutes, and synced once it passes |
| `void sync status` | Show daemon status and per-connector sync info. `remote_changes` of a LinkedIn connection counts the changes that [wait](connectors.md#linkedin-changes-that-wait) and lists those given up. `scheduled` counts the messages to send later, with `next_send_at`, and lists in `not_sent` those that did not leave |
| `void sync stop` | Stop the daemon that is running. When launchd or systemd starts another one, says so with its PID and exits 0 |
| `void sync restart` | Stop the running sync and start again (`--daemon`, `--connectors`, `--allow-broken` as for `start`). Under launchd or systemd, the supervisor starts it again |
| `void sync clear` | Delete the database, then start syncing. `--connector <type>` deletes only that connector's data and session files (re-pairing needed for WhatsApp/Telegram). Without `--connector`, refused while void has a message to send later |
| `void doctor` | Check configuration, connectivity and the [permissions](connectors.md#permissions) granted to void. `--non-interactive` for scripts/CI |
| `void update` | Install the latest release after a confirmation, and restart the sync daemon if it runs. `--check` only says whether there is one, `-y`/`--yes` does not ask. An installation made by Homebrew is updated with `brew upgrade void` |

On a terminal, `void setup`, `void doctor` and `void update` use colours, lists and live fields. `--no-tui` gives plain text and line-based questions instead, as does `VOID_NO_TUI=1` for good; so do `--verbose`, `TERM=dumb`, and output that is not a terminal. `NO_COLOR` only removes the colours (and the animation of the logo), and `VOID_THEME=light` or `dark` sets the background when it is not detected.

While the daemon runs, `send`, `reply` and `forward` go through its connection for every connector it syncs (one session per account: Telegram and WhatsApp no longer open a second connection on the same session file). A connection the daemon does not run (filtered out with `--connectors`, or that cannot be built) is used directly, as is ntfy, which has no session. While the daemon starts or restarts its connections, a command that needs the WhatsApp or Telegram session waits for it, 15 seconds at most.

The former flags still work: `void sync --daemon`, `--status`, `--stop`, `--restart`, `--clear`, `--clear-connector <type>`, `--connectors <list>`, `--allow-broken`. Contradictory combinations (`--status --stop`, `--stop --clear`, ...) and unknown connector names are now rejected instead of silently keeping one flag.

## MCP

| Command | Description |
|---------|-------------|
| `void mcp` | Start the stdio MCP server: read and write tools, and `run` for every other command. See [MCP guide](mcp.md) |

## Remote store

Requires `store.mode = "remote"` — see the [Remote store guide](remote-store.md).

| Command | Description |
|---------|-------------|
| `void remote status` | SSH connection, cache age, and remote daemon state |
| `void remote refresh` | Force-refresh cached remote config and database snapshot |
| `void remote update` | Update the `void` of the remote host to the latest release, over SSH |
