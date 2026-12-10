# Setup and everyday use

These steps connect a Matrix account to your Delta Chat profile. You can list rooms and accept Matrix invitations from the terminal as soon as Malta starts. Pairing your Delta Chat profile lets it receive bridged messages and send commands through the main chat.

## Get the connection details

- **Matrix homeserver.** Use the HTTPS URL your Matrix client uses to connect. In Element Web or Desktop, **Settings → Help & About** shows the homeserver URL. It can differ from the domain in your Matrix user ID. [Element Help & About](https://docs.element.io/latest/element-support/element-webdesktop-client-settings/help-about/)
- **Matrix access token.** In Element Web or Desktop, go to **Settings → Help & About → Advanced → Access Token**. The token grants access to the Matrix account, so keep it private. [Element access token instructions](https://docs.element.io/latest/element-support/frequently-asked-questions/#how-do-i-get-my-access-token)
- **Chatmail relay.** Use the hostname of a relay that allows account creation with `DCACCOUNT:<domain>`. Malta creates one profile for the main chat and one for each bridged conversation. [Public Chatmail relays](https://chatmail.at/relays) · [Chatmail account QR format](https://github.com/deltachat/interface/blob/main/uri-schemes.md#dcaccount)

Install the `deltachat-rpc-server` binary for your platform, rename it to `deltachat-rpc-server` if needed, and make it executable. Put it on your `PATH` or set its path with `delta_rpc` in the configuration. The offline tests have been run with version 2.69.0. [Chatmail Core releases](https://github.com/chatmail/core/releases)

## Configure and start Malta

Build Malta with Rust 1.89 or later.

```sh
cargo build --locked --release
cp malta.example.toml malta.toml
```

Replace the example values in `malta.toml`.

| Setting | Value |
| --- | --- |
| `matrix_homeserver` | Matrix client API base URL, such as `https://matrix.example.org`. |
| `chatmail_domain` | Chatmail relay hostname, such as `chat.example.org`. |
| `data_dir` | Directory for Malta’s local state. Defaults to `malta-data`. Relative paths are resolved from the configuration file. |
| `delta_rpc` | Optional path to the `deltachat-rpc-server` executable. Malta otherwise searches `PATH`. |

On Bash or Zsh, read the token into the environment without echoing it to the terminal or entering it in shell history.

```sh
printf 'Paste your Matrix access token, then press Enter. '
IFS= read -rs MALTA_MATRIX_TOKEN
printf '\n'
export MALTA_MATRIX_TOKEN
./target/release/malta malta.toml
```

Malta verifies the Matrix account and shows the `malta>` prompt. Use commands with or without the leading slash in the terminal. In the Delta Chat control conversation, include the slash.

## Pair Delta Chat and open a conversation

1. Run `/control` in the terminal. Scan the SecureJoin QR using Delta Chat or open the printed invitation link. Share the main invitation only with the profile you want to own the bridge.
2. Wait for Malta to confirm pairing. The first Delta Chat profile to complete SecureJoin becomes the owner. The new **Malta** conversation accepts the same management commands as the terminal, apart from the terminal-only commands listed below.
3. Pick one conversation to try. Run `/users Alice` to find a Matrix user, then `/open @alice:example.org` using the returned Matrix ID. To bridge a room, copy its ID from `/rooms` and run `/open <room ID>`. Use a Matrix room that has end-to-end encryption disabled.
4. Open the returned invitation with the Delta Chat profile that owns the main chat. A new Delta Chat conversation will appear for that Matrix room or direct chat. Send a test message in each direction.

For an incoming Matrix invitation, run `/invites` followed by `/accept <room ID>`. Then run `/open <room ID>` to bridge it. Use `/join #room:example.org` to join a room by alias and set up a bridge in one command.

If you run `/open` before pairing, Malta assigns the conversation a number and waits to create its Chatmail profile. After pairing, use `/chats` to find the number and `/invite <number>` to get its invitation.

## Commands

| Command | Action |
| --- | --- |
| `/help` | Show commands. |
| `/control` | Show the main Delta Chat invitation. Terminal only. |
| `/users` | List Matrix users with recorded direct chats. |
| `/users <search>` | Search the homeserver’s user directory. |
| `/rooms` | List up to 30 joined Matrix rooms and flag encrypted ones. |
| `/invites` | List pending Matrix room invitations. |
| `/accept <room ID>` | Accept a pending Matrix invitation. |
| `/open @user:server` | Bridge a direct chat with a Matrix user. |
| `/open <room ID>` | Bridge a Matrix room you have joined. |
| `/join <room ID or alias>` | Join a Matrix room and set up a bridge. |
| `/chats` | List chat numbers and their setup status. |
| `/invite <number>` | Resend an invitation or retry Chatmail profile setup. |
| `/close <number>` | Stop bridging that conversation and remove its local Chatmail profile. |
| `/leave <number>` | Leave the Matrix room and remove the bridge’s local Chatmail profile. |
| `/quit` | Stop Malta. Terminal only. |

See [How the bridge works](operations.md) for running Malta as a service and troubleshooting delivery.
