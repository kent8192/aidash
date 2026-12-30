//! Scoped effects preserve authorization order, durable replay and the final lease check.
use super::{Admission, Command, Prepared, prepare};
pub use crate::ports::authorization::commands::effects::TaskModelSelection;
use crate::{
	Error, Result,
	ports::authorization::commands::effects::{
		Applied, Effect, RemoteCommandEffects, WriteContext,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	NewTask, TaskStatus,
	federation::Delegation,
	identity::commands::{
		self, Metadata, connections,
		effects::{AuditError, audit_event, child_eligible, field},
	},
	policy::Resource,
	registry::{EntityRef, Entry, Search},
};
use aidash_domain::{
	federation::execution::settlement::SettlementVersion,
	settlement::{SettlementOutcome, SettlementRecord, TerminalTargetState, TerminalTransition},
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Decode the Home's opt-in Task response before the worker spends a judgment.
/// An old Home may return a plain Task even after the Goal has been edited.
pub fn remote_judgment_target(
	mut value: Value,
) -> Result<(
	aidash_domain::Task,
	aidash_domain::goal::scope::GoalRevision,
)> {
	use aidash_domain::goal::scope::GoalRevision;
	let revision = value
		.as_object_mut()
		.and_then(|task| task.remove("goal_revision"));
	let task: aidash_domain::Task = serde_json::from_value(value)?;
	let revision = match revision {
		None if task.goal.is_none() => GoalRevision::INITIAL,
		None => {
			return Err(Error::Invalid(
				"The remote Home must support goal_revision before this Goal can be judged".into(),
			));
		}
		Some(value) => value
			.as_u64()
			.filter(|revision| *revision > 0)
			.map(GoalRevision::new)
			.ok_or_else(|| Error::Invalid("Invalid goal_revision from the remote Home".into()))?,
	};
	Ok((task, revision))
}

fn settlement_version(value: &Value) -> Result<SettlementVersion> {
	value
		.as_u64()
		.and_then(|version| SettlementVersion::try_from(version).ok())
		.ok_or_else(|| Error::Invalid("Unsupported completion settlement version".into()))
}

/// The settlement the executing Node froze, which its version has to carry and
/// no other may. The Home still compares it with the attempt it knows.
fn frozen_settlement(
	data: &Value,
	version: SettlementVersion,
	task: Uuid,
	run: Uuid,
) -> Result<Option<SettlementRecord>> {
	match (version, data.get("settlement")) {
		(SettlementVersion::HomeOnly, None) => return Ok(None),
		(SettlementVersion::HomeOnly, Some(_)) => {
			return Err(Error::Invalid(
				"This settlement version carries no settlement record".into(),
			));
		}
		(SettlementVersion::Frozen, _) => {}
	}
	let record: SettlementRecord = serde_json::from_value(data["settlement"].clone())
		.map_err(|_| Error::Invalid("Invalid v3 completion settlement record".into()))?;
	let SettlementOutcome::RunAttempt {
		task_id, run_id, ..
	} = record.outcome()
	else {
		return Err(Error::Invalid(
			"v3 completion settlement must be a RunAttempt".into(),
		));
	};
	if *task_id != task || *run_id != run {
		return Err(Error::Invalid(
			"v3 completion settlement target mismatch".into(),
		));
	}
	Ok(Some(record))
}
pub async fn execute(
	scope: &mut dyn RemoteCommandEffects,
	input: Command<'_>,
	agent: &Entry,
) -> Result<Value> {
	if matches!(
		input.operation,
		"human_request" | "connection_request" | "outbound_request"
	) {
		require_run(scope, &input, "human.request").await?;
	}
	let Prepared {
		task,
		owner,
		metadata,
		key,
		task_resource,
	} = match prepare(scope, input).await? {
		Admission::Replay(result) => return Ok(result),
		Admission::Ready(prepared) => *prepared,
	};
	let data = input.data;
	let context = || WriteContext {
		task: &task,
		owner: &owner,
		key: &key,
		admission: input.admission_id,
	};
	let result = match input.operation {
		"human_request" => {
			let run = scope.resource(
				"run",
				&format!("{}/runs/{}", scope.local_node(), input.admission_id),
				task_resource.attributes.clone(),
			);
			scope.require(&run, "human.request").await?;
			scope
				.apply(
					context(),
					Effect::HumanRequest {
						kind: field(data, "kind")?,
						prompt: field(data, "prompt")?,
					},
				)
				.await?
				.value
		}
		"connection_request" => {
			only_fields(data, &["run_id", "key", "prompt"])?;
			// The Home's person at the root of the chain is the one asked to connect.
			if scope.connection_owner().is_none() {
				return Err(Error::Invalid(
					"connection_request requires a person at the Run's chain root".into(),
				));
			}
			let run = scope.resource(
				"run",
				&format!("{}/runs/{}", scope.local_node(), input.admission_id),
				task_resource.attributes.clone(),
			);
			scope.require(&run, "human.request").await?;
			let prompt = field(data, "prompt")?;
			require_connection_prompt(prompt)?;
			scope
				.apply(
					context(),
					Effect::HumanRequest {
						kind: aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND,
						prompt,
					},
				)
				.await?
				.value
		}
		"outbound_request" => {
			only_fields(data, &["run_id", "key", "prompt"])?;
			// The Home's person at the root of the chain is the one who may allow the fetch.
			if scope.connection_owner().is_none() {
				return Err(Error::Invalid(
					"outbound_get requires a person at the Run's chain root".into(),
				));
			}
			let run = scope.resource(
				"run",
				&format!("{}/runs/{}", scope.local_node(), input.admission_id),
				task_resource.attributes.clone(),
			);
			scope.require(&run, "human.request").await?;
			let prompt = field(data, "prompt")?;
			aidash_domain::capabilities::approvals::check_outbound_prompt(prompt)?;
			scope
				.apply(
					context(),
					Effect::HumanRequest {
						kind: aidash_domain::capabilities::approvals::OUTBOUND_REQUEST_KIND,
						prompt,
					},
				)
				.await?
				.value
		}
		"outbound_read" => {
			only_fields(data, &["run_id", "id"])?;
			let request = scope
				.human_read(
					input.grant_id,
					input.admission_id,
					serde_json::from_value(data["id"].clone())?,
				)
				.await?;
			// Only the question this tool put to the person can be read through it: an
			// approval request whose prompt names an outbound GET, never another tool's.
			if request.kind != aidash_domain::capabilities::approvals::OUTBOUND_REQUEST_KIND
				|| aidash_domain::capabilities::approvals::check_outbound_prompt(&request.prompt)
					.is_err()
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			json!(request)
		}
		"thread_search" => {
			only_fields(data, &["run_id", "input"])?;
			let resource = scope.thread(task.thread_id).await?;
			scope.require(&resource, "thread.read").await?;
			// An image query names a File or a Thread Attachment selection of the
			// receiving Node's Run, which the Home cannot read.
			if data["input"]
				.get("image")
				.is_some_and(|image| !image.is_null())
			{
				return Err(Error::Invalid(
					"a Run executing for another Home searches this Thread by text only".into(),
				));
			}
			scope.thread_search(task.thread_id, &data["input"]).await?
		}
		"task_assign" => {
			only_fields(data, &["run_id", "key", "task_id", "policy", "reason"])?;
			let id: Uuid = serde_json::from_value(data["task_id"].clone())?;
			let child = scope.task(id).await?;
			// Only a child this grant created, as for a delegation. Who may be assigned is
			// decided by the Home's Generation policy for the delegation chain.
			if !child_eligible(&task, &child, &owner)
				|| !scope.created_by_grant(input.grant_id, child.id).await?
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			scope
				.apply(
					context(),
					Effect::Assign {
						child: child.id,
						policy: field(data, "policy")?,
						reason: field(data, "reason")?,
					},
				)
				.await?
				.value
		}
		"memory_start_l0" => {
			only_fields(data, &["run_id", "share_intended"])?;
			let share_intended = data
				.get("share_intended")
				.and_then(Value::as_bool)
				.unwrap_or(false);
			scope
				.memory_start_l0(input.grant_id, share_intended)
				.await?
		}
		"memory_hydrate_l0" => {
			only_fields(data, &["run_id", "documents"])?;
			let documents: Vec<aidash_domain::memory::l0::DeliveredDocument> =
				serde_json::from_value(data["documents"].clone())?;
			scope.memory_hydrate_l0(input.grant_id, &documents).await?
		}
		op if aidash_domain::tool::preinstalled::MEMORY_LOOKUP.contains(&op) => {
			only_fields(data, &["run_id", "input"])?;
			scope
				.memory_lookup(input.grant_id, op, data["input"].clone())
				.await?
		}
		"memory_amend" => {
			only_fields(data, &["run_id", "key", "edit"])?;
			let edit: aidash_domain::memory::edit::Amend =
				serde_json::from_value(data["edit"].clone())?;
			edit.validate()?;
			if edit.scope != aidash_domain::memory::edit::Target::Personal {
				return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
			}
			scope
				.memory_amend(
					input.grant_id,
					input.admission_id,
					field(data, "key")?,
					&edit,
				)
				.await?
		}
		"human_read" => json!(
			scope
				.human_read(
					input.grant_id,
					input.admission_id,
					serde_json::from_value(data["id"].clone())?
				)
				.await?
		),
		"task" => {
			let mut value = json!(task);
			if data["with_goal_revision"] == true {
				let (goal, revision) = scope.judgment_target(task.id).await?;
				if goal != task.goal {
					return Err(Error::Conflict("Goal changed during the Task read".into()));
				}
				value["goal_revision"] = json!(revision);
			}
			value
		}
		"snapshot" => scope.snapshot(task.thread_id).await?,
		"workspace_observation" => {
			let offset = serde_json::from_value(data["offset"].clone())?;
			let limit: usize = serde_json::from_value(data["limit"].clone())?;
			if !(1..=aidash_domain::context::observation::MAX_LIMIT).contains(&limit) {
				return Err(Error::Invalid("invalid thread observation limit".into()));
			}
			// A per-step view names its own Run to leave out (#942); older
			// callers send no key and get every event.
			let exclude_run: Option<Uuid> = match data.get("exclude_run") {
				None | Some(Value::Null) => None,
				Some(value) => Some(serde_json::from_value(value.clone())?),
			};
			scope
				.observation(task.thread_id, offset, limit, exclude_run)
				.await?
		}
		"thread_record" | "thread_record_chunk" => {
			let id: Uuid = serde_json::from_value(data["id"].clone())?;
			let kind = field(data, "kind")?;
			let record = scope.record(task.thread_id, kind, id).await?;
			if input.operation == "thread_record_chunk" {
				let offset = serde_json::from_value(data["offset"].clone())?;
				let max_chars: usize = serde_json::from_value(data["max_chars"].clone())?;
				if max_chars > 16000 {
					return Err(Error::Invalid(
						"thread chunk exceeds 16000 characters".into(),
					));
				}
				aidash_domain::context::observation::chunk_record(
					record,
					kind,
					&id.to_string(),
					offset,
					max_chars,
				)?
			} else {
				record
			}
		}
		// Whether a Task is one this grant created, so the receiver may let its
		// Run hand it on (#654). Reads nothing else about the Task.
		"created_task" => {
			let id: Uuid = serde_json::from_value(data["task_id"].clone())?;
			json!({"created": scope.created_by_grant(input.grant_id, id).await?})
		}
		"discover" => {
			let search: Search = match data.get("search") {
				None | Some(Value::Null) => Search::default(),
				Some(search) => serde_json::from_value(search.clone())?,
			};
			serde_json::to_value(scope.discover(task.thread_id, &search).await?)?
		}
		"thread_children" => {
			let parent: Uuid = serde_json::from_value(data["parent_id"].clone())?;
			if parent != task.id {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			scope.children(task.thread_id, parent).await?
		}
		"claim" => {
			scope.require(&task_resource, "task.execute").await?;
			if data["entry"] != json!(agent) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			scope
				.apply(
					context(),
					Effect::Claim {
						revision: serde_json::from_value(data["revision"].clone())?,
						agent,
					},
				)
				.await?
				.value
		}
		"transition" | "run_message_terminal_transition" => {
			scope.require(&task_resource, "task.execute").await?;
			let revision = serde_json::from_value(data["revision"].clone())?;
			let next: TaskStatus = serde_json::from_value(data["status"].clone())?;
			let reason = match data.get("reason") {
				None => None,
				Some(value)
					if input.operation == "run_message_terminal_transition"
						&& next == TaskStatus::Failed
						&& value == aidash_domain::capabilities::sessions::QUEUE_LIMIT =>
				{
					Some(aidash_domain::capabilities::sessions::QUEUE_LIMIT)
				}
				Some(value)
					if input.operation == "run_message_terminal_transition"
						&& next == TaskStatus::Failed
						&& value == aidash_domain::goal::TaskOutcome::CouldNot.as_str() =>
				{
					Some(aidash_domain::goal::TaskOutcome::CouldNot.as_str())
				}
				Some(_) => return Err(Error::Invalid("invalid remote failure reason".into())),
			};
			let through = if input.operation == "run_message_terminal_transition" {
				let seq: i64 = serde_json::from_value(data["through_seq"].clone())?;
				if seq < 0 {
					return Err(Error::Invalid("invalid terminal sequence".into()));
				}
				Some(seq)
			} else {
				None
			};
			let version = match data.get("settlement_version") {
				None => SettlementVersion::HomeOnly,
				Some(value) => settlement_version(value)?,
			};
			let settlement = frozen_settlement(data, version, task.id, input.admission_id)?;
			if let Some(record) = &settlement
				&& !matches!(
					TerminalTransition::from_settlement(record.clone())?.next_state(),
					TerminalTargetState::RunAndTask { task_status, .. } if task_status == next
				) {
				return Err(Error::Invalid(
					"The settlement does not end the Task that way".into(),
				));
			}
			scope
				.apply(
					context(),
					Effect::Transition {
						revision,
						next,
						through,
						reason,
						settlement: settlement.as_ref(),
					},
				)
				.await?
				.value
		}
		"child_goal" => {
			let id: Uuid = serde_json::from_value(data["child"].clone())?;
			let child = scope.task(id).await?;
			if child.parent_id != Some(task.id)
				|| child.thread_id != task.thread_id
				|| child.created_by != owner
				|| !scope.created_by_grant(input.grant_id, child.id).await?
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			let resource = scope.task_resource(&child).await?;
			scope.require(&resource, "task.delegate").await?;
			scope
				.apply(
					context(),
					Effect::ChildGoal {
						child: id,
						goal: field(data, "goal")?,
					},
				)
				.await?
				.value
		}
		"goal_verdict" => {
			scope.require(&task_resource, "task.complete").await?;
			let verdict: aidash_domain::goal::VerdictRecord =
				serde_json::from_value(data["verdict"].clone())?;
			if verdict.run_id != input.admission_id
				|| task.goal.as_deref() != Some(verdict.goal.as_str())
			{
				return Err(Error::Conflict(
					"Verdict belongs to another Goal or execution".into(),
				));
			}
			// A peer predating the revision field can only attest to an unedited Goal.
			let revision = data
				.get("goal_revision")
				.cloned()
				.map(serde_json::from_value)
				.transpose()?
				.unwrap_or(aidash_domain::goal::scope::GoalRevision::INITIAL);
			scope
				.apply(
					context(),
					Effect::GoalVerdict {
						verdict: &verdict,
						revision,
					},
				)
				.await?
				.value
		}
		"run_message_complete" => {
			let version = settlement_version(&data["settlement_version"])?;
			scope.require(&task_resource, "task.complete").await?;
			let completion: aidash_domain::deliverable::Completion =
				serde_json::from_value(data["completion"].clone())?;
			let through: i64 = serde_json::from_value(data["through_seq"].clone())?;
			if through < 0
				|| completion.message_id
					!= aidash_domain::deliverable::Completion::message_id(
						task.id,
						field(data, "key")?,
					) {
				return Err(Error::Invalid(
					"Invalid completion settlement identity".into(),
				));
			}
			let settlement = frozen_settlement(data, version, task.id, input.admission_id)?;
			let abandon = abandon_list(data)?;
			require_abandonment(scope, &task, &abandon).await?;
			let result = scope
				.apply(
					context(),
					Effect::Complete {
						completion: &completion,
						through,
						abandon: &abandon,
						settlement: settlement.as_ref(),
					},
				)
				.await?;
			track(scope, &result, input.grant_id, task.thread_id, "message").await?;
			result.value
		}
		"run_abandon_unassigned" => {
			let ids = abandon_list(data)?;
			if ids.is_empty() {
				return Err(Error::Invalid("no tasks to abandon".into()));
			}
			require_abandonment(scope, &task, &ids).await?;
			scope
				.apply(context(), Effect::AbandonUnassigned { ids: &ids })
				.await?
				.value
		}
		"create_task" => {
			let resource = scope.thread(task.thread_id).await?;
			scope.require(&resource, "task.create").await?;
			let new: NewTask = serde_json::from_value(data["task"].clone())?;
			if new.parent_id != Some(task.id) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			for id in &new.dependencies {
				let dependency = scope.task(*id).await?;
				if dependency.thread_id != task.thread_id {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
			}
			let result = scope
				.apply(context(), Effect::CreateTask { task: &new })
				.await?;
			track(scope, &result, input.grant_id, task.thread_id, "task").await?;
			result.value
		}
		"delegate" => {
			let id: Uuid = serde_json::from_value(data["task_id"].clone())?;
			let child = scope.task(id).await?;
			if !child_eligible(&task, &child, &owner) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			let created = scope.created_by_grant(input.grant_id, child.id).await?;
			// Another Node is reached through [`onward`] and a Remote Grant of the
			// Home's own, never inside this lease.
			if !created || field(data, "node_id")? != scope.local_node() {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			let agent: EntityRef = serde_json::from_value(data["agent"].clone())?;
			scope
				.apply(
					context(),
					Effect::Delegate {
						task_model: delegated_model(data)?,
						child: child.id,
						agent: &agent,
					},
				)
				.await?
				.value
		}
		"message" | "run_message_output" => {
			let resource = scope.thread(task.thread_id).await?;
			scope.require(&resource, "message.create").await?;
			let content = field(data, "content")?;
			let through = if input.operation == "run_message_output" {
				Some(serde_json::from_value(data["included_input_seq"].clone())?)
			} else {
				None
			};
			let result = scope
				.apply(context(), Effect::Message { content, through })
				.await?;
			track(scope, &result, input.grant_id, task.thread_id, "message").await?;
			json!({"sent":true})
		}
		"run_message_delivery_capability" => {
			json!({"protocol":2,"settlement_version":SettlementVersion::Frozen})
		}
		"run_message_reserve" | "run_message_commit" | "run_message_delivery" => {
			let run = scope.resource(
				"run",
				&input.admission_id.to_string(),
				task_resource.attributes.clone(),
			);
			scope.require(&run, "run.message").await?;
			let resource = scope.thread(task.thread_id).await?;
			scope.require(&resource, "message.create").await?;
			let key = field(data, "key")?;
			commands::require_input_key(key, input.admission_id)?;
			let content = field(data, "content")?;
			aidash_domain::nonempty(content, "run message")?;
			let effect = match input.operation {
				"run_message_reserve" => Effect::ReserveInput {
					node: input.node,
					key,
					content,
				},
				"run_message_commit" => Effect::CommitInput {
					key,
					content,
					seq: serde_json::from_value(data["input_seq"].clone())?,
				},
				_ => Effect::DeliverInput {
					node: input.node,
					key,
					content,
				},
			};
			scope.apply(context(), effect).await?.value
		}
		"run_message_release" | "run_message_ack" => {
			let keys: Vec<String> = serde_json::from_value(data["keys"].clone())?;
			if keys.len() > 1024 {
				return Err(Error::Invalid("too many input keys".into()));
			}
			for key in &keys {
				commands::require_input_key(key, input.admission_id)?;
			}
			if input.operation == "run_message_release" {
				scope
					.apply(
						context(),
						Effect::ReleaseInputs {
							node: input.node,
							keys: &keys,
						},
					)
					.await?;
			}
			json!({"acknowledged":true})
		}
		"event" => {
			let (kind, detail) =
				audit_event(data, input.admission_id).map_err(|error| match error {
					AuditError::Unbound => Error::ForbiddenBecause(ForbiddenReason::WrongScope),
					AuditError::Invalid(error) => error.into(),
				})?;
			scope.apply(context(), Effect::Event {kind, data:json!({"task_id":task.id,"grant_id":input.grant_id,"remote_run_id":input.admission_id,"detail":detail})}).await?;
			json!({"recorded":true})
		}
		"run_message_history" => {
			let offset: usize = serde_json::from_value(data["offset"].clone())?;
			let rows = scope
				.history(task.thread_id, task.id, input.node, offset)
				.await?;
			let mut visible = Vec::new();
			for message in rows {
				visible.push(scope.record(task.thread_id, "message", message.id).await?);
			}
			json!(visible)
		}
		_ => return Err(Error::Invalid("unsupported scoped home operation".into())),
	};
	record(scope, &input, task.id, &metadata, result).await
}

/// Save what a repeat of the command answers, then check that its grant still
/// lives before the answer leaves.
async fn record(
	scope: &mut dyn RemoteCommandEffects,
	input: &Command<'_>,
	task: Uuid,
	metadata: &Metadata,
	result: Value,
) -> Result<Value> {
	if metadata.mutation
		&& !(input.operation == connections::CALL && connections::retryable(&result))
	{
		scope
			.persist_replay(
				input.grant_id,
				task,
				&metadata.request_key,
				&metadata.digest,
				&result,
			)
			.await?;
	}
	if !scope.live(input.grant_id).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	Ok(result)
}

/// The grant's Run may do `action` now.
async fn require_run(
	scope: &mut dyn RemoteCommandEffects,
	input: &Command<'_>,
	action: &str,
) -> Result<()> {
	let bound = scope
		.binding(input.grant_id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if bound.admission_id != input.admission_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let task = scope.task(bound.task_id).await?;
	let attributes = scope.task_resource(&task).await?.attributes;
	let resource = scope.resource(
		"run",
		&format!("{}/runs/{}", scope.local_node(), input.admission_id),
		attributes,
	);
	scope.require(&resource, action).await
}

/// A call to a person's own connection, which the Home makes for the Run. It
/// leaves the process, so it runs between [`connection`] and
/// [`settle_connection`], once the lease of the first has ended (ADR 0234).
pub struct ConnectionWork {
	pub owner: crate::oauth_connections::Owner,
	pub call: connections::ConnectionCall,
	pub list: bool,
}

/// What [`connection`] decided under the command's lease.
pub enum ConnectionStep {
	Answer(Value),
	Call(Box<ConnectionWork>),
}

pub fn is_connection(operation: &str) -> bool {
	matches!(operation, connections::CALL | connections::LIST)
}

/// Check a connection command as [`execute`] checks the others.
pub async fn connection(
	scope: &mut dyn RemoteCommandEffects,
	input: Command<'_>,
) -> Result<ConnectionStep> {
	if !is_connection(input.operation) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	require_run(scope, &input, "tool.invoke").await?;
	let list = input.operation == connections::LIST;
	let call: connections::ConnectionCall = serde_json::from_value(input.data.clone())?;
	call.validate(list)?;
	scope.connection_target(&call, list).await?;
	let Some(owner) = scope.connection_owner() else {
		let result = scope.connection_unowned(&call, list).await?;
		if !scope.live(input.grant_id).await? {
			return Err(Error::ForbiddenBecause(
				ForbiddenReason::CrossNodeGrantRevoked,
			));
		}
		return Ok(ConnectionStep::Answer(result));
	};
	Ok(match prepare(scope, input).await? {
		Admission::Replay(result) => ConnectionStep::Answer(result),
		Admission::Ready(_) => ConnectionStep::Call(Box::new(ConnectionWork { owner, call, list })),
	})
}

/// Re-check the exact grant, Run, target policy, and owner for a connection call
/// without recording a replay or leaving a transaction open across external I/O.
pub async fn recheck_connection(
	scope: &mut dyn RemoteCommandEffects,
	input: Command<'_>,
	expected_owner: &crate::oauth_connections::Owner,
) -> Result<()> {
	if !is_connection(input.operation) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	require_run(scope, &input, "tool.invoke").await?;
	let list = input.operation == connections::LIST;
	let call: connections::ConnectionCall = serde_json::from_value(input.data.clone())?;
	call.validate(list)?;
	scope.connection_target(&call, list).await?;
	if scope.connection_owner().as_ref() != Some(expected_owner) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	if !scope.live(input.grant_id).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	Ok(())
}

/// Record the outcome of a [`ConnectionWork`] under a new lease. The command is
/// admitted again: its grant can have ended and its Task can have been taken
/// over during the call.
pub async fn settle_connection(
	scope: &mut dyn RemoteCommandEffects,
	input: Command<'_>,
	result: Value,
) -> Result<Value> {
	if !is_connection(input.operation) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	require_run(scope, &input, "tool.invoke").await?;
	let list = input.operation == connections::LIST;
	let call: connections::ConnectionCall = serde_json::from_value(input.data.clone())?;
	call.validate(list)?;
	scope.connection_target(&call, list).await?;
	if !scope.live(input.grant_id).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	match prepare(scope, input).await? {
		Admission::Replay(saved) => Ok(saved),
		Admission::Ready(prepared) => {
			record(scope, &input, prepared.task.id, &prepared.metadata, result).await
		}
	}
}
/// A scoped `delegate` that names a Node other than the Home's own (#654,
/// ADR 0109). The Home hands the child on through a Remote Grant of its own,
/// which it prepares and activates only after the command's lease ends: both
/// talk to the target Node, and the Home releases its locks before peer calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Onward {
	pub task_model: Option<TaskModelSelection>,
	pub child: Uuid,
	pub node: String,
	pub agent: EntityRef,
	/// Where the answer is saved once the child is handed on.
	pub replay: OnwardReplay,
}

/// The replay row of an onward `delegate`, as `execute` saves one for a local
/// delegation: under the asking grant, the command's key and the digest of its
/// input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnwardReplay {
	pub request_key: String,
	pub digest: String,
}

/// What [`onward`] decided under the command's lease.
#[derive(Debug, Clone, PartialEq)]
pub enum OnwardStep {
	/// The same command already handed the child on: its saved answer.
	Replay(Value),
	/// Hand the child on with [`hand_on`] once the lease has ended.
	HandOn(Onward),
}

/// Whether a scoped command hands a child Task to another Node.
pub fn is_onward(local_node: &str, operation: &str, data: &Value) -> bool {
	operation == "delegate"
		&& data
			.get("node_id")
			.and_then(Value::as_str)
			.is_some_and(|node| node != local_node)
}

/// Checks an onward `delegate` under the command's lease as strictly as one
/// for the Home's own Node: a live binding, no conflicting replay, a child of
/// the Run's Task that this grant created and the caller may hand on. It
/// prepares nothing; the caller hands the child on after the lease ends, and
/// the grant it prepares re-checks the whole chain by the Home's policy.
///
/// A command the Home already handed on answers what it answered then. A
/// harness re-executes a replay-safe call under its key after losing its
/// lease, and by then the target may have claimed the child, which a fresh
/// check would refuse for a hand-on that happened.
/// The Task Model a forwarded `task_delegate` supplies for `child`, keeping
/// explicit selection separate from an inherited fallback so precedence
/// (explicit > locked child's selection > inherited) is resolved under the
/// child's lock or across the onward lease boundary.
fn delegated_model(data: &Value) -> Result<Option<TaskModelSelection>> {
	let explicit: Option<aidash_domain::TaskModel> =
		serde_json::from_value(data["task_model"].clone())?;
	if let Some(model) = explicit {
		return Ok(Some(TaskModelSelection::Explicit(model)));
	}
	let inherited: Option<aidash_domain::TaskModel> =
		serde_json::from_value(data["inherited_task_model"].clone())?;
	Ok(inherited.map(TaskModelSelection::Inherited))
}

pub async fn onward(
	scope: &mut dyn RemoteCommandEffects,
	input: Command<'_>,
) -> Result<OnwardStep> {
	let data = input.data;
	let grant = input.grant_id;
	if !is_onward(scope.local_node(), input.operation, data) {
		return Err(Error::Invalid(
			"only a delegation to another Node is handed on".into(),
		));
	}
	let node = field(data, "node_id")?.to_owned();
	aidash_domain::nodes::NodeAddress::parse(&node)?;
	let Prepared {
		task,
		owner,
		metadata,
		..
	} = match prepare(scope, input).await? {
		// `prepare` refused a different input under the same key.
		Admission::Replay(result) => return Ok(OnwardStep::Replay(result)),
		Admission::Ready(prepared) => *prepared,
	};
	let id: Uuid = serde_json::from_value(data["task_id"].clone())?;
	let child = scope.task(id).await?;
	if !child_eligible(&task, &child, &owner) || !scope.created_by_grant(grant, child.id).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let agent: EntityRef = serde_json::from_value(data["agent"].clone())?;
	if !scope.live(grant).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	Ok(OnwardStep::HandOn(Onward {
		task_model: delegated_model(data)?,
		child: child.id,
		node,
		agent,
		replay: OnwardReplay {
			request_key: metadata.request_key,
			digest: metadata.digest,
		},
	}))
}

/// Work that borrows one [`HandOnScope`] and leaves the transaction with its scope.
pub type HandOnScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn HandOnScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// The Home's side of [`hand_on`]. Every step takes its own short transaction,
/// because handing on talks to the target Node.
pub trait HandOnRepository: Send + Sync {
	/// Runs `work` inside a transaction of the Home as the chain's root person,
	/// deciding for every subject of `chain`.
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		chain: &'o [String],
		work: HandOnScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// Prepares, or reuses, and activates this Home's Remote Grant of the child
	/// for exactly `chain`.
	fn delegate<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		chain: Vec<String>,
		onward: &'o Onward,
	) -> futures_util::future::BoxFuture<'o, Result<Delegation>>;
	/// Saves `result` as the answer to a repeat of the asking grant's command.
	fn save_replay<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		grant: Uuid,
		replay: &'o OnwardReplay,
		result: &'o Value,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}

/// One transaction of [`HandOnRepository::with_scope`].
#[async_trait::async_trait]
pub trait HandOnScope: Send {
	/// Whether `grant` still lives by the Home's one liveness rule.
	async fn live(&mut self, grant: Uuid) -> Result<bool>;
	async fn task_read(&mut self, id: Uuid) -> Result<aidash_domain::Task>;
	async fn task_resource(&mut self, task: &aidash_domain::Task) -> Result<Resource>;
	fn node_resource(&self, node: &str) -> Resource;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
}

/// Hands the child that [`onward`] checked on to its Node through a Remote
/// Grant of this Home (#654, ADR 0109), under the asking grant's whole chain,
/// never as its root person alone. The asking grant must still live: it may
/// have been revoked since the command's lease ended. Every subject of the
/// chain, the asking receiver's executor included, must be allowed
/// `task.delegate` on the child and `federation.execute` on the target Node;
/// the grant it prepares carries that chain, and the target decides by its own
/// consent. The answer is saved for a repeat of the command.
pub async fn hand_on<R: HandOnRepository>(
	repository: &R,
	outside: &mut crate::OutsideTx,
	root: &str,
	grant: Uuid,
	chain: Vec<String>,
	onward: Onward,
) -> Result<Value> {
	if chain.len() < 2 || chain.first().map(String::as_str) != Some(root) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let child_id = onward.child;
	let node_name = onward.node.clone();
	repository
		.with_scope(
			outside,
			&chain,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					if !scope.live(grant).await? {
						return Err(Error::ForbiddenBecause(
							ForbiddenReason::CrossNodeGrantRevoked,
						));
					}
					let child = scope.task_read(child_id).await?;
					let resource = scope.task_resource(&child).await?;
					scope.require(&resource, "task.delegate").await?;
					let node = scope.node_resource(&node_name);
					scope.require(&node, "federation.execute").await
				})
			}),
		)
		.await?;
	let delegation = repository.delegate(outside, chain, &onward).await?;
	let result = serde_json::to_value(delegation)?;
	// The child is handed on whether or not the answer is saved, so a failed
	// save does not turn it into a refusal. Only a repeat of this command after
	// the target claimed the child would then be refused, as before replays.
	if let Err(error) = repository
		.save_replay(outside, grant, &onward.replay, &result)
		.await
	{
		tracing::warn!(%error, grant = %grant, child = %onward.child, "onward delegation replay not saved");
	}
	Ok(result)
}
async fn track(
	scope: &mut dyn RemoteCommandEffects,
	result: &Applied,
	grant: Uuid,
	thread: Uuid,
	kind: &str,
) -> Result<()> {
	let id = result.output_id.ok_or_else(|| {
		Error::upstream(
			crate::upstream::Service::Federation,
			"record remote output",
			"remote output identifier missing",
		)
	})?;
	scope.record_output(grant, thread, kind, id).await
}
#[cfg(test)]
mod tests;

/// The Tasks a completion or an abandonment names; absent means none.
fn abandon_list(data: &Value) -> Result<Vec<Uuid>> {
	Ok(match data.get("abandon") {
		None | Some(Value::Null) => Vec::new(),
		Some(value) => serde_json::from_value(value.clone())?,
	})
}

/// A Home-forwarded call carries exactly the fields its tool defines, so nothing in the
/// request can steer where the Home reads or writes.
fn only_fields(data: &Value, allowed: &[&str]) -> Result<()> {
	let Some(object) = data.as_object() else {
		return Err(Error::Invalid("request data must be an object".into()));
	};
	if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
		return Err(Error::Invalid(format!("unknown request field: {unknown}")));
	}
	Ok(())
}

/// The prompt the `connection_request` tool composes, checked again on the Home.
fn require_connection_prompt(prompt: &str) -> Result<()> {
	let value: Value = serde_json::from_str(prompt)
		.map_err(|_| Error::Invalid("invalid connection request".into()))?;
	if value["tool"] != "connection_request" {
		return Err(Error::Invalid("invalid connection request".into()));
	}
	let resource = value["resource"]
		.as_str()
		.ok_or_else(|| Error::Invalid("invalid connection request".into()))?;
	if aidash_domain::oauth_connections::canonical_resource(resource)? != resource {
		return Err(Error::Invalid("invalid connection request".into()));
	}
	let scopes: Vec<String> =
		serde_json::from_value(value.get("scopes").cloned().unwrap_or_else(|| json!([])))?;
	aidash_domain::oauth_connections::admissible_scopes(&scopes, None, None, None)?;
	Ok(())
}

/// Abandoning needs `task.abandon` on each Task for the caller's chain, and a
/// child of the Run's own Task in its Thread. Who created it is not asked
/// here: an earlier Run of the same parent, under another grant, may have, and
/// the Home re-checks that and everything else inside the row lock.
async fn require_abandonment(
	scope: &mut dyn RemoteCommandEffects,
	parent: &aidash_domain::Task,
	ids: &[Uuid],
) -> Result<()> {
	for id in ids {
		let child = scope.task(*id).await?;
		if child.thread_id != parent.thread_id || child.parent_id != Some(parent.id) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let resource = scope.task_resource(&child).await?;
		scope.require(&resource, "task.abandon").await?;
	}
	Ok(())
}
