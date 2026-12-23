# Remote store (SSH)

Run the sync daemon on an always-on machine (home server, VPS) and use `void` from any laptop against the same data. The local machine keeps a thin client profile; the authoritative `config.toml`, credentials, and database live on the server. Everything goes over plain SSH — no extra service to run.

> New to remote mode? [Deployment modes](deployment.md) compares it with the local default and covers migration. This page is the configuration reference.

## Server side

Configure and run sync as usual:

```bash
void setup
void sync start --daemon
```

A starter server config lives at [`scripts/server-config.toml.example`](../scripts/server-config.toml.example).

## Client side

Point your local config at the server:

```toml
# Local ~/.config/void/config.toml
[store]
mode = "remote"

[store.remote]
host = "homeserver"
user = "mgaudin"
remote_config_path = "~/.config/void/config.toml"

[store.remote.cache]
path = "~/.cache/void/remote/homeserver"
config_ttl_secs = 300
database_ttl_secs = 30
```

All `[store.remote]` options:

| Field | Default | Description |
|-------|---------|-------------|
| `host` | — | SSH host (can be an alias from `~/.ssh/config`) |
| `user` | — | SSH user (optional) |
| `remote_config_path` | `~/.config/void/config.toml` | Path of the server's config |
| `remote_store_path` | from server config | Override the server's store path |
| `proxy_writes` | `true` | Proxy write commands to the server over SSH |
| `[store.remote.ssh] port` | 22 | SSH port |
| `[store.remote.ssh] identity_file` | — | SSH private key |
| `[store.remote.cache] path` | — | Local cache directory |
| `[store.remote.cache] config_ttl_secs` | 300 | How long the cached remote config stays fresh |
| `[store.remote.cache] database_ttl_secs` | 30 | How long the cached DB snapshot stays fresh |

## How commands behave

- **Read commands** (`inbox`, `search`, `messages`, …) use a cached database snapshot pulled over SSH — instant after the first fetch, refreshed when older than `database_ttl_secs`
  - The snapshot is taken on the server with the SQLite backup API (`sqlite3`, or Python's `sqlite3` module), streamed back in one SSH session, checked (`PRAGMA quick_check`, schema version) and swapped in atomically, so it is consistent even while the daemon writes. Install `sqlite3` (or `python3`) on the server; without either, the database files are copied directly and a torn copy is rejected (the previous snapshot is kept)
  - A snapshot whose schema is older than the local `void` is refused with a message asking to update the server (`void remote update`)
  - `void messages --thread <id> --live` stores what it reads from the service, so it runs on the server. Every other form of `void messages` reads the snapshot
- **`void members`** asks the service, so it runs on the server
- **Write commands** (`send`, `reply`, `react`, `edit`, `delete`, `read`, `archive`, …) are proxied to the server via SSH. Every proxied command marks the local snapshot and config stale, so the next read re-fetches them: `void archive <ids>` followed by `void inbox` no longer lists the archived items, and `void config get` shows what `void config add` added
- **`void watch`** — runs on the server, on its live store, and its lines come back over one SSH session, even with `proxy_writes = false`. When you stop it or the connection closes, the process on the server ends too; if the network vanishes without a word, it ends when the server's SSH gives the connection up. A change shows in the watch before it is in the snapshot: use `--full` to get the message with the line instead of reading it with `void message`. See [Watching for changes](commands.md#watching-for-changes)
- **Hooks** — hooks run in the remote sync daemon and are read from the server's config directory; `void hook ...` commands are proxied. Hook files in the client's `~/.config/void/hooks/` are ignored (a warning says so); copy them with `void hook push`, which the remote daemon follows without a restart. See [Hooks](hooks.md#remote-store-mode)
- **File from stdin** — with `void send` or `void reply` and `--file -`, your stdin goes through SSH to the command on the server. The server keeps its copy (owner-only, in `<store>/outgoing/`) only while it sends. When the connection drops before the end of the file, nothing is sent.
- **File attachments** — `--file` / `--prompt-file` (spaced or `--file=<path>` form) on proxied commands is uploaded to the remote store over SSH before the command runs (owner-only, original filename kept) and removed when the command ends; download commands (`download`, `gmail attachment`, `whatsapp download`, `telegram download`, `linkedin download`, `slack download`) write to a remote temp path and the result is pulled back to your local `--out` path. A message with several files is downloaded one file at a time in remote mode (`--index N`)
- **Input and output** — a proxied command runs with your terminal's stdin, stdout and stderr: output streams as it is produced (binary-safe, so `--out -` works), and `--prompt-file -` reads your stdin

- **SSH connections** — every `ssh` runs with `ConnectTimeout=10` and keep-alives, and shares one connection for 60 s (`ControlMaster`, socket in the cache directory, or in `~/.cache/void/ssh` when that path is too long for a socket), so a burst of commands pays one handshake. A proxied command is one SSH session (plus one per uploaded file and one to pull a download back); the server's `$HOME` and `void` version are looked up once a day and cached in `.meta.json`. When the server cannot be reached, the stale config and snapshot are used and no new attempt is made for 60 seconds, so an offline laptop answers from its cache at once instead of waiting for a timeout on every command

## Inspecting and refreshing

```bash
# SSH connectivity, cache age, remote daemon state, client/server versions
void remote status

# Force-refresh config + DB snapshot
void remote refresh
```

`void remote status` also reports `local_version` (this client) and `remote_version` (the server's `void`, `null` when unreachable). When they differ, proxied write commands print a warning: an outdated server binary rejects flags the local client accepts.

Useful flags:

- `--config <path>` — pick a different local client profile
- `--store <path>` — override the remote store path (in local mode: overrides `store.path`)
