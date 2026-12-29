# Agent capabilities in a Workspace

An Agent version pins its model, Skills, Plugins, and dependencies.
Admission checks the Task Budget, concurrency, capacity, and Workspace
access. A Task-local specialist must use the same resources and checks.
Creating one cannot increase the Budget or reserve a Slot. A person must
save a definition explicitly for use after the Task ends.

## Isolated execution

Shell and Python require an admitted [Runner](core-capabilities.md).
An unavailable runtime cannot fall back to the host.

| Group         | Bundle                      | Operations                                         |
| ------------- | --------------------------- | -------------------------------------------------- |
| `shell`       | `aidash.bundle.shell`       | `shell`, `shell_poll`, `shell_cancel`              |
| `python`      | `aidash.bundle.python`      | `code_interpreter`, `python_poll`, `python_cancel` |
| `apply_patch` | `aidash.bundle.apply_patch` | `apply_patch`                                      |

`shell` and `code_interpreter` wait for completion by default without another
model call. Their poll operations use a default `wait_seconds` of 300
and a maximum of 3600. Set it to zero to return immediately. The wait ends when the command
completes or after `wait_seconds`, whichever comes first. The command's own
deadline does not cut it short, because saving the command's files comes after
the stop. A running command exposes the latest bounded window of
stored output. Poll replies provide an absolute byte `next_offset` for subsequent
output. If the window has advanced past an older offset, the reply starts at the
available window. When nothing has changed they omit `output` and set
`output_unchanged`.

## Deferred capability exposure

With `deferred@1`, the model receives required tools, eager bindings, and
previously loaded capabilities that still match their pinned identities
and digests. It can search other available tools and Skills. Loading a
Skill makes its instructions available on the next request. A load
neither executes bundled code nor changes access.

| Tool                  | Arguments                                | Result                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| --------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `capability_search`   | `query?`, `cursor?`                      | `{"results": [{alias, kind, name, description, digest, loaded}], "next_cursor", "truncated"}`. The query is split into lowercase alphanumeric tokens. Each token adds 2 for each of the alias and name that contains it and 1 for each of the description and bundle that contains it. Results with a positive score (all, for an empty query) are ordered by score and then alias, 16 per page. `description` is the first description line, at most 160 characters. `loaded` is true for anything in the Exposure set. |
| `capability_describe` | `alias`                                  | `{alias, kind, identity, digest, detail, bytes}`. For a Tool, `detail` is the exact tool definition `{name, description, parameters}`. For a Skill, it is `{name, description, origin, license, files: [{path, digest, size}]}`. `bytes` counts the Tool definition with its companions, or the resident Skill block.                                                                                                                                                                                                    |
| `capability_load`     | `alias`, `digest` (from search/describe) | `{"status": "loaded", alias, identity, digest, bytes}`; `{"status": "already_loaded", identity, digest}` for Mandatory exposure, an Eager binding or a loaded capability                                                                                                                                                                                                                                                                                                                                                 |

| Code                 | Returned by    | Meaning                                                    |
| -------------------- | -------------- | ---------------------------------------------------------- |
| `capability_unknown` | describe, load | The alias is not a Discoverable capability of the Run      |
| `capability_changed` | load           | The supplied digest is not the capability's current digest |

Each code is the `error.code` of a refused call: nothing changes, and the Run
continues.

When a search page reaches the input budget, `truncated` and
`budget_limited` indicate a partial result. Resume at `next_cursor`,
which points to the first omitted result. When the page is deferred,
retry after the next turn. Applying a completed load again has no
additional effect.

Use `skill_asset_read` with the Skill alias, digest, and path for
packaged files. Text comes in bounded chunks with `next_offset` and
`truncated`. Binary assets return metadata only. A stale digest returns
`capability_changed`. An unknown file returns `skill_file_unavailable`.

## Inspect MCP tools

Use the [Plugin validation procedure](marketplace-authorization.md) for
a Marketplace package, GitHub source, or pinned Artifact version.
The package includes a root `plugin.json`, Skills under `skills/`, and
MCP servers in `mcp.json`. Test stdio and remote servers in isolation.

A server's `tools/list` response defines the discovered operations. Check
the pinned tool name, allowed operations, and schema digest. A changed
schema must not inherit the previous operation's read access. Check
actual effects and possible disclosure even when `readOnlyHint` is true.
A required tool omitted from testing fails validation.

- A tool's Model alias is `<plugin>__<server>__<tool>`, limited to
  `[A-Za-z0-9_-]` and 64 characters; a longer alias keeps its first 55
  characters, `_` and eight hex digits of a hash. A tool whose alias another
  Binding, a reserved name or an earlier plugin tool already uses is skipped
  and reported.
- A tool's input schema must be a valid JSON Schema object. Plugin tools
  exposed to the model count toward its context window. If the mandatory
  request cannot fit after compaction, the Run reports `context_unreducible`.

A lost MCP session requires another handshake and tool listing. Reject a
changed schema before sending arguments. If a call may have reached the
service, [reconcile its original operation](egress.md#reconcile-an-unknown-outcome).
A person can stop dependent work or supply a verifiable receipt.

## Check media delivery

For a Task that needs page images, verify that every eligible provider
route honors the requested compression settings. Probe the chosen wire
API with known content in the middle of a long request. Record the route,
model, credential revision, request settings, observed result, and expiry.
Repeat the probe after a relevant configuration or credential change.
A successful HTTP response alone cannot establish that the model
received the requested page.

See [connector observations](preinstalled-connectors.md),
[Run recovery](registry-harness.md), and the
[capability glossary](registry-capability-glossary.md).
