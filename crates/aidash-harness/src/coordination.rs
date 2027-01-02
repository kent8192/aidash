//! What a Run does to its shared Task, on either engine: the tools that change its participation,
//! what ends its turn, and how it leaves. A tool's receipt and its change commit together.
use crate::{activity, brief};
use aidash_application::{
	Error, Result,
	coordination::{TaskState, WorkspaceState},
	work_claims::ClaimProgress,
};
use aidash_domain::{
	AgentEngine, ArtifactVersionRef, CandidateId, NoticeDeliveryState, NoticePriority,
	PeerWaitOutcome, PeerWaitRegistration, RunAuthority, RunId, RunKind, RunPhase, WaitReason,
	agent_code,
	agent_result::{AgentResult, Explain, Explanation, SameCall},
	candidate::{CandidateRefusal, Submission, Submitted},
	duties::Definition as DutyDefinition,
	external_operations::ClaimHold,
	identity::Principal,
	ids::{DutyId, GoalRevision, MessageId, NoticeId, OperationId},
	judgment::Verdict,
	memory::lookup::Lookup,
	message::{Author, BoardEntryKind, NewMessage},
	projection::native::{Envelope, Source},
	statement,
	task::{
		AgentRef, Leave,
		help::Admission,
		specialist::{NewSpecialist, WorkingSet},
	},
	tool::{ArgumentRefusal, BuiltinTool},
	work_claims::{Acquisition, ClaimedResource},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const NO_VERDICT: &str = "Return exactly one valid verdict for the submitted candidate.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
	goal_revision: GoalRevision,
	answer_text: String,
	#[serde(default)]
	artifact_versions: Vec<ArtifactVersionRef>,
	#[serde(alias = "expected_active_candidate_id")]
	replaces_candidate_id: Option<CandidateId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Post {
	#[serde(default)]
	recipient_run_ids: Vec<RunId>,
	#[serde(default)]
	priority: NoticePriority,
	reason: Option<String>,
	body: String,
	board_kind: Option<BoardEntryKind>,
	reply_to_id: Option<MessageId>,
	#[serde(default)]
	artifact_refs: Vec<ArtifactVersionRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
	view: Option<String>,
	#[serde(default)]
	message_ids: Vec<MessageId>,
	#[serde(default)]
	notice_ids: Vec<NoticeId>,
	#[serde(default)]
	unread_notices: bool,
	#[serde(default)]
	after_task_seq: u64,
	limit: Option<usize>,
}

impl Read {
	fn execute(
		self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Value> {
		let participant = state.reader(auth, now)?.role_kind == RunKind::Participant;
		let limit = self.limit.unwrap_or(50).clamp(1, 200);
		if self.view.as_deref() == Some("board") {
			return Ok(json!(state.task(auth.task_id)?.board(now)));
		}
		if self.unread_notices || !self.notice_ids.is_empty() {
			return Ok(json!(state.read_notices(
				auth,
				&self.notice_ids,
				self.after_task_seq,
				limit,
				now
			)?));
		}
		let saved =
			state.read_messages(auth, &self.message_ids, self.after_task_seq, limit, now)?;
		if participant && !saved.is_empty() {
			let mut delivered = state.task(auth.task_id)?.pending_notices(auth.run_id)?;
			delivered.retain(|n| {
				n.kind
					.message_id()
					.is_some_and(|id| saved.iter().any(|m| m.id == id))
			});
			state.presented_messages(auth, &saved, now)?;
			for notice in &mut delivered {
				notice.presented_at = Some(now);
				if notice.delivery_state == NoticeDeliveryState::Pending {
					notice.delivery_state = NoticeDeliveryState::Presented;
				}
			}
			activity::notices(state, auth, &delivered, now)?;
		}
		Ok(json!(saved))
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
	question: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Help {
	agent: AgentRef,
	need: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Specialist {
	agent: AgentRef,
	name: String,
	instructions: String,
	/// That of the Run itself unless it names another one of the Task.
	engine: Option<AgentEngine>,
	uses: WorkingSet,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
	case_key: Option<String>,
	resource_kind: String,
	resource_key: String,
	input_version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewal {
	hold: ClaimHold,
	published: ArtifactVersionRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
	duty_id: DutyId,
	external_event_key: String,
}

/// What a tool of the shared Task did.
pub(crate) enum Effect {
	Done(Value),
	/// Found again for each model call, so no result is stored for replay.
	Lookup(Lookup),
	/// The Run has asked for something and goes on once it is there, or it is done.
	Parting(Parting),
}

/// Why a Run gives its Slot back at the end of its turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Parting {
	PeerWait {
		registration: PeerWaitRegistration,
	},
	Retire,
	Question {
		id: MessageId,
		body: String,
	},
	Operation {
		id: OperationId,
	},
	Event {
		duty_id: DutyId,
		external_event_key: String,
	},
	Key {
		key: String,
	},
}

impl Parting {
	/// What the tool that asked for it answers.
	pub fn answer(&self) -> AgentResult {
		let data = match self {
			Self::Retire => {
				return AgentResult::Done {
					data: json!({"retired":true}),
				};
			}
			Self::PeerWait { registration } => {
				json!(PeerWaitOutcome::Waiting(registration.clone()))
			}
			Self::Question { id, .. } => json!({"question_id":id}),
			Self::Operation { id } => json!({"operation_id":id}),
			Self::Event {
				duty_id,
				external_event_key,
			} => json!({"duty_id":duty_id,"external_event_key":external_event_key}),
			Self::Key { key } => json!({"wait_key":key}),
		};
		AgentResult::Waiting { data }
	}

	/// The question that the next input answers.
	pub fn question(&self) -> Option<Envelope> {
		match self {
			Self::Question { id, body } => Some(brief::envelope(
				Source::HumanRequest,
				json!({"question_id":id}),
				json!(body),
			)),
			_ => None,
		}
	}

	pub fn leave(
		self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		match self {
			Self::PeerWait { .. } => Ok(()),
			Self::Retire => state.leave(auth, Leave::Retire, now),
			Self::Question { id, .. } => {
				state.leave(auth, Leave::Wait(WaitReason::HumanQuestion), now)?;
				state
					.task_mut(auth.task_id)?
					.wait_keys
					.insert(auth.run_id, id.to_string());
				Ok(())
			}
			Self::Operation { id } => state.wait_external(auth, id, now),
			Self::Event {
				duty_id,
				external_event_key,
			} => state.wait_for_event(auth, duty_id, &external_event_key, now),
			Self::Key { key } => state.wait_operation(auth, key, now),
		}
	}
}

fn decode<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T> {
	serde_json::from_value(args.clone()).map_err(|e| {
		Error::ToolRefused(Box::new(
			ArgumentRefusal::NotDecoded {
				words: e.to_string(),
			}
			.into(),
		))
	})
}

/// One argument of a tool that ignores the ones it does not know.
fn field<T: serde::de::DeserializeOwned>(args: &Value, name: &str) -> Result<T> {
	serde_json::from_value(args[name].clone())
		.map_err(|_| Error::Invalid(format!("Invalid {name}")))
}

/// Post what a person has to decide on.
fn ask(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	body: String,
	now: DateTime<Utc>,
) -> Result<Value> {
	let posted = state.post_run(auth, message(BoardEntryKind::Question, body), now)?;
	Ok(serde_json::to_value(posted)?)
}

fn message(kind: BoardEntryKind, body: String) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		recipient_run_ids: vec![],
		priority: NoticePriority::Normal,
		reason: None,
		task_seq: 0,
		reply_to: None,
		board_kind: Some(kind),
		body,
		artifact_refs: Vec::new(),
	}
}

pub(crate) fn progressed(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
) -> Result<()> {
	state
		.task_mut(auth.task_id)?
		.runs
		.get_mut(&auth.run_id)
		.ok_or_else(|| Error::NotFound("Run".into()))?
		.progressed(&auth, now)
		.map_err(aidash_domain::Error::from)?;
	Ok(())
}

/// Whether the Run has left the execution of `auth`, and nobody else has taken it since.
pub(crate) fn let_go(state: &WorkspaceState, auth: RunAuthority) -> Result<bool> {
	let run = state.task(auth.task_id)?.run(auth.run_id)?;
	Ok(run.execution_generation == auth.generation && run.phase != RunPhase::Running)
}

/// Whom a Run can invite, with what it needs to choose between them.
fn discover(state: &WorkspaceState, task: &TaskState) -> Value {
	let model = |engine: &AgentEngine| match engine {
		AgentEngine::InternalModel { model_id } => {
			state.registry.models.get(model_id).map(|model| {
				if model.name.is_empty() {
					model.definition.model_id.clone()
				} else {
					model.name.clone()
				}
			})
		}
		AgentEngine::ExternalAcp { model, .. } => model.clone(),
	};
	let mut seen = std::collections::BTreeSet::new();
	let agents: Vec<Value> = task
		.agents
		.iter()
		.filter(|pin| seen.insert(*pin))
		.map(|pin| match state.registry.agents.get(pin) {
			Some(agent) => json!({
				"agent_id": pin.agent_id,
				"agent_version": pin.agent_version,
				"name": agent.definition.name,
				"description": agent.description,
				"engine": agent.definition.engine,
				"model": model(&agent.definition.engine),
				"uses": agent.definition.uses,
			}),
			// It left the Registry after the Task pinned it.
			None => json!(pin),
		})
		.collect();
	let specialists: Vec<Value> = task
		.specialists
		.iter()
		.map(|(pin, specialist)| {
			json!({
				"agent_id": pin.agent_id,
				"agent_version": pin.agent_version,
				"name": specialist.name,
				"engine": specialist.engine,
				"model": model(&specialist.engine),
				"uses": specialist.uses,
			})
		})
		.collect();
	json!({"agents": agents, "specialists": specialists})
}

pub(crate) fn workspace_tool(name: &str) -> bool {
	matches!(
		name,
		"memory_lookup"
			| "file_search"
			| "file_import"
			| "file_read"
			| "file_save"
			| "goal_propose"
			| "agent_discover"
			| "duty_list"
			| "duty_create"
			| "duty_update"
			| "task_wait"
	)
}

/// A change of the shared state that a Worker of an earlier version began and gave no answer to.
struct LeftOpen;

impl Explain for LeftOpen {
	fn explain(&self) -> Explanation {
		Explanation::new(
			agent_code!("change_outcome_unknown"),
			statement!(
				"The Worker that made this change was replaced before it answered. The change may have been made. It was not made again. Check the Task's Messages or the Duties, and call this again only if it is missing there."
			),
			SameCall::Unknown,
		)
	}
}

/// What to answer to a call of `tool` that is open already.
///
/// An earlier version sent these to the [`Runtime`](crate::Runtime), which changed the shared state
/// in a transaction of its own. Now [`carry_out`] commits the change with its receipt, so only that
/// version can have left such a call open, and making the change now could make it twice.
pub(crate) fn left_open(tool: &str) -> Option<AgentResult> {
	matches!(
		BuiltinTool::parse(tool)?,
		BuiltinTool::GoalPropose
			| BuiltinTool::ConnectionRequest
			| BuiltinTool::DutyCreate
			| BuiltinTool::DutyUpdate
	)
	.then(|| AgentResult::uncertain(&LeftOpen))
}

/// Validate a `peer_wait` call for an External ACP turn without releasing the lease yet.
/// The Worker commits the wait atomically with its post-suspend release checkpoint.
pub(crate) fn prepare_peer_wait(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	args: &Value,
	now: DateTime<Utc>,
) -> Result<Effect> {
	let outcome = state.prepare_peer_wait(auth, decode(args)?, now)?;
	Ok(match outcome {
		PeerWaitOutcome::Waiting(registration) => {
			Effect::Parting(Parting::PeerWait { registration })
		}
		resolved @ PeerWaitOutcome::Resolved(_) => Effect::Done(serde_json::to_value(resolved)?),
	})
}

/// Carry out a tool that works on the shared Task. `None` is for the [`Runtime`](crate::Runtime).
pub(crate) fn carry_out(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	tool: BuiltinTool,
	args: &Value,
	free_slots: u64,
	now: DateTime<Utc>,
) -> Result<Option<Effect>> {
	if tool == BuiltinTool::PeerWait {
		let outcome = state.peer_wait(auth, decode(args)?, now)?;
		return Ok(Some(match outcome {
			PeerWaitOutcome::Waiting(registration) => {
				Effect::Parting(Parting::PeerWait { registration })
			}
			resolved @ PeerWaitOutcome::Resolved(_) => {
				Effect::Done(serde_json::to_value(resolved)?)
			}
		}));
	}
	// A submission can pause the Task and end the lease, so count this step while it lasts.
	progressed(state, auth, now)?;
	let result = match tool {
		BuiltinTool::Retire => return Ok(Some(Effect::Parting(Parting::Retire))),
		BuiltinTool::HumanRequest => {
			let Question { question } = decode(args)?;
			let posted = state.post_run(auth, message(BoardEntryKind::Question, question), now)?;
			return Ok(Some(Effect::Parting(Parting::Question {
				id: posted.id,
				body: posted.body,
			})));
		}
		BuiltinTool::TaskWait => {
			let Event {
				duty_id,
				external_event_key,
			} = decode(args)?;
			return Ok(Some(Effect::Parting(Parting::Event {
				duty_id,
				external_event_key,
			})));
		}
		BuiltinTool::MemoryLookup => {
			let query: Lookup = decode(args)?;
			query.validate()?;
			return Ok(Some(Effect::Lookup(query)));
		}
		BuiltinTool::CandidateSubmit => {
			let value: Candidate = decode(args)?;
			let submitted = state.submit(
				auth,
				Submission {
					id: Uuid::new_v4().into(),
					goal_revision: value.goal_revision,
					answer_text: value.answer_text,
					artifact_versions: value.artifact_versions,
					replaces: value.replaces_candidate_id,
				},
				now,
			)?;
			let (id, status) = match submitted {
				Submitted::Pending(id) => (id, "pending_judgment"),
				Submitted::Queued(id) => (id, "queued"),
				Submitted::Same(id) => (id, "existing"),
			};
			json!({"candidate_id":id,"status":status})
		}
		BuiltinTool::ParticipantList => serde_json::to_value(state.participant_list(auth, now)?)?,
		BuiltinTool::MessageRead => decode::<Read>(args)?.execute(state, auth, now)?,
		BuiltinTool::MessagePost => {
			let post: Post = decode(args)?;
			let posted = state.post_run(
				auth,
				NewMessage {
					id: Uuid::new_v4().into(),
					recipient_run_ids: post.recipient_run_ids,
					priority: post.priority,
					reason: post.reason,
					task_seq: 0,
					reply_to: post.reply_to_id,
					board_kind: post.board_kind,
					body: post.body,
					artifact_refs: post.artifact_refs,
				},
				now,
			)?;
			serde_json::to_value(posted)?
		}
		BuiltinTool::GoalPropose if args.get("observation_topic").is_some() => state.observe(
			auth,
			&field::<String>(args, "observation_topic")?,
			&field::<String>(args, "case_key")?,
			&field::<String>(args, "proposed_text")?,
			now,
		)?,
		BuiltinTool::GoalPropose => {
			if args.get("independent_title").is_some() {
				let id = state.propose_task(
					auth,
					field(args, "independent_title")?,
					field(args, "proposed_text")?,
					field(args, "reason")?,
					now,
				)?;
				json!({"pending":id})
			} else {
				let proposed_text: String = field(args, "proposed_text")?;
				let reason: String = field(args, "reason")?;
				let body = format!("Goal revision proposal:\n{proposed_text}\n\nReason: {reason}");
				ask(state, auth, body, now)?
			}
		}
		BuiltinTool::ConnectionRequest => {
			let name: String = field(args, "name")?;
			let destinations: Vec<String> = field(args, "destinations")?;
			let operations: Vec<String> = field(args, "operations")?;
			let reason: String = field(args, "reason")?;
			let body = format!(
				"Connection request `{name}` for destinations {destinations:?} operations {operations:?}: {reason}"
			);
			ask(state, auth, body, now)?
		}
		BuiltinTool::DutyCreate => {
			let definition: DutyDefinition = field(args, "definition")?;
			let id = state.draft_duty(Principal::Run(auth), definition, now)?;
			json!(state.duties.duties.get(&id))
		}
		BuiltinTool::DutyUpdate => {
			let id: DutyId = field(args, "duty_id")?;
			let definition: DutyDefinition = field(args, "definition")?;
			let revised = state.revise_duty(auth, id, definition, now);
			json!(revised.map_err(|error| match error {
				// The Agent reads why: a Duty that is no draft any more stays as it is.
				Error::Domain(aidash_domain::Error::Conflict(words)) => Error::Invalid(words),
				other => other,
			})?)
		}
		BuiltinTool::AgentDiscover if args.get("case_key").is_some() => {
			state.related_work(auth, &field::<String>(args, "case_key")?, now)?
		}
		BuiltinTool::AgentDiscover if args.get("skill").is_some() => {
			state.participant(auth, now)?;
			let key: String = field(args, "skill")?;
			if key == "discover-work" {
				json!({"instructions":include_str!("discover-work.md")})
			} else if key == "list" {
				let skills:Vec<_>=state.registry.current_skills().into_iter().filter(|s|s.tenant_id==state.workspace.tenant_id).take(100).map(|s|json!({"key":format!("{}@{}",s.definition.id,s.definition.version),"name":s.definition.name,"description":s.definition.description})).collect();
				json!({"builtin":"discover-work","skills":skills})
			} else {
				let skill = state
					.registry
					.skills
					.get(&key)
					.filter(|s| s.enabled && s.tenant_id == state.workspace.tenant_id)
					.ok_or_else(|| Error::NotFound("Skill".into()))?;
				json!({"instructions":skill.definition.config["instructions"],"files":skill.definition.config["files"]})
			}
		}
		BuiltinTool::AgentDiscover => discover(state, state.task(auth.task_id)?),
		BuiltinTool::SpecialistCreate => {
			let Specialist {
				agent,
				name,
				instructions,
				engine,
				uses,
			} = decode(args)?;
			let engine = match engine {
				Some(engine) => engine,
				None => state.engine(state.task(auth.task_id)?.run(auth.run_id)?)?,
			};
			serde_json::to_value(state.create_specialist(
				auth,
				NewSpecialist {
					agent,
					name,
					instructions,
					engine,
					uses,
				},
				now,
			)?)?
		}
		BuiltinTool::HelpRequest => {
			let request: Help = decode(args)?;
			match state.request_help(auth, request.agent, &request.need, free_slots, now)? {
				Admission::Joined(run) => json!({"status":"joined","run_id":run.id}),
				Admission::Already(id) => json!({"status":"already_joined","run_id":id}),
				Admission::WaitsForSlot => json!({"status":"waiting_for_slot"}),
				Admission::Dropped => json!({"status":"dropped"}),
			}
		}
		BuiltinTool::WorkClaim => {
			let claim: Claim = decode(args)?;
			if let Some(key) = &claim.case_key {
				let cases = &state.task(auth.task_id)?.discovery.cases;
				if key.trim().is_empty()
					|| key.len() > 256
					|| key.chars().any(char::is_control)
					|| (cases.len() >= 32 && !cases.contains(key))
				{
					return Err(Error::Invalid("Invalid case key".into()));
				}
			}
			let resource = ClaimedResource {
				task_id: auth.task_id,
				resource_kind: claim.resource_kind,
				resource_key: claim.resource_key,
				input_version: claim.input_version,
			};
			let (id, acquired) = state.claim_work(auth, resource, now)?;
			match acquired {
				Acquisition::Granted(generation) | Acquisition::Held(generation) => {
					if let Some(key) = claim.case_key {
						let discovery = &mut state.task_mut(auth.task_id)?.discovery;
						let assigned = discovery.claim_cases.entry(id).or_insert(key);
						discovery.cases.insert(assigned.clone());
					}
					json!({"claim_id":id,"claim_generation":generation})
				}
				Acquisition::Waiting => json!({"claim_id":id,"status":"waiting"}),
			}
		}
		BuiltinTool::WorkClaimRelease => {
			state.release_claim(auth, decode(args)?, now)?;
			json!({"released":true})
		}
		// Test results and measured counters require a host observation.
		// Only immutable publications can be cited directly by an Agent.
		BuiltinTool::WorkClaimRenew if args.get("published").is_some() => {
			let renewal: Renewal = decode(args)?;
			serde_json::to_value(state.renew_claim(
				auth,
				renewal.hold,
				ClaimProgress::Published(renewal.published),
				now,
			)?)?
		}
		_ => return Ok(None),
	};
	Ok(Some(Effect::Done(result)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

/// Execute the `recovery_details` builtin tool for both internal models and external
/// ACP harnesses, combining the kept `RunEnvironment` / `RecoveryReport`, ACP
/// `WorkCheckpoints`, live Execution Pod row (`execution_pods`), and bounded
/// chronological OS package history from `run_package_events`.
pub(crate) async fn recovery_details(
	outside: &mut aidash_application::OutsideTx,
	repo: &impl aidash_application::ports::WorkspaceRepository,
	auth: RunAuthority,
	args: &Value,
	quota_bytes: u64,
) -> Result<crate::ToolOutcome> {
	let _: EmptyArgs = decode(args)?;
	let mut details = repo
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				let mut details = state.recovery_details_with_quota(auth, quota_bytes, now)?;
				let task = state.task(auth.task_id)?;
				let work = crate::acp::WorkCheckpoints::load(task, auth.run_id)?;
				if work.latest.is_some()
					|| work.fallback.is_some()
					|| work.failed_at.is_some()
					|| work.recovery_gap
				{
					let env = &mut details.environment;
					env.checkpoint = work.latest.as_ref().map(|latest| {
						aidash_domain::run_environment::CheckpointView {
							saved_at: latest.saved_at,
							bytes: latest.size,
							archive_bytes: latest.size,
							purpose: aidash_domain::CheckpointPurpose::Release,
						}
					});
					env.storage.used_bytes = work.retained_bytes();
					env.storage.quota_bytes = quota_bytes;
					if env.save.state == aidash_domain::run_environment::SaveState::Saved
						&& let Some(failed_at) = work.failed_at
					{
						env.save = aidash_domain::run_environment::SaveView {
							state: aidash_domain::run_environment::SaveState::Unsaved,
							since: Some(failed_at),
							reason: Some("storage".into()),
							unsaved_since: env.save.unsaved_since.or(Some(failed_at)),
						};
					}
					if env.recovery.status == aidash_domain::run_environment::RecoveryStatus::None
						&& work.recovery_gap
					{
						env.recovery = aidash_domain::run_environment::RecoveryView {
							status: if work.latest.is_some() {
								aidash_domain::run_environment::RecoveryStatus::Previous
							} else {
								aidash_domain::run_environment::RecoveryStatus::Lost
							},
							at: None,
							gap: true,
							rebuild_needed: false,
						};
					}
				}
				Ok(details)
			},
		)
		.await?;
	if let Some(pod) = repo.execution_pod(outside, auth).await? {
		details.environment.pod =
			aidash_domain::run_environment::PodEnvironmentView::from_run_pod(&pod);
		if details.environment.base_image.is_none() && !pod.image.is_empty() {
			details.environment.base_image =
				Some(aidash_domain::ImageIdentity::from_reference(&pod.image));
		}
	}
	let (history, omitted) = repo
		.package_history(
			outside,
			auth,
			aidash_application::coordination::MAX_RECOVERY_DETAILS_PACKAGES,
		)
		.await?;
	if !history.is_empty() || omitted > 0 {
		details.set_bounded_package_history(history, omitted);
	}
	Ok(crate::ToolOutcome::Returned(AgentResult::Done {
		data: serde_json::to_value(details)?,
	}))
}

/// What the Agent reads about a change that was refused and rolled back. Other errors stay errors.
pub(crate) fn refused(error: Error) -> Result<Value> {
	let not_decoded = |words| AgentResult::rejected(&ArgumentRefusal::NotDecoded { words });
	let result = match error {
		Error::ToolRefused(reason) => AgentResult::rejected(reason.as_ref()),
		Error::StaleCandidate {
			current,
			goal_revision,
		} => {
			let mut result = serde_json::to_value(AgentResult::rejected(&match current {
				Some(current) => CandidateRefusal::Stale { current },
				None => CandidateRefusal::NothingToReplace,
			}))?;
			result["current_candidate_id"] = json!(current);
			result["goal_revision"] = json!(goal_revision);
			return Ok(result);
		}
		Error::Domain(aidash_domain::Error::Invalid(words)) | Error::Invalid(words) => {
			not_decoded(words)
		}
		Error::ForbiddenBecause(reason) => AgentResult::rejected(&reason),
		Error::NotFound(_) => AgentResult::rejected(&aidash_domain::forbidden::not_found()),
		Error::Conflict(_) => {
			not_decoded("The requested version or state has changed. Read it again.".into())
		}
		other => return Err(other),
	};
	Ok(serde_json::to_value(result)?)
}

/// Commit the verdict that a judge's last words are. `false` if they are none.
pub(crate) fn judge(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	words: &str,
	now: DateTime<Utc>,
) -> Result<bool> {
	let Ok(verdict) = Verdict::parse(words) else {
		return Ok(false);
	};
	state.verdict(auth, verdict, now)?;
	Ok(true)
}

/// A participant is done. Its last words become a finding unless it has posted them itself.
pub(crate) fn depart(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	words: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let words = words.trim();
	let is_posted = state
		.task(auth.task_id)?
		.messages
		.iter()
		.any(|posted| posted.author == Author::Run(auth.run_id) && posted.body.trim() == words);
	if !words.is_empty() && !is_posted {
		state.post_run(auth, message(BoardEntryKind::Finding, words.into()), now)?;
	}
	state.leave(auth, Leave::Retire, now)
}
