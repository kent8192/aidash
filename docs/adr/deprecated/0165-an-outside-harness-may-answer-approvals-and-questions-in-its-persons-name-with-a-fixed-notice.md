---
status: superseded by ADR 0297
---

# An outside harness may answer approvals and questions in its person's name, with a fixed notice

Decided on 2026-11-29 in the #121 grilling (Issues #1208 and #121). Through the Harness Bridge, an outside harness such as Claude Code, Codex or an ACP client hands work to an Aidash Agent in the name of the person who signed the harness in. While that work runs, the Agent may need a Tool call approval or ask a question. In an MCP client it is the harness's own model, not a person, that calls tools, so any tool that decides an approval can be used without a human seeing the request.

## Decision

- **The outside model may answer.** `decide_approval` and `answer_question` are available to the harness, and an answer counts as the signed-in person's decision. The owner accepted the risk that a model answers without asking its person.
- **A fixed notice goes with each request.** Every approval or question handed to the harness carries a fixed English notice. The notice names the Agent, the action or question, the person whose name the answer will carry, and the expiry, and it tells the model to answer only from what that person has told it, or else to ask them or decline. The text is fixed in #1208 and is not configurable.
- **A person is asked first where the client can do it.** When the client supports MCP elicitation or ACP `session/request_permission`, the request goes to its human dialog before any tool answer. A client that the person set to approve automatically is treated as answering as that person.
- **The record shows how the answer came.** Each decision records whether a human answered in the client's dialog or the model answered through a tool, together with the client's name. The dashboard shows which.
- **The scope is narrow.**
  - Only Tool call approvals and free-text questions on the person's own work can be answered this way, and only when the person is an Eligible approver (ADR 0127, ADR 0135).
  - The choices are AllowOnce and Deny. AllowRun and AllowAlways are not offered.
  - Completion Reviews and Completion Exceptions (#112), MCP elicitations raised by Aidash tools, federated human requests, Catalog Approvals and every other Tenant approval stay with people in the dashboard.

## Relation to other ADRs

- **ADR 0037** still holds: a request never approves itself. The harness's request to start work does not approve anything the work later asks for. Each approval is a separate decision made after the request is seen.
- **ADR 0127 and ADR 0135** still decide who may approve. This ADR adds only a channel through which an Eligible approver's answer can arrive.
- **ADR 0143** brake 4 is unchanged. The outside model is not an Aidash Agent, and the Harness Bridge exposes no Tenant approval.

## Considered Options

- **Ask people only, with no answering tool.** Rejected by the owner. Harnesses running unattended would stall on every approval, and the person already chose to let the harness act for them.
- **Never forward approvals; decide them in the dashboard only.** Rejected for the same reason.
- **Let the harness choose AllowAlways.** Rejected: it would turn a single unattended answer into a standing grant.

## Consequences

- A person who connects a harness in an automatic mode delegates their approvals to that harness's model. The record and dashboard keep this visible after the fact.
- Expiry still ends an unanswered approval as a refusal.
