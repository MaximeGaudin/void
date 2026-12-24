# Connector setup

Every connector is added through the same flow: run `void setup`, pick the service, follow the prompts. This page covers what each service needs.

Most connectors need nothing but that wizard. Slack, Reddit, GitHub, Circleback and Withings first need credentials registered with the service itself — each section below walks through that registration, field by field, before the wizard.

| Connector | Credentials needed | Sync mechanism |
|-----------|--------------------|----------------|
| [WhatsApp](#whatsapp) | None — QR code | wa-rs WebSocket (push) |
| [iMessage](#imessage-macos) | None — macOS permissions | Messages database, file events |
| [Telegram](#telegram) | None — QR code | grammers MTProto (push) |
| [Slack](#slack) | Slack app tokens | Socket Mode WebSocket (push) |
| [Gmail](#gmail--google-calendar) | Built-in OAuth (or your own) | `history.list` polling |
| [Google Calendar](#gmail--google-calendar) | Built-in OAuth (or your own) | `syncToken` polling |
| [LinkedIn](#linkedin-unipile) | Unipile API key, or [browser session](#without-unipile-beta) (beta) | API polling |
| [Hacker News](#hacker-news) | None — public API | HN API polling |
| [Google News](#google-news) | None — public RSS | Google News RSS polling |
| [Reddit](#reddit) | Reddit app OAuth | Reddit API polling |
| [GitHub](#github) | Personal Access Token | GitHub REST API polling |
| [Circleback](#circleback) | Circleback API key | Circleback API polling |
| [Withings](#withings) | Withings app OAuth | Withings API polling |
| [ntfy](#ntfy) | A topic; access token if the topic is protected | None — send only |

### Who you are

void learns your own ids when `void sync` connects, keeps them in the store (`void me`) and uses them to say which messages are yours ([`is_from_me`](commands.md#your-own-messages)):

| Connector | Your ids | Messages already stored |
|-----------|----------|-------------------------|
| WhatsApp | Phone number and LID | By sender |
| iMessage | `me`, the `sender` of your messages, and the numbers and addresses you sent recent ones from | By sender |
| Telegram | User id | By sender. Posts signed by a channel and messages without sender stay `null` |
| Slack | User id. Messages of apps are not yours | By sender |
| Gmail | Address of the account, and the aliases you wrote from | With Gmail's `SENT` label, read once |
| LinkedIn | Member id, for messages and comments | By sender. Invitations you received are not yours |
| Google Calendar | Address of the account | Events have no `is_from_me` |
| GitHub | Your login | Always `false`: they are notices from GitHub, also about what you did |
| Hacker News, Google News, Reddit, Circleback, Withings | None | Always `false`: nobody writes as you in a feed |

### Permissions

A connection can work while its token lacks a permission: only the feature that needs it fails. `void doctor` and the MCP `health` tool ask each service what it granted and show a warning (`[WARN]`) that names each missing permission, what it is for and how to add it. It is not counted as an issue.

| Service | What is checked |
|---------|-----------------|
| Slack | Every user scope that `void setup` asks for |
| Gmail, Calendar | The permissions of Google's consent page, where each one can be unticked. The one of [push](#instant-new-mail-imap-idle-push-opt-in) is in the push state |
| GitHub | Reading notifications, without which the connection fails. A token without `repo` is limited to public repositories: said next to the account, not as a warning |
| Reddit | `read`, `submit` and `identity`, when you signed in to comment |
| Withings | The scopes of the streams you sync |
| iMessage | Reading the Messages store (Full Disk Access), without which the connection fails, and controlling Messages, which sending needs. macOS gives the second to each program: the terminal where you run `void doctor` may have it and the sync daemon not |

WhatsApp, Telegram and LinkedIn have no such permissions: the session can do what your account can. With a remote store, run `void doctor` on the server: the client only knows what the daemon noticed (`emoji:read` and `usergroups:read` of Slack). The app-level token of Slack (`connections:write`) is not checked either: `void sync status` says when Slack refuses it.

## WhatsApp

No external credentials needed.

1. Run `void setup` and select WhatsApp
2. Scan the QR code with your phone: **WhatsApp → Linked Devices → Link a Device**

The sync daemon keeps the linked session in `unavailable` presence so contacts do not see you as permanently online (and phone push notifications keep working). Sending a message may briefly flip presence; void re-asserts unavailable shortly after.

Reactions work in direct chats and groups (`void react`, see [Reactions](commands.md#reactions)), not in channels or on statuses.

Edits and deletions of messages are followed: see [Edited and deleted messages](commands.md#edited-and-deleted-messages). When someone deletes the message of another member of a group, void asks WhatsApp who the admins are, at most once a minute per group, and ignores the deletion if the sender is not one of them or if WhatsApp does not answer.

The `--message` sent with a `--file` is its caption. WhatsApp has no caption on audio files: there the text follows as a second message.

Messages you sent show whether they arrived and were read: see [Delivery and read status](commands.md#delivery-and-read-status).

`void edit` and `void delete` change messages you sent in direct chats and groups, within WhatsApp's time limits: see [Editing and deleting](commands.md#editing-and-deleting-your-messages).

**Read state** — `void read` sends read receipts, so **the sender sees a blue tick** if read receipts are on in WhatsApp. void sends none otherwise: not when it syncs, lists, archives or replies. What you read on your phone is followed. WhatsApp names only one message of those you read at once; when void receives this live, it counts the earlier ones as read too. `void unread` does not exist here: the library void uses cannot send it. This was not tried on a real account yet. See [Read and unread](commands.md#read-and-unread).

## Telegram

No external credentials are required to start.

1. Run `void setup` and select Telegram
2. Scan the QR code with your phone: **Telegram → Settings → Devices → Link Desktop Device**

By default void identifies itself to Telegram with a built-in `api_id` / `api_hash` pair that was not registered for void. Telegram's API terms ask every client to use its own credentials and may limit accounts whose client behaves unlike the application those credentials belong to. To avoid that risk, register an application at <https://my.telegram.org/apps> and set its `api_id` / `api_hash` in the connection config (see [Configuration](configuration.md#connections)); they replace the built-in pair. The daemon logs a warning at start while the built-in pair is in use.

Reactions are stored when Telegram announces them to void, which it does not always do for the messages of others in large groups. See [Reactions](commands.md#reactions).

Messages you sent show whether they were read: see [Delivery and read status](commands.md#delivery-and-read-status).

What you read on another device is followed, and `void read` and `void unread` work (see [Read and unread](commands.md#read-and-unread)). The topics of a forum are not followed one by one.

## Slack

Create a Slack app with a **user token** (`xoxp-…`) and an **app-level token** (`xapp-…`) with Socket Mode enabled. Add both tokens through `void setup`.

```toml
[[connections]]
id = "work-slack"
type = "slack"
app_token = "xapp-1-..."
user_token = "xoxp-..."
```

### Files

Files shared in a conversation are downloaded only if the Slack app has the user scope `files:read`. `void setup` did not ask for it up to void 1.6.0. If your app does not have it, add it at <https://api.slack.com/apps> under **OAuth & Permissions → User Token Scopes**, reinstall the app in the workspace, and give the new user token to `void setup` if Slack shows another one. The daemon then downloads the files it is missing at its next catch-up.

### Editing and deleting

`void edit` and `void delete` need the user scope `chat:write`, the one that sends messages: there is nothing to add. The time limits, and whether members may delete their messages, are settings of the workspace. See [Editing and deleting](commands.md#editing-and-deleting-your-messages).

### Reactions

`void react` needs the user scope `reactions:write`, and reading reactions `reactions:read`; `void setup` asks for both. The reactions of others are stored live when the app also subscribes to the events `reaction_added` and `reaction_removed` (**Event Subscriptions → Subscribe to events on behalf of users**).

A Slack app created with void 1.4.0 or earlier does not have these events:

- With `app_id` and `config_refresh_token` in the connection, the sync daemon adds them when it starts, if the app has `reactions:read`.
- Otherwise add them at <https://api.slack.com/apps>, and the scopes if they are missing. Reinstall the app when Slack asks for it; if that gives a new user token, put it in void with `void setup`.

Without them, reactions are only read with the message when it is synced. `void react` works either way.

### Read state

`void read` and `void unread` need the user scopes `channels:write`, `groups:write`, `im:write` and `mpim:write`, one for each kind of conversation. `void setup` asks for them. If your app does not have them, add them at <https://api.slack.com/apps> (**OAuth & Permissions → User Token Scopes**) and reinstall the app. If that gives a new user token, put it in void with `void setup`. Until then both commands fail and name the scopes, and everything else works.

Slack does not send an app what you read: there is no event to subscribe to. `void sync` asks instead, every 2 minutes, for at most 40 conversations active in the last 7 days that are unread or unknown. So:

- what you read in Slack shows in void in about 2 minutes, later when more than 40 conversations are unread;
- a conversation that void knows as read, and that you mark as unread in Slack, shows as unread at its next message only;
- quieter conversations stay at `null` until something happens in them.

### Mentions and user groups

The names of [mentioned](commands.md#mentions) user groups (`@backend`), and whether you are in one, need the user scope `usergroups:read`, which `void setup` asks for. An app created with void 1.6.0 or earlier does not have it: add it as for [the emoji](#custom-emoji) below. Until then `void doctor` says that the scope is missing, a group keeps its ID, and `--mentions-me` misses the messages that only mention a group. Nothing else needs a new scope: `void members` uses `channels:read`, `groups:read`, `im:read`, `mpim:read` and `users:read`.

### Custom emoji

[`void slack emoji`](commands.md#slack) lists the workspace's own emoji. It needs the user scope `emoji:read`, which `void setup` asks for. An app created with void 1.6.0 or earlier does not have it: add it at <https://api.slack.com/apps> (**OAuth & Permissions → User Token Scopes**) and reinstall the app. If that gives a new user token, put it in void with `void setup`. Then run `void sync restart`. Until then `void doctor` says that the scope is missing, and everything else works.

The sync daemon reads the list once a day, and within seconds of a change when the app subscribes to the event `emoji_changed`. As for reactions, the daemon adds the event itself with `app_id` and `config_refresh_token`; otherwise add it under **Event Subscriptions → Subscribe to events on behalf of users**.

void stores the links to the images, not the images. They are on Slack's public image server (`emoji.slack-edge.com`) and open without a token. Slack's documentation does not promise it, so a client should show the name when an image does not load.

## Gmail & Google Calendar

Built-in OAuth2 credentials are included — **no Google Cloud setup required**:

1. Run `void setup` and select Gmail or Calendar
2. Accept the default built-in credentials (or provide your own Google Cloud credentials file via `credentials_file`)
3. Complete the OAuth flow in your browser

Gmail and Calendar share the same OAuth credentials, so adding the second one after the first is instant. By default Calendar syncs your primary calendar; list more with `calendar_ids`. The daemon polls Calendar every `calendar_poll_interval_secs` (default 60 s); `void calendar list --refresh` asks for changes right before reading.

A daemon reachable from the internet (a [remote-store server](deployment.md#calendar-push-notifications-optional) behind a reverse proxy) can instead be notified by Google within seconds of a change: set `push_url` and `push_listen` on the Calendar connection. Off by default; see [Calendar push notifications](deployment.md#calendar-push-notifications-optional) for the HTTPS, domain and proxy requirements.

Calendar keeps a window of events from 30 days ago to 90 days ahead, with recurring meetings expanded into one event per occurrence. Changes are picked up with `syncToken` polling, and the window rolls forward automatically when less than 60 days are left, so unchanged recurring meetings keep appearing.

Gmail is polled every `gmail_poll_interval_secs` (default 30 s). For five minutes after new mail arrives the daemon polls every 15 s (never slower than the configured period), so a back-and-forth conversation shows up quickly.

### Instant new mail (IMAP IDLE push, opt-in)

With `push = "imap_idle"` on a Gmail connection, `void sync` keeps an IMAP connection to `imap.gmail.com:993` open (TLS, XOAUTH2 with the connection's OAuth token) and IDLEs on INBOX. When Gmail reports a change (new, removed or re-flagged message), the daemon runs its usual Gmail API sync at once, so new mail shows up within a second or two instead of up to 30 s later. IMAP is only the trigger: messages are still read through the Gmail API.

- **Permission.** Gmail's IMAP server accepts only the full-access scope `https://mail.google.com/` ("Read, compose, send and permanently delete all your email from Gmail"). `void setup` asks for it only when you answer yes to "Enable instant push?". Adding `push = "imap_idle"` to an existing connection by hand is not enough: re-run `void setup` for it (Replace) and accept push. Until then the daemon logs `re-run void setup to enable push` and keeps polling; it checks the token again every 30 minutes and on daemon start.
- **Polling stays as a safety net.** While the IDLE connection is up, the API poll slows down to `push_poll_interval_secs` (default 300 s, never faster than `gmail_poll_interval_secs`). When the connection drops (network change, sleep, Gmail closing it), the normal poll period applies again, the daemon reconnects with backoff (2 s doubling up to 5 min) and runs one catch-up sync once IDLE is back.
- IDLE is re-issued every 25 minutes, as the IMAP standard asks. A machine sleep is noticed on wake-up and the connection rebuilt.

`void doctor` (and the MCP `health` tool) shows the push state the daemon saved: IMAP IDLE connected since when, disconnected and reconnecting (with the last error; flagged after 15 minutes), missing scope (flagged: re-run `void setup`), or off.

To turn push off, remove the `push` line (or set `push = "off"`); the extra permission can be revoked at <https://myaccount.google.com/permissions>, after which you re-run `void setup` without push.

Gmail API calls from the CLI and the sync daemon share a per-account token bucket in the local store, counted in Gmail quota units (4,800 per minute, 80 % of Google's 6,000 per user; a full message read costs 60, a history poll 2) so they do not stampede after a quota error.

## iMessage (macOS)

Reads the Messages database of the Mac `void` runs on, and sends through the Messages app. No credentials: macOS asks for two permissions instead.

1. In the Messages app, sign in to iMessage
2. In **System Settings → Privacy & Security → Full Disk Access**, add the `void` binary (`which void` shows where it is)
3. Run `void setup` and select iMessage
4. Send a first message while you can see the Mac's screen, and click **Allow** when macOS asks whether `void` may control Messages. You have 2 minutes

```toml
[[connections]]
id = "imessage"
type = "imessage"
# backfill_days = 15   # history imported by the first sync
```

Conversations and senders show the name and picture saved in the Contacts app; numbers match however they were written. New messages arrive as soon as Messages stores them.

- **Reactions** — tapbacks are read, with `is_from_me` for yours. void cannot send one: Messages gives other apps no way to, so `void react` is an error.
- **Read state** — what you read in Messages is followed, from its database. `void read` and `void unread` are errors: Messages gives other apps no way to do it.
- **Delivery and read status** — of the messages you sent: see [Delivery and read status](commands.md#delivery-and-read-status).
- **Attachments** — `void download <message id> --out <path>`, with `--index N` for one file of `metadata.attachments`. void reads them from the folder of the Messages app, with no other permission, and refuses a path that leads outside it. A file that is only in iCloud gives an error: open the conversation in Messages to download it. Stickers and link previews are not listed.
- **HEIC pictures**, the iPhone's default, are not displayed by most browsers: add `--convert jpeg`.
- **After an update of `void`**, macOS may treat the new binary as another program and refuse access. Remove `void` from the Full Disk Access list and add it again: switching the old entry back on is not enough.
- **Without Full Disk Access the daemon does not start** and names the connection at fault. Start it with `--allow-broken` to keep syncing the other services.
- **On a server**, use a Mac with a logged-in session, and Screen Sharing to answer the prompts.

## LinkedIn (Unipile)

LinkedIn messages are synced through the [Unipile](https://www.unipile.com/) API. You need a Unipile account with a connected LinkedIn profile.

1. Sign up at [dashboard.unipile.com](https://dashboard.unipile.com)
2. Connect your LinkedIn account in the Unipile dashboard
3. Copy your **API key**, **DSN** (API base URL), and **account ID**
4. Run `void setup`, select LinkedIn, then **Through Unipile**, and paste the credentials

```toml
[[connections]]
id = "linkedin"
type = "linkedin"
api_key = "your-unipile-api-key"
dsn = "https://api1.unipile.com:13111"
account_id = "your-unipile-account-id"
```

Send messages with `void send --via linkedin --to <chat-id-or-linkedin-member-id> --message "..."`. For new conversations with a connection, use the recipient's LinkedIn provider ID (often starts with `ACo`). For existing chats, use the Unipile chat ID or the void conversation external ID.

In addition to DMs, sync pulls **comments on your own posts** (Unipile Posts & Comments API). Each post appears as a thread conversation (`kind: thread`); comments are messages with `metadata.source = linkedin_post_comment`. Reply to a comment with `void reply`, same as DMs. A poll skips a post whose comment count is unchanged since its last full read; each post is read in full again at least every `linkedin_full_comment_walk_hours` (default 6), since the count may not include replies.

Messages and comments of yours, also those written on linkedin.com or on your phone, have `is_from_me: true` and run no `new_message` hook.

Messages you sent show whether they were seen, when Unipile says it: see [Delivery and read status](commands.md#delivery-and-read-status).

**Read state** — `void read` marks the whole conversation, and what you read on LinkedIn is followed for the 20 most recent unread conversations of the last 7 days. LinkedIn gives void no way to mark as unread. Not tried on a real account yet. See [Read and unread](commands.md#read-and-unread).

**Invitations to connect** you received are conversations too: see [Invitations](#linkedin-invitations).

**Reactions and quotes** — `void react` adds or removes your reaction on a message, and `void reply --in-thread` quotes the message. Received reactions are stored when void reads their message. Unipile only lists new messages to void, so a reaction added later to an older message does not show. The reactions and quotes were not tried on a real account yet.

Raising `linkedin_backfill_days` after the first sync reads the missing period, without running hooks. Raise `retention_days` too, or older messages are deleted again. Unipile does not say which chats are message requests, so those older than the window are only read by raising it.

### Without Unipile (beta)

void can use LinkedIn with your own browser session instead of Unipile: messages with their files, in the focused, "Other" and archived lists, and the comments on your posts. It uses the private API of linkedin.com, mostly ported from [mautrix-linkedin](https://github.com/mautrix/linkedin).

> **Beta:** this mode is new and may miss messages or stop working when LinkedIn changes its API.

> **Risk:** LinkedIn does not allow automated access to this API and may restrict or close your account. The limits below lower the load; they do not make it safe. The cookies give full access to your account: never share the file.

Run `void setup`, add a **LinkedIn** connection and choose **With your browser session**. The setup opens your LinkedIn messages, says what to copy from the browser, lets you paste it in the terminal, and checks it with LinkedIn before saving anything. With a server, run it there: pasting works over SSH.

```toml
[[connections]]
id = "linkedin"
type = "linkedin"
mode = "browser"
```

The cookies are kept in the store directory (`linkedin-<id>.cookies`), readable by you only. void saves the ones LinkedIn renews by itself. When LinkedIn ends the session, `void doctor` says so: run `void setup` > **Re-authenticate a connection**, paste a new request. There is no need to restart a running sync. The session must be of the same LinkedIn account: for another one, add a connection with another name.

Conversation ids differ from Unipile's: a connection that changes mode keeps its old conversations and gets new ones.

- **Send** — `void reply`, or `void send --via linkedin --to <member id>` (`ACo…`) for a new conversation. `--file` adds a file of up to 20 MB, one per message (see [Files](commands.md#files)). Replying to a message request accepts it. void never sends twice by itself: when LinkedIn does not confirm, it says so and you check on linkedin.com. A sent message shows in void at the next poll.
- **Quotes** — `void reply <id> --in-thread` shows the message above your answer. For a message stored by void 1.6 or earlier, the date sent with the quote is exact to the second only. The messages of a page cannot be quoted. A received message that quotes another has its id in `reply_to_id`.
- **Reactions** — `void react <id> --emoji 👍`, and `--remove --emoji 👍` to take it back: see [Reactions](commands.md#reactions). When LinkedIn cannot take it now, `void sync` makes it later: see [Changes that wait](#linkedin-changes-that-wait). Comments on posts and invitations take no reaction in void. Received reactions come with what void already reads, without another request: the last message of the most recent conversations at each poll, and the last messages of a conversation when it has something new. A reaction on an older message shows the next time void reads that message. LinkedIn does not say there who reacted.
- **Files** — `void download <message id> --out <path>`, with `--index N` for one file of several.
- **Post comments** — each of your posts of the last `linkedin_backfill_days` that has comments is a conversation (`kind: thread`), as with Unipile. `void reply` on a comment answers **publicly** under it. A post with many comments is read over several hours, to leave requests for the messages.
- **Message requests** — unanswered requests are kept whatever their age, and `retention_days` does not delete them. Their conversation and their messages have `message_request: true` in `metadata` until they are answered. The ones older than `linkedin_backfill_days` are looked for after the first sync, in the focused and "Other" lists; a request answered on linkedin.com loses the mark within a week.
- **History** — the first sync reads the last `linkedin_backfill_days` (15 by default; with more, the last 15 days first, then the rest while new messages come), and the sync log then says how many conversations were left out. Raise the setting at any time to read the missing period: the session is kept, and no hook runs for it. Raise `retention_days` too, for all connectors, or older messages are deleted again. This takes hours on a large mailbox: it only uses half of the hourly and daily requests, so that new messages keep coming.
- **Invitations** — see [below](#linkedin-invitations).
- **Archive** — `void archive` archives the whole conversation on LinkedIn too; `void unarchive` and a snooze that ends put it back in the inbox. Post comments, and `void archive --before`, are archived in void only. When LinkedIn cannot be updated now, `void sync` does it later: see [Changes that wait](#linkedin-changes-that-wait). What you archive on LinkedIn leaves `void inbox` too, within a day, if it is among the hundred or so most recently active archived conversations of the last `linkedin_backfill_days`. A conversation with a message that you have not opened on LinkedIn stays in `void inbox`: it may have been archived before anyone saw that message. So does a message that came just before `void archive`, which void finds within a day.
- **Read state** — `void read` marks the whole conversation on LinkedIn; when LinkedIn cannot take it now, `void sync` does it later. There is no `void unread`. What you read on LinkedIn comes with the polls, without another request. Not tried on a real account yet.

Limits, which cannot be raised in the configuration:

- one request at a time, 5 to 12 seconds apart;
- at most 40 requests per hour and 250 per day; a long first sync stops there and resumes later;
- at most 20 messages, downloads, archived or read conversations, reactions or answered invitations per hour and 80 per day, counted apart so that a long sync does not hold back a reply. Archiving, unarchiving, marking as read, reacting and answering invitations only use half of it (10 per hour, 40 per day), so that you can still reply after a cleanup;
- one poll of the focused inbox every 15 minutes at most (30 by default, plus a random delay), a single request when nothing is new; "Other" conversations, post comments and invitations every 2 hours, archived ones once a day. Once a day too, up to five pages of older conversations in each list, with spare requests, to find those that LinkedIn moved;
- if LinkedIn limits a request, a pause of 2 hours, doubled each time in a row up to 48;
- if LinkedIn refuses the session, no request until you re-authenticate.

This state is kept in the store, so a restart does not reset it.

LinkedIn changes this API without notice, so void checks every response against what it expects, without any extra request. When something can no longer be read, `void inbox` (with a remote store too), `void doctor` and the sync log say so, and nothing unread is marked as synced: void goes on with the rest, reads that part again after 6 hours, then after up to two days, and it comes once void is updated. Requests pause when messages are concerned; comments, invitations, "Other" and archived conversations are only left alone for a day. When LinkedIn fails to give one conversation or one of these lists, the others are still read, and that one is asked for again later. Smaller changes only show in `void doctor`: when the reactions have another form, for example, void leaves the stored ones as they are and goes on with the messages. The structure of the response, without names, texts, ids or links, is saved in `.shape.<response>.json` in the store directory; attach it to a bug report. To adapt void, see `crates/void-linkedin/tests/fixtures/voyager/README.md`.

> **Reactions and quotes were not tried on a real account yet.** void sends and reads them as [mautrix-linkedin](https://github.com/mautrix/linkedin) does. Please report what does not work.

Not supported: reactions on comments, adding a first-level comment, message requests that LinkedIn filtered as spam, sending or withdrawing invitations, and invitations to follow a page or a newsletter or to attend an event.

### LinkedIn changes that wait

With and without Unipile, `void archive`, `unarchive`, `snooze`, `unsnooze`, the end of a snooze, a read mark, a reaction and the answer to an invitation always apply in void at once. When LinkedIn cannot take the change (limits reached, pause, session to renew, network or server error), void keeps it in the store and `void sync` makes it later. There is nothing to run again.

- The result has `remote_synced: false`, `remote_pending: true`, `remote_retry_at` when the time is known, and a `note` that says why. The exit code is 0. `remote_error` only appears for a change that will not be tried again.
- Only `void sync` makes the changes that wait, after it reads the inbox: the change comes at the first poll after `remote_retry_at`. An archive waits longer when the inbox could not be read, since a new message may be there. Without a running daemon, they wait for the next `void sync`.
- They follow the same limits as the commands. After a failure, void waits 5 minutes, then longer each time, up to 1 hour for the connection and 6 hours for the same change.
- One change at most waits for a conversation: the last one you asked for. Reactions wait apart, one per emoji of a message. An archive or a reaction taken back before it was sent makes no request.
- A new message cancels the archive that waits: the conversation stays in the inbox on LinkedIn too. Your own replies do not.
- When the session is refused, the changes wait until you re-authenticate.
- When LinkedIn refuses a change for good (conversation deleted, invitation withdrawn), void gives it up and goes on with the others. A refused reaction no longer shows in void, unless LinkedIn may have taken an earlier request.
- `void sync status` (`remote_changes`) and `void doctor` show how many wait, and those given up in the last 30 days.

Messages and replies never wait: `void send` and `void reply` fail when LinkedIn cannot take them, and nothing is sent later.

### LinkedIn invitations

With and without Unipile, each invitation to connect you received is a conversation with one message: the name of its author, their headline and profile address in `metadata`, their picture (not given by Unipile), the note when there is one, and the date. `metadata.source` is `linkedin_invitation`, on the conversation and on the message.

- All the pending ones are read, whatever `linkedin_backfill_days` says, every 2 hours. `retention_days` does not delete them while they are pending.
- The message says who asks: headline, mutual connections (their number and the one LinkedIn names; not with Unipile), profile address, then the note. LinkedIn does not give the company there.
- `void linkedin invitations list` shows them, `accept <id>` and `ignore <id>` answer. When LinkedIn cannot take the answer now, `void sync` gives it later (see [Changes that wait](#linkedin-changes-that-wait)); until then, the other answer replaces it.
- `void archive` only takes the invitation out of the void inbox. It stays pending on LinkedIn and in the list.
- One that was answered or withdrawn elsewhere leaves the inbox at the next listing. Nothing leaves it when the list could not be read completely.
- The first import runs no hook. Later, a new invitation triggers the `new_message` hooks. `--conversation "linkedin_*_invitation_*"` selects them; a hook on LinkedIn without a filter runs for them too.
- An agent of a hook needs a permission to answer them, which does not let it send messages: see [Sorting LinkedIn invitations](hooks.md#sorting-linkedin-invitations).

> **Answers were not tried on a real account yet**; reading the list without Unipile was. void reads and answers invitations as Unipile documents it and, without Unipile, as two open-source clients do ([open-linkedin-api](https://github.com/EseToni/open-linkedin-api) and [LinkedinMechaWarrior](https://github.com/MarcZX10/LinkedinMechaWarrior)). If that turns out to be wrong, the messages go on without the invitations. The sync log says why, and `void inbox` too when the response has another form; without Unipile, so does `void doctor`. Please report it.

## Hacker News

No credentials needed — the HN API is public. Run `void setup`, select Hacker News, enter keywords to watch and a minimum score threshold. Stories matching your keywords above the score threshold land in your inbox on each sync cycle, each in its own conversation named after the story.

Muting a conversation (`void mute <story title>`) covers that story only. To silence every story while still storing them, add `hackernews_<connection id>_feed` to the connection's `ignore_conversations`.

```toml
[[connections]]
id = "hackernews"
type = "hackernews"
keywords = ["rust", "ai", "startup"]
min_score = 100
```

Tune it later without editing the config:

```bash
void hn keywords add "sqlite,local-first"
void hn min-score 150
void hn config
```

## Google News

No credentials needed — Google News exposes a public RSS search feed. Run `void setup`, select Google News, enter keywords to watch, a recency window, and the edition (language + country). Each keyword triggers its own Google News search; matching articles land in your inbox on each sync cycle.

```toml
[[connections]]
id = "googlenews"
type = "googlenews"
keywords = ["intelligence artificielle", "startup"]
when = "7d"          # recency window (e.g. 24h, 7d) — empty for no limit
language = "fr"      # hl parameter
country = "FR"       # gl parameter
```

Tune it later without editing the config:

```bash
void gn keywords add "open source,rust"
void gn when 24h
void gn language en
void gn country US
void gn config
```

To follow several editions (e.g. French and US news), add one connection per edition — each is targetable with `--connection <id>`.

## Reddit

Reddit requires a **web** app registered at [reddit.com/prefs/apps](https://www.reddit.com/prefs/apps) with redirect URI `http://localhost:8765`.

**Read-only mode** uses application-only OAuth (`client_credentials`) with just `client_id` and `client_secret`. Posts from watched subreddits appear in your inbox (one channel conversation per subreddit).

**Commenting mode** (optional during `void setup`) runs a browser OAuth flow and stores a `refresh_token` in config. When enabled, matching posts also sync as thread conversations with comments, and you can reply from the CLI.

OAuth setup tries a local callback on `localhost:8765` first. If the port is busy, the browser cannot open, or you are on a remote machine, setup falls back to printing the authorize URL and asking you to paste the returned code.

Run `void setup`, select Reddit, and enter your client ID, client secret, subreddits, keywords, and minimum score. Optionally enable commenting for the OAuth flow.

```toml
[[connections]]
id = "reddit"
type = "reddit"
client_id = "your-reddit-app-client-id"
client_secret = "your-reddit-app-client-secret"
refresh_token = "stored-by-setup-when-commenting-enabled"  # optional
subreddits = ["rust", "programming", "startups"]
keywords = ["ai", "llm"]
min_score = 50
```

Tune filters later without editing the config:

```bash
void reddit subreddits add "rust,local-first"
void reddit subreddits remove "startups"
void reddit keywords add "ai,llm"
void reddit min-score 100
void reddit config
```

Reply to a synced comment or post (requires `refresh_token`):

```bash
void reply <message-id> --message "Thanks for sharing!"
void send --via reddit --to reddit_reddit_post_abc123 --message "Great post!"
```

`void reply` targets a post-body or comment message inside a synced thread (the conversations created when commenting is enabled). To comment on a post that only appears in the subreddit feed, use `void send --via reddit --to <post-id>` instead.

## GitHub

GitHub syncs actionable activity into your inbox. void cannot comment or review; the only thing it changes on GitHub is the state of a notification when you archive it:

- Open pull requests requesting your review
- Issues and pull requests assigned to you
- Updates on issues and pull requests you opened or commented on
- @mentions of your handle or of a team you belong to

1. Create a **classic** [GitHub Personal Access Token](https://github.com/settings/tokens) (`ghp_...`) with the `notifications` scope. Fine-grained tokens (`github_pat_...`) do not work: GitHub's notifications API does not accept them
2. For private repositories, also grant `repo`
3. When an organization you belong to uses SAML SSO, authorize the token for it: on the [tokens page](https://github.com/settings/tokens), **Configure SSO**, then **Authorize**
4. Run `void setup`, select GitHub, and paste the token

```toml
[[connections]]
id = "github"
type = "github"
token = "ghp_..."
username = "your-github-handle"
```

Without the SSO authorization, GitHub leaves the notifications of that organization out and reports no error. `void setup`, "Re-authenticate a connection" and `void doctor` warn about it, and the sync log says so once. After you authorize the token, new notifications of the organization arrive; those older than the last sync do not, unless they are updated again. To fetch the unread ones, stop the daemon and run `void sync clear --connector github`: it deletes the GitHub messages stored by void, then syncs from the start, without running hooks for that history.

`reasons` chooses which notifications are synced, by the reason GitHub gives for them. The default is every reason below marked as such:

| Reason | You receive the notification because | Default |
|--------|--------------------------------------|---------|
| `mention` | you were @mentioned | yes |
| `team_mention` | a team you belong to was @mentioned | yes |
| `assign` | you were assigned | yes |
| `author` | you opened the issue, pull request or discussion | yes |
| `comment` | you commented on it | yes |
| `state_change` | you closed, merged or reopened it | no |
| `manual` | you subscribed to it | no |

```toml
reasons = ["mention", "assign", "author"]
```

or `void config set github reasons mention assign author`. Any other value is refused. Review requests are always synced and are not a value of `reasons`; `reasons = []` keeps only them. Repositories you only watch are not synced. A change applies to notifications updated after it: older ones are not fetched again.

The first sync reads the 500 most recent unread notifications; older ones are skipped, and the sync log says so. Later syncs read everything updated since the previous one.

**Archive** — `void archive` marks the notifications it archives as done on GitHub, and a notification that you read or mark as done on GitHub is archived in void at the next sync.

- Archiving a message archives the messages of its repository, as in the inbox: all their notifications are marked as done.
- A thread that has an update newer than what you archived is not marked as done, so that you do not miss it. `remote_synced` is then `false`, with the reason in `remote_error`.
- When GitHub does not answer or limits the requests, the message stays archived, `remote_synced` is `false`, and `void sync` tries again. A command marks at most 20 notifications; `void sync` does the others, 30 per poll, and those of `void archive --before`.
- Archiving a review request marks the notification of that pull request as done when there is one, and never touches the request itself. Reading that notification on GitHub does not archive the request in void.
- `void snooze` changes nothing on GitHub. GitHub has no way to undo "done": a message put back in the inbox comes back in void only, and `void unarchive` says so (`remote_synced` is `false`, with a `note`).

`archive_marks_done = false` in the connection keeps the two apart: nothing changes on GitHub when you archive (`remote_synced` is then `true`, as there is nothing to update), nor in void when you read a notification on GitHub.

Each repository appears as its own conversation. Mute noisy repos with `void mute owner/repo` or add them to `ignore_conversations`:

```toml
ignore_conversations = ["facebook/react", "kubernetes"]
```

## Circleback

[Circleback](https://circleback.ai) records and summarizes meetings. The connector pulls them
read-only: every meeting becomes a conversation holding its notes, its action items and, when
enabled, the full transcript — so past meetings are searchable next to your messages.

1. Open Circleback → Settings → API and create an API key
2. Run `void setup`, select Circleback, and paste the key

```toml
[[connections]]
id = "circleback"
type = "circleback"
api_key = "cb_..."
backfill_days = 365
include_transcript = true
```

| Setting | Default | Meaning |
|---------|---------|---------|
| `api_key` | — | required; the key from Circleback → Settings → API |
| `backfill_days` | 365 | how far back the first sync reaches, capped at `[sync] retention_days` (default 15) unless retention is off (`0`): older items would be deleted within a day |
| `include_transcript` | `true` | import the transcript (in five-minute chunks); set to `false` to keep only notes and action items |

Each meeting yields one conversation named after the meeting, with:

- a **notes** message: title, duration, attendees, meeting URL, then Circleback's summary
- an **action items** message: a checklist with the assignee of each item
- the **transcript**, in messages of about five minutes of recording each: one
  `[mm:ss] Speaker: text` line per turn, dated when the chunk starts, with its speakers as sender

Only the notes message fires `new_message` hooks: the action items and the transcript are part of
the same meeting event.

Meetings still being processed by Circleback are skipped and picked up on a later poll. A meeting
already imported is re-imported only when Circleback changes it, and its transcript is fetched once.
The connector is read-only: `void send` and `void reply` refuse a Circleback conversation.

Turning `include_transcript` on after the first import does not backfill transcripts for meetings
already stored: a meeting is only re-read when Circleback changes it. To fetch them, clear the
connector's state first with `void sync clear --connector circleback`, then sync again.

```bash
void inbox --connector circleback
void search "pricing" --connector circleback
```

## Withings

[Withings](https://www.withings.com) scales, blood-pressure monitors, watches and sleep mats feed
the Health Mate API. The connector pulls them read-only: each data stream becomes a conversation,
and each measurement group, day, night, workout session, ECG recording or device becomes a message.

Withings has no shared credentials to lend, so this takes one detour through their developer
dashboard. Budget five minutes; the walkthrough below leaves nothing to guess.

### 1. Register a Withings application

Sign in at <https://developer.withings.com/dashboard> and create an application. The form asks for
more than you need — only three fields matter:

| Field | What to put | Why |
|-------|-------------|-----|
| Target environment | **Development** | Production requires a public HTTPS callback; void runs on your machine |
| Application name / description | Anything, e.g. `Void` | Shown only to you, on the consent screen |
| Registered URLs | **`http://localhost:8765/callback`** | Must match byte for byte — Withings compares the string exactly, a trailing slash or a different port fails the exchange |

Withings will warn you that *"HTTP URLs, localhost and ports other than 80 or 443 are not supported
for applications running in production […] your application will be restricted to 10 users"*.
That is expected and harmless here: the application is yours, and it has exactly one user — you.

When asked for scopes, tick all three:

```
user.info      user.metrics      user.activity
```

Leaving one out does not fail the setup — it silently empties a stream. `user.metrics` carries
weight and blood pressure, `user.activity` carries steps, sleep, workouts and ECG.

Once the application is created, the dashboard shows a **Client ID** and a **Client Secret**. Keep
that tab open; the next step asks for both.

### 2. Run the wizard

```bash
void setup
```

Pick **Add a connection** → **Withings**, then answer four prompts:

1. **Withings client ID** — paste from the dashboard
2. **Withings client secret** — paste from the dashboard
3. **Streams** — press Enter for all six, or name a subset (`measures, sleep`)
4. **Backfill days** and **Account name** — press Enter for `365` and `withings`

Your browser then opens on the Withings consent screen. Approve access, and the tab confirms the
authorization. Withings gives only about 30 seconds to redeem an authorization code, so the wizard
exchanges it the instant the redirect lands — do not leave the consent screen waiting.

If the browser does not open, the wizard prints the URL; paste it manually. If the port is taken,
free it (`lsof -nP -iTCP:8765 -sTCP:LISTEN`) and re-run the wizard.

### 3. Check it took

```bash
void setup     # → Show configuration: credentials redacted, streams listed
void doctor    # → Withings credentials valid
void sync      # first sync backfills a year
void inbox --connector withings
```

The resulting config:

```toml
[[connections]]
id = "withings"
type = "withings"
client_id = "..."
client_secret = "..."
streams = ["measures", "activity", "sleep", "workouts", "heart", "devices"]
backfill_days = 365
```

| Setting | Default | Meaning |
|---------|---------|---------|
| `client_id` | — | required; from the Withings developer dashboard |
| `client_secret` | — | required; from the same place |
| `streams` | all six | any of `measures`, `activity`, `sleep`, `workouts`, `heart`, `devices` — omit the key for all of them |
| `backfill_days` | 365 | how far back the first sync reaches, capped at `[sync] retention_days` (default 15) unless retention is off (`0`): older items would be deleted within a day |

### What lands in the inbox

Each stream is one conversation:

- **Body measurements** — one message per measurement group: weight, fat ratio, muscle and bone
  mass, hydration, blood pressure, heart rate, SpO2, pulse wave velocity, vascular age
- **Daily activity** — one message per day: steps, distance, calories, active time, average heart rate
- **Sleep** — one message per night: time asleep, sleep score, deep and REM time, time awake,
  average heart rate
- **Workouts** — one message per session: sport, duration, moving time, distance, calories,
  average and max heart rate
- **Heart & ECG** — one message per recording: the AFib verdict for an ECG, heart rate, and blood
  pressure when the cuff reported it
- **Devices** — one message per linked device, rewritten on each poll: model, kind, battery level
  (`high`/`medium`/`low`, Withings gives no percentage) and last session

Every raw field is kept in the message metadata, so `void messages <conversation-id>` gives you the numbers
without re-parsing the rendered line.

Measurements a scale could not attribute to a user (someone else stepped on it) are skipped. The
day and the night just recorded keep changing after they are first imported, so the connector
re-reads the last 7 days of activity, sleep, workouts and heart data on every poll and updates
those rows in place; body measurements use Withings' own `lastupdate` cursor and are only re-read
when Withings changes them.

The connector is read-only: `void send` and `void reply` refuse a Withings conversation.

```bash
void inbox --connector withings
void messages withings-sleep
void search "weight" --connector withings
```

### Tokens, and why one application per program

Withings rotates the refresh token on every refresh and kills the previous one. Tokens therefore
live in `<store>/<connection-id>-withings-token.json` (owner-only), never in `config.toml`. void
re-reads that file before every call and serializes refreshes on a lock file next to it (`flock` on
Unix, an exclusive open on Windows), so the sync daemon and a CLI command running side by side
cannot invalidate each other.

A *separate* program holding the same grant — another machine, a hosted MCP server, a sync script —
has no way to see that rotation, and the first refresh kills it. Give each program its own Withings
application; they are free and take a minute to register.

If a grant is lost anyway, re-authorize with `void setup` → **Re-authenticate a connection** →
your Withings connection. That reruns the browser flow and rewrites the token file.

### When something is off

| Symptom | Cause | Fix |
|---------|-------|-----|
| `no Withings token at …` | the OAuth flow never completed | `void setup` → Re-authenticate a connection |
| `the Withings refresh token was rejected` | another program refreshed the same grant, or access was revoked in the Health Mate app | re-authorize, then give that program its own application |
| Consent screen returns an error page | the registered URL does not match `http://localhost:8765/callback` exactly | fix it in the dashboard, re-run the wizard |
| Sleep, workouts or activity stay empty | `user.activity` was not granted | add the scope in the dashboard, then re-authenticate |
| `could not listen on 127.0.0.1:8765` | another process holds the port | `lsof -nP -iTCP:8765 -sTCP:LISTEN`, stop it, re-run |
| `Withings is rate limiting this app` (status 601) | too many calls | the connector retries on its own; raise `withings_poll_interval_secs` if it persists |

## ntfy

[ntfy](https://ntfy.sh) sends push notifications to a phone or a browser. The connector only sends: nothing is synced into the inbox, and there is nothing to reply to or forward.

1. Install the ntfy app on your phone
2. Run `void setup`, pick **Add a connection** → **ntfy**, and give the server, the topic (press Enter to get a long random one) and, for a protected topic, an access token (`tk_...`, from **Account** in the ntfy web app or `ntfy token add` on your own server)
3. Subscribe to the topic in the app, then accept the test notification

```toml
[[connections]]
id = "alerts"
type = "ntfy"
server = "https://ntfy.sh"     # default; or your own server
topic = "<topic>"
token = "<access token>"       # optional, for protected topics
default_priority = "default"   # min, low, default, high, urgent
```

```bash
void send --via ntfy --message "Production is down" --subject "Incident" --priority urgent
void send --via ntfy --to other-topic --message "Backup failed" --click "https://example.com/incident/1" --tags rotating_light
void send --via ntfy --message "Stand-up" --at "tomorrow 9:25"
```

| Option | Notification |
|--------|--------------|
| `--to` | Topic; default: the connection's `topic` |
| `--subject` | Title |
| `--priority` | `min`, `low`, `default`, `high` or `urgent`; default: `default_priority` |
| `--click` | Address opened by a tap on the notification |
| `--tags` | Tags, repeated or comma-separated; [emoji names](https://docs.ntfy.sh/emojis/) show as emojis |
| `--at` | Delayed delivery, from 10 seconds to 3 days ahead (limits of the server) |

`--file`, `--cc`, `--bcc`, `--signature` and `--conversation` are refused, and so is a message over 4096 bytes, which ntfy would turn into an attached file.

**The topic works like a password.** On ntfy.sh, anyone who knows an unprotected topic can read its notifications and send to it. Use a long random name. void redacts topics and tokens in `void setup`, `void doctor`, `void config`, its logs and its errors.

**HTTPS** is required, except for a server on the same machine (`localhost`, `127.0.0.1`, `[::1]`). For a server on your own network without HTTPS, set `allow_http = true`: the topic and the token then travel in clear text. void does not follow redirects, so `server` must be the final address.

`void doctor` checks the server and the token without publishing anything. It cannot tell whether the token may write to the topic: send a test notification for that.

A notification is sent once and never retried. When the answer of the server is lost, the error says that the notification may have been sent.

To let a hook agent notify you and nobody else, see [Push notifications from a hook](hooks.md#push-notifications-from-a-hook).

## Multiple accounts

Add as many connections as you want, including several of the same type. Target a specific one anywhere with `--connection <id>`:

```bash
void inbox --connection work-slack
void gmail search "newer_than:7d" --connection you@gmail.com
```

## Adding a new connector

Want to wire in a new service? See [Adding a connector](adding-a-connector.md).
