//! Fixed English MCP server instructions and verbatim proxy-answer notices (ADR 0297).

pub const MAX_INSTRUCTIONS_LEN: usize = 2000;

const _: () = assert!(
	INSTRUCTIONS.len() <= MAX_INSTRUCTIONS_LEN,
	"MCP initialize.instructions must remain <= 2,000 bytes"
);

/// Fixed English instructions returned from `initialize`.
/// Must remain <= 2,000 characters.
pub const INSTRUCTIONS: &str = "\
Aidash MCP Server: you act strictly for the signed-in person within their selected Tenants and joined Workspaces.

Terms:
- Tenant: Personal or Shared organization boundary.
- Workspace: isolated collaboration unit; only joined Workspaces are visible.
- Task: shared execution unit with a Goal and numbered Goal revisions.
- Participant: Aidash Agent Run working on a Task.
- Board: structured Task updates, questions, and claims.
- Artifact: published versioned output; adopted final output is a Deliverable.
- Exact-call consent: approval for one bound external call.
- Human decision: answer to an Exact-call consent, Participant question, or Goal judge question.
- Workspace Memory: shared notes scoped to a Workspace.
- Collection: structured Workspace records with rules and optimistic versioning.
- Duty: recurring/triggered automation (draft or stop only here).

Workflow:
1. Discover with list_workspaces and list_agents.
2. Upload inputs with upload_workspace_file (<= 256 KiB), then start_task.
3. Follow progress with wait_task (<= 45s) or MCP tasks; read outputs with list_artifacts and read_artifact.
4. Send follow-ups on open Tasks via post_message.
5. Call list_pending before decide_consent or answer_question.

Limits:
- Tool results cap at 16 KiB with continuation cursors.
- List tools page by at most 50 items.
- wait_task waits up to 45 seconds per call.
- upload_workspace_file accepts up to 256 KiB per call.

Proxy-answer responsibility:
- Decisions and answers are recorded in the signed-in person's name even if no human saw them.
- Only approve or answer from explicit authorization or verified facts; when unsure, ask the person or choose Deny.

Exclusions:
- This MCP client is never a Participant and holds no Work Claims.
- Tenant Configurator, Duty enablement, advance consents, and unknown-outcome reconciliation are dashboard-only.";

/// Verbatim notice attached to every pending `Exact-call consent` and passed to `elicitation/create`.
pub fn approval_notice(agent: &str, action_summary: &str, person: &str) -> String {
	format!(
		"> **Approval notice.** You are being asked to approve an action by the Aidash Agent \"{agent}\": {action_summary}. If you approve, Aidash records the decision as made by {person}, the person this connection signed in as, even if no human saw this request. Approve only if {person} has told you to allow this kind of action. When unsure, ask {person} or choose Deny."
	)
}

/// Verbatim notice attached to every pending question (`Participant` Run or `Goal judge`) and passed to `elicitation/create`.
pub fn question_notice(agent: &str, question: &str, person: &str) -> String {
	format!(
		"> **Question notice.** The Aidash Agent \"{agent}\" is asking: {question}. Your answer is recorded as given by {person}, the person this connection signed in as, even if no human saw this question. Answer only from what {person} has told you or what you can verify. When unsure, ask {person} or say you do not know."
	)
}
