# Rust implementation

The standalone Rust adapter connects ACP clients to the native Dot CLI on macOS.

## CLI commands

The adapter includes the [standalone ACP v2 preview](../research/acp-v2/README.md). Select it with `--acp-v2`. See [optional client integrations](../CLIENTS.md) for client-specific flags.

```sh
dots-acp                         # Start the ACP v1 stdio server
dots-acp login [--device-auth]   # Sign in via the native CLI
dots-acp logout                  # Sign out via the native CLI
dots-acp status [--json]         # Passive adapter, CLI, and login status
dots-acp doctor [--json]         # Full health check (CLI, login, network, protocol, env)
dots-acp --version               # Print adapter version
dots-acp --help                  # Show usage and options
```

Add `--isolated-profile [--state-dir PATH]` to scope `login`, `logout`, `status`, `doctor`, or the server to an adapter-private native profile. Pass `--offline` to `doctor` to skip the read-only network reachability probe. Quota/credit information is shown only when exposed by a reliable native backend interface (never inferred).

## Long messages and conversation links

ACP v1 is the default. **Every native submission
automatically asks your dot to do the work itself.** This includes local
file edits, steering, input fragments and manual or automatic continuations.
The adapter asks your dot to stop and explain if it would need to start
a ChatGPT or Codex task. No extra prompt or setting is needed.

The instruction travels in the native reply frame. It leaves the original
ACP message, input checksums and replay history unchanged. Intermediate
fragments still require an acknowledgement before the next piece. Read-only
recovery sends no prompt. The adapter cannot enforce this request or grant
file access. See [OpenAI’s guidance on shared usage](../README.md#usage-limits).

In the original conversation, send either command as a text message on its own.

| Command | Effect |
| --- | --- |
| `dots recover` | Reads the receipt and matching native history. Displays recorded parts, including any gaps, without sending a prompt. |
| `dots continue` | Checks the most recent pending work in this session and profile. Returns any newly available reply first. If an unfinished reply is still visible and idle, requests the next part. For staged input, resumes at the first unsent piece after verifying acknowledgements. |

After an interruption, try `dots recover` first. If the result says delivery is
unconfirmed, avoid resending the original request. A new ordinary submission
retires the previous paused reply. A local cancellation cannot prove that the
remote work stopped.

In ACP v1, concatenate text chunks for the same reply node verbatim, even
across `dots continue` requests. Each subsequent part includes the two
line feeds that separate paragraphs. Keep the first chunk of a resumed
input upload as the start of a new answer. A `dots recover` report has
its own reply node. Loading an rc.1 session restores missing separators
in the replay stream without editing the original stored events.

### Settings

Set these variables in the ACP client's environment. Run `dots-acp --check`
or `dots-acp doctor --offline --json` to inspect the effective values.

| Variable | Default | Allowed values |
| --- | ---: | --- |
| `DOTS_ACP_MAX_REPLY_BYTES` | 262144 | 64000 to 1048576 UTF-8 bytes, including two line feeds between parts |
| `DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS` | 0 | 0 to 8 extra reply requests per explicit turn |
| `DOTS_ACP_INPUT_CHUNK_CHARS` | 0 | 0 for a single submission or 1024 to 262144 Unicode scalar values per piece |

Automatic continuation and staged input are opt-in. Both can use extra Dot
requests. The turn deadline and terminal lock cover the entire sequence.
A matching MORE followed by idle permits a readback check. A new reply
request requires that the latest attempt still has matching evidence, no
gaps or conflicts, and room under the limits. An observed FINAL wins over
a planned continuation. The native transcript has a finite viewport, so
some interrupted replies can remain unconfirmed.

Staged input keeps an owner-private snapshot of the text and attachments.
Intermediate pieces require an exact acknowledgement for their group and
position. An uncertain piece is checked read-only before advancing. Images
are sent with the last piece. Completing an input upload consumes the
explicit continuation command. With automatic continuation off, another
`dots continue` is needed if the resulting reply pauses. Only enable this
option when the native peer can follow the acknowledgement instructions.

### Message identity and storage

Each new logical input references the last confirmed answer in its session.
The answer references that input. The first parent is JSON `null`. Parts of
one answer keep one reply node across retries, continuation and replay.
The v2 agent message also keeps its ACP `messageId` when a partial reply
is updated. A retained idempotency key still resolves to the original input.

| Protocol | Vendor metadata under `params.update` |
| --- | --- |
| ACP v1 | `_meta.dotsCli` |
| v2 preview | `_meta["io.github.yahoohung/dotsCli"]` |

Read `nodeId` and `parentNodeId` inside that object. The v2 key follows
ACP-META-204, including on updates that report unconfirmed delivery.
These links help Dot locate context in its shared room. They cannot
isolate native memory or guarantee that the model recalls a parent.

The local receipt journal records each validated part before publication.
Reopening a session can repair a missing suffix in ACP history when both
stored node IDs agree. Staged input copies are removed on completion or
supersession. The receipt cleanup window is seven days with protection
for active work and the most recent confirmed heads. This cleanup does
not delete ACP conversation history or remote messages.

### Storage and upgrades

Fresh installations use `~/.local/state/dots-acp`. The server, login commands
and diagnostic commands use the same path selection. An explicit `--state-dir`
takes precedence over `DOTS_ACP_STATE_DIR` and both override the default.

Starting with 0.6.1, new native requests use `DOTS-SESSION`, `DOTS-NODE`,
`DOTS-PARENT` and `DOTS-REPLY-NODE` for context. The adapter verifies
`DOTS-PART` replies and `DOTS-ACK` acknowledgements. It also reads the older
envelopes during recovery. Marker-like text inside the reply stays intact.

Finish pending uploads and replies before downgrading. See the
[upgrade and rollback notes](../CLIENTS.md#upgrading-from-060-or-earlier).

## Build and test

Use Rust 1.100 or newer on macOS. The lockfile pins dependencies.

```sh
cd rust
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --offline --test v06_acceptance_standard
./build-release.sh
```

`v06_acceptance_standard` runs the standardized offline 18-round / 27-submission
release gate (interleaved in-place single-line file edits, cross-session recall,
chunked long inputs with 2-round auto-continuation, read-only 2,000-row CSV
aggregation with new report file creation, `parent_node_id` isolation, and
zero-resubmit `session/load` replay) against a synthetic PTY fixture. See
[TESTING-TDD.md](TESTING-TDD.md#4-release-acceptance-standard-v060) for both
the offline gate and the separate live acceptance procedure.

The release binary has no Python runtime dependency. Install Python 3 to run the simulated CLI tests. Cargo's target directory can be set through `CARGO_TARGET_DIR`.

### Experimental daily usage

Default builds exclude the Dots daily usage probe. To test it locally, run
`cargo test --locked --features daily-usage --test quota --test cli` from `rust/`.
Building with `--features daily-usage` enables `dots-acp usage [--json]` and adds
a Dots Daily check to `doctor`. The native service has yet to return a verified
Dots daily window in live testing. Generic quota diagnostics remain available
in both builds.

## Architecture

| Module | Responsibility |
| --- | --- |
| `rpc`, `prompt` | ACP request and content validation |
| `framing`, `readiness` | Session-scoped frames and native composer predicates |
| `state`, `receipt` | Private state and optional client ownership verification |
| `attachments`, `journal` | Attachment verification, SQLite receipts and continuation checkpoints |
| `continuity`, `engine/logical` | Message links, size limits, staged input and reply continuation |
| `auth` | Native CLI authentication and separate profile |
| `pty_io`, `transport` | Cancellable nonblocking PTY I/O, lifecycle and recovery |
| `rpc_io` | Bounded ACP frames and connection failure detection |
| `history`, `turn` | Session leases, durable events, cancellation and permission routing |
| `mcp` | Standalone stdio negotiation, discovery, calls and subprocess cleanup |
| `engine`, `server` | Narrow native execution contract and ACP session lifecycle |

Your ACP client opens and manages conversations. The adapter keeps a separate local history for each session. Your signed-in dot may still share memory across sessions. Canceling stops local delivery. Remote cancellation remains unconfirmed.

## Acceptance testing

The [offline tests](../README.md#acceptance-test-suite) use temporary files and a simulated CLI.
The protocol conformance tests use a deterministic backend. Tests that send
requests to a real dot are separate and require an authorized account.

## Failure handling

- Revalidate the claimed owner message under the shared transport lock and immediately before the native submit key.
- Read and write the PTY concurrently through one nonblocking descriptor with bounded writes and cancellation checks.
- A broken ACP output closes the connection and cancels active local turns even if stdin is still open.
- An identical reply part is idempotent; a conflicting part fails without overwriting original evidence, including conflicting native readback snapshots.
- An unrecognized native startup snapshot may reconnect once before staging any user content. A known busy turn remains subject to the existing readiness limit. After dispatch, reconnects for recovery are read-only. The same prompt is never resent automatically.
- Native readback may reconnect once, without resending any message. If the current transcript does not contain the complete reply, the confirmed native transcript pager is searched with a bounded half-page overlap. Speaker labels and the display gutter are removed without losing relative body indentation; only matching request/session frames are accepted. Explicit recovery replays all recorded parts in order and identifies missing parts. Automatic recovery emits only the unpublished suffix and succeeds only for a contiguous, final-completed reply. History outside the bounded native viewport remains unconfirmed; it is never reconstructed.

The regression suite explicitly exercises cancellation during a blocked 2 MiB paste, replacement before and during a draft, broken output before dispatch and during progress, and conflicting FINAL receipts.

- Same-run direct owner text is provided as ordered quoted context before the latest instruction, including superseded drafts that never acquired a receipt. It is never submitted as a separate task; earlier image bytes are not resent.
- The per-session execution slot is retained until the terminal ACP response is written.
- Every native image chip must appear freshly during staging and remain visible after the text paste. Stale labels or literal label text do not prove an attachment.
- Native submit requires fresh draft evidence. A short message and its unique framing are one atomic paste; a folded body requires a new native pending-paste indicator and a separately visible unique framing paste. A placeholder is not byte-for-byte readback; no submit occurs when the expected evidence is missing.
- SIGTERM, SIGINT and SIGHUP trigger local transport shutdown and child reaping. SIGKILL and remote Dot termination are not controllable by the adapter.

Regression fixtures cover unsent same-run instructions, stale same-length placeholders, dropped pastes, long context, final-response ordering and SIGTERM cleanup. Short and folded draft evidence has been observed in the real native CLI without submitting a prompt.

## Pinned ACP v1 and v2 interoperability fixture

The standalone test executable in `examples/tck_fixture_agent.rs` uses the production ACP server with a local deterministic backend. It cannot invoke the native Dot, credentials, a client application, or a model. Build it with:

```sh
cargo build --locked --example tck_fixture_agent
```

Run the pinned ACP TCK against the example binary (not the release executable). See the repository compatibility report for pins, mandatory outcomes, and the remaining backend limitations. The fixture is not part of the shipped binary.


### Native failures and transport watchdog

A revoked credential or an explicit native 401/403, exhausted quota or
429 is reported without a provider change. Native access can fail even when
a local login status still appears signed in. The adapter does not purchase
credits or automatically switch accounts/models. A native send error may
mask its underlying HTTP status; generic delivery uncertainty stays generic.

The adapter checks the empty editor before staging and verifies the visible
body or native folded-paste placeholder, complete reply frame and ordered
image chips together before Enter. Pending PTY output triggers another
screen and owner check. A folded placeholder confirms the character count
only. The last poll and key write cannot be atomic on a PTY.

Before Enter, failure means no submission. After Enter, a fresh native
restored-draft notice, disconnect, or timeout means delivery remains
unconfirmed. The durable marker is preserved; recovery reads history and
never resubmits the message. An active marker is exempt from seven-day
receipt expiry. Before replacing it, the adapter preserves its uncertainty
in the journal for seven days from displacement, even if the local dispatch
write could not be recorded. This evidence does not confirm remote delivery.
Merged reply parts and separators must fit the configured byte budget before a
recovery transaction can commit and clear the marker.

The watchdog distinguishes idle without FINAL
(30 seconds), an unobservable state without progress (90 seconds), and
recognized working state (only the overall 3,600-second limit). In an unknown
state only newly observed matching reply parts reset the progress clock.
Repeated status animation and duplicate parts do not extend it. A watchdog
does not claim that a remote Dot turn stopped. Timeout settings can be
configured in the owning ACP client's environment:

- `DOTS_ACP_TURN_TIMEOUT_S`: 30–14,400 seconds, default 3,600.
- `DOTS_ACP_IDLE_TIMEOUT_S`: 5–600 seconds, default 30.
- `DOTS_ACP_UNKNOWN_TIMEOUT_S`: 5–600 seconds, default 90.

`--check` shows the effective values without submitting a message. Failure
tests use local synthetic native CLI fixtures; they do not revoke a real
credential, consume credits or induce a live account error.
