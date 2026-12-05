---
status: accepted
---

# 0187. Aidash Agents call external harnesses over ACP

Aidash provides one Preinstalled tool for delegating work to Claude Code, Codex and Antigravity over the Agent Client Protocol. The tool starts disabled for every Agent. Calling it requires both enabling it for that Agent and an explicit direction to delegate the work, either from the requester in the Thread or from an applicable Agent Instruction. The Aidash harness directs the work and uses the result to complete the Task.

The external harness runs in an Aidash-managed environment dedicated to the person. The person signs in through the product's own flow to use their subscription allowance. The existing [Browser Handover](https://github.com/kent8192/aidash/issues/1182) provides a screen the person can operate for the browser step. Compatibility for each product requires checking that its ACP agent completes sign-in in that environment and can return the requested work.

A Duty follows the same enablement and instruction rules when using its requester's signed-in harness in their absence. If sign-in expires, the requester receives a Browser Handover in the Thread and the work can resume after sign-in. A successor who takes over a Duty connects their own account.

Aidash supplies initial selection guidance in the tool. Each Agent's settings can customize that guidance. Once explicitly directed to delegate, the Aidash harness honors any named harness or model, uses the guidance for choices left open, selects the materials needed, and checks the returned work before delivery. Each delegation records the originating Thread message or Agent Instruction, the tool version, the guidance used, the chosen harness and model, and a brief selection reason.

Before asking for Tool call approval, Aidash checks the cited words against
prose in the original source. A Thread message must be visible to this Run,
authored by the requester, and already included in its inputs. A standing
instruction must come from the pinned Agent definition. A named harness must
match the proposed call.

The external harness can edit the files provided for its work and produce new files in its working directory. When it needs more material, it asks the Aidash harness, which checks access under the original Task's authority and supplies the selected version. Actions such as publishing to Drive or sending data to an outside service follow the existing Aidash authorization and approval rules. The work history ties each approval to the action performed.

When the external harness reports that the person's subscription allowance is exhausted, Aidash puts the request on hold. It can continue once the allowance resets, using the time reported by the product when available. The person may choose a different product and authorize sending it the materials. Exhausting the allowance does not authorize metered billing.

The pinned Codex and Claude ACP adapters report structured errors for these
limits. Aidash records the allowance and the reset time when the adapter
supplies it. A reported reset or newer Task input wakes the Run with the saved
receipt. The existing exchange can be inspected before any further attempt.

The Thread shows one expandable card for each piece of work delegated to an external harness. It shows the current status and links to the result. The Aidash harness receives a result summary and references to the output and the detailed history. Readers and Agents can consult those references under the original access rules.

Aidash keeps the work history of the session it opened for the request. It records the exchange and tool activity reported over ACP as the work happens. If the connection drops, it fills gaps from that session's history where the product supports it and shows which parts it could not recover. Aidash also extracts information needed for follow-up work, such as a decision, a source used for a figure, or a question still open at delivery. Each extracted item points to the supporting message, reported action or version of the material so a reader can check it.

Aidash records states, times and output versions directly from events. The Aidash Agent uses its own model to extract decisions and unresolved questions when a delegation finishes, is interrupted, or waits for approval or allowance. The original history and execution result remain available if extraction fails. Extracted items serve the originating Task and Correction Requests against its Deliverable. Knowledge worth reusing on unrelated Tasks follows the existing Built-in Memory rules.

The history also serves observability. One delegation groups its initial call, reconnections and retries. Its timeline gives the time and source of each observed event, including dispatch, first response, reported tool activity, waits for approval or allowance, disconnection and receipt of the output. A disconnection leaves the outcome unknown until evidence establishes it. Events recovered later are identified as such.

The timeline attributes ACP records to an **External Agent**. It records the prompt Aidash queued for delivery, reported responses and tool call IDs, and the stop reason when the agent returns one. Each record identifies its session, position within the exchange, observation time and source, including whether it was requested by Aidash, received live or recovered from replay. The Task keeps these records under its history access rules.

The standalone adapter can submit a captured exchange to its Aidash Run using
the requester's credential. A retry uses the same exchange ID. Task readers
can open **External Agent history** in the Run details to inspect the saved
records. The reporter accepts up to 4 MiB and 4,096 records per exchange.
When the Run receives an exchange result, its pinned Aidash model can extract
decisions, sources, and open questions from a bounded selection of the saved
records. Each finding links to the original records by sequence number.
Findings are stored with the exchange and shown above those records. The Run
extracts findings from the original and recovered records separately, so
each citation stays with its exchange. The records and the delegation
result remain available if extraction fails.

Additional observations include explicitly streamed thought chunks, tool names, kinds, arguments, results, states, diffs and file locations, plans and their updates, permission requests and decisions, context usage and cumulative cost in the reported unit, compaction, subagent updates and session messages. A terminal record identifies the request and the reply that was observed. Commands run privately by the external harness are visible to Aidash only through the tool data it reports. Missing fields remain unknown. The ACP adapter omits authentication exchanges and terminal environment variables from these records.

Operators can trace a delegation by identifier, product and adapter version, timestamps, state changes and error categories. Aggregate views by product and model distinguish time to first response, execution time and time spent waiting for approval or allowance. They count completed, failed, interrupted and unknown outcomes separately. Actual model and usage come from the product when reported, and missing values stay unknown. Request text, replies and files are available through the Thread under their original access rules. Operational logs carry only the metadata needed to diagnose the call.

The exchange details show the reported model, adapter version and end reason
when available. The worker's live root-session timestamps measure from the
queued prompt to the first visible response and to a confirmed turn stop.
Replayed records and child sessions do not supply these measurements. Aidash
publishes the observed operation transitions after committing them, and the
deployment's Prometheus endpoint exposes exchange counts and latency
histograms grouped by product, model family and outcome.
The approval histogram measures from a pending Tool call approval to the
person's decision, by requested model family. The allowance histogram measures
from a saved Run wait to its resumption, by the external agent's reported
model family and the wake reason. A wait without a recorded start has no
duration sample.

A managed exchange appears in Execution Details when Aidash records the
operation. Its entry keeps the same position when records arrive. An empty
entry can show a queued call, a sign-in wait or a failure before dispatch.
Only its Runner can attach a managed exchange's ACP records.

Before delivery, revisions within the scope of the same delegated work continue in its ACP session when the external harness can restore it. After delivery, a Correction Request starts a new Task. If the tool is enabled and an explicit direction covers the correction, the Agent opens a fresh session with the specified Deliverable version and the requested change. The Task's recorded history remains readable if the ACP session is lost. An operation whose outcome is unknown requires reconciliation before retry.

The requester starts a Correction Request from a Completion Message in the
Thread by selecting a published Drive version and the paths to change. The new
Task keeps the Completion Message, version and paths in its requirements.
Aidash rechecks the selected files under the current Run's authority and
supplies their exact version and digest. It includes findings with links to
their original exchange and records when the publishing Run is readable and
the files have the same digest as its ACP outputs. The original and replayed
history retain their own citations when a recovery supplied the findings. To delegate the correction,
the requester can give an explicit direction in the new Task description.

A follow-up names the latest confirmed exchange in the active Run. Aidash verifies
the requester profile and harness, rechecks the earlier materials, and stages
those versions at their original working paths. To revise a generated file, the
Agent selects the saved Scratch artifact by digest. A successful follow-up
keeps the same delegation identifier, and its history appears together with
the earlier exchanges in Execution Details.

When the connection drops and the session is known, Aidash starts a separate
history-only ACP job in the same requester profile. It saves returned replay
records as another exchange under the original delegation and identifies partial
or unavailable recovery. The original turn retains its unknown outcome.

### ACP process inside the isolated job

The standalone `aidash-acp` executable accepts an ACP job on standard input.
The supervisor supplies three directories as process arguments: the deployed
adapter binaries, the person's profile for the selected harness, and the
workspace containing the Task's authorized materials. It owns the mounts,
network policy, and complete process tree. The executable selects a fixed
launch command, starts the adapter with the profile as its home, and returns a
structured outcome and captured records on standard output. An
`authentication_required` outcome before the prompt gives the supervisor a
point to begin the person's sign-in. After a prompt is queued, a disconnect or
timeout leaves its outcome unknown and requires reconciliation.

The login check first inspects the adapter's advertised methods without
creating a session. The account sign-in job chooses ChatGPT for Codex and
the personal Google account method for Antigravity. The Claude Subscription
method runs in the person's terminal through the executable's
`claude-terminal-login` mode. The supervisor provides that terminal. The ACP job reports method identifiers and
transport types. For a sign-in, the supervisor can set
`AIDASH_ACP_AUTH_BROWSER_PORT` to the dedicated handover Chromium's DevTools
port in the same network namespace. The worker then opens vendor HTTPS sign-in
links there and leaves the browser available to receive the vendor's loopback
redirect. The worker passes this setting only to sign-in processes. Before prompting Claude, the worker also checks the
native account status in the isolated profile. A reported sign-out opens
the handover before the worker queues the prompt.
Authentication payloads stay out of the Task history.

The job receives only the selected file versions. Aidash stages their bytes in
a private workspace and checks the digests before opening the ACP turn. After
the turn, the Runner collects new or changed regular files. Aidash verifies the
collected bytes and saves them under `external-agent/<operation-id>/` in the
Run's Scratch Space before acknowledging the Runner. The result includes each
saved path, SHA-256 digest, and size.

With Preview enabled, a request that needs authentication opens a separate
sign-in Pod with the same account profile and an empty work directory. The
existing Browser Handover routes a screen to the Run's requester, using a
token tied to the active sign-in job. The Preview gateway can reach only
that screen port. The sign-in result is committed before the Runner reply
is acknowledged. If the first request had queued the prompt, Aidash reports
that fact and requires reconciliation before sending the work again.

Claude's ACP adapter uses the Claude Agent SDK. Anthropic distinguishes a
person signing in to the unmodified Claude Code binary from a hosted product
using the SDK with that person's subscription. Confirm which conditions apply
to the Aidash deployment before testing a subscription-backed prompt through
that adapter. See [Claude Code authentication and credential use](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use).

The worker image builds from `runner/acp.Dockerfile` for Linux amd64 and arm64.
It includes the pinned Claude and Codex adapters, the verified Antigravity
CLI, and the ACP executable. The image runs as an unprivileged user. The
supervisor mounts the per-person harness profile at `/profile` and the Task
workspace at `/work`. The image provides the process and its dependencies.

The Runner accepts an ACP job through its authenticated control service. It
records a job before dispatch, uses a fresh gVisor Pod and work volume, and
mounts a single-Pod CSI volume for the person's chosen harness. An operation
ID binds one request. If the Runner stops after dispatch, recovery retires the
Pod and records an unknown outcome when no reply was secured. The worker
streams accepted ACP history records to a private Runner journal during the
exchange. If the exchange is interrupted, the Runner preserves the complete
records it received and marks the captured history incomplete. Recovery can
load the original session's history without sending the prompt again.

The Aidash Run commits a delegation as an Operation before sending it to the
Runner. The Run waits for that operation and resumes with a bounded response
and the exchange ID. Aidash stores the ACP records in the Run's history
before acknowledging the Runner reply. A cancellation received before
dispatch fences later submissions of the same operation ID.
Replaying the same admitted Tool call looks up the existing Operation.

Deployments configure a digest-pinned worker image, a `ReadWriteOncePod` CSI
storage class, and the address of a dedicated CONNECT proxy that allows the
approved vendor hosts. Kubernetes policy confines worker egress to that proxy.
The Runner uses the fixed executable over a private Kubernetes exec stream so
ACP prompts and replies do not enter container logs.

See the
[Claude adapter](https://github.com/agentclientprotocol/claude-agent-acp#standalone-executables),
[Codex adapter](https://github.com/agentclientprotocol/codex-acp), and
[Antigravity CLI ACP documentation](https://antigravity.google/docs/cli/acp).

## Initial selection guidance

Use the table only after a Thread request or Agent Instruction explicitly directs you to use an external harness for the work. A request to make slides or a discussion about Claude Code on its own stays with the Aidash harness. An instruction to use ACP leaves the harness choice open. An instruction to use Claude Code for the slides fixes that choice. Keep responsibility for the Task, specify what should come back and how you will check it, and choose from the capabilities available under the requester's plan in this environment.

| Expected result                                                                                   | First choice                                                                                                                                     | Model selection                                                                                                                                                              |
| ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| An editable slide deck built from a brief, source material or a template                          | Claude Code with slide authoring available. Ask for the deck, then open it and check the rendered slides.                                        | Start with Sonnet for drafting or revising a deck. Consider Opus when the work requires reconciling conflicting sources or deciding what a presentation should argue.        |
| A code change, a reproducible diagnosis, or a calculation that can be checked by running a script | Codex. Ask for the patch or script and the check that establishes the result.                                                                    | Start with Sol for a focused change. Consider Astra for a failure spanning components or a calculation whose assumptions require investigation.                              |
| A UI flow checked in a running browser, with screenshots of the result                            | Antigravity when its browser capability is available through the hosted ACP session. Ask for the steps, expected behavior and observed evidence. | A fast Gemini model suits a specified sequence of clicks and captures. Choose a reasoning model for a discrepancy that needs investigation across screens or console output. |

Use the narrowest delegation that produces the needed result. If the requester specifies a harness or model, honor the choice when available and authorized. At an allowance limit, use the agreed wait or obtain the person's choice before sending material to another product.

## Acceptance

Verify zero ACP calls with the tool disabled, even for an explicit Thread request or Agent Instruction. With it enabled and no applicable Agent Instruction, verify zero calls for generic slide creation and for a quoted product mention. Exercise both positive paths. An explicit Thread request to use ACP lets the Agent select a harness. A matching Agent Instruction to use Claude Code for slides sends a generic slide request to Claude Code. Check the harness selection against any named target and trace the call back to its instruction.

For each of the three products, verify a real sign-in with the person's subscription, delivery of the chosen materials over ACP, and receipt of a file that opens in Aidash.
For ChatGPT and Claude Subscription, start from a fresh hosted profile, have
the requester complete the vendor sign-in through the handover, and verify
that a new ACP process can open a session and receive a reply using that
profile. For Claude Code, create slides and ask for a change to slide three after delivery. Both versions must remain accessible to an authorized reader. Reproducible tests cover disconnects, allowance exhaustion and reconnection. The compatibility record identifies what ran against each real product and what ran against a fixture.
