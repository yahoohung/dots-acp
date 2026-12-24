# Dots ACP

[![Release](https://img.shields.io/github/v/release/yahoohung/dots-acp)](https://github.com/yahoohung/dots-acp/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Use OpenAI Dots from an [ACP](https://agentclientprotocol.com/) client on macOS. Dots ACP translates ACP v1 over stdio into requests to the native Dot CLI bundled with ChatGPT for Mac.

This independent project is unaffiliated with OpenAI. It requires [ChatGPT for macOS](https://openai.com/chatgpt/download/) with the bundled CLI and a ChatGPT account with Dot access. The prebuilt adapter runs without Rust, Node.js, Python, Homebrew or an API key.

## Install

Download the [v0.4.1 release](https://github.com/yahoohung/dots-acp/releases/tag/v0.4.1) for your Mac, or inspect and run the installer below. It checks the archive digest and Apple signing identity before installing into `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/yahoohung/dots-acp/v0.4.1/install.sh -o install-dots-acp.sh
sh install-dots-acp.sh
~/.local/bin/dots-acp --version
```

| Mac | Archive | Verification |
| --- | --- | --- |
| Apple silicon | [darwin-aarch64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-aarch64.tar.gz) | Native macOS |
| Intel | [darwin-x86_64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-x86_64.tar.gz) | Tested under Rosetta on Apple silicon |

Both executables are Developer ID signed and notarized by Apple. Native service availability depends on the installed ChatGPT app. [OpenAI lists January 15, 2027 as the end of Intel Mac support](https://help.openai.com/en/articles/9275200-using-the-chatgpt-macos-app).

## Connect a client

Configure a custom stdio server using the absolute executable path printed by the installer. Pass `--isolated-profile` as its only argument. Clients with ACP Terminal Auth can start sign-in directly. For manual sign-in, use the same profile in the terminal.

```sh
~/.local/bin/dots-acp login --isolated-profile
~/.local/bin/dots-acp doctor --isolated-profile
```

The server starts when invoked without a subcommand. It reserves stdout for JSON-RPC. To share the existing native CLI login instead, omit `--isolated-profile` from both the server and the diagnostic commands.

| Command | Purpose |
| --- | --- |
| `dots-acp status --isolated-profile` | Check the local login and CLI |
| `dots-acp doctor --isolated-profile --json` | Check the environment, protocol, authentication and connectivity |
| `dots-acp logout --isolated-profile` | Sign out of the dedicated profile |
| `dots-acp --help` | List options, including T3 Code compatibility settings |

## Sessions and privacy

- Text and local PNG/JPEG attachments are sent through the native CLI. Normal account usage limits apply.
- The adapter stores session history and delivery receipts under `~/.local/state/t3-dots-acp` by default. Keep this directory private. Use `--state-dir` with an absolute path to choose another location.
- Sessions have separate local histories. The underlying Dot can share memory across them. The isolated profile separates credentials only.
- Standalone clients can supply stdio MCP servers. Only configure trusted executables. Starting a server runs local code, and each tool invocation requires client approval.
- Cancellation stops local updates. The remote request may continue. If delivery is unconfirmed, use `dots recover` in the session before retrying to avoid duplicate submissions.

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
