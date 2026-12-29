//! Replay pages use the event sequence as their cursor. Every Frame is
//! projected under the current reader's lease, including historical members.
#[cfg(test)]
mod tests;
mod work_queues;

pub(crate) use work_queues::{
	filter_current_queues, filter_current_queues_for_card, record_queues,
};

use super::topology::{
	CardTopology, Conductor, NodeActivity, Participant, ParticipantActivity, State, TeamDocument,
};
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::{Event, Message, RunMetadata, Task, topology::Participant as Seat};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

const NODE_TASK_EVENTS: [&str; 7] = [
	"task.created",
	"task.claimed",
	"task.delegated",
	"task.updated",
	"task.completed",
	"task.failed",
	"task.abandoned",
];

fn event_task_id() -> Expr {
	Expr::cust("COALESCE(data #>> '{task,id}', data ->> 'task_id', data ->> 'id')")
}

/// Recover the last known change for visible Tasks that predate the row
/// timestamp. Several Tasks can share a Thread event stream.
pub(crate) async fn legacy_task_times(
	access: &mut Access,
	ids: Vec<Uuid>,
) -> Result<BTreeMap<Uuid, DateTime<Utc>>> {
	let mut times = BTreeMap::new();
	if ids.is_empty() {
		return Ok(times);
	}
	let sql = Query::select()
		.distinct_on([(Alias::new("tasks"), Alias::new("id"))])
		.expr_as(Expr::col(("tasks", "id")), Alias::new("task_id"))
		.expr_as(Expr::col(("events", "created_at")), Alias::new("at"))
		.from(Alias::new("events"))
		.inner_join(
			"tasks",
			Expr::col(("events", "thread_id"))
				.equals(("tasks", "thread_id"))
				.and(Expr::col(("events", "tenant")).equals(("tasks", "tenant"))),
		)
		.and_where(Expr::col(("tasks", "tenant")).eq(access.identity.tenant.clone()))
		.and_where(Expr::col(("tasks", "id")).is_in(ids.into_iter().map(Expr::value)))
		.and_where(Expr::col(("events", "kind")).is_in(NODE_TASK_EVENTS))
		.and_where(Expr::col(("events", "kind")).ne("task.created"))
		.and_where(event_task_id().eq(Expr::col(("tasks", "id")).cast_as("text")))
		.order_by(("tasks", "id"), Order::Asc)
		.order_by(("events", "sequence"), Order::Desc)
		.to_string(PostgresQueryBuilder);
	for row in crate::database::native::query(&sql)
		.fetch_all(&mut **access.tx)
		.await?
	{
		times.insert(row.try_get("task_id")?, row.try_get("at")?);
	}
	Ok(times)
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct HistoryQuery {
	pub cursor: Option<i64>,
	#[schemars(range(min = 1, max = 100))]
	pub limit: Option<u16>,
}
#[derive(Serialize, JsonSchema)]
pub(crate) struct HistoryPage {
	started_at: DateTime<Utc>,
	initial: CardTopology,
	events: Vec<Mark>,
	next_cursor: Option<String>,
}
#[derive(Serialize, JsonSchema)]
struct Mark {
	id: Uuid,
	at: DateTime<Utc>,
	kind: String,
	summary: String,
	request: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	proposed_document: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	changes: Option<serde_json::Value>,
	reasons: Vec<String>,
	snapshot: CardTopology,
}

async fn readable(access: &mut Access, thread: Uuid) -> Result<bool> {
	match access.allowed(thread, "thread.read").await {
		Ok(allowed) => Ok(allowed),
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

fn initial(conducted: bool) -> CardTopology {
	CardTopology {
		conducted,
		conductor: conducted.then(|| Conductor {
			model: None,
			state: State::Awake,
			goal: super::goals::Detail {
				goal: None,
				edits: vec![],
				verdicts: vec![],
				stopped: None,
			},
			cost_nanocredits: None,
		}),
		topology: None,
		task_plan: None,
		participants: vec![],
		duties: vec![],
		thread_ids: Default::default(),
		can_write: false,
		send_holds: vec![],
		can_lift_send_hold: false,
		work_queues: vec![],
		// A historical frame cannot recover a limit that has since changed.
		queue_limits: vec![],
		cleared_queue_revisions: Default::default(),
		rounds_cap: aidash_domain::topology::DEFAULT_MAX_ROUNDS as u32,
		unconfirmed: false,
		migrations: vec![],
		work_pieces: vec![],
		migration_mode: conducted.then_some(aidash_domain::topology::migration::Mode::Automatic),
	}
}
fn member_state(phase: &str, kind: &str) -> State {
	match phase {
		"FAILED" | "CANCELLED" => State::Failed,
		_ if kind == "human.requested" || kind.contains("approval") => State::WaitingOnPerson,
		"WAITING" | "COMPLETED" => State::Asleep,
		_ => State::Awake,
	}
}

async fn node_at(
	access: &mut Access,
	card: Uuid,
	topology: &Event,
	position: (i64, DateTime<Utc>),
	seat: &str,
	node: &str,
	unique_target: bool,
) -> Result<NodeActivity> {
	let (sequence, at) = position;
	let inactive = NodeActivity {
		state: State::Asleep,
		result: None,
	};
	let scoped_threads = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(
			Expr::col("id")
				.eq(Expr::value(card))
				.or(Expr::col("card_thread_id").eq(Expr::value(card))),
		)
		.to_owned();
	let handoff: Option<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").in_subquery(scoped_threads.clone()))
			.and_where(Expr::col("kind").eq("topology.node_handoff"))
			.and_where(Expr::cust("data ->> 'revision'").eq(topology.data["revision"].to_string()))
			.and_where(Expr::cust("data ->> 'seat'").eq(seat))
			.and_where(Expr::col("sequence").lte(sequence))
			.order_by(Alias::new("sequence"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("tasks"))
		.and_where(Expr::col("thread_id").in_subquery(scoped_threads))
		.and_where(Expr::cust("node_handoff -> 'path' ->> -1").eq(node))
		.and_where(Expr::col("created_at").lte(Expr::value(at)));
	// The receiving Node runs a handed-over Task, so on this Node it stays
	// open until it reports back: a recorded hand-over is the seat's wake.
	let handed_over = handoff.is_some();
	if let Some(handoff) = handoff {
		if !access.event_visible(&handoff).await? {
			return Ok(inactive);
		}
		let task_id: Uuid = serde_json::from_value(handoff.data["task_id"].clone())?;
		query.and_where(Expr::col("id").eq(Expr::value(task_id)));
	} else if unique_target {
		// Older handoffs recorded the target on the Task. Attribute them only
		// when the historical Topology names a single seat for that target.
		query.and_where(Expr::col("created_at").gte(Expr::value(topology.created_at)));
	} else {
		return Ok(inactive);
	}
	let task: Option<Task> = crate::database::query_as(
		&query
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(task) = task else {
		return Ok(inactive);
	};
	if !access.task_visible(&task).await? {
		return Ok(inactive);
	}
	let event: Option<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
			.and_where(Expr::col("kind").is_in(NODE_TASK_EVENTS))
			.and_where(event_task_id().eq(task.id.to_string()))
			.and_where(Expr::col("sequence").lte(sequence))
			.order_by(Alias::new("sequence"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let awake_by_handoff = NodeActivity {
		state: State::Awake,
		result: None,
	};
	let Some(event) = event else {
		return Ok(if handed_over {
			awake_by_handoff
		} else {
			inactive
		});
	};
	if !access.event_visible(&event).await? {
		return Ok(inactive);
	}
	let state = match event.kind.as_str() {
		"task.failed" | "task.abandoned" => State::Failed,
		"task.claimed" | "task.delegated" => State::Awake,
		_ => match event.data["status"].as_str() {
			Some("CLAIMED" | "RUNNING") => State::Awake,
			Some("FAILED" | "CANCELLED" | "ABANDONED") => State::Failed,
			Some("OPEN") | None if handed_over && event.kind != "task.completed" => State::Awake,
			_ => State::Asleep,
		},
	};
	let mut result = None;
	if let Some(message_id) = event.data["message_id"]
		.as_str()
		.and_then(|id| id.parse::<Uuid>().ok())
	{
		let message: Option<Message> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("messages"))
				.and_where(Expr::col("id").eq(Expr::value(message_id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
				.and_where(Expr::cust("completion ->> 'task_id'").eq(task.id.to_string()))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		if let Some(message) = message
			&& access.message_visible(&message).await?
		{
			result = Some(message.content);
		}
	}
	Ok(NodeActivity { state, result })
}

async fn frame(
	access: &mut Access,
	id: Uuid,
	sequence: i64,
	at: DateTime<Utc>,
	conducted: bool,
	queue_cache: &mut work_queues::ReplayCache,
) -> Result<CardTopology> {
	let mut frame = initial(conducted);
	if let Some(conductor) = &mut frame.conductor {
		let mut roots = Query::select();
		roots
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(id)))
			.and_where(Expr::col("parent_id").is_null());
		if sequence == 0 {
			roots.order_by(Alias::new("created_at"), Order::Asc);
		} else {
			roots
				.and_where(Expr::col("created_at").lte(Expr::value(at)))
				.order_by(Alias::new("created_at"), Order::Desc);
		}
		let root: Option<aidash_domain::Task> =
			crate::database::query_as(&roots.limit(1).to_string(PostgresQueryBuilder))
				.fetch_optional(&mut **access.tx)
				.await?;
		if let Some(task) = root
			&& access.task_visible(&task).await?
		{
			conductor.model = task.task_model.clone();
			let mut goal = super::goals::detail(&mut **access.tx, &task).await?;
			goal.edits.retain(|e| e.edited_at <= at);
			let readable = super::topology::runs(access, task.id).await?;
			goal.verdicts
				.retain(|v| v.judged_at <= at && readable.iter().any(|run| run.id == v.run_id));
			conductor.cost_nanocredits = super::topology::cost_at(
				access,
				readable.into_iter().map(|r| r.id).collect(),
				Some(at),
			)
			.await?;
			goal.goal = goal.edits.last().and_then(|e| e.goal.clone());
			conductor.goal = goal;
			let event: Option<Event> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("events"))
					.and_where(Expr::col("thread_id").eq(Expr::value(id)))
					.and_where(Expr::col("sequence").lte(sequence))
					.and_where(Expr::cust("data ->> 'task_id'").eq(task.id.to_string()))
					.and_where(
						Expr::cust("data ->> 'phase'")
							.is_not_null()
							.or(Expr::col("kind").is_in(["human.requested", "human.answered"])),
					)
					.order_by(Alias::new("sequence"), Order::Desc)
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?;
			if let Some(e) = event
				&& access.event_visible(&e).await?
			{
				conductor.state = member_state(e.data["phase"].as_str().unwrap_or(""), &e.kind);
			}
		}
	}
	let plan: Option<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(id)))
			.and_where(Expr::col("kind").eq("task_plan.changed"))
			.and_where(Expr::col("sequence").lte(sequence))
			.order_by(Alias::new("sequence"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	if let Some(event) = plan
		&& let Some(revision) = event.data["revision"].as_u64()
		&& access.event_visible(&event).await?
	{
		frame.task_plan =
			crate::authorization::execution::conductor::plan::replay(access, id, revision).await?;
		if let Some(plan) = &frame.task_plan {
			frame.unconfirmed |= plan.unconfirmed;
		}
	}
	if conducted {
		frame.migration_mode =
			Some(super::topology_requests::migration_mode_at(access, id, Some(sequence)).await?);
		frame.migrations = super::topology::migrations_up_to(access, id, Some(sequence)).await?;
	}
	let update: Option<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(id)))
			.and_where(Expr::col("kind").eq("topology.updated"))
			.and_where(Expr::col("sequence").lte(sequence))
			.order_by(Alias::new("sequence"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	if let Some(topology) = update {
		if !access.event_visible(&topology).await? {
			return Ok(frame);
		}
		let update = &topology.data;
		if let Some(pieces) = update.get("work_pieces").filter(|value| !value.is_null()) {
			frame.work_pieces = serde_json::from_value(pieces.clone())?;
		}
		frame.thread_ids = Some(Default::default());
		if let Some(links) = update["links"].as_object() {
			for (name, value) in links {
				if let Some(id) = value.as_str().and_then(|s| s.parse::<Uuid>().ok())
					&& readable(access, id).await?
				{
					frame
						.thread_ids
						.get_or_insert_with(Default::default)
						.insert(name.clone(), id);
				}
			}
		}
		let doc: aidash_domain::topology::Topology =
			serde_json::from_value(update["document"].clone())?;
		let children = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("card_thread_id").eq(Expr::value(id)))
			.to_owned();
		let activity: Option<Event> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("events"))
				.and_where(
					Expr::col("thread_id")
						.eq(Expr::value(id))
						.or(Expr::col("thread_id").in_subquery(children)),
				)
				.and_where(Expr::col("kind").eq("topology.work"))
				.and_where(Expr::col("sequence").lte(sequence))
				.and_where(Expr::cust("data ->> 'revision'").eq(update["revision"].to_string()))
				.order_by(Alias::new("sequence"), Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		let held = if let Some(e) = activity
			&& access.event_visible(&e).await?
		{
			serde_json::from_value::<Vec<String>>(e.data["held"].clone())?
		} else {
			Vec::new()
		};
		for person in &doc.participants {
			if let Seat::Node { id: seat, node, .. } = person {
				let unique_target = doc
					.participants
					.iter()
					.filter(
						|participant| matches!(participant, Seat::Node { node: target, .. } if target == node),
					)
					.count() == 1;
				frame.participants.push(ParticipantActivity::Remote {
					id: seat.clone(),
					activity: node_at(
						access,
						id,
						&topology,
						(sequence, at),
						seat,
						node,
						unique_target,
					)
					.await?,
				});
				continue;
			}
			let mut state = State::Asleep;
			let mut current_work = None;
			let mut cost = None;
			let mut open_questions = 0;
			let mapped = update["runs"][person.id()]
				.as_str()
				.and_then(|s| s.parse::<Uuid>().ok());
			let single = update["subnode"]
				.as_str()
				.and_then(|s| s.parse::<Uuid>().ok());
			let mut query = Query::select();
			query
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"));
			let member_run = if let Some(id) = mapped {
				query.and_where(Expr::col("id").eq(Expr::value(id)));
				true
			} else if let Some(subnode) = single {
				// The original one-Agent Subnode starts a fresh Run at each handoff.
				let nested = Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode)))
					.to_owned();
				query
					.and_where(Expr::col("thread_id").in_subquery(nested))
					.and_where(Expr::col("created_at").lte(Expr::value(at)))
					.order_by(Alias::new("created_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc);
				true
			} else {
				false
			};
			if member_run {
				let run: Option<RunMetadata> =
					crate::database::query_as(&query.limit(1).to_string(PostgresQueryBuilder))
						.fetch_optional(&mut **access.tx)
						.await?;
				if let Some(run) = run
					&& access.run_visible(&run).await?
				{
					let id = run.id;
					cost = super::topology::cost_at(access, vec![id], Some(at)).await?;
					let last_question: Option<Event> = crate::database::query_as(
						&Query::select()
							.column(ColumnRef::Asterisk)
							.from(Alias::new("events"))
							.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
							.and_where(Expr::col("sequence").lte(sequence))
							.and_where(Expr::cust("data ->> 'run_id'").eq(id.to_string()))
							.and_where(
								Expr::col("kind").is_in(["human.requested", "human.answered"]),
							)
							.order_by(Alias::new("sequence"), Order::Desc)
							.limit(1)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_optional(&mut **access.tx)
					.await?;
					if let Some(event) = last_question
						&& event.kind == "human.requested"
						&& access.event_visible(&event).await?
					{
						let question: aidash_domain::HumanRequest =
							serde_json::from_value(event.data)?;
						if !matches!(question.kind.as_str(), "APPROVAL_REQUIRED" | "CONFIRMATION")
							&& access.human_visible(&question).await?
						{
							open_questions = 1;
						}
					}

					if single.is_some() || held.iter().any(|p| p == person.id()) {
						let task = super::goals::task(&mut **access.tx, run.task_id, false).await?;
						if access.task_visible(&task).await? {
							current_work = Some(super::topology::Work {
								id: task.id,
								title: task.title,
								status: aidash_domain::TaskStatus::Running,
							});
						}
					}
					let event: Option<Event> =
						crate::database::query_as(
							&Query::select()
								.column(ColumnRef::Asterisk)
								.from(Alias::new("events"))
								.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
								.and_where(Expr::col("sequence").lte(sequence))
								.and_where(Expr::cust("data ->> 'run_id'").eq(id.to_string()))
								.and_where(Expr::cust("data ->> 'phase'").is_not_null().or(
									Expr::col("kind").is_in(["human.requested", "human.answered"]),
								))
								.order_by(Alias::new("sequence"), Order::Desc)
								.limit(1)
								.to_string(PostgresQueryBuilder),
						)
						.fetch_optional(&mut **access.tx)
						.await?;
					if let Some(event) = event
						&& access.event_visible(&event).await?
					{
						let phase = event.data["phase"].as_str().unwrap_or("");
						if single.is_some() && matches!(phase, "FAILED" | "COMPLETED" | "CANCELLED")
						{
							current_work = None;
						}
						state = member_state(phase, &event.kind);
					}
				}
			}
			if open_questions > 0 && matches!(state, State::Asleep) {
				state = State::WaitingOnPerson;
			}
			frame
				.participants
				.push(ParticipantActivity::Local(Participant {
					open_questions,
					id: person.id().into(),
					state,
					current_work,
					cost_nanocredits: cost,
				}));
		}
		frame.topology = Some(TeamDocument {
			revision: update["revision"]
				.as_i64()
				.ok_or_else(|| Error::Invalid("missing historical revision".into()))?,
			document: doc,
		});
	}
	frame.work_queues = work_queues::reconstruct_at(access, id, sequence, at, queue_cache).await?;
	Ok(frame)
}

fn strip_migration_details(content: &str) -> String {
	content
		.split_once(super::topology_requests::PROPOSED_MIGRATION_MARKER)
		.map_or_else(|| content.to_owned(), |(head, _)| head.to_owned())
}

pub(crate) async fn history(
	access: &mut Access,
	id: Uuid,
	query: HistoryQuery,
) -> Result<HistoryPage> {
	let limit = query.limit.unwrap_or(50);
	if !(1..=100).contains(&limit) || query.cursor.is_some_and(|cursor| cursor < 0) {
		return Err(Error::Invalid("Invalid history limit or cursor.".into()));
	}
	if !readable(access, id).await? {
		return Err(Error::NotFound("Thread".into()));
	}
	let thread = crate::database::native::query(
		&Query::select()
			.columns(["created_at", "conducted"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or_else(|| Error::NotFound("Thread".into()))?;
	let conducted = thread.try_get::<bool>("conducted")?;
	let started_at = thread.try_get::<DateTime<Utc>>("created_at")?;
	if !conducted {
		return Ok(HistoryPage {
			started_at,
			initial: initial(false),
			events: Vec::new(),
			next_cursor: None,
		});
	}
	if let Some(task) = super::conducted::latest_root(access, id).await?
		&& !access.task_visible(&task).await?
	{
		return Err(Error::NotFound("Thread".into()));
	}
	let children = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("card_thread_id").eq(Expr::value(id)))
		.to_owned();
	let node_tasks = Query::select()
		.expr(Expr::cust("id::text"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("node_handoff").is_not_null())
		.to_owned();
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("events"))
		.and_where(
			Expr::col("thread_id")
				.eq(Expr::value(id))
				.or(Expr::col("thread_id").in_subquery(children)),
		)
		.and_where(
			Expr::col("kind")
				.is_in([
					"topology.updated",
					"task_plan.changed",
					"topology.requested",
					"topology.verdict",
					"topology.work",
					"topology.node_handoff",
					work_queues::QUEUE_EVENT_KIND,
					"human.requested",
					"human.answered",
				])
				.or(Expr::col("kind")
					.is_in(NODE_TASK_EVENTS)
					.and(event_task_id().in_subquery(node_tasks)))
				.or(Expr::col("kind")
					.like("execution.%")
					.and(Expr::cust("data ->> 'phase'").is_not_null())),
		)
		.and_where(Expr::col("sequence").gt(query.cursor.unwrap_or(0)))
		.order_by(Alias::new("sequence"), Order::Asc)
		.limit(u64::from(limit) + 1)
		.to_string(PostgresQueryBuilder);
	let mut events: Vec<Event> = crate::database::query_as(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	let more = events.len() > usize::from(limit);
	events.truncate(usize::from(limit));
	let next_cursor = events
		.last()
		.filter(|_| more)
		.map(|e| e.sequence.to_string());
	let mut marks = vec![];
	let mut queue_cache = work_queues::ReplayCache::default();
	for event in events {
		let Some(source) = event.thread_id else {
			continue;
		};
		if !readable(access, source).await? {
			continue;
		}
		// Person-authored edits are authorized by their message below. Other
		// events inherit the run and its recorded sources.
		let queue_event = event.kind == work_queues::QUEUE_EVENT_KIND;
		let person_edit = event.kind == "topology.requested"
			&& event.data["run_id"].is_null()
			&& event.data["message_id"].is_string();
		if queue_event {
			if !work_queues::event_visible(access, id, &event, &mut queue_cache).await? {
				continue;
			}
		} else if !person_edit && !access.event_visible(&event).await? {
			continue;
		}
		if let Some(message) = event.data["message_id"]
			.as_str()
			.and_then(|v| v.parse::<Uuid>().ok())
		{
			let msg: Option<aidash_domain::Message> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("messages"))
					.and_where(Expr::col("id").eq(Expr::value(message)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?;
			if let Some(msg) = msg {
				if !access.message_visible(&msg).await? {
					continue;
				}
			} else {
				continue;
			}
		}
		let kind = match event.kind.as_str() {
			"topology.updated" => "topology_update",
			"task_plan.changed" => "task_plan_revision",
			"topology.requested" => "topology_request",
			"human.requested" => "question",
			"topology.verdict" => "verdict",
			"task.failed" | "task.abandoned" => "failure",
			work_queues::QUEUE_EVENT_KIND if event.data["has_failure"].as_bool() == Some(true) => {
				"failure"
			}
			_ if event.data["phase"] == "FAILED" => "failure",
			_ => "participant_state",
		};
		let snapshot = frame(
			access,
			id,
			event.sequence,
			event.created_at,
			conducted,
			&mut queue_cache,
		)
		.await?;
		let reasons = event.data["reasons"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|v| v.as_str().map(str::to_owned))
			.collect();
		let request = if kind == "topology_update" {
			if let Some(request_id) = event.data["request"]
				.as_str()
				.and_then(|v| v.parse::<Uuid>().ok())
			{
				crate::authorization::execution::conductor::teams::request_message(
					access, id, request_id,
				)
				.await?
				.map(|message| strip_migration_details(&message.content))
			} else {
				None
			}
		} else if queue_event {
			None
		} else {
			event.data["reason"].as_str().map(str::to_owned)
		};
		let summary = event.data["summary"]
			.as_str()
			.or_else(|| event.data["prompt"].as_str())
			.or_else(|| event.data["error"].as_str())
			.or_else(|| event.data["causes"]["current_wait"]["detail"].as_str())
			.or_else(|| event.data["delivery_error"].as_str())
			.or_else(|| event.data["phase"].as_str())
			.unwrap_or(&event.kind)
			.to_owned();
		marks.push(Mark {
			proposed_document: person_edit.then(|| event.data["document"].clone()),
			changes: person_edit.then(|| event.data["changes"].clone()),
			id: event.id,
			at: event.created_at,
			kind: kind.into(),
			summary,
			request,
			reasons,
			snapshot,
		});
	}
	Ok(HistoryPage {
		started_at,
		initial: frame(access, id, 0, started_at, conducted, &mut queue_cache).await?,
		events: marks,
		next_cursor,
	})
}

#[cfg(test)]
mod migration_tests {
	use super::{
		super::{
			topology::test_fixtures::{FixtureEnv, doc_with_handoff},
			topology_requests::{MIGRATION_MODE_EVENT_KIND, PROPOSED_MIGRATION_MARKER},
		},
		*,
	};
	use crate::database::fixture::AccessFixture as _;
	use crate::{
		apps::execution::{
			models::event_records,
			test_database::{DatabaseFuture, database},
		},
		database::native,
	};
	use aidash_domain::topology::migration::{Mode, PieceRef};
	use rstest::rstest;
	use serde_json::json;

	async fn seed_replay_history(
		env: &FixtureEnv,
		tx: &mut native::Transaction,
		card_id: Uuid,
		run_id: Uuid,
	) {
		let doc_v1 = doc_with_handoff(&["writer_a"]);
		let doc_v2 = doc_with_handoff(&["writer_a", "writer_b"]);
		let req_msg = env
			.append_message(
				tx,
				card_id,
				"alice",
				&format!(
					"Person edit summary{PROPOSED_MIGRATION_MARKER}SECRET_MAPPING_INSTRUCTION"
				),
				None,
			)
			.await;

		env.store
			.event(
				tx,
				Some(card_id),
				MIGRATION_MODE_EVENT_KIND,
				json!({"mode": "fixed", "by": "alice", "message_id": req_msg.id}),
			)
			.await
			.unwrap();
		env.store
			.event(
				tx,
				Some(card_id),
				"topology.requested",
				json!({
					"message_id": req_msg.id,
					"summary": "Lock topology and move work",
					"reason": "Need deterministic ownership",
					"expected_revision": 1,
					"document": doc_v2,
					"changes": [],
					"migration": {
						"id": "mig-1",
						"reason": "Move piece to writer_b",
						"evidence": "SECRET_EVIDENCE",
						"mappings": [{
							"sources": ["p1"],
							"destinations": [{
								"holder": "writer_b",
								"instruction": "SECRET_MAPPING_INSTRUCTION"
							}]
						}]
					},
					"migration_mode": "fixed",
					"approve_migration": true
				}),
			)
			.await
			.unwrap();
		event_records::append(
			&mut **tx,
			Some(card_id),
			"topology.updated",
			json!({
				"run_id": run_id,
				"revision": 1,
				"links": {},
				"reasons": [],
				"document": doc_v1,
				"runs": {},
				"request": req_msg.id,
				"work_pieces": [{"id": "p1", "holder": "writer_a"}]
			}),
		)
		.await
		.unwrap();
		event_records::append(
			&mut **tx,
			Some(card_id),
			"topology.updated",
			json!({
				"run_id": run_id,
				"revision": 2,
				"links": {},
				"reasons": [],
				"document": doc_v2,
				"runs": {},
				"migration": {
					"id": "mig-1",
					"reason": "Move piece to writer_b",
					"evidence": "SECRET_EVIDENCE",
					"from_revision": 1,
					"to_revision": 2,
					"status": "completed",
					"mappings": [{
						"sources": ["p1"],
						"destinations": [{
							"holder": "writer_b",
							"instruction": "SECRET_MAPPING_INSTRUCTION"
						}]
					}]
				},
				"work_pieces": [{"id": "p1", "holder": "writer_b"}]
			}),
		)
		.await
		.unwrap();
	}

	#[test]
	fn strip_migration_details_drops_proposed_migration_suffix() {
		assert_eq!(
			strip_migration_details(&format!(
				"Person edit summary{PROPOSED_MIGRATION_MARKER}SECRET_MAPPING_INSTRUCTION"
			)),
			"Person edit summary"
		);
		assert_eq!(
			strip_migration_details("Plain request summary"),
			"Plain request summary"
		);
	}

	#[rstest]
	#[tokio::test]
	async fn replay_projects_mode_work_pieces_and_redacts_private_details(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "replay-mig-hist").await;

		let (card_id, _run) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Migration Replay Card").await;
				seed_replay_history(&env, tx, card_id, run.id).await;
				Ok((card_id, run))
			})
			.await;

		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		let res = history(
			&mut access,
			card_id,
			HistoryQuery {
				cursor: None,
				limit: Some(50),
			},
		)
		.await;
		let page = access.finish(res).await.unwrap();

		assert_eq!(page.initial.migration_mode, Some(Mode::Automatic));
		assert!(page.initial.migrations.is_empty());
		assert!(page.initial.work_pieces.is_empty());
		assert_eq!(page.events.len(), 3);

		assert_eq!(page.events[0].kind, "topology_request");
		assert_eq!(page.events[0].snapshot.migration_mode, Some(Mode::Fixed));
		assert!(page.events[0].snapshot.migrations.is_empty());

		assert_eq!(page.events[1].kind, "topology_update");
		assert_eq!(
			page.events[1].request.as_deref(),
			Some("Person edit summary")
		);
		assert_eq!(
			page.events[1].snapshot.work_pieces,
			vec![PieceRef {
				id: "p1".into(),
				holder: "writer_a".into(),
			}]
		);
		assert!(page.events[1].snapshot.migrations.is_empty());

		assert_eq!(page.events[2].kind, "topology_update");
		assert_eq!(page.events[2].snapshot.migrations.len(), 1);
		assert_eq!(page.events[2].snapshot.migrations[0].id, "mig-1");
		assert_eq!(
			page.events[2].snapshot.work_pieces,
			vec![PieceRef {
				id: "p1".into(),
				holder: "writer_b".into(),
			}]
		);

		let serialized = serde_json::to_string(&page).unwrap();
		assert!(!serialized.contains("SECRET_MAPPING_INSTRUCTION"));
		assert!(!serialized.contains("SECRET_EVIDENCE"));
	}

	#[rstest]
	#[tokio::test]
	async fn replay_omits_hidden_topology_updates_when_run_is_denied(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "replay-mig-hide").await;

		let (card_id, run) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Hidden Replay Card").await;
				seed_replay_history(&env, tx, card_id, run.id).await;
				Ok((card_id, run))
			})
			.await;

		env.hide_run_from(1, "bob", run.id).await;
		let mut access = Access::begin(&env.store, &env.bob).await.unwrap();
		let res = history(
			&mut access,
			card_id,
			HistoryQuery {
				cursor: None,
				limit: Some(50),
			},
		)
		.await;
		let page = access.finish(res).await.unwrap();

		assert_eq!(page.events.len(), 1);
		assert_eq!(page.events[0].kind, "topology_request");
		assert_eq!(page.events[0].snapshot.migration_mode, Some(Mode::Fixed));
		assert!(page.events[0].snapshot.migrations.is_empty());
		assert!(page.events[0].snapshot.work_pieces.is_empty());
	}
}
