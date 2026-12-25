# Dots ACP — TDD Workflow & 95% Code Coverage Standard

This document defines the mandatory Test-Driven Development (TDD) workflow and
source-based code coverage requirements for Dots ACP (both **ACP v1** and
**ACP v2**).

## 1. Coverage Targets (Enforced Gate)

Coverage is measured using Rust's built-in LLVM source-based coverage
(`-C instrument-coverage`, `llvm-profdata`, `llvm-cov` from `rustup component add llvm-tools`)
with zero external crate dependencies.

| Scope | Included Modules (`rust/src/`) | Minimum Line Coverage |
|---|---|---:|
| **ACP v1 Protocol & Router** | `router.rs`, `server.rs`, `rpc.rs`, `history.rs`, `turn.rs`, `prompt.rs`, `framing.rs`, `recovery.rs`, `mcp.rs` | **>= 95.0%** |
| **ACP v2 Protocol & Router** | `router.rs`, `v2.rs`, `v2_history.rs`, `prompt.rs`, `rpc.rs` | **>= 95.0%** |

Run locally (offline-safe):

```sh
./rust/check-coverage.sh --enforce --show-uncovered
```

Run in CI:

```sh
./rust/check-coverage.sh --enforce --online
```

## 2. Strict Red → Green → Refactor TDD Loop

Every protocol change, capability addition, router change, or bug fix MUST follow
strict TDD:

1. **Red (Write a failing test first)**
   - Express the protocol requirement, state invariant, or regression as a
     deterministic unit or integration test under `rust/tests/` (or module
     `#[cfg(test)]`) using synthetic backends and in-memory/pipe I/O.
   - Run `cargo test --locked --offline --test <name>` and confirm the new test
     fails for the expected reason before changing production code.
2. **Green (Minimal production change)**
   - Implement the smallest clean change in `rust/src/` needed to satisfy the
     new test and preserve all existing v1/v2 contracts.
   - Re-run `cargo test --locked --offline --all-targets` until every test passes.
3. **Refactor & Coverage Verification**
   - Simplify and remove duplication while keeping tests green.
   - Run:
     ```sh
     cd rust
     cargo fmt --check
     cargo clippy --locked --offline --all-targets -- -D warnings
     cargo test --locked --offline --all-targets
     ./check-coverage.sh --enforce --show-uncovered
     ```
   - When touching protocol framing, routing, or session lifecycle, also verify
     both pinned official ACP v1 and v2 TCK suites against `tck_fixture_agent`.

## 3. Test Quality Rules

- **No coverage padding**: Never add trivial tests that merely execute lines
  without asserting observable outputs, JSON-RPC error codes, state transitions,
  or persistence invariants.
- **No live account hits in automated TDD**: All automated unit, integration,
  and coverage runs use synthetic backends and temp state directories. Never
  dispatch prompts to a personal Dot account during routine TDD or CI.
- **Test both happy paths and failure boundaries**: Every handler must have
  explicit tests for invalid params (`-32602`), invalid request/state (`-32600`),
  missing sessions, auth gating (`-32000`), cancellation, queue limits, restart
  replay, and uncertain-delivery handling.

## 4. Release Acceptance Standard (v0.6.0+)

Every v0.6.0+ release candidate must pass both the **automated offline acceptance
test suite** (required for release) and, when authorized by the owner
before promoting a release to production, the **live acceptance protocol**. Synthetic and live evidence must always be reported separately.

### 4.1 Mandatory Automated Offline Gate

Run the standardized 18-round acceptance suite:

```sh
cd rust
cargo test --locked --offline --test v06_acceptance_standard
```

`rust/tests/v06_acceptance_standard.rs` runs an isolated, deterministic
synthetic PTY fixture over ACP v1 with `DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS=2`
and `DOTS_ACP_INPUT_CHUNK_CHARS=22400` (zero live Dot prompts) and enforces:

1. **Interleaved in-place single-line file edits (Rounds 1–6, S1 ↔ S2)**:
   - Plain user prompts with zero manual anti-delegation hints.
   - Every native envelope carries the adapter's direct-execution instruction
     (`Do the work yourself in Dots, including local file edits...`) without
     leaking it into ACP replies or `session/load` history.
   - Only the target line changes byte-for-byte; untouched lines and line
     endings remain identical; hidden file-only proof tokens are read back.
2. **Interleaved cross-session recall (Rounds 7–10, S1 ↔ S2)**:
   - Each session recalls only its own prior edits via `DOTS-PARENT` anchors.
   - Previously edited files remain byte-identical (read-only verification).
3. **Chunked long input & automatic continuation (Rounds 11–14, S1)**:
   - Four bilingual/emoji prompts (11 input chunks total)
     preserve all markers in order with correlated `DOTS-ACK` acknowledgements.
   - Round 13 exercises 3 input chunks + 2 automatic reply continuations
     (5 native submissions), exact `\n\n` paragraph separation, and shared
     `nodeId`/`parentNodeId` metadata across all reply chunks.
4. **Read-only 2,000-row CSV computation & new file creation (Rounds 15–18, S2)**:
   - Aggregates 4 regions (`East`, `West`, `North`, `South`), creates 4 new
     report files (`report-<region>.txt`) matching exact expected bytes, and
     leaves the source CSV byte-identical (SHA-256 verified).
5. **Journal & replay parity**:
   - Exact SQLite counts: `native_attempts == 27`, `message_nodes == 36`
     (18 per session, zero cross-session parent leakage),
     `reply_checkpoints == 18` (all `completed`), `input_chunks == 11`, and no
     leftover `active-turn.json`.
   - Fresh-server `session/load` on S1 and S2 replays original prompts and
     Round 13's continued paragraph breaks verbatim with **zero** new native
     submissions.

### Client independence and upgrade checks

- In a fresh home, verify that the default server uses `dots-acp` for state.
  Verify both explicit directory overrides and reuse of an older profile.
- Check default human and JSON diagnostics with a client database present.
  Only an explicit integration flag may enable those database checks.
- Parse both generations of native envelopes, including transcript gutters,
  node headers and a delayed acknowledgement after a disconnect. Reject
  conflicting headers and preserve literal markers inside reply text.
- Reopen two sessions on both signed builds and check the replayed messages,
  links and UTF-8 content without sending another prompt.

### 4.2 Live acceptance with an authorized account

Before promoting a candidate binary to production (only with explicit owner
authorization):

1. **Isolate the measurement.** Keep other ChatGPT and Codex activity idle.
   Check for concurrent Codex runs and changes to local token counters.
   Report any overlap that could affect the result.
2. **Idle pre-baseline**: Take at least two read-only allowance readings
   separated by 60 seconds before sending any Dots prompt.
3. **18-round live workload**: Execute the same 4-category matrix (6 in-place
   single-line file edits, 4 cross-session recalls, 4 chunked long inputs with
   2-round auto-continuation, and 4 read-only 2,000-row CSV aggregations writing
   new report files) using the packaged, signed candidate binary and preview
   settings while leaving production settings untouched.
4. **Delayed post-test settlement window**: Observe at least 5 minutes of quiet
   post-test allowance readings (e.g., `+30s`, `+90s`, `+180s`, `+300s`) to
   check for delayed backend quota updates, and report integer granularity and
   accounting-lag caveats honestly.
