//! `emitEvent` and `cancelEvent` (#1656, #1657 d12).
use super::{UNDECLARED, audited, node_of, refuse_inline, request_key};
use crate::apps::collections::data_flows::open_app_output;
use crate::apps::collections::repository::request_keys::{self, Claim};
use crate::apps::registry::repositories::script_tools::hold_running;
use crate::apps::workspaces::repositories::duty_events::{
	self as repository, Delivered, EventCause, StorageCheck, TopicEvent,
};
use crate::apps::workspaces::services::duty_events::after_topic;
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_domain::app_api::{AppCallerScope, flows::FlowDestination};
use aidash_domain::duties::events::{
	EventSource, MAX_EVENT_BYTES, MAX_TOPIC_BYTES, normalize_event_key,
};
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::nodes::NodeName;
use async_graphql::{ID, SimpleObject};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

/// GraphQL projection for `emitEvent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct EmitEventResultObject {
	pub event_id: ID,
	pub delayed: bool,
	pub deliver_at: Option<String>,
	pub receivers: i64,
}

/// GraphQL projection for `cancelEvent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct CancelEventResultObject {
	pub cancelled: bool,
}

/// What `emitEvent` sends.
pub struct Emission {
	pub topic: String,
	pub payload: Value,
	/// A later event with this key may take the place of this one (#1656).
	pub key: Option<String>,
	/// Sending again with this key sends nothing new.
	pub idempotency_key: Option<String>,
	pub deliver_at: Option<DateTime<Utc>>,
}

pub(super) fn require_declared(scope: &AppCallerScope) -> Result<()> {
	refuse_inline(scope, "send or cancel events")?;
	scope.require_events_emit().map_err(|_| UNDECLARED)
}

async fn admit(access: &mut Access, scope: &AppCallerScope, node: &NodeName) -> Result<()> {
	let resource = access.node_resource(node).await?;
	access.require(&resource, NODE_USE).await?;
	if let Some(invocation) = scope.invocation_id {
		let tenant = access.identity.tenant.clone();
		let call = hold_running(&mut **access.tx, &tenant, invocation).await?;
		if call.replay.is_read_only() {
			return Err(Error::Invalid(
				"a read_only Script tool may not send or cancel events".into(),
			));
		}
	}
	Ok(())
}

fn topic_of(raw: &str) -> Result<&str> {
	let topic = raw.trim();
	if topic.is_empty() || topic.len() > MAX_TOPIC_BYTES {
		return Err(Error::Invalid(format!(
			"topic must be 1 to {MAX_TOPIC_BYTES} bytes"
		)));
	}
	Ok(topic)
}

/// Resolves `emitEvent(node, topic, payload, key, idempotencyKey, deliverAt)`.
pub async fn emit_event(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	event: Emission,
) -> Result<EmitEventResultObject> {
	let declared = require_declared(scope);
	audited(outside, f, identity, scope, ("events:emit", node), declared).await?;
	let topic = topic_of(&event.topic)?;
	let key = normalize_event_key(event.key.as_deref())?;
	if serde_json::to_vec(&event.payload)?.len() > MAX_EVENT_BYTES {
		return Err(Error::Invalid(format!(
			"an event may be at most {MAX_EVENT_BYTES} bytes"
		)));
	}
	let delay = match (event.deliver_at, &key) {
		(None, _) => None,
		(Some(at), Some(key)) => Some((at, key.as_str())),
		(Some(_), None) => {
			return Err(Error::Invalid(
				"delayed events require a non-empty key".into(),
			));
		}
	};
	let node = node_of(scope, node)?;
	// The delivery time is not part of it: a repeat of "in ten minutes" names a
	// later one.
	let once = event
		.idempotency_key
		.as_deref()
		.map(|once| {
			request_key(
				"event",
				scope,
				identity,
				&[node.as_str(), topic],
				once,
				&json!({ "payload": event.payload, "key": key, "delayed": delay.is_some() }),
			)
		})
		.transpose()?;
	let event_id = once.as_ref().map_or_else(Uuid::now_v7, |once| once.id);
	let tenant = &identity.tenant;
	let now = Utc::now();
	let to = FlowDestination::Topic {
		topic: topic.to_owned(),
	};
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_output(&opening, &f.store, identity, scope, Some(to)).await
	})
	.await?;
	let result: Result<(Option<DateTime<Utc>>, Option<Delivered>)> = async {
		admit(&mut access, scope, &node).await?;
		if let Some(once) = &once
			&& let Claim::Repeated(first) =
				request_keys::claim(&mut **access.tx, tenant, node.as_str(), once).await?
		{
			// Whatever became of the first event stands: a newer one may wait
			// under its key, or somebody cancelled it.
			if delay.is_some() {
				let at = first.map(serde_json::from_value).transpose()?;
				return Ok((at, None));
			}
			let receivers =
				repository::count_by_event_id(&mut **access.tx, tenant, event_id).await?;
			return Ok((
				None,
				Some(Delivered {
					receivers,
					recorded: 0,
					wake: vec![],
				}),
			));
		}
		let cause = match scope.run_task_id {
			Some(task) => repository::resolve_cause(&mut **access.tx, tenant, task).await?,
			None => EventCause {
				cause_task_id: None,
				cause_duty_id: None,
				chain_depth: 0,
			},
		};
		if let Some((at, key)) = delay {
			repository::upsert_delayed_event(
				&mut **access.tx,
				tenant,
				node.as_str(),
				topic,
				key,
				event_id,
				event.payload.clone(),
				at,
				&cause,
				now,
			)
			.await?;
			if once.is_some() {
				request_keys::keep(&mut **access.tx, tenant, event_id, json!(at)).await?;
			}
			return Ok((Some(at), None));
		}
		repository::deliver_topic(
			&mut **access.tx,
			tenant,
			&TopicEvent {
				node: node.as_str(),
				topic,
				key: key.as_deref(),
				event_id,
				payload: &event.payload,
				source: EventSource::Topic,
				received_at: now,
				storage: StorageCheck::Refuse,
			},
			&cause,
		)
		.await
		.map(|delivered| (None, Some(delivered)))
	}
	.await;
	let (deliver_at, delivered) = access.finish(result).await?;
	let receivers = delivered
		.as_ref()
		.map_or(0, |delivered| delivered.receivers);
	if let Some(delivered) = delivered {
		let (f, tenant) = (f.clone(), tenant.clone());
		let woken = crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { after_topic(outside, &f, &tenant, event_id, delivered).await })
		})
		.await;
		if let Err(error) = woken {
			// The events are stored; the scheduler's next sweep delivers them.
			tracing::warn!(%error, %event_id, "topic event delivery deferred; staying pending");
		}
	}
	Ok(EmitEventResultObject {
		event_id: event_id.into(),
		delayed: delay.is_some(),
		deliver_at: deliver_at.map(|at| at.to_rfc3339()),
		receivers: i64::try_from(receivers).unwrap_or(i64::MAX),
	})
}

/// Resolves `cancelEvent(node, topic, key)`.
pub async fn cancel_event(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	topic: &str,
	key: &str,
) -> Result<CancelEventResultObject> {
	let declared = require_declared(scope);
	audited(outside, f, identity, scope, ("events:emit", node), declared).await?;
	let topic = topic_of(topic)?;
	let key = normalize_event_key(Some(key))?
		.ok_or_else(|| Error::Invalid("cancelEvent requires a non-empty key".into()))?;
	let node = node_of(scope, node)?;
	let to = FlowDestination::Topic {
		topic: topic.to_owned(),
	};
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_output(&opening, &f.store, identity, scope, Some(to)).await
	})
	.await?;
	let result = async {
		admit(&mut access, scope, &node).await?;
		repository::cancel_delayed_event(
			&mut **access.tx,
			&identity.tenant,
			node.as_str(),
			topic,
			&key,
		)
		.await
	}
	.await;
	Ok(CancelEventResultObject {
		cancelled: access.finish(result).await?,
	})
}
