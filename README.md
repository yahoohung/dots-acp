# Dots ACP

[![Release](https://img.shields.io/github/v/release/yahoohung/dots-acp)](https://github.com/yahoohung/dots-acp/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**Use ChatGPT Dots in T3 Code and other compatible [Agent Client Protocol (ACP)](https://agentclientprotocol.com/) clients on macOS.** Send text and images, resume conversations after a restart, and check for missing replies without resending your prompt.

**No OpenAI API key required.** Sign in with a ChatGPT account that has access to Dots. Your account’s usage limits apply.

**No Rust installation required.** [Install a prebuilt macOS binary](#install) for Apple silicon or Intel. Both builds are signed with a Developer ID certificate and notarized by Apple.

> [!NOTE]
> Dots ACP is an independent, unofficial project. It is not affiliated with or endorsed by OpenAI. It runs locally on your Mac and forwards requests to the Dot CLI included with ChatGPT for Mac.

[Supported features](#supported-features) · [Install](#install) · [Connect a client](#connect-a-client) · [Troubleshoot](#troubleshooting) · [Recover a reply](#recover-a-reply) · [Build from source](#build-from-source)

## Supported features

| Feature | What Dots ACP v0.4.1 supports | Limits |
| --- | --- | --- |
| Platform | macOS on Apple silicon and Intel | Requires ChatGPT for Mac with the Dot CLI. No Windows or Linux builds. |
| Clients | T3 Code and other clients that support ACP v1 over stdio | ACP v2 is unavailable in this release. |
| Sign-in | ChatGPT sign-in through Terminal Auth or the CLI, with a separate or existing profile | Dots ACP does not support signing in with an OpenAI API key. |
| Messages | Text, Markdown, code blocks, and local PNG or JPEG images | Include text with images. Attach up to four images, 10 MiB each and 20 MiB total. |
| Sessions | Create, load, resume, and close sessions. Replay saved history after a restart. | Local histories are separate. Dot may share memory across sessions. |
| Cancellation and recovery | Stop local updates and [recover replies](#recover-a-reply) without resending the prompt | Remote work may continue. Recovery depends on available records. |
| MCP tools | Standalone clients can connect to local stdio servers and approve individual tool calls. | No HTTP or SSE transport. The adapter’s MCP integration is disabled in T3 compatibility mode. |
| Diagnostics | Use `status` to check sign-in and the CLI version. Use `doctor` to also check connectivity and protocol compatibility. | [Dots quota checks](#before-you-start) are unavailable. |

**ACP v1 compatibility.** Dots ACP v0.4.1 passed all 41 mandatory requirements in the official [ACP v1 conformance test suite](https://agentclientprotocol.com/libraries/testing) using an isolated test backend. The native Dot CLI and T3 Code integration were tested separately. Support for individual features depends on your client.

## Before you start

- Install [ChatGPT for Mac](https://openai.com/chatgpt/download/) in your Applications folder. Your version must include the Dot CLI.
- Make sure your ChatGPT account has access to Dots and your Mac is connected to the internet.
- The prebuilt adapter runs without Rust, Node.js, Python, or Homebrew. Third-party MCP tools may require their own software or API keys.

> [!IMPORTANT]
> **ChatGPT Dots and Codex usage limits (Xmas ’26)**
>
> **Unofficial observation.** Dots may have a separate usage allowance from Codex. Depending on your account, you may still be able to use Dots after reaching your Codex limit. OpenAI may change how these limits work.
>
> **Dots quota checks are unavailable.** The native CLI’s current API doesn’t reliably report your Dots usage, remaining allowance, or reset time. Dots ACP never estimates these values from your Codex quota.

## Install

To install or upgrade to [v0.4.1](https://github.com/yahoohung/dots-acp/releases/tag/v0.4.1), run the following commands in Terminal. The [installer](install.sh) downloads the build for your Mac, checks its SHA-256 checksum, and verifies the code signature before installing it in `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/yahoohung/dots-acp/v0.4.1/install.sh -o install-dots-acp.sh &&
  sh install-dots-acp.sh &&
  "$HOME/.local/bin/dots-acp" --version
```

You should see `0.4.1`. If you’re upgrading, restart the Dots ACP server in your client to use the new version.

### Manual downloads

| Processor | Download | Tested on |
| --- | --- | --- |
| Apple silicon | [darwin-aarch64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-aarch64.tar.gz) | Apple silicon |
| Intel | [darwin-x86_64](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-x86_64.tar.gz) | Apple silicon with Rosetta |

On Intel Macs, Dots ACP also depends on continued support for the ChatGPT app. [OpenAI lists January 15, 2027, as the end of Intel Mac support](https://help.openai.com/en/articles/9275200-using-the-chatgpt-macos-app).

[SHA-256 checksums](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/SHA256SUMS) are available for both archives.

## Connect a client

### 1. Choose a sign-in profile

**Use a separate profile for Dots ACP** if you want to manage its sign-in independently. Run these commands in Terminal. If your client supports ACP Terminal Auth, you can sign in from the client instead.

```sh
"$HOME/.local/bin/dots-acp" login --isolated-profile
"$HOME/.local/bin/dots-acp" doctor --isolated-profile
```

**Use your existing CLI profile** if you’re already signed in to the native CLI and want to use the same account. Leave the client’s arguments field empty and run this check in Terminal.

```sh
"$HOME/.local/bin/dots-acp" doctor
```

### 2. Configure your client

Run this command in Terminal to get the full path to Dots ACP. Copy the output.

```sh
printf '%s\n' "$HOME/.local/bin/dots-acp"
```

In your client, add a custom ACP server with the following settings.

| Setting | Value |
| --- | --- |
| Display name | `Dots ACP` |
| Transport | `stdio` |
| Command | The path you copied from Terminal |
| Arguments | Separate profile — `--isolated-profile`. Existing CLI profile — leave blank. |

Enter the command and arguments separately. Some clients treat `~` and `$HOME` as literal text. If your client expects a JSON array, enter `["--isolated-profile"]` for a separate profile or `[]` for your existing CLI profile.

### 3. Start a conversation

Select **Dots ACP** in your client and open a new session. Send a message as you normally would. Your account’s usage limits apply.

## Troubleshooting

Run `doctor` to check the native CLI version, sign-in status, network connection, protocol compatibility, and local environment. It doesn’t send a prompt to the model.

The examples below use a separate profile. If you use your existing CLI profile, omit `--isolated-profile`.

| Task | Terminal command |
| --- | --- |
| Check the CLI and login | `~/.local/bin/dots-acp status --isolated-profile` |
| Run full diagnostics | `~/.local/bin/dots-acp doctor --isolated-profile` |
| Skip the network probe | `~/.local/bin/dots-acp doctor --isolated-profile --offline` |
| Get a machine-readable report | `~/.local/bin/dots-acp doctor --isolated-profile --json` |
| Use device authorization | `~/.local/bin/dots-acp login --isolated-profile --device-auth` |
| Sign out of the separate profile | `~/.local/bin/dots-acp logout --isolated-profile` |
| Show all options | `~/.local/bin/dots-acp --help` |

### Common issues

- **Terminal stays blank.** Running `dots-acp` without a subcommand starts the server. It waits for JSON-RPC requests from your client. Press Control-C to stop it, then run `doctor` to check your setup.
- **Your client keeps asking you to sign in.** Make sure the client and Terminal use the same executable, profile, and `--state-dir` path.
- **The native CLI is missing.** Check that ChatGPT for Mac is in your Applications folder and that your version includes the CLI.
- **Why can’t I see my Dots quota?** The API may return limits for Codex alone. Neither `status` nor `doctor` can confirm how much Dots usage you have left. An unknown balance doesn’t mean you’ve reached your limit.

## Recover a reply

If your client disconnects or can’t confirm delivery, **check for a reply before sending the prompt again**. Canceling a request stops updates in your client, but Dot may still finish the work.

In your ACP client, reopen the **original conversation** and send this message there.

```text
dots recover
```

Dots ACP checks local delivery records and the native CLI’s conversation history without resending your prompt. If parts of a reply are missing, Dots ACP identifies the gaps and saves the parts it found. If the status is still `unknown`, wait a bit and try `dots recover` again. Repeating the original prompt could duplicate the work.

## Sessions and privacy

- **Images.** Include a text prompt with your PNG or JPEG images. You can attach up to four images per prompt, with a limit of 10 MiB per image and 20 MiB total. Dots ACP forwards the text and images to your signed-in Dot.
- **Session history.** Loading a session replays saved events. Resuming a session restores its current state without replaying those events. Closing a session keeps its history.
- **Local storage.** Dots ACP stores history and delivery records in `~/.local/state/t3-dots-acp` by default. These records can include prompts, images, replies, and tool results. Keep this directory private. To choose a different directory, use the same absolute path with `--state-dir` in your client and in Terminal.
- **Shared memory.** Each session has its own local history, but Dot can share memory across sessions. A separate sign-in profile isolates credentials only.
- **Tools.** Standalone clients can connect to [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) servers over stdio. Your client must approve each tool call. Starting an MCP server runs code on your Mac, so configure only servers you trust.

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
