# Dots ACP

[![Release](https://img.shields.io/github/v/release/yahoohung/dots-acp)](https://github.com/yahoohung/dots-acp/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Use OpenAI Dots in T3 Code or another [Agent Client Protocol](https://agentclientprotocol.com/) client on macOS. Dots ACP runs locally and speaks ACP v1 over stdio with your client. It forwards requests to the native Dot CLI bundled with ChatGPT for Mac.

[Install](#install) · [Connect a client](#connect-a-client) · [Troubleshoot](#troubleshooting) · [Recover a reply](#recover-a-reply) · [Build from source](#build-from-source)

You need [ChatGPT for macOS](https://openai.com/chatgpt/download/) with the bundled CLI and a ChatGPT account with Dot access. The signed binaries require no Rust, Node.js, Python, Homebrew or API key. Dots ACP is an independent project unaffiliated with OpenAI.

## Install

Run these commands in Terminal to install or upgrade to [v0.4.1](https://github.com/yahoohung/dots-acp/releases/tag/v0.4.1). The [installer](install.sh) selects your Mac’s architecture, checks the archive’s SHA-256 digest and verifies the Apple signing identity before installing the executable.

```sh
curl -fsSL https://raw.githubusercontent.com/yahoohung/dots-acp/v0.4.1/install.sh -o install-dots-acp.sh &&
  sh install-dots-acp.sh &&
  "$HOME/.local/bin/dots-acp" --version
```

The last command should print `0.4.1`. If your client already has a running server, reconnect it to load the new executable.

### Manual downloads

| Mac | Archive | Verification |
| --- | --- | --- |
| Apple silicon | [darwin-aarch64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-aarch64.tar.gz) | Native macOS |
| Intel | [darwin-x86_64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-x86_64.tar.gz) | Tested under Rosetta on Apple silicon |

Both executables are Developer ID signed and notarized by Apple. Native service availability depends on the installed ChatGPT app. [OpenAI lists January 15, 2027 as the end of Intel Mac support](https://help.openai.com/en/articles/9275200-using-the-chatgpt-macos-app).

[SHA-256 checksums](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/SHA256SUMS) are available for both archives.

## Connect a client

### 1. Sign in and check your setup

For a dedicated login, run the following commands in Terminal. Clients that support ACP Terminal Auth can also start sign-in directly.

```sh
"$HOME/.local/bin/dots-acp" login --isolated-profile
"$HOME/.local/bin/dots-acp" doctor --isolated-profile
```

To reuse your existing native CLI login, skip the login command and omit `--isolated-profile` from **both** the client settings and every diagnostic command.

### 2. Add a custom ACP server

In your client, choose a local command with stdio transport. Run this command in Terminal and copy the absolute path it prints.

```sh
printf '%s\n' "$HOME/.local/bin/dots-acp"
```

| Setting | Value |
| --- | --- |
| Display name | `Dots ACP` |
| Transport | `stdio` |
| Command | The absolute path printed above |
| Arguments | `--isolated-profile` for a dedicated login, otherwise leave empty |

Keep the command and arguments in separate fields. GUI clients may treat `~` and `$HOME` as literal text. If your client stores arguments as JSON, use `["--isolated-profile"]` or `[]`.

### 3. Start a conversation

Select **Dots ACP** in your client and open a session. With no subcommand, the executable waits for ACP v1 JSON-RPC messages on stdin. A blank terminal is expected if you launch it by hand. Use `doctor` for a human-readable check.

## Troubleshooting

Start with `doctor`. It checks the native CLI version, authentication, connectivity, protocol compatibility and execution environment without sending a model prompt. Quota information appears only when the native CLI supplies reliable data. An unavailable quota does not imply a zero balance.

The examples below use the dedicated login.

| Task | Terminal command |
| --- | --- |
| Check the CLI and login | `~/.local/bin/dots-acp status --isolated-profile` |
| Run full diagnostics | `~/.local/bin/dots-acp doctor --isolated-profile` |
| Skip the network probe | `~/.local/bin/dots-acp doctor --isolated-profile --offline` |
| Get a machine-readable report | `~/.local/bin/dots-acp doctor --isolated-profile --json` |
| Use device authorization | `~/.local/bin/dots-acp login --isolated-profile --device-auth` |
| Sign out of the dedicated profile | `~/.local/bin/dots-acp logout --isolated-profile` |
| Show all options | `~/.local/bin/dots-acp --help` |

If sign-in works in Terminal but the client asks you to sign in again, compare the executable path, profile flag and any custom `--state-dir` setting. If the native CLI is missing, check that ChatGPT for Mac is installed in Applications and includes the CLI.

## Recover a reply

Cancellation stops local updates. Dot may still finish the request. If the client disconnects or reports unconfirmed delivery, reopen the **same session** and send this message in the conversation.

```text
dots recover
```

This reads matching local receipts and native history without resending the original prompt. If a multipart reply has gaps, the adapter identifies the missing parts and keeps the receipt available for another check. If the status remains `unknown`, wait and check again before repeating the request. Resending may duplicate work.

## Sessions and privacy

- **Messages.** The native CLI sends text and local PNG or JPEG images to your signed-in Dot. Include text with images. Each prompt supports up to four images, 10 MiB per image and 20 MiB total. Normal account limits apply.
- **History.** Loading a session replays saved events. Resuming restores its current state without replay. Closing a session retains its history.
- **Storage.** Session history and delivery receipts live under `~/.local/state/t3-dots-acp` by default. They can contain prompts, images, replies and tool results. Keep the directory private. To change it, pass the same absolute `--state-dir` path to the server and CLI commands.
- **Isolation.** Sessions have separate local histories. The underlying Dot can share memory across sessions. The isolated profile separates login credentials only.
- **Tools.** Standalone clients can supply stdio MCP servers. Each tool invocation requires client approval. Starting a server runs local code, so configure only trusted executables.

## Build from source

On macOS with Xcode Command Line Tools and Rust 1.100 or later, run the following commands from the repository root.

```sh
cd rust
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
./build-release.sh
```

The build produces a local executable. Release signatures and notarization apply to the published binaries only.

## License

[MIT](LICENSE) covers the adapter. ChatGPT, the native CLI and other dependencies remain subject to their respective terms.
