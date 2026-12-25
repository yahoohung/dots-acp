# ACP v2 opt-in dual-protocol support (v0.6.0)

The standalone macOS executable defaults to **stable ACP v1** over stdio.
Passing **`--experimental-acp-v2`** enables automatic **ACP v1**
(`protocolVersion == 1`) and **ACP v2** (`protocolVersion >= 2`) negotiation.
Optional `--acp-v1` and `--acp-v2` flags pin a single protocol version.
`--t3-compat` remains pinned to ACP v1 for existing T3 Code integrations and
cannot be combined with `--experimental-acp-v2` or `--acp-v2`.

## Protocol and execution

- The SDK is pinned to `agent-client-protocol` 5.10.0 with schema 1.26.1.
  The conformance suite uses TCK `9ac481c8f418471fe53cc3305990cba219f8345c`
  and schema `6cfd016aa671d049c7ae35a0354f09b68168050c` (v2 beta.7).
- Pre-initialization routing validates JSON-RPC framing (rejecting duplicate
  keys with `-32700`, batches with `-32600`, malformed `protocolVersion` with
  `-32602`, `protocolVersion == 0` with `-32022` and
  `data: {"requested": 0, "supported": [1, 2]}`, and non-`initialize` requests
  with `-32600`) while keeping the connection uninitialized until a valid
  `initialize` selects v1 or v2.
- Sessions support `session/new`, `session/list` (with `archived` filter
  `exclude`, `include`, `only`, rejecting unknown filter values with `-32602`),
  `session/resume`, `session/prompt`, `session/cancel`, `session/close`,
  `session/delete`, `session/archive`, `session/unarchive`, `session/status`,
  and `session/set_title`, plus `auth/status`. Session history, titles,
  archived state, activity timestamps, and retained idempotency keys are stored
  in SQLite (with automatic schema migration for existing v2 databases). A
  session lease prevents simultaneous writers. Native and isolated profiles
  have separate histories. Use a separate state directory for each account.
- The user message and its key commit together before the prompt response.
  The response contains the message ID. Wait for a running state and the
  subsequent idle state with a stop reason before treating the work as done.
  The session holds later prompts in order. Cancellation withdraws held
  requests before insertion. An existing key returns its original ID across
  process restarts without dispatching another request.
- Resume with `replayFrom: {"type":"start"}` for ordered message snapshots
  followed by `replay_complete`. Every successful resume sends current
  session information (title and last activity) and foreground state before the
  response.
- `session/delete` cancels any active turn and held prompts first, emits the
  `cancelled` idle state before responding, and permanently removes session
  rows and lock files; deleting an unknown or already-deleted session succeeds
  silently.
- `session/archive` cancels any active turn and held prompts first, emits the
  `cancelled` idle state before responding, detaches the session, and persists
  `archived = 1`; `session/unarchive` clears `archived = 0`. Both are
  idempotent on existing sessions and return `-32002` with `data.sessionId` for
  unknown sessions.
- `session/status` returns `status: "open"` with the current foreground `state`
  snapshot for active sessions, `status: "saved"` for closed persisted
  sessions, and `-32002` with `data.sessionId` for unknown sessions.
- `session/set_title` normalizes and persists titles on active, mid-turn, or
  closed sessions without interrupting running work, emits `session_info_update`
  on active sessions, and returns `-32002` for unknown sessions or `-32602` for
  empty/control-character titles.
- Native execution uses the same signed-in CLI, recovery journal, and
  interleaved image/text staging as the standalone v1 adapter. The native Dot
  room shares memory. An idle cancellation ends local foreground work. Possible
  remote delivery is recorded separately and may result in `unknown` on resume.
- Text, resource links, text embedded context (`embeddedContext`), and local
  PNG or JPEG attachments are supported. Binary embedded blobs are rejected.
  Standalone v2 sessions support permission-gated stdio MCP
  (`capabilities.session.mcp.stdio`): unsupported transports, duplicate names,
  relative commands, and invalid/duplicate env names fail with `-32602`;
  well-formed unlaunchable stdio servers are skipped per `ACP-MCP-201`;
  configured env values are redacted from tool outputs and never leaked to
  stdout/stderr; tool execution requires explicit per-request client approval
  via `session/request_permission` (with `requires_action` state updates,
  `tool_call_update` status transitions, and `$/cancel_request` on session
  cancellation). HTTP/ACP MCP transports, system prompts, and remote
  termination are not advertised.
- `auth/status` reports truthful local auth state (`authenticated`,
  `unauthenticated`, or `unknown`) without requiring login. Use
  `--isolated-profile` for Terminal Auth. The descriptor is sent only to
  clients advertising `capabilities.auth.terminal`. A signed-out profile cannot
  create, list, rename, delete, or resume a session.

## Message links

In v0.6.0, the v2 preview exposes `nodeId` and `parentNodeId` under
`params.update._meta["io.github.yahoohung/dotsCli"]`. Clients can group
reply parts by node and trace a message to its parent within the same
session. The first parent is `null`. Older messages may lack this metadata.
These links do not isolate memory in the native Dot room.

## Verification

From `rust/` with the pinned TCK and `llvm-tools` installed:

```sh
./check-coverage.sh --enforce --show-uncovered
cargo build --locked --offline --example tck_fixture_agent
fixture="${CARGO_TARGET_DIR:-target}/debug/examples/tck_fixture_agent"
acp-tck --protocol-version 1 --timeout 15 \
  --agent-env "DOTS_ACP_STATE_DIR=/tmp/dots-tck-v1" \
  --cancel-prompt 'TCK synthetic slow cancellation marker' -- "$fixture"
acp-tck --protocol-version 2 --timeout 15 \
  --agent-env "DOTS_ACP_STATE_DIR=/tmp/dots-tck-v2" \
  --cancel-prompt 'TCK synthetic slow cancellation marker' -- "$fixture" --experimental-acp-v2
```

The `0.6.0` fixture achieved (default command for v1; `--experimental-acp-v2`
for dual-protocol v2):

- **ACP v1**: 41/41 mandatory PASS, 8 capability PASS (`embeddedContext` +
  session/image capabilities), 20 advisory PASS, 4 informational PASS,
  **0 failures** (`conformant: true`).
- **ACP v2**: 30 mandatory PASS (`ACP-INIT-208` passes via dual negotiation;
  4 conditional mandatory skips: `ACP-AUTH-001`, `ACP-AUTH-006`, `ACP-AUTH-206`
  when `authMethods` is empty and `ACP-JSONRPC-202` when no agent-initiated
  request is emitted), **88 capability PASS** (`session/archive` +
  `session/unarchive` 6/6, `session/status` 1/1, `session/set_title` 4/4,
  `session/delete` 4/4, `auth/status` 2/2, `embeddedContext` 1/1,
  `ACP-MCP-203`, cross-restart idempotency `ACP-PROMPT-218`),
  **39 advisory PASS** (including `ACP-MCP-201`/`204`/`205` and
  `ACP-SESSION-006`), 5 informational PASS, **0 failures** (`conformant: true`).
- **LLVM source-based coverage**: ACP v1 = **95.31%** (>= 95%), ACP v2 =
  **95.39%** (>= 95%).

The TCK runs against an isolated fixture. The signed macOS binaries were checked separately for protocol negotiation. These checks do not establish live ACP v2 execution against the native service.

## References

- [Initialization](https://agentclientprotocol.com/protocol/v2/initialization)
- [Session setup](https://agentclientprotocol.com/protocol/v2/session-setup)
- [Session titles](https://agentclientprotocol.com/protocol/v2/session-titles)
- [Prompt lifecycle](https://agentclientprotocol.com/protocol/v2/prompt-lifecycle)
- [Rust SDK](https://github.com/agentclientprotocol/rust-sdk)
