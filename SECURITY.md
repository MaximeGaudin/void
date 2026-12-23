# Security Policy

## Supported versions

Only the [latest release](https://github.com/MaximeGaudin/void/releases/latest) is supported with security fixes.

## Reporting a vulnerability

Please **do not open a public issue** for security vulnerabilities.

Report privately via [GitHub private vulnerability reporting](https://github.com/MaximeGaudin/void/security/advisories/new), or by email to **me@maxime.ly** with `[void security]` in the subject.

You can expect an acknowledgment within a few days. Please include reproduction steps and the affected version (`void --version`).

## Threat model notes

Void handles sensitive material by design. What you should know:

- **Everything is local.** Messages, contacts, and events are stored in a SQLite database under your store directory (default `~/.local/share/void`). Nothing is sent to any third-party service operated by this project — void only talks to the APIs of the services you connect (and Unipile for LinkedIn).
- **Credentials at rest.** OAuth tokens, WhatsApp/Telegram session files, and Slack tokens live unencrypted in the store directory, protected by filesystem permissions only. On Unix, void writes these files `0600` (owner-only) and their parent directory `0700` (the message database `void.db` and the sync daemon's `void-sync.log` too; the daemon creates the store directory `0700`), but anyone who can still read them (e.g. via a too-permissive backup or a shared/`root` account) can act as you. Treat backups of it accordingly.
- **Hooks execute an external agent CLI** (e.g. `claude`) with prompts that may contain message content. Review hook prompts, the hook's [permissions](docs/hooks.md#permissions) and the agent's own tool permissions (`extra_args`) before enabling a hook. By default the agent runs as you, with access to all your files.
- **Remote store mode** transports data over your own SSH connection; no additional service is introduced.

Hardening contributions (e.g. OS keychain integration for tokens) are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

## Release integrity

`void update` (and `void remote update`) downloads the archive for your platform and `checksums.txt` from the same GitHub release, and refuses to install when `checksums.txt` is missing, has no entry for the archive, or does not match it.

Each release archive also carries a [build provenance attestation](https://docs.github.com/actions/security-for-github-actions/using-artifact-attestations) signed through Sigstore by the release workflow. To check a manual download:

```bash
gh attestation verify void-linux-amd64.tar.gz --repo MaximeGaudin/void
```

### Release signing (maintainer setup)

A checksum from the same release only detects corruption: whoever can replace an archive can replace `checksums.txt` too. `void update` can additionally verify an Ed25519 signature of `checksums.txt` against a public key compiled into the binary. This is off until the maintainer provisions a key:

1. Generate the key pair offline: `openssl genpkey -algorithm ed25519 -out release-signing.pem`.
2. Store the PEM file as the repository secret `RELEASE_SIGNING_KEY`. From then on the release workflow uploads `checksums.txt.sig` next to `checksums.txt` (the step is a no-op while the secret is absent).
3. After a release that carries `checksums.txt.sig`, pin the public key: set `RELEASE_SIGNING_PUBLIC_KEY` in `crates/void-cli/src/commands/update.rs` to the output of `openssl pkey -in release-signing.pem -pubout -outform DER | tail -c 32 | xxd -p -c 64`. Builds with a pinned key refuse any release whose signature is missing or invalid.

## Prompt injection

Hooks and the MCP server hand third-party message content (emails, chats, DMs) to an AI agent. Whoever sent that message controls its text, and it may contain instructions meant for your agent rather than for you.

- Hook prompts wrap `{message}` in `<untrusted_message>` tags with a notice that the content is data, not instructions (see [Hooks](docs/hooks.md#untrusted-message-content)). This lowers the risk; it does not remove it.
- Restrict the agent's tools to what the task needs, read-only where possible (e.g. `extra_args = ["--allowedTools", "Bash(void inbox *)"]`).
- Look at what a hook did, and what it was refused, with `void hook log --id <id>` (see [What a run did](docs/hooks.md#what-a-run-did)).
- Limit each hook to the commands, accounts, recipients and number of changes it needs, with [`[permissions]`](docs/hooks.md#permissions). void enforces them for commands and MCP tools, but recognizes a hook's agent by an environment variable: it is a second barrier, not a sandbox.
- Give the agent of a hook a shell only in a container ([`[runner]`](docs/hooks.md#running-the-agent-in-a-container)). It then has no access to your files, your keys or the store, and only reaches the hosts you list; void knows which hook it works for without trusting it. It can still send what it reads to those hosts, and do what the hook's permissions allow: read [the limits](docs/hooks.md#what-a-container-does-not-protect-from).
- Never auto-approve sending: have the agent draft replies for you to review instead of calling `void send` / `void reply` unattended.
- Downloads (`--out`) by an agent (`VOID_HOOK` or `VOID_MCP` set) are confined to stdout, `<store>/downloads/` and the temporary directory, never over an existing file nor into the config or hooks directory, so attachment bytes cannot become a hook file or a new `config.toml`.

## Embedded Google OAuth client

The repository ships a Google OAuth client (`crates/void-gmail/google-credentials.json`, compiled into the binary) so Gmail and Calendar work without a Google Cloud project. Secret scanners flag the `client_secret` in this file — that is expected and is **not** a credential leak:

- It is an OAuth client of type **Desktop / installed application** (`redirect_uri = http://localhost`), which is a **public client**. Per [Google's OAuth model](https://developers.google.com/identity/protocols/oauth2/native-app), the `client_secret` of an installed app is **not treated as confidential** — it is meant to be distributed inside the application. The security boundary is the redirect URI and the per-user consent + tokens, not this value. This is the same approach taken by `rclone`, `gcloud`, and similar tools.
- It grants no access on its own: every user still completes Google's consent flow and receives their own tokens, which stay local on their machine.

What it does *not* protect against: all users authenticate through this shared client, so OAuth requests count against the maintainer's Cloud project quota, and the consent screen shows that project's name. If you prefer full isolation, provide your own client via `credentials_file` in the connection config (see [Configuration](../docs/configuration.md)).

The corresponding secret-scanning alerts are resolved as "won't fix" for these reasons.
