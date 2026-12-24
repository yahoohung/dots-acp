<h1 align="center">
  <img src="assets/dots-acp.png" alt="" width="80" height="80"><br>
  Dots ACP
</h1>

<p align="center"><strong>Bring ChatGPT Dots to your favorite ACP client.</strong></p>

<p align="center">
  <a href="https://github.com/yahoohung/dots-acp/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/yahoohung/dots-acp"></a>
  <a href="#install"><img alt="macOS" src="https://img.shields.io/badge/platform-macOS-343941"></a>
  <a href="#supported-features"><img alt="ACP v1" src="https://img.shields.io/badge/ACP-v1-0e766e"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

**Your Codex limit might not be your Dots limit.**

Dots and Codex usage may be counted separately, even on the same ChatGPT account. So if you’ve reached your Codex limit, you may still be able to keep working with Dots.

No OpenAI API key required.

> [!NOTE]
> Dots ACP is an independent, unofficial project. It is not affiliated with or endorsed by OpenAI.

[Install](#install) · [Connect a client](#connect-a-client) · [Supported features](#supported-features) · [Usage limits](#usage-limits) · [Troubleshooting](#troubleshooting) · [Privacy](#sessions-and-privacy)

![How Dots ACP bridges ChatGPT Dots to any ACP client using start/end hash framing and clean stripped replies.](assets/dots-framing.png)

*How Dots ACP works: each native ChatGPT Dots CLI turn is wrapped in a correlated start/end hash envelope (`R…` / `END…`), verified for session scope and `FINAL` completion, and stripped before the clean reply is delivered to your ACP client.*

## Before you start

You’ll need [ChatGPT for Mac](https://openai.com/chatgpt/download/) in your Applications folder, a ChatGPT account with access to Dots, and an internet connection. Your copy of ChatGPT must include the native Dot CLI.

Dots ACP runs locally. Your client talks to it over standard input and output (stdio) using [Agent Client Protocol](https://agentclientprotocol.com/) v1. The native CLI sends your messages to ChatGPT Dots. Your account’s [usage limits](#usage-limits) apply.

## Install

Both macOS builds are signed with a Developer ID certificate and notarized by Apple. You don’t need Rust to install either build.

Run this in Terminal to install or upgrade to [v0.4.1](https://github.com/yahoohung/dots-acp/releases/tag/v0.4.1). The [installer](https://github.com/yahoohung/dots-acp/blob/v0.4.1/install.sh) picks the right build for your Mac and verifies its SHA-256 checksum and code signature.

```sh
curl -fsSL https://raw.githubusercontent.com/yahoohung/dots-acp/v0.4.1/install.sh -o install-dots-acp.sh &&
  sh install-dots-acp.sh
```

**Copy the full path** after `Installed`. You’ll use it in your client. The last line should read `0.4.1`. If you’re upgrading, restart the Dots ACP server in your client.

<details>
<summary>Manual downloads and Intel compatibility</summary>

### Manual downloads

[Apple silicon](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-aarch64.tar.gz) · [Intel](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/dots-acp-0.4.1-darwin-x86_64.tar.gz) · [SHA-256 checksums](https://github.com/yahoohung/dots-acp/releases/download/v0.4.1/SHA256SUMS)

Verify the archive against the checksums, extract `dots-acp`, and move it to `~/.local/bin` to use the commands below. The prebuilt adapter requires no Node.js, Python, or Homebrew.

The Intel build was tested under Rosetta on Apple silicon. It still needs a compatible ChatGPT app. [OpenAI lists January 15, 2027, as the end of Intel Mac support](https://help.openai.com/en/articles/9275200-using-the-chatgpt-macos-app).

</details>

## Connect a client

### 1. Choose how to sign in

**Already signed in to the native CLI?** To reuse that login, run the check below and leave the client’s arguments field empty.

```sh
"$HOME/.local/bin/dots-acp" doctor
```

**Prefer a separate login?** Run these commands and add `--isolated-profile` to your client’s arguments. Clients that support ACP Terminal Auth can also start sign-in for this profile.

```sh
"$HOME/.local/bin/dots-acp" login --isolated-profile
"$HOME/.local/bin/dots-acp" doctor --isolated-profile
```

`doctor` checks the CLI, sign-in status, connectivity, and protocol support without sending a model prompt. A successful sign-in alone doesn’t confirm that your account has Dots access.

### 2. Add a custom server

| Client setting | Value |
| --- | --- |
| Name | `Dots ACP` |
| Transport | `stdio` |
| Command | The full path printed by the installer |
| Arguments | Leave empty for your existing login or enter `--isolated-profile` for a separate login. |

If your client expects a JSON array, use `[]` or `["--isolated-profile"]`. Keep arguments out of the command field.

**Lost the path?** Run this in Terminal and paste the output into the command field. Some clients don’t expand `~` or `$HOME`.

```sh
printf '%s\n' "$HOME/.local/bin/dots-acp"
```

### 3. Try a message

Select **Dots ACP** in your client, start a conversation, and send a short message such as “Reply with the word hello.” A reply in the same conversation confirms the full path from your client to Dots and back. This step uses your account’s allowance.

## Recover a reply

If your client disconnects or reports unconfirmed delivery, reopen the **original conversation** in your ACP client. Send the following line as a chat message.

```text
dots recover
```

Dots ACP checks local delivery records and native conversation history without resending your prompt.

| What you see | What to do |
| --- | --- |
| A complete reply | Continue the conversation. |
| A missing part | Dots ACP keeps the parts it found. Try `dots recover` again later. |
| `unknown` | Delivery is still unconfirmed. Check again before repeating the request. |

Canceling stops updates in your client. Dots may still finish the work, so repeating the original prompt can duplicate it.

## Supported features

| Feature | Support in v0.4.1 |
| --- | --- |
| Platform | macOS on Apple silicon and Intel. No Windows or Linux builds. |
| Clients | T3 Code and compatible ACP v1 clients over stdio on macOS. ACP v2 is unavailable. |
| Messages | Text, Markdown, code blocks, and up to four local PNG or JPEG images. Include text with images. Each image can be up to 10 MiB, with a 20 MiB total per prompt. |
| Sessions | Create, load, resume, and close sessions. Load replays saved events. Resume restores the current state without replay. |
| Tools | Standalone clients can use local [MCP](https://modelcontextprotocol.io/) servers over stdio. Each tool call requires client approval. The adapter’s MCP integration is disabled in T3 compatibility mode. HTTP and SSE are unsupported. |
| Authentication | ChatGPT sign-in through the native CLI. Dots ACP doesn’t accept OpenAI API keys. Third-party tools may require their own credentials or software. |

**Compatibility testing.** Version 0.4.1 passed all 41 mandatory requirements in the [official ACP v1 conformance suite](https://agentclientprotocol.com/libraries/testing) with an isolated test backend. The native CLI and T3 Code integration were tested separately. Available features depend on your client.

## Usage limits

> [!IMPORTANT]
> **ChatGPT Dots and Codex usage limits (Xmas ’26)**
>
> **Unofficial observation.** Dots may have a separate allowance from Codex. Depending on your account, you may still be able to use Dots after reaching your Codex limit. These limits can change.
>
> **Dots quota checks are unavailable.** The native CLI’s current API doesn’t reliably report Dots usage, remaining allowance, or reset time. Dots ACP never estimates these figures from your Codex quota. An unknown balance doesn’t mean you’ve reached your limit.

## Troubleshooting

Use the same profile in Terminal and in your client. For a separate login, add `--isolated-profile` to `status` and `doctor` commands.

| Symptom | First step |
| --- | --- |
| The server won’t start | Run `~/.local/bin/dots-acp --version` and check the full executable path in your client. |
| Terminal stays blank | Running `dots-acp` alone starts the server and waits for your client. Press Control-C to stop it. |
| The client keeps asking you to sign in | Run `~/.local/bin/dots-acp status`. Compare the profile flag and any custom `--state-dir` path with your client settings. |
| The native CLI is missing | Check that ChatGPT is installed in Applications and includes the Dot CLI. |
| A network check fails | Run `~/.local/bin/dots-acp doctor --offline` to check the local setup separately. |
| A reply disappears | [Recover the reply](#recover-a-reply) in the original conversation. |

<details>
<summary>More CLI commands</summary>

| Task | Command |
| --- | --- |
| Print a JSON report | `~/.local/bin/dots-acp doctor --json` |
| Use device authorization for a separate profile | `~/.local/bin/dots-acp login --isolated-profile --device-auth` |
| Sign out of the separate profile | `~/.local/bin/dots-acp logout --isolated-profile` |
| List all options | `~/.local/bin/dots-acp --help` |

</details>

## Sessions and privacy

**Keep your state directory private.** Dots ACP stores history and delivery records in `~/.local/state/t3-dots-acp` by default. They can include prompts, images, replies, and tool results. Closing a session keeps its history. To change the directory, use the same absolute path with `--state-dir` in Terminal and in your client.

Each session has its own local history, but Dots can share memory across sessions. A separate login profile isolates credentials only. Configure only trusted MCP servers because starting a server runs code on your Mac.

## Build from source

For development, install Xcode Command Line Tools and Rust 1.100 or later. From the repository root, run the following commands.

```sh
cd rust
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
./build-release.sh
```

The build produces a local executable. Release signatures and notarization apply to published binaries only.

## License

The [MIT License](LICENSE) covers the adapter. ChatGPT, the native CLI, and other dependencies remain subject to their respective terms.
