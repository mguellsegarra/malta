<img src="doc/malta.svg" width="64" height="64" alt="Malta dM icon">

# Malta

Read and reply to Matrix conversations from Delta Chat, including encrypted Matrix DMs. Malta signs in as a device on your Matrix account and gives each bridged conversation its own Chatmail profile.

You'll need Rust 1.96 or later to build Malta, a Matrix account, and the Delta Chat app. Download `deltachat-rpc-server` for your platform, give the binary that name, and put it on your `PATH`. [Chatmail Core releases](https://github.com/chatmail/core/releases)

## 1. Configure Malta

From the repository directory, build Malta and copy the example configuration.

```sh
cargo build --locked --release
cp malta.example.toml malta.toml
```

In Element Web or Desktop, find your **Homeserver** URL under **Settings → Help & About**. Put it in `malta.toml` with a Chatmail relay hostname. `nine.testrun.org` is one public relay. The `data_dir` setting keeps Malta’s state beside the config file. Set `delta_rpc` to an absolute executable path if you installed the RPC server outside your `PATH`. [Element Help & About](https://docs.element.io/latest/element-support/element-webdesktop-client-settings/help-about/) · [Public Chatmail relays](https://chatmail.at/relays)

```toml
matrix_homeserver = "https://matrix.example.org" # Replace with the URL from Element
chatmail_domain = "nine.testrun.org"
data_dir = "malta-data"
# delta_rpc = "/usr/local/bin/deltachat-rpc-server"
```

## 2. Sign in to Matrix

Run the one-time setup and open the printed URL in a browser on the same machine. Sign in to the Matrix account you want Malta to use.

```sh
./target/release/malta --matrix-login malta.toml
```

Start Malta with the same configuration. If you already paired Delta Chat, keep using the same data directory and Matrix account. Existing links carry over.

```sh
./target/release/malta malta.toml
```

Verify the Malta session from Element and compare the emojis at the `malta>` prompt. [Verify the Malta device](doc/usage.md#verify-the-malta-device)

The setup guide also covers password sign-in, `MALTA_MATRIX_TOKEN` for unencrypted rooms, and recovering room keys. [Alternative sign-in](doc/usage.md#alternative-sign-in) · [Recover Matrix keys](doc/usage.md#recover-matrix-keys)

## 3. Pair Delta Chat and open your first conversation

1. At the `malta>` **terminal prompt**, run `/control`. Select the Delta Chat profile you want to use, then scan the printed QR or open the invitation link. The first profile to complete pairing becomes the bridge owner.
2. In Delta Chat, open the new **Malta** conversation and send `/help` to see the available commands.
3. **In that same Delta Chat conversation**, send `/open @alice:example.org` with the Matrix ID for an existing DM. For a joined room, send `/rooms` to find its ID, then send `/open <room ID>` with that ID.
4. Open the invitation Malta sends back using the same Delta Chat profile. The new Delta Chat conversation is where you read and send the Matrix messages. Try a short message in each direction.

For an incoming Matrix room invitation, send `/invites` in the Malta chat and then `/accept <room ID>`. After joining, use `/open <room ID>` to bridge it.

## Prebuilt binaries

Download the archive for your platform from GitHub Releases. Development builds are available under **Actions → Build binaries**. Each archive contains the Malta executable and `malta.example.toml`. Download `deltachat-rpc-server` separately. [GitHub Releases](https://github.com/trufae/malta/releases) · [Build workflow](.github/workflows/build.yml)

- **Linux (glibc)** includes x64, ARMv7 hard-float, ARM64, and both byte orders of 32-bit MIPS.
- **macOS** includes Apple Silicon.
- **Windows** includes x64 and ARM64.

## Documentation

- [Setup and everyday use](doc/usage.md) includes the command reference.
- [How the bridge works](doc/operations.md) covers ownership, delivery, persistent state, and troubleshooting.

## License

Malta is released under the [MIT License](LICENSE).
