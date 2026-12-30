//! Public Shared Task and usage projections. A Run credential never authorizes
//! acting as the person who requested the Task.
use crate::{
	Store,
	http::{Actor, Reply, Request},
};
use aidash_application::{
	Error, OutsideTx, Result, coordination::WorkspaceState, ports::WorkspaceRepository,
	work_claims::ClaimProgress,
};
use aidash_domain::{
	ArtifactVersionRef, BoardEntryKind, ForbiddenReason, RunAuthority, TaskId, WorkspaceId,
	budgets::{Allowance, BudgetMonth},
	candidate::{GapAnswer, Submission, Submitted},
	external_operations::ClaimHold,
	ids::{
		CandidateId, ClaimGeneration, ClaimId, FileId, GoalRevision, IdentityId, MessageId, RunId,
	},
	message::{Author, NewMessage},
	task::{AgentRef, DEFAULT_JUDGE_HEADROOM_NANOCREDITS, GoalText, MoreRoom, NewTask, TaskLimits},
	work_claims::ClaimedResource,
};
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

mod approvals;
mod artifacts;
mod monitoring;
mod runs;
mod timeline;
pub(crate) use approvals::ReceiptKeys;
pub(crate) use artifacts::{content, listed, public, publish, read};
pub(crate) use timeline::steps;

#[cfg(test)]
mod tests;

// The request arrived as valid JSON but failed a field or domain rule.
// Conflicts and missing targets keep their distinct application errors.
fn semantic(error: Error) -> crate::Error {
	match crate::Error::from(error) {
		crate::Error::Invalid(message) => crate::Error::Unprocessable(message),
		crate::Error::Json(e) if e.is_data() => crate::Error::Unprocessable(e.to_string()),
		other => other,
	}
}

/// Refuse the credentials that Runs and Scripts work with.
fn require_person(actor: &Actor) -> Result<()> {
	if actor.run.is_some() || actor.script.is_some() {
		return Err(Error::Unauthorized);
	}
	Ok(())
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> crate::Result<Reply> {
	let method = req.method.as_str();
	if actor.script.is_some()
		&& !matches!(
			(method, path),
			(
				"GET",
				["usage"]
					| ["tasks"] | ["tasks", _]
					| ["tasks", _, "artifacts"]
					| ["artifacts", _, "versions", _, "content"]
			)
		) {
		return Err(Error::Unauthorized.into());
	}
	match (method, path) {
		("GET", ["artifacts", id, "versions", version, "content"]) => {
			let reference = ArtifactVersionRef {
				artifact_id: id.parse()?,
				version: version
					.parse::<i32>()
					.ok()
					.filter(|v| *v > 0)
					.ok_or_else(|| Error::Invalid("Expected a positive Artifact version".into()))?,
			};
			let reply = artifacts::download(store, outside, actor, ws, reference).await?;
			// Script completion or revocation during blob I/O must close
			// access even while the invoking person remains a member.
			if let Some(operation) = actor.script {
				let token = req
					.header("authorization")
					.or_else(|| req.header("proxy-authorization"))
					.and_then(|h| h.strip_prefix("Bearer "))
					.ok_or(Error::Unauthorized)?;
				if crate::registry::sdk_identity(store, outside, ws, token, method, path).await?
					!= (actor.person, actor.run, operation)
				{
					return Err(Error::Unauthorized.into());
				}
			}
			Ok(reply)
		}
		(_, ["approvals", ..]) => {
			if actor.run.is_some() {
				return Err(Error::Unauthorized.into());
			}
			approvals::handle(store, outside, actor.person, ws, path, req).await
		}
		("GET", ["tasks", id]) => timeline::read(store, outside, actor, ws, id.parse()?).await,
		("GET", ["tasks", id, "timeline"]) => {
			timeline::timeline(store, outside, actor, ws, id.parse()?).await
		}
		("GET", ["tasks", id, "activities", step]) => {
			timeline::activity(store, outside, actor, ws, id.parse()?, step.parse()?).await
		}
		("POST", ["tasks", id, "runs", run, action @ ..]) => {
			let target = (id.parse()?, run.parse()?);
			runs::act(store, outside, actor, ws, target, action, req).await
		}
		("GET", ["monitoring"]) => monitoring::read(store, outside, actor, ws, req).await,
		("GET", _) => {
			let value = store
				.read_workspace(outside, ws, move |state, now| {
					show(state, actor, path, req, now)
				})
				.await
				.map_err(semantic)?;
			Reply::json(value)
		}
		_ => {
			let body = req.json()?;
			let value = store
				.transact(outside, ws, move |state, now| {
					admit(state, actor, now)?;
					match (method, path) {
						("POST", ["tasks"]) if actor.run.is_none() => {
							start(state, actor.person, serde_json::from_value(body)?, now)
						}
						("PATCH", ["tasks", id]) if actor.run.is_none() => {
							let id = id.parse()?;
							let patch: Patch = serde_json::from_value(body)?;
							if let Some(limit) = patch.budget_limit_nanocredits {
								state.change_task_budget(id, actor.person, limit, now)?;
							}
							Ok(json!(state.task(id)?.task))
						}
						("POST", ["tasks", id, tail @ ..]) => {
							let id = id.parse()?;
							state.task(id)?;
							match actor.run {
								Some(auth) if id == auth.task_id && ws == auth.workspace_id => {
									write_run(state, auth, tail, body, now)
								}
								Some(_) => Err(Error::Unauthorized),
								None => write_person(state, actor.person, id, tail, body, now),
							}
						}
						("POST", ["tasks"]) | ("PATCH", ["tasks", _]) => Err(Error::Unauthorized),
						_ => Err(Error::NotFound("Task route".into())),
					}
				})
				.await
				.map_err(semantic)?;
			if matches!(path, ["tasks", _, "claims", _, "release"]) {
				Ok(Reply::empty(StatusCode::NO_CONTENT))
			} else {
				Reply::json(value)
			}
		}
	}
}

fn admit(state: &WorkspaceState, actor: &Actor, now: DateTime<Utc>) -> Result<()> {
	state.access(actor.person)?;
	if let Some(auth) = actor.run {
		state.participant(auth, now)?;
	}
	Ok(())
}

fn show(
	state: &WorkspaceState,
	actor: &Actor,
	path: &[&str],
	req: &Request,
	now: DateTime<Utc>,
) -> Result<Value> {
	admit(state, actor, now)?;
	match path {
		["tasks"] => {
			let mut tasks: Vec<_> = state.tasks.values().map(|s| &s.task).collect();
			tasks.sort_unstable_by_key(|t| std::cmp::Reverse((t.created_at, t.id)));
			Ok(json!(tasks))
		}
		["usage"] => Ok(usage(state, now)),
		["tasks", id, tail @ ..] => {
			let id = id.parse()?;
			let task = state.task(id)?;
			match tail {
				["messages"] => match req.query.get("view").map(String::as_str) {
					Some("board") => Ok(json!(state.board(actor.person, id, now)?)),
					None | Some("thread") => Ok(json!(state.thread(actor.person, id)?)),
					_ => Err(Error::Invalid("Unknown Message view".into())),
				},
				["claims"] => Ok(json!(task.claims)),
				["candidates"] => Ok(json!(task.candidates)),
				["judgments"] => Ok(json!(task.judgments)),
				["artifacts"] => Ok(json!(artifacts::listed(task))),
				_ => Err(Error::NotFound("Task route".into())),
			}
		}
		_ => Err(Error::NotFound("Task route".into())),
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
	request: GoalText,
	title: Option<String>,
	agents: Option<Vec<AgentRef>>,
	#[serde(default)]
	input_file_ids: Vec<FileId>,
	#[serde(flatten)]
	limits: TaskLimits,
}

/// Only what is named changes. A present null removes the limit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	#[serde(default, deserialize_with = "crate::http::present")]
	budget_limit_nanocredits: Option<Option<i64>>,
}

/// What is kept for the Goal judge counts against the Tenant's Budget for as long as the Task is
/// open. Without a limit of the Workspace, only an administrator may keep more than usual.
fn settle_headroom(
	state: &WorkspaceState,
	person: IdentityId,
	limits: &mut TaskLimits,
) -> Result<()> {
	if state.workspace.monthly_budget_nanocredits.is_some()
		|| state.access(person)?.role().administrates()
	{
		return Ok(());
	}
	match limits.judge_headroom_nanocredits {
		Some(kept) if kept > DEFAULT_JUDGE_HEADROOM_NANOCREDITS => {
			Err(Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly))
		}
		Some(_) => Ok(()),
		// It is a tenth of the Task's limit, which anybody may set as high as they like.
		None => {
			if limits
				.budget_limit_nanocredits
				.is_some_and(|limit| limit / 10 > DEFAULT_JUDGE_HEADROOM_NANOCREDITS)
			{
				limits.judge_headroom_nanocredits = Some(DEFAULT_JUDGE_HEADROOM_NANOCREDITS);
			}
			Ok(())
		}
	}
}

fn start(
	state: &mut WorkspaceState,
	person: IdentityId,
	mut request: Start,
	now: DateTime<Utc>,
) -> Result<Value> {
	let title = request.title.unwrap_or_else(|| {
		request
			.request
			.as_str()
			.split_whitespace()
			.collect::<Vec<_>>()
			.join(" ")
			.chars()
			.take(200)
			.collect()
	});
	settle_headroom(state, person, &mut request.limits)?;
	let agents = request.agents.map_or_else(|| state.default_agents(), Ok)?;
	let mut files = Vec::new();
	for id in request.input_file_ids {
		let latest = state
			.files
			.versions
			.range((id, 1)..=(id, i32::MAX))
			.next_back()
			.ok_or_else(|| Error::NotFound("Workspace input".into()))?
			.1;
		let file = &state.file_version(person, id, latest.file.version)?.file;
		files.push(json!({"id":id,"version":file.version,"path":file.path}));
	}
	let id = state.start_task(
		NewTask {
			id: Uuid::new_v4().into(),
			workspace_id: state.workspace.id,
			requester: person,
			title,
			goal: request.request,
			limits: request.limits,
			duty_event_id: None,
		},
		&agents,
		now,
	)?;
	if !files.is_empty() {
		// The harness consumes the same pinned input field for direct work
		// and for a scheduled Task. File reads recheck the live version.
		state.task_mut(id)?.duty_input = Some(json!({"files":files}));
	}
	Ok(json!(state.task(id)?.task))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revise {
	text: GoalText,
	expected_revision: GoalRevision,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Post {
	body: String,
	reply_to_id: Option<MessageId>,
	board_kind: Option<BoardEntryKind>,
	#[serde(default)]
	artifact_refs: Vec<ArtifactVersionRef>,
	response: Option<Response>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
	Preference { candidate_id: CandidateId },
	Information { candidate_id: CandidateId },
	Continue { allow: MoreRoom },
}

impl Post {
	fn message(self) -> NewMessage {
		NewMessage {
			id: Uuid::new_v4().into(),
			reply_to: self.reply_to_id,
			board_kind: self.board_kind,
			body: self.body,
			artifact_refs: self.artifact_refs,
		}
	}
}

fn write_person(
	state: &mut WorkspaceState,
	person: IdentityId,
	id: TaskId,
	tail: &[&str],
	body: Value,
	now: DateTime<Utc>,
) -> Result<Value> {
	match tail {
		["goal"] => {
			let revise: Revise = serde_json::from_value(body)?;
			state.revise_goal(id, person, revise.expected_revision, revise.text, now)?;
			Ok(json!(state.task(id)?.goals.last()))
		}
		["stop"] => {
			state.stop_task(id, person, now)?;
			Ok(json!(state.task(id)?.task))
		}
		["messages"] => {
			let post: Post = serde_json::from_value(body)?;
			match post.response {
				Some(
					Response::Preference { candidate_id } | Response::Information { candidate_id },
				) => {
					if post.reply_to_id.is_some()
						|| post.board_kind.is_some()
						|| !post.artifact_refs.is_empty()
					{
						return Err(Error::Invalid(
							"A judgment answer is a plain Message".into(),
						));
					}
					let answer = if matches!(post.response, Some(Response::Preference { .. })) {
						GapAnswer::Preference(post.body)
					} else {
						GapAnswer::Information(post.body)
					};
					let index = state.task(id)?.messages.len();
					state.answer_gap(id, person, candidate_id, answer, now)?;
					return Ok(json!(state.task(id)?.messages[index]));
				}
				Some(Response::Continue { allow }) => {
					state.continue_task(id, person, allow, now)?
				}
				None => {}
			}
			let waiting = match post.reply_to_id {
				Some(question) => waiting_for_reply(state, person, id, question)?,
				None => None,
			};
			let message = state.post_person(person, id, post.message(), now)?;
			if let Some(run) = waiting {
				state.answer_run(id, run, person, json!(message.body), now)?;
			}
			Ok(json!(message))
		}
		["claims" | "artifacts" | "candidates", ..] => Err(Error::Unauthorized),
		_ => Err(Error::NotFound("Task route".into())),
	}
}

/// A human_request records the question Message as its wait key. An
/// unrelated reply or an old question cannot release a different wait.
fn waiting_for_reply(
	state: &WorkspaceState,
	person: IdentityId,
	id: TaskId,
	question: MessageId,
) -> Result<Option<RunId>> {
	let task = state.task(id)?;
	if state
		.access(person)?
		.require_requester_or_administrator(task.task.requester_identity_id)
		.is_err()
	{
		return Ok(None);
	}
	let Some(Author::Run(run)) = task
		.messages
		.iter()
		.find(|m| m.id == question && m.board_kind == Some(BoardEntryKind::Question))
		.map(|m| m.author)
	else {
		return Ok(None);
	};
	let matches = task.wait_keys.get(&run) == Some(&question.to_string())
		&& task.run(run)?.phase == aidash_domain::RunPhase::WaitingForHuman;
	Ok(matches.then_some(run))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
	resource_kind: String,
	resource_key: String,
	input_version: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
	claim_generation: ClaimGeneration,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewal {
	claim_generation: ClaimGeneration,
	progress_fingerprint: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
	goal_revision: GoalRevision,
	#[serde(alias = "expected_active_candidate_id")]
	replaces_candidate_id: Option<CandidateId>,
	answer_text: String,
	#[serde(default)]
	artifact_versions: Vec<ArtifactVersionRef>,
}

fn write_run(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	tail: &[&str],
	body: Value,
	now: DateTime<Utc>,
) -> Result<Value> {
	let claim = match tail {
		["messages"] => {
			let post: Post = serde_json::from_value(body)?;
			if post.response.is_some() {
				return Err(Error::Unauthorized);
			}
			return Ok(json!(state.post_run(auth, post.message(), now)?));
		}
		["artifacts"] => return artifacts::from_upload(state, auth, body, now),
		["candidates"] => {
			let new: Candidate = serde_json::from_value(body)?;
			let candidate = state.submit(
				auth,
				Submission {
					id: Uuid::new_v4().into(),
					goal_revision: new.goal_revision,
					answer_text: new.answer_text,
					artifact_versions: new.artifact_versions,
					replaces: new.replaces_candidate_id,
				},
				now,
			)?;
			let (Submitted::Same(id) | Submitted::Pending(id) | Submitted::Queued(id)) = candidate;
			let row = state
				.task(auth.task_id)?
				.candidates
				.iter()
				.find(|c| c.id == id)
				.ok_or_else(|| Error::Internal("Missing submitted candidate".into()))?;
			return Ok(json!(row));
		}
		["claims"] => {
			let new: Claim = serde_json::from_value(body)?;
			let resource = ClaimedResource::new(
				auth.task_id,
				new.resource_kind,
				new.resource_key,
				new.input_version,
			)?;
			state.claim_work(auth, resource, now)?.0
		}
		["claims", id, "renew"] => {
			let claim_id = id.parse()?;
			let renewal: Renewal = serde_json::from_value(body)?;
			let held = ClaimHold {
				claim_id,
				claim_generation: renewal.claim_generation,
			};
			// A fingerprint identifies a published result. The application
			// checks its author, scope, freshness, and previous renewals.
			let reference =
				published_progress(state, auth, claim_id, &renewal.progress_fingerprint)?;
			state.renew_claim(auth, held, ClaimProgress::Published(reference), now)?;
			claim_id
		}
		["claims", id, "release"] => {
			let release: Release = serde_json::from_value(body)?;
			state.release_claim(
				auth,
				ClaimHold {
					claim_id: id.parse()?,
					claim_generation: release.claim_generation,
				},
				now,
			)?;
			return Ok(Value::Null);
		}
		["goal" | "stop"] => return Err(Error::Unauthorized),
		_ => return Err(Error::NotFound("Task route".into())),
	};
	let row = state
		.task(auth.task_id)?
		.claims
		.iter()
		.find(|c| c.id == claim)
		.ok_or_else(|| Error::Internal("Missing acquired claim".into()))?;
	Ok(json!(row))
}

fn published_progress(
	state: &WorkspaceState,
	auth: RunAuthority,
	claim: ClaimId,
	fingerprint: &str,
) -> Result<ArtifactVersionRef> {
	let task = state.task(auth.task_id)?;
	if !task.claims.iter().any(|c| c.id == claim) {
		return Err(Error::NotFound("Work Claim".into()));
	}
	let digest = fingerprint.strip_prefix("artifact:").unwrap_or(fingerprint);
	let digest = digest.strip_prefix("sha256:").unwrap_or(digest);
	task.artifacts
		.iter()
		.filter(|a| {
			a.author_run_id == auth.run_id
				&& a.sha256.strip_prefix("sha256:").unwrap_or(&a.sha256) == digest
				&& !task.withdrawn.contains(&a.reference())
				&& task
					.messages
					.iter()
					.any(|m| m.claim_id == Some(claim) && m.artifact_refs.contains(&a.reference()))
		})
		.max_by_key(|a| a.created_at)
		.map(|a| a.reference())
		.ok_or_else(|| {
			Error::Conflict(
				"No publication for this Work Claim matches the progress fingerprint".into(),
			)
		})
}

fn allowance(a: Allowance) -> Value {
	json!({
		"limit_nanocredits": a.limit_nanocredits,
		"spent_nanocredits": a.spent_nanocredits,
		"reserved_nanocredits": a.reserved_nanocredits,
		"judge_headroom_nanocredits": a.judge_headroom_nanocredits
	})
}

fn usage(state: &WorkspaceState, now: DateTime<Utc>) -> Value {
	let month = BudgetMonth::of(now);
	let tasks: Vec<_> = state
		.tasks
		.values()
		.map(|t| {
			let mut view = allowance(state.task_allowance(&t.task));
			view["task_id"] = json!(t.task.id);
			view["title"] = json!(t.task.title);
			view
		})
		.collect();
	let attempts: Vec<_> = state
		.reservations
		.values()
		.filter(|a| a.month == month)
		.map(|a| {
			let usage = state.inference_usage.get(&a.attempt_id);
			json!({
				"attempt_id": a.attempt_id,
				"task_id": a.task_id,
				"run_id": a.run_id,
				"purpose": a.purpose,
				"reserved_nanocredits": a.reserved_nanocredits,
				"actual_nanocredits": a.actual_nanocredits,
				"state": a.state,
				"created_at": a.created_at,
				"settled_at": a.settled_at,
				"model": usage.map(|u| &u.route.model),
				"input_tokens": usage.and_then(|u| u.input_tokens),
				"output_tokens": usage.and_then(|u| u.output_tokens),
				"cache_read_tokens": usage.and_then(|u| u.cache_read_tokens)
			})
		})
		.collect();
	json!({"month":month,"workspace":allowance(state.spending(now).under(state.workspace.monthly_budget_nanocredits)),"tasks":tasks,"attempts":attempts})
}
