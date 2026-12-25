# Dots ACP compatibility

## Rust 0.5.1

The default standalone server runs **stable ACP v1** (`protocolVersion == 1`)
over newline-delimited JSON-RPC 2.0 on stdio, so existing ACP v1 and T3 Code
clients experience zero preview protocol churn. Developers who want to opt into
the ACP v2 preview can pass **`--experimental-acp-v2`** to enable automatic
**ACP v1 / ACP v2** negotiation (`protocolVersion == 1` → v1,
`protocolVersion >= 2` → v2). Optional `--acp-v1` and `--acp-v2` flags pin a
single protocol version; `--t3-compat` remains pinned to ACP v1 and cannot be
combined with `--experimental-acp-v2` or `--acp-v2`.

Each session has a distinct ID, a canonical working directory, an ordered
prompt queue and an owner-private SQLite event history. One live connection
can hold the session lease. The local CLI runs in the requested directory.
The remote Dot room shares memory across logical sessions.

- **ACP v1**: `session/load` replays saved events; `session/resume` restores
  current state without replay; `session/close` detaches the session and
  terminates local MCP processes. Supports text, resource links, embedded text
  context (`embeddedContext`), and local PNG/JPEG attachments. Standalone v1
  sessions support permission-gated stdio MCP. The T3 compatibility path keeps
  separate owner verification and does not attach the T3 bridge. HTTP and SSE
  MCP transports are unavailable.
- **ACP v2**: Built on the pinned official Rust SDK (`agent-client-protocol`
  `5.10.0`, schema `1.26.1`), supporting `session/new`, `session/list`
  (including `archived` filters `exclude`, `include`, and `only`),
  `session/resume` (with `replayFrom: {"type": "start"}` and `replay_complete`),
  `session/prompt` (atomic message insertion + `messageId` + `idempotencyKey`
  replay across restarts), `session/cancel`, `session/close`, `session/delete`,
  `session/archive`, `session/unarchive`, `session/status`,
  `session/set_title`, `auth/status`, `state_update` (including
  `requires_action`), permission-gated stdio MCP (`capabilities.session.mcp.stdio`,
  `session/request_permission`, `tool_call_update`), text, resource links,
  embedded text context (`embeddedContext`), local PNG/JPEG attachments, and
  opt-in `--isolated-profile` Terminal Auth (`capabilities.auth.terminal`). v2
  does not advertise HTTP/ACP MCP transports, system prompts, or remote
  cancellation.
- **Delivery & recovery (v1 & v2)**: Interrupted native work may remain
  `unknown` after restart. A `cancelled` prompt result marks the end of local
  ACP updates. If a request may have reached Dot, remote cancellation and
  delivery remain unconfirmed. Use `dots recover` for read-only recovery.
  Avoid retrying an uncertain submission. Recovery checks both the conversation
  and its logical session, preserves FINAL fragments with gaps until complete,
  and preserves interleaved image/text order.

## Reproducible protocol & coverage tests

The official [ACP TCK](https://agentclientprotocol.com/libraries/testing)
at revision `9ac481c8f418471fe53cc3305990cba219f8345c` uses schema
`6cfd016aa671d049c7ae35a0354f09b68168050c`. Against the isolated deterministic
execution backend (default command for ACP v1; `--experimental-acp-v2` for
dual-protocol ACP v2) with a persistent state directory:

- **ACP v1**: **41/41 mandatory PASS** (0 fail, 0 skip), **8 capability PASS**
  (including `embeddedContext`; 59 conditional skips for unadvertised
  capabilities), **20 advisory PASS**, **4 informational PASS**, **0 failures**
  across all tiers (`conformant: true`).
- **ACP v2**: **30 mandatory PASS** (0 fail, 4 conditional skips:
  `ACP-AUTH-001`/`006`/`206` when `authMethods` is empty and `ACP-JSONRPC-202`
  when no agent-initiated request occurs; `ACP-INIT-208` passes via dual
  negotiation), **88 capability PASS** (including `session/archive` +
  `session/unarchive` 6/6, `session/status` 1/1, `session/set_title` 4/4,
  `session/delete` 4/4, `auth/status` 2/2, `embeddedContext` 1/1,
  `ACP-MCP-203`, and cross-restart idempotency `ACP-PROMPT-218`; 123
  conditional skips for unadvertised/unobserved features), **38 advisory PASS**
  (including `ACP-MCP-201`/`204`/`205` and `ACP-SESSION-006` stdio MCP canary
  leak check), **5 informational PASS**, **0 failures** across all tiers
  (`conformant: true`).
- **LLVM source-based coverage (`./rust/check-coverage.sh --enforce`)**:
  **ACP v1 scope = 95.21%** (>= 95.0%), **ACP v2 scope = 95.15%** (>= 95.0%).

Line coverage across all Rust source files was 86.73%. The protocol scopes above exclude native transport and other infrastructure.

These fixture results verify the protocol router, handlers, and durable SQLite
session history. They do not certify provider-side cancellation, private native
Dot rooms, or live account execution; the release executable has no synthetic
backend.

```sh
cd rust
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
