# Changelog

All notable changes to Void CLI are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

**When you update:** restart the sync daemon (`void sync restart`). The search index is built again the first time, which takes a few seconds, and an older void refuses to open the store afterwards. With a remote store, update both machines.

### Added

- **Search** — plurals and conjugations are found, in English and in French: `facture` finds `factures`, `deploy` finds `deployed`, after the messages that have the word as typed. `l'équipe` finds `une équipe`. A phrase between quotes stays exact (#271).
- **Search** — a word with a typing mistake, which no message has, is replaced by the closest ones, and `corrections` in the answer says which (#272).
- **Search** — `--sort oldest` (#274).
- **Search** — when nothing has every word of the query, the messages and events that have most of them are given, with `partial: true` (#287).
- **Search** — common synonyms and acronyms, in English and in French: `CNI` finds `carte d'identité`, `RH` finds `ressources humaines`, `PR` finds `pull request`, `facture` finds `invoice` (#292).
- **Search** — words such as `the` or `de` are not required when the query has another one, except between quotes or in capitals (`IT`) (#291).
- **Search** — `--to` keeps what was sent to someone: the recipients of an email, or your messages in a private conversation (#285).

### Changed

- **Search** — most searches are two to five times faster, without more memory (#290).
- **Search** — by relevance, a recent message comes before a similar older one, and words side by side or in the subject of an email count more (#274).

### Fixed

- **Search** — the words of a query may be in different places: `aubin budget` finds the budget in the DM with Aubin. The subject of emails, the names of attached files and, for a word with an `@` or a digit, the sender's address or ID are searched too. `matched` can be `subject` or `file` (#268).
- **Search** — the name of a conversation matches from the start of a word: `art` no longer finds everything said in "Party" (#268).
- **Search** — text is searched as it is read: `R&D` stored as `R&amp;D`, `œ`, `ß` and other ligatures, words inside Chinese, Japanese, Korean and Thai sentences, emoji, and words cut by invisible characters (#269).
- **Search** — the name of a person, a user group or a channel finds the messages that mention them, on Slack, WhatsApp and Telegram (#270).
- **Search** — curly quotes and « » make a phrase, `-word` and `-"a phrase"` exclude, and `OR` accepts either side. `-word` used to find the messages **with** the word (#273).
- **Search** — `snippet` shows the part of the text with the most words of the query, not the first word found (#275).
- **Search** — calendar events are found, by title, description, place, calendar and people invited. They are in `events`, next to `data` (#283).
- **Search** — the emails you sent are found by the name or address of their recipients (#285).
- **Search** — `e-mail` finds `email`, `follow-up` finds `followup`, and the other way round. A phone number is found however it is written (#286).
- **Inbox** — a message you send, from void or another device, no longer brings an archived conversation back in the inbox, nor cancels a snooze or an archive that waits, on every connector but Gmail, whose inbox stays the one of Gmail (#266). It is stored as archived, unless a message of someone else is in the inbox in the same group. Notes to yourself (Slack, WhatsApp, Telegram) still arrive in the inbox. Your own messages that were alone in the inbox are archived once, the next time `void sync` starts.

## [1.7.0] - 2026-12-24

**When you update:**

- Restart the sync daemon: `void sync restart`.
- Copy `void.db` first if you may want to go back: the store is upgraded, and 1.6.0 refuses to open it afterwards.
- Slack: add the user scopes `files:read` (downloads), `channels:write`, `groups:write`, `im:write`, `mpim:write` (read marks), `emoji:read` (the workspace's emoji) and `usergroups:read` (names of user groups) to your app, those it does not have yet, then reinstall it: `void doctor` lists them. See [docs/connectors.md](docs/connectors.md).
- Scripts and hooks: some options that were ignored are now errors, and some commands that failed in part now exit with 1. See "Changed" and "Fixed".

### Added

- **Doctor** — `void doctor` and the MCP tool `health` warn about each permission that a connection lacks, with what it is for and how to add it: the user scopes of Slack, Gmail and Calendar permissions unticked on Google's page, Reddit, Withings, and the right to control Messages on macOS. The connection still counts as working. See [Permissions](docs/connectors.md#permissions).
- **MCP** — `forward` also answers with `id`, `status` and `scheduled_at`, and `edit` with `id` and `ts`, like the commands. The former fields are unchanged.
- **Messages** — `--at` on `void send` and `void reply` works on Gmail, WhatsApp, Telegram, LinkedIn and iMessage, and with files on Slack too (#234). Slack and Telegram keep the plain texts; void keeps the others and `void sync` sends them, never twice, at most one hour late (`[sync] scheduled_max_late_minutes`). A message that did not leave is in `void scheduled list`, `void sync status` and `void doctor`, and `void inbox` warns. Not tried on real accounts yet. See [Scheduled messages](docs/commands.md#scheduled-messages).
- **`void scheduled list|edit|cancel|send`** — see, change, cancel or send now what is scheduled, on Slack too (#234).
- **Messages** — `--unless-reply` with `--at` cancels the message when someone else writes in the conversation first (#234).
- **Hooks** — scheduling, `scheduled edit` and `scheduled send` are guarded like a send. `scheduled cancel` is refused to a hook that does not list it by its full name in `commands` (#234).
- **Messages** — `void read <ids...>` marks a conversation as read up to a message, in void and in the official app, on Slack, Gmail, Telegram, WhatsApp and LinkedIn; `void unread` marks it as unread again on Slack, Gmail and Telegram (#227). They take ids of messages or conversations. **On WhatsApp the sender sees a blue tick**, unless read receipts are off in your WhatsApp settings. Nothing else in void marks as read. Slack needs more scopes: see docs/connectors.md. Not tried on real accounts yet. See docs/commands.md.
- **Messages** — messages have `is_read`, `void inbox` and `void conversations` have `--unread`, and what you read on another device is read in void too, on Slack, WhatsApp, Telegram, Gmail, LinkedIn and iMessage (#227).
- **Hooks** — `read` and `unread` are refused to a hook that does not list them in `commands`, even one without `[permissions]`; `archive` does not include them (#227).
- **Messages** — every message has `mentions`: who it mentions on Slack (people, user groups, channels, `@channel`), WhatsApp and Telegram, with the exact text to replace, the name, and `is_me` (#236). `--resolve-mentions` puts the names in `body`; the MCP tools and the prompts of hooks do it by default. Slack user groups need the new user scope `usergroups:read`: without it, `void doctor` says how to add it and the rest works. See [Mentions](docs/commands.md#mentions).
- **Messages** — `void send`, `void reply` and `void slack schedule` notify people with `--mention <id>`, placed with `@{<id>}` in the text, on Slack, WhatsApp and Telegram, and a whole Slack channel with `--mention-everyone` (#236). Not tried on real accounts yet. See [Notifying people](docs/commands.md#notifying-people).
- **Inbox and hooks** — `void inbox --mentions-me` and the hook filter `mentions_me` keep the messages that mention you, or a user group you are in (#236).
- **`void members <conversation>`** — who is in a conversation, on Slack, WhatsApp, Telegram, LinkedIn and iMessage (#236). Also an MCP tool.
- **Hooks** — `allow_mention_everyone` in `[permissions]` (`--allow-mention-everyone`) lets a hook use `--mention-everyone`. It is off by default. The people a hook mentions must be in its `allowed_recipients` (#236).
- **`void watch`** — prints what changes in the store as it happens, one JSON object per line: new, edited, deleted, archived and snoozed messages, reactions, conversations, sync status (#228). `--since <seq>` takes up where a client left, without loss or repeat, `--full` adds the message, and `--type`, `--connector`, `--connection` and `--conversation` filter. It works with a remote store. Not available to hooks nor MCP. See [Watching for changes](docs/commands.md#watching-for-changes).
- **LinkedIn** — `void react <id> --emoji 👍` reacts to a message, and `--remove --emoji 👍` takes the reaction back (#239). It counts in the limits of archives. When LinkedIn cannot take it now, it shows in void at once and `void sync` makes it later, with `remote_pending` and `remote_retry_at` in the result. A reaction taken back before it was sent makes no request. With and without Unipile. Not tried on a real account yet. See docs/connectors.md.
- **LinkedIn** — received reactions are in `metadata.reactions`, with `is_from_me`, and `reply_to_id` names the message that a reply quotes (#239). They come with what void already reads: no more requests.
- **LinkedIn** — `void reply <id> --in-thread` quotes the message (#239).
- **Gmail** — `void gmail unsubscribe <id>` leaves the mailing list that sent a message, with its `List-Unsubscribe` header: a one-click web request (RFC 8058), else an email, else the link to open yourself (#238). It acts only when Gmail verified a signature that covers the header, and only on a public HTTPS server. `--archive-all` archives the list's messages in the inbox, `--dry-run` shows the method. No new login is needed. A hook must list `gmail unsubscribe` in `commands` to use it, even if it has no `commands` today. See docs/commands.md.
- **Gmail** — messages of a mailing list have `metadata.unsubscribe` (`{one_click, url, mailto}`) and `metadata.list_id`, for messages synced from now on (#238).
- **Search** — each result says where the query was found (`matched`: `body`, `sender` or `conversation`) and has a `snippet` with the positions of the matches, in characters (#231).
- **Messages** — every message has `is_from_me` at its top level: `true` when you sent it, from any device, `false` when someone else did, `null` when void does not know (#226). It is in `inbox`, `messages`, `message`, `search`, `gmail search`, `gmail thread`, the MCP tools and the `{message}` of hooks. `metadata.is_from_me` stays as it was. Messages already stored get it too, the next time `void sync` starts. See docs/commands.md.
- **`void me`** — who you are on each connection: `ids` (Slack user id, WhatsApp phone and LID, mail addresses...), `name` and `avatar_url`, read from the store without any network call (#226). Also an MCP tool, `me`, and a hook permission (`--allow-command me`).
- **Search** — `void search` has filters that combine, and then needs no query: `--from`, `--from-me`, `--conversation`, `--since` / `--until`, `--has file|image|link`, `--file-name`, `--archived` / `--inbox`, `--kind`; also `--sort relevance|date` and `--prefix` (search as you type) (#231). The MCP tool `search` has them too. `--from-me` finds the messages with `is_from_me: true`. See docs/commands.md.
- **Messages** — `edited_at` and `deleted_at`, `null` when it did not happen, in the JSON of every message (#233). See [Edited and deleted messages](docs/commands.md#edited-and-deleted-messages).
- **WhatsApp, Telegram, iMessage, LinkedIn (Unipile)** — a message you sent has `delivery`: `{status, at, read_by}`, with the status `sent`, `delivered`, `read` or `failed`, and who read it in WhatsApp groups (#240). It follows messages sent with void or from another device, and changes without a new sync. `delivered` does not mean "not read": the person may have turned read receipts off. void sends no receipt for it. Not tried on real accounts yet. See [Delivery and read status](docs/commands.md#delivery-and-read-status).
- **Messages** — `void edit <id> --message <text>` changes a message you sent, and `void delete <id>` takes it back for everyone, on Slack, WhatsApp and Telegram (#232). `--for-me` deletes it only for you, in Telegram private chats and small groups. When it is too late, or the service does not allow it, the error says so and the stored message does not change. Only for messages void knows as yours. Not tried on real accounts yet. See [Editing and deleting](docs/commands.md#editing-and-deleting-your-messages).
- **Hooks** — `allow_delete` in `[permissions]` (`--allow-delete`) lets a hook delete messages you sent (#232). It is off by default, whatever else the hook may do. `void edit` is guarded like a send.
- **MCP** — a `delete` tool, and `edit` also takes WhatsApp and Telegram messages (#232).
- **Slack** — `void slack emoji` lists the workspace's own emoji with the link to their image, aliases resolved, so that a client can show them in reactions and offer them (#237). `--search` and `--connection` filter, `--standard` lists the standard emoji under every name Slack gives them. The list is read from the store; `void sync` reads it from Slack once a day and when it changes. This needs the user scope `emoji:read`: without it, `void doctor` says how to add it and the rest works as before. See [Custom emoji](docs/connectors.md#custom-emoji).
- **Gmail** — `void gmail draft send <draft-id>` sends a draft as it is in Gmail, with its thread, attachments and formatting, and Gmail removes it from the drafts (#235). `--if-unchanged <message-id>` refuses when the draft was changed since you read it. No new login is needed. For a hook it is a send: it needs `allow_send`, its recipients (To, Cc and Bcc) must be allowed, and a hook that lists `gmail draft` in `commands` does not get it; list `gmail draft send`. See docs/hooks.md.
- **Messages** — `void messages <conversation> --order desc` starts with the last messages, and `--before`, `--after` and `--around <message-id>` page from a message, without duplicate or gap while messages arrive (#230). `pagination` has `has_more_before` and `has_more_after`. The default output keeps its order. Also in the MCP `messages` tool, where `target` is now optional.
- **Threads** — `void messages --thread <message-id>` reads one Slack thread, Gmail thread or post with its comments, and says when it is incomplete (#230). `--live` first completes it from Slack or Gmail; what it adds is stored archived and runs no hook, and hook agents may not use it. The first message of a Slack thread has `reply_count` and `last_reply_at`. See docs/commands.md.
- **Messages** — `void send` and `void reply` take a file from stdin, with `--file - --file-name photo.jpg` and optionally `--file-type image/jpeg`, on Slack, Gmail, WhatsApp, Telegram, LinkedIn and iMessage (#229). It works with a remote store, and no copy is left, on either machine. Agents of hooks and MCP clients cannot use it. See [Files](docs/commands.md#files).
- **Messages** — `--file` can be repeated on `void send` and `void reply` (#229). Slack and Gmail put the files in one message; the other services get one message per file, the text with the first. The result then has `ids` and `messages`; when a message fails after others were sent, `status` is `partial` and the exit code is not 0. The MCP tools take a list in `file`.

### Changed

- **Agent guardrails** — `void calendar delete` needs the permission to send, like `calendar update`: Google e-mails a cancellation to every guest. A hook agent without it is refused, and so is any agent an `allowed_recipients` list applies to.
- **Hooks** — `void hook test` exits with code 1 when the agent fails or is stopped at the time limit; it was 0.
- **Hooks** — `void hook create` refuses the options that do nothing for the trigger, as `edit` does: `--cron` with `new_message`, `--connector` and `--max-message-age-secs` with `schedule`, and `--active-utc-offset` without `--active-days`. They were ignored without a word.
- **MCP, hooks** — a command run for an agent through the MCP `run` tool or from a container is stopped when it prints more than 64 MB. All of it was kept in memory, that of the sync daemon for a container.
- **Send, reply, forward** — `--cc`, `--bcc`, `--signature`, `--signature-from` and `--subject` are an error on services that do not have them (`--subject` is for Gmail and ntfy), before anything is sent. They were ignored and the message left without them. The MCP tools do the same.
- **MCP** — `mute` changes nothing when one of its targets matches no conversation, as `void mute` does; it muted the others.
- **Sync** — checking the pictures of WhatsApp, Reddit and iMessage contacts takes one read of the messages, not one per contact.
- **Slack, Telegram** — the text of messages is no longer written to the log of the daemon, as for WhatsApp. `-v` still shows the beginning of each message.
- **Slack, Telegram, iMessage, LinkedIn** — a message deleted on its service is no longer removed from the store: it stays without its text, files and reactions, with `deleted_at` (#233). It is not in `void inbox` nor in `void search`. An edited message has `edited_at`.
- **Hooks** — a `new_message` run that waits in the queue starts with the current text of its message, and does not start if the message was deleted (#233).
- **Messages** — the size of files is checked against the limit of the service before anything is sent, and the error gives the limit (#229).
- **Gmail** — an attachment has the MIME type of its file name, not `application/octet-stream` (#229).
- **Telegram** — an image over 10 MB is sent as a document, because Telegram refuses it as a photo (#229).
- **Hooks** — a command that sends several messages counts for as many changes in `max_actions` (#229).
- **LinkedIn** — your own direct messages and comments, sent from void, linkedin.com or your phone, no longer run `new_message` hooks (#226). They did, as void could not tell them from those of others.
- **Search** — double quotes in a query make an exact phrase (`'"weekly report"'`); they were ignored (#231).
- **Search** — accents no longer matter when the query is searched in the names of conversations (#231).
- **Messages** — `unread_count` is `null` when void does not know, where it was 0 or a number that no reading elsewhere lowered (#227). Slack, WhatsApp, Telegram and iMessage conversations start at `null` after the update and get a count as they are synced. It is always `null` for GitHub and the feeds.
- **Slack, Telegram** — a mention typed in the text of a message no longer notifies anyone: `<@U…>`, `<!channel>` and `<!subteam^…>` on Slack, `@username` on Telegram, are sent as plain text, with a warning (#236). The text can come from an agent, or be copied from someone else. If you write such markup on purpose, use `--mention` and `--mention-everyone`.
- **Slack** — `void slack edit` is the former spelling of `void edit`. It updates the stored message, and refuses a message that void does not know as yours, such as one stored by an old version (#232).

### Fixed

- **Security** — a network error while checking the Gmail push permission no longer writes the Google access token to the log and to the status that `void doctor` and the MCP `health` tool show. If you use Gmail push and share your logs, delete the old ones.
- **Security** — an error in `config.toml` is reported by line, column and reason: it quoted the faulty line, which can hold a token.
- **Security** — an error in a hook file, or a text where `config.toml` expects something else, no longer quotes the value: `allowed_recipients` can hold the topic of an ntfy connection, which works like a password. The log and `void doctor` showed it.
- **Gmail** — mail that arrives while the computer sleeps, while `void sync` restarts, or just before the hourly inbox refresh now fires `new_message` hooks (still subject to `max_message_age_secs`).
- **Gmail** — a long email whose text could not be downloaded at first (server error, network) is now downloaded at the next poll, instead of keeping its short preview as its text for good.
- **Gmail** — a network failure while reading the changes no longer delays a new email, or the archive of a thread, until the next hourly refresh.
- **Gmail** — an email that could not be read because Google's quota was spent is read at the next poll, instead of waiting for the hourly refresh, which starts no hook.
- **GitHub** — the first notification received after connecting an account with an empty inbox now fires `new_message` hooks.
- **GitHub** — a review request no longer appears twice after GitHub returned only part of the list.
- **GitHub** — archived notifications are marked as done on GitHub even when others cannot be (repository deleted, or an organization the token lost access to).
- **Calendar** — a calendar that was deleted or is no longer shared with you no longer stops the sync and the search of the calendars listed after it in `calendar_ids`.
- **Calendar** — a change made during the first sync of a calendar, or while it is rebuilt after a long stop, is no longer missed.
- **Calendar** — a meeting present in two of your calendars and removed from one of them no longer disappears while the other still has it.
- **Withings** — the history of body measurements no longer fires `new_message` hooks when the first sync failed, for example offline.
- **Circleback** — a meeting older than two weeks whose import failed during the first sync is tried again for two days, instead of staying without its transcript.
- **Hacker News** — with a short `retention_days`, a story still on the front page no longer comes back as new every day.
- **Gmail** — a display name that looks like an address, or that holds an escaped quote and a comma, can no longer change who a message goes to: `"É <victim@z.com>" <x@y.com>` is written with its last address only.
- **Agent guardrails** — an address accepted by `allowed_recipients` is the only one written in the header of the Gmail message. `<other@y.com> <allowed@x.com>` was accepted, with both addresses in it.
- **Agent guardrails** — a Gmail reply of an agent is checked against the addresses it goes to (`Reply-To`, or the recipients of a message you sent), and refused when one is not on `allowed_recipients`. Only the sender was checked, so a mail with a forged `From` and another `Reply-To` could get a reply out. The hook journal shows these addresses.
- **Hooks** — the void commands of an agent use the store of the daemon that started it, also when it runs with `--store`; they used the one of the config file, so their changes were refused or missing from the log. Another `--store`, and `--local-store`, are refused: they put changes out of sight of the hook log and of the recipient list.
- **Hooks** — a command refused because it names another `--store` or `--config` is in the hook log, like the other refused commands.
- **Hooks** — messages that arrive at the same moment, just after a hook was disabled or edited, no longer start the hook as it was before.
- **Hooks** — processes that an agent leaves in the background are killed when it exits. They could go on using void after the run was logged as finished.
- **Hooks** — a hook whose name starts or ends with a space can use `max_actions` and `answer_invitations`: every change was refused.
- **Hooks** — a change to a hook file in the seconds before a scheduled run no longer makes void skip that run, for any hook. A scheduled run that waits for others to end uses the hook as it is when it starts: disabled or edited meanwhile, it ran as before.
- **Hooks** — `void hook enable`, `disable` and `edit` write only what they change: comments and unknown sections of a hand-written hook file are kept. A misspelled `[permission]` vanished with its content, warning included.
- **Doctor** — a hook file that cannot be read (a syntax error, a misspelled key in `[permissions]`) is named with its error and counts as an issue: the hook was left out of the list, and on a terminal nothing said so. An enabled hook whose agent, `[runner]` or active window is invalid is an issue too.
- **Hooks** — a sync daemon that starts while `void hook test` prepares its container no longer removes it.
- **Hooks** — stopping the daemon, or Ctrl+C on `void hook test`, also interrupts a run whose container is being prepared, and the run is logged as interrupted even when the container runtime is slow to answer.
- **Hooks** — the value of a variable given to a container (`env`) is also hidden in the hook log when it has quotes or new lines, such as a JSON key, and in the daemon log when the agent puts it in the name of a host.
- **WhatsApp** — the text sent with a document (`--file` and `--message`) is no longer lost: it is the document's caption. With an audio file, which cannot have one, it follows as a second message.
- **Sync** — when a send, reply, forward or reaction through the daemon fails, the error says why, as it does without the daemon.
- **WhatsApp** — without the daemon, a second send, reply, reaction or download from the same `void mcp` no longer fails with "WhatsApp disconnected before connecting". The connection is closed after each one, so it cannot disturb a daemon started later.
- **WhatsApp** — a quoted reply (`void reply --in-thread`) carries the author and the text of the message it quotes.
- **WhatsApp** — the reactions of messages imported with the history are imported too.
- **WhatsApp** — a note to yourself deleted or edited on the phone is updated in void too when WhatsApp names the conversation by your phone number, and such notes no longer land in a second conversation.
- **WhatsApp** — history received while messages arrive no longer resets the name, date and unread count of a conversation.
- **WhatsApp** — group messages that WhatsApp sends again together with an encryption key are no longer dropped.
- **iMessage** — a reaction with an emoji of your choice is stored with that emoji instead of the word `emoji`.
- **iMessage** — changing a tapback no longer loses the new one when Messages writes the removal of the old one last.
- **iMessage** — `--file` with a relative path sends that file, and a missing file is an error before anything is sent.
- **Downloads** — `void download` of a message with several files fails (`error` set, exit code 1) when one of them could not be downloaded; it reported success, even when none was saved. The other files are still saved.
- **Downloads** — `void download --out -` of a message with several files is an error that asks for `--index`; it created a directory named `-`.
- **MCP** — `archive` refuses `message_ids` together with `before`; it ignored the IDs and archived everything before the date. `connector` without `before`, `send` with both `to` and `conversation`, and `signature_from` without `signature` are errors too, as on the command line.
- **MCP** — `forward` refuses a `comment` for a Telegram message, as `void forward` does; it answered that the message was sent, without the comment.
- **Forward** — a message is only forwarded from the account that received it, as replies are. When that account is no longer in `config.toml` it is an error; void tried another account of the same service.
- **MCP** — `slack_saved` takes `limit`, as the other read tools do; it was ignored.
- **MCP** — `run` returns the rows of a batch where some items failed (`archive`, `snooze`, `message`…), with `error` set; they were text inside `error`.
- **MCP** — errors say what caused them, as on the command line ("failed to stat file x: No such file or directory").
- **MCP** — `health` checks all connections at once and gives up on one after 30 seconds, as `void doctor` does. A service that did not answer could block the tool.
- **Setup** — "Edit config file" accepts an editor with arguments (`EDITOR="code --wait"`), and an editor that fails goes back to the menu instead of ending setup.
- **Hacker News** — `void config get` and `clear` show the real default of `min_score`, 0 (every story). They said 100, which is only what `void setup` suggests.
- **Setup** — a minimum score or a number of days that is not a number is asked again; the suggested value was used without a word.
- **Setup** — on Windows, characters typed with AltGr (`@`, `#`, `\` and others on many keyboards) are no longer dropped.
- **Logs** — `NO_COLOR` and `--no-tui` also remove the colours of log lines on a terminal.
- **Doctor** — a connection repaired by signing in again during `void doctor` is no longer counted as a problem at the end.
- **Setup** — an error while signing in again goes back to the menu instead of ending setup.
- **Setup** — Ctrl+C at a hidden question of `void setup --no-tui` no longer leaves the terminal without echo.
- **Documentation** — the examples of `void send` for WhatsApp and Telegram used a name as recipient: WhatsApp refuses it, and Telegram takes it for a public username, maybe that of a stranger. They now use a number and `--to "#name"`, which sends to the conversation of that name.
- **Connections** — the error for a `--connection` that does not exist names it, instead of saying that no connection of the service is configured.
- **Doctor** — `void doctor` shows the last successful poll of each polled connection, and the error while polls fail, as the documentation said; the MCP tool `health` has them in `last_poll`.
- **Snooze** — a snoozed message older than `retention_days` is no longer deleted before it comes back. A Gmail mail older than 15 days was lost as soon as it was snoozed. It is kept until `retention_days` after its return.
- **Snooze** — deleting a snoozed message on Slack or Telegram removes its snooze from `void snooze list`, and a message whose id changed can be unsnoozed.
- **Setup** — renaming a connection keeps the pictures of its contacts and, for WhatsApp, which ids are the same person: such a contact could get a second conversation.
- **Contacts** — `void contacts` shows the newest name and picture of a contact, not those of an older message.
- **Sync** — `void sync clear --connector` also deletes the snoozes, and the sync position of a connection that has no message left: it did not read its history again.
- **WhatsApp** — a muted conversation stays muted when void merges it with the other one of the same contact.
- **Snooze** — `void snooze` interrupted while it updates the service no longer leaves the message archived without a wake-up.
- **Configuration** — a `config.toml` that is a symbolic link (dotfiles repository) stays one when void changes it; the file it points to is written.
- **Snooze** — a snooze that ends while the daemon does not sync its connection (`--connectors`, broken connection) waits for it. A Gmail thread came back in void only, and was archived again by the next sync.
- **Sync** — a connection that is down when `config.toml` changes is tried again until it works. It was left out until the next change. The same with `--allow-broken`, which no longer skips a broken connection for good. `void sync status` says why a connection does not run.
- **Sync** — a change to `config.toml` made while the daemon starts is applied. It was ignored until the next change.
- **Sync daemon** — lines logged while the log is copied to `<log>.1` are no longer lost.
- **Remote store** — `void config get` and the like show a change made just before with `void config add`, `set`... They showed the former value for up to 5 minutes.
- **Remote store** — `void --store <other> inbox` no longer makes the next commands read the other store, and an archive made while another command refreshes the snapshot shows at once.
- **LinkedIn** — with Unipile, a message or comment that was sent is no longer reported as failed when the answer cannot be read; a timeout or a server error now says that it may have been sent, so that it is not sent twice.
- **LinkedIn** — without Unipile, downloading many old pictures stays within the limits of downloads.
- **LinkedIn** — `void doctor` no longer reports a failure when a long first sync without Unipile reaches void's own hourly or daily limit.
- **LinkedIn** — without Unipile, re-authenticating while the sync runs no longer has the new session refused or replaced by the former cookies, and the sync uses it without a restart.
- **LinkedIn** — without Unipile, pasting cookies that LinkedIn refuses in `void setup` no longer stops a session that still works.
- **LinkedIn** — without Unipile, pending invitations no longer leave the inbox when LinkedIn returns only a part of them once.
- **LinkedIn** — without Unipile, `void inbox` no longer says that LinkedIn changed its API when only the reading of older conversations has to start over.
- **LinkedIn** — without Unipile, a reply to a message request no longer fails to accept it when the sync is updating its files at that moment.
- **LinkedIn** — your own reply or comment, read by the sync after you archived or snoozed the conversation, no longer brings it back in the inbox nor cancels an archive that waits. With and without Unipile.
- **LinkedIn** — the sync no longer archives a conversation on LinkedIn when it could not first check that no new message came.
- **LinkedIn** — without Unipile, one conversation or list that LinkedIn fails to give no longer stops the reading of the others, and a message void does not understand no longer makes it read the whole period again at every poll.
- **LinkedIn** — without Unipile, a conversation with hundreds of messages to read is now read over several hours instead of starting over each hour, and the reading of the history really keeps to half of the requests.
- **LinkedIn** — without Unipile, a post with many answered comments is now read over several hours. It started over each time, used all the requests, delayed new messages and kept invitations and archived conversations from being read.
- **LinkedIn** — without Unipile, a conversation you archive on LinkedIn after void read it now leaves `void inbox` too, within a day, unless it has a message you did not open there. See docs/connectors.md.
- **LinkedIn** — without Unipile, a message that came just before you archived its conversation is no longer lost among the archived ones: it shows in `void inbox`.
- **LinkedIn** — without Unipile, a message that comes in an archived conversation while the sync reads it is no longer archived with it: it shows in `void inbox`.
- **LinkedIn** — without Unipile, `new_message` hooks also run for the new messages of a conversation that void has to read in several goes, for lack of requests.
- **LinkedIn** — without Unipile, one message that void does not understand, in a conversation with hundreds of messages to read, no longer makes the sync read it again each hour without ever ending.
- **LinkedIn** — without Unipile, a first sync with a large `linkedin_backfill_days` no longer starts over each hour, without end with hundreds of conversations. void reads the last 15 days, then listens for new messages while it reads the older ones.
- **LinkedIn** — without Unipile, `void setup` refuses to re-authenticate a connection with another LinkedIn account, which mixed the messages of both in one connection. Add a connection with another name instead.
- **LinkedIn** — without Unipile, after `linkedin_backfill_days` was raised, a new message in an old conversation no longer runs `new_message` hooks for the older messages read with it.
- **LinkedIn** — `new_message` hooks no longer run for the messages and comments you write yourself, nor for the replies of a hook, which could answer itself without end. With and without Unipile.
- **LinkedIn** — without Unipile, `void unarchive` while the sync reads the archived conversations is no longer undone by it.
- **LinkedIn** — without Unipile, `void setup` and a running sync no longer overwrite each other's session when they save it at the same moment.
- **LinkedIn** — without Unipile, a conversation that only holds a message void does not understand no longer pauses all LinkedIn requests for two hours, each day.
- **LinkedIn** — without Unipile, `new_message` hooks no longer miss new messages: those of a conversation new to void that is read in several goes, or that could not be read for a day, and those left for later when the history was read meanwhile.
- **LinkedIn** — without Unipile, messages void does not understand are read again alone, after longer each time (6 hours to two days), instead of the whole conversation with them. The older messages of such a conversation, and its new ones, are now all read.
- **LinkedIn** — without Unipile, the messages of a conversation that was moved to or from the archives on LinkedIn before void read them are no longer missed. void looks at the older conversations of each list once a day, with spare requests only.
- **LinkedIn** — without Unipile, a comment that void does not understand no longer has all the comments of the post read again every two hours.
- **LinkedIn** — without Unipile, when a part of the history cannot be read, void reads the lists again after one day, then two, four and seven, instead of every day.
- **LinkedIn** — without Unipile, a conversation you read on LinkedIn some time after its last message is now read in void too, when it is among the recent ones that each poll lists.
- **LinkedIn** — without Unipile, after `linkedin_backfill_days` was raised, the older messages of a conversation that got a new message or was archived while the history was read are no longer left out.
- **LinkedIn** — without Unipile, a message that came just before a poll is no longer missed when the clock of the computer is late.
- **Slack** — `void setup` asks for the user scope `files:read`, which Slack requires to download files. If your Slack app does not have it, add it and reinstall the app: see [Files](docs/connectors.md#files).
- **Slack** — messages sent while the connection was down (sleep, network change, daemon started offline) are read once Slack is reachable again. The catch-up ran before the network was back, failed, and was not tried again.
- **Telegram** — `void download` goes through the sync daemon when it runs, as for WhatsApp. It opened the same session in a second process, and each could overwrite what the other had saved of it. After an update, restart the daemon (`void sync --restart`).
- **Slack** — a connection that Slack accepts and closes at once is opened again after a growing delay, not twice a second.
- **Slack** — a conversation that Slack refuses to show no longer makes void read all the others four times at each connection.
- **Slack** — messages missed while void was stopped are read even when none is stored, for example in a quiet workspace after `retention_days`.
- **Slack** — hooks run for messages sent during the first import, and for those missed in a new conversation when another one can never be read.
- **Slack** — a message that is edited while void catches up keeps its new text.
- **Slack** — a message without replies that was deleted while void was stopped or offline becomes a deleted message at the next start or reconnection. It stayed in the inbox with its text. A thread deleted meanwhile no longer makes void read its conversation again and again.
- **Slack** — when the daemon started without network, your own messages were taken for those of others until it was restarted, and hooks ran on them.
- **Slack** — `void conversations` moves a channel up as soon as a message arrives, instead of at the next catch-up.
- **Slack, Telegram** — the edit of an old message that is not in void any more no longer brings it back to the inbox, with hooks, as a new message.
- **Slack** — the first reply to a message, sent while the daemon was stopped, is no longer missed. Edits, reactions and deletions of the two days before the last message read are picked up too.
- **Slack** — a file that cannot be downloaded is given up after five attempts, also when its message is synced again in between.
- **Slack** — Slack's sign-in page is no longer saved in place of a file when the app may not read files: `void download` and the daemon say which scope is missing. The pages already saved are removed, and the files downloaded once the scope is there.
- **Slack** — old replies of a thread that is still active no longer come back to the inbox after `retention_days` deleted them, when nothing else was posted in the conversation since.
- **Slack** — when one conversation can never be read, messages received while the daemon was stopped fire hooks again in the others. The first import then never counted as complete, and hooks do not run on it.
- **WhatsApp, Telegram** — a command that sends, or that downloads WhatsApp media, while the daemon restarts its connections (after a change of `config.toml`) waits until they are up, 15 seconds at most, instead of opening the same session a second time, which could disconnect the daemon.
- **Telegram** — messages deleted in a small group are marked as deleted in void also when the number of the group starts with 100.
- **Telegram** — a picture named `IMG_1234.JPG`, in capitals, is sent as a picture and no longer as a document.
- **Telegram** — the profile picture of someone who removed it goes away.
- **Telegram** — text messages that Telegram announces in its short form (private chats and small groups), and those sent with `void send` while the daemon runs, are stored. They were dropped, without a trace in the log.
- **Telegram** — after a long time offline, the messages that Telegram does not send because there are too many are read from the history of each chat: the last 500 per chat and 5,000 in all. They were skipped silently.
- **WhatsApp** — a message edited or deleted by its author is updated in void, in direct chats and groups, yours included (#233). A change is only accepted from the author, or from an admin of the group for a deletion. Not tried on a real account yet.
- **WhatsApp** — a member of a group can no longer replace the stored text of someone else's message by sending one with the same id (#233).
- **Slack, Telegram** — a deletion that arrives before its message is applied when the message arrives, and history read before an edit or a deletion does not bring the old text back (#233). Deleting the first message of a Slack thread is taken into account too.
- **Messages** — `--file` on a service that cannot carry files, such as Reddit, is an error; the file was dropped without a word (#229).
- **MCP** — in remote store mode, a message archived through the `run` tool leaves the `inbox` tool at once. It could stay for 30 seconds.
- **Setup** — "Edit config file" also keeps a `config.toml` that is a symbolic link.
- **Send** — `--to "#name"` finds the conversation even when more than ten others have a name that contains it, and is an error when several conversations of the account have exactly that name: void sent to the most recent one without a word.
- **Sync daemon** — stopping, or applying a change of `config.toml`, no longer waits ten seconds for the check of a service that does not answer.
- **Sync** — `--allow-broken` also starts when every connection fails its check, for example at a boot without network, and syncs each one once it works.
- **Snooze** — a snoozed Slack message that gets a first reply in a thread comes back, at once if the thread is in the inbox. Its snooze ended without it, and the message stayed archived.
- **WhatsApp** — a muted contact whose two conversations are merged stays muted; the next start of the daemon showed it again. `void unmute` works on it too.
- **Snooze** — a snoozed Slack message that moves to a thread no longer leaves a snooze behind for a deleted message of its former group.
- **Config** — when `config.toml` is a symbolic link to a file that is missing (a volume not mounted), void says so instead of replacing the link with a new default file.
- **Setup** — "Edit config file" keeps what the sync daemon wrote in `config.toml` while the editor was open. It put back a former Slack refresh token, which no longer works.
- **Calendar** — in remote store mode, `void calendar list --refresh` lists the days of your time zone, not of the server's.
- **Download** — in remote store mode, `void download` of a message with several files says at once to pass `--index`. It first listed files as saved, in a folder of the server.
- **Doctor** — `void doctor` also shows the last successful poll of each connection in remote store mode.
- **Snooze** — the snoozes of a connection removed from `config.toml` also end when no other connection works.
- **Gmail, Calendar** — when Google refuses an access token before its expiry (revoked, or the clock of the computer is late), the sync daemon renews it at the next poll. It used the same one for up to an hour.

## [1.6.0] - 2026-12-23

### Changed

- **LinkedIn** — an archive, unarchive, snooze or answer to an invitation that LinkedIn cannot take now (limits, pause, session, network or server error) is kept, and `void sync` makes it later (#223). There is no command to run again: the result has `remote_pending: true` and `remote_retry_at` instead of `remote_error`, and the exit code is 0. A new message cancels an archive that waits. `void sync status` and `void doctor` show what waits and what LinkedIn refused. With and without Unipile. See docs/connectors.md.
- **LinkedIn** — without Unipile, archives and answers to invitations use at most half of the hourly and daily limits of messages (10 per hour, 40 per day), so that a reply can still be sent after a cleanup (#223).

### Fixed

- **LinkedIn** — without Unipile, a command and the sync running at the same time could go one request over the limits, or lose a request from the count (#223).

## [1.5.0] - 2026-12-23

### Added

- **Reactions** — `void react <id> --emoji 👍` adds an emoji reaction to a Slack, WhatsApp or Telegram message, in direct chats and groups, and `--remove` takes yours back (#220). The emoji is a character or a short name (`thumbsup`); Slack also takes the workspace's custom emojis. Also an MCP tool, `react`, and a hook permission (`--allow-command react`). On another service it is an error. WhatsApp and Telegram were not tried on a real account yet. See docs/commands.md.
- **Reactions** — `metadata.reactions` of a message says which ones are yours, with `is_from_me`, and on Slack and Telegram who reacted, with `users` (#220). Telegram reactions are now stored.
- **Slack** — reactions added and removed by others are stored as they happen (#220). This needs two more events in your Slack app: see [Reactions](docs/connectors.md#reactions).

### Changed

- **Slack** — `void slack react` updates the stored message, takes an emoji character too, uses the workspace of the message when `--connection` is not given (it used the first one), and succeeds when you had already reacted.

### Fixed

- **WhatsApp, iMessage** — a message synced again no longer loses its reactions.

## [1.4.0] - 2026-12-23

### Added

- **Hooks** — `answer_invitations = ["accept", "ignore"]` in `[permissions]` (`--allow-invitation-answer`) lets a hook answer LinkedIn invitations without letting it send: only the one that started the run, or up to `max_actions` for a schedule (#215). `[hooks] allow_send = false` still forbids it. See docs/hooks.md.
- **Gmail** — `void gmail thread <id> --html` adds the HTML of each message as `html` (`null` when it has none, with `html_error` when it cannot be read), and `content_id` and `inline` to the attachments, to show embedded images (#216). The HTML is not cleaned: isolate it before you show it. See docs/commands.md.

## [1.3.1] - 2026-12-23

### Changed

- **LinkedIn** — an invitation to connect shows the headline of its author, your mutual connections (their number and the one LinkedIn names) and the profile address in `void inbox`, before the note. `void linkedin invitations list` has `mutual_connections` too. Those already stored are completed at the next listing, without more requests. Mutual connections are not available with Unipile.

## [1.3.0] - 2026-12-23

### Added

- **LinkedIn** — invitations to connect you received are in the inbox, with and without Unipile: one conversation each, `metadata.source` is `linkedin_invitation`. `void linkedin invitations list`, `accept` and `ignore` show and answer them; `void archive` stays local. They are kept while pending, and leave the inbox once answered or withdrawn elsewhere (#204). Not tried on a real account yet. See docs/connectors.md.
- **Hooks** — the `conversation` filter accepts `*`: `--conversation "linkedin_*_invitation_*"` selects LinkedIn invitations (#204).
- **ntfy** — new send-only connector for push notifications to your phone, on ntfy.sh or your own server: `void send --via ntfy --message "..."` (#182). `--to` is optional and defaults to the connection's topic, `--subject` is the title, `--at` delays the delivery, and the new `--priority`, `--click` and `--tags` options set the ntfy fields. Hook agents can be allowed to notify you and nobody else. See docs/connectors.md.
- **Hooks** — `new_message` triggers can be filtered by account, sender, conversation, kind of conversation and text (`--connection`, `--from`, `--conversation`, `--kind`, `--match`, or the same keys in `[trigger]`). A message that does not match starts no agent, and `void hook test` says which filter rejected it (#180). See docs/hooks.md.
- **GitHub** — notifications of issues and pull requests assigned to you, that you commented on, or that mention your team are synced too, and those of issues you opened (#170). `reasons` in the connection, or `void config set github reasons ...`, chooses which ones; see docs/connectors.md. Notifications skipped before come back only when they are updated again.
- **Hooks** — `void hook edit <name>` changes the given fields of a hook and keeps the others (enabled state, extra arguments, age limit…), and can rename it without losing its execution log. `void hook create` accepts `--extra-arg` and `--max-message-age-secs` (#181).
- **Archive** — `void unarchive <ids...>` puts archived messages back in the inbox, here and on Gmail and LinkedIn, with the messages of the thread that were archived by the same command. Also an MCP tool (#188).
- **Messages** — `void message <ids...>` reads messages by ID (void ID, external ID or Slack link), archived, snoozed and muted ones included: the objects of `void inbox` plus `conversation_name`, in the order of the arguments (#189).
- **Hooks** — void records what each hook run changes, and what it is refused: `void hook log --id <id>` lists the `actions` (message, connection, recipient, outcome, never the text), `void hook log` counts them. Works for commands and for `void mcp` (#183). Database schema v19: update the server and the client together in remote store mode. See docs/hooks.md.
- **Hooks** — a run shows in `void hook log` as soon as it starts, with a `status`: `running`, `success`, `failed`, `timeout` or `interrupted`. `void hook test` runs are logged too, with the trigger `test` (#183).
- **Hooks** — `[hooks] log_retention_days` drops the prompt and raw output of old runs and keeps their summary and actions four times longer (#183).
- **Hooks** — `[permissions]` in a hook limits what its agent may do through void, commands and MCP tools alike: `commands`, `connections`, `allow_send`, `allowed_recipients` and `max_actions` per run, or `--allow-command`, `--allow-connection`, `--allow-send`, `--allow-recipient` and `--max-actions` on `create` and `edit`. One hook can now send to the recipients it lists without opening sending to all of them. `void hook show` prints the effective permissions and `void doctor` points out enabled hooks that have none (#186). See docs/hooks.md.
- **Hooks** — `[runner] type = "container"` runs a hook's agent in a container (Docker or Podman): no file of the host, no network but the hosts you list, and a `void` command that goes through the void that started the run, which applies the hook's permissions, the send guard and the journal itself. A missing runtime or image fails the hook; it never falls back to the host (#187). `examples/hook-agent` has an image for opencode with a model of OpenRouter. See docs/hooks.md.
- **GitHub** — `void archive` marks the notifications as done on GitHub, and a notification read or marked as done on GitHub is archived in void at the next sync, including those already in the void inbox (#190). `archive_marks_done = false` in the connection turns both off. See docs/connectors.md.
- **iMessage** — `void download` saves the files of a message (`--index`, `--out -` and remote store mode work as for the other services). `--convert jpeg` turns HEIC pictures into JPEG, for browsers that cannot display them. A file that is only in iCloud gives an error that says so (#184).

### Changed

- **Hooks** — agents started by a hook can no longer run `void setup`, `update`, `sync`, `config`, `hook` and `remote`, except their read-only forms (`sync status`, `config get`, `hook list`, `show` and `log`, `remote status`), nor use another `--config` than the daemon's. void also refuses everything to an agent whose hook it cannot find (#186).
- **Hooks** — an explicit `[hooks] allow_send = false` now forbids sending to every hook, including those that allow it themselves; leave it out to let hooks decide (#186).
- **Hooks** — `void hook log` lists the newest execution first (it was last) and leaves out `input_prompt` and `raw_output`: add `--full` to get them, or use `--id`. `--before <id>` gives the next page (#183).
- **Doctor** — the "has not run while new messages kept arriving" check only counts messages the hook should have run for: not your own, nor those of muted conversations, nor old messages of a history import.

### Fixed

- **Hooks** — when the agent program is missing, `void hook test` and the hook log name it and the `PATH` that was searched, instead of `No such file or directory` (#183).
- **Hooks** — Ctrl+C on `void hook test` stops the agent too.
- **iMessage** — stickers and link previews are no longer listed as attachments of a message; messages already stored are corrected at the next `void sync` (#184).
- **Sync daemon** — stops within seconds: requests of Calendar, Telegram, WhatsApp and Slack no longer hold it back, nor does a stop asked while connectors restart after a change of `config.toml`, which was ignored. What is still running after 5 seconds is named in the log, and a stuck connector is aborted after 10 (#185).
- **Sync daemon** — `void sync stop` succeeds when launchd or systemd starts another daemon at once, and gives its PID, instead of reporting "still running after SIGKILL". `void sync restart` and `void update` let the supervisor start the new daemon instead of failing on a second one. See docs/deployment.md (#185).
- **LinkedIn (beta, without Unipile)** — unanswered message requests are all stored, whatever their age, and are not deleted by `retention_days` while they wait: those older than `linkedin_backfill_days` were left out without a word. They have `message_request: true` in the `metadata` of the conversation and of its messages. The sync log says how many other conversations were left out (#205).
- **LinkedIn** — raising `linkedin_backfill_days` after the first sync reads the missing period, with and without Unipile, keeping the session and without running hooks (#205). See docs/connectors.md.
- **Hooks** — `--active-utc-offset` accepts negative values (`-5`).
- **Gmail** — a sender whose quoted display name contains `<` no longer has part of that name stored as their address.
- **LinkedIn (beta, without Unipile)** — `void archive` and `void snooze` now archive the conversation on LinkedIn too, and the end of a snooze puts it back in the inbox there. Before, it was only archived in void.
- **GitHub** — more than 50 pending notifications are all read: only the first page was, and the rest was lost (#172). The first sync reads the 500 most recent ones. Notifications skipped by earlier versions come back only when they are updated again.
- **GitHub** — `void setup`, `void doctor` and the sync log warn when notifications are missing because the token is not authorized for an organization using SSO; a 403 for that reason shows the address to open (#169). See docs/connectors.md.

## [1.2.0] - 2026-12-23

### Added

- **LinkedIn** — **beta** connection without Unipile: messages and their files, both ways, the "Other" and archived conversations, and the comments on your posts, with replies. `void setup` guides you to paste a request copied from your browser, and "Re-authenticate a connection" replaces an expired session. It uses LinkedIn's private web API, which LinkedIn does not allow and may restrict your account for; requests and sent messages are spaced and capped per hour and per day, and stop when LinkedIn limits or refuses them. Every response is checked, and `void inbox` and `void doctor` warn when LinkedIn changed its API. See docs/connectors.md.
- **Setup, doctor, update** — a new terminal interface: lists to move in with the arrow keys, fields that show what you type (dots for tokens), Esc to go back, one page per step, checks that fill in live, and an animated logo. `--no-tui` or `VOID_NO_TUI=1` brings back plain text and line-based questions; output that is not a terminal is unchanged.

### Changed

- **Sync daemon** — uses less memory: two worker threads instead of one per CPU core (`TOKIO_WORKER_THREADS` still sets the number).

## [1.1.0] - 2026-12-23

### Added

- **WhatsApp** — messages carry the sender's profile picture in `sender_avatar_url`, and conversations the contact's or group's in `metadata.avatar_url` (#168). Pictures are fetched in the background by `void sync`, a few at a time, and their links, which expire, are renewed; a changed picture shows within 3 days.
- **Avatars** — GitHub (user or repository owner), Reddit (author), iMessage (picture from the macOS Contacts app) and Telegram (sender and chat) messages also fill `sender_avatar_url`; GitHub, iMessage one-to-one and Telegram conversations fill `metadata.avatar_url`.
- **Avatars** — `void avatar <reference> --out <path>` saves a picture kept in the store. iMessage and Telegram give no link to a picture, so their `avatar_url` is a `void-avatar:...` reference instead of a URL. Database schema v17: update the server and the client together in remote store mode.
- **iMessage** — conversations and senders show the name saved in the macOS Contacts app instead of the phone number or email address. Messages already stored are renamed, and changes in Contacts are picked up while `void sync` runs. Your own messages are shown as sent by "me" instead of by the recipient. Uses the Full Disk Access already needed for Messages.

### Changed

- **Hacker News** — each story is its own conversation, named after the story, instead of a message of one "Hacker News" conversation (#163). Stories already stored are moved at the first poll and keep their ids and their archived, saved and snoozed state. A feed muted with `void mute` stays muted; to mute all stories, add `hackernews_<connection id>_feed` to `ignore_conversations`.
- **Setup** — "Re-authenticate a connection" checks new Slack or GitHub tokens before saving them, so a refused token no longer replaces the stored one.
- **Retention** — mail still in the Gmail inbox is kept past `retention_days`: it was deleted every day, then downloaded again by the hourly inbox refresh. Calendar events are deleted from the store a year after they ended (they stay in Google Calendar).
- **Sync daemon** — the log is limited to 20 MB: past that it is copied to `<log>.1` and emptied, whether the daemon was started with `--daemon` or by launchd/systemd with an append-mode log file (macOS and Linux). Log files no longer contain colour codes.

### Fixed

- **WhatsApp** — a change of `config.toml` no longer makes the daemon report that "another client took over this WhatsApp session", nor cuts WhatsApp for a minute: the previous connection is closed before the new one opens (#167).
- **iMessage** — the first send leaves 2 minutes, instead of 30 seconds, to answer the macOS prompt that lets void control Messages. The prompt disappeared with the failed send.
- **GitHub** — `void setup` and `void doctor` check that the token can read notifications and say to create a classic one when it cannot; a fine-grained token was accepted, then every sync failed with a 403. "Re-authenticate a connection" now asks for a new GitHub token (#164).
- **WhatsApp** — a change of `config.toml`, or a restart of the connector after an error, no longer keeps the previous client in memory with its session database connections.
- **Sync daemon** — `void.db-wal` no longer stays as large as the database after a start.
- **Slack** — downloaded files are deleted when their message is deleted in Slack, or edited to remove them. A file shared twice is kept while one of the messages is.
- **Gmail** — the refresh of a large inbox stores messages as they arrive instead of holding them all in memory, and no longer delays a config reload.
- **Hooks** — a process left behind by an agent no longer keeps the reading of its output running; at most 2 MB of output is kept per run.
- **Sync daemon** — what is remembered for deleted items no longer accumulates: Reddit threads, LinkedIn posts, Circleback meetings, Google News results of a failing search, profile pictures, and everything of a removed connection.
- **Telegram** — profile pictures are downloaded once per person, with a limited queue that stops with the connection.

## [1.0.1] - 2026-12-23

### Fixed

- **Slack / Telegram** — upgrading no longer fails to convert stored message ids when another connector is syncing at the same time ("slack message id migration failed … database is locked"). In 1.0.0 this could store recent messages a second time and bring archived ones back to the inbox; those duplicates are merged at the next start of `void sync`, keeping what was archived, saved or snoozed.
- **WhatsApp** — `void send` / `void reply` to a contact WhatsApp identifies by LID is addressed to their phone number when it is known, so the message should also show in WhatsApp on your own phone (#162).
- **Doctor** — `void doctor` and `void remote status` no longer report a running remote sync daemon as stopped.

## [1.0.0] - 2026-12-23

First stable release.

### Added

- **Doctor** — `void doctor` and the MCP `health` tool show push health: Gmail IMAP IDLE connected / disconnected (flagged after 15 minutes) / missing scope (flagged) / off, saved by the daemon in the store; Calendar channels verified / due for renewal / expired (flagged while the daemon runs) / off. The `health` tool gains a `push` field for Gmail and Calendar connections.
- **Config** — `void config get|set|clear` know the push settings: Gmail `push` (`imap_idle`/`off`) and `push_poll_interval_secs`, Calendar `push_url` and `push_listen`, checked as the connectors check them (an unknown push mode, a non-HTTPS `push_url`, a `push_url` without `push_listen`, a listen value that is not `host:port` are refused). A `push_listen` alone is now accepted (push stays off until `push_url` is set), so the two can be set one after the other. Agents (MCP, hooks) cannot change `push`, `push_url` or `push_listen`.
- **Calendar** — opt-in push notifications for a daemon reachable from the internet (remote-store server behind a reverse proxy with HTTPS): with `push_url` (public HTTPS URL) and `push_listen` (local address, e.g. `127.0.0.1:8787`) on a Calendar connection, the daemon registers a Google `events.watch` channel per calendar (random id and token, renewed before expiry), accepts only notifications carrying a live channel's id and token, and syncs that calendar within seconds. Polling continues as a fallback, every 15 minutes once Google has reached every channel. Off by default. See [docs/deployment.md](docs/deployment.md#calendar-push-notifications-optional).
- **Gmail** — opt-in instant new mail: with `push = "imap_idle"` on a Gmail connection, `void sync` keeps an IMAP IDLE connection to Gmail and syncs through the Gmail API as soon as Gmail reports a change, instead of waiting for the next 30 s poll. The API poll keeps running as a safety net, slowed to `push_poll_interval_secs` (default 300 s) while IDLE is connected; a dropped connection is rebuilt with backoff, followed by one catch-up sync. Push needs the full-access `https://mail.google.com/` permission, which `void setup` requests only when you answer yes to "Enable instant push?"; a connection whose token lacks it logs "re-run `void setup` to enable push" and keeps polling. Off by default: nothing changes for existing connections.
- **Calendar** — `void calendar list --refresh` (MCP `calendar` tool: `refresh: true`) asks Google Calendar for changes before reading, one request per calendar, so the answer does not wait for the next background poll. A failed refresh prints a warning and shows the stored events.
- **Download** — `void download <id> --out <path> [--index N]` saves a message's media or attachments whatever its connector (Slack, Gmail, WhatsApp, Telegram, LinkedIn), with the message's own connection by default. It replaces `void slack|whatsapp|telegram|linkedin download` and `void gmail attachment`, which keep working as hidden aliases; `void gmail|slack|telegram forward` are likewise hidden aliases of `void forward`.
- **Settings** — `void config get|set|add|remove|clear <connection> <key> [values...]` changes the settings of any connection (Hacker News, Google News, Reddit, GitHub, Circleback, Withings, Calendar) without editing `config.toml`. `<connection>` is a connection id, or a connector name when it has a single connection. It replaces `void hn`, `void gn` and `void reddit`, which keep working as hidden aliases (now with `--connection <id>`).
- **Inbox** — `void snooze <ids...> --until <time>` hides messages from the inbox until a given time, and `void unsnooze <ids...>` brings them back now (#151). Snoozing archives the message with its context group, as `void archive` does (Gmail: the `INBOX` label is removed). The sync daemon brings it back when the time passes, putting the Gmail `INBOX` label back, or earlier when a new message arrives in the group. `--until` takes `HH:MM`, `YYYY-MM-DD HH:MM`, `YYYY-MM-DD`, a Unix timestamp, `tomorrow`, weekday names and durations (`30m`, `3h`, `2d`, `1w`) in local time; in remote store mode the client resolves it before proxying. `void snooze --list` prints active snoozes. `void inbox` rows now carry `snoozed_until` and `resurfaced_at` (null unless set).

### Changed

- **LinkedIn** — a poll no longer re-reads the comments of a post whose comment count did not change since its last full read; every post is still read in full at least every `[sync] linkedin_full_comment_walk_hours` (default 6, `0` = every poll), because Unipile does not say whether that count includes replies. A poll with nothing new now costs a few requests instead of one per commented post.
- **Calendar** — a Calendar connection keeps its OAuth token in `<store>/<id>-calendar-token.json` instead of `<id>-token.json`, the Gmail file name: a Gmail and a Calendar connection with the same id no longer overwrite each other's token. The existing token is copied to the new name on first use, or when the connection is renamed in `void setup` before that (the old file is left for Gmail); re-run `void setup` for the Calendar connection if it was sharing a Gmail token.
- **Gmail** — `void gmail search` and `void gmail thread` print messages in one shape: each message of a thread now also carries `threadId`, like search results; only the thread view adds `body`. Other field names are unchanged.
- **Calendar** — `void calendar list` (and the MCP `calendar` tool) no longer cut a range at 200 events silently: the output has a `pagination` block (`total_elements`, `has_more`), and `-n`/`--limit` (MCP `size`) and `--page` fetch the rest. The MCP tool's `week: true` now honours `connection` / `connector`.
- **WhatsApp** — `void download <id> --out <file>` streams WhatsApp media to the file (through a private part file renamed once complete) instead of holding it in memory, base64-encoded, in both the daemon and the CLI. `--out -` still writes the bytes to stdout.
- **Sync daemon** — while `void sync` runs, `void send`, `reply` and `forward` (and the MCP tools) go through the daemon's connection for every connector it runs, not only WhatsApp. Telegram no longer opens a second MTProto connection on the same session file for each command, and the daemon's own Telegram operations reuse its sync connection. A connection the daemon does not run is used directly, as before.
- **MCP** — the read tools (`inbox`, `conversations`, `messages`, `search`, `contacts`, `channels`, `calendar`) take the same parameter definitions as the CLI commands, so their defaults cannot drift. Parameter names and defaults are unchanged; each parameter now carries the CLI's description, `limit` is accepted as a synonym of `size`, and `calendar` accepts `connector` as `void calendar list` does. `void conversations --all`, which had no effect, is hidden from `--help` (still accepted).
- **MCP** — the write tools (`send`, `reply`, `forward`, `edit`, `archive`, `mute`) take the same parameter definitions as `void send`, `void reply`, `void forward`, `void slack edit`, `void archive` and `void mute`. Parameter names, types, defaults and required fields are unchanged; each parameter now carries the CLI's description, and `cc`/`bcc` also accept an array of addresses besides the comma-separated string.
- **MCP** — the `send` and `reply` tools return the same `data` as `void send` / `void reply` (`id`, `status`, `scheduled_at` as RFC 3339), and keep `message_id` for existing clients. `scheduled_at` was a Unix timestamp in the tools.
- **Config** — `void config set|add|remove|clear` (and the old `void hn|gn|reddit …` spellings) no longer print "Restart `void sync` for changes to take effect": the running daemon applies the change by itself within a few seconds.
- **Command tree** — the CLI follows one tree (see "Command tree" in docs/commands.md): `void sync start|stop|restart|status|clear`, `void config` for connector settings, `void download` and `void forward` for every connector, `void mute|unmute`, `void calendar list`, `void gmail draft list`. Every former spelling (`sync --daemon`, `hn` / `gn` / `reddit`, `slack|telegram|gmail forward`, `slack|whatsapp|telegram|linkedin download`, `mute --unmute`, `calendar week`, `gmail drafts`, `--size`, `--body`, ...) still works as a hidden alias; the WhatsApp, Telegram, LinkedIn, Hacker News, Google News and Reddit command groups no longer appear in `void --help`.
- **Help** — `--no-context` is no longer listed in the help of every command: only `inbox`, `messages` and `search` use it, and their descriptions mention it. It is still accepted anywhere on the command line.
- **Calendar** — listing is an explicit subcommand, `void calendar list [--day | --from/--to | --week] [--connection]`; `void calendar --day …` and `void calendar week` keep working (hidden). `void calendar week` now honours `--connection` through `list --week`, list flags given before another subcommand (`void calendar --from X week`) are refused instead of being ignored, and `calendar respond --status` is checked by the parser (`accepted`, `declined`, `tentative`, listed in `--help`). `hook create --trigger` is checked by the parser too (`new_message`, `schedule`, listed in `--help`; `new-message`, `message` and `cron` still work): an unknown trigger exits with status 2 instead of 1. The meaningless `calendar --connector` is hidden.
- **Mute / snooze** — `void unmute <targets...>`, `void mute list` and `void snooze list` replace the flags `mute --unmute`, `mute --list` and `snooze --list` (still accepted, hidden). `mute --migrate-legacy` is hidden: the import runs automatically. Contradictory flags such as `mute --list --unmute foo` are refused instead of silently printing the list.
- **Flags** — one spelling per concept, the old ones kept as hidden aliases: `-n`/`--limit` for result limits (`--size` on `inbox`, `conversations`, `messages`, `search`, `contacts`, `channels`, `slack saved`; `--max` on `gmail search` / `gmail drafts`), `--message` for `gmail draft create/update` (`--body`), `--to` for `slack schedule` (`--channel`) and `slack open` (`--users`). List flags (`--cc`, `--bcc` on `send` / `reply` / `forward`, `calendar --attendees`, `slack open --to`) can be repeated as well as comma-separated, and empty entries are dropped (`--users "U1,"` sent an empty user id to Slack). `send --via` accepts the connector aliases (`gm`, `wa`, ...) and rejects an unknown connector before running.
- **Sync** — `void sync` has subcommands: `start [--daemon]`, `stop`, `restart`, `status`, `clear [--connector <type>]`. The flags `--status`, `--stop`, `--daemon`, `--restart`, `--clear`, `--clear-connector` keep working (hidden), but contradictory combinations are now refused: `void sync --stop --clear` used to stop and silently skip the clear, `--status --stop --clear --daemon` only printed the status. Connector names given to `--connectors` / `--clear-connector` are validated (an unknown one was ignored).
- **Output** — every command prints the same pretty-printed envelope on stdout. `send`, `reply`, `forward`, `slack schedule`, `slack forward` and `telegram forward` now print `{"data": {"id", "status", "scheduled_at"}}` (they printed only a sentence on stderr, so a script could not capture the id of the message it sent); downloads print `{"path", "bytes"}`; `slack react`, `slack edit` and `calendar delete` print what they changed. `void slack open` prints `{"data": {"channel_id": …}}` instead of the bare channel id. `void mute` / `mute --list` are pretty-printed like every other command (they were one compact line). `void sync status`, `void hook show` and `void hook log --id` now print the same envelope as the other commands: their object is under `data` (field names unchanged; scripts reading `.daemon` now read `.data.daemon`), and `void hook list` / `hook log` add the `"error": null` key.
- **Dates and times** — every date/time flag now uses one parser, in local time: `snooze --until`, `send` / `reply` / `slack schedule --at`, `calendar create` / `update --start` / `--end`, `calendar availability --from` / `--to`, `calendar --day`, `messages --since` / `--until` and `archive --before`. All accept `HH:MM`, `YYYY-MM-DD[ HH:MM]`, `YYYY-MM-DDTHH:MM`, RFC 3339, `today` / `tomorrow` / `yesterday`, weekdays, durations (`3h`, `2d`) and Unix seconds, so `send --at tomorrow` and `calendar create --start "fri 14:00"` now work. `messages --since/--until` and `archive --before` cut at local midnight instead of UTC midnight. A time skipped by a daylight-saving change is reported as "does not exist" (it used to say "ambiguous"), a repeated one resolves to the first occurrence. `--at` and `--until` refuse values in the past or more than five years ahead, and a 13-digit (millisecond) timestamp is refused instead of being read as seconds; huge durations such as `99999999999999999d` are an error instead of a crash.
- **Circleback, Withings** — the first sync no longer downloads more history than `[sync] retention_days` keeps (default 15 days): `backfill_days` (default 365) is capped at it. The year of meetings or health data it fetched was deleted by the retention job within a day. Set `retention_days = 0` to keep everything and get the full backfill.
- **Archive / snooze / unsnooze / mute** — when an item fails, the command now exits with status 1 and the envelope's top-level `error` says so (`"1 of 3 item(s) failed"`; `"… not updated on the remote service"` when the local change worked but Gmail or Slack refused it). The per-item rows are still printed on stdout, with the real reason (`ambiguous id`, a database error) instead of always "message not found", and a `remote_error` text next to `remote_synced: false`. A remote archive or unarchive always uses the message's own connection, never another account of the same type. `void mute` prints the same pretty JSON as the other commands.
- **Sync** — the sync daemon applies `config.toml` changes without a restart. It looks at the file every 2 seconds: mute lists apply in place, `retention_days` at the next prune, and a change to the connections or to `[sync]` (a connection added by `void setup`, new `void hn` / `gn` / `reddit` keywords, a poll interval) restarts the connectors in-process while the daemon keeps its lock. "Restart `void sync`" after a config change is no longer needed. A connection that fails its health check after an edit is logged and skipped instead of stopping the daemon; an edit that does not parse is ignored.
- **Build** — the release workflow verifies the tag before building: it must look like `X.Y.Z`, match the `Cargo.toml` version, and point at a commit whose CI run passed, and `cargo test --locked` must pass on it. Release binaries are built with `--locked` and without a build cache, only the job that publishes the release holds a write token, every action is pinned to a commit SHA, the tag input never reaches a shell script directly, and a re-run can no longer replace the binaries of a published version. `scripts/check.sh` / `check.ps1` now run the same `--all` / `--locked` commands as CI.
- **Slack** — attachments that are not images, video or audio get `media_type: "document"`, like Telegram, WhatsApp and LinkedIn, instead of `"file"`. Messages stored before keep `"file"`.
- **Gmail** — the shared Gmail rate limiter counts Google quota units instead of requests, using Google's published per-user limit (6,000 units per minute; void uses 80 %). A full message read costs 60 units and a history poll 2, so cheap calls are no longer throttled like expensive ones, and a burst of full thread reads can no longer exceed the quota.
- **Gmail** — the sync daemon keeps one HTTP connection, one rate-limiter store handle and the current access token between polls instead of rebuilding them (new TLS handshake, store re-open with migrations, token file read) every 30 seconds. With `gmail_poll_interval_secs` above 60 the "woke from sleep" full inbox refresh no longer runs on every ordinary tick (the threshold is now three poll periods), missed ticks are not fired back to back after a long refresh, and unknown inbox messages are fetched several at a time.
- **Gmail** — for five minutes after new mail arrives, the sync daemon polls every 15 s instead of every `gmail_poll_interval_secs` (never slower than configured), so replies in an active conversation arrive sooner.
- **iMessage** — the first sync imports only the last `backfill_days` days of Messages history (connection setting, default 15) instead of the whole store in one uninterruptible pass. Each batch of 500 rows runs off the async runtime and `void sync --stop` / Ctrl+C is honoured between batches.
- **WhatsApp** — the daemon's RPC socket moved from `/tmp/void-wa-<hash>.sock` to `<store>/whatsapp-rpc.sock` (or a per-user 0700 directory when the store path is too long for a socket). It is created owner-only (0600), the daemon refuses connections from other users, the CLI refuses a socket it does not own, and the name uses a fixed SHA-256 hash instead of `DefaultHasher`. Restart `void sync` after upgrading so the CLI finds the daemon at the new path.
- **iMessage** — tapbacks are folded into the `reactions` of the message they target instead of being stored as messages (which bumped the conversation and fired hooks). Attachments are read: the message gets a `media_type`, an `attachments` list in its metadata and a `📎 <name>` body instead of an invisible U+FFFC character. Inline replies set `reply_to_id`. Edited and unsent messages are refreshed. The never-updated `date_delivered` / `date_read` metadata fields are gone.
- **iMessage** — new messages are synced as soon as Messages writes them: the connector watches `~/Library/Messages` (FSEvents) and runs a pass on each change of `chat.db` or its WAL. `imessage_poll_interval_secs` (default 60 s) remains as a fallback for missed events and when the folder cannot be watched.
- **Dependencies** — updated `rusqlite` to 0.43, `tokio-tungstenite` to 0.30 and `rmcp` to 3.16, along with routine minor and patch updates. `serde_json` 1.0.157 and `url` 2.5.9 clear RUSTSEC-2026-0592, RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659.

### Fixed

- **Calendar** — `void calendar list` (and the MCP `calendar` tool) no longer drops an event that starts in the last second of the requested range: the end of the window was shortened by one second for a store comparison that is now half-open.
- **Sync** — storing a message whose connector id is already used by a message of another conversation no longer overwrites that message's text and metadata (a silent merge that lost one of the two); the stored message is kept and a warning is logged.
- **Slack** — `void send --file` / `void reply --file` stream the file from disk instead of reading it into memory first (up to Slack's 1 GB limit).
- **Slack / Telegram** — the first Slack backfill (7 days), Slack saved-for-later sync and the Telegram dialog backfill no longer fire `new_message` hooks for the history they store, and messages you sent yourself are flagged `is_from_me` (Slack: your user from `auth.test`; Telegram: outgoing messages) so hooks skip them. Messages caught up after a disconnect still fire hooks, within each hook's `max_message_age_secs`.
- **Telegram** — `void forward --comment` (and `void telegram forward --comment`) on a Telegram message is refused with a hint to send the note separately; the comment used to be accepted and silently dropped.
- **Read commands** — a huge `-n` (`void conversations -n 9223372036854775807`) no longer crashes: `-n`/`--limit` accepts 1 to 10000 and `--page` 1 or more, checked by the parser (exit code 2), and the page count can no longer overflow.
- **Help** — connector lists in `--help` are generated from the connectors actually built in: `void --help` names all of them (it said "WhatsApp, Telegram, Slack, Gmail, and Google Calendar"), and `sync --connectors`, `sync clear --connector` and `send --via` list every connector (they missed GitHub, iMessage, LinkedIn, Withings, Telegram, ...). `archive --connector` keeps its own description ("Restrict --before to one connector") instead of the generic filter text.
- **Slack** — `void slack download` of a message with several files can no longer write outside `--out`: the sender-chosen file name is reduced to its last component with unusual characters replaced (`../../evil` is saved as `<out>/0_evil`), and the destination is checked to be inside `--out`.
- **Mute** — `void mute <name>` no longer mutes every conversation whose name contains the text. An exact name (case-insensitive) wins, a partial name must match a single conversation, and an ambiguous one fails with the candidates (pass `--all-matches` to mute them all). A target that matches nothing fails the command (exit 1) before anything is changed, instead of printing `"error": "not found"` with exit 0. DMs older than the 500 most recent conversations can be muted by name. The same applies to `--unmute` and to the MCP `mute` tool (ambiguous names are refused).
- **Telegram** — `void telegram download` finds the message: it passed the message number as the chat id (or chat `0` when the connection id contains `_`), so the download failed for every message. The chat id now comes from the conversation, the message's own Telegram connection is used unless `--connection` is given, and an id that cannot be read is an error instead of `0`.
- **Hacker News / Google News / Reddit settings** — a second connection of the same type can be edited (`--connection <id>`; with two connections and no `--connection` the command now asks which one instead of silently editing the first), removing or adding a keyword ignores case (`remove Rust` removes a hand-written `"Rust"`), `void gn when` only accepts a recency window such as `24h` or `7d` (a typo like `7days` was stored and silently changed the search), and the values are checked with the connector's own validation before the config is written.
- **Hacker News / Google News / Reddit settings** — `keywords add|remove|set` and `subreddits add|remove|set` require a value: `void hn keywords set` with a forgotten argument used to delete every keyword, and `add` / `remove` without one reported success. Values can be several arguments (`void hn keywords add rust ai`) as well as comma-separated, and `keywords clear` empties the list explicitly.
- **Calendar** — `void calendar --from/--to` treat both days as included: `--from 2026-12-31 --to 2026-12-31` lists that day (it returned nothing), `--to` no longer drops its own day, `--from` alone lists that day instead of an empty range when it is in the future, and `--to` before `--from` is an error.
- **Input validation** — an invalid date or an unknown connector is rejected before the command runs (exit code 2), the same way for every command: `messages --since/--until`, `calendar --day/--from/--to`, `calendar search/create/update/availability`, `archive --before`, `send/reply --at`, `snooze --until`, and `--connector` on `inbox`, `conversations`, `search`, `contacts`, `channels`, `mute`, `calendar` and `archive`. Before, `void messages <id> --since garbage` silently returned the unfiltered conversation and `void calendar --from 10/01/2027` returned today's events. `void messages <unknown-id>` now fails with "Conversation not found" instead of printing an empty page, and `void archive <ids> --connector X` is refused (the flag only applies to `--before`).
- **Remote store** — local times are resolved on your machine before a command is run on the remote host, whose time zone may differ: `send` / `reply` / `slack schedule --at`, `calendar create` / `update --start` / `--end`, `calendar search` / `availability --from` / `--to` and `archive --before` (previously only `snooze --until`). With a laptop in Paris and a store on a UTC server, `--at 14:00` used to post at 14:00 UTC and `calendar create --start "2026-03-31 17:00"` created (and e-mailed) the event two hours late.
- **Calendar** — `void calendar search --from/--to` use local days (they were UTC), `--to` includes its whole day, and an invalid date is an error instead of being silently dropped.
- **Google News** — article messages no longer end with a line like `Title&nbsp;&nbsp;Source` that repeats the title and source: HTML entities are decoded, a snippet with nothing new is dropped, and a `<` in the text no longer cuts the rest of it. Two articles whose ids differ only by `-` versus `_` are both stored.
- **Withings** — measure type 168 is no longer shown as "Visceral fat": following the Withings Getmeas reference, 168 is shown as "Extracellular water" (kg), 169 as "Intracellular water" (kg) and 170, now requested too, as "Visceral fat".
- **Withings** — times in measurement, sleep, workout, heart and device messages are shown in local time with their UTC offset (`2026-09-10 08:13 +02:00`) instead of UTC without saying so, and the day-based streams also ask for tomorrow's UTC date so the local "today" is read as soon as it starts east of UTC.
- **LinkedIn** — `void reply <chat message> --file <path>` sends the attachment instead of failing with "LinkedIn post comment replies do not support file attachments yet"; only replies to post comments refuse files.
- **LinkedIn** — a profile lookup that fails once (rate limit, timeout) no longer shows the person as an `ACoAAB…` id until the daemon restarts: failed lookups are not cached, and a message stored that way gets the real name when it is listed again. Each poll asks for the account's own profile once per daemon run instead of every time, and re-reads the replies of a post comment only when its reply count changed.
- **GitHub** — polling is cheaper and more robust: the notifications request is conditional (`If-Modified-Since`, a free `304` when nothing changed), GitHub's `X-Poll-Interval` is honoured when it asks for a longer interval than `github_poll_interval_secs`, a failing review-request search (rate limit, more than 1,000 results) no longer prevents the notification sync, and a rate-limit error says when the limit resets.
- **Reddit** — with commenting enabled, a poll only downloads the comments of a post whose comment count changed (it re-read every matching hot post, one request and a 1.1 s pause each), and waits for Reddit's rate-limit window when `X-Ratelimit-Remaining` runs out. The post-body copy in a post's thread no longer fires a second `new_message` hook for the same post.
- **Circleback** — stopping the daemon during the first sync no longer loses the meetings it had not reached: the next sync walks the history again instead of looking back only 14 days.
- **Withings** — a stream (activity, sleep, workouts, heart) whose first backfill failed (rate limit, network) is backfilled again on the next poll instead of only reading the last seven days from then on. Existing connections re-read their backfill window once after the upgrade, without firing hooks.
- **Reddit** — after the Mac slept, every Reddit poll could fail with `401` for hours: the access token's expiry was measured on a clock that stops during sleep. The expiry is now wall-clock time, and a token Reddit rejects is replaced and the request sent again once.
- **Withings** — device rows (battery, last session) no longer come back to the inbox as new, un-archived messages after the retention job deleted them, and no longer fire `new_message` hooks again. A device row is dated when first stored instead of by the device's last session.
- **GitHub** — a second mention or pull-request comment in the same issue or PR now reaches the inbox (and fires hooks). GitHub reports every update of a thread under the same notification id, and only the first one was kept. A review requested again on a PR you already reviewed is also a new message.
- **Hooks** — the first sync of a LinkedIn, Reddit, GitHub, Circleback, Hacker News, Google News or Withings connection (the history backfill, or the feed as it already is) no longer fires `new_message` hooks; only items that arrive after it do.
- **Circleback** — a meeting now fires one `new_message` hook (its notes) instead of one per action-item list and per transcript turn (hundreds for a one-hour meeting). The transcript is stored as messages of about five minutes of recording (`[mm:ss] Speaker: text` lines) instead of one message per spoken turn, which keeps `void search` hits located in the meeting with ~20 times fewer rows. Transcripts already imported keep their per-turn messages.
- **LinkedIn** — a poll that fails or is stopped half-way through the chat list no longer loses the unread messages of the chats it had not reached. The next poll used to start from the newest stored message (which could come from a chat synced just before the failure, or from a post comment); it now starts from the beginning of the last complete pass, minus five minutes.
- **Feeds** — a GitHub review request, Google News article, Reddit post or comment, or LinkedIn post comment that is still listed by the service no longer comes back as a new message (firing `new_message` hooks and returning to the inbox un-archived) every day after the retention job deleted it. Each connector remembers the ids it already stored. GitHub review requests are now dated when first seen instead of by the pull request's last update.
- **Feeds** — Hacker News, Google News, Reddit and Withings keep storing new items after the daily retention job removed their empty feed conversation. The conversation was created only at daemon start, so once retention deleted it every later insert failed (foreign key) and nothing was ingested until the daemon was restarted.
- **Feeds** — the seven poll-based connectors (LinkedIn, Reddit, GitHub, Circleback, Hacker News, Google News, Withings) run on one shared polling loop. A `<connector>_poll_interval_secs` of `0` no longer panics the connector (intervals below 10 s are raised to 10 s), stopping the daemon interrupts a poll in flight, failed polls back off (up to 30 minutes) instead of retrying at the normal rate, a rejected GitHub token / Circleback key / Unipile key or a dead Withings grant stops the connector with an error shown by `void sync --status`, and `void doctor` shows the last successful poll and the last error. Hacker News, Reddit and Google News no longer print "sync was idle, catching up" on every hourly poll, and LinkedIn runs its cheap incremental sync between polls instead of a full catch-up every time.
- **Feeds** — the LinkedIn, Reddit, GitHub, Circleback, Hacker News, Google News and Withings connectors now give up on a request after 10 s without a connection or 60 s in total (they had no timeout, so one stalled connection froze the connector until the daemon was restarted), retry `429` and `5xx` answers on reads with backoff and a capped `Retry-After`, and quote at most 512 characters of an error page in logs. Sends (LinkedIn messages, Reddit comments) are never retried. GitHub requests now carry the `void/<version>` User-Agent.
- **Agent guardrails** — `void calendar respond --comment …` is guarded like `calendar update`: Google e-mails the response and its comment to every guest (including the organizer who sent the invitation), so a hook agent needs `[hooks] allow_send = true` and an allow-list refuses it. A response without a comment is not affected.
- **Mute** — `void mute` and the MCP `mute` tool no longer report `"is_muted": true` for a conversation whose connection is not in `config.toml` (nothing was changed): that row now carries an `error`. The MCP `mute` tool refuses to run in remote store mode, like the other write tools, instead of claiming success against the client profile; use `run` with `["mute", …]` there.
- **Sync** — the store directory created by `void sync` is owner-only (`0700`) and the daemon log `void-sync.log` is written `0600` (an existing log is tightened at the next start). They were created with the default umask (`0755` / `0644`), so other local users could read the log and list the store.
- **Snooze** — `void snooze --list`, the daemon's snooze wake-up and `void messages <slack link>` look up the stored message id exactly. When a snoozed message had been deleted, the suffix match could list (or unarchive in Gmail) another message whose id ended the same way.
- **Config** — `void doctor` reports unknown sections and keys, typos and wrong types in `config.toml` (`[!!] Config: hooks.alow_send: …`), and the sync daemon writes the same list to its log at start-up and whenever the file changes. Before, `gmail_poll_intervall_secs = 5` or `retention_days = "x"` silently fell back to the default and doctor said the config was fine.
- **WhatsApp** — `void send --via whatsapp` and `void reply` work while a sync daemon runs that does not serve that WhatsApp connection (started with `--connectors slack,gmail`, or the connection was skipped by `--allow-broken`): when the daemon has no WhatsApp endpoint or does not know the connection, the message is sent directly instead of failing with "failed to connect to WhatsApp RPC socket". A connection skipped by `--allow-broken` is no longer registered with the daemon, so sends no longer answer "not ready" forever.
- **Slack scheduling** — `void send --at` and `void reply --at` no longer drop options silently. `--file`, `--subject`, `--cc` and `--bcc` with `--at` are refused (Slack schedules text only) instead of scheduling the message without its attachment; `--conversation <id>` and `--to '#channel'` are resolved as for an immediate send; and a scheduled reply goes into the thread only with `--in-thread`, as an immediate reply does (it was always threaded). Scheduled messages use the connection's normal Slack client.
- **Sync** — `void sync --daemon` waits until the background process is really up (lock taken, connections checked) before printing "Sync daemon started". When the daemon dies during start-up (no connections, a broken connection without `--allow-broken`, another daemon running, …) it now exits non-zero and prints the end of the log, instead of reporting success with an already-dead PID. A start that takes longer than 90 s is reported as "still starting".
- **Sync** — `void --store <dir> sync --daemon` runs the daemon on `<dir>`. The store was not passed to the background process, which synced into (and, with `--clear`, deleted) the store named in `config.toml`, while its log went to `<dir>` and `void --store <dir> sync --stop` / `--status` could not see it.
- **MCP** — `void mcp` follows `config.toml` while it runs. The named tools (`send`, `reply`, `forward`, `edit`, `inbox`, …) used the configuration loaded when the client started the server, often days earlier: a newly set `[mcp] allowed_recipients` was enforced by `run` children but not by the in-process tools, and new connections were invisible. The configuration is now re-read when the file changes, and in remote store mode the snapshot is re-checked at most every 30 seconds instead of never.
- **Agent guardrails** — an empty `VOID_HOOK` (`VOID_HOOK= void send …`) no longer turns the hook send guard off: the variable counts as soon as it is set. `docs/hooks.md` now says that an agent with a generic shell can still unset it, and how to restrict the tool allow-list.
- **MCP** — the `run` tool only allows `void sync --status` among the sync forms and refuses `void update` and `void remote update`. A prompt-injected agent could start a foreground `void sync` (the call never returned and its process kept the store lock, so `void sync --daemon` later failed), stop the daemon with `--stop`, delete the database with `--clear`, or replace the binary. Commands now run without blocking other tool calls and are killed after `timeout_secs` (new tool parameter, default 120 s, at most 600 s) or when the client cancels the call.
- **MCP** — the `run` tool no longer refuses legitimate commands whose values are `mcp`, `setup`, `hook` or `sync` (`["search","hook"]`, `send … --message mcp`). It used to scan every token for those words; the arguments are now parsed with the CLI's own definition and the decision is made on the parsed command. `--help` / `--version` pass through.
- **MCP** — the `run` tool works in remote store mode. It passed the client's snapshot cache directory as `--store`, which a remote-mode child reads as the store path on the server: proxied commands ran against an empty database in a junk directory there (`reply` said "Message not found", Gmail and WhatsApp found no token or session) and reads fell back to a stale snapshot. The child now gets `--store` only when you gave one to `void mcp`.
- **Mute** — `void mute` and `void mute --unmute` (and the MCP `mute` tool) are no longer undone by a running sync daemon within two minutes (#159; this replaces the per-tick reload merged in #160). The daemon used to re-apply the `ignore_conversations` list it read at start-up every 120 s. It now follows `config.toml` (changes are picked up within about 2 seconds, hand edits included) and mutes a new conversation that matches a pattern when it is first stored, instead of leaving it in the inbox until the next 120 s pass; the periodic re-scan of every conversation is gone.
- **Agent guardrails** — downloads made by an agent (the MCP `run` tool, or a hook agent with `VOID_HOOK` set) can only go to stdout (`--out -`) or to a new file under `<store>/downloads/` or the temporary directory. A prompt-injected agent could use `gmail attachment … --out ~/.config/void/hooks/x.toml` (or any other download command) to plant a hook that runs any program, or overwrite `config.toml`; existing files, `..` escapes, symlinked directories and the config and hooks directories are now refused. A human at a terminal can still write anywhere.
- **Agent guardrails** — `void calendar create --attendees …` and `void calendar update` are now outbound actions for the hook and MCP guards: Google e-mails the guests an invitation or update carrying the agent-chosen title and description, so a hook agent without `[hooks] allow_send = true` is refused, `--attendees` is checked against `[hooks]` / `[mcp] allowed_recipients`, and `calendar update` (whose guests are not known locally) is refused when an allow-list applies. The same rules are applied before proxying in remote store mode.
- **Send / reply** — `void reply` (and the MCP `reply` tool) sends from the account that received the message, and `void send --conversation <id>` from the account the conversation belongs to. With two WhatsApp, Telegram, Slack or Gmail connections they used the first connection of the type, so a reply could leave from the wrong number or fail with the wrong token. A `--connection` that contradicts the conversation is refused, a reply whose connection is no longer configured fails instead of using another account, and `--to '#name'` looks the channel up in the chosen workspace only. `void whatsapp download` defaults to the message's own account.
- **Setup** — renaming a connection in `void setup` moves its session and token files to the names the connector actually opens (`whatsapp-<new>.db`, `telegram-<new>.json`, `<new>-withings-token.json`, `<new>-token.json`), with their SQLite side files. Before, a string replace on the file name turned `whatsapp-whatsapp.db` into `perso-perso.db` and the pairing was lost. The new name is validated first (letters, digits and `. _ @ + -`, not already used by another connection), the rename is refused while the sync daemon runs or when a destination file exists, and a failed file move puts everything back.
- **Setup** — "Edit config file" in `void setup` no longer loses the configuration when the edit leaves a syntax error. The editor now works on a private copy that replaces `config.toml` only if it parses; otherwise the parse error is shown and you can edit again or discard the edit. Before, an unparseable file was read as an empty config and the next menu action overwrote it, deleting every connection and token.
- **Update** — `void update` recognises a Homebrew install on macOS again and tells you to run `brew upgrade void`; `void doctor` suggests the same. macOS reports the executable through Homebrew's `bin/void` symlink, so the Cellar check never matched and the update replaced Homebrew's symlink with a plain file. The update now resolves symlinks first and, for a symlinked non-Homebrew install, replaces the real file instead of the link.
- **Update** — `void update` unpacks the download in a private directory (random name, mode `0700`) next to the installed binary instead of `/tmp/void-update-<pid>`, which another local user could create in advance and use to swap the binary before it was installed. The directory is removed on every exit path.
- **Update** — `void update` no longer leaves the sync daemon stopped when the install fails. It now writes the new binary next to the installed one and runs `--version` on it before stopping the daemon, so an unwritable install directory or a broken download aborts with the daemon still running. The daemon is restarted on every path, with the `--connectors`, `--allow-broken` and `--verbose` it was started with, and only when one was really running (a stale `LOCK` file no longer counts). On Windows a failed copy puts the previous `void.exe` back.
- **Update** — `void update` refuses to install a release that has no `checksums.txt` (it used to print a warning and install the unverified binary). Release archives now carry a build provenance attestation (`gh attestation verify <archive> --repo MaximeGaudin/void`), and the release workflow can sign `checksums.txt` with an Ed25519 key that `void update` verifies once its public key is pinned (see SECURITY.md, "Release signing").
- **Status** — bare `void` no longer crashes when a recent message has an accented letter, emoji or other multi-byte character around its 47th byte. Previews are cut at 50 characters instead of 50 bytes, and line breaks in a body no longer break the one-line layout.
- **Prompts** — end of input (`< /dev/null`, a closed pipe, Ctrl-D) is no longer taken as an answer. `void setup` stops with "stdin closed" instead of looping forever on its menu, and a `[Y/n]` question no longer counts as "yes". `void update` run without a terminal now requires `-y` instead of installing unconfirmed, and `void doctor` without a terminal reports failing connections without starting a re-authentication.
- **Setup** — choosing "Replace with new configuration" no longer deletes the existing connection when the new setup is skipped or fails: the old connection stays until the new one is complete, then takes its place. The full wizard saves the config after each connector and reports a failing connector (rejected token, network error) instead of aborting and losing the connectors already set up. An empty answer to a required question (Reddit client ID, GitHub token, Unipile API key, ...) now skips that connector instead of stopping the wizard.
- **Setup** — connection names are validated. The wizard proposes `gmail-2` when `gmail` is taken instead of silently creating a second `gmail` (which shared the first account's token file and sync state), and asks again for a name that is already used by any connection, contains `/`, starts with `.` or uses characters other than letters, digits and `. _ @ + -`. `void doctor` reports duplicate or unsafe ids in a hand-edited config.
- **Gmail** — `void gmail draft create/update --reply-to`, `void gmail thread`, `label`, `batch-modify`, `attachment` and `url` accept the ids printed by `void inbox` / `void messages` (`<connection>-<gmail id>`) as well as bare Gmail ids. `--reply-to` used to send `gmail-19c9...` to the API when the connection id was not an e-mail address (the wizard's default `gmail`), or `company.com-19c9...` for a hyphenated domain; the other subcommands did not strip the prefix at all.
- **Build from source** — `scripts/build-install.sh` and `build-install.ps1` restart the sync daemon after installing when it was running, with the options it was running with (`--config`, `--store`, `--connectors`, `--allow-broken`, `--verbose`, read from its command line; plain `void sync start --daemon` when they cannot be read) — they used to stop it and leave it off —, stop it only once the new binary is built and staged, build with `--locked` from the repository root whatever the current directory, find the binary in `CARGO_TARGET_DIR` / `build.target-dir`, and no longer fail after a successful install when `void doctor` reports an unhealthy connection.
- **Setup** — tokens, API keys and client secrets are typed without echo in `void setup` (Unix terminals), and re-authenticating Slack shows a masked hint (`xoxp-…ab12`) instead of printing the stored tokens in full as prompt defaults, where they ended up in scrollback, screen shares and session logs.
- **Setup** — "Remove a connection" asks you to type the connection name to confirm, then offers to delete its stored credentials/session files (`<id>-token.json`, `whatsapp-<id>.db`, `telegram-<id>.json`, ...) and its synced messages, conversations, events and sync state. Before, a mistyped number removed the entry at once, and a still-valid refresh token and the mailbox copy stayed on disk and were silently reused by a later connection with the same name.
- **Doctor** — `void doctor` checks the database of the store selected by `--store` (the one every other command and the daemon use) instead of the config's default path, and no longer creates an empty `void.db` there; a store without a database yet is reported as `[--] Database not created yet`.
- **Doctor** — a schedule or new-message hook created recently is no longer reported as "missed scheduled run" / stale (and no longer makes `void doctor --non-interactive`, and so `scripts/build-install.sh`, fail): a hook that never ran is judged from its file's modification time and shown as `[--] never ran yet; first run due …` until its first slot passes. Connection health checks run concurrently with a 30-second timeout each, so one unreachable service no longer delays the whole report, and the database statistics (here and in bare `void`) are counted with SQL instead of loading up to 10,000 rows, which also removes the silent cap at 10,000 conversations.
- **Reddit setup** — the local OAuth callback listener keeps waiting for the real redirect instead of giving up on the first connection (a browser pre-connect, a `/favicon.ico` request or a stale tab used to make it fall back to copy-paste while the redirect then hit a closed port), and reads the request until the end of its headers. A pasted redirect URL ending in Reddit's `#_` fragment is accepted.
- **Gmail** — `void gmail label` and `void gmail batch-modify` ignore empty entries in `--add` / `--remove` (`--add "STARRED,"` sent an empty label id, and `--add ""` passed the "specify at least --add or --remove" check).
- **Update** — a release-candidate build (`0.13.0-rc1`) is now told when the final `0.13.0` is out, and version strings with a `v` prefix or only two components (`1.2`) are compared correctly. `checksums.txt` entries written as `./<file>` are recognised.
- **Hooks** — `void hook log --hook <name>` and `--id <n>` look in the whole log instead of the newest `--limit` rows of all hooks, so a daily hook's runs no longer vanish behind a busy `new_message` hook. `--hook` matches the hook name (as `void hook show` does: `"Slack Triage"` finds `slack-triage`) and falls back to a case-insensitive substring when no name matches.
- **Hooks** — a run whose agent exits 0 but reports `is_error: true` (or an API error status) in its result is logged as failed instead of successful. When the result record carries no text (e.g. the turn limit was reached), the summary in `void hook log` is the agent's last message instead of its first.
- **Hooks** — active-window edge cases. A hand-edited window with an invalid time (`24:30`, `8h`) or a `utc_offset_hours` outside -14..14 made the hook active all day (or silently used UTC); it is now reported when hooks load and never runs. The default end (`23:59`, now `24:00`) no longer leaves the hook off during the last minute of the day. The after-midnight part of an overnight window belongs to the day it started (a Mon–Fri `22:00`–`06:00` window now covers Saturday 02:00 and no longer Monday 02:00). `start` equal to `end` means all day instead of never.
- **Inbox** — the sync daemon no longer polls snoozes every 30 s. It sleeps until the earliest snooze is due (so an item comes back on time instead of up to 30 s late), re-checks at once when a message arrives in a snoozed thread, and otherwise looks again every 5 minutes for snoozes set from another process. A snooze whose Gmail unarchive keeps failing is retried with back-off (30 s doubling to 1 h) and, after 8 failures, brought back locally with an error in the log instead of being retried every 30 s forever.
- **Hooks** — each hook agent gets the command line its own CLI accepts instead of Claude's flags, which made every run of a non-Claude hook fail: `codex` runs as `codex exec --json --skip-git-repo-check -` and `gemini` as `gemini --output-format json`, both with the prompt on stdin, and their final answer and errors are read from their own JSON output. `cursor-agent` and `opencode` are no longer accepted by bare name (their documented headless mode takes the prompt only as an argument); `void hook create` says so and points to the wrapper-script route documented in `docs/hooks.md`. `claude` and absolute paths are unchanged, except that an absolute path named `codex` or `gemini` now gets that agent's command line.
- **Hooks** — the expanded prompt is written to the agent's stdin instead of being passed as a `-p` argument. Message content no longer shows in the process list for other local users, and messages over 128 KiB (Linux) no longer fail with "Argument list too long". A wrapper script used as `agent` must now read the prompt from stdin.
- **Hooks** — scheduled hooks no longer fire late by the time a laptop spent asleep (a 08:00 run computed at 23:00 and suspended overnight ran at 16:00). The scheduler re-reads the wall clock at least every 30 s; a slot missed while asleep runs on wake-up if it is less than an hour late and is skipped otherwise.
- **Hooks** — cron schedules are evaluated in the machine's local time zone, like active windows, instead of UTC. The documented "morning digest" (`0 8 * * mon-fri`) ran at 09:00 or 10:00 in Paris and at midnight in San Francisco; it now runs at 08:00 local time. `void hook create` prints the next run, and `void doctor` checks missed slots with the same rule.
- **Hooks** — the sync daemon follows the hooks directory: `void hook create`, `enable`, `disable`, `delete`, `void hook push` and hand edits take effect without restarting it (the next message for `new_message` hooks, within about 10 seconds for schedules). `void hook disable` used to report "disabled" while the daemon kept running the hook, and a daemon started with no hooks never picked up new ones.
- **Hooks** — `void hook enable`, `disable` and `delete` change the file the hook was loaded from. For a hand-named file (`triage.toml` holding `name = "Email triage"`) they used to write or look for `email-triage.toml` instead, leaving the original hook enabled while reporting success. `void hook create` refuses a name already in use (new `--force` replaces it) and a name with no letter or digit (which produced an invisible `.toml` file); hook files are written owner-only. Hooks are listed in file-name order.
- **Sync** — the single-instance lock is now an OS advisory lock on `<store>/LOCK`, held for the daemon's lifetime and released by the kernel on any exit. Two `void sync` started together can no longer both run, an exiting instance can no longer delete another's lock, and a `LOCK` file left by a crash or `kill -9` no longer blocks `void sync --daemon` or makes `void`, `void doctor`, `void update` and `void sync --status` report a dead daemon as running. Checking whether the daemon runs no longer scans the process table (about 0.3 s per WhatsApp send, snooze or status call), and `void sync --stop` never signals a process that does not hold the lock.
- **Sync** — the daemon no longer abandons a connector after 10 quick failures (about 20 minutes offline, e.g. Gmail started without network), after a panic, or when its sync loop ends on its own. Every connector, and the WhatsApp RPC endpoint, is restarted with back-off (5 s doubling to 5 min, with jitter) for as long as the daemon runs. Each connection's state is written to the `supervisor_status` sync state (`starting`, `running since …`, `failing since … (N consecutive failure(s), retry in Ns): <error>`, `stopped`), which `void sync --status` shows.
- **Hooks** — `new_message` hooks no longer fire for history backfills, for the account's own messages (including a hook agent's own replies) or for muted conversations. A message older than the hook's `max_message_age_secs` (new hook-file setting, default 3600 s, `0` = any age) when it is stored is not an event. Pending runs wait in a queue of at most 100 (the oldest is dropped and logged when it is full) instead of one task per message, and the active window is checked again when a queued run starts. Connectors can store messages with `void_core::hooks::without_hooks` to mark an import as backfill.
- **Hooks** — a hung agent no longer blocks hooks forever. Each run has a wall-clock limit (`timeout_secs` in the hook file, `--timeout-secs` on `void hook create`, default 600 s, `0` = none); on expiry the agent and every process it started are killed and the run is logged as failed. Stopping the sync daemon kills running agents and records them instead of waiting for them (and leaving them orphaned after `void sync --stop`).
- **Slack** — two messages posted in different channels with the same timestamp (`ts`, unique only per channel) no longer merge: the second one used to overwrite the first one's text in the first channel. It is now skipped with a warning in the log.
- **Telegram** — the docs now explain that the built-in `api_id` / `api_hash` were not registered for void and how to use your own (they already replace the built-in pair when set in the connection config); the sync daemon logs a warning at start while the built-in pair is in use.
- **Telegram** — every Telegram command now closes its connection when it fails (an unknown recipient, a flood wait, a missing message used to leave the connection and its task running in long-lived processes such as `void mcp`), and has a time limit (2 minutes, 30 minutes when a file is transferred, 30 seconds for `void doctor`) instead of waiting for the OS TCP timeout on a dead network.
- **Slack** — event-subscription auto-repair adds the four message events it needs to the app manifest instead of replacing the whole `user_events` list, so events you subscribed to yourself (for example `reaction_added`) are no longer removed at every start.
- **Slack** — a Web API response that does not match what void expects is reported with the field that failed (instead of "Slack returned ok=true but no data"), and one reaction, file or user missing a non-essential field no longer discards the whole page.
- **Slack** — attachments no longer hold up real-time messages: a live message is stored (and its hook fires) first, and its files are downloaded in the background. Downloads stream to disk instead of being held in memory, get a deadline scaled to the file size instead of the 60 s limit that made large files fail every time, skip files over 1 GB (`download_skip_reason: "too_large"`) and give up after 5 failed attempts (`"failed"`) instead of retrying after every catch-up. `void send --file` uploads also get a size-scaled deadline instead of 60 s.
- **Slack** — the sync daemon's file cache sanitises Slack file names (chosen by whoever uploaded the file) before using them in a path: only the last path component is kept, characters outside `A-Z a-z 0-9 . _ - space` become `_`, and the result always lands directly in `<store>/files/slack-<connection>/`. A name with `/` or `..` used to make the write fail, so the file was downloaded again on every catch-up. `void_slack::connector::safe_file_name` is public for the CLI download commands.
- **Slack** — a stalled App Manifest call (`tooling.tokens.rotate`, `apps.manifest.export` / `update`) can no longer keep Slack sync from starting or from reconnecting: those calls now have connect/request timeouts, the whole check is limited to 90 s, and it runs alongside the socket instead of before it.
- **Slack** — network resilience: read-only Web API calls are retried after a dropped connection or timeout (writes are not, to avoid duplicates); a `Retry-After` wait is capped at 120 s and stopping the daemon interrupts it; the Socket Mode WebSocket handshake times out after 15 s; reconnecting backs off from 5 s to 5 minutes instead of retrying every 5 s forever; and a rejected app token (`invalid_auth`, `token_revoked`…) stops the connector with an error pointing to `void setup`, so `void sync --status` and the engine's backoff see it.
- **Slack** — `void forward` of a message inside a thread no longer fails with "Original message not found", and thread replies saved for later now show in `void slack saved`. Looking up one message falls back to `conversations.replies` when channel history does not contain it.
- **Slack** — saved-for-later sync reads every page of `search.messages` (it sends `cursor=*` and also follows page numbers when Slack answers in page mode), so items past the first 100 are no longer marked as not saved. An incomplete crawl (a failed page, a saved item that could not be fetched, a lookup error) no longer un-saves anything.
- **Slack** — backfill and catch-up skip public channels you are not a member of (`is_member: false`). They used to read every public channel of the workspace, storing a week of channels you never joined (and firing `new_message` hooks for them), while real-time delivery only covered your own conversations.
- **Slack** — messages edited or deleted in Slack are now updated or removed locally, from the `message_changed` / `message_deleted` events the socket already receives. Before, the first version stayed in the inbox, in search and in what hooks read. An edit does not fire `new_message` hooks again.
- **Slack** — messages received live are mapped by the same code as history, so a message gets the same row whichever way it arrived: private channels are `channel_kind: "private_channel"` (not `channel`/`group_dm`), `is_private` and `thread_ts` are present on both paths, attachment-only messages and `thread_broadcast` replies are kept on both, and live messages join the 1-hour context group of the previous message (which also keeps re-fetched messages in the group they were archived with). Conversations store Slack's channel flags in their metadata.
- **Slack** — the user directory is shared by the live socket, catch-up and saved-items sync and crawled at most once a day, instead of three full `users.list` crawls at start and two per reconnect. A sender missing from it is looked up with `users.info`, so a failed first crawl no longer leaves every live message with a raw user id as sender name until the daemon restarts; `user_change` and `team_join` events update it: the sync start-up manifest repair now subscribes the app to them when it holds the `users:read` user scope (and leaves them out if Slack refuses).
- **Telegram** — messages deleted in Telegram are now removed locally (from the inbox, search and what hooks read). Edits update the message without moving the chat to the top or marking it unread, the unread count counts messages instead of flipping between 0 and 1, and a message from a peer without a name no longer erases the chat's stored name.
- **Telegram** — the dialog backfill (one history request per chat) only runs until it has completed once; later starts rely on the update stream's own catch-up, which already replays what was missed. A chat that fails no longer stops the backfill of every chat after it, and a message delivered live during the walk no longer hides that chat's older history. Conversations get Telegram's own unread count and keep their known name when the dialog has none.
- **Telegram** — a session file that cannot be parsed is moved aside as `telegram-<connection>.json.corrupt-<time>` instead of being silently overwritten with an empty session (which destroyed the login), and one that cannot be read is reported as an error. Session files written by another version with extra or missing fields now load.
- **Telegram** — the session file (auth keys, peer cache, update state) is written at most every 10 seconds while updates arrive, plus once on shutdown, instead of being rewritten and fsynced after every incoming message; the write runs off the async runtime.
- **Telegram** — a message that could not be stored (database locked by another command, disk full) is no longer skipped for good. The write is retried; if it still fails, the sync stops without saving the update state, so the message is replayed when the connector restarts.
- **Telegram** — the update loop no longer spins on a dead stream. A session terminated from another device (RPC 401) or a stopped connection runner now ends the sync with an error that tells you to run `void setup`, so the sync engine restarts it with backoff and reports it; other stream errors are retried with an exponential backoff (1 s to 60 s) and the update state is no longer written after an error.
- **Slack** — message ids now include the channel (`external_id` `<channel>:<ts>`, row id `<connection>-<channel>-<ts>`). A Slack `ts` is only unique inside its channel, so two channels could share a message id. Existing rows are rewritten once when the sync daemon starts; old ids (`<connection>-<ts>`) are still accepted by `reply`, `forward`, `archive`, `slack react` / `edit` and the other commands that take a message id.
- **Telegram** — message ids now include the chat (`telegram_<connection>_<chat>_<message>`, row id `<connection>-<chat>-<message>`). Channels and supergroups number their messages from 1 each, so two chats could share a message id: the second message overwrote the first one's text in the first chat, fired no hook, and stopped that chat's backfill early. Existing rows are rewritten once when the sync daemon starts, then the history of every chat back to the `retention_days` cutoff (at most 10,000 messages per chat) is read once more from Telegram, without firing hooks: messages that had overwritten each other are stored again under their own ids, and a row that held another chat's message gets its real content back.
- **Slack** — after a disconnect (Slack refresh, network error, wake from sleep) the Socket Mode connection is reopened right away and the catch-up of missed messages runs alongside it, instead of keeping real-time delivery and hooks down until a full sequential re-poll of the workspace finished. The catch-up no longer skips conversations by their `updated` field, which tracks settings changes, not new messages, and did not filter anything.
- **Slack** — the rotated App Configuration refresh token is saved to `config.toml` as soon as `tooling.tokens.rotate` returns, before the manifest export and update. A failure in those two calls used to discard the new token while Slack had already invalidated the old one, which silently disabled event-subscription auto-repair until `void setup` was re-run. A failed save is reported on the status line and the token is kept in memory; `void doctor` now reports a refresh token Slack rejects instead of only checking that one is present.
- **Slack** — replies posted while void was offline in a thread started before the catch-up window are now caught up. Catch-up re-reads, with `conversations.replies` from the conversation's cursor, every thread stored locally with activity in the last 7 days; before, only threads whose parent fell inside the window were read, so such replies were never stored and no hook fired.
- **Slack** — catch-up keeps a cursor per conversation (`hist:<channel>` in `sync_state`) instead of one workspace-wide "newest message" watermark. A conversation whose history failed or was interrupted is fetched again from its own cursor on the next sync, instead of losing its gap once another conversation received a newer message. History is paginated to the end (the 10-page cap that dropped the oldest part of a large gap is gone), and the first backfill is only recorded as done when every conversation succeeded.
- **WhatsApp** — messages sent with `void send` / `void reply` are now stored (#153). WhatsApp never echoes a device's own sends back to it, so they never came back through sync and vanished from `void messages`, `void search` and `void inbox`. After a confirmed send the connector stores the message under its conversation, with the send's id, the account's own LID as sender and `reply_to_id` for a quote reply. Both the sync daemon and a send without the daemon record it; notes-to-self land in the "Message yourself" thread.
- **Gmail** — `void reply` sends with the original message's `threadId`, so the reply sits in the same thread of the sender's mailbox instead of a new one (#154). `References` now carries the original's `References` chain followed by its `Message-ID`, as drafts already did.
- **Remote store** — binary downloads to stdout are no longer corrupted (#155). The proxy relayed the remote command's stdout through a lossy UTF-8 decode, turning every non-UTF-8 byte into `U+FFFD`; it now relays raw bytes. Download commands take `--out -` or `--out /dev/stdout` to stream to stdout: in remote mode the bytes come back on the proxied command's stdout instead of being staged into a file. `--out=<path>` is handled like `--out <path>`.
- **Search** — `void search` honours `--size` and `--page` when the query also matches a conversation name. Before, every message of every conversation whose name contained the query was appended to each page (a channel called `general` returned its whole history for `void search general --size 10`), and `total` counted messages matching both ways twice.
- **Setup** — renaming a connection in `void setup` now renames it everywhere in the database, in one transaction: calendar events, snoozes, hook logs, thread (`context_id`) and reply ids, and connector external ids that embed the connection name (Telegram, Reddit, LinkedIn, ...). Before, events were duplicated on the next sync, threads split in two, some connectors failed to sync with a `UNIQUE` or `FOREIGN KEY` error, and a failure half-way left the database half-renamed. Only the connection-name part of an id is rewritten (renaming `red` no longer turns `red-reddit` into `r2-r2dit`), and renaming onto a name that already has data is refused.
- **Database** — schema migrations run in one transaction. A crash, or the daemon and a command starting together on an old database, could leave a migration half-applied and the database unopenable (`duplicate column name`) until repaired by hand. Opening a database written by a newer version of void now fails with a clear message instead of writing to a schema it does not know.
- **Messages** — a message or conversation id given to `void reply`, `archive`, `snooze`, `messages` and the other commands that take one now resolves to the exact id first. Before, `tg-100` could pick `perso-tg-100` of another account, and `%` or `_` in an id acted as wildcards. A short id (`100`) still works when it matches one message; when it matches several, the command fails with an "ambiguous" error listing two candidates instead of picking one at random.
- **Retention** — the `retention_days` prune also deletes hook logs older than the cutoff and snoozes left without messages. Hook logs keep the triggering message and the agent's full output, so they kept message content past retention and grew without bound.
- **Inbox** — the `context` attached to an inbox, search or message row holds the 50 most recent messages of its thread, oldest first. It held the 50 oldest, so in a long Slack or Gmail thread or a Telegram chat it missed the message being shown and everything recent.
- **Security** — the message database is owner-only: opening it sets the store directory to `0700` and `void.db`, `void.db-wal` and `void.db-shm` to `0600`, including databases created by earlier versions with `0644`. Before, any local user of a shared host could read every synced message and hook log.
- **Listings** — `--connection <id>` on `inbox`, `messages`, `search`, `contacts`, `channels`, `conversations`, `calendar` and `slack saved` matches that connection only when `<id>` is a connection ID: `--connection work` no longer returns the rows of `homework`. A value that is not a connection ID still matches as a substring. `%` and `_` in `--connection` and in `contacts` / `channels` `--search` are matched literally instead of as wildcards.
- **Slack** — a message with several files whose first file was cached but a later one failed to download is retried on the next sync. The pending-download check looked for the text `local_path` anywhere in the message metadata, so one cached file hid the others forever.
- **Messages** — re-syncing a message (edit, reaction, history window) keeps the local file-cache state (`local_path`, `download_skipped`) of its attachments, and no longer erases a known sender name when the connector does not send one. Before, the cached file was forgotten: downloaded again, and left on disk by the retention prune.
- **Remote store** — the read snapshot is consistent while the server daemon writes. It used to copy `void.db`, `-wal` and `-shm` one by one over the file local readers had open, which could give "database disk image is malformed" or half a transaction. The server now makes a copy with the SQLite backup API (`sqlite3` or `python3` needed there), streamed back in one SSH session, checked and renamed into place; a snapshot older than the local schema is refused with an update hint.
- **Config** — commands that write `config.toml` (`void mute`, `void hn/gn/reddit …`, `void setup`, the daemon's Slack token rotation) no longer delete its comments, reorder `[sync]`, pin default values or drop sections they do not know. Only the changed keys are edited (with `toml_edit`), under a lock on `config.toml.lock`, and each writer applies its own change to the current file, so a concurrent change (a rotated Slack refresh token) is not reverted. A config that does not parse is no longer overwritten, and concurrent writes no longer share one temporary file.
- **Config** — `<connector>_poll_interval_secs = 0` no longer panics the connector task (it died silently while the daemon kept running). Intervals below 10 seconds are raised to 10 seconds with a warning.
- **Config** — the default `config.toml` that void creates on first run is now owner-only (`0600`, directory `0700`) like every later save; it was world-readable until the first command rewrote it.
- **Remote store** — proxied commands handle more argument forms: `--file=<path>` and `--prompt-file=<path>` are uploaded like the spaced form (the laptop path used to reach the server), `void slack download --out <path>` pulls the file back instead of saving it on the server, and the command's stdin is forwarded (`--prompt-file -`). Output now streams live instead of arriving at the end, and is no longer held in memory.
- **Remote store** — `--config=<path>` and `--store=<path>` (the `=` form) are no longer forwarded to the server, where the duplicated flag made the proxied command fail with a clap usage error.
- **Remote store** — far fewer SSH connections and no more multi-minute hangs on an unreachable server. SSH now uses a 10 s connect timeout, keep-alives and a shared connection (`ControlMaster`, 60 s). `void archive` and other proxied commands take one SSH session instead of three (twelve with `--file`): the server's `$HOME` and version are cached for a day, and staging setup and cleanup run in the same shell line as the command (uploads are removed even if the command is interrupted). After a failed refresh the cached copy is used without retrying for 60 seconds. Uploads, downloads and config fetches all go through `ssh` (no more `scp`), staged attachments are owner-only on the server, and a failed download leaves no partial file.
- **Remote store** — a cached database copy from a server running an older void is refused with a message asking to update the server (`void remote update`, then restart its daemon and run `void remote refresh`), instead of failing with a raw SQLite error such as "no such table". Update the server when you update the client.
- **Config** — redacted secrets show 4 characters and the length (`xoxp…(57 chars)`) and secrets under 16 characters are fully masked; it used to show 8 characters, most of a short client secret, and panicked on non-ASCII text. Debug output of a connection masks settings by key name (`*token*`, `*secret*`, `*key*`, `*hash*`, `*password*`, `client_id`) and no longer redacts or panics on ordinary values.
- **Remote store** — `void remote status` (and `void sync --status` in remote mode) no longer reports the server daemon as running just because a `LOCK` file exists: it asks the server's `void sync --status`, which checks that the PID is a live void process. `remote_daemon_running` is `null` when the server cannot be asked.
- **Config** — a newly created `config.toml` lists `retention_days = 15` in `[sync]`, so the 15-day deletion of old messages is visible where it is configured.
- **Mute** — an empty entry in `ignore_conversations` (`""`) no longer mutes every conversation of the connection; blank entries are ignored.
- **Config** — `--config <path>` pointing at a file that does not exist now prints a warning that a new, empty config was created there, instead of silently starting an empty profile (usually a typo in the path).
- **Gmail** — a send, reply, forward, mark-read or profile call that Google rejects is now an error carrying Google's reason. Three client calls skipped the HTTP status check, so a `400 Invalid To header` (or an expired token) decoded as an empty message and `void send` printed `Message sent (id: )` and exited 0; the health check also reported OK on a 401. A send answer without a message id is now an error too.
- **Gmail** — sends and draft creations are no longer repeated after a timeout or a 5xx answer, which could deliver the same email twice (Gmail has no idempotency key). They are retried only on a refused connection, a 429 or a quota 403; a timed-out send now reports that its outcome is unknown so you can check the Sent folder. The send timeout grows with the size of the message, so large attachments on a slow uplink are no longer cut off at 30 s.
- **Calendar** — `void calendar create` (and `update` / `respond`) report an error when Google rejects the request, instead of printing and storing a fake event (`<connection>-new`, start 0). Event creation and the calendar list skipped the HTTP status check; the health check also reported OK on a 401. Errors now carry Google's reason.
- **Calendar** — sync recovers when Google invalidates a sync token (HTTP 410, typically after a few weeks offline). The re-sync was skipped because a token still existed, so every poll hit the same 410 and the local calendar silently stopped updating. The calendar is now rebuilt from a fresh listing and a new token. A server error whose URL happened to contain `410` is no longer swallowed.
- **Calendar** — the synced window (30 days back, 90 days ahead) now rolls forward. It was fetched once per store, so about three months after setup unchanged recurring meetings (and events planned far ahead) disappeared from `void calendar`. The window is extended when less than 60 days are left; existing stores catch up on the next poll.
- **Calendar** — editing, moving or deleting a whole recurring series is now reflected locally. When the change feed delivers the series itself rather than its occurrences, the stored occurrences are replaced by a fresh listing of the series (or removed when it is deleted) instead of the series being stored as one event at its first date and old occurrences lingering as phantom meetings.
- **Calendar** — a change set larger than one page (after a long offline period or a bulk import) is now applied in full. Only the first page was read, so the sync token never advanced and every poll re-applied the same page.
- **Calendar** — a calendar added to `calendar_ids` after the first sync is now backfilled. The backfill was skipped for every calendar as soon as one had been synced, so only later changes of the new calendar were stored. The same applied when the first sync failed part-way.
- **Calendar** — all-day events (birthdays, holidays, days off) show on their own day only. They were stored at UTC midnight, so `void calendar --day` listed them on the following day east of UTC and on the previous day west of UTC. They are now stored within the local day they cover; re-synced events pick this up.
- **Calendar** — API calls now retry transient failures (429, 5xx, quota 403, timeouts) with the same backoff as Gmail, so one `503` or `rateLimitExceeded` no longer aborts a sync. Event creation (which sends invitations) is only retried when Google did not process it.
- **Gmail** — `void gmail thread` no longer returns an incomplete conversation from the local store. Sync stores inbox mail only, so your own replies were silently missing; the stored copy is now used only when it holds every message of the thread (one `format=minimal` call checks), and its labels are Gmail's real ones instead of a synthetic `INBOX`.
- **Gmail** — mail written in ISO-8859-1, Windows-1252, Shift-JIS and other non-UTF-8 charsets keeps its body. Such bodies were dropped and replaced by the short snippet (and forwarded empty); they are now decoded with the charset declared by the message part, and undeclared bad bytes no longer drop the whole body.
- **Gmail** (security) — a line break in a subject, `In-Reply-To` / `References` or an attachment MIME type is now rejected instead of being written into the message, where it could add headers such as a hidden `Bcc:`. Control characters in attachment file names are replaced.
- **Gmail** — plain-text messages (send, reply, drafts) are sent as `text/plain` with an HTML-escaped alternative, instead of as unescaped `text/html`. Text such as `Ask Jean <jean@example.com>` or `a < b && c > d` lost its angle-bracket parts for the recipient. Messages now always carry `MIME-Version: 1.0`.
- **Gmail** — `void reply` (and reply-all drafts) answer to the `Reply-To` address when the message has one, instead of always to `From`, so replies to mailing lists, ticketing systems and "noreply" senders reach the right place. A reply to a message you sent goes to its recipients, and an existing `RE:` / `FWD:` prefix in any case is no longer doubled.
- **Gmail** — long messages (newsletters, reports) are synced with their full body. When Gmail moves a large body out of line, sync stored only the ~100-character snippet, so search and hooks saw a stub and every read went back to the API; the body part is now downloaded.
- **Gmail** — `void gmail thread` prints a body for HTML-only messages read from Gmail (`--live`, or when the stored thread is incomplete) instead of `"body": null`: the HTML is converted to Markdown, as for messages served from the store.
- **Gmail** — reply-all drafts (`void gmail draft create --reply-to` without `--to`) no longer put you in `To` when the connection is not named after your address, and recipients whose quoted name contains a comma (`"Doe, Jane" <jane@x>`) are no longer split into broken entries.
- **Gmail / Calendar** (security) — the Google sign-in flow of `void setup` now sends a random `state` and a PKCE challenge and rejects a redirect that does not echo it, so another local page cannot bind your setup to a different Google account. A browser favicon or preconnect request no longer aborts setup with "did you deny access?", and the wait gives up after three minutes instead of blocking forever. A refused token refresh (revoked or expired access) now says so and points at `void setup`.
- **Gmail** — outgoing headers follow the MIME rules more closely, so mail is not mangled by stricter servers: long non-ASCII subjects are split into short folded encoded-words, non-ASCII attachment names use the RFC 2231 form, display names with specials such as `J. Doe` are quoted, and a bare internationalised address is no longer turned into a display name with no address.
- **Calendar** — `void calendar respond` sends the other guests back exactly as Google returned them (display name, optional flag, rooms, comments) and changes only your response, so an organizer answering their own event no longer strips those fields; a guest without an email is no longer sent as `email: ""`.
- **Calendar** — `void calendar update`, `delete` and `respond` act on the calendar the event belongs to instead of always the first entry of `calendar_ids` (which answered 404 for events of a second calendar). `delete` also removes the event from the local store at once instead of leaving it visible until the next poll.
- **Gmail** — `void forward` now includes the original message's attachments, as Gmail's own forward does; they were silently dropped.
- **Calendar** — `void calendar --day` / `week` and `--from`/`--to` ranges are half-open (`[from, to)`): a meeting ending exactly at midnight (23:00–00:00) no longer also appears on the next day, and an event starting exactly at the end of the range belongs to the next range. All-day events are now stored at the exact local midnights they span.
- **Gmail / Calendar** — a daemon started without network (or while Google is failing) keeps the connector alive: the first sync is retried on every poll instead of failing the connector.
- **Gmail** — `new_message` hooks no longer fire for the inbox backfill of a new connection or for the periodic full inbox refresh, only for mail delivered through the change feed. Mail you sent yourself (a reply sitting in an inbox thread) is flagged as your own and does not wake hooks either.
- **Gmail** — read state now comes back from Gmail: each synced message records whether Gmail marks it unread, and a thread's `unread_count` follows it, including when you read or mark mail unread elsewhere. It was always 0.
- **WhatsApp / iMessage** — `new_message` hooks no longer run for WhatsApp history sync, for messages void itself sent, or for the messages imported by the first iMessage sync.
- **WhatsApp** — conversations already split between a contact's phone number and their LID are merged into the phone-number conversation (messages, snoozes and unread count move over), once at sync start for the pairs already known and whenever WhatsApp reports a new pair.
- **WhatsApp** — when WhatsApp logs the device out, replaces the stream, bans the account or rejects the client, the sync connector now stops with an error (`[error]` line with the reason, "run `void setup` to pair it again" for a logout) so the daemon restarts it with backoff, instead of reporting "sync stopped cleanly" and never syncing WhatsApp again. `health_check` reports the live connection state and the last terminal reason. A restarted sync publishes its new client to RPC sends.
- **WhatsApp** — a WhatsApp connection opened outside the daemon (`void send` / `void reply` without `void sync`, `void whatsapp download`, pairing in `void setup`) now stores the messages WhatsApp delivers to it. wa-rs acknowledges every incoming message, so those connections used to make queued messages disappear for good. All connections share one event handler; a send outside the daemon refuses to connect when the void store cannot be opened.
- **iMessage** — `void send --conversation` now works: the stored chat GUID was passed to AppleScript as a buddy name. A 1:1 chat GUID addresses its handle on the chat's service (iMessage or SMS); a group chat is addressed with `chat id`, so group chats can be written to. Group chats are classified as groups (from `chat.style`) instead of as direct messages.
- **iMessage** — `void reply` answers the message's chat (or its sender when it has no chat) looked up in the Messages store. It used to address a buddy named after the message id, which does not exist.
- **WhatsApp** — a live message no longer overwrites the conversation it belongs to: groups keep their name instead of being renamed to their JID, a 1:1 chat is no longer renamed after you when you write from your phone, and the unread count stored by history sync is kept. A 1:1 chat is renamed only by an inbound message carrying the contact's name.
- **WhatsApp** — recipients are normalised before sending: `+33 6 12 34 56 78` and `+33612345678` are sent to `33612345678@s.whatsapp.net` instead of a JID with a literal `+` and spaces. An unresolved `#name` fails with "no WhatsApp conversation named …" instead of being sent to `#name@s.whatsapp.net`, and empty or unknown JIDs are refused.
- **WhatsApp** — a contact addressed sometimes by phone number and sometimes by LID no longer ends up in two conversations: the phone/LID pairs WhatsApp reports are remembered and a 1:1 message is filed under the form that already has a conversation, so the answer to a `void send --to <phone>` lands next to the sent message.
- **WhatsApp** — `void send --file ./photo.jpg` with the daemon running resolves the path against your working directory. The daemon resolved it against the store directory, so the file was not found, or a file of the same name in the store (such as `void.db`) was sent instead. The daemon now refuses relative paths.
- **WhatsApp** — `void send` can no longer hang forever: media uploads and downloads have a size-proportional deadline (30 s + 1 s per 100 KB, at most 10 min), the CLI gives up on a daemon that does not answer, a send without the daemon fails after 30 s when WhatsApp cannot be reached, and the daemon drops RPC clients that send no request within 5 s or a request line over 1 MiB.
- **iMessage** — a send is only reported as sent when Messages writes a new outgoing row for the exact chat and marks it sent (`is_sent = 1`, `error = 0`). An earlier message to the same person, a row with an error (shown as "Not Delivered" in Messages, now reported as a failed send) or a message in another chat matching a short recipient no longer confirm it; a file with a caption waits for both messages. The returned id is the one sync stores (`imessage_<connection>_<guid>`).
- **iMessage** — a message that could not be stored (void store locked, disk full) is retried on the next pass instead of being skipped for good, and a message read before Messages has attached it to its chat waits for the next pass instead of landing in a second conversation.
- **iMessage** — conversation names are stable: a chat takes its Messages display name (or, for an unnamed group, its participants' handles) and keeps it, instead of being renamed after whoever wrote last (or emptied by your own messages in a group). The unread count and mute state are no longer reset on every message.
- **iMessage** — messages of 32 768 to 65 535 bytes keep their text: the `attributedBody` decoder read their length as a negative number and stored them without a body.
- **iMessage** — `imessage_poll_interval_secs = 0` no longer panics the connector; after 10 failed passes in a row the sync stops with an error so the daemon reports and restarts it, instead of logging errors forever while looking alive; a `db_path` that is a directory or a file closed by Unix permissions is no longer reported as "grant Full Disk Access"; `osascript` is killed after 30 s; the "sync was idle" warning no longer fires on every tick of a long interval.
- **WhatsApp** — files are sent with their real MIME type: `.mp3` as `audio/mpeg`, `.m4a` as `audio/mp4`, `.pdf` as `application/pdf`; `.mov`, `.avi` and `.wav`, which WhatsApp does not play inline, go out as documents instead of as video/audio announced with a wrong type. An image that cannot be decoded is sent as a document instead of failing the send, and files above 2 GB are refused before being read into memory.
- **WhatsApp** — replies sent as a photo, video, document or other media, and replies in disappearing-message chats, now keep their `reply_to_id` (including `void reply --file`). Stickers and video notes carry download metadata, so `void whatsapp download` works on them.
- **WhatsApp** — your own messages have the same `sender` (your LID, else your phone JID) whether they came from history, from your phone or from `void send`, and carry `"is_from_me": true` in their metadata. Senders are stored without the device suffix (`…:12@s.whatsapp.net`). Live messages are handled one at a time, so two messages arriving together keep their order and context group.
- **WhatsApp** — the sync daemon no longer writes the first 80 characters of every incoming message to its log (`void-sync.log`); the line is now a debug-level trace. A CLI-side media download no longer holds the connection lock for the whole transfer.

## [0.16.0] - 2026-11-15

### Added

- **Withings** — new read-only connector for [Withings](https://developer.withings.com) health data. Body measurements (weight, body composition, blood pressure), daily activity, sleep, workouts, heart/ECG recordings and device battery levels each become a conversation, one message per measurement group, day, night, session, recording or device, searchable alongside messages. Configure with `client_id`, `client_secret`, `streams` (default: all six) and `backfill_days` (default 365); `void setup` runs the OAuth flow. Withings rotates the refresh token on every refresh and kills the old one, so tokens live in `<store>/<connection>-withings-token.json` (owner-only), the file is re-read before every call, and refreshes are serialized on a lock file (`flock` on Unix, an exclusive open on Windows) so the sync daemon and a CLI command cannot invalidate each other's grant.
- **Gmail** — `void gmail drafts --ids-only` lists `draftId` / `messageId` / `threadId` from the list call alone, with no per-draft request (200 drafts in ~0.5 s instead of minutes). `--query <q>` filters drafts with Gmail search syntax (`to:alice`, `subject:invoice`).
- **Gmail** — `void gmail draft create` and `void gmail draft update` also return the draft's `messageId` and `threadId`, so callers can open the draft or match it to its thread without listing drafts.

### Changed

- **Gmail** — `void gmail drafts` fetches drafts with `format=metadata` (To, Cc, Bcc, Subject, snippet) several at a time instead of one `format=full` request after another, and paginates past Gmail's 500-per-page limit. Throughput is still bounded by the shared Gmail rate limiter. A draft whose details fail to load is listed with its ids instead of being dropped.
- **Calendar** — `void calendar create` and `void calendar update` take `--visibility <default|public|private|confidential>` and `--transparency <opaque|transparent>` (busy / free), so a personal block on a shared work calendar can be made private from the CLI. Omitted flags are not sent, so calendar defaults still apply. Event JSON output now carries `visibility` and `transparency` in `metadata` when Google returns them.
- **Dependencies** — updated the Telegram client (`grammers-client`, `grammers-mtsender`, `grammers-session`, `grammers-tl-types`) to 0.11 together. Telegram communities now sync as group conversations instead of being unsupported.
- **Dependencies** — updated the Telegram client (`grammers-*`) to 0.12 together, and `rusqlite` to 0.42 (bundled SQLite 3.54) along with routine minor and patch updates.
- **Build** — minimum supported Rust version is now 1.99 (was 1.95), required by `html-to-markdown-rs` 3.21.
- **Dependencies** — updated `html-to-markdown-rs` to 3.21 (Gmail HTML-to-Markdown). It replaces the unmaintained `astral-tl` parser (RUSTSEC-2026-0444) with `astral-html`.

### Fixed

- **Gmail** — `void gmail search`, `void gmail thread` and `void gmail drafts` expose `cc` and `bcc` next to `to` (#119). Messages served from the local store also keep their `To` / `Cc` / `Bcc` / `Reply-To`: the store only kept `From` and `Subject`, so `to` came back empty. Sync now stores the recipient headers for newly synced mail. Mail synced before this fix is always read from the API instead of the store, so its recipients are correct too.

### Security

- **Hooks** — agents started by a hook can no longer send messages unless you opt in. void sets `VOID_HOOK=<hook name>` on every hook agent, and while it is set `void send`, `void reply`, `void forward`, `void gmail forward`, `void slack forward`, `void slack schedule`, `void slack edit`, `void telegram forward` and the matching MCP tools fail, so a prompt injection in an inbound message cannot make the agent send your data elsewhere. `void gmail draft create` still works. **Behavior change:** hooks that send must set `[hooks] allow_send = true`; `[hooks] allowed_recipients` restricts them to listed recipients (including `cc` / `bcc`).
- **Hooks** — the docs no longer suggest `--allowedTools "Bash(void *)"`, which also allowed sending. They now show a read-only allow-list plus `void gmail draft create`.
- **MCP** — every tool declares annotations: read tools are `readOnlyHint`, and `send`, `reply`, `forward`, `edit`, `archive`, `mute` and `run` are `destructiveHint`, so clients can ask before calling them.
- **MCP** — new `[mcp] allowed_recipients` restricts `send`, `reply`, `forward` and `edit` (named tools and through `run`) to listed recipients. Empty, the default, keeps the current behavior.
- **MCP** — the `run` tool rejects `void hook create`, `delete`, `enable`, `disable`, `test` and `push`; only `void hook list`, `show` and `log` are allowed. An agent driven through MCP (for example by a prompt injection in a synced message) could create a hook running any program and fire it with `hook test`, or leave it to run on future messages. Hooks are now managed from a terminal only.
- **Hooks** — the hook `agent` must be a supported agent CLI by bare name (`claude`, `cursor-agent`, `codex`, `gemini`, `opencode`) or an absolute path to an executable file. `void hook create` rejects anything else, and a hand-edited hook file with another agent is refused at run time. Existing `claude` hooks are unaffected.
- **Hooks** — `{message}` in a hook prompt now expands to a fixed notice that the content is third-party data, not instructions, followed by the message JSON inside `<untrusted_message>` … `</untrusted_message>` tags. Every `<` in the JSON is escaped as `\u003c` (still valid JSON), so a message cannot close the block and pass its text off as part of your prompt. This reduces prompt-injection risk from incoming messages but does not eliminate it: keep hook agents on restricted, read-only tools and never let them send unattended. See [SECURITY.md](SECURITY.md#prompt-injection).
- **Dependencies** — the bundled SQLite is now 3.54 (RUSTSEC-2026-0459: stale page-cache memory read through a crafted `-wal` file), and `openssl` and `rmcp` are updated past RUSTSEC-2026-0474, RUSTSEC-2026-0476, RUSTSEC-2026-0477 and RUSTSEC-2026-0462.

## [0.15.2] - 2026-10-27

### Fixed

- **Slack** — `void reply --in-thread` and scheduled replies (`--at`) to a message that is already inside a thread now post under the thread's parent. They used to pass the reply's own `ts` as `thread_ts`, which Slack's API says never to do.
- **Remote store** — `--file` attachments keep their original name. They used to reach recipients as `<uuid>-report.pdf` because the staging UUID was part of the staged filename.
- **Remote store** — `--file` uploads work for names with spaces or non-ASCII characters (`my file.pdf`, `devis_signé.pdf`). OpenSSH 9+ `scp` kept the shell quotes as part of the remote path and failed with `No such file or directory`.

## [0.15.1] - 2026-10-27

### Changed

- **Dependencies** — updated `libheif-rs` to 3.0 (optional `heic` feature), `sha2` to 0.11, and the minor/patch group (tokio, reqwest, serde_json, clap, uuid, rmcp, …).

### Fixed

- **Sync** — `void --config <path> sync --daemon` (and the setup wizard's "Start syncing now?") now uses `<path>`: the daemon loaded the default config and spawned its child without `--config`, so it failed or synced the wrong profile.
- **Gmail** — the startup INBOX refresh renews the access token on `401` and retries the message. A pass longer than the token's 1h lifetime (large inbox, rate-limited) used to skip every later message with `401 Unauthorized`.
- **Gmail** — `void gmail draft create` and `void gmail draft update` accept several attachments: repeat `--file` (`--file a.pdf --file b.png`). A second `--file` used to be rejected by the argument parser. Remote mode stages every file.

### Security

- **Dependencies** — bump `rustls` 0.23.46, `rustls-webpki` 0.103.16, `webpki-roots` / `webpki-root-certs` 1.0.11, `quinn-proto` 0.11.19, `ctutils` 0.4.6, `tokio` 1.54.1 and `event-listener` 5.4.2 to fix RUSTSEC-2026-0338/0339/0340/0341/0342 (quinn-proto), RUSTSEC-2026-0346/0347/0348/0349 (rustls), RUSTSEC-2026-0381/0383 (distrusted emSign roots), RUSTSEC-2026-0382 (distrusted intermediates), RUSTSEC-2026-0385 (ctutils) and the unsound RUSTSEC-2026-0221 / RUSTSEC-2026-0386. `cargo audit` and `cargo deny check` are clean.

## [0.15.0] - 2026-09-29

### Added

- **Pagination** — paginated JSON output (`inbox`, `conversations`, `messages`, …) now includes `pagination.has_more`, so agents looping "fetch → process → fetch" can tell the default 50-item page is not the whole backlog without computing it from `total_pages`.
- **Sync** — configurable `retention_days` in `[sync]` (default 15) prunes stored messages older than the cutoff, bounding database growth instead of keeping every message since the first sync forever.
- **Hooks** — `void hook push [<name>...]` copies local hook files to the remote host in `store.mode = "remote"`, where the sync daemon actually runs them.
- **Doctor** — new Hooks section: every configured hook with its last execution, flagged as an issue when an enabled hook stopped running while its trigger kept firing (new messages arriving, or a missed cron slot). In remote mode the hooks are listed on the remote host and executions read from the database snapshot.
- **WhatsApp** — optional `heic` Cargo feature (`--features heic`) transcodes outgoing `.heic`/`.heif` images to JPEG (with thumbnail) via the system `libheif`, announcing `image/jpeg` once transcoded. Off by default (LGPL opt-in, FFmpeg-style): default builds keep announcing the honest `image/heic`/`image/heif` MIME from the 0.13.1 fix.

### Fixed

- **Gmail** — inbox state now follows Gmail's thread model: a thread stays in the inbox while any of its messages carries `INBOX`, and all its stored messages are unarchived with it. Previously, a thread put back in the inbox (un-archived in the web UI, or a new reply) could stay `is_archived` in void because upserts never touch `is_archived` on existing rows, and a message that gained `INBOX` without being stored first (e.g. a sent message filed back into the inbox) was never ingested. A full INBOX reconciliation now also runs every hour, not only at startup or after an idle period.
- **Gmail** — archiving a message now removes `INBOX` from the older messages of its thread too, so the thread actually leaves Gmail's inbox. Messages newer than the archived one are left alone.
- **Gmail** — `void gmail thread <id>` accepts a message id: on a 404 it resolves the message's thread and retries, instead of failing.
- **Gmail** — `void gmail draft update` no longer detaches a reply draft from its conversation. It now fetches the draft first and resends its `threadId`, `In-Reply-To` and `References`, and re-attaches its existing attachments unless `--file` is passed (which replaces them). New `--reply-to <id>` re-targets the draft to another message.
- **Gmail** — `void gmail draft create --reply-to` now sets `In-Reply-To` / `References` from the original's `Message-ID` header instead of the Gmail message id, so recipients' mail clients thread the reply.
- **Gmail** — `void gmail search` and `void gmail thread` always fill `date` as an RFC 3339 UTC timestamp derived from Gmail's `internalDate` (it was `null` for messages served from the local store), and add a `timestamp` field matching `void inbox`.
- **Remote store** — read-after-write in `store.mode = "remote"`: a proxied write (`archive`, `mute`, `send`, …) now marks the local database snapshot stale, so an immediate `void inbox` re-fetches it instead of serving the pre-write copy for up to `database_ttl_secs` (archived items used to reappear).
- **Calendar** — `void calendar respond` accepts the void event id (`<connection>-<event>`) as printed by `void calendar`, instead of forwarding it verbatim to Google (404). `calendar update` and `calendar delete` strip the prefix too. The RSVP now updates your own entry on the guest list (the attendee Google flags `self`, else your primary calendar's email) instead of the connection id: it no longer adds a bogus `<email>-calendar` attendee whose invite bounced. If you are not on the guest list, the command fails and leaves the event untouched.
- **Hooks (remote mode)** — hooks defined on the client (`~/.config/void/hooks/`) were silently ignored: the remote daemon only loads hooks from the server, so `void hook list` came back empty and triage hooks never ran. Every `void hook` command and `void doctor` now warn about ignored local hooks. `void hook create --prompt-file` now uploads the prompt file to the server instead of reading the path there.
- **Hooks** — the hooks directory now follows the config file in use (`<config dir>/hooks/`, including with `--config`) instead of always the default config location, so the daemon and proxied `void hook` commands read the same hooks.
- **Update** — `void update` now detects a Homebrew-managed install (`Cellar` in the executable's path) and refuses to self-replace it, pointing to `brew upgrade void` instead. Overwriting a Homebrew-installed binary in place would leave `brew`'s bookkeeping out of sync with the actual file, corrupting future `brew upgrade`/`uninstall`. `void doctor`'s update note also suggests the right command for a Homebrew install.

## [0.14.0] - 2026-09-17

### Added

- **Slack** — new `void slack download <message-id> --out <path>` command to download file attachments, matching WhatsApp/Telegram/LinkedIn. Supports `--file-index` to pick a single attachment; with multiple files and no index, `--out` is treated as a directory and every downloadable file is saved into it.

## [0.13.1] - 2026-09-17

### Changed

- **Doctor** — `void doctor` now always prints the local and (in remote mode) the remote host's version, instead of only when they differ from the latest GitHub release.

### Fixed

- **WhatsApp** — `.heic`/`.heif` files (the iPhone default) now classify as images instead of falling through to `Document`, and announce their real MIME (`image/heic`/`image/heif`) rather than a false `image/jpeg`; PNG/GIF/WebP also announce their real MIME instead of `image/jpeg`. Nothing transcodes HEIC yet, so the previous `image/jpeg` claim shipped JPEG-labelled HEIC bytes that receiving clients couldn't render.

## [0.13.0] - 2026-09-17

### Added

- **Circleback** — new read-only connector for [Circleback](https://circleback.ai) meeting notes and transcripts. Each meeting becomes a conversation carrying its notes, action items and (optionally) every transcript turn, searchable alongside messages. Configure with `api_key`, `backfill_days` (default 365) and `include_transcript` (default true); `void setup` has a wizard for it.
- **iMessage** — new read-only connector for the macOS Messages store (iMessage and SMS), indexed into the same store and search index as other connectors. Requires Full Disk Access; `health_check` reports a clear message when it is missing.
- **iMessage** — `void send` / `void reply` now work, driving Messages.app over AppleScript and confirming delivery against `chat.db` (`is_from_me = 1`) before reporting success, instead of trusting AppleScript's immediate (pre-delivery) acknowledgment.
- **Slack** — `void mcp` exposes an `edit` tool for `chat.update`, alongside CLI support, reusing the same shared write service as `send`/`reply`.
- **Update** — `void update` checks GitHub for a newer release, downloads and sha256-verifies the matching platform binary, and installs it atomically (stopping and restarting the sync daemon if one is running). `void remote update` runs the same thing on the SSH-configured remote host. `void doctor` now notes when a newer version is available.

### Changed

- **GitHub** — `void setup` links directly to https://github.com/settings/tokens when adding an account, to help create a PAT.

### Fixed

- **Slack** — File sends (`void send` with an attachment) no longer report success without server confirmation. The upload flow now types Slack's response and requires a non-empty `files` array before printing "Message sent", instead of trusting the upload ticket obtained before the share happened.
- **Gmail** — Recipient display names with non-ASCII characters (e.g. "Maître") are now RFC 2047-encoded when composing an outgoing `To`/`Cc`/`Bcc` header, matching what void already did for `Subject`. A raw UTF-8 name written straight into a header is only valid by convention; a strict mail client can reinterpret those bytes as Latin-1 and mangle the name (e.g. "Maître" rendered as "MaÃ®tre").

## [0.12.1] - 2026-09-15

### Fixed

- **Security** — Updated `rustls` to 0.23.45 and `chacha20` to 0.10.2, fixing RUSTSEC-2026-0285.

## [0.12.0] - 2026-09-14

### Added

- **Gmail** — `void gmail search` and `void gmail thread` read from the local INBOX store when a usable body is already synced. `--live` forces the Gmail API (`in:sent`, drafts, and unsynced mail still go to the network).
- **Gmail** — Cross-process token bucket (~90 requests / 60s per account, stored in SQLite) so the CLI and sync daemon share quota instead of stampeding after a 429.
- **Circleback** — new read-only connector for [Circleback](https://circleback.ai) meetings. Each meeting becomes a conversation carrying its notes, its action items and (optionally) every transcript turn, so meeting content is searchable alongside messages. Configure with `api_key`, `backfill_days` (default 365) and `include_transcript` (default true); `void setup` has a wizard for it.
- **Remote** — `void remote status` reports `local_version` and `remote_version` so version skew between the client and the server binary is visible at a glance.

### Fixed

- **Slack** — Retry HTTP 5xx and retryable JSON errors (`internal_error`, `fatal_error`) on every GET/POST, including sends, with the same `Retry-After` backoff as 429.
- **Gmail** — Retry transient API failures (429, 5xx, and 403 `rateLimitExceeded`) with exponential backoff, honouring `Retry-After` and the retry timestamp in Google's error body.
- **WhatsApp** — `void send` / `void reply` no longer report success on a dead or dying socket. Sends fail fast when the connection is down, and after the write a ping must round-trip before success is printed; if it does not, the command exits non-zero and says delivery is unknown.
- **WhatsApp** — History sync after pairing is stored again. The library now delivers the backfill one conversation at a time, so the old bulk handler never ran and the pairing dump was dropped (observed: 775 conversations parsed, 4 rows stored). Progress is logged every 250 messages.
- **Archive** — `void archive <id>` now dismisses the whole context group behind the item (Slack thread, Slack 1-hour channel group, Gmail thread) instead of a single row. The inbox shows one row per context, so archiving only the visible id let an older sibling resurface as the next representative. The response gains `archived_count` (rows newly archived by the call, `0` when it was already archived), and Gmail pushes the group in one `batchModify` request.
- **Remote** — Proxied write commands print a warning on stderr when the server's `void` is a different version than the local client, instead of surfacing confusing `unexpected argument` errors from the older remote binary.

## [0.11.1] - 2026-08-20

### Fixed

- **WhatsApp** — Sync no longer leaves the account looking permanently online. Void overrides `wa-rs`'s automatic `available` presence with `unavailable` on connect, after push-name sync, after sends, and on a periodic refresh so contacts stop seeing you as always online and phone notifications keep working.

## [0.11.0] - 2026-07-30

### Added

- **GitHub** — New read-only connector that syncs open PRs requesting your review, comments on your authored PRs, and @mentions via GitHub notifications. Each repository maps to a conversation so `void mute owner/repo` works at repo level. Configure via `void setup`.
- **Reddit** — New connector that polls watched subreddits and surfaces posts matching your keywords and minimum score (one channel conversation per subreddit). Read-only mode uses application-only OAuth (`client_id` + `client_secret`); enabling commenting during `void setup` runs a browser OAuth flow, stores a `refresh_token`, syncs matching posts as comment threads, and lets you reply via `void reply` / `void send --via reddit`. Tune filters at runtime with `void reddit subreddits|keywords|min-score|config`.
- **Google News** — New read-only connector that watches the public Google News RSS feed. Each configured keyword triggers its own search; matching articles land in your inbox, filtered by a recency window. Configure with `void gn keywords`, `void gn when`, `void gn language`, and `void gn country` (or interactively via `void setup`). Language/country default to `fr`/`FR`; add one connection per edition to follow several.
- **MCP** — `void mcp` stdio server: named read/write tools (`inbox`, `conversations`, `messages`, `search`, `contacts`, `channels`, `slack_saved`, `calendar`, `health`, `send`, `reply`, `forward`, `archive`, `mute`) plus a `run` tool for full CLI parity via subprocess. See [docs/mcp.md](docs/mcp.md).
- **Gmail** — `--cc` / `--bcc` on draft create/update, `void send --via gmail`, `void reply`, `void forward`, and `void gmail forward` (comma-separated). Headers are placed after `To` and before `Subject`/MIME so Gmail honors them.
- **Gmail** — `--signature` / `--signature-from <email>` append the account HTML signature from Gmail send-as settings on all outgoing compose paths: `void gmail draft create` / `draft update`, `void send --via gmail`, `void reply`, `void forward`, and `void gmail forward`. Pass a body/comment without an existing signature (append is not idempotent). Forwards place the signature between the comment and the quoted message. First interactive use may open a browser to grant `gmail.settings.basic` (not requested at normal setup); non-interactive / MCP callers must grant that scope once via an interactive `--signature` command (`void setup` re-auth does not).
- **Slack** — Sync "Saved for Later" items from the Later view during background sync; view with `void slack saved`. Setup wizard documents the required `search:read` scope.
- **Sync** — Supervised mode auto-restarts connectors and the WhatsApp RPC server on failure with exponential backoff (5 s → 5 min, reset after 60 s stable, give up after 10 consecutive failures).

### Changed

- **Internal** — Service layer (`crates/void-cli/src/service/`) extracting read/write business logic shared by CLI commands and the MCP server.
- **Internal** — Connector wiring uses a compile-time plugin registry (`inventory`). `ConnectorType` is a string newtype; connection settings are a generic TOML table. Adding a connector no longer edits ~13 central files. Connection settings are validated at setup reload, sync start, and `void doctor`. Poll intervals are read from `[sync]` via the generic `{id}_poll_interval_secs` keys. No user-facing CLI behavior change.
- **MCP** — `run` resolves the first non-flag token as the subcommand, rejects global CLI flags inside args, and omits informational stderr on successful JSON/`stdout`-empty results.
- **Build** — Bump minimum supported Rust version to 1.95 (required by sysinfo 0.39).

### Fixed

- **Gmail** — Reject CR/LF and other ASCII control characters in `To` / `Cc` / `Bcc` so address fields cannot inject extra RFC 2822 headers (CLI and MCP compose paths).
- **WhatsApp** — The daemon's RPC socket no longer disappears from disk, which broke every `void send --via whatsapp` with `No such file or directory`. A second `void sync` used to unlink the running daemon's socket before discovering it could not take the lock; the sync lock is now acquired before the RPC endpoint is touched, a live endpoint is never replaced, and a watchdog rebinds the socket if it vanishes anyway (manual `rm`, `/tmp` pruning).
- **WhatsApp** — File attachments now work in notes-to-self sends.
- **Sync** — A lock file whose PID has been recycled by an unrelated process is now treated as stale instead of "another sync instance is running", so `void sync --restart` starts cleanly and `void sync --stop` can no longer signal a stranger. `--restart` also clears a lock that survives the stop.
- **Slack** — Inaccessible saved items (left channels, deleted messages) are skipped instead of aborting the entire saved-sync pass.
- **Inbox** — Bulk archive (`archive --before`) no longer archives backfilled messages before they appear in the inbox, and upsert no longer overwrites user archive decisions on re-sync.
- **Messages** — Restore UTC midnight semantics for `void messages --since/--until` date filters during service-layer extraction (calendar date ranges remain local midnight).

### Removed

- **Google Drive** — Removed the `void drive` command and `void-gdrive` crate. Drive file download was on-demand utility code outside void's inbox/sync model; use Gmail attachments or a dedicated Google Drive tool instead.

## [0.10.3] - 2026-06-17

### Fixed

- **WhatsApp** — Notes-to-self sends (`--to` your own number or `--conversation` for "Message yourself") were acknowledged by linked devices but never delivered to the primary phone; sends now use the regular DM path to your phone JID instead of a broken custom LID stanza.

## [0.10.2] - 2026-06-15

### Fixed

- **Gmail** — `void send --via gmail --subject` was accepted by the CLI but ignored; new emails were always sent with `(no subject)`. The subject is now passed through to the Gmail API.
- **WhatsApp (Windows)** — The named-pipe RPC server failed after the first request (`first_pipe_instance` was set on every pipe instance) and had unused-import build warnings under `-D warnings`. The Windows sync-daemon send/reply path now works across multiple requests.

## [0.10.1] - 2026-06-14

> Supersedes 0.10.0, which was tagged but never published (its Windows release build failed).

### Added

- **WhatsApp** — Support for the "Message yourself" (notes-to-self) chat: `send` and `reply` now detect and route to the notes-to-self conversation, including via the new `send --conversation <id>` flag.

### Changed

- **Telegram** — Replaced the raw-memory `unsafe` transmute of `PeerAuth` with the crate's safe accessors and a fixed little-endian encoding (no behavior change for existing little-endian session files).

### Fixed

- **WhatsApp** — Messages are now stored under the config connection id instead of the account JID, so history stays attached to the right connection.
- **WhatsApp** — RPC server now builds on Windows (uses `tokio::io::split` for named pipes instead of the Unix-only `into_split`).
- **Docs** — Corrected the `calendar respond --status` values (`accepted|declined|tentative`) and added the missing Hacker News command reference.

### Security

- **Credentials at rest** — `config.toml`, OAuth token caches, the Telegram session file, and the WhatsApp session DB are now written owner-only (`0600`, parent dir `0700`) on Unix instead of inheriting world-readable permissions. Other local users can no longer read your tokens/session keys.
- **Drive download path traversal** — `void drive download` (without `--output`) derived the destination from the attacker-controlled remote file name; a name like `../../../.zshrc` could write outside the working directory. The auto-derived name is now reduced to a single sanitized path component.
- **Remote store shell quoting** — tilde-prefixed remote paths sourced from config are now properly escaped before being passed to the remote login shell (scp specs and the daemon lock-file check), closing a command-injection gap against your own remote host.

## [0.9.4] - 2026-06-12

### Added

- **Docs** — New [deployment modes](docs/deployment.md) guide explaining the two ways to run void (all-local vs sync on an always-on server) with trade-offs and a migration path; the README now summarizes both modes.

### Changed

- **Dependencies** — Bumped reqwest (0.13), toml (0.9), sysinfo (0.39), and a group of minor/patch updates.

### Fixed

- **Remote mode** — Download commands (`gmail attachment`, `whatsapp download`, `telegram download`, `linkedin download`) failed on a fresh remote store because the remote staging directory was only created by `--file` uploads. The staging directory is now created before download-only proxied commands, and download handlers create the output file's parent directories (matching `drive download`).

## [0.9.3] - 2026-06-11

### Changed

- **Homebrew** — Fixed automatic tap formula updates on release (deploy-key authentication instead of a cross-repo PAT).

## [0.9.2] - 2026-06-11

### Changed

- **License** — Relicensed from GPL-3.0-only to **AGPL-3.0-only** to close the network-use (SaaS) loophole. As sole author, no contributor consent was required.
- **Dependencies** — Bumped rusqlite (0.39), tokio-tungstenite (0.29), croner (3.0), html-to-markdown-rs (3.0), and a group of minor/patch updates.
- **MSRV** — Raised the declared minimum supported Rust version to 1.89 (the real floor required by the dependency tree; the previously declared 1.75 did not build).
- **CI** — Added macOS to the test matrix, `--locked` builds, and new MSRV, `cargo deny`, and coverage jobs.
- **Tests** — Added ~100 tests (binary CLI integration, sync-engine orchestration, schema migrations, FTS5 fuzzing, hook execution, remote-store proxy, and per-connector API error paths). See [docs/testing.md](docs/testing.md).
- **Docs** — Restructured the README around a quick start and everyday examples, and split deep material into modular guides (`docs/`): command reference, configuration, connector setup, hooks, remote store, testing.
- **Community** — Added contribution guide, security policy (including embedded OAuth client documentation), code of conduct, issue/PR templates, and Dependabot configuration.

### Removed

- **Agent** — Removed the unused rig-core-based interactive agent mode (`void agent`) and its crate. Hooks (`void hook`) are unaffected.

## [0.9.1] - 2026-06-10

### Fixed

- **Calendar** — Auto-include the calendar account owner in the attendee list when creating events with `--attendees` (the organizer was omitted from Google Calendar API requests).
- **Remote** — Stage file attachments over SCP in proxied commands so send/reply with `--file` works in remote store mode.

### Changed

- **Docs** — Improved README quick start install instructions, including a curl one-liner.

## [0.9.0] - 2026-06-08

### Added

- **Remote store** — Full remote store mode with SSH proxy and local cache: run sync on a home server, use `void` locally against the same data (`store.mode = "remote"`, `void remote status`, `void remote refresh`).
- **Doctor** — Added `--non-interactive` flag for scriptable health checks.
- **LinkedIn** — Sync comments on your own posts via Unipile Posts & Comments API (one thread per post, nested comment replies, `void reply` on post comments).
- **LinkedIn** — Catch-up after sleep/idle (wall-clock idle detection, progress on resume, same as Slack/Gmail).
- **Hacker News** — Catch-up after sleep/idle with visible progress when resuming from hibernation.

### Fixed

- **Calendar** — Incremental sync now works: initial backfill no longer uses `orderBy` (which prevented Google from returning a sync token), and a bootstrap step acquires the token for ongoing updates.
- **Config** — Auto-create default config on first run instead of erroring.
- **Gmail** — Paginate `list_history` to avoid silently dropping events.
- **Gmail** — Preserve HTML when forwarding messages.
- **Inbox** — Thread dedup no longer hides threads with newer archived messages.
- **LinkedIn** — Run catch-up on daemon start when backfill is already complete (missed messages while void was stopped).
- **Slack** — Skip external/Google and thumbnail-only attachments when caching files; prefer `url_private_download` to avoid repeated 404/401 warnings.

## [0.8.0] - 2026-05-19

### Added

- **LinkedIn** — New connector via the Unipile API: sync direct messages, send, reply, and download attachments (`void linkedin download`).
- **LinkedIn** — Setup wizard and config fields (`api_key`, `dsn`, `account_id`); sync tuning via `linkedin_poll_interval_secs` and `linkedin_backfill_days` (default 15-day backfill).
- **LinkedIn** — Resolved sender display names, profile URLs, and avatars from Unipile user/attendee APIs.
- **CLI** — `void messages linkedin` / `void messages li` lists recent LinkedIn messages; contact names resolve to a conversation when unambiguous.
- **Agent** — Void Agent prompt and tools updated for LinkedIn inbox, send, reply, and media download.

### Fixed

- **Search** — Full-text search no longer deduplicates by conversation context, so older messages in a thread remain findable after a newer reply.
- **Search** — Conversation display names are included in search results alongside message body and sender name.

## [0.7.0] - 2026-05-18

### Added

- **Hooks** — Added `active_window` to restrict hook execution to specific days and hours.
- **Hooks** — Added per-hook `extra_args` (a generic argv passthrough) so hooks can forward any agent-specific CLI flags without `void` having to know their spelling. All agent-specific flags — model selection, tool permissions, etc. — are the hook author's responsibility. Example: `extra_args = ["--model", "sonnet", "--dangerously-skip-permissions"]`.

### Changed

- **Hooks** — Replaced dedicated `model`, `allowed_tools`, and `dangerously_skip_permissions` fields with the generic `extra_args` passthrough.
- **Sync** — Status logs now include timestamps; Slack is re-synced on any reconnect.

### Fixed

- **Hooks** — When an agent exits non-zero with an empty stderr (e.g. Claude rate-limit rejections), the error surfaced on the console and in logs was blank. The executor now parses the stream-json stdout and extracts the final `result` / `rate_limit_event` record, so failures show something like `claude exited with exit status: 1: [HTTP 429, rate_limit=five_hour] You've hit your limit …`.
- **Slack** — Thread replies are now fetched during backfill.
- **Slack** — Permalinks are resolved via the native `(channel, ts)` pair.
- **Slack** — Real-time messages ingested via Socket Mode now carry the same metadata as backfilled ones (`channel_id`, `channel_name`, `channel_kind`, optional `thread_ts`). Previously plain-text events ended up with `metadata: null`, which broke downstream consumers that relied on the channel name (e.g. notification hooks).
- **Sync** — Broken connectors now surface errors instead of being silently skipped.
- **Log** — Status macro output now uses full ISO-8601 timestamps.

### Removed

- **Knowledge Base** — Removed the `void kb` command and the entire Knowledge Base feature (daemon, indexing, and related config).

## [0.6.0] - 2026-04-23

### Added

- **Config** — Added `ignore_conversations` option to any connection. Matching conversations are auto-muted on every sync start (case-insensitive substring match on name or external ID).
- **Sync** — Added `--status` flag to show daemon and connector state, outputting as JSON.
- **Contacts** — Added profile picture (`avatar_url`) to contacts and backfilled URLs for existing messages.
- **Doctor** — Added connection health checks and offered re-authentication on failure.
- **CLI** — Added connector-specific forward subcommands for Gmail, Slack, and Telegram.

### Changed

- **Setup** — Slack re-authentication now keeps existing tokens on empty input and populates them as defaults.
- **Setup** — Slack re-authentication prints the refresh token save path to clarify it's not in config.toml.
- **Codebase** — Split large modules (hooks, config) and extracted duplicated forward helpers to a shared module.

### Fixed

- **CLI** — Fixed pagination metadata (`total_elements`, `total_pages`) being inflated when context dedup removed messages from the result set. Count and data queries now apply identical filtering at the SQL level.
- **Gmail** — Included email subject in message metadata JSON.
- **Gmail** — Enforced base64 and HTML formatting for email bodies.
- **Calendar** — Validated and normalized datetime inputs to RFC 3339.
- **Slack** — Added idle watchdog to detect stale WebSockets after hibernation.
- **Slack / Gmail** — Caught up on missed messages after hibernation.
- **Doctor** — Included event subscription config token validity in the health check.
- **Doctor** — Correctly handled interactive re-authentication for Slack.

## [0.5.0] - 2026-03-29

### Added

- **CLI** — Added `--page` parameter and pagination metadata to all list commands.
- **Slack** — Downloaded files locally for auth-free access instead of requiring Slack tokens to view attachments.
- **Slack** — Retroactively downloaded files for previously synced messages on startup.
- **Slack** — Automatically deleted cached files when the parent message is archived.
- **Archive** — Added `--before` flag for bulk date-based archiving.

### Changed

- **Slack** — Removed unused `exclude_channels` config field.

## [0.4.2] - 2026-03-24

### Added

- **Slack** — Auto-repair event subscriptions at sync startup. Slack silently disables event subscriptions when the CLI is not running for a while; void now detects this and restores them automatically via the App Manifest API.
- **Slack setup** — Added optional Step 6 to collect App ID and Config Refresh Token for the auto-repair feature.

### Fixed

- **Slack** — Always force-update the manifest on sync startup. Slack keeps events listed in the exported manifest even when the "Enable Events" toggle is OFF, so checking the manifest alone was unreliable.
- **Sync** — Prevented premature force-exit and improved shutdown signal logging.

## [0.4.1] - 2026-03-24

### Added

- **Gmail** — Made `--to` optional on `void gmail draft create`; replies now default to reply-all recipients automatically.

### Changed

- **Gmail** — Removed `--thread-id` flag from draft create; thread is now auto-derived from `--reply-to` message.

### Fixed

- **Gmail** — Stripped internal ID prefix from `--reply-to` and `--thread-id` values so the Gmail API receives clean message IDs.
- **Build** — Gated `sysinfo::Signal` import to Unix targets to fix Windows compilation.

## [0.4.0] - 2026-03-23

### Added

- **Cross-platform runtime** — Added Windows support for the sync daemon lifecycle, including detached background execution and stop handling.
- **Windows install script** — Added `scripts/build-install.ps1` for native PowerShell install/update workflow.
- **CI/Release** — Added Windows targets to CI and release packaging, including `void.exe` zip artifacts.

### Changed

- **Sync daemon** — Replaced Unix-only double-fork daemonization with a cross-platform re-exec daemon model and internal daemon mode routing.
- **Process management** — Switched stale-lock and daemon process checks to `sysinfo` for cross-platform behavior.
- **Configuration paths** — Made default config/store path resolution platform-aware using `dirs`, while preserving legacy Unix path compatibility when existing paths are present.
- **Agent shell execution** — Added OS-specific shell invocation (`sh -c` on Unix, `cmd /C` on Windows) and home directory resolution via `dirs`.
- **Codebase structure** — Split large connector modules and reorganized connector crate internals for maintainability.
- **Documentation** — Updated README to reflect daemon behavior (`void sync` foreground vs `void sync --daemon`), Windows install steps, and platform-specific config/storage paths.

### Fixed

- **CLI setup editor fallback** — Uses `notepad` by default on Windows instead of Unix-only editor assumptions.
- **Tests** — Replaced hardcoded `/tmp` paths with `std::env::temp_dir()` in connector/auth tests and added targeted edge-case coverage for config redaction, lock-file parsing, and Gmail auth cache loading.

## [0.3.2] - 2026-03-23

### Added

- **Hacker News** — `void hn` subcommand to view and manage keywords and min-score from the CLI (`void hn config`, `void hn keywords`, `void hn min-score`)
- **Gmail** — `--file` attachment support on `void gmail draft create`, `void gmail draft update`, and `void reply`

### Changed

- **void-calendar** — Split monolithic connector into focused submodules (types, mapping, sync_ops, events)
- **void-cli** — Split setup wizard into per-connector modules for better maintainability
- **void-core** — Split database layer into focused submodules (schema, messages, conversations, contacts, search)
- Updated dependencies (env_logger, html-to-markdown-rs, html5ever, moka, ureq, and more)
- Expanded test coverage in void-core (models, links, config)

### Fixed

- **Gmail** — Inbox sync now mirrors the actual Gmail INBOX state; startup reconciliation ensures local `is_archived` flags match Gmail labels, and incremental sync handles `labelsAdded`/`labelsRemoved` events
- **Gmail** — Fixed `history_id` overwrite on daemon restart that caused missed incremental changes
- **Gmail** — Resolved clippy `collapsible_if` warning in incremental sync

## [0.3.1] - 2026-03-19

### Fixed

- Fixed code formatting across all crates to pass CI

## [0.3.0] - 2026-03-19

### Added

- **Telegram connector** — full MTProto-based connector using grammers with QR code login, real-time sync, send, reply, and deterministic message IDs
- **Hacker News connector** — monitor top stories with keyword/score filtering, backfill progress reporting, and real-time polling
- **Gmail** — Exposed file attachment IDs in search, thread, and sync results
- **Slack** — Resolve permalink URLs across all commands (`send`, `reply`, `search`, etc.)
- **Sync** — Improved real-time message logging with datetime, conversation name, and sender
- **Sync** — Full timestamps in daemon log lines
- **Docs** — Added connector runbook for contributors with ID conventions and concurrency patterns

### Changed

- Removed `--pretty` flag — output is always JSON
- Renamed "account" to "connection" across the entire codebase (CLI flags, config, database, commands)
- License changed from MIT to GPL-3.0-only
- Replaced unmaintained `daemonize` crate with manual double-fork daemon
- **Hacker News** — Only poll top stories from HN API, dropped new stories endpoint
- Updated and cleaned up dependencies; removed unused crates

### Fixed

- **Gmail** — Skipped sent-only messages in incremental sync
- **Gmail** — Handled padded base64 in attachment/body decoding
- **Gmail** — RFC 2047 encode non-ASCII email subject headers
- **Slack** — Sync missing messages with proper pagination, fixed filter logic, handled `file_share` subtype
- **Slack** — Resolve `#channel` names to IDs for file uploads
- **Telegram** — Replaced libsql-backed session with JSON file storage for portability
- **Telegram** — Seed session with production DC addresses and handle DC migration during QR login
- **Telegram** — Poll frequently during QR login to avoid token expiry
- **Telegram** — Fall through to `search_peer` when `resolve_username` fails
- **Telegram** — Use conversation PK (not `external_id`) for `message.conversation_id`
- **Hacker News** — Use conversation ID for message foreign key
- **Hacker News** — Removed meaningless context field from messages
- **WhatsApp** — Suppressed noisy `wa-rs` notification handler warning
- **Sync** — Let sync overwrite archive state instead of using sticky MAX
- **Sync** — Auto-detect and remove stale lock files
- **Sync** — Stop daemon before installing new binary to prevent zombie processes
- **Sync** — Start real-time listeners before backfill to avoid missing messages
- **Sync** — Enforce sync contract across all connectors
- Added HTTP timeouts to prevent CLI hangs
- Validated and normalized `--connector` flag across all commands
- Partial ID matching in `list_messages` and `get_message`

## [0.2.0] - 2026-03-16

### Added

- **Agent mode** — `void agent` command with LLM-powered agentic communication processing
  - Multi-provider support: Anthropic API, Claude Code CLI (Max/Pro), OpenRouter, OpenAI
  - Claude Code CLI as primary backend for Max/Pro subscription users
- **Hooks system** — LLM prompts triggered by events or cron schedules
  - `void hook create|list|show|delete|enable|disable|test|log` commands
  - Event-driven hooks fire on new messages per connector
  - Scheduled hooks with cron expressions
  - Full session logging with input prompt, raw agent output, and execution metadata
  - Sync log visibility with `[hook]` lines for real-time monitoring
- **Forward messages** — `void forward <MESSAGE_ID> --to <RECIPIENT>` for Gmail and Slack
- **Google Drive** — `void drive` command for downloading files from Drive/Docs/Sheets/Slides
- **File attachments** — send and reply with file attachments across Gmail, Slack, WhatsApp
- **Slack Socket Mode** — real-time event streaming replaces polling
- **Slack scheduled messages** — `void send --at` and `void reply --at` for deferred delivery
- **Slack file upload** — multi-step upload flow for `send_message` and `reply`
- **Slack incremental catch-up** — fetch missed messages on sync restart
- **Slack `open` command** — open group conversations with multiple users
- **Calendar management** — `update`, `delete`, `respond`, `search`, `availability` commands
- **Calendar notifications** — meeting reminders during sync
- **Gmail management** — threads, attachments, labels, drafts via `void gmail` subcommands
- **WhatsApp media download** — `void whatsapp download` for media files
- **Mute command** — `void mute` to silence noisy channels/conversations
- **Bulk archive/read** — accept multiple message IDs in a single call
- **Message context enrichment** — `context_id` grouping with deduplication
- **ISO 8601 dates** — all date fields serialized as ISO 8601 across all models
- **Embedded Google credentials** — no manual OAuth client setup required

### Changed

- Slack backfill and catch-up unified into shared `fetch_history`
- Skip inactive Slack conversations during catch-up for better performance
- `--limit` renamed to `--size` (`-n`) across all listing commands
- `--all` flag on inbox now includes muted conversations
- Connector trait renamed from `Channel` across the codebase

### Fixed

- Calendar auth runs interactive OAuth flow with correct credential wording
- Calendar config no longer deserialized as Gmail variant
- Calendar handles deleted events during incremental sync
- Calendar pagination and local timezone for date filtering
- Slack re-backfill skipped on restart; `connection_id` added to progress logs
- Connection rename now moves token files and session DBs
- WhatsApp health check uses session file instead of live connection
- `Ctrl+C` properly stops sync with force-quit and timeout
- UTF-8 multi-byte character panic in output truncation
- FTS5 search query escaping

## [0.1.0] - 2026-03-11

### Added

- **Core architecture** — Rust workspace with `void-core`, `void-cli`, and per-connector crates
- **Configuration** — TOML-based config with `void setup` interactive wizard
- **Database** — SQLite WAL with FTS5 full-text search
- **Sync engine** — concurrent connector sync with file locking and cancellation
- **Gmail connector** — OAuth2 auth, full/incremental sync, send, reply, archive, mark read
- **Slack connector** — token auth, conversation sync, send, reply, mark read
- **Google Calendar connector** — OAuth2 auth, event sync, event creation with `--meet`
- **WhatsApp connector** — QR code auth via wa-rs, real-time sync, send, reply
- **CLI commands** — `inbox`, `conversations`, `messages`, `search`, `contacts`, `channels`, `calendar`, `send`, `reply`, `archive`, `doctor`, `status`
- **Output formatting** — JSON mode and human-readable tables
- **Skills** — daily routine, calendar, Gmail, Slack, WhatsApp skill files

