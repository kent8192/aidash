//! The end of an Agent Task a Script tool or an app started (#1657 d18, d21):
//! its answer must match the caller's schema, and a detached one tells its
//! caller through `agent.completed`.
use crate::apps::registry::models::ScriptToolAgentCallRow;
use crate::apps::registry::repositories::script_tools::{AgentCall, agent_call};
use crate::apps::workspaces::repositories::duty_events::{
	EventCause, StorageCheck, TopicEvent, deliver_topic, resolve_cause,
};
use crate::authorization::access::Access;
use crate::database::native;
use crate::store::Store;
use crate::{Error, Result};
use aidash_domain::duties::events::EventSource;
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::{Task, nodes::NodeName};
use chrono::Utc;
use futures_util::future::BoxFuture;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as _;
use serde_json::{Value, json};
use uuid::Uuid;

/// The topic a detached Agent's result arrives on.
pub(crate) const AGENT_COMPLETED: &str = "agent.completed";

/// The answer as the caller gets it: text without a schema, the parsed JSON
/// with one. `Err` tells the Agent what to correct.
pub(crate) fn answer(text: &str, schema: Option<&Value>) -> std::result::Result<Value, String> {
	let Some(schema) = schema else {
		return Ok(Value::String(text.to_owned()));
	};
	let value: Value = serde_json::from_str(text).map_err(|error| {
		format!("the final answer must be only JSON that matches the required schema: {error}")
	})?;
	matches_schema(&value, schema).map_err(|reason| {
		format!("the final answer does not match the required schema: {reason}")
	})?;
	Ok(value)
}

/// Checks a value against a JSON Schema and names the first mismatch.
pub(crate) fn matches_schema(value: &Value, schema: &Value) -> std::result::Result<(), String> {
	let validator = jsonschema::validator_for(schema)
		.map_err(|error| format!("the schema itself is invalid: {error}"))?;
	match validator.iter_errors(value).next() {
		None => Ok(()),
		Some(error) => Err(error.to_string()),
	}
}

/// Checks the final answer of a Task a script started and sends its event, in
/// the transaction that completes the Task. Every other Task passes.
pub(crate) async fn accept(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	text: &str,
) -> Result<()> {
	let link = ScriptToolAgentCallRow::objects()
		.filter(ScriptToolAgentCallRow::field_task_id().eq(task.id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop();
	let Some(ScriptToolAgentCallRow { tenant, .. }) = link else {
		return Ok(());
	};
	let Some(call) = agent_call(tx, &tenant, task.id).await? else {
		return Ok(());
	};
	let output = answer(text, call.output_schema.as_ref()).map_err(Error::Unprocessable)?;
	let Some(key) = call.event_key.as_deref() else {
		return Ok(());
	};
	if !may_receive(store, &call, task).await? {
		tracing::warn!(
			task_id = %task.id,
			"agent.completed is not sent: its caller may no longer use the Node or read the Task"
		);
		return Ok(());
	}
	let cause = match resolve_cause(tx, &tenant, task.id).await {
		Ok(cause) => cause,
		// Nobody could tell a Duty that wakes itself apart from any other, so
		// nothing is sent. The Agent's work is still done.
		Err(Error::Invalid(reason)) => {
			tracing::warn!(task_id = %task.id, %reason, "agent.completed is not sent");
			return Ok(());
		}
		Err(error) => return Err(error),
	};
	send(tx, &call, key, output, &cause).await
}

async fn send(
	tx: &mut dyn TransactionExecutor,
	call: &AgentCall,
	key: &str,
	output: Value,
	cause: &EventCause,
) -> Result<()> {
	// The same Task and key are always the same event.
	let event_id = Uuid::new_v5(
		&Uuid::NAMESPACE_OID,
		format!("{AGENT_COMPLETED}:{}:{key}", call.task_id).as_bytes(),
	);
	let payload = json!({"task_id": call.task_id, "event_key": key, "output": output});
	// The scheduler's next sweep delivers what this records.
	let delivered = deliver_topic(
		tx,
		&call.tenant,
		&TopicEvent {
			node: &call.node,
			topic: AGENT_COMPLETED,
			key: Some(key),
			event_id,
			payload: &payload,
			source: EventSource::Topic,
			received_at: Utc::now(),
			storage: StorageCheck::Unchecked,
		},
		cause,
	)
	.await?;
	if delivered.receivers == 0 {
		metrics::counter!("aidash_duty_unreceived_events_total", "source" => "topic").increment(1);
	}
	Ok(())
}

/// Whether the person the caller acts for may still send events on the Node
/// and read the Task whose answer the event carries.
///
/// The end of an access can deliver this event again, so the future names its
/// type instead of leaving the compiler to prove it `Send` through itself.
fn may_receive<'a>(
	store: &'a Store,
	call: &'a AgentCall,
	task: &'a Task,
) -> BoxFuture<'a, Result<bool>> {
	let store = store.clone();
	let tenant = call.tenant.clone();
	let caller_subject = call.caller_subject.clone();
	let node_name = call.node.clone();
	let task = task.clone();
	Box::pin(async move {
		let found = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(native::beside("agent_completed", async move {
				let mut access = match native::Open::with(outside, async |opening| {
					Access::open_subject(&opening, &store, &tenant, &caller_subject, false).await
				})
				.await
				{
					Ok(access) => access,
					Err(error) if matches!(error, Error::Unauthorized) || error.is_forbidden() => {
						return Ok(false);
					}
					Err(error) => return Err(error),
				};
				let allowed = async {
					let node = access.node_resource(&NodeName::parse(&node_name)?).await?;
					access.require(&node, NODE_USE).await?;
					Ok(access.allowed(task.thread_id, "thread.read").await?
						&& access.task_visible(&task).await?)
				}
				.await;
				match access.finish(allowed).await {
					Err(error) if matches!(error, Error::NotFound(_)) || error.is_forbidden() => {
						Ok(false)
					}
					other => other,
				}
			}))
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		found.apply_refusal_note();
		found.value
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn schema() -> Value {
		json!({"type":"object","required":["total"],"properties":{"total":{"type":"integer"}}})
	}

	#[rstest]
	fn an_answer_without_a_schema_is_its_text() {
		assert_eq!(answer("done", None), Ok(json!("done")));
	}

	#[rstest]
	fn an_answer_with_a_schema_is_its_json() {
		assert_eq!(
			answer(r#"{"total":3}"#, Some(&schema())),
			Ok(json!({"total":3}))
		);
	}

	#[rstest]
	#[case::not_json("COMPLETED")]
	#[case::wrong_shape(r#"{"total":"three"}"#)]
	fn a_wrong_answer_names_what_to_correct(#[case] text: &str) {
		let reason = answer(text, Some(&schema())).unwrap_err();
		assert!(reason.contains("schema"), "{reason}");
	}
}
