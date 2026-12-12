//! Duty Triggers other than the clock, the events they bring and the bookings
//! a Task makes for the next event of a trigger (#1011, ADR 0142).
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::duties::events::{DutyEvent, DutyTrigger, EventOutcome, TriggerKind};
use chrono::{DateTime, Utc};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoValue, JoinType, LockBehavior, LockType, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

use crate::apps::workspaces::models::{DutyBookingRecord, DutyEventRecord, DutyTriggerRecord};
use crate::database::native::{self, Pool};
use crate::{Error, Result};

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

fn trigger_of(row: DutyTriggerRecord) -> Result<DutyTrigger> {
	let kind = match (row.kind.as_str(), row.source_duty_id, row.from_node) {
		("webhook", None, None) => TriggerKind::Webhook,
		("duty_completed", Some(source_duty_id), None) => {
			TriggerKind::DutyCompleted { source_duty_id }
		}
		("node_event", None, from_node) => TriggerKind::NodeEvent { from_node },
		_ => return Err(Error::Invalid("invalid Duty Trigger row".into())),
	};
	Ok(DutyTrigger {
		id: row.id,
		duty_id: row.duty_id,
		kind,
		created_at: row.created_at,
		created_by: row.created_by,
	})
}

fn event_of(row: DutyEventRecord) -> Result<DutyEvent> {
	Ok(DutyEvent {
		id: row.id,
		duty_id: row.duty_id,
		trigger_id: row.trigger_id,
		received_at: row.received_at,
		payload: row.payload.0,
		outcome: EventOutcome::parse(&row.outcome)?,
		reason: row.reason,
		task_id: row.task_id,
		router: row
			.router
			.map(|router| serde_json::from_value(router.0))
			.transpose()?,
	})
}

pub(crate) async fn insert_trigger(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	trigger: &DutyTrigger,
) -> Result<()> {
	let (source, from_node) = match &trigger.kind {
		TriggerKind::Webhook => (None, None),
		TriggerKind::DutyCompleted { source_duty_id } => (Some(*source_duty_id), None),
		TriggerKind::NodeEvent { from_node } => (None, from_node.clone()),
		TriggerKind::Watcher => {
			return Err(Error::Invalid(
				"a Watcher is part of its Duty, not a trigger row".into(),
			));
		}
	};
	let row = DutyTriggerRecord::build()
		.id(trigger.id)
		.tenant(tenant.to_owned())
		.thread_id(thread)
		.duty_id(trigger.duty_id)
		.kind(trigger.kind.as_str().to_owned())
		.source_duty_id(source)
		.from_node(from_node)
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
	DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_duty_id().eq(duty))
		.filter(DutyTriggerRecord::field_id().eq(trigger))
		.filter(DutyTriggerRecord::field_kind().eq("webhook"))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| {
			let version = row.webhook_secret_version.clone();
			trigger_of(row).map(|trigger| (trigger, version))
		})
		.transpose()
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
	let webhooks = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_duty_id().eq(duty))
		.filter(DutyTriggerRecord::field_kind().eq("webhook"))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;
	for webhook in webhooks {
		delete_webhook_secret(tx, &webhook).await?;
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
	let row = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_duty_id().eq(duty))
		.filter(DutyTriggerRecord::field_id().eq(trigger))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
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
	pool: &Pool,
	trigger: Uuid,
) -> Result<Option<(String, DutyTrigger, Option<String>)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let rows = DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_id().eq(trigger))
		.all_with_executor(&mut *pool.begin(&scope).await?)
		.await
		.map_err(framework)?;
	rows.into_iter()
		.next()
		.map(|row| {
			let tenant = row.tenant.clone();
			let version = row.webhook_secret_version.clone();
			trigger_of(row).map(|trigger| (tenant, trigger, version))
		})
		.transpose()
}

/// The `duty_completed` triggers whose source is `duty`.
pub(crate) async fn triggers_on_completion(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<DutyTrigger>> {
	DutyTriggerRecord::objects()
		.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyTriggerRecord::field_source_duty_id().eq(Some(duty)))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(trigger_of)
		.collect()
}

/// Enqueues an event as part of the transaction settling its tick or script.
/// Watcher events name the Duty itself, so they have no trigger foreign key.
pub(crate) async fn enqueue(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	trigger: Option<Uuid>,
	received_at: DateTime<Utc>,
	payload: Value,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("duty_pending_events"))
		.columns(
			[
				"id",
				"tenant",
				"duty_id",
				"trigger_id",
				"received_at",
				"payload",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(Uuid::now_v7()),
			IntoValue::into_value(tenant),
			IntoValue::into_value(duty),
			IntoValue::into_value(trigger),
			IntoValue::into_value(received_at),
			IntoValue::into_value(payload),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(crate) struct PendingEvent {
	pub tenant: String,
	pub id: Uuid,
	pub duty_id: Uuid,
	pub trigger_id: Option<Uuid>,
	pub source_duty_id: Option<Uuid>,
	pub received_at: DateTime<Utc>,
	pub payload: Value,
}

crate::native_record!(PendingEvent {
	tenant,
	id,
	duty_id,
	trigger_id,
	source_duty_id,
	received_at,
	payload,
});

/// Pages through pending events across Tenants in the order they were queued.
pub(crate) async fn pending(
	pool: &Pool,
	after: Option<Uuid>,
	limit: u64,
) -> Result<Vec<PendingEvent>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let pending = Alias::new("duty_pending_events");
	let triggers = Alias::new("duty_triggers");
	let id = (pending.clone(), Alias::new("id"));
	let mut query = Query::select();
	query
		.columns(
			[
				"tenant",
				"id",
				"duty_id",
				"trigger_id",
				"received_at",
				"payload",
			]
			.map(|column| (pending.clone(), Alias::new(column))),
		)
		.column((triggers.clone(), Alias::new("source_duty_id")))
		.from(pending.clone())
		.join(
			JoinType::LeftJoin,
			triggers.clone(),
			Condition::all()
				.add(
					Expr::col((triggers.clone(), Alias::new("id")))
						.equals((pending.clone(), Alias::new("trigger_id"))),
				)
				.add(
					Expr::col((triggers, Alias::new("tenant")))
						.equals((pending, Alias::new("tenant"))),
				),
		)
		.order_by(id.clone(), Order::Asc)
		.limit(limit);
	if let Some(after) = after {
		query.and_where(Expr::col(id).gt(Expr::value(after)));
	}
	native::query_as(&query.to_string(PostgresQueryBuilder))
		.fetch_all(pool.in_scope(&scope))
		.await
}

/// Claims a pending event before applying it. The deletion commits with the
/// event receipt and any Task changes; a rollback makes it pending again.
pub(crate) async fn take_pending(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<bool> {
	let result = native::query(
		&Query::delete()
			.from_table(Alias::new("duty_pending_events"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(result.rows_affected() > 0)
}

pub(crate) async fn insert_event(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	event: &DutyEvent,
	run: Option<Uuid>,
) -> Result<()> {
	let row = DutyEventRecord::build()
		.id(event.id)
		.tenant(tenant.to_owned())
		.thread_id(thread)
		.duty_id(event.duty_id)
		.trigger_id(event.trigger_id)
		.received_at(event.received_at)
		.payload(reinhardt::db::orm::Json(event.payload.clone()))
		.outcome(event.outcome.as_str().to_owned())
		.reason(event.reason.clone())
		.task_id(event.task_id)
		.run_id(run)
		.router(
			event
				.router
				.as_ref()
				.map(|router| serde_json::to_value(router).map(reinhardt::db::orm::Json))
				.transpose()?,
		)
		.finish();
	DutyEventRecord::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// The latest events of a Duty, newest first.
pub(crate) async fn events(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
	limit: u32,
) -> Result<Vec<DutyEvent>> {
	DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_duty_id().eq(duty))
		.order_by(&["-received_at", "-id"])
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
	let kind: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("kind"))
			.from(Alias::new("duty_triggers"))
			.and_where(Expr::col("id").eq(Expr::value(row.trigger_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	// A Watcher's events name their Duty as the trigger (#1011 D3).
	let watcher = row.trigger_id == row.duty_id;
	let kind = kind.unwrap_or_else(|| {
		if watcher {
			"watcher".into()
		} else {
			String::new()
		}
	});
	Ok(Some((event_of(row)?, kind)))
}

/// One event of the Tenant and the kind of trigger that brought it, for its
/// Router's decision. A Watcher's events name their Duty as the trigger; an
/// event whose trigger was removed since reads as a webhook's.
pub(crate) async fn find(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<(DutyEvent, TriggerKind)>> {
	let Some(row) = DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
	else {
		return Ok(None);
	};
	let kind = if row.trigger_id == row.duty_id {
		TriggerKind::Watcher
	} else {
		DutyTriggerRecord::objects()
			.filter(DutyTriggerRecord::field_tenant().eq(tenant.to_owned()))
			.filter(DutyTriggerRecord::field_id().eq(row.trigger_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?
			.pop()
			.map(trigger_of)
			.transpose()?
			.map_or(TriggerKind::Webhook, |trigger| trigger.kind)
	};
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
	let Some(mut row) = DutyEventRecord::objects()
		.filter(DutyEventRecord::field_tenant().eq(tenant.to_owned()))
		.filter(DutyEventRecord::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
	else {
		return Ok(());
	};
	row.outcome = outcome.as_str().to_owned();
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
	let card = Query::select()
		.expr(Expr::cust("COALESCE(card_thread_id, id)"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_owned();
	let row = native::query(
		&Query::select()
			.columns(["task_id", "id"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("thread_id").in_subquery(card))
			.and_where(Expr::col("agent_id").eq(aidash_domain::tool::conductor::ID))
			.order_by(Alias::new("created_at"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	match row {
		Some(row) => Ok((row.try_get("task_id")?, row.try_get("id")?)),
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
		.thread_id(thread)
		.trigger_id(trigger)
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
	let row = native::query(
		&Query::select()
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
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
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
			received_at,
			payload: serde_json::Value::Null,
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
	.execute(pool.in_scope(&scope))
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
pub(crate) async fn forget_ended_bookings(pool: &Pool, limit: u64) -> Result<u64> {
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
	.execute(pool.in_scope(&scope))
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

/// Independent of the work-delivery booking. One matching event can resolve
/// several Root Tasks' observations in the same transaction.
pub(crate) async fn fanout_observation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	event: &DutyEvent,
) -> Result<()> {
	if matches!(event.outcome, EventOutcome::Failed) {
		return Ok(());
	}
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
		return Ok(());
	};
	let waits = native::query(
		&Query::select()
			.columns(["id", "run_id", "matches"].map(Alias::new))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("requester").eq(Expr::value(&requester)))
			.and_where(Expr::col("duty_id").eq(Expr::value(event.duty_id)))
			.and_where(Expr::col("trigger_id").eq(Expr::value(event.trigger_id)))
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
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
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
		let id: Uuid = wait.try_get("id")?;
		native::query(
			&Query::update()
				.table(Alias::new("duty_plan_waits"))
				.value(Alias::new("event_id"), event.id)
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		woken.insert(wait.try_get("run_id")?);
	}
	for run in woken {
		wake(&mut *tx, run, event.id).await?;
	}
	Ok(())
}

/// Remove ended waits from delivery and stop only a Duty created for plan observations.
pub(crate) async fn finish_plan_observations(pool: &Pool) -> Result<()> {
	use crate::apps::workspaces::models::duty_plan_waits::DutyPlanWait;

	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let mut tx = pool.begin(&scope).await?;
	let active = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("status").is_not_in(["COMPLETED", "FAILED", "CANCELLED", "ABANDONED"]))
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
	.execute(&mut *tx)
	.await?;
	let rows = native::query(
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
							Expr::col(("pending", "duty_id")).equals(("candidate", "duty_id")),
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
	.fetch_all(&mut *tx)
	.await?;
	tx.commit().await?;
	for row in rows {
		let tenant: String = row.try_get("tenant")?;
		let duty_id: Uuid = row.try_get("duty_id")?;
		let scope = TenancyScope::tenant(&tenant)?;
		pool.atomic(&scope, async |tx| {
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
	let (sql, values) = Query::insert()
		.into_table(Alias::new(DELETIONS))
		.columns(["tenant", "id", "due_at"].map(Alias::new))
		.values_panic([
			IntoValue::into_value(webhook.tenant.clone()),
			IntoValue::into_value(webhook.id),
			IntoValue::into_value(Utc::now()),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(crate) struct WebhookDeletion {
	pub tenant: String,
	pub id: Uuid,
}
crate::native_record!(WebhookDeletion { tenant, id });

/// A crash after the broker removes the resource is safe: deleting a missing
/// resource succeeds. Lease a bounded batch without holding locks across I/O.
pub(crate) async fn claim_deletions(
	pool: &Pool,
	now: DateTime<Utc>,
) -> Result<Vec<WebhookDeletion>> {
	// DutyTicks is a read-only discovery scope. Leasing a cleanup job
	// requires a writable transaction across Tenants.
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SecretStoreRecovery);
	pool.atomic(&scope, async |tx| {
		let jobs: Vec<WebhookDeletion> = native::query_as(
			&Query::select()
				.columns(["tenant", "id"].map(Alias::new))
				.from(Alias::new(DELETIONS))
				.and_where(Expr::col("due_at").lte(Expr::value(now)))
				.order_by("due_at", Order::Asc)
				.order_by("id", Order::Asc)
				.limit(16)
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::SkipLocked)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for job in &jobs {
			native::query(
				&Query::update()
					.table(Alias::new(DELETIONS))
					.value_expr(
						Alias::new("due_at"),
						Expr::value(now + chrono::Duration::seconds(60)),
					)
					.and_where(Expr::col("id").eq(Expr::value(job.id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
		}
		Ok(jobs)
	})
	.await
}

pub(crate) async fn finish_deletion(pool: &Pool, job: WebhookDeletion) -> Result<()> {
	let scope = TenancyScope::tenant(&job.tenant)?;
	native::query(
		&Query::delete()
			.from_table(Alias::new(DELETIONS))
			.and_where(Expr::col("tenant").eq(job.tenant))
			.and_where(Expr::col("id").eq(Expr::value(job.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool.in_scope(&scope))
	.await?;
	Ok(())
}
