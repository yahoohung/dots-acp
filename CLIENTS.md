# Optional client integrations

For a standard ACP connection on macOS, launch `dots-acp` over stdio with
no arguments. The default server speaks ACP v1. You can use your existing
ChatGPT login or add `--isolated-profile` for a separate login.
See [Connect a client](README.md#connect-a-client) for the basic setup.

## T3 Code

Only use these settings for a T3 Code integration that relies on the
client's own message store. Other editors do not need T3 Code or its database.

| Setting | When to use it |
| --- | --- |
| `--logical-sessions --t3-compat` | Verify the current owner message and attachment references against the client store before sending. This mode requires ACP v1. |
| `--t3-provider-id ID` | Select a configured provider instance in compatibility mode. |
| `status --t3-compat` | Include the presence of the client store in the status report. |
| `doctor --t3-compat` | Include the client store in the environment check. Add `--offline` to skip the network probe. |
| `--check --t3-compat` | Include `t3_store_present` in the passive JSON report. |

The compatibility mode keeps the client in control of its bridge and
disables adapter-managed MCP. Do not combine it with `--acp-v2` or
`--experimental-acp-v2`. Default diagnostics omit client store checks
even when the client is installed.

## Upgrading from 0.6.0 or earlier

Keep your existing server arguments when upgrading. The adapter chooses a
state directory in this order for both the server and its CLI commands.

1. An absolute path supplied with `--state-dir`.
2. An absolute path in `DOTS_ACP_STATE_DIR`.
3. `~/.local/state/dots-acp` if it exists.
4. The previous `~/.local/state/t3-dots-acp` directory if it exists.
5. `~/.local/state/dots-acp` for a fresh installation.

An upgrade reuses the previous directory in place so that history, login
profiles, pending work and locks stay together. The old name is historical.
If both directories exist, select the one with your history explicitly.
The adapter does not merge their contents.

Version 0.6.1 writes `DOTS-` markers to the native CLI and can read older
`T3-` reply frames and acknowledgements. To check an interrupted request,
open the original conversation and send `dots recover`. Use `dots continue`
to advance paused work.

Before rolling back, finish pending requests, stop the server and back up
the state directory. Older versions cannot parse the new native markers.
Pass `--state-dir` explicitly if the older executable would use a different
directory.
