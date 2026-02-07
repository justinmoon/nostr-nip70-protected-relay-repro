# NIP-70 "protected" events rejected by popular public relays (repro)

This repo is a minimal Rust CLI that connects to Nostr relays and publishes two events:

- **unprotected**: a normal NIP-01 event
- **protected**: the same event but with the NIP-70 "protected" tag: `["-"]`

On many popular public relays, the protected event is rejected with an `OK false` message like:

- `blocked: event marked as protected`

## Why this matters

Some clients/libraries (including MDK) publish **MLS key packages** as kind **`443`** and mark them as **protected** (NIP-70). If your relay rejects protected events, key package publish/fetch fails and "start chat" or key exchange can get stuck.

## How to run

Requirements: Rust toolchain.

```sh
cargo run -- --all
```

With Nix (recommended, pinned similarly to Pika):

```sh
nix develop -c cargo run -- --all
```

Or specify relays explicitly (comma-separated):

```sh
cargo run -- --relays wss://relay.damus.io,wss://relay.primal.net,wss://nos.lol
```

By default it probes kind `1` and kind `443`.

### Output interpretation

For each relay you will see something like:

- `unprotected ... OK=true ...` means the relay accepted the normal event.
- `protected ... OK=false msg="blocked: event marked as protected"` means the relay rejects NIP-70 protected events.

If you see `timed out waiting for relay response`, that relay may be down, rate-limiting, or blocking your IP.

## Workaround used in Pika (app-level fix)

In the Pika app, to keep using popular relays for normal traffic while still supporting protected key packages, we split relays into two roles:

- **general relays**: used for most events and discovery
- **key-package relays**: used specifically for publishing/fetching kind `443` (protected) key packages

Then we publish kind `10051` ("MLS Key Package Relays") to the general relays listing the key-package relays, so peers know where to fetch key packages.

These key-package relays were verified (in practice) to accept protected kind `443`:

- `wss://nostr-pub.wellorder.net`
- `wss://nostr-01.yakihonne.com`
- `wss://nostr-02.yakihonne.com`
- `wss://relay.satlantis.io`
