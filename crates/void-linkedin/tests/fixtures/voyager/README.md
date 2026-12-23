# Responses of LinkedIn's private messaging API

One file per response, named after it (`conversations`, `messages`, `previous_messages`, `me`, `posts`, `comments`, `invitations`), with an optional suffix: `messages.2027-01.json` is tested like `messages.json`.

The files with a date were **captured from LinkedIn** (with a few elements out of each page). The others were written by hand from the types of mautrix-linkedin, to cover kinds of messages not captured yet, reactions and quotes among them; `previous_messages` and `invitations` have no captured version: the latter follows open-linkedin-api and LinkedinMechaWarrior, and was never compared with LinkedIn. Captured shapes hold no names, texts, ids or links:

```bash
cargo run -p void-linkedin --example linkedin_probe -- <cookies file> /tmp/shapes
# any address, to look for what replaces a retired one:
cargo run -p void-linkedin --example linkedin_probe -- <cookies file> --get '/voyager/api/me'
```

void also saves `<cookies file>.shape.<response>.json` by itself when a response is not what it expects. To follow a change of the API:

1. `void doctor` names the response and the field; read the saved shape.
2. `scripts/check-linkedin-upstream.sh` says whether mautrix-linkedin already follows it.
3. Copy the shape here, then update `contract.rs`, `types.rs` or the query ids in `client.rs` until `cargo test -p void-linkedin` passes.
4. `VOID_LINKEDIN_COOKIES=<file> cargo test -p void-linkedin live_ -- --ignored` checks against LinkedIn.

Read a shape before committing it.
