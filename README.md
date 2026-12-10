<img src="doc/malta.svg" width="64" height="64" alt="Malta dM icon">

# Malta

Read and reply to Matrix conversations from Delta Chat. Malta connects to one Matrix account and gives each bridged conversation its own Chatmail profile. This version bridges Matrix rooms with end-to-end encryption disabled.

You'll need Rust 1.89 or later, a Matrix account, and the Delta Chat app. Download `deltachat-rpc-server` for your platform, give the binary that name, and put it on your `PATH`. [Chatmail Core releases](https://github.com/chatmail/core/releases)

## 1. Get your Matrix access token

In **Element Web or Element Desktop**, sign in to the Matrix account you want Malta to use. Go to **Settings → Help & About**. Note the **Homeserver** URL, then scroll to **Advanced → Access Token** and copy your token. Keep it private because it grants access to your Matrix account. [Element’s Help & About guide](https://docs.element.io/latest/element-support/element-webdesktop-client-settings/help-about/) · [Element’s access token instructions](https://docs.element.io/latest/element-support/frequently-asked-questions/#how-do-i-get-my-access-token)

## 2. Configure and start Malta

From the repository directory, build Malta and copy the example configuration.

```sh
cargo build --locked --release
cp malta.example.toml malta.toml
```

Edit `malta.toml` with the HTTPS homeserver URL from Element and a Chatmail relay hostname. `nine.testrun.org` is one public relay. Use the hostname by itself, without `https://`. The `data_dir` setting below keeps Malta’s state beside the config file. Set `delta_rpc` to an absolute executable path if you installed the RPC server outside your `PATH`. [Public Chatmail relays](https://chatmail.at/relays)

```toml
matrix_homeserver = "https://matrix.example.org" # Replace with the URL from Element
chatmail_domain = "nine.testrun.org"
data_dir = "malta-data"
# delta_rpc = "/usr/local/bin/deltachat-rpc-server"
```

In Bash or Zsh, run the following command, paste the token, and press Enter. The token is read silently and kept out of your shell history.

```sh
IFS= read -rs MALTA_MATRIX_TOKEN
```

Export the token and run Malta from that same shell.

```sh
export MALTA_MATRIX_TOKEN
./target/release/malta malta.toml
```

Check the Matrix user ID printed at startup to confirm Malta is using the account you intended.

## 3. Pair Delta Chat and open your first conversation

1. At the `malta>` **terminal prompt**, run `/control`. Select the Delta Chat profile you want to use, then scan the printed QR or open the invitation link. The first profile to complete pairing becomes the bridge owner.
2. In Delta Chat, open the new **Malta** conversation and send `/help` to see the available commands.
3. **In that same Delta Chat conversation**, send `/open @alice:example.org` with the Matrix ID for an existing unencrypted DM. For a joined room, send `/rooms` to find its ID, then send `/open <room ID>` with that ID.
4. Open the invitation Malta sends back using the same Delta Chat profile. The new Delta Chat conversation is where you read and send the Matrix messages. Try a short message in each direction.

For an incoming Matrix room invitation, send `/invites` in the Malta chat and then `/accept <room ID>`. After joining, use `/open <room ID>` to bridge it.

## CI binaries

On GitHub, open **Actions → Build binaries**, select a run, and download the artifact for your platform. Each archive contains the Malta executable and `malta.example.toml`. Download `deltachat-rpc-server` separately. [Build workflow](.github/workflows/build.yml)

- **Linux (glibc)** includes x64, ARMv7 hard-float, ARM64, and both byte orders of 32-bit MIPS.
- **macOS** includes Apple Silicon.
- **Windows** includes x64 and ARM64.

## Documentation

- [Setup and everyday use](doc/usage.md) includes the command reference.
- [How the bridge works](doc/operations.md) covers ownership, delivery, persistent state, and troubleshooting.
