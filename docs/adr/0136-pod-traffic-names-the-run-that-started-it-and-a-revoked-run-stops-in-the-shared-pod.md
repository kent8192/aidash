# Pod traffic names the Run that started it, and a revoked Run stops in the shared Pod

Decided on 2026-11-14 (#745, with #729). Agent tools move into the Execution Pod of their Scratch Space, which every Agent using that Scratch Space shares. Until now the Pod carried one proxy credential, a MAC over the Tenant and the Scratch Space, so a Host connection could not say which Run made it, and the Read Recheck of ADR 0116 could not stop a revoked Run's traffic there. ADR 0070 promises that a Live preview stops when its Run's authority is revoked.

Each process an Agent starts in the Pod now carries a credential for its Run: a MAC over the Tenant, the Scratch Space and the Run. The server passes it with each command, interpreter session, stdio MCP session and Live preview, and the Runner sets `HTTPS_PROXY` for that process alone. The Pod's own environment carries no credential, so code that no Run started reaches nothing. A Host connection record names the Run. When the Read Recheck refuses a Run, it leaves a durable mark on that Run, and Host connection admission refuses a marked Run's credential without walking its reads again. The same refusal stops the Run's foreground commands, Live previews, Python session, stdio MCP sessions and Background processes. Files the Run wrote stay in the Scratch Space.

Code in the Pod runs as root and can read another process's environment, so it can use another Run's credential. The Run on a record is therefore attribution and a way to stop work, not a security boundary. The boundary stays the Scratch Space: its members, its allowed hosts and its External services.

## Considered Options

- **Stop nothing that is already running; refuse only new tool calls.** Results of a revoked read would keep leaving through running processes, contrary to ADR 0070. Rejected.
- **A credential per command.** It names the same Run and adds nothing a Run credential lacks, while Background processes and previews outlive their command. Rejected.
- **Recheck a Run's reads at every Host connection.** This is the per-request walk that #752 measured growing with a Workspace. Rejected.
- **Isolate Runs from each other inside the Pod.** It contradicts the shared drive of ADR 0111 and would need a user or namespace per Run under gVisor. Rejected.

## Consequences

- A revocation reaches Host connections within the Read Recheck period plus the time a resolved credential is reused (#845).
- A preparation Pod that resolves a stdio MCP server's packages (ADR 0073) carries a credential for its preparation operation instead of a Run.
- A Run delegated to another Node runs in that Node's Scratch Space under a Run of that Node, so its credential and mark are local there. A Live preview whose Run has no local grant keeps the rule of ADR 0116: unconfirmed checks stop it after the limit.
- Usage stays charged per Scratch Space (ADR 0111); the Run on a record is not a billing split.
- Processes in the Execution Pod reach the Scratch Space's External services through the same proxy and Run credential (ADR 0137, #738).
- Amends ADR 0111 and ADR 0070.

## Amendment (2026-11-16, #738)

ADR 0137: the Run credential also admits requests to the Scratch Space's External services. The Egress request record names that Run, which stays attribution, so Catalog Approvals limited to certain Agents do not count there.

## Amendment (2026-11-17)

A Run that a Remote Grant started runs its commands in the receiving Node's Delegated Run Scratch Space under the receiving Node's authority for that Run, and its credential names that Run as for a local one (ADR 0139). Removing a tool from either Federation tool list stops its commands as a withdrawal does.

## Read Recheck targets (#1026, #1027)

The Read Recheck keeps the Task execution of an adopted Background process in scope until Kubernetes shows a different Pod UID, the Runner's termination journal confirms the original UID, or the supervisor authenticates that it reaped the last descendant. The Runner gives the supervisor a private key before launch and keeps the key in the adopted process's journal so it can verify the signed result after the parent journal expires. The signed result binds the kernel observation to the adopted operation and Task execution. Without confirmed evidence, the target stays in scope.

A Python cell's operation and the stdio MCP session registration keep their Task execution in scope between worker boundaries. The server saves the stdio registration before handing out the Pod context. A separate maintenance loop probes for Background retirement and retries terminal session stops with bounded concurrency. Each target stays eligible for maintenance until the Runner confirms its outcome. The Runner records a fence before stopping sessions so delayed starts cannot reopen them. The fence lasts one day from the last stop request and is removed when the Scratch Space is purged. A pause can keep the interpreter for later use and can close stdio sessions without fencing a later start. A refusal records the durable Egress revocation before asking the Runner to stop the Task execution's work.

## Amendment (2026-11-23, #1028)

Scratch Space file reads, searches, patches, saves, copies and attachment imports admit the Call in a short authority transaction. They release the worker's authority and visibility locks before waiting on the Runner. A save stages verified blobs under upload reservations and keeps only object ownership locks until publication commits. A fresh authority transaction checks the current Run, tool admission and Scratch Space before releasing a result or publishing a Working Area manifest. Publication also checks that the Working Area revision still matches the one used to plan the save. A patch or copy already dispatched to the Runner can leave effects in the Scratch Space if authority changes during the Call.

## Amendment (2026-12-18, #1822)

A server process issues one Run Credential for each Run and Scratch Space, keeps it in memory, and reuses it for that Run's Pod calls. It forgets the credential after one hour without use and issues a new one on the next call. Another server process issues its own, so a Run may hold several at once. Only the Agent Browser gets the browser credential, when it starts. Before, every Pod call minted a new random credential and stored its digest.

A credential authorizes traffic; it does not identify a command. The Runner leaves `proxy_credential` out of the identity it compares for a command or Python cell, so a resend after a lost reply is the same command even if it carries another credential. A process keeps the credential it started with. If the Runner still answers a resend with `command_conflict`, the server reads the Runner's record of that operation and follows it. Without the record, the command ends `uncertain` with `EXECUTION_UNVERIFIED`, never as a failure without effects.

## Amendment (2026-12-19, #1657)

[ADR 0249](0249-script-tools-and-the-script-sdk.md): a Script tool command's credential is scoped to that tool version's Declared Effects and valid only while the command runs. Because processes inside one Task Execution Pod can still read a sibling command's credential, Declared Effects enforcement inside a Task Pod is a convention rather than an OS-level isolation wall. The outer walls hold (the acting person's authority, the Node scope, the version approval and the Budget). Enforcing the boundary inside the Pod is deferred to #1669.
