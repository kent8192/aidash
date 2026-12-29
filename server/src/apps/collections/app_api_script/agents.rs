//! `runAgent` and `startAgent` (#1657 d18-d22). The Agent works on a child Task
//! of the caller's Task. It is no Participant of the Card.
use super::{
	UNDECLARED, audited, keyed_id, node_of, record_child_read, refuse_inline, request_key,
};
use crate::apps::collections::repository::request_keys;
use crate::apps::collections::service::open_app_access;
use crate::apps::execution::capabilities::services::endpoints::run_of_task;
use crate::apps::execution::generation::models::GenerationRequest;
use crate::apps::execution::repositories::tools::script::{
	completion::{AGENT_COMPLETED, answer},
	settlement::stop_tasks,
};
use crate::apps::registry::repositories::script_tools::{self, AgentCall, hold_running};
use crate::apps::registry::services::script_calls::{
	act_under_run_credential, is_subnode_thread, run_metadata, thread_scratch_space,
};
use crate::apps::tenant_apps::agents::agent_of_place;
use crate::apps::workspaces::models::Task as TaskRecord;
use crate::authorization::{
	access::Access, catalog, execution::delegate_in, identity::SubjectIdentity,
};
use crate::database::native;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::generation::assignment::{
	AssignmentOptions, ScriptCaller, assign_in_drafted_with_options,
};
use aidash_application::tenancy::TenancyScope;
use aidash_application::threads::mutations;
use aidash_domain::app_api::AppCallerScope;
use aidash_domain::duties::events::normalize_event_key;
use aidash_domain::generation::{policy::Draft, requests::Assignment};
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::{EntityRef, rules::digest};
use aidash_domain::{Message, Task, TaskStatus};
use async_graphql::{ID, InputObject, Json, SimpleObject};
use chrono::Utc;
use reinhardt::db::orm::{DatabaseField as _, Model as _};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const ONE_TARGET: &str = "specify exactly one of 'agent', 'place' or 'policy_id'";
const POLL: Duration = Duration::from_millis(250);
/// How often stopping is tried again while a worker holds the Agent's Run.
const STOP_ATTEMPTS: u32 = 20;

/// GraphQL input for `runAgent` / `startAgent`.
#[derive(Debug, Clone, InputObject)]
pub struct ScriptAgentCallInput {
	pub node: String,
	/// Registry Agent `<id>` or `<id>@<version>`. An ID alone means the newest
	/// version the Node approves.
	pub agent: Option<String>,
	/// The place in the calling app that asks, as its manifest names it. Its
	/// Agent is the one the app names or its approver chose (#1658 d46).
	pub place: Option<String>,
	/// Generation Policy id when requesting a Generated Agent (#1657 d19).
	pub policy_id: Option<String>,
	/// Why a Generated Agent is needed.
	pub reason: Option<String>,
	/// Instructions, model and tools of the Generated Agent.
	pub draft: Option<Json<Value>>,
	pub title: String,
	pub prompt: String,
	/// Optional JSON Schema that the child Agent's final answer must satisfy (#1657 d21).
	pub output_schema: Option<Json<Value>>,
	/// Key `agent.completed` carries. Only for `startAgent`, which needs it.
	pub event_key: Option<String>,
	/// The Thread to work in when the caller has no Run of its own. Without one,
	/// a new Thread opens for the viewer.
	pub thread_id: Option<ID>,
	pub idempotency_key: Option<String>,
}

/// GraphQL projection for `startAgent` / `runAgent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct ScriptAgentResultObject {
	pub task_id: ID,
	/// Empty while a Generated Agent is still being made.
	pub run_id: Option<ID>,
	pub status: String,
	pub event_topic: Option<String>,
	pub event_key: Option<String>,
	pub output: Option<Json<Value>>,
	pub output_text: Option<String>,
	pub topology_participant_added: bool,
}

pub(super) fn require_declared(scope: &AppCallerScope, target: &str) -> Result<()> {
	refuse_inline(scope, "run an Agent")?;
	if scope
		.declared_effects
		.as_ref()
		.is_some_and(|effects| !effects.allows_agent(target))
	{
		return Err(UNDECLARED);
	}
	Ok(())
}

/// Whom the caller asks for.
enum Target {
	Registry(EntityRef),
	Generated {
		policy: String,
		reason: String,
		draft: Option<Draft>,
		/// Names the policy and draft, so the same draft finds its Agent again.
		digest: Option<String>,
	},
}

fn target(scope: &AppCallerScope, input: &ScriptAgentCallInput) -> Result<Target> {
	match (&input.agent, &input.policy_id) {
		(Some(agent), None) => {
			require_declared(scope, agent)?;
			if input.draft.is_some() || input.reason.is_some() {
				return Err(Error::Invalid(
					"'draft' and 'reason' need 'policy_id'".into(),
				));
			}
			EntityRef::parse_short(agent)
				.map(Target::Registry)
				.ok_or_else(|| Error::Invalid("agent must be '<id>' or '<id>@<version>'".into()))
		}
		(None, Some(policy)) => {
			require_declared(scope, policy)?;
			let draft: Option<Draft> = input
				.draft
				.as_ref()
				.map(|Json(draft)| serde_json::from_value(draft.clone()))
				.transpose()
				.map_err(|error| Error::Invalid(format!("invalid generation draft: {error}")))?;
			Ok(Target::Generated {
				digest: draft.as_ref().map(|draft| digest(&json!([policy, draft]))),
				policy: policy.clone(),
				reason: input
					.reason
					.clone()
					.filter(|reason| !reason.trim().is_empty())
					.unwrap_or_else(|| "Script tool Generated Agent request".into()),
				draft,
			})
		}
		_ => Err(Error::Invalid(ONE_TARGET.into())),
	}
}

/// All that the caller asked for. The Agent is bound as the caller named it: a
/// repeat gets the version that was the newest for the first request.
fn request(input: &ScriptAgentCallInput, event_key: Option<&str>) -> Value {
	json!({
		"agent": input.agent,
		"policy": input.policy_id,
		"reason": input.reason,
		"draft": input.draft.as_ref().map(|Json(draft)| draft),
		"title": input.title,
		"prompt": input.prompt,
		"output_schema": input.output_schema.as_ref().map(|Json(schema)| schema),
		"thread": input.thread_id.as_ref().map(|id| id.as_str()),
		"event_key": event_key,
	})
}

/// The Agent's Task. It shows the schema its answer is checked against, because
/// the Agent reads nothing else about this call.
fn description(prompt: &str, output_schema: Option<&Value>) -> String {
	match output_schema {
		Some(schema) => {
			format!("{prompt}\n\nAnswer with JSON only. It must match this JSON Schema:\n{schema}")
		}
		None => prompt.to_owned(),
	}
}

/// The Thread the Agent works in and the parent Task ID inside it: the caller's
/// own when its Run is in a plain Thread, or a fresh Thread when the caller's
/// Run is inside a Subnode (whose admission admits only Topology members). A
/// screen has no Run, so without a named Thread one opens in `node` for the
/// viewer (#1658 decision 22); the same idempotency key finds it again.
async fn thread_of(
	f: &Federation,
	access: &mut Access,
	scope: &AppCallerScope,
	input: &ScriptAgentCallInput,
	node: &NodeName,
	once_id: Option<Uuid>,
) -> Result<(Uuid, Option<Uuid>)> {
	let asked = input
		.thread_id
		.as_ref()
		.map(|raw| Uuid::parse_str(raw.as_str()))
		.transpose()
		.map_err(|_| Error::Invalid("invalid thread_id UUID".into()))?;
	let Some(run) = scope.run_id else {
		if let Some(asked) = asked {
			return Ok((asked, scope.run_task_id));
		}
		let tenant = access.identity.tenant.clone();
		let subject = access.identity.subject.clone();
		let id = match input.idempotency_key.as_deref() {
			Some(key) => {
				let id = keyed_id(
					"agent-thread",
					scope,
					(&tenant, &subject),
					&[node.as_str(), key],
				);
				match access.thread(id).await {
					Ok(_) => return Ok((id, None)),
					Err(Error::NotFound(_)) => id,
					Err(error) => return Err(error),
				}
			}
			None => Uuid::new_v4(),
		};
		mutations::create(
			&mut crate::bootstrap::thread_mutations(access, &f.store),
			id,
			&input.title,
			Some(node),
		)
		.await?;
		return Ok((id, None));
	};
	let own = run_metadata(access, run)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?
		.thread_id;
	if asked.is_some_and(|asked| asked != own) {
		return Err(Error::Invalid(
			"a script's Agent works in the script's own Thread".into(),
		));
	}
	let tenant = access.identity.tenant.clone();
	if !is_subnode_thread(&mut **access.tx, &tenant, own).await? {
		return Ok((own, scope.run_task_id));
	}
	let id = match once_id {
		Some(id) => match access.thread(id).await {
			Ok(_) => return Ok((id, None)),
			Err(Error::NotFound(_)) => id,
			Err(error) => return Err(error),
		},
		None => Uuid::new_v4(),
	};
	let scratch = thread_scratch_space(&mut **access.tx, &tenant, own).await?;
	let mut threads = crate::bootstrap::thread_mutations(access, &f.store);
	threads.scratch_policy = Some(&f.config.scratch_policy);
	threads.requested_scratch = scratch;
	mutations::create(&mut threads, id, &input.title, Some(node)).await?;
	Ok((id, None))
}

async fn dispatch(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	mut input: ScriptAgentCallInput,
	event_key: Option<String>,
) -> Result<AgentCall> {
	if let Some(place) = input.place.take() {
		if input.agent.is_some() || input.policy_id.is_some() {
			return Err(Error::Invalid(ONE_TARGET.into()));
		}
		input.agent = Some(agent_of_place(outside, &f.store, identity, scope, &place).await?);
	}
	let input = &input;
	if let Some(asked) = input.agent.as_ref().or(input.policy_id.as_ref()) {
		let declared = require_declared(scope, asked);
		audited(
			outside,
			f,
			identity,
			scope,
			("agent", &input.node),
			declared,
		)
		.await?;
	}
	let target = target(scope, input)?;
	let node = node_of(scope, &input.node)?;
	let output_schema = input
		.output_schema
		.as_ref()
		.map(|Json(schema)| schema.clone());
	if let Some(schema) = &output_schema {
		jsonschema::validator_for(schema)
			.map_err(|error| Error::Invalid(format!("invalid output_schema: {error}")))?;
	}
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let call = create(
		f,
		&mut access,
		scope,
		input,
		(&node, target, output_schema, event_key),
	)
	.await;
	let call = access.finish(call).await?;
	f.notify.notify_waiters();
	Ok(call)
}

async fn create(
	f: &Federation,
	access: &mut Access,
	scope: &AppCallerScope,
	input: &ScriptAgentCallInput,
	(node, target, output_schema, event_key): (&NodeName, Target, Option<Value>, Option<String>),
) -> Result<AgentCall> {
	act_under_run_credential(access, scope).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let resource = access.node_resource(node).await?;
	access.require(&resource, NODE_USE).await?;
	access.set_node(node.clone());
	// Whatever ends the caller waits for this transaction, then stops the Agent.
	if let Some(invocation) = scope.invocation_id {
		hold_running(&mut **access.tx, &tenant, invocation).await?;
	}
	let asked = request(input, event_key.as_deref());
	let request_digest = digest(&asked);
	let once = input
		.idempotency_key
		.as_deref()
		.map(|key| {
			request_key(
				"agent",
				scope,
				&access.identity,
				&[node.as_str()],
				key,
				&asked,
			)
		})
		.transpose()?;
	// The key is the caller's, whichever Thread it names, so it is taken before
	// a Task is made in one. A repeat finds that Task and its call below.
	if let Some(once) = &once {
		request_keys::claim(&mut **access.tx, &tenant, node.as_str(), once).await?;
	}
	let once_id = once.as_ref().map(|once| once.id);
	let key = once.map(|once| once.id.to_string());
	let (thread, parent_id) = thread_of(f, access, scope, input, node, once_id).await?;
	let task = mutations::create_task(
		&mut crate::bootstrap::thread_mutations(access, &f.store),
		thread,
		&aidash_domain::NewTask {
			task_model: None,
			title: input.title.clone(),
			description: description(&input.prompt, output_schema.as_ref()),
			goal: Some(input.prompt.clone()),
			requirements: json!({}),
			dependencies: vec![],
			parent_id,
		},
		key.as_deref(),
	)
	.await?;
	if access.thread_node(thread).await? != *node {
		return Err(Error::Invalid("the Thread belongs to another Node".into()));
	}
	let draft_digest = match &target {
		Target::Generated { digest, .. } => digest.clone(),
		Target::Registry(_) => None,
	};
	if let Some(known) = script_tools::agent_call(&mut **access.tx, &tenant, task.id).await? {
		if known.request_digest != request_digest {
			return Err(Error::Conflict(
				"this idempotency_key was used for another Agent request".into(),
			));
		}
		return Ok(known);
	}
	let above = script_tools::agents_above(&mut **access.tx, &tenant, scope.run_task_id).await?;
	let run_id = match target {
		Target::Registry(named) => {
			let agent =
				EntityRef::from(&catalog::resolve(access, &named, "agent", "agent.execute").await?);
			if above.iter().any(|(working, _)| *working == agent) {
				return Err(Error::Invalid(format!(
					"{}@{} already works above this call, so running it again is a cycle",
					agent.id, agent.version
				)));
			}
			// A person starts the Tenant Configurator, never a script for them.
			if agent.id == aidash_application::registry::system::configurator::ID {
				return Err(Error::Invalid(
					"tenant_configurator_administrator_required".into(),
				));
			}
			delegate_in(f, access, task.id, &agent).await?;
			Some(run_of_task(access, task.id).await?.id)
		}
		Target::Generated {
			policy,
			reason,
			draft,
			digest,
		} => {
			let reuse = match (scope.run_task_id, &digest) {
				(Some(caller), Some(digest)) => {
					script_tools::drafted_agent(&mut **access.tx, &tenant, caller, digest)
						.await?
						.filter(|agent| above.iter().all(|(working, _)| working != agent))
				}
				_ => None,
			};
			let assignment = assign_in_drafted_with_options(
				&mut crate::bootstrap::generation_assignment_scope(f, access),
				task.id,
				&policy,
				&reason,
				&crate::bootstrap::registry_validation_for(&f.store),
				AssignmentOptions {
					members: None,
					draft: draft.as_ref(),
					script: Some(ScriptCaller {
						reuse: reuse.as_ref(),
						depth_above: above.iter().map(|(_, depth)| *depth).max().unwrap_or(0),
					}),
				},
			)
			.await?;
			match assignment {
				Assignment::Existing { .. } => Some(run_of_task(access, task.id).await?.id),
				Assignment::Generated { .. } => None,
			}
		}
	};
	let call = AgentCall {
		task_id: task.id,
		tenant,
		node: node.as_str().to_owned(),
		run_id,
		parent_invocation_id: scope.invocation_id,
		caller_task_id: scope.run_task_id,
		caller_subject: subject,
		draft_digest,
		request_digest,
		output_schema,
		detached: event_key.is_some(),
		event_key,
		stopped_at: None,
		created_at: Utc::now(),
	};
	script_tools::record_agent_call(&mut **access.tx, &call).await?;
	Ok(call)
}

/// Resolves `startAgent`: returns at once. The answer arrives as the event
/// `agent.completed` under `event_key`.
pub async fn start_agent(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: ScriptAgentCallInput,
) -> Result<ScriptAgentResultObject> {
	let event_key = normalize_event_key(input.event_key.as_deref())?.ok_or_else(|| {
		Error::Invalid("startAgent requires a non-empty event_key for agent.completed".into())
	})?;
	let call = dispatch(outside, f, identity, scope, input, Some(event_key)).await?;
	Ok(ScriptAgentResultObject {
		task_id: call.task_id.into(),
		run_id: call.run_id.map(Into::into),
		status: "started".to_owned(),
		event_topic: Some(AGENT_COMPLETED.to_owned()),
		event_key: call.event_key,
		output: None,
		output_text: None,
		topology_participant_added: false,
	})
}

/// Resolves `runAgent`: waits for the Agent's answer. The Agent stops when the
/// wait ends without one.
pub async fn run_agent(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: ScriptAgentCallInput,
	timeout: Duration,
) -> Result<ScriptAgentResultObject> {
	if input.event_key.is_some() {
		return Err(Error::Invalid(
			"runAgent returns the answer itself; event_key belongs to startAgent".into(),
		));
	}
	crate::http::waiting::admit(&identity.tenant)?;
	let deadline = tokio::time::Instant::now() + timeout;
	let call = dispatch(outside, f, identity, scope, input, None).await?;
	loop {
		match progress(outside, f, &call).await {
			Ok(Progress::Answered) => return answered(outside, f, identity, scope, &call).await,
			Ok(Progress::Ended(reason)) => {
				return Err(Error::Unprocessable(format!(
					"the Agent's Task {} {reason}",
					call.task_id
				)));
			}
			Ok(Progress::Working) => {}
			Err(error) => {
				let _ = stop(outside, f, &call).await;
				return Err(error);
			}
		}
		if tokio::time::Instant::now() >= deadline {
			stop(outside, f, &call).await?;
			return Err(Error::Unavailable(format!(
				"the Agent did not answer within {} s and was stopped (Task {})",
				timeout.as_secs(),
				call.task_id
			)));
		}
		tokio::time::sleep(POLL).await;
	}
}

#[derive(Debug, PartialEq)]
enum Progress {
	Working,
	Answered,
	Ended(String),
}

/// How a Task without a Run stands, by the status of its generation request.
fn generation_ended(status: &str) -> bool {
	matches!(
		status,
		"DENIED" | "STOPPED" | "EXPIRED" | "FAILED" | "DELETED"
	)
}

async fn progress(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	call: &AgentCall,
) -> Result<Progress> {
	f.store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(&call.tenant)?, async |tx| {
			let task = TaskRecord::objects()
				.filter(TaskRecord::field_tenant().eq(call.tenant.clone()))
				.filter(TaskRecord::field_id().eq(call.task_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.map(Task::from)
				.ok_or_else(|| Error::NotFound(format!("the Agent's Task {}", call.task_id)))?;
			if task.status == TaskStatus::Completed {
				return Ok(Progress::Answered);
			}
			if task.status.is_terminal() {
				let status = serde_json::to_value(task.status)?;
				return Ok(Progress::Ended(format!(
					"ended as {}{}",
					status.as_str().unwrap_or_default().to_ascii_lowercase(),
					task.outcome_reason
						.map_or_else(String::new, |reason| format!(": {reason}"))
				)));
			}
			if script_tools::agent_call(&mut **tx, &call.tenant, call.task_id)
				.await?
				.is_some_and(|call| call.stopped_at.is_some())
			{
				return Ok(Progress::Ended("was stopped".into()));
			}
			let started: Option<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(Expr::value(call.tenant.as_str())))
					.and_where(Expr::col("task_id").eq(Expr::value(call.task_id)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			if started.is_some() {
				return Ok(Progress::Working);
			}
			let generation = GenerationRequest::objects()
				.filter(GenerationRequest::field_tenant().eq(call.tenant.clone()))
				.filter(GenerationRequest::field_local_task_id().eq(call.task_id))
				.order_by(&["-created_at"])
				.limit(1)
				.all_with_executor(&mut **tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.map(|request| request.status.encode_database())
				.transpose()
				.map_err(|error| Error::Internal(error.to_string()))?;
			Ok(match generation {
				Some(status) if generation_ended(&status) => Progress::Ended(format!(
					"got no Agent: its generation is {}",
					status.to_ascii_lowercase()
				)),
				_ => Progress::Working,
			})
		})
		.await
}

/// The accepted answer, read with the caller's rights as they are now.
async fn answered(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	call: &AgentCall,
) -> Result<ScriptAgentResultObject> {
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let result = async {
		let task = TaskRecord::objects()
			.filter(TaskRecord::field_tenant().eq(call.tenant.clone()))
			.filter(TaskRecord::field_id().eq(call.task_id))
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.map(Task::from)
			.ok_or_else(|| Error::NotFound(format!("the Agent's Task {}", call.task_id)))?;
		if !access.allowed(task.thread_id, "thread.read").await?
			|| !access.task_visible(&task).await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		let message: Option<Message> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("messages"))
				.and_where(Expr::col("tenant").eq(Expr::value(call.tenant.as_str())))
				.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
				.and_where(SimpleExpr::CustomWithExpr(
					"completion @> ?".into(),
					vec![Expr::value(json!({"task_id": task.id})).into()],
				))
				.order_by(Alias::new("created_at"), Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		let message = message.ok_or_else(|| {
			Error::NotFound(format!("the answer of the Agent's Task {}", task.id))
		})?;
		if !access.message_visible(&message).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		let run = run_of_task(&mut access, task.id).await?;
		record_child_read(&mut access, scope, run.id).await?;
		let output =
			answer(&message.content, call.output_schema.as_ref()).map_err(Error::Unprocessable)?;
		Ok(ScriptAgentResultObject {
			task_id: task.id.into(),
			run_id: Some(run.id.into()),
			status: "completed".to_owned(),
			event_topic: None,
			event_key: None,
			output: Some(Json(output)),
			output_text: Some(message.content),
			topology_participant_added: false,
		})
	}
	.await;
	access.finish(result).await
}

/// Stops an Agent nobody waits for any more.
async fn stop(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	call: &AgentCall,
) -> Result<()> {
	let scope = TenancyScope::tenant(&call.tenant)?;
	let mut attempt = 0;
	loop {
		let stopped = f
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				stop_tasks(&mut *tx, &call.tenant, vec![call.task_id]).await
			})
			.await;
		match stopped {
			Err(error) if error.has_database_code("55P03") && attempt < STOP_ATTEMPTS => {
				attempt += 1;
				tokio::time::sleep(POLL).await;
			}
			stopped => {
				f.notify.notify_waiters();
				return stopped;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn input(
		agent: Option<&str>,
		policy: Option<&str>,
		draft: Option<Value>,
	) -> ScriptAgentCallInput {
		ScriptAgentCallInput {
			node: "default".into(),
			agent: agent.map(str::to_owned),
			place: None,
			policy_id: policy.map(str::to_owned),
			reason: None,
			draft: draft.map(Json),
			title: "Review".into(),
			prompt: "Review the invoice.".into(),
			output_schema: None,
			event_key: None,
			thread_id: None,
			idempotency_key: None,
		}
	}

	#[rstest]
	#[case::neither(None, None, None)]
	#[case::both(Some("writer"), Some("drafts"), None)]
	#[case::a_draft_for_a_registry_agent(Some("writer"), None, Some(json!({"instructions": "x"})))]
	#[case::a_broken_draft(None, Some("drafts"), Some(json!({"tools": 1})))]
	fn an_unclear_request_is_refused(
		#[case] agent: Option<&str>,
		#[case] policy: Option<&str>,
		#[case] draft: Option<Value>,
	) {
		let scope = AppCallerScope::browser_session();
		assert!(target(&scope, &input(agent, policy, draft)).is_err());
	}

	#[rstest]
	fn only_the_same_policy_and_draft_share_a_digest() {
		let scope = AppCallerScope::browser_session();
		let digest = |policy, text: &str| match target(
			&scope,
			&input(None, Some(policy), Some(json!({"instructions": text}))),
		) {
			Ok(Target::Generated { digest, .. }) => digest.unwrap(),
			_ => panic!("a draft for a policy is a Generated Agent"),
		};
		assert_eq!(digest("drafts", "Review."), digest("drafts", "Review."));
		assert_ne!(digest("drafts", "Review."), digest("drafts", "Translate."));
		assert_ne!(digest("drafts", "Review."), digest("other", "Review."));
	}

	#[rstest]
	fn a_key_names_one_agent_or_policy() {
		let of = |agent, policy| request(&input(agent, policy, None), Some("done"));
		let first = of(Some("writer@1.0.0"), None);
		assert_eq!(first, of(Some("writer@1.0.0"), None));
		for other in [
			of(Some("writer@1.1.0"), None),
			of(Some("reviewer@1.0.0"), None),
			of(None, Some("writer@1.0.0")),
			request(&input(Some("writer@1.0.0"), None, None), Some("later")),
		] {
			assert_ne!(first, other);
		}
		assert_ne!(of(None, Some("drafts")), of(None, Some("reviews")));
	}

	#[rstest]
	fn the_agent_reads_the_schema_its_answer_must_match() {
		let schema = json!({"type": "object", "required": ["total"]});
		let shown = description("Add them up.", Some(&schema));
		assert!(shown.starts_with("Add them up.\n\n"), "{shown}");
		assert!(shown.ends_with(&schema.to_string()), "{shown}");
		assert_eq!(description("Add them up.", None), "Add them up.");
	}

	#[rstest]
	#[case("QUEUED", false)]
	#[case("ACTIVE", false)]
	#[case("FAILED", true)]
	#[case("EXPIRED", true)]
	fn a_wait_ends_when_no_agent_will_come(#[case] status: &str, #[case] ended: bool) {
		assert_eq!(generation_ended(status), ended);
	}
}
