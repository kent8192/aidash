//! Pending prompts & proxy decision tools: `list_pending`, `decide_consent`, `answer_question`.
//! Also provides shared prompt-collection and commit helpers used by `wait_task` + `elicitation/create`.

use super::{paginate_items, resolve_arg_workspace};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::{
		auth::{ToolError, accessible_workspaces, person_display_name, provenance},
		elicitation::ElicitPrompt,
		instructions::{approval_notice, question_notice},
	},
};
use aidash_application::{
	OutsideTx,
	coordination::{TaskState, WorkspaceState},
	external_operations::Approval,
	ports::WorkspaceRepository,
};
use aidash_domain::{
	BoardEntryKind, CandidateStatus, ExactCall, McpAnswerSource, RunId, RunPhase, TaskId,
	WaitReason, WorkspaceId,
	candidate::GapAnswer,
	consent::ConsentStatus,
	ids::{CandidateId, ConsentId, IdentityId, MessageId},
	judgment::{AttemptState, Verdict},
	message::{Author, NewMessage},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

fn agent_display_name(state: &WorkspaceState, task: &TaskState, run_id: RunId) -> String {
	let Some(run) = task.runs.get(&run_id) else {
		return "Aidash Agent".into();
	};
	let agent_ref = run.agent();
	if let Some(specialist) = task.specialists.get(&agent_ref) {
		return specialist.name.clone();
	}
	if let Some(agent) = state.registry.agents.get(&agent_ref) {
		return agent.definition.name.clone();
	}
	agent_ref.agent_id
}

fn action_summary(call: &ExactCall) -> String {
	format!("{} {} ({})", call.operation, call.target, call.destination)
}

/// Collect ONLY the 3 MCP-authorized prompt kinds in `state`:
/// 1. `Exact-call consent` (`Approval::Consent` only; excludes `PickPayload` and `Reconcile`)
/// 2. `Participant` Run questions (`WaitReason::HumanQuestion`)
/// 3. `Goal judge` `NeedsHuman` questions (`CandidateStatus::NeedsHumanDecision`)
///
/// Excludes `Improvement`, `RegistryProposal`, `DutyAttention`, `ConnectionReconnect`, and `LimitReached`.
pub fn collect_pending_in_workspace(
	state: &WorkspaceState,
	person: IdentityId,
	person_name: &str,
	task_filter: Option<TaskId>,
) -> aidash_application::Result<Vec<(Value, ElicitPrompt)>> {
	let access = state.access(person)?;
	let mut collected: Vec<(chrono::DateTime<chrono::Utc>, Value, ElicitPrompt)> = Vec::new();

	// 1. Pending Exact-call consents (strictly excludes PickPayload & Reconcile).
	for approval in state.approvals(person)? {
		let Approval::Consent { consent, arguments } = approval else {
			continue;
		};
		if task_filter.is_some_and(|tid| tid != consent.task_id) {
			continue;
		}
		let Ok(task) = state.task(consent.task_id) else {
			continue;
		};
		if !task.task.status.is_open() {
			continue;
		}
		let agent = agent_display_name(state, task, consent.requested_by_run_id);
		let summary = action_summary(&consent.call);
		let notice = approval_notice(&agent, &summary, person_name);
		let connection_name = state
			.registry
			.connections
			.get(&consent.call.connection_id)
			.map_or_else(|| consent.call.destination.clone(), |c| c.name.clone());
		let item = json!({
			"kind": "exact_call_consent",
			"consent_id": consent.id,
			"workspace_id": state.workspace.id,
			"workspace_label": state.workspace.label,
			"task_id": consent.task_id,
			"task_title": task.task.title,
			"run_id": consent.requested_by_run_id,
			"agent_name": agent,
			"connection_name": connection_name,
			"action_summary": summary,
			"call": consent.call,
			"arguments": arguments,
			"notice": notice,
			"created_at": consent.created_at,
		});
		let elicit = ElicitPrompt::ExactCallConsent {
			consent_id: consent.id,
			call: consent.call,
			notice,
		};
		collected.push((consent.created_at, item, elicit));
	}

	// 2. Participant Run questions & 3. Goal judge NeedsHuman questions.
	for task in state.tasks.values() {
		if task_filter.is_some_and(|tid| tid != task.task.id) {
			continue;
		}
		if !task.task.status.is_open()
			|| access
				.require_requester_or_administrator(task.task.requester_identity_id)
				.is_err()
		{
			continue;
		}

		// Participant Run questions.
		for run in task.runs.values() {
			if run.phase != RunPhase::WaitingForHuman
				|| run.wait_reason != Some(WaitReason::HumanQuestion)
			{
				continue;
			}
			let wait_key_id = task
				.wait_keys
				.get(&run.id)
				.and_then(|s| s.parse::<MessageId>().ok());
			let asked = wait_key_id
				.and_then(|mid| task.messages.iter().find(|m| m.id == mid))
				.or_else(|| {
					task.messages.iter().rev().find(|m| {
						m.author == Author::Run(run.id)
							&& m.board_kind == Some(BoardEntryKind::Question)
					})
				});
			let Some(asked) = asked else {
				continue;
			};
			let agent = agent_display_name(state, task, run.id);
			let notice = question_notice(&agent, &asked.body, person_name);
			let item = json!({
				"kind": "run_question",
				"question_message_id": asked.id,
				"workspace_id": state.workspace.id,
				"workspace_label": state.workspace.label,
				"task_id": task.task.id,
				"task_title": task.task.title,
				"run_id": run.id,
				"agent_name": agent,
				"question": asked.body,
				"notice": notice,
				"created_at": asked.created_at,
			});
			let elicit = ElicitPrompt::RunQuestion {
				question_message_id: asked.id,
				task_id: task.task.id,
				notice,
			};
			collected.push((asked.created_at, item, elicit));
		}

		// Goal judge NeedsHuman questions.
		for candidate in &task.candidates {
			if candidate.status != CandidateStatus::NeedsHumanDecision
				|| candidate.goal_revision != task.task.current_goal_revision
			{
				continue;
			}
			let Some((question, since)) = task.judgments.iter().rev().find_map(|attempt| {
				let Some(Verdict::NeedsHuman { question, .. }) = &attempt.verdict else {
					return None;
				};
				(attempt.candidate_id == candidate.id && attempt.state == AttemptState::Adopted)
					.then(|| {
						(
							question.clone(),
							attempt.settled_at.unwrap_or(attempt.started_at),
						)
					})
			}) else {
				continue;
			};
			let notice = question_notice("Goal judge", &question, person_name);
			let item = json!({
				"kind": "judge_question",
				"candidate_id": candidate.id,
				"workspace_id": state.workspace.id,
				"workspace_label": state.workspace.label,
				"task_id": task.task.id,
				"task_title": task.task.title,
				"agent_name": "Goal judge",
				"question": question,
				"notice": notice,
				"created_at": since,
			});
			let elicit = ElicitPrompt::JudgeQuestion {
				candidate_id: candidate.id,
				task_id: task.task.id,
				notice,
			};
			collected.push((since, item, elicit));
		}
	}

	collected.sort_by_key(|(at, _, _)| *at);
	Ok(collected
		.into_iter()
		.map(|(_, item, elicit)| (item, elicit))
		.collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPendingArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: Option<TaskId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_pending(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListPendingArgs = serde_json::from_value(args)?;
	let person = client.identity_id;
	let person_name = person_display_name(store, outside, person).await?;
	let target_workspaces = if input.workspace_id.is_some() || input.task_id.is_some() {
		vec![resolve_arg_workspace(store, outside, client, input.workspace_id).await?]
	} else {
		accessible_workspaces(store, outside, client).await?
	};

	let mut all_items = Vec::new();
	for ws in target_workspaces {
		let p_name = person_name.clone();
		let task_filter = input.task_id;
		let found = store
			.read_workspace(outside, ws.workspace.id, move |state, _| {
				collect_pending_in_workspace(state, person, &p_name, task_filter)
			})
			.await;
		match found {
			Ok(entries) => {
				for (item, _) in entries {
					all_items.push(item);
				}
			}
			Err(
				aidash_application::Error::NotFound(_)
				| aidash_application::Error::ForbiddenBecause(_),
			) => continue,
			Err(other) => return Err(other.into()),
		}
	}
	paginate_items(
		"pending",
		all_items,
		input.cursor.as_deref(),
		input.limit,
		serde_json::Map::new(),
	)
}

pub struct ConsentDecisionInput {
	pub consent_id: ConsentId,
	pub approve: bool,
	pub call: ExactCall,
	pub answer_source: McpAnswerSource,
}

pub struct RunQuestionAnswer {
	pub task_id: TaskId,
	pub question_message_id: MessageId,
	pub answer: String,
	pub answer_source: McpAnswerSource,
}

pub struct JudgeQuestionAnswer {
	pub task_id: TaskId,
	pub candidate_id: CandidateId,
	pub kind: String,
	pub answer: String,
	pub answer_source: McpAnswerSource,
}

/// Commit an `Exact-call consent` decision with the specified `McpAnswerSource`.
pub async fn commit_consent_decision(
	store: &Store,
	outside: &mut OutsideTx,
	ws_id: WorkspaceId,
	client: &AuthenticatedMcpClient,
	input: ConsentDecisionInput,
) -> Result<Value, ToolError> {
	let person = client.identity_id;
	let stamp = provenance(client, Some(input.answer_source));
	let ConsentDecisionInput {
		consent_id,
		approve,
		call,
		..
	} = input;
	let decided = store
		.transact(outside, ws_id, move |state, now| {
			let access = state.access(person)?;
			let mut target_task = None;
			let mut is_operation_id = false;
			for task in state.tasks.values() {
				if access
					.require_requester_or_administrator(task.task.requester_identity_id)
					.is_err()
				{
					continue;
				}
				if let Some(consent) = task.consents.iter().find(|c| c.id == consent_id) {
					if consent.status != ConsentStatus::Pending || !task.task.status.is_open() {
						return Err(aidash_application::Error::Conflict(
							"This Exact-call consent is no longer pending.".into(),
						));
					}
					target_task = Some(task.task.id);
					break;
				}
				if task.operations.iter().any(|op| op.id.get() == consent_id.get()) {
					is_operation_id = true;
				}
			}
			let task_id = match target_task {
				Some(id) => id,
				None if is_operation_id => {
					return Err(aidash_application::Error::Unprocessable(
						"Only Exact-call consents can be decided over MCP; PickCall, AttachReceipt, and Stop require the dashboard."
							.into(),
					));
				}
				None => {
					return Err(aidash_application::Error::NotFound(
						"Exact-call consent".into(),
					));
				}
			};
			state.decide_consent(person, task_id, consent_id, &call, approve, now)?;
			let consent = state
				.task_mut(task_id)?
				.consents
				.iter_mut()
				.find(|c| c.id == consent_id)
				.ok_or_else(|| aidash_application::Error::NotFound("Exact-call consent".into()))?;
			consent.mcp_client = Some(stamp.clone());
			Ok(json!({
				"consent_id": consent.id,
				"task_id": consent.task_id,
				"operation_id": consent.operation_id,
				"status": consent.status,
				"decided_by": consent.decided_by,
				"decided_at": consent.decided_at,
				"mcp_client": consent.mcp_client,
			}))
		})
		.await?;
	Ok(decided)
}

/// Commit a `Participant` Run question answer with the specified `McpAnswerSource`.
pub async fn commit_run_question_answer(
	store: &Store,
	outside: &mut OutsideTx,
	ws_id: WorkspaceId,
	client: &AuthenticatedMcpClient,
	input: RunQuestionAnswer,
) -> Result<Value, ToolError> {
	let person = client.identity_id;
	let stamp = provenance(client, Some(input.answer_source));
	let RunQuestionAnswer {
		task_id,
		question_message_id,
		answer,
		..
	} = input;
	let result = store
		.transact_task(outside, ws_id, task_id, move |state, now| {
			let access = state.access(person)?;
			let task = state.task(task_id)?;
			task.task
				.require_open()
				.map_err(aidash_domain::Error::from)?;
			access.require_requester_or_administrator(task.task.requester_identity_id)?;
			let asked = task
				.messages
				.iter()
				.find(|m| {
					m.id == question_message_id && m.board_kind == Some(BoardEntryKind::Question)
				})
				.ok_or_else(|| aidash_application::Error::NotFound("Question Message".into()))?;
			let Author::Run(run_id) = asked.author else {
				return Err(aidash_application::Error::Unprocessable(
					"Message is not a Participant Run question.".into(),
				));
			};
			let run = task.run(run_id)?;
			if run.phase != RunPhase::WaitingForHuman
				|| run.wait_reason != Some(WaitReason::HumanQuestion)
				|| task.wait_keys.get(&run_id) != Some(&question_message_id.to_string())
			{
				return Err(aidash_application::Error::Conflict(
					"This Participant Run question is no longer waiting for an answer.".into(),
				));
			}
			let mut posted = state.post_person(
				person,
				task_id,
				NewMessage {
					id: Uuid::new_v4().into(),
					recipient_run_ids: vec![],
					priority: Default::default(),
					reason: None,
					task_seq: 0,
					reply_to: Some(question_message_id),
					board_kind: None,
					body: answer.clone(),
					artifact_refs: vec![],
				},
				now,
			)?;
			if let Some(stored) = state
				.task_mut(task_id)?
				.messages
				.iter_mut()
				.rev()
				.find(|m| m.id == posted.id)
			{
				stored.mcp_client = Some(stamp.clone());
			}
			posted.mcp_client = Some(stamp.clone());
			state.answer_run(task_id, run_id, person, json!(answer), now)?;
			Ok(json!({
				"answered": true,
				"kind": "run_question",
				"task_id": task_id,
				"run_id": run_id,
				"question_message_id": question_message_id,
				"message": posted,
			}))
		})
		.await?;
	Ok(result)
}

/// Commit a `Goal judge` `NeedsHuman` question answer (`information` or `preference`) with the specified `McpAnswerSource`.
pub async fn commit_judge_question_answer(
	store: &Store,
	outside: &mut OutsideTx,
	ws_id: WorkspaceId,
	client: &AuthenticatedMcpClient,
	input: JudgeQuestionAnswer,
) -> Result<Value, ToolError> {
	let gap_kind = match input.kind.as_str() {
		"information" => true,
		"preference" => false,
		other => {
			return Err(ToolError::new(
				"invalid_input",
				format!(
					"Invalid answer kind {other:?}; expected \"information\" or \"preference\"."
				),
			));
		}
	};
	let person = client.identity_id;
	let stamp = provenance(client, Some(input.answer_source));
	let JudgeQuestionAnswer {
		task_id,
		candidate_id,
		answer,
		..
	} = input;
	let result = store
		.transact_task(outside, ws_id, task_id, move |state, now| {
			state.access(person)?;
			let msg_index = state.task(task_id)?.messages.len();
			let gap_answer = if gap_kind {
				GapAnswer::Information(answer.clone())
			} else {
				GapAnswer::Preference(answer.clone())
			};
			state.answer_gap(task_id, person, candidate_id, gap_answer, now)?;
			let posted = state
				.task_mut(task_id)?
				.messages
				.get_mut(msg_index)
				.ok_or_else(|| {
					aidash_application::Error::Internal("Missing answer Message".into())
				})?;
			posted.mcp_client = Some(stamp.clone());
			let posted_clone = posted.clone();
			Ok(json!({
				"answered": true,
				"kind": "judge_question",
				"task_id": task_id,
				"candidate_id": candidate_id,
				"answer_kind": if gap_kind { "information" } else { "preference" },
				"message": posted_clone,
			}))
		})
		.await?;
	Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideConsentArgs {
	workspace_id: Option<WorkspaceId>,
	consent_id: ConsentId,
	approve: bool,
	call: ExactCall,
}

pub async fn decide_consent(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: DecideConsentArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let decided = commit_consent_decision(
		store,
		outside,
		ws.workspace.id,
		client,
		ConsentDecisionInput {
			consent_id: input.consent_id,
			approve: input.approve,
			call: input.call,
			answer_source: McpAnswerSource::ModelTool,
		},
	)
	.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"consent": decided,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerQuestionArgs {
	workspace_id: Option<WorkspaceId>,
	task_id: TaskId,
	answer: String,
	question_message_id: Option<MessageId>,
	candidate_id: Option<CandidateId>,
	kind: Option<String>,
}

pub async fn answer_question(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: AnswerQuestionArgs = serde_json::from_value(args)?;
	if input.answer.trim().is_empty() {
		return Err(ToolError::new("invalid_input", "Answer must not be empty."));
	}
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	match (input.question_message_id, input.candidate_id) {
		(Some(question_message_id), None) => {
			if input.kind.is_some() {
				return Err(ToolError::new(
					"invalid_input",
					"kind applies only to Goal judge questions (candidate_id).",
				));
			}
			let res = commit_run_question_answer(
				store,
				outside,
				ws.workspace.id,
				client,
				RunQuestionAnswer {
					task_id: input.task_id,
					question_message_id,
					answer: input.answer,
					answer_source: McpAnswerSource::ModelTool,
				},
			)
			.await?;
			Ok(json!({
				"workspace_id": ws.workspace.id,
				"result": res,
			}))
		}
		(None, Some(candidate_id)) => {
			let kind = input.kind.ok_or_else(|| {
				ToolError::new(
					"invalid_input",
					"Provide kind (\"information\" or \"preference\") when answering a Goal judge question.",
				)
			})?;
			let res = commit_judge_question_answer(
				store,
				outside,
				ws.workspace.id,
				client,
				JudgeQuestionAnswer {
					task_id: input.task_id,
					candidate_id,
					kind,
					answer: input.answer,
					answer_source: McpAnswerSource::ModelTool,
				},
			)
			.await?;
			Ok(json!({
				"workspace_id": ws.workspace.id,
				"result": res,
			}))
		}
		_ => Err(ToolError::new(
			"invalid_input",
			"Provide exactly one of question_message_id (Participant question) or candidate_id (Goal judge question).",
		)),
	}
}
