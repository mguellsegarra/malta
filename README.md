<img src="doc/malta.svg" width="64" height="64" alt="Malta dM icon">

# Malta

Read and reply to Matrix conversations from Delta Chat. Malta runs on your machine, connects to one Matrix account, and gives each bridged conversation its own Chatmail profile. Use the terminal to accept Matrix invites and set up chats. Once paired, you can also manage the bridge from Delta Chat.

Malta bridges text and attachments in Matrix rooms with end-to-end encryption disabled. One Delta Chat profile owns the bridge, including when that profile uses multiple mail addresses.

## Quick start

You'll need Rust 1.89 or later, a Matrix account and access token, the Delta Chat app, and a Chatmail relay. Install `deltachat-rpc-server` from the Chatmail Core releases and put it on your `PATH`. [Chatmail Core releases](https://github.com/chatmail/core/releases)

1. Build Malta and copy the example configuration.

   ```sh
   cargo build --locked --release
   cp malta.example.toml malta.toml
   ```

2. Edit `malta.toml` with your Matrix homeserver URL and Chatmail relay hostname. Set `MALTA_MATRIX_TOKEN` in your shell and launch Malta. The setup guide shows where to find these values and how to enter the token.

   ```sh
   ./target/release/malta malta.toml
   ```

3. At the `malta>` prompt, run `/control` and scan the QR with Delta Chat. Then run `/open @someone:example.org` for an existing DM or `/open <room ID>` for a joined room. Open the returned invitation with the same Delta Chat profile.

Run `/help` for terminal commands. Use `/invites` and `/accept <room ID>` to join a room you've been invited to.

## Documentation

- [Setup and everyday use](doc/usage.md) covers configuration, pairing, and the command reference.
- [How the bridge works](doc/operations.md) covers ownership, delivery, persistent state, and troubleshooting.
