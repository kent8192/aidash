//! Duty Triggers other than the clock, the events they bring and the bookings
//! a Task makes for the next event of a trigger (#1011, ADR 0142).
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::duties::events::{
	DutyEvent, DutyTrigger, EventOutcome, EventSource, TriggerKind, WhileBusy,
};
use chrono::{DateTime, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, QueryRow, execution::convert_values},
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Func, IntoValue, JoinType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

use crate::apps::execution::models::subnode_journal::JournalEvent;
use crate::apps::workspaces::models::{
	DutyBookingRecord, DutyDelayedEventRecord, DutyEventRecord, DutyTriggerRecord,
};
use crate::database::native::{self, Pool};
use crate::{Error, Result};

/// The trigger of a wait that takes an event of any of the Duty's triggers, as
/// a Topology document's wait for a standing Duty does (#1659).
pub(crate) const ANY_TRIGGER: Uuid = Uuid::nil();

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

fn trigger_of(row: DutyTriggerRecord) -> Result<DutyTrigger> {
	let kind = match (
		row.kind.as_str(),
		row.source_duty_id,
		row.from_node,
		row.node,
		row.topic,
		row.collection_name,
		row.filter_json,
	) {
		("webhook", None, None, None, None, None, None) => TriggerKind::Webhook,
		("duty_completed", Some(source_duty_id), None, None, None, None, None) => {
			TriggerKind::DutyCompleted { source_duty_id }
		}
		("node_event", None, from_node, None, None, None, None) => {
			TriggerKind::NodeEvent { from_node }
		}
		("topic", None, None, Some(node), Some(topic), None, None) => {
			TriggerKind::Topic { node, topic }
		}
		("data_change", None, None, Some(node), None, Some(collection), filter_json) => {
			let filter = filter_json
				.map(|json| serde_json::from_value(json.0))
				.transpose()?;
			TriggerKind::DataChange {
				node,
				collection,
				filter,
			}
		}
		_ => return Err(Error::Invalid("invalid Duty Trigger row".into())),
	};
	Ok(DutyTrigger {
		id: row.id,
		duty_id: row.duty_id,
		kind,
		while_busy: WhileBusy::parse(&row.while_busy)?,
		allow_own_events: row.allow_own_events,
		created_at: row.created_at,
		created_by: row.created_by,
	})
}

fn event_of(row: DutyEventRecord) -> Result<DutyEvent> {
	Ok(DutyEvent {
		id: row.id,
		duty_id: row.duty_id,
		trigger_id: row.trigger_id,
		seq: row.seq,
		source: EventSource::parse(&row.source)?,
		topic: row.topic,
		event_key: row.event_key,
		event_id: row.event_id,
		cause_task_id: row.cause_task_id,
		cause_duty_id: row.cause_duty_id,
		chain_depth: row.chain_depth,
		redelivered_from: row.redelivered_from,
		attempts: row.attempts,
		next_retry_at: row.next_retry_at,
		received_at: row.received_at,
		payload: row.payload.0,
		payload_visible: row.payload_visible,
		outcome: EventOutcome::parse(&row.outcome)?,
		reason: row.reason,
		task_id: row.task_id,
		router: row
			.router
			.map(|router| serde_json::from_value(router.0))
			.transpose()?,
	})
}

pub(crate) fn payload_bytes(payload: &Value) -> Result<i64> {
	Ok(serde_json::to_vec(payload)?.len() as i64)
}

/// Acquires the per-Tenant retained-bytes quota lock when a `retained_bytes`
/// ceiling is configured. The caller holds every receiving Duty already, since
/// Duties rank before the quota (ADR 0256).
pub(crate) async fn lock_retained_quota_if_capped(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<()> {
	let limits = crate::apps::execution::repositories::capacity_limits::effective(
		tx,
		tenant,
		&Default::default(),
	)
	.await?;
	if limits.retained_bytes.is_some() {
		crate::apps::execution::repositories::capability_objects::lock_tenant_quota_executor(
			tx, tenant,
		)
		.await?;
	}
	Ok(())
}

/// Enforces the Tenant's `retained_bytes` storage ceiling using
/// `core_quotas.used_bytes + reserved_bytes + SUM(payload_bytes)` across
/// `duty_events` and `duty_delayed_events` (#1656 Section F). Runs no extra
/// sum queries when `retained_bytes` is unset and never charges `core_quotas`.
/// Serializes capped checks per Tenant via `lock_tenant_quota_executor` so
/// concurrent writers across different Duties cannot both claim the last room.
/// Returns `Some(STORAGE_QUOTA message)` when exceeded instead of failing if the
/// caller cannot refuse a sender.
pub(crate) async fn check_retained_quota(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	delta_bytes: i64,
) -> Result<Option<String>> {
	if delta_bytes <= 0 {
		return Ok(None);
	}
	let limits = crate::apps::execution::repositories::capacity_limits::effective(
		tx,
		tenant,
		&Default::default(),
	)
	.await?;
	let Some(limit) = limits.retained_bytes else {
		return Ok(None);
	};
	crate::apps::execution::repositories::capability_objects::lock_tenant_quota_executor(
		tx, tenant,
	)
	.await?;
	check_retained_quota_locked(tx, tenant, limit, delta_bytes).await
}

async fn retained_table_bytes(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	table: &str,
) -> Result<i64> {
	native::query_scalar(
		&Query::select()
			.expr(Func::coalesce(vec![
				Func::sum(Expr::col(Alias::new("payload_bytes")).into()).cast_as("int8"),
				Expr::value(0_i64).into(),
			]))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant.to_owned()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
}

async fn check_retained_quota_locked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	limit: u64,
	delta_bytes: i64,
) -> Result<Option<String>> {
	let quota: Option<(i64, i64)> = native::query_as(
		&Query::select()
			.columns([Alias::new("used_bytes"), Alias::new("reserved_bytes")])
			.from(Alias::new("core_quotas"))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant.to_owned()))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["used_bytes", "reserved_bytes"])
	.fetch_optional(&mut *tx)
	.await?;
	let (used, reserved) = quota.unwrap_or((0, 0));
	let events_bytes = retained_table_bytes(&mut *tx, tenant, "duty_events").await?;
	let delayed_bytes = retained_table_bytes(&mut *tx, tenant, "duty_delayed_events").await?;
	let collection_records_bytes =
		retained_table_bytes(&mut *tx, tenant, "collection_records").await?;
	let collection_versions_bytes =
		retained_table_bytes(&mut *tx, tenant, "collection_record_versions").await?;
	let projected = used
		.saturating_add(reserved)
		.saturating_add(events_bytes)
		.saturating_add(delayed_bytes)
		.saturating_add(collection_records_bytes)
		.saturating_add(collection_versions_bytes)
		.saturating_add(delta_bytes);
	if projected.max(0) as u64 > limit {
		return Ok(Some(aidash_domain::capacity::storage_quota(
			projected.max(0) as u64,
			limit,
		)));
	}
	Ok(None)
}

/// Refuses the caller when what this transaction already wrote takes the Tenant
/// over its `retained_bytes`. For a write whose size is known only afterwards.
pub(crate) async fn enforce_retained_total(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<()> {
	let limits = crate::apps::execution::repositories::capacity_limits::effective(
		tx,
		tenant,
		&Default::default(),
	)
	.await?;
	let Some(limit) = limits.retained_bytes else {
		return Ok(());
	};
	crate::apps::execution::repositories::capability_objects::lock_tenant_quota_executor(
		tx, tenant,
	)
	.await?;
	match check_retained_quota_locked(tx, tenant, limit, 0).await? {
		Some(reason) => Err(Error::Conflict(reason)),
		None => Ok(()),
	}
}

pub(crate) async fn enforce_retained_quota(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	delta_bytes: i64,
) -> Result<()> {
	if let Some(reason) = check_retained_quota(tx, tenant, delta_bytes).await? {
		return Err(Error::Conflict(reason));
	}
	Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageCheck {
	/// Refuse the caller (`STORAGE_QUOTA`) when inserting would exceed `retained_bytes`.
	Refuse,
	/// Completion/Watcher intake: never fail settlement; record `skipped` with `null` payload when over limit.
	SkipWithQuota,
	/// Internal receipts, and a Delayed Event that fires: its caller checks the
	/// total of all copies with [`enforce_retained_total`].
	Unchecked,
}

pub(crate) async fn insert_trigger(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	trigger: &DutyTrigger,
) -> Result<()> {
	let (source, from_node, node, topic, collection_name, filter_json) = match &trigger.kind {
		TriggerKind::Webhook => (None, None, None, None, None, None),
		TriggerKind::DutyCompleted { source_duty_id } => {
			(Some(*source_duty_id), None, None, None, None, None)
		}
		TriggerKind::NodeEvent { from_node } => (None, from_node.clone(), None, None, None, None),
		TriggerKind::Topic { node, topic } => (
			None,
			None,
			Some(node.clone()),
			Some(topic.clone()),
			None,
			None,
		),
		TriggerKind::DataChange {
			node,
			collection,
			filter,
		} => {
			let filter_json = filter
				.as_ref()
				.map(|expr| serde_json::to_value(expr).map(reinhardt::db::orm::Json))
				.transpose()?;
			(
				None,
				None,
				Some(node.clone()),
				None,
				Some(collection.clone()),
				filter_json,
			)
		}
		TriggerKind::Watcher => {
			return Err(Error::Invalid(
				"a Watcher is part of its Duty, not a trigger row".into(),
			));
		}
		TriggerKind::ConductorResult | TriggerKind::ThreadResult => {
			return Err(Error::Invalid(
				"a Thread's results reach the Duty that asked for them without a trigger".into(),
			));
		}
	};
	let row = DutyTriggerRecord::build()
		.id(trigger.id)
		.tenant(tenant.to_owned())
		.thread(thread)
		.duty(trigger.duty_id)
		.kind(trigger.kind.as_str().to_owned())
		.source_duty_id(source)
		.from_node(from_node)
		.node(node)
		.topic(topic)
		.collection_name(collection_name)
		.filter_json(filter_json)
		.while_busy(trigger.while_busy.as_str().to_owned())
		.allow_own_events(trigger.allow_own_events)
		.created_at(trigger.created_at)
		.created_by(trigger.created_by.clone())
		.webhook_secret_version(None)
		.finish();
	DutyTriggerRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

pub(crate) async fn triggers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<DutyTrigger>> {
	DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_duty_id().eq(duty))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(trigger_of)
		.collect()
}

pub(crate) async fn lock_webhook(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger: Uuid,
) -> Result<Option<(DutyTrigger, Option<String>)>> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyTriggerRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("id").eq(Expr::value(trigger)))
		.and_where(Expr::col("kind").eq("webhook"))
		.to_owned();
	crate::database::lock_order::queries::query_optional_model::<DutyTriggerRecord>(
		tx,
		crate::database::lock_order::LockResource::DutyTriggers,
		vec![crate::database::lock_order::LockKey::Uuid(trigger)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.map(|row| {
		let version = row.webhook_secret_version.clone();
		trigger_of(row).map(|trigger| (trigger, version))
	})
	.transpose()
}

/// Which of these triggers are webhooks with a signing secret. A managed secret
/// publishes its version on the trigger; the others are in the Secret Store.
pub(crate) async fn issued_webhooks(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	triggers: &[DutyTrigger],
) -> Result<std::collections::BTreeSet<Uuid>> {
	let ids: Vec<Uuid> = triggers
		.iter()
		.filter(|trigger| matches!(trigger.kind, TriggerKind::Webhook))
		.map(|trigger| trigger.id)
		.collect();
	if ids.is_empty() {
		return Ok(Default::default());
	}
	let mut issued =
		crate::apps::identity::repositories::secret_store::PostgresStore::issued_webhooks(
			tx, tenant, &ids,
		)
		.await?;
	issued.extend(
		DutyTriggerRecord::objects()
			.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
			.filter(DutyTriggerRecord::field_id().is_in(ids))
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.into_iter()
			.filter(|row| row.webhook_secret_version.is_some())
			.map(|row| row.id),
	);
	Ok(issued)
}

/// The published secret version of a webhook, or `None` without that webhook.
pub(crate) async fn webhook_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
) -> Result<Option<Option<String>>> {
	Ok(DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_id().eq(trigger))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| row.webhook_secret_version))
}

pub(crate) async fn publish_webhook_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
	version: &str,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new("duty_triggers"))
		.value(Alias::new("webhook_secret_version"), version.to_owned())
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(trigger)))
		.build(PostgresQueryBuilder);
	TransactionExecutor::execute(tx, &sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// All the Duty's triggers will cascade away with it. Account for the keys
/// while the transaction still owns their published versions.
pub(super) async fn delete_duty_secrets(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyTriggerRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("kind").eq("webhook"))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let webhooks = crate::database::lock_order::queries::query_all_models::<DutyTriggerRecord>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyTriggers,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		Some("id"),
	)
	.await?;
	let mut queued = Vec::new();
	for webhook in &webhooks {
		if webhook.webhook_secret_version.is_none() {
			crate::apps::identity::repositories::secret_store::PostgresStore::delete_webhook(
				tx, webhook.id,
			)
			.await?;
		} else {
			queued.push((webhook.tenant.as_str(), webhook.id));
		}
	}
	if let Some(insert) = queue_webhook_deletions_insert(&queued, Utc::now()) {
		let (sql, values) = insert.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

/// Deletes one trigger of `duty` and its bookings.
pub(crate) async fn delete_trigger(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger: Uuid,
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyTriggerRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("id").eq(Expr::value(trigger)))
		.to_owned();
	let row = crate::database::lock_order::queries::query_optional_model::<DutyTriggerRecord>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyTriggers,
		vec![crate::database::lock_order::LockKey::Uuid(trigger)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.ok_or_else(|| Error::NotFound("trigger not found".into()))?;
	if row.kind == "webhook" {
		delete_webhook_secret(tx, &row).await?;
	}
	native::query(
		&Query::delete()
			.from_table(Alias::new("duty_bookings"))
			.and_where(Expr::col("trigger_id").eq(Expr::value(trigger)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	native::query(
		&Query::delete()
			.from_table(Alias::new("duty_triggers"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(trigger)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// The Tenant and Thread of a trigger named only by its id, as a webhook
/// names it, read across Tenants.
pub(crate) async fn locate(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	trigger: Uuid,
) -> Result<Option<(String, DutyTrigger, Option<String>)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let rows = pool
		.scoped_with(outside, &scope, async |tx| {
			DutyTriggerRecord::objects()
				.filter(DutyTriggerRecord::field_id().eq(trigger))
				.all_with_executor(&mut **tx)
				.await
				.map_err(framework)
		})
		.await?;
	rows.into_iter()
		.next()
		.map(|row| {
			let tenant = row.tenant.clone();
			let version = row.webhook_secret_version.clone();
			trigger_of(row).map(|trigger| (tenant, trigger, version))
		})
		.transpose()
}

/// The `duty_completed` triggers whose source is `duty`, paired with their
/// owning Duty's Thread id.
pub(crate) async fn triggers_on_completion(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<(DutyTrigger, Uuid)>> {
	DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_source_duty_id().eq(Some(duty)))
		.order_by(&["duty_id", "id"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|row| {
			let thread_id = row.thread_id;
			trigger_of(row).map(|trigger| (trigger, thread_id))
		})
		.collect()
}

pub(crate) struct TopicSubscriber {
	pub trigger_id: Uuid,
	pub duty_id: Uuid,
	pub allow_own_events: bool,
}

/// Topic triggers matching `(tenant, node, topic)`, ordered deterministically
/// by `duty_id` so multi-subscriber fanout locks Duties in deadlock-free order.
pub(crate) async fn topic_subscribers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	topic: &str,
) -> Result<Vec<TopicSubscriber>> {
	let mut rows = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_kind().eq("topic"))
		.filter(DutyTriggerRecord::field_node().eq(Some(node.to_owned())))
		.filter(DutyTriggerRecord::field_topic().eq(Some(topic.to_owned())))
		.order_by(&["duty_id", "id"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	Ok(rows
		.drain(..)
		.map(|row| TopicSubscriber {
			trigger_id: row.id,
			duty_id: row.duty_id,
			allow_own_events: row.allow_own_events,
		})
		.collect())
}

pub(crate) struct DataChangeSubscriber {
	pub trigger_id: Uuid,
	pub duty_id: Uuid,
	pub allow_own_events: bool,
}

/// `data_change` triggers matching `(tenant, node, collection_name)`, ordered
/// deterministically by `(duty_id, id)` so fanout locks Duties in deadlock-free
/// order (#1655).
pub(crate) async fn data_change_subscribers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_name: &str,
) -> Result<Vec<DataChangeSubscriber>> {
	let mut rows = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_kind().eq("data_change"))
		.filter(DutyTriggerRecord::field_node().eq(Some(node.to_owned())))
		.filter(DutyTriggerRecord::field_collection_name().eq(Some(collection_name.to_owned())))
		.order_by(&["duty_id", "id"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	Ok(rows
		.drain(..)
		.map(|row| DataChangeSubscriber {
			trigger_id: row.id,
			duty_id: row.duty_id,
			allow_own_events: row.allow_own_events,
		})
		.collect())
}

/// Pointer-only metadata emitted into `duty_events` when a collection record
/// changes (#1655). Never carries record field values.
#[derive(Debug, Clone)]
pub(crate) struct DataChangeNotice {
	pub collection_id: Uuid,
	pub record_id: Uuid,
	pub version: i64,
	pub change_kind: aidash_domain::collections::ChangeKind,
	pub changed_fields: Vec<String>,
	pub changed_by: String,
	pub changed_at: DateTime<Utc>,
}

/// The Duties that watch one Collection, locked before the Collection is
/// (ADR 0256), with the Thread of each. A Duty deleted since has none.
pub(crate) struct WatchingDuties(std::collections::BTreeMap<Uuid, Option<Uuid>>);

/// Whether the writer's own Duty made the change and asked not to hear of it.
fn is_own_change(subscriber: &DataChangeSubscriber, cause: Option<&EventCause>) -> bool {
	!subscriber.allow_own_events
		&& cause.and_then(|cause| cause.cause_duty_id) == Some(subscriber.duty_id)
}

/// Seed for the per-Collection `data_change` subscription fence (#1655).
const DATA_CHANGE_SUBSCRIPTION_LOCK: i64 = 1655;

fn data_change_subscription_lock_key(tenant: &str, node: &str, collection_name: &str) -> String {
	format!(
		"data-change:{}:{tenant}:{}:{node}:{collection_name}",
		tenant.len(),
		node.len()
	)
}

fn data_change_subscription_hash(key: &str) -> SimpleExpr {
	use reinhardt::query::IntoIden as _;
	SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(key.to_owned()).into(),
			Expr::value(DATA_CHANGE_SUBSCRIPTION_LOCK).into(),
		],
	)
}

/// Acquires the shared per-Collection subscription fence for a Record write,
/// held through commit (ADR 0256: `AdvisoryDataChangeSubscription` precedes
/// `Duties`). Concurrent writers to the same Collection do not block one
/// another, while `DataChange` trigger mutations wait until this transaction
/// commits or rolls back.
pub(crate) async fn lock_data_change_subscription_shared(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_name: &str,
) -> Result<()> {
	let key = data_change_subscription_lock_key(tenant, node, collection_name);
	crate::database::lock_order::advisory_xact_shared(
		tx,
		crate::database::lock_order::LockResource::AdvisoryDataChangeSubscription,
		crate::database::lock_order::LockKey::Text(key.clone()),
		vec![data_change_subscription_hash(&key)],
	)
	.await
}

/// Acquires the exclusive per-Collection subscription fence for a `DataChange`
/// trigger creation or deletion, held through commit (ADR 0256: acquired before
/// locking `Duties`). Linearizes subscription admission and removal against
/// concurrent Record commits on `(tenant, node, collection_name)`.
pub(crate) async fn lock_data_change_subscription_exclusive(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_name: &str,
) -> Result<()> {
	let key = data_change_subscription_lock_key(tenant, node, collection_name);
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryDataChangeSubscription,
		crate::database::lock_order::LockKey::Text(key.clone()),
		vec![data_change_subscription_hash(&key)],
	)
	.await
}

/// [`lock_data_change_subscription_exclusive`] for each `(node, collection_name)`
/// once, in one order whatever order they come in.
pub(crate) async fn lock_data_change_subscriptions_exclusive(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	watched: &[(String, &str)],
) -> Result<()> {
	let watched: std::collections::BTreeMap<String, &(String, &str)> = watched
		.iter()
		.map(|target| {
			let (node, collection_name) = target;
			let key = data_change_subscription_lock_key(tenant, node, collection_name);
			(key, target)
		})
		.collect();
	for (node, collection_name) in watched.into_values() {
		lock_data_change_subscription_exclusive(&mut *tx, tenant, node, collection_name).await?;
	}
	Ok(())
}

/// Unlocked lookup of a `data_change` trigger's `(node, collection_name)` so
/// trigger deletion can acquire `AdvisoryDataChangeSubscription` before locking
/// `Duties` (ADR 0256).
pub(crate) async fn data_change_trigger_target(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger: Uuid,
) -> Result<Option<(String, String)>> {
	let row = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_duty_id().eq(duty))
		.filter(DutyTriggerRecord::field_id().eq(trigger))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop();
	Ok(row.and_then(|row| {
		(row.kind == "data_change")
			.then(|| row.node.zip(row.collection_name))
			.flatten()
	}))
}

/// Acquires the shared per-Collection subscription fence and then locks each
/// Duty that [`enqueue_data_changes`] will tell of a change to
/// `collection_name`, once and in ascending `duty_id` order. A writer calls
/// this before it locks the Collection or any of its records (ADR 0256).
/// Holding the shared fence through commit linearizes concurrent `DataChange`
/// trigger mutations strictly before or after the Record commit.
pub(crate) async fn lock_watching_duties(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_name: &str,
	cause: Option<&EventCause>,
) -> Result<WatchingDuties> {
	lock_data_change_subscription_shared(&mut *tx, tenant, node, collection_name).await?;
	let watching: std::collections::BTreeSet<Uuid> =
		data_change_subscribers(&mut *tx, tenant, node, collection_name)
			.await?
			.iter()
			.filter(|subscriber| !is_own_change(subscriber, cause))
			.map(|subscriber| subscriber.duty_id)
			.collect();
	let mut threads = std::collections::BTreeMap::new();
	for duty_id in watching {
		let duty = super::duties::load(&mut *tx, tenant, duty_id, true).await?;
		threads.insert(duty_id, duty.map(|duty| duty.thread_id));
	}
	Ok(WatchingDuties(threads))
}

/// Enqueues durable `data_change` events for all subscribed Duties in the
/// writer's transaction (#1655), which holds the shared per-Collection
/// subscription fence and locked Duties in `watching` through commit. Returns
/// the deduplicated affected Duty IDs to wake after commit. Re-reads
/// subscribers as a fail-closed guard if anything bypassed the service fence.
pub(crate) async fn enqueue_data_changes(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_name: &str,
	changes: &[DataChangeNotice],
	cause: Option<&EventCause>,
	watching: &WatchingDuties,
) -> Result<Vec<Uuid>> {
	if changes.is_empty() {
		return Ok(Vec::new());
	}
	#[cfg(test)]
	test_hooks::pause(
		test_hooks::Point::BeforeSecondSelect,
		tenant,
		node,
		collection_name,
	)
	.await;
	let subscribers: Vec<_> = data_change_subscribers(tx, tenant, node, collection_name)
		.await?
		.into_iter()
		.filter(|subscriber| !is_own_change(subscriber, cause))
		.collect();
	#[cfg(test)]
	test_hooks::pause(
		test_hooks::Point::AfterSecondSelect,
		tenant,
		node,
		collection_name,
	)
	.await;
	if subscribers
		.iter()
		.any(|subscriber| !watching.0.contains_key(&subscriber.duty_id))
	{
		return Err(Error::Conflict(
			"a Duty began to watch this Collection during the write; try again".into(),
		));
	}
	if subscribers.is_empty() {
		return Ok(Vec::new());
	}
	lock_retained_quota_if_capped(tx, tenant).await?;
	let chain_depth = cause.map_or(0, |c| c.chain_depth);
	let too_deep = chain_depth > aidash_domain::duties::events::MAX_CHAIN_DEPTH;
	let cause_task_id = cause.and_then(|c| c.cause_task_id);
	let cause_duty_id = cause.and_then(|c| c.cause_duty_id);

	let mut affected = std::collections::BTreeSet::<Uuid>::new();
	for change in changes {
		let payload = serde_json::json!({
			"node": node,
			"collection": collection_name,
			"collection_id": change.collection_id,
			"record_id": change.record_id,
			"version": change.version,
			"change_kind": change.change_kind.as_str(),
			"changed_fields": change.changed_fields,
			"changed_by": change.changed_by,
			"changed_at": change.changed_at,
		});
		for sub in &subscribers {
			let Some(Some(thread_id)) = watching.0.get(&sub.duty_id).copied() else {
				continue;
			};
			// Unique event_id per (change, trigger) so multiple triggers on the
			// same Duty (e.g., distinct filters) do not collide on
			// duty_events_event_id_uniq.
			let event_id = Uuid::now_v7();
			let event = DutyEvent {
				id: Uuid::now_v7(),
				duty_id: sub.duty_id,
				trigger_id: sub.trigger_id,
				seq: 0,
				source: EventSource::DataChange,
				topic: None,
				event_key: Some(change.record_id.to_string()),
				event_id,
				cause_task_id,
				cause_duty_id,
				chain_depth,
				redelivered_from: None,
				attempts: 0,
				next_retry_at: None,
				received_at: change.changed_at,
				payload: payload.clone(),
				payload_visible: false,
				outcome: if too_deep {
					EventOutcome::Skipped
				} else {
					EventOutcome::Pending
				},
				reason: too_deep.then(|| aidash_domain::duties::skip::CHAIN_TOO_DEEP.to_owned()),
				task_id: None,
				router: None,
			};
			insert_event(
				&mut *tx,
				tenant,
				thread_id,
				&event,
				None,
				StorageCheck::Refuse,
			)
			.await?;
			if !too_deep {
				affected.insert(sub.duty_id);
			}
		}
	}
	Ok(affected.into_iter().collect())
}

pub(crate) struct EventCause {
	pub cause_task_id: Option<Uuid>,
	pub cause_duty_id: Option<Uuid>,
	pub chain_depth: i32,
}

/// Provisional depth rule (Section A): every hop in a Duty -> event -> Duty
/// chain increments `chain_depth` by 1, starting at 1 from a scheduled/manual
/// Duty Task or 0 when emitted directly from a human-started Thread.
fn next_chain_depth(parent_depth: Option<i32>) -> i32 {
	parent_depth.map_or(1, |depth| depth.saturating_add(1))
}

struct TaskAncestryRow {
	parent_id: Option<Uuid>,
	started_by_duty: Option<Uuid>,
	thread_id: Uuid,
}

crate::native_record!(TaskAncestryRow {
	parent_id,
	started_by_duty,
	thread_id,
});

struct ScriptRunCauseRow {
	duty_id: Uuid,
	event_id: Option<Uuid>,
}

crate::native_record!(ScriptRunCauseRow { duty_id, event_id });

/// Walks Task, Subnode creator, Subnode journal, and enclosing Card / Task-Plan
/// Thread ancestry from `run_task_id` to find the originating Duty Task (#1656
/// Section A). Never guesses from unrelated Conductor executions and fails
/// closed when Card ancestry is unresolved or ambiguous.
pub(crate) async fn resolve_cause(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_task_id: Uuid,
) -> Result<EventCause> {
	let mut current = run_task_id;
	'task_loop: for _ in 0..16 {
		let row: Option<TaskAncestryRow> = native::query_as(
			&Query::select()
				.columns(["parent_id", "started_by_duty", "thread_id"].map(Alias::new))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("id").eq(Expr::value(current)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["parent_id", "started_by_duty", "thread_id"])
		.fetch_optional(&mut *tx)
		.await?;
		let Some(task) = row else {
			return Err(Error::Invalid(
				"ambiguous or unresolved event ancestry".into(),
			));
		};
		if let Some(duty_id) = task.started_by_duty {
			let parent_depth: Option<i32> = native::query_scalar(
				&Query::select()
					.column(Alias::new("chain_depth"))
					.from(Alias::new("duty_events"))
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("task_id").eq(Expr::value(current)))
					.order_by(Alias::new("seq"), Order::Desc)
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			return Ok(EventCause {
				cause_task_id: Some(current),
				cause_duty_id: Some(duty_id),
				chain_depth: next_chain_depth(parent_depth),
			});
		}
		if let Some(script_row) = native::query_as::<ScriptRunCauseRow>(
			&Query::select()
				.columns(["duty_id", "event_id"].map(Alias::new))
				.from(Alias::new("duty_script_runs"))
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("task_id").eq(Expr::value(current)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["duty_id", "event_id"])
		.fetch_optional(&mut *tx)
		.await?
		{
			let parent_depth = if let Some(ev_id) = script_row.event_id {
				native::query_scalar::<i32>(
					&Query::select()
						.column(Alias::new("chain_depth"))
						.from(Alias::new("duty_events"))
						.and_where(Expr::col("tenant").eq(tenant.to_owned()))
						.and_where(Expr::col("id").eq(Expr::value(ev_id)))
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut *tx)
				.await?
			} else {
				None
			};
			return Ok(EventCause {
				cause_task_id: Some(current),
				cause_duty_id: Some(script_row.duty_id),
				chain_depth: next_chain_depth(parent_depth),
			});
		}
		if let Some(parent) = task.parent_id {
			if parent == current {
				return Err(Error::Invalid(
					"ambiguous or unresolved event ancestry".into(),
				));
			}
			current = parent;
			continue;
		}
		let mut cur_thread = task.thread_id;
		let mut visited_threads = std::collections::BTreeSet::new();
		let mut crossed_nested_thread = false;
		loop {
			if !visited_threads.insert(cur_thread) {
				return Err(Error::Invalid(
					"ambiguous or unresolved event ancestry".into(),
				));
			}
			if visited_threads.len() > 16 {
				return Err(Error::Invalid(
					"event ancestry chain is too deep to send events".into(),
				));
			}
			let subnode_creators: Vec<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("creator_task_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("thread_id").eq(Expr::value(cur_thread)))
					.limit(2)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut *tx)
			.await?;
			if subnode_creators.len() > 1 {
				return Err(Error::Invalid(
					"ambiguous or unresolved event ancestry".into(),
				));
			}
			if let Some(&creator_task_id) = subnode_creators.first()
				&& creator_task_id != current
			{
				current = creator_task_id;
				continue 'task_loop;
			}
			if subnode_creators.is_empty() {
				let journal_rows = JournalEvent::objects()
					.filter(JournalEvent::field_tenant().eq(tenant.to_owned()))
					.filter(JournalEvent::field_subnode().eq(cur_thread))
					.order_by(&["sequence"])
					.all_with_executor(&mut *tx)
					.await
					.map_err(framework)?;
				let mut creating_conductor = None;
				for entry in journal_rows {
					let parsed: aidash_domain::topology::journal::Event =
						serde_json::from_value(entry.event.0)?;
					if let aidash_domain::topology::journal::Change::TopologyApplied(applied) =
						parsed.change
					{
						creating_conductor = Some(applied.conductor);
						break;
					}
				}
				if let Some(run_id) = creating_conductor {
					let conductor_task: Option<Uuid> = native::query_scalar(
						&Query::select()
							.column(Alias::new("task_id"))
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("tenant").eq(tenant.to_owned()))
							.and_where(Expr::col("id").eq(Expr::value(run_id)))
							.limit(1)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut *tx)
					.await?;
					let Some(creator_task_id) = conductor_task else {
						return Err(Error::Invalid(
							"ambiguous or unresolved event ancestry".into(),
						));
					};
					if creator_task_id != current {
						current = creator_task_id;
						continue 'task_loop;
					}
				}
			}
			let card_parent: Option<Uuid> = native::query_scalar::<Option<Uuid>>(
				&Query::select()
					.column(Alias::new("card_thread_id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("id").eq(Expr::value(cur_thread)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.flatten();
			if let Some(next_thread) = card_parent {
				crossed_nested_thread = true;
				cur_thread = next_thread;
				continue;
			}
			if crossed_nested_thread {
				return Err(Error::Invalid(
					"ambiguous or unresolved event ancestry".into(),
				));
			}
			return Ok(EventCause {
				cause_task_id: Some(current),
				cause_duty_id: None,
				chain_depth: 0,
			});
		}
	}
	Err(Error::Invalid(
		"event ancestry chain is too deep to send events".into(),
	))
}

/// One event for the Duties that listen to a topic of a Node.
pub(crate) struct TopicEvent<'a> {
	pub node: &'a str,
	pub topic: &'a str,
	pub key: Option<&'a str>,
	/// A Duty takes one event with this ID, however often it is sent.
	pub event_id: Uuid,
	pub payload: &'a serde_json::Value,
	pub source: EventSource,
	pub received_at: DateTime<Utc>,
	pub storage: StorageCheck,
}

/// Which Duties took a [`TopicEvent`], and which of them have work to do now.
#[derive(Debug, Default)]
pub(crate) struct Delivered {
	pub receivers: usize,
	/// How many copies of the event were written.
	pub recorded: usize,
	pub wake: Vec<Uuid>,
}

/// Locks the live Duties among `subscribers`, in their `duty_id` order, so that
/// `seq` follows the commit order per Duty and `latest_per_key` cannot race. The
/// Tenant's quota and the events themselves come after (ADR 0256).
pub(crate) async fn lock_receivers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subscribers: Vec<TopicSubscriber>,
) -> Result<Vec<(TopicSubscriber, aidash_domain::duties::Duty)>> {
	let mut receivers = Vec::with_capacity(subscribers.len());
	for sub in subscribers {
		if let Some(duty) = super::duties::load(&mut *tx, tenant, sub.duty_id, true).await? {
			receivers.push((sub, duty));
		}
	}
	Ok(receivers)
}

/// Records `event` for every Duty that listens. The sender's authority is
/// checked before this.
pub(crate) async fn deliver_topic(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &TopicEvent<'_>,
	cause: &EventCause,
) -> Result<Delivered> {
	let mut subscribers = topic_subscribers(tx, tenant, event.node, event.topic).await?;
	subscribers.retain(|sub| cause.cause_duty_id != Some(sub.duty_id) || sub.allow_own_events);
	let receivers = lock_receivers(tx, tenant, subscribers).await?;
	deliver_to(tx, tenant, receivers, event, cause).await
}

/// Records `event` for Duties that are locked already. A Duty gets no event it
/// caused itself unless its trigger allows that, and a chain that grew too long
/// is recorded as skipped.
pub(crate) async fn deliver_to(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receivers: Vec<(TopicSubscriber, aidash_domain::duties::Duty)>,
	event: &TopicEvent<'_>,
	cause: &EventCause,
) -> Result<Delivered> {
	let too_deep = cause.chain_depth > aidash_domain::duties::events::MAX_CHAIN_DEPTH;
	let mut delivered = Delivered::default();
	for (sub, duty) in receivers {
		if cause.cause_duty_id == Some(sub.duty_id) && !sub.allow_own_events {
			continue;
		}
		delivered.receivers += 1;
		if has_event_id(tx, tenant, duty.id, event.event_id).await? {
			continue;
		}
		let row = DutyEvent {
			id: Uuid::now_v7(),
			duty_id: duty.id,
			trigger_id: sub.trigger_id,
			seq: 0,
			source: event.source,
			topic: Some(event.topic.to_owned()),
			event_key: event.key.map(str::to_owned),
			event_id: event.event_id,
			cause_task_id: cause.cause_task_id,
			cause_duty_id: cause.cause_duty_id,
			chain_depth: cause.chain_depth,
			redelivered_from: None,
			attempts: 0,
			next_retry_at: None,
			received_at: event.received_at,
			payload: event.payload.clone(),
			payload_visible: false,
			outcome: if too_deep {
				EventOutcome::Skipped
			} else {
				EventOutcome::Pending
			},
			reason: too_deep.then(|| aidash_domain::duties::skip::CHAIN_TOO_DEEP.to_owned()),
			task_id: None,
			router: None,
		};
		insert_event(tx, tenant, duty.thread_id, &row, None, event.storage).await?;
		delivered.recorded += 1;
		if !too_deep {
			delivered.wake.push(duty.id);
		}
	}
	Ok(delivered)
}

/// Checks whether a non-redelivery row with `(tenant, duty_id, event_id)`
/// already exists for idempotent `event_emit` replay (#1656 Section H).
pub(crate) async fn has_event_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	event_id: Uuid,
) -> Result<bool> {
	Ok(!DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty))
		.filter(DutyEventRecord::field_event_id().eq(event_id))
		.filter(DutyEventRecord::field_redelivered_from().is_null())
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.is_empty())
}

/// Counts recorded deliveries matching `event_id` for idempotent `event_emit`
/// replay responses.
pub(crate) async fn count_by_event_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event_id: Uuid,
) -> Result<usize> {
	let count: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col("id").into()))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("event_id").eq(Expr::value(event_id)))
			.and_where(Expr::col("redelivered_from").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await?;
	Ok(count.max(0) as usize)
}

/// Inserts a durable event row into `duty_events` as part of the transaction
/// settling its tick or script. Watcher events name the Duty itself as
/// `trigger_id`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread_id: Uuid,
	duty: Uuid,
	trigger: Option<Uuid>,
	source: EventSource,
	event_id: Option<Uuid>,
	received_at: DateTime<Utc>,
	payload: Value,
	cause: Option<&EventCause>,
) -> Result<()> {
	let id = Uuid::now_v7();
	let event_id = event_id.unwrap_or(id);
	let chain_depth = cause.map_or(0, |c| c.chain_depth);
	let too_deep = chain_depth > aidash_domain::duties::events::MAX_CHAIN_DEPTH;
	let event = DutyEvent {
		id,
		duty_id: duty,
		trigger_id: trigger.unwrap_or(duty),
		seq: 0,
		source,
		topic: None,
		event_key: None,
		event_id,
		cause_task_id: cause.and_then(|c| c.cause_task_id),
		cause_duty_id: cause.and_then(|c| c.cause_duty_id),
		chain_depth,
		redelivered_from: None,
		attempts: 0,
		next_retry_at: None,
		received_at,
		payload,
		payload_visible: true,
		outcome: if too_deep {
			EventOutcome::Skipped
		} else {
			EventOutcome::Pending
		},
		reason: too_deep.then(|| aidash_domain::duties::skip::CHAIN_TOO_DEEP.to_owned()),
		task_id: None,
		router: None,
	};
	insert_event(
		tx,
		tenant,
		thread_id,
		&event,
		None,
		StorageCheck::SkipWithQuota,
	)
	.await?;
	Ok(())
}

pub(crate) struct PendingDuty {
	pub tenant: String,
	pub duty_id: Uuid,
	pub min_seq: i64,
}

crate::native_record!(PendingDuty {
	tenant,
	duty_id,
	min_seq,
});

/// Pages through Duties that have due `pending` events in `duty_events`,
/// ordered by each Duty's oldest pending `seq`.
pub(crate) async fn pending_duties(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	now: DateTime<Utc>,
	after_seq: Option<i64>,
	limit: u64,
) -> Result<Vec<PendingDuty>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let mut query = Query::select();
	query
		.column(Alias::new("tenant"))
		.column(Alias::new("duty_id"))
		.expr_as(Func::min(Expr::col("seq").into()), Alias::new("min_seq"))
		.from(Alias::new("duty_events"))
		.and_where(Expr::col("outcome").eq("pending"))
		.and_where(
			Condition::any()
				.add(Expr::col("next_retry_at").is_null())
				.add(Expr::col("next_retry_at").lte(Expr::value(now))),
		)
		.group_by_columns(["tenant", "duty_id"].map(Alias::new))
		.order_by(Alias::new("min_seq"), Order::Asc)
		.limit(limit);
	if let Some(after_seq) = after_seq {
		query.and_having(Func::min(Expr::col("seq").into()).gt(after_seq));
	}
	native::query_as(&query.to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope_with(outside, &scope))
		.await
}

/// Locks one event row of `duty` for redelivery (#1656).
pub(crate) async fn lock_duty_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	id: Uuid,
) -> Result<Option<DutyEvent>> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
		tx,
		crate::database::lock_order::LockResource::DutyEvents,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.map(event_of)
	.transpose()
}

/// Increments `attempts` and sets `next_retry_at` with exponential backoff
/// (`1 s`, doubling up to `300 s`, no attempt limit) after a pre-Task
/// transient error (#1656).
pub(crate) async fn reschedule_retry(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("outcome").eq("pending"))
		.to_owned();
	let Some(mut row) =
		crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyEvents,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(());
	};
	row.attempts = row.attempts.saturating_add(1);
	let shift = (row.attempts - 1).clamp(0, 9) as u32;
	let delay_secs = (1_i64 << shift).min(300);
	row.next_retry_at = Some(now + chrono::Duration::seconds(delay_secs));
	DutyEventRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Marks a `duty_events` row whose started Task ended `Failed` as `failed` so
/// it never retries silently and can be redelivered manually (#1656 Section G).
/// Cancelled Tasks leave `started`.
pub(crate) async fn mark_task_failed(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task_id: Uuid,
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
		.and_where(Expr::col("outcome").eq("started"))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	let rows = crate::database::lock_order::queries::query_all_models::<DutyEventRecord>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyEvents,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		Some("id"),
	)
	.await?;
	for mut row in rows {
		row.outcome = EventOutcome::Failed.as_str().to_owned();
		if row.reason.is_none() {
			row.reason = Some("the started Task failed".into());
		}
		DutyEventRecord::objects()
			.save_with_executor(tx, &row)
			.await
			.map_err(framework)?;
	}
	Ok(())
}

/// Puts back the events a Router delivered to `task` that its Run ended without
/// reading, so that the Router decides about them again (#1659). A finished Run
/// keeps the position it had read its events to.
pub(crate) async fn requeue_unread(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	let (events, runs, wakes) = ("duty_events", "task_executions", "run_activations");
	let read = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new(wakes))
		.join(
			JoinType::InnerJoin,
			Alias::new(runs),
			Expr::col((runs, "id")).equals((wakes, "run_id")),
		)
		.and_where(Expr::col((wakes, "run_id")).equals((events, "run_id")))
		.and_where(Expr::cust("run_activations.reason = 'duty_event:' || duty_events.id::text"))
		.and_where(Expr::cust(
			"run_activations.generation <= COALESCE((task_executions.pending->'recovery'->>'thread_event_cursor')::bigint, 0)",
		))
		.to_owned();
	// orm-query-exception: takes row locks and compares with another table
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.and_where(Expr::col("outcome").eq("delivered"))
		.and_where(Expr::col("router").is_not_null())
		.and_where(Expr::exists(read).not())
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	// A failed Task's own event may be locked already. A busy row then undoes this
	// settlement, and the next pass tries again.
	let all = [crate::database::lock_order::LockKey::All];
	let behavior = crate::database::lock_order::late_in(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyEvents,
		&all,
	)
	.await?;
	let rows = crate::database::lock_order::queries::query_all_models::<DutyEventRecord>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyEvents,
		all.into(),
		crate::database::lock_order::LockMode::Update,
		behavior,
		query,
		Some("id"),
	)
	.await?;
	for mut row in rows {
		set_outcome(&mut row, EventOutcome::Pending);
		// Whoever is the Requester by then has to be allowed to read it.
		row.payload_visible = EventSource::parse(&row.source)?.readable_on_arrival();
		row.reason = None;
		row.router = None;
		row.task_id = None;
		row.run_id = None;
		DutyEventRecord::objects()
			.save_with_executor(tx, &row)
			.await
			.map_err(framework)?;
	}
	Ok(())
}

/// Locks one still-pending event row for processing.
pub(crate) async fn lock_pending_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<DutyEvent>> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("outcome").eq("pending"))
		.to_owned();
	crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
		tx,
		crate::database::lock_order::LockResource::DutyEvents,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.map(event_of)
	.transpose()
}

/// Distinct `trigger_id`s of `duty` that currently hold at least one booking.
/// A Duty with no bookings pays one query.
pub(crate) async fn booked_triggers_for_duty(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<Uuid>> {
	native::query_scalar(
		&Query::select()
			.distinct()
			.column((Alias::new("b"), Alias::new("trigger_id")))
			.from_as(Alias::new("duty_bookings"), Alias::new("b"))
			.and_where(Expr::col((Alias::new("b"), Alias::new("tenant"))).eq(tenant.to_owned()))
			.and_where(
				Condition::any()
					.add(
						Expr::col((Alias::new("b"), Alias::new("trigger_id")))
							.eq(Expr::value(duty)),
					)
					.add(Expr::exists(
						Query::select()
							.expr(Expr::value(1_i32))
							.from_as(Alias::new("duty_triggers"), Alias::new("t"))
							.and_where(
								Expr::col((Alias::new("t"), Alias::new("tenant")))
									.eq(tenant.to_owned()),
							)
							.and_where(
								Expr::col((Alias::new("t"), Alias::new("id")))
									.equals((Alias::new("b"), Alias::new("trigger_id"))),
							)
							.and_where(
								Expr::col((Alias::new("t"), Alias::new("duty_id")))
									.eq(Expr::value(duty)),
							)
							.to_owned(),
					)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
}

/// Oldest due `pending` event id for one booked Trigger (`LIMIT 1`, unlocked).
pub(crate) async fn oldest_due_pending_for_trigger(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("trigger_id").eq(Expr::value(trigger)))
			.and_where(Expr::col("outcome").eq("pending"))
			.and_where(
				Condition::any()
					.add(Expr::col("next_retry_at").is_null())
					.add(Expr::col("next_retry_at").lte(Expr::value(now))),
			)
			.order_by(Alias::new("seq"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

/// Lowest-`seq` `pending` event id of `duty` (`LIMIT 1`, unlocked).
pub(crate) async fn head_pending_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		// orm-query-exception: orders by a condition
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("outcome").eq("pending"))
			// What the Duty's own work reached comes before what was seen while it
			// ran: an observation routed first would start the work again (#1659).
			.order_by_expr(Expr::col("source").eq("conductor_result"), Order::Desc)
			.order_by(Alias::new("seq"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

/// Ids of `duty`'s due `pending` events whose trigger is one of `triggers`, in
/// `seq` order (`LIMIT limit`, unlocked). Finds the `skip` events queued behind
/// a held head (#1656 decision 22). A work result names its Duty as its trigger,
/// as a Watcher's event does, but it always waits (#1659).
pub(crate) async fn due_pending_for_triggers(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	triggers: &[Uuid],
	now: DateTime<Utc>,
	limit: u64,
) -> Result<Vec<Uuid>> {
	if triggers.is_empty() {
		return Ok(Vec::new());
	}
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("trigger_id").is_in(triggers.iter().copied().map(Expr::value)))
			.and_where(Expr::col("outcome").eq("pending"))
			.and_where(
				Expr::col("source").is_not_in(EventSource::WORK_RESULTS.map(EventSource::as_str)),
			)
			.and_where(
				Condition::any()
					.add(Expr::col("next_retry_at").is_null())
					.add(Expr::col("next_retry_at").lte(Expr::value(now))),
			)
			.order_by(Alias::new("seq"), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
}

/// Namespace of the per-key lock of Delayed Events.
const DELAYED_EVENT_LOCK: i64 = 1656;

/// Serializes the creation, replacement, firing and cancellation of one Delayed
/// Event until the transaction ends. A row lock cannot do this for a key that has
/// no row yet: the insert would then wait for the row with the Tenant's quota
/// held, which ranks after it (ADR 0256).
async fn lock_delayed_key(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	topic: &str,
	event_key: &str,
) -> Result<()> {
	use reinhardt::query::{IntoIden, SimpleExpr};
	// JSON keeps the parts apart, since a topic and a key may hold any separator.
	let key = serde_json::json!([tenant, node, topic, event_key]).to_string();
	crate::database::lock_order::advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryDutyDelayedEvent,
		crate::database::lock_order::LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(key).into(),
				Expr::value(DELAYED_EVENT_LOCK).into(),
			],
		)],
	)
	.await
}

/// Upserts one scheduled Delayed Event keyed on `(tenant, node, topic, event_key)`
/// (#1656), enforcing `retained_bytes` for any positive byte delta.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upsert_delayed_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	topic: &str,
	event_key: &str,
	event_id: Uuid,
	payload: Value,
	deliver_at: DateTime<Utc>,
	cause: &EventCause,
	now: DateTime<Utc>,
) -> Result<()> {
	let new_bytes = payload_bytes(&payload)?;
	// The key, then the event, then the quota (ADR 0256). While the key is held,
	// the event neither appears nor changes, so its size stays as read here.
	lock_delayed_key(&mut *tx, tenant, node, topic, event_key).await?;
	let existing_bytes = crate::database::lock_order::scalar_optional::<i64>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyDelayedEvents,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"{tenant}:{node}:{topic}:{event_key}"
		))],
		crate::database::lock_order::LockMode::Update,
		None,
		// orm-query-exception: the row is locked, which Model::objects() cannot do.
		Query::select()
			.column(Alias::new("payload_bytes"))
			.from(Alias::new("duty_delayed_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(node.to_owned()))
			.and_where(Expr::col("topic").eq(topic.to_owned()))
			.and_where(Expr::col("event_key").eq(event_key.to_owned()))
			.limit(1)
			.to_owned(),
	)
	.await?
	.unwrap_or(0);
	let limits = crate::apps::execution::repositories::capacity_limits::effective(
		tx,
		tenant,
		&Default::default(),
	)
	.await?;
	if limits.retained_bytes.is_some() {
		crate::apps::execution::repositories::capability_objects::lock_tenant_quota_executor(
			tx, tenant,
		)
		.await?;
	}
	let delta = new_bytes - existing_bytes;
	if let Some(limit) = limits.retained_bytes
		&& delta > 0
		&& let Some(reason) = check_retained_quota_locked(tx, tenant, limit, delta).await?
	{
		return Err(Error::Conflict(reason));
	}
	let id = Uuid::now_v7();
	let (sql, args) = Query::insert()
		.into_table(Alias::new("duty_delayed_events"))
		.columns(
			[
				"id",
				"tenant",
				"node",
				"topic",
				"event_key",
				"event_id",
				"payload",
				"payload_bytes",
				"deliver_at",
				"cause_task_id",
				"cause_duty_id",
				"chain_depth",
				"created_at",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(id),
			IntoValue::into_value(tenant.to_owned()),
			IntoValue::into_value(node.to_owned()),
			IntoValue::into_value(topic.to_owned()),
			IntoValue::into_value(event_key.to_owned()),
			IntoValue::into_value(event_id),
			IntoValue::into_value(payload),
			IntoValue::into_value(new_bytes),
			IntoValue::into_value(deliver_at),
			IntoValue::into_value(cause.cause_task_id),
			IntoValue::into_value(cause.cause_duty_id),
			IntoValue::into_value(cause.chain_depth),
			IntoValue::into_value(now),
			IntoValue::into_value(now),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "node", "topic", "event_key"].map(Alias::new))
				.update_columns(
					[
						"event_id",
						"payload",
						"payload_bytes",
						"deliver_at",
						"cause_task_id",
						"cause_duty_id",
						"chain_depth",
						"updated_at",
					]
					.map(Alias::new),
				)
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(args)).await?;
	Ok(())
}

/// Cancels a pending Delayed Event identified by `(tenant, node, topic, event_key)`.
pub(crate) async fn cancel_delayed_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	topic: &str,
	event_key: &str,
) -> Result<bool> {
	lock_delayed_key(&mut *tx, tenant, node, topic, event_key).await?;
	let result = native::query(
		&Query::delete()
			.from_table(Alias::new("duty_delayed_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(node.to_owned()))
			.and_where(Expr::col("topic").eq(topic.to_owned()))
			.and_where(Expr::col("event_key").eq(event_key.to_owned()))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(result.rows_affected() > 0)
}

pub(crate) struct DueDelayedRef {
	pub tenant: String,
	pub id: Uuid,
	pub deliver_at: DateTime<Utc>,
}

crate::native_record!(DueDelayedRef {
	tenant,
	id,
	deliver_at,
});

/// Lists Delayed Events across Tenants whose `deliver_at <= now`, paged on `(deliver_at, id)` (#1656).
pub(crate) async fn due_delayed_events(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	now: DateTime<Utc>,
	after: Option<(DateTime<Utc>, Uuid)>,
	limit: u64,
) -> Result<Vec<DueDelayedRef>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let mut query = Query::select()
		.columns(["tenant", "id", "deliver_at"].map(Alias::new))
		.from(Alias::new("duty_delayed_events"))
		.and_where(Expr::col("deliver_at").lte(Expr::value(now)))
		.order_by(Alias::new("deliver_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(limit)
		.to_owned();
	if let Some((after_at, after_id)) = after {
		query.and_where(
			Condition::any()
				.add(Expr::col("deliver_at").gt(Expr::value(after_at)))
				.add(
					Expr::col("deliver_at")
						.eq(Expr::value(after_at))
						.and(Expr::col("id").gt(Expr::value(after_id))),
				),
		);
	}
	native::query_as::<DueDelayedRef>(&query.to_string(PostgresQueryBuilder))
		.columns(&["tenant", "id", "deliver_at"])
		.fetch_all(pool.in_scope_with(outside, &scope))
		.await
}

/// The Node, topic and key of one Delayed Event, read without a lock. They never
/// change, but the event may be gone or replaced once it is locked.
pub(crate) async fn delayed_event_address(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<(String, String, String)>> {
	Ok(DutyDelayedEventRecord::objects()
		.filter(DutyDelayedEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyDelayedEventRecord::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| (row.node, row.topic, row.event_key)))
}

/// Claims and removes one due `DutyDelayedEventRecord` inside its Tenant tx so
/// firing can fan it out into `duty_events` atomically without double-counting
/// `retained_bytes`.
pub(crate) async fn take_delayed_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(node, topic, event_key): (&str, &str, &str),
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<DutyDelayedEventRecord>> {
	lock_delayed_key(&mut *tx, tenant, node, topic, event_key).await?;
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyDelayedEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("deliver_at").lte(Expr::value(now)))
		.to_owned();
	let Some(row) =
		crate::database::lock_order::queries::query_optional_model::<DutyDelayedEventRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyDelayedEvents,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(None);
	};
	native::query(
		&Query::delete()
			.from_table(Alias::new("duty_delayed_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(Some(row))
}

/// Resolves the stored `DutyTrigger` of a non-Watcher event under the Duty's lock.
pub(crate) async fn trigger_for(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger_id: Uuid,
) -> Result<Option<DutyTrigger>> {
	DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_id().eq(trigger_id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(trigger_of)
		.transpose()
}

/// Whether a Duty currently has an event in `routing` waiting for its Router
/// Task to settle (#1656).
pub(crate) async fn has_routing_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<bool> {
	Ok(!DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty))
		.filter(DutyEventRecord::field_outcome().eq("routing"))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.is_empty())
}

/// Whether `trigger` currently has at least one waiting booking (#1656).
pub(crate) async fn has_booking(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
) -> Result<bool> {
	Ok(!DutyBookingRecord::objects()
		.filter(DutyBookingRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyBookingRecord::field_trigger_id().eq(trigger))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.is_empty())
}

/// Returns the newest later `pending` event id with the same `(trigger_id,
/// event_key)` so an earlier `latest_per_key` event at head can be marked
/// `superseded` (#1656).
pub(crate) async fn latest_superseder(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger_id: Uuid,
	event_key: &str,
	after_seq: i64,
) -> Result<Option<Uuid>> {
	Ok(DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty))
		.filter(DutyEventRecord::field_trigger_id().eq(trigger_id))
		.filter(DutyEventRecord::field_event_key().eq(Some(event_key.to_owned())))
		.filter(DutyEventRecord::field_outcome().eq("pending"))
		.filter(DutyEventRecord::field_seq().gt(after_seq))
		.order_by(&["-seq"])
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| row.id))
}

struct WaitingStatsRow {
	count: i64,
	oldest: Option<DateTime<Utc>>,
}

crate::native_record!(WaitingStatsRow { count, oldest });

/// Pending event count and oldest `received_at` for a Duty's page (#1656).
pub(crate) async fn waiting_stats(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<(u64, Option<DateTime<Utc>>)> {
	let row: WaitingStatsRow = native::query_as(
		&Query::select()
			.expr_as(Func::count(Expr::col("id").into()), Alias::new("count"))
			.expr_as(
				Func::min(Expr::col("received_at").into()),
				Alias::new("oldest"),
			)
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("outcome").eq("pending"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	Ok((row.count.max(0) as u64, row.oldest))
}

pub(crate) async fn insert_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	event: &DutyEvent,
	run: Option<Uuid>,
	storage_check: StorageCheck,
) -> Result<i64> {
	let mut bytes = payload_bytes(&event.payload)?;
	let mut payload = event.payload.clone();
	let mut outcome = event.outcome;
	let mut reason = event.reason.clone();
	match storage_check {
		StorageCheck::Refuse => {
			enforce_retained_quota(tx, tenant, bytes).await?;
		}
		StorageCheck::SkipWithQuota => {
			if let Some(quota_reason) = check_retained_quota(tx, tenant, bytes).await? {
				payload = Value::Null;
				bytes = payload_bytes(&payload)?;
				outcome = EventOutcome::Skipped;
				reason = Some(quota_reason);
			}
		}
		StorageCheck::Unchecked => {}
	}
	let router_json = event
		.router
		.as_ref()
		.map(serde_json::to_value)
		.transpose()?;
	let (sql, args) = Query::insert()
		.into_table(Alias::new("duty_events"))
		.columns(
			[
				"id",
				"tenant",
				"thread_id",
				"duty_id",
				"trigger_id",
				"received_at",
				"source",
				"topic",
				"event_key",
				"event_id",
				"cause_task_id",
				"cause_duty_id",
				"chain_depth",
				"redelivered_from",
				"attempts",
				"next_retry_at",
				"payload",
				"payload_bytes",
				"payload_visible",
				"outcome",
				"reason",
				"task_id",
				"run_id",
				"router",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(event.id),
			IntoValue::into_value(tenant.to_owned()),
			IntoValue::into_value(thread),
			IntoValue::into_value(event.duty_id),
			IntoValue::into_value(event.trigger_id),
			IntoValue::into_value(event.received_at),
			IntoValue::into_value(event.source.as_str().to_owned()),
			IntoValue::into_value(event.topic.clone()),
			IntoValue::into_value(event.event_key.clone()),
			IntoValue::into_value(event.event_id),
			IntoValue::into_value(event.cause_task_id),
			IntoValue::into_value(event.cause_duty_id),
			IntoValue::into_value(event.chain_depth),
			IntoValue::into_value(event.redelivered_from),
			IntoValue::into_value(event.attempts),
			IntoValue::into_value(event.next_retry_at),
			IntoValue::into_value(payload),
			IntoValue::into_value(bytes),
			IntoValue::into_value(event.payload_visible),
			IntoValue::into_value(outcome.as_str().to_owned()),
			IntoValue::into_value(reason),
			IntoValue::into_value(event.task_id),
			IntoValue::into_value(run),
			IntoValue::into_value(router_json),
		])
		.returning_col(Alias::new("seq"))
		.build(PostgresQueryBuilder);
	let inserted = tx.fetch_one(&sql, convert_values(args)).await?;
	QueryRow::from_backend_row(inserted).data["seq"]
		.as_i64()
		.ok_or_else(|| Error::Internal("duty_events insert did not return seq".into()))
}

/// Sets the outcome, and when the event reached its Task if it did.
fn set_outcome(row: &mut DutyEventRecord, outcome: EventOutcome) {
	row.outcome = outcome.as_str().to_owned();
	row.delivered_at = match outcome {
		EventOutcome::Started | EventOutcome::Delivered => row.delivered_at.or(Some(Utc::now())),
		_ => None,
	};
}

/// Updates an existing `duty_events` row under lock after deciding its outcome.
pub(crate) async fn update_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &DutyEvent,
	run: Option<Uuid>,
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(event.id)))
		.to_owned();
	let Some(mut row) =
		crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyEvents,
			vec![crate::database::lock_order::LockKey::Uuid(event.id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(());
	};
	set_outcome(&mut row, event.outcome);
	row.reason = event.reason.clone();
	row.task_id = event.task_id;
	row.run_id = run;
	row.attempts = event.attempts;
	row.next_retry_at = event.next_retry_at;
	row.payload_visible = event.payload_visible;
	row.router = event
		.router
		.as_ref()
		.map(|router| serde_json::to_value(router).map(reinhardt::db::orm::Json))
		.transpose()?;
	DutyEventRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Reads one recorded event of `tenant` by id.
pub(crate) async fn event_by_id(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
	id: Uuid,
) -> Result<Option<DutyEvent>> {
	let scope = TenancyScope::tenant(tenant)?;
	let row = pool
		.scoped_with(outside, &scope, async |tx| {
			Ok(DutyEventRecord::objects()
				.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
				.filter(DutyEventRecord::field_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(framework)?
				.pop())
		})
		.await?;
	row.map(event_of).transpose()
}

/// [`event_by_id`] inside the caller's transaction, without a lock.
pub(crate) async fn peek_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<DutyEvent>> {
	DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(event_of)
		.transpose()
}

/// Events of a Duty, newest first, optionally paged strictly before `before_seq`.
pub(crate) async fn events(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	before_seq: Option<i64>,
	limit: u32,
) -> Result<Vec<DutyEvent>> {
	let mut query = DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty));
	if let Some(seq) = before_seq {
		query = query.filter(DutyEventRecord::field_seq().lt(seq));
	}
	query
		.order_by(&["-seq", "-id"])
		.limit(limit as usize)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(event_of)
		.collect()
}

/// One delivered event, read for the Run it woke.
pub(crate) async fn event(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	id: Uuid,
) -> Result<Option<(DutyEvent, String)>> {
	let observed = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("event_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.is_some();
	let mut query = DutyEventRecord::objects().filter(DutyEventRecord::field_id().eq(id));
	if !observed {
		query = query.filter(DutyEventRecord::field_run_id().eq(Some(run)));
	}
	let Some(row) = query
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.next()
	else {
		return Ok(None);
	};
	let kind = kind_of(&mut *tx, &row)
		.await?
		.map_or_else(String::new, |kind| kind.as_str().to_owned());
	Ok(Some((event_of(row)?, kind)))
}

/// The kind of trigger that brought an event, or `None` when that trigger was
/// removed since. A work result and a Watcher's event both name their Duty as
/// the trigger; the source tells them apart (#1659, #1011 D3).
async fn kind_of(
	tx: &mut dyn TransactionExecutor,
	row: &DutyEventRecord,
) -> Result<Option<TriggerKind>> {
	if row.source == EventSource::ConductorResult.as_str() {
		return Ok(Some(TriggerKind::ConductorResult));
	}
	if row.source == EventSource::ThreadResult.as_str() {
		return Ok(Some(TriggerKind::ThreadResult));
	}
	if row.trigger_id == row.duty_id {
		return Ok(Some(TriggerKind::Watcher));
	}
	Ok(DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(row.tenant.clone()))
		.filter(DutyTriggerRecord::field_id().eq(row.trigger_id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(trigger_of)
		.transpose()?
		.map(|trigger| trigger.kind))
}

/// One event of the Tenant and the kind of trigger that brought it, for its
/// Router's decision. A Watcher's events name their Duty as the trigger; an
/// event whose trigger was removed since reads as a webhook's.
pub(crate) async fn find(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<(DutyEvent, TriggerKind)>> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	let Some(row) = crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyEvents,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	else {
		return Ok(None);
	};
	let kind = kind_of(&mut *tx, &row)
		.await?
		.unwrap_or(TriggerKind::Webhook);
	Ok(Some((event_of(row)?, kind)))
}

/// Records what became of an event its Router decided about (#1011 D3): the
/// outcome and why, the decision, and the Task (and Run) it started or woke.
pub(crate) async fn conclude(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	(outcome, reason): (EventOutcome, Option<String>),
	router: Option<&aidash_domain::duties::scripts::RouterAction>,
	(task, run): (Option<Uuid>, Option<Uuid>),
) -> Result<()> {
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	let Some(mut row) =
		crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyEvents,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(());
	};
	if outcome == EventOutcome::Pending {
		// It waits again, so its next Requester is checked again.
		row.payload_visible = EventSource::parse(&row.source)?.readable_on_arrival();
	}
	set_outcome(&mut row, outcome);
	row.reason = reason;
	row.task_id = task;
	row.run_id = run;
	row.router = router
		.map(|router| serde_json::to_value(router).map(reinhardt::db::orm::Json))
		.transpose()?;
	DutyEventRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Records that `event`, delivered to `run`, could not be handed over after all,
/// without the decision that delivered it. Leaves an event of another Run alone.
pub(crate) async fn fail_delivery(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	(event, run): (Uuid, Uuid),
	reason: &str,
) -> Result<()> {
	// orm-query-exception: the row is locked, which Model::objects() cannot do.
	let query = Query::select()
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(Alias::new(DutyEventRecord::table_name()))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(event)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.to_owned();
	let Some(mut row) =
		crate::database::lock_order::queries::query_optional_model::<DutyEventRecord>(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyEvents,
			vec![crate::database::lock_order::LockKey::Uuid(event)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	else {
		return Ok(());
	};
	row.outcome = EventOutcome::Failed.as_str().to_owned();
	row.reason = Some(reason.to_owned());
	row.router = None;
	DutyEventRecord::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// The Task and Run a booking made by the Run `run` of `thread` wakes. What a
/// Duty's Router delivers to running work goes to that Thread's Conductor
/// (ADR 0176), so a team member books for the Conductor of its Card; a Run that
/// is not in a conducted Card books for itself.
pub(crate) async fn waking_run(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	task: Uuid,
	run: Uuid,
) -> Result<(Uuid, Uuid)> {
	let card: Uuid = native::query_scalar(
		&Query::select()
			.expr(Func::coalesce(vec![
				Expr::col(Alias::new("card_thread_id")).into(),
				Expr::col(Alias::new("id")).into(),
			]))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	let conductor = crate::authorization::execution::conductor::journal::read(&mut *tx, card)
		.await?
		.and_then(|team| team.conducting_run());
	let target = match conductor {
		Some(id) => Expr::col("id").eq(Expr::value(id)),
		None => Expr::col("thread_id").eq(Expr::value(card)),
	};

	let row = native::query(
		&Query::select()
			.columns(["task_id", "id"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(target)
			.and_where(Expr::col("agent_id").eq(aidash_domain::tool::conductor::ID))
			.order_by(Alias::new("created_at"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	match row {
		Some(row) => Ok((row.try_get("task_id")?, row.try_get("id")?)),
		None if conductor.is_some() => Err(Error::NotFound("booked Conductor".into())),
		None => Ok((task, run)),
	}
}

/// Books the next event of `trigger` for the Task the Run works on.
pub(crate) async fn book(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	trigger: Uuid,
	task: Uuid,
	run: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let existing = DutyBookingRecord::objects()
		.filter(DutyBookingRecord::field_trigger_id().eq(trigger))
		.filter(DutyBookingRecord::field_run_id().eq(run))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	if !existing.is_empty() {
		return Ok(());
	}
	let row = DutyBookingRecord::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.thread(thread)
		.trigger(trigger)
		.task_id(task)
		.run_id(run)
		.created_at(now)
		.finish();
	DutyBookingRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Takes the oldest booking of `trigger` whose Run still waits, if any.
pub(crate) async fn take_booking(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
) -> Result<Option<(Uuid, Uuid)>> {
	let query =
		Query::select()
			.columns(["id", "task_id", "run_id"].map(Alias::new))
			.from(Alias::new("duty_bookings"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("trigger_id").eq(Expr::value(trigger)))
			.and_where(Expr::exists(
				Query::select()
					.expr(Expr::value(1_i32))
					.from(Alias::new("task_executions"))
					.and_where(
						Expr::col((Alias::new("task_executions"), Alias::new("id")))
							.equals((Alias::new("duty_bookings"), Alias::new("run_id"))),
					)
					.and_where(
						Expr::col((Alias::new("task_executions"), Alias::new("phase")))
							.is_not_in(["COMPLETED", "FAILED", "CANCELLED"]),
					)
					.to_owned(),
			))
			.order_by(Alias::new("created_at"), Order::Asc)
			.limit(1)
			.to_owned();
	let row = crate::database::lock_order::query_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyBookings,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		query,
		None,
	)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let id: Uuid = row.try_get("id")?;
	native::query(
		&Query::delete()
			.from_table(Alias::new("duty_bookings"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(Some((row.try_get("task_id")?, row.try_get("run_id")?)))
}

/// Wakes the Run an event was delivered to, as a finished child Task wakes
/// its parent: the activation is the Run's Thread event.
pub(crate) async fn wake(tx: &mut dyn TransactionExecutor, run: Uuid, event: Uuid) -> Result<()> {
	crate::apps::execution::models::RunInput::request_wake(tx, run, &format!("duty_event:{event}"))
		.await
}

/// What a Thread wait's activation names for a delivered event.
pub(crate) fn event_of_activation(reason: &str) -> Option<Uuid> {
	reason
		.strip_prefix("duty_event:")
		.and_then(|id| Uuid::parse_str(id).ok())
}

/// One webhook delivery as a trigger keeps it (#1011): the SHA-256 of its
/// body, which its signature covers, and the delivery id its sender named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Delivery {
	pub digest: String,
	pub id: Option<String>,
}

/// How long a trigger remembers the deliveries it accepted.
pub(crate) const DELIVERY_RETENTION_DAYS: i64 = 7;

/// The event an earlier delivery of the same body, or with the same delivery
/// id, recorded for `trigger`, if the trigger still remembers one.
pub(crate) async fn delivered(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	trigger: Uuid,
	delivery: &Delivery,
) -> Result<Option<DutyEvent>> {
	let mut same = Condition::any().add(Expr::col("digest").eq(delivery.digest.clone()));
	if let Some(id) = &delivery.id {
		same = same.add(Expr::col("delivery_id").eq(id.clone()));
	}
	let earlier: Option<(Uuid, Uuid, DateTime<Utc>)> = native::query_as(
		&Query::select()
			.columns(["event_id", "duty_id", "received_at"].map(Alias::new))
			.from(Alias::new("duty_deliveries"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("trigger_id").eq(Expr::value(trigger)))
			.cond_where(same)
			.order_by(Alias::new("received_at"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["event_id", "duty_id", "received_at"])
	.fetch_optional(&mut *tx)
	.await?;
	let Some((event, duty, received_at)) = earlier else {
		return Ok(None);
	};
	let recorded = DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_id().eq(event))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop();
	Ok(Some(match recorded {
		Some(row) => event_of(row)?,
		None => DutyEvent {
			id: event,
			duty_id: duty,
			trigger_id: trigger,
			seq: 0,
			source: EventSource::Webhook,
			topic: None,
			event_key: None,
			event_id: event,
			cause_task_id: None,
			cause_duty_id: None,
			chain_depth: 0,
			redelivered_from: None,
			attempts: 0,
			next_retry_at: None,
			received_at,
			payload: serde_json::Value::Null,
			payload_visible: true,
			outcome: EventOutcome::Skipped,
			reason: Some("a repeat of an earlier delivery".into()),
			task_id: None,
			router: None,
		},
	}))
}

/// Remembers a delivery with the event it recorded, in that event's
/// transaction, so a delivery that failed for now can be sent again.
pub(crate) async fn record_delivery(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &DutyEvent,
	delivery: &Delivery,
) -> Result<()> {
	native::query(
		&Query::insert()
			.into_table(Alias::new("duty_deliveries"))
			.columns(
				[
					"id",
					"tenant",
					"duty_id",
					"trigger_id",
					"digest",
					"delivery_id",
					"event_id",
					"received_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(Uuid::now_v7()),
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(event.duty_id),
				IntoValue::into_value(event.trigger_id),
				IntoValue::into_value(delivery.digest.clone()),
				IntoValue::into_value(delivery.id.clone()),
				IntoValue::into_value(event.id),
				IntoValue::into_value(event.received_at),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// Forgets, across Tenants, deliveries older than the retention, at most
/// `limit` per call. Returns how many went.
pub(crate) async fn forget_deliveries(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	before: DateTime<Utc>,
	limit: u64,
) -> Result<u64> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let deleted = native::query(
		&Query::delete()
			.from_table(Alias::new("duty_deliveries"))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("duty_deliveries"))
						.and_where(Expr::col("received_at").lt(Expr::value(before)))
						.order_by(Alias::new("received_at"), Order::Asc)
						.limit(limit)
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool.in_scope_with(outside, &scope))
	.await?;
	Ok(deleted.rows_affected())
}

/// The condition of a booking whose Run has ended or is gone.
fn booking_ended() -> SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col((Alias::new("task_executions"), Alias::new("id")))
					.equals((Alias::new("duty_bookings"), Alias::new("run_id"))),
			)
			.and_where(
				Expr::col((Alias::new("task_executions"), Alias::new("phase"))).is_not_in([
					"COMPLETED",
					"FAILED",
					"CANCELLED",
				]),
			)
			.to_owned(),
	)
	.not()
}

/// Drops, across Tenants, bookings whose Run ended (#1011): no event can be
/// delivered to them any more. At most `limit` per call; returns how many.
pub(crate) async fn forget_ended_bookings(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	limit: u64,
) -> Result<u64> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let deleted = native::query(
		&Query::delete()
			.from_table(Alias::new("duty_bookings"))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("duty_bookings"))
						.and_where(booking_ended())
						.order_by(Alias::new("created_at"), Order::Asc)
						.limit(limit)
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool.in_scope_with(outside, &scope))
	.await?;
	Ok(deleted.rows_affected())
}

/// Drops every booking of a Duty's triggers (#1011): when a successor takes
/// the Duty over, no Run acting for the departed Requester gets its events.
pub(crate) async fn drop_bookings(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new("duty_bookings"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(
				Expr::col("trigger_id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("duty_triggers"))
						.and_where(Expr::col("tenant").eq(tenant.to_owned()))
						.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new("duty_plan_waits"))
			.value(Alias::new("released_at"), Utc::now())
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// Locks the waits that an event of `duty` may resolve, before the event starts
/// work: starting work takes locks that come after them.
pub(crate) async fn lock_open_waits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<()> {
	// orm-query-exception: takes row locks
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("duty_plan_waits"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.and_where(Expr::col("event_id").is_null())
		.and_where(Expr::col("released_at").is_null())
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	crate::database::lock_order::query_all(
		tx,
		crate::database::lock_order::LockResource::DutyPlanWaits,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
		None,
		None,
	)
	.await?;
	Ok(())
}

/// The last event recorded for the Duty; 0 without one. Whoever records an event
/// holds the Duty's row, so a later one has a higher number.
pub(crate) async fn last_seq(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<i64> {
	let last: Option<i64> = native::query_scalar(
		// orm-query-exception: reads one column of the newest row
		&Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new("duty_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.order_by(Alias::new("seq"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(last.unwrap_or_default())
}

/// Independent of the work-delivery booking. One matching event can resolve
/// several Root Tasks' observations in the same transaction.
pub(crate) async fn fanout_observation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &DutyEvent,
) -> Result<()> {
	if matches!(event.outcome, EventOutcome::Failed) || !event.payload_visible {
		return Ok(());
	}
	// orm-query-exception: the caller holds the row, and only this column may change
	native::query(
		&Query::update()
			.table(Alias::new("duty_events"))
			.value(Alias::new("observed_at"), Utc::now())
			.and_where(Expr::col("id").eq(Expr::value(event.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	answer_waits(tx, tenant, event, None).await?;
	Ok(())
}

/// Gives the event to the waits it matches, or to `only` that one, and wakes their
/// Runs. Whether any took it.
pub(crate) async fn answer_waits(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &DutyEvent,
	only: Option<Uuid>,
) -> Result<bool> {
	if matches!(event.outcome, EventOutcome::Failed) || !event.payload_visible {
		return Ok(false);
	}
	// A result carries its Duty's id as its trigger, as a Watcher's event does. A
	// plan that waits for the Watcher did not ask for results (#1659).
	let triggers = if event.source.is_work_result() {
		vec![ANY_TRIGGER]
	} else {
		vec![event.trigger_id, ANY_TRIGGER]
	};
	let requester: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("requester"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(event.duty_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(requester) = requester else {
		return Ok(false);
	};
	let mut query = Query::select()
		.columns(["id", "run_id", "matches"].map(Alias::new))
		.from(Alias::new("duty_plan_waits"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("requester").eq(Expr::value(&requester)))
		.and_where(Expr::col("duty_id").eq(Expr::value(event.duty_id)))
		.and_where(Expr::col("trigger_id").is_in(triggers.into_iter().map(Expr::value)))
		.and_where(
			Expr::col("after_seq")
				.is_null()
				.or(Expr::col("after_seq").lt(event.seq)),
		)
		.and_where(Expr::col("event_id").is_null())
		.and_where(Expr::col("released_at").is_null())
		.and_where(
			Expr::col("root_task_id").in_subquery(
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("status").eq(Expr::value("RUNNING")))
					.to_owned(),
			),
		)
		.order_by(Alias::new("run_id"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	if let Some(wait) = only {
		query.and_where(Expr::col("id").eq(Expr::value(wait)));
	}
	// Delivering the event may have started work already, which ranks later
	// (ADR 0256). A busy wait then undoes this pass, and the next one tries again.
	let all = [crate::database::lock_order::LockKey::All];
	let behavior = crate::database::lock_order::late_in(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyPlanWaits,
		&all,
	)
	.await?;
	let waits = crate::database::lock_order::query_all(
		&mut *tx,
		crate::database::lock_order::LockResource::DutyPlanWaits,
		all.into(),
		crate::database::lock_order::LockMode::Update,
		behavior,
		query,
		None,
		None,
	)
	.await?;
	let mut matched = Vec::new();
	let mut woken = std::collections::BTreeSet::<Uuid>::new();
	for wait in waits {
		let pattern: serde_json::Value = wait.try_get("matches")?;
		if !pattern.as_object().is_some_and(|requested| {
			requested
				.iter()
				.all(|(key, expected)| event.payload.get(key) == Some(expected))
		}) {
			continue;
		}
		matched.push(wait.try_get::<Uuid>("id")?);
		woken.insert(wait.try_get("run_id")?);
	}
	if !matched.is_empty() {
		native::query(&fanout_waits_update(&matched, event.id).to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await?;
	}
	for run in woken {
		wake(&mut *tx, run, event.id).await?;
	}
	Ok(!matched.is_empty())
}

/// The Root Tasks that currently run, as a subquery.
fn running_root_tasks() -> reinhardt::query::SelectStatement {
	// orm-query-exception: used as a subquery
	Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("status").eq(Expr::value("RUNNING")))
		.to_owned()
}

/// Waits a document wrote that nobody compared yet with the events delivered while it
/// was being applied, as `(tenant, duty, wait)`, across Tenants from past the wait
/// `after`. One whose Root Task does not run takes no event now.
pub(crate) async fn waits_behind(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	after: Option<Uuid>,
	limit: u64,
) -> Result<Vec<(String, Uuid, Uuid)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	// orm-query-exception: filters by a subquery on another table
	let mut behind = Query::select();
	behind
		.columns(["tenant", "duty_id", "id"].map(Alias::new))
		.from(Alias::new("duty_plan_waits"))
		.and_where(Expr::col("after_seq").is_not_null())
		.and_where(Expr::col("caught_up_at").is_null())
		.and_where(Expr::col("event_id").is_null())
		.and_where(Expr::col("released_at").is_null())
		.and_where(Expr::col("root_task_id").in_subquery(running_root_tasks()))
		.order_by(Alias::new("id"), Order::Asc)
		.limit(limit);
	if let Some(after) = after {
		behind.and_where(Expr::col("id").gt(Expr::value(after)));
	}
	native::query_as(&behind.to_string(PostgresQueryBuilder))
		.columns(&["tenant", "duty_id", "id"])
		.fetch_all(pool.in_scope_with(outside, &scope))
		.await
}

/// Reads an uncaught-up wait whose Root Task is still running, as `(requester, after_seq)`.
pub(crate) async fn behind_wait(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	wait: Uuid,
) -> Result<Option<(String, i64)>> {
	// orm-query-exception: filters by a subquery on another table
	native::query_as(
		&Query::select()
			.columns(["requester", "after_seq"].map(Alias::new))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(wait)))
			.and_where(Expr::col("after_seq").is_not_null())
			.and_where(Expr::col("caught_up_at").is_null())
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("root_task_id").in_subquery(running_root_tasks()))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["requester", "after_seq"])
	.fetch_optional(tx)
	.await
}

/// Visible, non-failed events of `duty` after `after_seq` that already went through
/// observation fan-out, ordered by `seq`.
pub(crate) async fn observed_events_after(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	after_seq: i64,
) -> Result<Vec<DutyEvent>> {
	let rows = DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty))
		.filter(DutyEventRecord::field_seq().gt(after_seq))
		.filter(DutyEventRecord::field_observed_at().is_not_null())
		.filter(DutyEventRecord::field_payload_visible().eq(true))
		.order_by(&["seq"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	let mut events = Vec::with_capacity(rows.len());
	for row in rows {
		let event = event_of(row)?;
		if !matches!(event.outcome, EventOutcome::Failed) && event.payload_visible {
			events.push(event);
		}
	}
	Ok(events)
}

/// Atomically claims one catch-up pass for `wait` while its Root Task runs and
/// nothing has resolved or released it.
pub(crate) async fn claim_wait_catch_up(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	wait: Uuid,
) -> Result<Option<i64>> {
	// orm-query-exception: claims one catch-up pass without undoing a concurrent release
	native::query_scalar(
		&Query::update()
			.table(Alias::new("duty_plan_waits"))
			.value(Alias::new("caught_up_at"), Utc::now())
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(wait)))
			.and_where(Expr::col("after_seq").is_not_null())
			.and_where(Expr::col("caught_up_at").is_null())
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("root_task_id").in_subquery(running_root_tasks()))
			.returning([Alias::new("after_seq")])
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Remove ended waits from delivery and stop only a Duty created for plan observations.
pub(crate) async fn finish_plan_observations(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
) -> Result<()> {
	use crate::apps::workspaces::models::duty_plan_waits::DutyPlanWait;

	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let rows = pool
		.scoped_with(outside, &scope, async |tx| {
			let active = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("status").is_not_in([
					"COMPLETED",
					"FAILED",
					"CANCELLED",
					"ABANDONED",
				]))
				.to_owned();
			native::query(
				&Query::update()
					.table(Alias::new("duty_plan_waits"))
					.value(Alias::new("released_at"), Utc::now())
					.and_where(Expr::col("released_at").is_null())
					.and_where(Expr::col("event_id").is_null())
					.and_where(Expr::col("root_task_id").not_in_subquery(active))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			native::query(
				&Query::select()
					.distinct()
					.columns(["tenant", "duty_id"].map(Alias::new))
					.from_as(Alias::new("duty_plan_waits"), Alias::new("candidate"))
					.and_where(Expr::col("observation_only").eq(true))
					.and_where(
						Expr::exists(
							Query::select()
								.expr(Expr::value(1))
								.from_as(Alias::new("duty_plan_waits"), Alias::new("pending"))
								.and_where(
									Expr::col(("pending", "duty_id"))
										.equals(("candidate", "duty_id")),
								)
								.and_where(Expr::col(("pending", "event_id")).is_null())
								.and_where(Expr::col(("pending", "released_at")).is_null())
								.to_owned(),
						)
						.not(),
					)
					.limit(100)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **tx)
			.await
		})
		.await?;
	for row in rows {
		let tenant: String = row.try_get("tenant")?;
		let duty_id: Uuid = row.try_get("duty_id")?;
		let scope = TenancyScope::tenant(&tenant)?;
		pool.atomic_with(outside, &scope, async |tx| {
			let duty = super::duties::load(tx, &tenant, duty_id, true).await?;
			let waits = DutyPlanWait::objects()
				.filter(DutyPlanWait::field_duty_id().eq(duty_id))
				.all_with_executor(tx)
				.await
				.map_err(framework)?;
			if waits
				.iter()
				.any(|wait| wait.event_id.is_none() && wait.released_at.is_none())
			{
				return Ok(());
			}
			if let Some(mut duty) = duty
				&& duty.halt.is_none()
				&& waits
					.iter()
					.any(|wait| wait.observation_only && wait.requester == duty.requester)
			{
				let now = Utc::now();
				duty.stop(aidash_domain::duties::Halt::Paused, now);
				duty.halt_reason = Some("The last Task Plan observation ended.".into());
				duty.updated_at = now;
				super::duties::save(tx, &tenant, &duty).await?;
			}
			native::query(
				&Query::update()
					.table(Alias::new("duty_plan_waits"))
					.value(Alias::new("observation_only"), false)
					.and_where(Expr::col("duty_id").eq(Expr::value(duty_id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(tx)
			.await?;
			Ok(())
		})
		.await?;
	}
	Ok(())
}

const DELETIONS: &str = "duty_webhook_secret_deletions";

fn fanout_waits_update(ids: &[Uuid], event_id: Uuid) -> reinhardt::query::UpdateStatement {
	Query::update()
		.table(Alias::new("duty_plan_waits"))
		.value(Alias::new("event_id"), event_id)
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.to_owned()
}

fn queue_webhook_deletions_insert(
	rows: &[(&str, Uuid)],
	due_at: DateTime<Utc>,
) -> Option<reinhardt::query::InsertStatement> {
	if rows.is_empty() {
		return None;
	}
	let mut insert = Query::insert();
	insert
		.into_table(Alias::new(DELETIONS))
		.columns(["tenant", "id", "due_at"].map(Alias::new));
	for (tenant, id) in rows {
		insert.values_panic([
			IntoValue::into_value((*tenant).to_owned()),
			IntoValue::into_value(*id),
			IntoValue::into_value(due_at),
		]);
	}
	Some(insert)
}

fn claim_deletions_update(
	ids: &[Uuid],
	next_due_at: DateTime<Utc>,
) -> reinhardt::query::UpdateStatement {
	Query::update()
		.table(Alias::new(DELETIONS))
		.value_expr(Alias::new("due_at"), Expr::value(next_due_at))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.to_owned()
}

/// Only managed webhooks publish a version. The worker deleting a Duty
/// has no broker, so the server must recover that key after commit.
async fn delete_webhook_secret(
	tx: &mut dyn TransactionExecutor,
	webhook: &DutyTriggerRecord,
) -> Result<()> {
	if webhook.webhook_secret_version.is_none() {
		crate::apps::identity::repositories::secret_store::PostgresStore::delete_webhook(
			tx, webhook.id,
		)
		.await?;
		return Ok(());
	}
	if let Some(insert) =
		queue_webhook_deletions_insert(&[(webhook.tenant.as_str(), webhook.id)], Utc::now())
	{
		let (sql, values) = insert.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(())
}

pub(crate) struct WebhookDeletion {
	pub tenant: String,
	pub id: Uuid,
}
crate::native_record!(WebhookDeletion { tenant, id });

/// A crash after the broker removes the resource is safe: deleting a missing
/// resource succeeds. Lease a bounded batch in one bulk update without holding
/// locks across per-row queries or external I/O.
pub(crate) async fn claim_deletions(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	now: DateTime<Utc>,
) -> Result<Vec<WebhookDeletion>> {
	// DutyTicks is a read-only discovery scope. Leasing a cleanup job
	// requires a writable transaction across Tenants.
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SecretStoreRecovery);
	pool.atomic_with(outside, &scope, async |tx| {
		let jobs: Vec<WebhookDeletion> = crate::database::lock_order::queries::query_all_as(
			&mut *tx,
			crate::database::lock_order::LockResource::DutyWebhookSecretDeletions,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::SkipLocked),
			Query::select()
				.columns(["tenant", "id"].map(Alias::new))
				.from(Alias::new(DELETIONS))
				.and_where(Expr::col("due_at").lte(Expr::value(now)))
				.order_by("due_at", Order::Asc)
				.order_by("id", Order::Asc)
				.limit(16)
				.to_owned(),
			Some("id"),
		)
		.await?;
		if !jobs.is_empty() {
			let ids: Vec<Uuid> = jobs.iter().map(|job| job.id).collect();
			native::query(
				&claim_deletions_update(&ids, now + chrono::Duration::seconds(60))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
		}
		Ok(jobs)
	})
	.await
}

pub(crate) async fn finish_deletion(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	job: WebhookDeletion,
) -> Result<()> {
	let scope = TenancyScope::tenant(&job.tenant)?;
	native::query(
		&Query::delete()
			.from_table(Alias::new(DELETIONS))
			.and_where(Expr::col("tenant").eq(job.tenant))
			.and_where(Expr::col("id").eq(Expr::value(job.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool.in_scope_with(outside, &scope))
	.await?;
	Ok(())
}

#[cfg(test)]
pub(crate) mod test_hooks {
	use std::collections::HashMap;
	use std::sync::{LazyLock, Mutex};
	use tokio::sync::oneshot;

	#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
	pub(crate) enum Point {
		BeforeSecondSelect,
		AfterSecondSelect,
		AfterTriggerInsert,
	}

	type Key = (Point, String, String, String);

	struct Gate {
		entered: oneshot::Sender<()>,
		proceed: oneshot::Receiver<()>,
	}

	static GATES: LazyLock<Mutex<HashMap<Key, Gate>>> = LazyLock::new(Default::default);

	pub(crate) struct PauseGuard {
		key: Key,
		entered: Option<oneshot::Receiver<()>>,
		proceed: Option<oneshot::Sender<()>>,
	}

	impl PauseGuard {
		pub(crate) fn arm(point: Point, tenant: &str, node: &str, collection: &str) -> Self {
			let key = (
				point,
				tenant.to_owned(),
				node.to_owned(),
				collection.to_owned(),
			);
			let (entered_tx, entered_rx) = oneshot::channel();
			let (proceed_tx, proceed_rx) = oneshot::channel();
			GATES
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.insert(
					key.clone(),
					Gate {
						entered: entered_tx,
						proceed: proceed_rx,
					},
				);
			Self {
				key,
				entered: Some(entered_rx),
				proceed: Some(proceed_tx),
			}
		}

		pub(crate) async fn arrived(&mut self) {
			if let Some(rx) = self.entered.take() {
				let _ = rx.await;
			}
		}

		pub(crate) fn release(mut self) {
			GATES
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.remove(&self.key);
			if let Some(tx) = self.proceed.take() {
				let _ = tx.send(());
			}
		}
	}

	impl Drop for PauseGuard {
		fn drop(&mut self) {
			GATES
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.remove(&self.key);
			if let Some(tx) = self.proceed.take() {
				let _ = tx.send(());
			}
		}
	}

	pub(crate) async fn pause(point: Point, tenant: &str, node: &str, collection: &str) {
		let key = (
			point,
			tenant.to_owned(),
			node.to_owned(),
			collection.to_owned(),
		);
		let gate = GATES
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.remove(&key);
		if let Some(gate) = gate {
			let _ = gate.entered.send(());
			let _ = gate.proceed.await;
		}
	}
}

#[cfg(test)]
#[path = "duty_events/tests.rs"]
mod tests;
