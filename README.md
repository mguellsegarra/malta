# Malta

Malta is a Rust daemon that bridges a Matrix account to Delta Chat. Its terminal console and the owner’s Delta Chat control conversation let you find Matrix users, accept invitations, open direct chats, and bridge rooms. Each bridged conversation gets its own Chatmail profile. Direct chat profiles use the Matrix user's display name and avatar. Room profiles use the Matrix room's name and avatar, and forwarded messages identify their senders.

## Setup

You need Rust 1.89 or newer, a Matrix homeserver and access token, and a Chatmail relay that supports profile registration with `DCACCOUNT:<domain>`. Install `deltachat-rpc-server` on your `PATH` or set its path with `delta_rpc` in the configuration. Malta starts and stops the server as a child process over standard I/O. The local RPC round-trip test uses version 2.69.0. [Chatmail Core releases](https://github.com/chatmail/core/releases) · [Chatmail account QR format](https://github.com/deltachat/interface/blob/main/uri-schemes.md#dcaccount)

```sh
cargo build --locked --release
cp malta.example.toml malta.toml
```

Set `matrix_homeserver` to the Matrix client API base URL and `chatmail_domain` to the relay hostname. Supply your Matrix access token in the `MALTA_MATRIX_TOKEN` environment variable. Relative data paths are resolved from the configuration file. Malta creates its data directory with owner-only permissions on Unix.

```sh
./target/release/malta malta.toml
```

Malta starts at the `malta>` prompt. Run `/help` for commands, `/invites` to see Matrix invitations, and `/accept <room ID>` to join an invited room. These commands work as soon as the console starts.

1. Run `/control` in the console and scan the printed SecureJoin QR in Delta Chat, or open the printed invitation link. The first Delta Chat profile to complete SecureJoin becomes the bridge owner. Keep the main invitation private until your profile claims it.
2. Run `/open @user:server` to open a direct chat, or `/open <room ID>` to bridge a room you have joined. Malta reuses a suitable direct room or creates a private room and invites the Matrix user.
3. Open the returned invitation from the same Delta Chat profile that owns the main chat. Malta checks the profile’s cryptographic key across its relay addresses. Once SecureJoin completes, messages can flow in both directions. If you opened the Matrix room before claiming the main chat, run `/invite <number>` to finish opening the Delta Chat conversation.

The terminal accepts commands with or without the leading slash. Run `/quit` to stop it cleanly. After setup, `malta --daemon malta.toml` runs without a terminal console.

## Control commands

| Command | Action |
| --- | --- |
| `/help` | Show available commands. |
| `/control` | Show the main Delta Chat invitation in the terminal. |
| `/users` | List known Matrix direct-chat contacts. |
| `/users <search>` | Search your homeserver's user directory. |
| `/rooms` | List joined Matrix rooms and flag encrypted ones. |
| `/invites` | List pending Matrix room invitations. |
| `/accept <room ID>` | Accept a pending Matrix invitation. |
| `/chats` | List bridge numbers and setup status. |
| `/open @user:server` | Open a Matrix direct chat. |
| `/open <room ID>` | Bridge a joined Matrix room. |
| `/join <room ID or alias>` | Join a Matrix room and open a bridge. |
| `/invite <number>` | Resend an invitation or retry profile setup. |
| `/close <number>` | Stop the bridge and remove its local Chatmail profile. |
| `/leave <number>` | Leave the Matrix room and remove the local Chatmail profile. |

## Delivery and state

- Matrix rooms must have end-to-end encryption disabled. Malta uses the configured Matrix account to post messages, and the Delta Chat leg uses encrypted one-to-one chats linked to your Delta Chat profile. [Matrix Client–Server API](https://spec.matrix.org/latest/client-server-api/)
- Malta forwards text and attachments up to 20 MiB, subject to your servers' limits. Edits, reactions, and Matrix history from before the bridge started are outside the current forwarding scope. Profile changes are checked periodically and reach Delta Chat with subsequent messages.
- The data directory holds Chatmail profiles, pairing information, sync cursors, and queued messages. Use the same directory on restart. Matrix transaction IDs make retries of Delta-to-Matrix sends idempotent for the same Matrix session. A crash immediately after enqueueing a Matrix-to-Delta message can result in a duplicate on restart.
- Remote mailbox expiry follows the Chatmail relay's pruning policy. Select a relay whose expiry policy fits your usage.

To exercise the offline RPC round trip and verify identity across multiple relay addresses with the server installed, run `cargo test --locked -- --include-ignored`.
