# Dots ACP compatibility

## Rust 0.6.1

The macOS adapter starts as an ACP v1 stdio server with no arguments.
The preview supports ACP v2 by explicit opt-in. See the
[client options and upgrade guide](CLIENTS.md) for existing installations.

### Protocol and recovery

| Pinned TCK fixture | Mandatory pass / skip | Capability pass / skip | Advisory pass / skip | Informational pass / skip |
| --- | ---: | ---: | ---: | ---: |
| ACP v1 | 41 / 0 | 8 / 59 | 20 / 33 | 4 / 1 |
| ACP v2 preview | 30 / 4 | 88 / 123 | 39 / 47 | 5 / 5 |

The isolated fixture used the [same pinned revisions](#reproducible-protocol--coverage-tests-for-051)
and recorded zero failures. The v2 fixture advertised no authentication
methods and sent no qualifying agent request. This accounts for the
four conditional mandatory skips listed under 0.6.0.

The public source passed 274 offline tests with 5 ignored by default.
An additional run with daily usage enabled passed 13 CLI and usage tests.
[LLVM line coverage](rust/TESTING-TDD.md#1-coverage-targets-enforced-gate)
was 95.21% for the ACP v1 scope, 95.39% for the v2 scope and 88.63% across
the Rust source tree.

The [18-turn acceptance suite](README.md#acceptance-test-suite) exercised
file edits, conversation links, split input and reply continuation with a
simulated native CLI. Recovery tests covered old and new reply headers,
late acknowledgements after a disconnect, mixed or malformed headers and
literal marker text in messages.

### Signed macOS builds

Both signed builds negotiated ACP versions and replayed two conversations
containing long Unicode messages from 0.6.0 and 0.6.1 fixtures. The Intel
build ran under Rosetta. In a temporary home, the 0.6.0 executable created
a session. Version 0.6.1 reloaded a seeded exchange from the same database
without copying it, and 0.6.0 read it again after rollback. Fresh installations
used the new directory. Neither build followed an unsafe legacy symlink.

Default diagnostics omitted client store information. The opt-in checks
reported whether the store was present. Four native CLI checks covered
startup, short and folded drafts, attachments and message links without
sending a prompt. The earlier live service measurements below apply to the
0.6.0 release candidate. This release did not repeat the live workload.

## Rust 0.6.0

The native reply frame now asks the dot to perform the work itself,
including local file edits, and to stop if it would need a separate
ChatGPT or Codex task. This adds no ACP capability or permission.
Client messages, persisted input, and read-only replay keep their original
content. Staged input still requires an exact acknowledgement on each
intermediate piece.

ACP v1 preserves the paragraph boundary when `dots continue` returns the
next part of a reply, including a late FINAL collected without sending a
new request. The first answer after an input upload starts without an
extra separator. Replaying an older rc.1 conversation can restore the
missing separator between chunks with the same reply and parent IDs.

Version 0.6.0 defaults to ACP v1. The v2 preview
uses the reverse-DNS metadata key `io.github.yahoohung/dotsCli` for
message links and unconfirmed delivery, following ACP-META-204. The v1
key remains `dotsCli`. Clients can read `nodeId` and `parentNodeId`
from the relevant object in `params.update._meta`. Legacy history entries
retain their original payload and can lack these fields.

The pinned TCK ran against the offline fixture for v0.6.0.
It reported zero failures across all four tiers. The numbers below
count requirements, with conditional skips shown separately.

| Version | Mandatory pass / skip | Capability pass / skip | Advisory pass / skip | Informational pass / skip |
| --- | ---: | ---: | ---: | ---: |
| v1 | 41 / 0 | 8 / 59 | 20 / 33 | 4 / 1 |
| v2 preview | 30 / 4 | 88 / 123 | 39 / 47 | 5 / 5 |

The v2 fixture advertised no authentication methods and made no qualifying
agent-initiated request. Those conditions skipped `ACP-AUTH-001`,
`ACP-AUTH-006`, `ACP-AUTH-206` and `ACP-JSONRPC-202`. The v2 metadata
check `ACP-META-204` passed. The pins are the same as the 0.5.1 checks
below. This evidence covers protocol behavior with a synthetic backend.
Native draft checks stop before submission. Separate live ACP v1 trials
on rc.1 covered interleaved recall and staged input acknowledgements.
On rc.2, a controlled MORE followed by manual continuation produced
72 records. The live chunks, reloaded reply and recovered body matched
byte for byte. On rc.3, a plain ACP v1 request through the packaged adapter
changed one line in a temporary local file. The final reply returned a
value present only in the file. The resulting file matched the expected
bytes and loading the session made no new native submission.

A second rc.3 trial sent 64,628 characters in one ACP v1 request. Three
input pieces and two automatic continuations produced all nine expected
markers in order. The three reply parts shared one node and replayed
with the same paragraph breaks. Neither test prompt included a request
to avoid delegation.

### Release verification

The public v0.6.0 source passed 271 offline tests with 5 ignored by default.
The optional daily usage and CLI suites passed 11 tests. LLVM line coverage
was 95.31% for the ACP v1 scope and 95.39% for the v2 scope. Across all
Rust source files it was 88.17%. See the [scope definitions](rust/TESTING-TDD.md#1-coverage-targets-enforced-gate).

Both signed macOS executables passed protocol negotiation, restart, and
two-conversation replay checks with long Unicode messages. The Intel build
ran under Rosetta on Apple silicon. Four additional native CLI checks
covered startup, text drafts, attachments, and message links without
sending a prompt. The live measurements below used the release candidate.

### Live file and conversation tests

Version 0.6.0 used the same Rust runtime source as its tested release candidate. This live run predates 0.6.1.

The packaged `0.6.0-rc.3` adapter passed all 18 ACP v1 turns with the native Dot CLI.
The run used `DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS=2` and
`DOTS_ACP_INPUT_CHUNK_CHARS=22400`. It took 27 native submissions to process
195,230 input characters.

- Two conversations alternated six single-line edits and four recall requests.
  All 36 message nodes kept their parent links within their own conversation.
- Four long inputs arrived in 11 pieces. One reply continued twice.
- Four regional reports matched the expected totals from a 2,000-row CSV.
  The original CSV remained byte-for-byte identical.

The 42 account readings covered a 60-second idle baseline, the test, and
five minutes after the last turn. The displayed weekly allowance and account
token counters stayed unchanged. No concurrent Codex jobs or increases in
local Codex token counters were observed. The weekly meter reports whole
percentages, and later updates are possible. These readings cannot establish
per-request charges or how the provider routed a task.

The [offline acceptance tests](rust/tests/v06_acceptance_standard.rs) exercise
the same scenarios using a simulated CLI. They check adapter behavior.
They cannot verify native memory isolation, account usage, or client rendering.
See the [release criteria](rust/TESTING-TDD.md#4-release-acceptance-standard-v060).

See [long messages and conversation links](rust/README.md#long-messages-and-conversation-links)
for recovery commands, opt-in limits, persistence and rollback.

## Rust 0.5.1

The default standalone server runs **stable ACP v1** (`protocolVersion == 1`)
over newline-delimited JSON-RPC 2.0 on stdio. Developers who want to opt into
the ACP v2 preview can pass **`--experimental-acp-v2`** to enable automatic
**ACP v1 / ACP v2** negotiation (`protocolVersion == 1` → v1,
`protocolVersion >= 2` → v2). Optional `--acp-v1` and `--acp-v2` flags pin a
single protocol version. See [client-specific restrictions](CLIENTS.md).

Each session has a distinct ID, a canonical working directory, an ordered
prompt queue and an owner-private SQLite event history. One live connection
can hold the session lease. The local CLI runs in the requested directory.
The remote Dot room shares memory across logical sessions.

- **ACP v1**: `session/load` replays saved events; `session/resume` restores
  current state without replay; `session/close` detaches the session and
  terminates local MCP processes. Supports text, resource links, embedded text
  context (`embeddedContext`), and local PNG/JPEG attachments. Standalone v1
  sessions support permission-gated stdio MCP. The optional client integration keeps
  separate owner verification and does not attach the client bridge. HTTP and SSE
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

## Reproducible protocol & coverage tests for 0.5.1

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
