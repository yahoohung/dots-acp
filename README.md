<h1 align="center">
  <img src="assets/dots-acp.png" alt="" width="80" height="80"><br>
  Dots — ChatGPT Dots ACP Adapter
</h1>

**Use ChatGPT Dots in [VS Code](#vs-code), [T3 Code](#t3-code), [Zed](#zed), [JetBrains IDEs](#jetbrains-ides) and [other ACP clients](#other-acp-clients).**

Dots is an open-source, standalone [Agent Client Protocol (ACP)](https://agentclientprotocol.com/) adapter for macOS. It connects your editor to the native Dot CLI through your existing ChatGPT sign-in. Ask your dot to fix a failing test, review a diff or edit local files.

- **ACP v1 over stdio** by default, with an optional [ACP v2 preview](#acp-v2-preview).
- **No OpenAI API key or T3 Code installation required.** The prebuilt adapter runs without Rust, Python or Node.js.
- **Submitted to the [ACP Registry](https://agentclientprotocol.com/get-started/registry).** [Install Dots today](#install) and add it as a local command without waiting for the listing.

<p align="center">
  <a href="https://github.com/yahoohung/dots-acp/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/yahoohung/dots-acp"></a>
  <a href="#install"><img alt="macOS" src="https://img.shields.io/badge/platform-macOS-343941"></a>
  <a href="#supported-features"><img alt="ACP v1" src="https://img.shields.io/badge/ACP-v1-0e766e"></a>
  <a href="#acp-v2-preview"><img alt="ACP v2 preview" src="https://img.shields.io/badge/ACP%20v2-preview-6e40c9"></a>
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

**[Install v0.6.1](#install)** · [Connect your client](#connect-a-client) · [FAQ](#frequently-asked-questions) · [Usage limits](#usage-limits) · [Troubleshooting](#troubleshooting) · [Run the tests](#acceptance-test-suite)

**Reached your Codex limit?** Your dot may still be able to help. [See how shared usage limits work](#usage-limits).

## Before you start

You’ll need [ChatGPT for Mac](https://openai.com/chatgpt/download/) in Applications, an account with Dots access, and an internet connection. Make sure your copy of ChatGPT includes the native Dot CLI.

The prebuilt adapter requires no Rust installation.

`dots-acp` is an independent [Agent Client Protocol](https://agentclientprotocol.com/) adapter, unaffiliated with OpenAI. It runs on your Mac and sends your messages to ChatGPT through the native CLI. [What stays on your Mac?](#sessions-and-privacy)

**Working with long logs?** [Split long inputs and continue partial replies](#long-messages-and-conversation-links).

## Install

Run this in Terminal to install or upgrade to [v0.6.1](https://github.com/yahoohung/dots-acp/releases/tag/v0.6.1). The [installer](https://github.com/yahoohung/dots-acp/blob/v0.6.1/install.sh) selects the Apple silicon or Intel build and checks its SHA-256 checksum and code signature. Both builds are signed with a Developer ID certificate and notarized by Apple.

```sh
curl -fsSL https://raw.githubusercontent.com/yahoohung/dots-acp/v0.6.1/install.sh -o install-dots-acp.sh &&
  sh install-dots-acp.sh
```

**Copy the full path** after `Installed`. You’ll use it in your client. The last line should read `0.6.1`. If you’re upgrading, restart the **Dots** (`dots-acp`) server in your client.

<details>
<summary>Manual downloads and Intel compatibility</summary>

### Manual downloads

[Apple silicon](https://github.com/yahoohung/dots-acp/releases/download/v0.6.1/dots-acp-0.6.1-darwin-aarch64.tar.gz) · [Intel](https://github.com/yahoohung/dots-acp/releases/download/v0.6.1/dots-acp-0.6.1-darwin-x86_64.tar.gz) · [SHA-256 checksums](https://github.com/yahoohung/dots-acp/releases/download/v0.6.1/SHA256SUMS)

Verify the archive against the checksums, extract `dots-acp`, and move it to `~/.local/bin` to use the commands below. The prebuilt adapter requires no Node.js, Python, or Homebrew.

The Intel build was tested under Rosetta on Apple silicon. It still needs a compatible ChatGPT app. [OpenAI lists January 15, 2027, as the end of Intel Mac support](https://help.openai.com/en/articles/9275200-using-the-chatgpt-macos-app).

</details>

## Connect a client

Dots runs independently of the ACP Registry and T3 Code. In your client, look for **Local ACP command**, **Custom Agent**, or **External Agent**. Clients limited to registry entries need a manual command option or an ACP extension. An MCP server setting alone won’t work.

If you use a remote workspace, check where the client starts agent processes. The executable, ChatGPT app, and sign-in must be available on that Mac. A Linux container can’t run the macOS binary.

### 1. Check your sign-in

Run this in Terminal on the Mac that will launch Dots.

```sh
"$HOME/.local/bin/dots-acp" doctor
```

`doctor` checks the CLI, sign-in, connectivity, and protocol support without sending a model prompt. A successful sign-in alone doesn’t confirm Dots access.

<details>
<summary>Use a separate login</summary>

```sh
"$HOME/.local/bin/dots-acp" login --isolated-profile
"$HOME/.local/bin/dots-acp" doctor --isolated-profile
```

Add `--isolated-profile` to your client’s arguments. Clients that support ACP Terminal Auth can also start this sign-in.

</details>

### 2. Add Dots to your client

| Setting | Value |
| --- | --- |
| Name | `Dots` |
| Transport | `stdio` |
| Command | The full path after `Installed` |
| Arguments | Leave empty for your existing login. Use `--isolated-profile` for a separate login. |

If your client expects a JSON array, use `[]` or `["--isolated-profile"]`. Keep arguments out of the command field. ACP v1 is the default. [ACP v2 options](#acp-v2-preview) are available for clients that support the preview.

**Lost the path?** Run this in Terminal and paste the output into the command field. Some clients don’t expand `~` or `$HOME`.

```sh
printf '%s\n' "$HOME/.local/bin/dots-acp"
```

Choose your client below. In each JSON example, replace `/absolute/path/to/dots-acp` with the path you copied. If the settings object already exists, add just the `Dots` entry alongside your other agents.

These instructions follow the linked client documentation. The [adapter tests](#supported-features) cover the protocol. Use [the first message](#3-try-a-message) to verify delivery in your editor.

#### T3 Code

1. Open **Settings → Providers → Add provider → Show more → Local ACP command**.
2. Enter `Dots` as the display name, paste the executable path, and leave arguments empty. For a separate login, add `--isolated-profile` on its own row.
3. Save the provider and select **Dots** in a new thread.

Existing installations using `--t3-compat` should keep their arguments. See [T3 compatibility mode](CLIENTS.md#t3-code) and [T3 Code’s ACP provider guide](https://github.com/pingdotgg/t3code/blob/main/docs/user/providers-acp.md).

#### VS Code

Install [ACP Client for VS Code](https://marketplace.visualstudio.com/items?itemName=formulahendry.acp-client) (`formulahendry.acp-client`). This extension requires Node.js 18+ and provides its own chat panel. Open **Preferences: Open User Settings (JSON)** from the Command Palette and merge in these settings.

```json
{
  "acp.agents": {
    "Dots": {
      "command": "/absolute/path/to/dots-acp",
      "args": [],
      "env": {}
    }
  }
}
```

Open **ACP Client** in the Activity Bar and click **Dots** to connect. The [extension](https://github.com/formulahendry/vscode-acp#extension-settings) logs protocol traffic by default. Set `"acp.logTraffic": false` in user settings to disable it before sharing sensitive prompts.

#### Zed

Open your Zed user settings (by default, `~/.config/zed/settings.json` on macOS). Add Dots as a [custom external agent](https://zed.dev/docs/ai/external-agents).

```json
{
  "agent_servers": {
    "Dots": {
      "type": "custom",
      "command": "/absolute/path/to/dots-acp",
      "args": []
    }
  }
}
```

In the **Agent Panel**, choose **Dots** from the new-thread menu.

#### JetBrains IDEs

In [JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html), open **AI Chat** and choose **Add Custom Agent** from the upper-right menu. Edit the file it opens (`~/.jetbrains/acp.json`).

```json
{
  "agent_servers": {
    "Dots": {
      "command": "/absolute/path/to/dots-acp",
      "args": [],
      "env": {}
    }
  }
}
```

Save the file and select **Dots** in AI Chat.

#### Other ACP clients

Use the [ACP client directory](https://agentclientprotocol.com/get-started/clients) to find your editor’s integration. For any client that can spawn a local ACP v1 process, use the command and arguments above. No port, URL, API key, or `acp` subcommand is needed.

<details>
<summary>Building a client? Check the ACP v1 handshake without sending a prompt</summary>

Run this in Terminal with the default installation path.

```sh
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}' |
  "$HOME/.local/bin/dots-acp"
```

Expect a JSON-RPC response with `id: 1`, `result.protocolVersion: 1`, and `result.agentInfo.name: "dots-acp"`. This checks process startup and protocol negotiation only.

In your client, keep stdin open and exchange one JSON-RPC message per line. After initialization, handle authentication if required, send `session/new` with an absolute `cwd` and `mcpServers: []`, then use the returned `sessionId` for `session/prompt`. Display text from `session/update` notifications as it arrives. See the [ACP prompt turn specification](https://agentclientprotocol.com/protocol/v1/prompt-turn).

</details>

### 3. Try a message

Select **Dots**, open a conversation, and send this short message.

> Reply with the word hello.

If you see the reply in that conversation, your client can reach Dots. Next, try pasting a failing test or sharing a screenshot. If you don’t get a reply, [check your setup](#troubleshooting).

## Recover a reply

If your client disconnects or reports unconfirmed delivery, reopen the **original conversation** in your ACP client. Send the following line as a chat message.

```text
dots recover
```

`dots-acp` checks local delivery records and native conversation history without resending your prompt.

| What you see | What to do |
| --- | --- |
| A complete reply | Continue the conversation. |
| A missing part | `dots-acp` keeps the parts it found. Try `dots recover` again later. |
| `unknown` | Delivery is still unconfirmed. Check again before repeating the request. |

Canceling stops updates in your client. Dots may still finish the work, so repeating the original prompt can duplicate it.

## Long messages and conversation links

Here are three ways to keep your place when working with long logs or switching between conversations.

- **Send a long log.** With input splitting enabled, the adapter waits for confirmation of each intermediate piece before sending the next.
- **Continue a partial reply.** Try `dots recover` first. If the reply is paused, send `dots continue` in the same conversation. You can also set a limit on automatic continuations.
- **Follow a conversation.** A client can use `nodeId` and `parentNodeId` to match a reply to its prompt, even when you switch between chats.

Input splitting and automatic continuation are off by default. Both can send extra requests to Dots. To try the settings used in the acceptance tests, set `DOTS_ACP_INPUT_CHUNK_CHARS=22400` and `DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS=2` in your client’s server environment, then restart the server. See [settings and recovery commands](rust/README.md#long-messages-and-conversation-links). These features work with ACP v1. You don’t need to enable ACP v2.

## Usage limits

**Your Codex limit might not be your Dots limit.** [OpenAI’s guidance for Plus, Pro, and Business](https://help.openai.com/en/articles/20001625-understanding-chatgpt-and-codex-shared-usage-limits) explains the distinction.

Work your dot handles directly currently leaves the shared allowance unchanged. If your dot starts a separate ChatGPT or Codex task, **that task counts**. This distinction matters even for a small edit like this one.

> In `notes.txt`, change the meeting time to 3 pm. Leave everything else as it is.

The adapter asks your dot to handle the work itself. If that would require a separate ChatGPT or Codex task, it asks your dot to stop and explain why. The adapter adds this instruction to every request, including input fragments and continuations. You don’t have to type it.

The instruction gives your dot no additional file access. The adapter can’t enforce how your dot makes the edit, and the changed file alone can’t tell you whether the task counted toward your allowance.

Check **Settings → Usage** in ChatGPT for your shared allowance and reset time. The native CLI doesn’t reliably report a separate Dots balance. Enterprise workspaces have [separate billing guidance](https://help.openai.com/en/articles/20001641-pricing-and-billing-for-dots-in-chatgpt-enterprise).

## Supported features

| v0.6.1 | What you can do |
| --- | --- |
| Clients | Use an ACP v1 client that can launch a local server over stdio on macOS. Windows and Linux builds are unavailable. |
| Messages | Send text, Markdown, code blocks, resource links, or embedded text context. |
| Images | Attach up to four local PNG or JPEG files with a text prompt. Each image can be up to 10 MiB, with a 20 MiB total. |
| Conversations | Create, load, resume, and close sessions. Loading replays saved events. Resuming restores the current state without replay. |
| Tools | Connect trusted local [MCP](https://modelcontextprotocol.io/) servers over stdio. Each call requires client approval. HTTP and SSE are unsupported. Some [client integrations](CLIENTS.md) manage their own tools. |
| Sign-in | Use your native CLI login or a separate profile. Third-party tools may require their own credentials or software. |

With an isolated test backend, v0.6.1 passed all 41 mandatory [ACP v1 conformance checks](https://agentclientprotocol.com/libraries/testing). The [compatibility report](ACP-COMPATIBILITY.md) lists the tested revisions, conditional skips, and the checks run with the native CLI.

<details>
<summary>How the adapter matches replies to conversations</summary>

```mermaid
sequenceDiagram
    participant E as Your ACP client
    participant A as Dots ACP
    participant D as Native Dot CLI
    E->>A: Send a prompt in the current session
    A->>D: Add request, session and parent IDs
    D-->>A: Return one or more reply parts
    A->>A: Verify IDs and part order
    A-->>E: Deliver the reply without control markers
    E->>A: Reopen the conversation
    A-->>E: Replay saved messages locally
```

The adapter checks each reply against the original request and conversation. It removes the control markers before showing the reply. Reopening a saved conversation sends no new prompt to your dot.

</details>

## ACP v2 preview

Version 0.6.1 uses ACP v1 by default. If your client supports ACP v2, you can also list, rename, archive, and delete sessions. Add one protocol flag to your client’s arguments to choose how it connects.

| Flag | Behavior |
| --- | --- |
| *(none)* or `--acp-v1` | Stable ACP v1 only (default). |
| `--experimental-acp-v2` | Auto-negotiates ACP v1 (`protocolVersion: 1`) or ACP v2 (`protocolVersion >= 2`) per connection. |
| `--acp-v2` | Pins the server to experimental ACP v2 only (rejects v1 with `-32022`). |

Protocol flags are mutually exclusive. See the [ACP v2 preview notes](research/acp-v2/README.md) for details.

## Frequently asked questions

### Can I use ChatGPT Dots in VS Code?

Yes. Install [ACP Client for VS Code](#vs-code), add the local `dots-acp` executable and open the extension’s chat panel. The extension requires Node.js 18+ even though the adapter itself has no Node.js dependency.

### Can I use Dots without T3 Code?

Yes. Launch `dots-acp` with no arguments for a standalone ACP v1 connection. No T3 database or provider ID is required. Existing T3 users can keep their [compatibility settings](CLIENTS.md#t3-code).

### Do I need to wait for the ACP Registry listing?

No. [Install the macOS release](#install) and use your client’s custom agent option. If your client only allows registry entries, you’ll need an integration that accepts local commands.

### Do I need an OpenAI API key?

No. Dots uses your native ChatGPT sign-in. Your account needs Dots access. [Check your setup](#1-check-your-sign-in) before starting a conversation.

### Does work by my dot use my Codex allowance?

According to [OpenAI’s guidance](#usage-limits), work your dot handles directly currently leaves the shared ChatGPT and Codex allowance unchanged. Separate ChatGPT or Codex tasks it starts can count toward that allowance.

### Which editors can connect to ChatGPT Dots?

See the setup guides for [T3 Code](#t3-code), [VS Code](#vs-code), [Zed](#zed) and [JetBrains IDEs](#jetbrains-ides). For another editor, check whether it can [launch a custom ACP v1 agent over stdio](#other-acp-clients).

### Does Dots run on Windows or Linux?

The adapter runs on macOS and requires ChatGPT for Mac. For remote development, check which machine actually launches the agent.

### What’s the difference between ACP and MCP?

ACP connects your editor to an agent. MCP connects an agent to tools and data sources. Add Dots in your editor’s ACP settings. See [supported features](#supported-features) for MCP transport and approval requirements.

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
| Enable ACP v1/v2 auto-negotiation (preview) | `~/.local/bin/dots-acp --experimental-acp-v2` |
| Pin server to experimental ACP v2 only | `~/.local/bin/dots-acp --acp-v2` |
| Pin server to stable ACP v1 only (default) | `~/.local/bin/dots-acp --acp-v1` |
| Print a JSON report | `~/.local/bin/dots-acp doctor --json` |
| Use device authorization for a separate profile | `~/.local/bin/dots-acp login --isolated-profile --device-auth` |
| Sign out of the separate profile | `~/.local/bin/dots-acp logout --isolated-profile` |
| List all options | `~/.local/bin/dots-acp --help` |

</details>

## Sessions and privacy

**Keep your state directory private.** New installations store history and delivery records in `~/.local/state/dots-acp`. Upgrades can [reuse an existing state directory](CLIENTS.md#upgrading-from-060-or-earlier) without moving your files. Your history can include prompts, images, replies, and tool results. Closing a session keeps its history. To change the directory, use the same absolute path with `--state-dir` in Terminal and in your client.

Each session has its own local history. Your dot may still share memory across sessions. A separate login profile isolates credentials only. Starting an MCP server runs code on your Mac. Only configure servers you trust.

## Build from source

For development on macOS, install Xcode Command Line Tools and Rust 1.100 or later. The tests also need `python3` on your path. From the repository root, run the following commands.

```sh
cd rust
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
./build-release.sh
```

By default, the executable is `rust/target/release/dots-acp` relative to the repository root. To try this build alongside the stable release, add a separate server in your client with the full path to that executable. Only published binaries carry the release signature and notarization.

## Acceptance test suite

**What happens if you switch chats halfway through editing the same file?** The [v0.6 tests](rust/tests/v06_acceptance_standard.rs) give two conversations access to the same temporary folder. They run the real ACP v1 adapter against a simulated Dot CLI. The files are real, and the tests never contact ChatGPT.

Use the [development prerequisites](#build-from-source), including Python 3. From the repository root, run `cargo fetch --locked --manifest-path rust/Cargo.toml` once while online if you need to download dependencies. Then run the suite offline.

```sh
cd rust
cargo test --locked --offline --test v06_acceptance_standard
```

Expect `2 passed` and `0 failed`. One test runs 18 turns across two conversations. The other checks the instructions sent to the CLI and rejects a reply tagged for the wrong conversation.

| Turns | Scenario | What the test checks |
| --- | --- | --- |
| 1–6 | Edit one line at a time | The chats take turns changing `pending` to `ok` in `rounds.txt`. Each reply includes a code read from that line. All other lines and line breaks stay intact. |
| 7–10 | Switch chats and recall earlier edits | Each chat returns only its own codes. The file stays unchanged. |
| 11–14 | Send long logs and continue a reply | Four long messages, including Chinese text and emoji, arrive in 11 pieces. One reply continues twice. All nine markers in that reply stay in order, and the paragraph breaks survive a reload. |
| 15–18 | Create reports from a CSV | Four new `.txt` reports give the correct row count, quantity, and sales total for each region. All 2,000 rows in `sales.csv` stay unchanged. |

**Why 27 submissions for 18 turns?** The simulated CLI receives 14 short requests, 11 pieces from the four long messages, and two requests to continue a reply.

Across all 36 saved messages, every parent link stays within its conversation. After a server restart, both chats reload without repeating any requests. The adapter’s instruction to handle work directly appears in all 27 submissions and stays out of replies and replays.

**Live results.** In a separate run with the packaged v0.6.0-rc.3 preview and real Dots, all 18 turns passed. The displayed weekly allowance stayed unchanged during the run and the five-minute follow-up. The readings can’t establish the cost of an individual request. See the [live results](ACP-COMPATIBILITY.md#live-file-and-conversation-tests) and [release criteria](rust/TESTING-TDD.md#4-release-acceptance-standard-v060).

The file tests cover targeted text edits and new reports. They don’t cover deleting files, rewriting directories, changing permissions, or pushing to a Git remote.

## License

The [MIT License](LICENSE) covers the adapter. ChatGPT, the native CLI, and other dependencies remain subject to their respective terms.
