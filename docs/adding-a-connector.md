# Adding a Connector

This guide walks through adding a new communication connector to Void. The compile-time plugin registry keeps connector wiring in one place per connector instead of ~13 central files.

Replace placeholders throughout:

- `Acme` — PascalCase name (e.g. `Telegram`, `GitHub`)
- `acme` — lowercase id (e.g. `telegram`, `github`)
- `AC` — two-letter badge (e.g. `TG`, `GH`)
- `am` — short CLI alias (e.g. `tg`, `gh`)

---

## Architecture

```
Cargo.toml                          # workspace members + deps
crates/
  void-acme/                        # NEW — connector crate
    src/lib.rs                      # pub const CONNECTOR_ID = "acme"
    src/connector/                  # Connector trait impl, sync, send, …
  void-cli/src/
    connectors/
      mod.rs                        # ConnectorPlugin + inventory::collect!
      acme.rs                       # NEW — one inventory::submit! descriptor
    commands/setup/acme.rs          # Interactive setup (optional)
    commands/acme.rs                # Connector-specific subcommands (optional)
```

`void-core` stores connector identity as a string (`ConnectorType`) and connection settings as a generic `toml::Table`. It does **not** list which connectors exist — the CLI registry is the source of truth.

---

## Step 1 — Connector crate

Create `crates/void-acme/` following existing connectors (`void-hackernews` is a good minimal template; `void-slack` for full messaging).

In `lib.rs`:

```rust
pub const CONNECTOR_ID: &str = "acme";
```

Return `ConnectorType::from_static(CONNECTOR_ID)` from `connector_type()`.

A read-only (feed) connector implements only `connector_type`, `connection_id`, `start_sync` and `health_check`: the `Connector` trait's defaults make `authenticate` a no-op and refuse `send_message`, `reply` and `forward` ("acme is a read-only connector"), `react` ("acme cannot send reactions"), `edit` and `delete`.

Say who sent each message, so that `is_from_me` is right and `new_message` hooks skip the user's own:

- a feed returns `Some(Identity::default())` from `own_identity`: none of its messages is the user's;
- a connector that knows the user's id without asking the service returns it from `own_identity`; the others call `Database::learn_identity` once the service told it. Messages stored before are then attributed by their `sender`;
- set `Message.is_from_me` when the service says it. Leave it `None` otherwise: the store compares `sender` with the user's ids. Never set a value that is a guess. The store archives the user's own messages by itself when nothing else waits in their context group, except in the notes to self: give that chat the kind `SelfChat`.

A connector that sends messages can send them later (`Scheduling::Void`). Nobody is watching then, and a message must never leave twice (see `scheduled.rs` in `void-core`):

- `send_scheduled` makes the request that sends at most once. The default calls `send_message` or `reply`: override it when these retry.
- `send_failure` says what an error proves. Mark with `not_sent` each error raised before that request; what is not certain must be `SendFailure::Unknown`.
- `ready_to_send` is false while the session of the sync is not connected.
- Call `sync::caught_up` once the sync has read what it missed, with the time when that reading started, and `sync::missed_something` when it lost its connection. Without it, `--unless-reply` messages never leave.
- A reply given with `OutgoingReply::address` must go to that address: it is the one that was checked. Only a service that reads the address from the message it answers (email) gets one.
- `scheduling` schedules, changes, deletes and lists on the service itself (`Scheduling::Service`).

When the service has mentions, give them with the message: call `set_mentions` (see `mentions.rs`) on its metadata, with an empty list when there are none, and in `MessageChange::Edited`. `raw` must be the exact text in the body. Names go to `Database::remember_name`, never in the metadata. To let people mention someone, implement `send_mentioning`, and make sure that the text of `send_message` and `reply` notifies nobody (see `service/mentions.rs` in `void-cli`). `members` lists who is in a conversation.

When the service says that a message was edited or deleted, keep the row (see `db/message_changes.rs`):

- **Edited** — upsert the new version with `metadata.edited_at` (epoch seconds) from the service, or call `db.mark_message_edited` when you only have the text.
- **Deleted** — call `db.mark_message_deleted`. Do not delete the row.
- **Maybe not stored yet, or the service does not check who sent the change** — call `db.apply_message_change`, with the author it must match. It waits for the message if needed.

When the service says whether the user's messages arrived or were read, store it as a `Delivery` in `metadata.delivery`, only on messages the user sent (see `db/delivery.rs`). Leave it out when the service does not say.

- **With the message** — set it on the message you upsert. The store keeps the furthest status.
- **A receipt of its own** — call `db.apply_receipt`. It waits for the message if needed. Leave out the receipts of the user's own devices.
- **The current status of messages already stored** — call `db.update_deliveries`; for "read up to here", `db.advance_own_messages`.

Add the crate to the workspace `Cargo.toml` and `void-cli` dependencies.

---

## Step 2 — Plugin descriptor

Add `crates/void-cli/src/connectors/acme.rs`:

```rust
inventory::submit! {
    ConnectorPlugin {
        id: void_acme::CONNECTOR_ID,
        aliases: &["acme", "am"],
        menu_label: "Acme",
        badge: "AC",
        default_poll_interval_secs: Some(3600),  // or None
        reply_id_style: ReplyIdStyle::MsgOnly, // or ConvMsg
        scheduling: Scheduling::No, // Void: `void sync` sends `--at` messages; Service { .. }: the service keeps the plain texts
        files: None, // or Some(FileLimits { .. }) when messages can carry files
        supports_read: false,      // true when `Connector::mark_read` or `deferred_read` is implemented
        supports_unread: false,    // true when `Connector::mark_unread` is implemented
        supports_reactions: false, // true when `Connector::react` or `deferred_reactions` is implemented
        writes_from_store: false, // true for `deferred_reactions` and `reply_quoting` (LinkedIn)
        // Ok(()) when `Connector::edit` and `delete` are implemented, else why not.
        message_changes: Err("Acme has no way to do it"),
        session_files,
        build,
        setup,
        parse_settings,
        show_config,
        ..ConnectorPlugin::DEFAULTS
    }
}
```

Wire `build` to your connector's `::new()`, `setup` to `commands::setup::acme::setup_acme`, and implement:

- `parse_settings` — validate required keys at config load
- `show_config` — redacted display for `void setup` (use `redact_token` for secrets)
- `session_files` — paths to rename/delete on connection rename or `void sync clear --connector`, always in the same order

"Re-authenticate a connection" runs `authenticate()` again by default. Set `reauth_prompt` to ask for a new token kept in the settings (GitHub, Slack), or `reauth` to run the whole flow when credentials live in a session file (LinkedIn's browser mode).

Register the module in `connectors/mod.rs`:

```rust
mod acme;
```

---

## Step 3 — Setup wizard (if needed)

Add `commands/setup/acme.rs` with `setup_acme(cfg, store_path, add_only)`. Build settings with `empty_settings()` and `settings_set_*` helpers from `void_core::config`.

Use `ConnectorType::from_static(void_acme::CONNECTOR_ID)` when creating `ConnectionConfig`.

The add-connection menu and full wizard iterate the registry automatically — no menu edits required.

---

## Step 4 — Connector-specific CLI (optional)

If the connector needs subcommands (`void acme …`), add `commands/acme.rs` and register in `cli.rs`. Most read-only connectors skip this.

---

## Step 5 — Tests

- Crate tests: use `CONNECTOR_ID` and `ConnectorType::from_static(CONNECTOR_ID)`.
- Registry tests in `connectors/mod.rs` cover unique ids/badges and alias resolution.
- Add `parse_settings` round-trip coverage in the descriptor module if validation is non-trivial.

---

## What you no longer edit

These central files are registry-driven — do **not** add match arms or enum variants:

- `void-core` `ConnectorType` enum (removed — string newtype)
- `ConnectionSettings` enum (removed — `toml::Table`)
- `connector_factory.rs` match (uses `plugin.build`)
- `output.rs` alias table (uses `by_alias_or_id`)
- `reply.rs` / `send.rs` / `react.rs` scheduling, reaction and daemon guards (capability flags)
- `sync/engine.rs` session cleanup (uses `session_files`)
- `config_ui.rs` settings display (uses `show_config`)

---

## Sync poll intervals

Optional per-connector default: set `default_poll_interval_secs` on the plugin. Users override with `{id}_poll_interval_secs` in `[sync]` (backward compatible with existing keys).

---

## Checklist

1. `crates/void-acme/` with `CONNECTOR_ID`
2. Workspace + `void-cli` Cargo entries
3. `connectors/acme.rs` + `mod acme;`
4. `setup/acme.rs` if interactive setup is needed
5. `cargo test --workspace` and `./scripts/check.sh` green
