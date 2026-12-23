# Deployment modes: local vs remote

`void` is two things in one binary: a **sync daemon** that mirrors every connected service into a SQLite database, and a **CLI** that reads that database and talks to the service APIs. Where you run the daemon defines the deployment mode.

There are exactly two modes:

| | **Local mode** (default) | **Remote mode** |
|---|---|---|
| Sync daemon runs on | your machine | an always-on server |
| Database lives on | your machine | the server (snapshot cached locally) |
| Credentials live on | your machine | the server only |
| Setup effort | none beyond `void setup` | one server + a small client config |
| Works offline | yes, fully | reads yes (cached), writes no |
| Sync when your laptop is off | **stops** | keeps running |
| Hooks fire when your laptop is off | no | yes |
| Use from several machines | no (one DB per machine) | yes, any laptop with SSH access |

## Local mode (default)

Everything runs on one machine. This is what `void setup` gives you out of the box — nothing else to configure.

```
your machine
┌──────────────────────────────────────────────┐
│  void (CLI) ◄──► SQLite ◄── sync daemon ──►──┼──► WhatsApp, Slack, Gmail, ...
└──────────────────────────────────────────────┘
```

```bash
void setup                  # connect your accounts
void sync start --daemon    # start the daemon
void inbox                  # instant, offline-capable reads
```

**Strengths**

- Zero infrastructure: no server, no Docker, no cloud. All data stays in `~/.local/share/void`.
- Reads are instant and work fully offline.

**Limitation: sync follows your laptop's lid.** The daemon only syncs while the machine is awake. When your laptop is off or asleep:

- The database goes stale — nothing is lost (connectors backfill on the next sync), but `void inbox` reflects the last time the daemon ran.
- Scheduled and `new_message` [hooks](hooks.md) don't fire. A "ping me on Telegram when an important email lands" hook is only as reliable as your uptime.

If that trade-off is fine — you mostly use `void` interactively, on one machine — stay in local mode. If you want sync and hooks running 24/7, move the daemon to a server.

## Remote mode

The daemon, the authoritative config, the credentials, and the database all live on an always-on machine (home server, VPS, Raspberry Pi). Your laptop keeps a thin client profile and talks to the server over plain SSH — no extra service, no open ports beyond SSH, no cloud.

```
server (always on)                                  laptop(s)
┌──────────────────────────────────────┐            ┌─────────────────────────┐
│  sync daemon ──► SQLite              │ ◄── SSH ── │  void (CLI)             │
│  config.toml, credentials, hooks     │            │  cached DB snapshot     │
└───────────────────┬──────────────────┘            └─────────────────────────┘
                    └──► WhatsApp, Slack, Gmail, ...
```

On the server, configure and run `void` exactly as in local mode (`void setup`, `void sync start --daemon`). On each laptop, the entire client config is:

```toml
# ~/.config/void/config.toml
[store]
mode = "remote"

[store.remote]
host = "homeserver"        # any host or ~/.ssh/config alias
```

The CLI then routes every command appropriately, transparently:

- **Reads** (`inbox`, `search`, `messages`, `calendar`, …) hit a local snapshot of the server's database, pulled over SSH and refreshed when stale (30 s by default). They stay instant and keep working offline.
- **Writes** (`send`, `reply`, `archive`, …) are proxied to the server over SSH and run there, where the credentials live. Your laptop never holds a token.
- **File transfers** work in both directions: `--file` attachments are staged to the server before sending, or streamed to it from your stdin with `--file -`, and downloads (`gmail attachment`, `whatsapp download`, …) are fetched on the server and pulled back to your local path.
- **Hooks** run on the server, around the clock.

`void remote status` shows SSH connectivity, cache age, and daemon state; `void remote refresh` force-refreshes the snapshot. Setup details, the full `[store.remote]` option reference, and a starter server config: [Remote store](remote-store.md).

## Running under launchd or systemd

`void sync start --daemon` does not come back after a reboot. To have the system start the daemon and restart it when it exits, give it the foreground command, `void sync start`: with `--daemon` the supervised process would exit at once.

macOS, `~/Library/LaunchAgents/void.sync.plist`, loaded with `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/void.sync.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>void.sync</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/void</string>
    <string>sync</string>
    <string>start</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>/tmp/void-sync.log</string>
</dict>
</plist>
```

Linux, `~/.config/systemd/user/void-sync.service`, enabled with `systemctl --user enable --now void-sync` (and `loginctl enable-linger` to run it without a session):

```ini
[Service]
ExecStart=/usr/local/bin/void sync start
Restart=always

[Install]
WantedBy=default.target
```

With such a service:

- `void sync stop` stops the running daemon, and the supervisor starts another one: the command says so, with the new PID, and exits 0. To stop it for good, use `launchctl bootout gui/$(id -u)/void.sync` or `systemctl --user stop void-sync`.
- `void sync restart`, with or without `--daemon`, stops the daemon and waits up to 15 seconds for the supervisor to start the new one. It starts one itself only when the supervisor does not. The options of the service's own command apply, not those given to `restart`.

A daemon told to stop (SIGTERM) normally exits within a second or two. After 5 seconds it logs the connectors and tasks still running, after 10 it aborts them, and after 17 it exits whatever is left. `void sync stop` sends SIGKILL only after 20 seconds.

## Calendar push notifications (optional)

By default the daemon asks Google Calendar for changes every `calendar_poll_interval_secs` (60 s). A server reachable from the internet can instead let Google notify it of each change (`events.watch`), so a new or moved meeting reaches the store, and the hooks, within seconds. A laptop behind NAT cannot use this; keep polling there.

What it takes, honestly:

- **A domain name you control** pointing at the server, and **HTTPS with a certificate from a public CA** (Let's Encrypt is fine). Google only calls `https://` URLs and refuses self-signed or mismatched certificates; a bare IP address does not work.
- **A reverse proxy** (Caddy, nginx, Traefik, ...) that terminates TLS on port 443 and forwards the path you chose to the daemon's local listener. The listener speaks plain HTTP and should only listen on `127.0.0.1`; never expose it directly.
- **One URL and one local port per Calendar connection** (two connections cannot share a `push_listen`).
- If Google refuses to open a channel for your URL (an error in `void sync` logs mentioning the address or domain), check the certificate first; older Google Cloud projects may also require the domain to be verified in the project's domain settings.

Configure it on the server, in the Calendar connection:

```toml
[[connections]]
id = "calendar"
type = "calendar"
calendar_ids = ["primary"]
push_url = "https://void.example.com/google/calendar"   # what Google calls
push_listen = "127.0.0.1:8787"                          # where the proxy forwards it
```

and in the proxy, e.g. Caddy:

```
void.example.com {
    reverse_proxy /google/calendar 127.0.0.1:8787
}
```

Restart the daemon. It then:

- opens one notification channel per calendar, with a random id and a random secret token, kept in the store with its expiry (Google ends channels after about a week; the daemon renews each one six hours before, and stops the old one);
- answers `200` only to a `POST` carrying the id and token of a live channel (anything else gets `403`/`405`) and then runs the usual incremental sync of that calendar; a burst of notifications is folded into one sync. Notifications carry no event data, only "something changed";
- keeps polling as a fallback. Once Google has reached every channel (it sends a first message when a channel opens), the poll slows down to every 15 minutes (or your configured period if longer). If notifications stop arriving after that (proxy down, certificate expired), changes wait for that slower poll until the next channel renewal.

`void doctor` (and the MCP `health` tool) shows how many channels Google has verified, which are due for renewal or expired (flagged while the daemon runs: renewal failed), and the next expiry.

Removing `push_url` / `push_listen` turns push off; at the next start the daemon stops the channels it had opened. If the listener cannot bind its address, the daemon logs an error and polls as usual.

## Moving from local to remote

Nothing about the data layout changes between modes — a server is just a machine in local mode that happens to never sleep.

1. Install `void` on the server and run `void setup` there (or copy your existing `~/.config/void/` and `~/.local/share/void/` over).
2. Start the daemon: `void sync start --daemon`.
3. On your laptop, replace your config with the remote client profile above. Your local database and credentials are no longer used; remove them when you're confident.

To go back, point your laptop's config at `mode = "local"` again and restart a local daemon.
