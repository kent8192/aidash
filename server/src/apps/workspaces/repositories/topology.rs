//! Card reads share one authorization transaction with the Thread snapshot.
use crate::{
	Error, Result,
	authorization::{access::Access, execution::conductor::work_queues::WorkQueueRuntime},
	database::native,
};
use aidash_domain::deliverable::ReturnedWork;
use aidash_domain::{
	RunControl, RunMetadata, RunPhase, Task, TaskModel, TaskStatus, ThreadSnapshot,
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Func, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Serialize, JsonSchema)]
pub(crate) struct ThreadDetail {
	#[serde(flatten)]
	pub snapshot: ThreadSnapshot,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub outcome_summary: Option<aidash_domain::threads::kanban::CardOutcomeSummary>,
	pub can_update: bool,
	#[schemars(required)]
	pub card_number: Option<i64>,
	pub from_another_node: bool,
	pub conducted: bool,
}

pub(crate) async fn detail(access: &mut Access, snapshot: ThreadSnapshot) -> Result<ThreadDetail> {
	let row = native::query(
		&Query::select()
			.columns(["card_number", "conducted"].map(Alias::new))
			.expr_as(
				Expr::col("incoming_admission").is_not_null(),
				Alias::new("from_another_node"),
			)
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(snapshot.thread.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **access.tx)
	.await?;
	let card_number = row.try_get("card_number")?;
	let outcome_summary = super::outcome::detail(access, snapshot.thread.id, card_number).await?;
	Ok(ThreadDetail {
		can_update: access
			.allowed_shown(snapshot.thread.id, "thread.update")
			.await?,
		outcome_summary,
		snapshot,
		card_number,
		from_another_node: row.try_get("from_another_node")?,
		conducted: row.try_get("conducted")?,
	})
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ThreadParticipantState")]
pub(crate) enum State {
	Awake,
	Asleep,
	WaitingOnPerson,
	Failed,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ThreadConductor")]
pub(crate) struct Conductor {
	pub model: Option<TaskModel>,
	pub state: State,
	pub cost_nanocredits: Option<i64>,
	pub goal: super::goals::Detail,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ParticipantWork")]
pub(crate) struct Work {
	pub id: Uuid,
	pub title: String,
	pub status: TaskStatus,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ThreadParticipant")]
pub(crate) struct Participant {
	pub id: String,
	pub state: State,
	pub current_work: Option<Work>,
	pub open_questions: usize,
	pub cost_nanocredits: Option<i64>,
}

/// Only the state and returned answer cross the boundary of another Node.
#[derive(Serialize, JsonSchema)]
pub(crate) struct NodeActivity {
	pub state: State,
	pub result: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(rename = "CardParticipantActivity")]
pub(crate) enum ParticipantActivity {
	Local(Participant),
	Remote {
		id: String,
		#[serde(flatten)]
		activity: NodeActivity,
	},
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ThreadTopologyRevision")]
pub(crate) struct TeamDocument {
	pub revision: i64,
	pub document: aidash_domain::topology::Topology,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ThreadTopologyMigrationDestination")]
pub(crate) struct MigrationDestinationView {
	pub holder: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub units: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ThreadTopologyMigrationMapping")]
pub(crate) struct MigrationMappingView {
	#[serde(default)]
	pub sources: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub select_holder: Option<String>,
	#[serde(default)]
	pub destinations: Vec<MigrationDestinationView>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub units: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub overlap_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retire_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ThreadTopologyMigration")]
pub(crate) struct MigrationView {
	pub id: String,
	pub reason: String,
	pub from_revision: i64,
	pub to_revision: i64,
	#[serde(default)]
	pub mappings: Vec<MigrationMappingView>,
	pub status: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ThreadCardTopology")]
pub(crate) struct CardTopology {
	pub conducted: bool,
	pub conductor: Option<Conductor>,
	pub topology: Option<TeamDocument>,
	pub can_write: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub thread_ids: Option<BTreeMap<String, Uuid>>,
	pub participants: Vec<ParticipantActivity>,
	/// The Duties the current document holds, until they end (#1659).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub duties: Vec<HeldDuty>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub send_holds: Vec<SendHoldView>,
	pub can_lift_send_hold: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub work_queues: Vec<aidash_domain::topology::work_queue::WorkQueueSummary>,
	/// The person-owned queue limits, by queue, with the revision a client
	/// names when it changes one (ADR 0193).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub queue_limits: Vec<super::queue_limits::Limit>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub cleared_queue_revisions: BTreeMap<String, i64>,
	/// The Tenant rounds ceiling for bounded and unbounded Back Passes.
	#[serde(default)]
	pub rounds_cap: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub task_plan: Option<crate::authorization::execution::conductor::plan::TaskPlanSnapshot>,
	#[serde(default)]
	pub unconfirmed: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub migrations: Vec<MigrationView>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub work_pieces: Vec<aidash_domain::topology::migration::PieceRef>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub migration_mode: Option<aidash_domain::topology::migration::Mode>,
}

/// Which Duty stands behind an entry of the document.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ThreadDutySeat")]
pub(crate) struct HeldDuty {
	/// The entry's id in the document.
	pub id: String,
	pub duty_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SendHoldView {
	pub id: String,
	pub participant: String,
	pub reason: String,
}

pub(crate) async fn require_hold_person(access: &mut Access) -> Result<()> {
	access.require_user()?;
	crate::apps::identity::services::person::require_person(access).await
}

pub(super) fn root_execution(task: Uuid) -> reinhardt::query::SimpleExpr {
	Expr::col("task_id")
		.eq(Expr::value(task))
		.or(Expr::col("id").in_subquery(
			Query::select()
				.column(Alias::new("incoming_admission"))
				.from(Alias::new("threads"))
				.and_where(
					Expr::col("id").in_subquery(
						Query::select()
							.column(Alias::new("thread_id"))
							.from(Alias::new("tasks"))
							.and_where(Expr::col("id").eq(Expr::value(task)))
							.and_where(Expr::col("parent_id").is_null())
							.to_owned(),
					),
				)
				.to_owned(),
		))
}
pub(super) async fn runs(access: &mut Access, task: Uuid) -> Result<Vec<RunMetadata>> {
	let mut unconfirmed = false;
	runs_checked(access, task, &mut unconfirmed).await
}

async fn runs_checked(
	access: &mut Access,
	task: Uuid,
	unconfirmed: &mut bool,
) -> Result<Vec<RunMetadata>> {
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(root_execution(task))
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.to_string(PostgresQueryBuilder);
	let mut readable = Vec::new();
	for run in crate::database::query_as::<RunMetadata>(&sql)
		.fetch_all(&mut **access.tx)
		.await?
	{
		access.begin_row();
		let outcome = access.run_visible(&run).await;
		match access.classify_row(outcome).await? {
			crate::authorization::access::RowVisibility::Visible => readable.push(run),
			crate::authorization::access::RowVisibility::Unconfirmed(_) => *unconfirmed = true,
			crate::authorization::access::RowVisibility::Hidden => {}
		}
	}
	Ok(readable)
}

async fn state(access: &mut Access, run: Option<&RunMetadata>) -> Result<State> {
	let Some(run) = run else {
		return Ok(State::Asleep);
	};
	Ok(match run.phase {
		RunPhase::Failed | RunPhase::Cancelled => State::Failed,
		RunPhase::Waiting => {
			let waiting: bool = native::query_scalar(
				&Query::select()
					.expr(
						Expr::col("pending_human_request_id")
							.is_not_null()
							.or(super::kanban::approval_wait())
							.or(Expr::exists(
								Query::select()
									.expr(Expr::value(1))
									.from("execution_completion_reviews")
									.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
									.and_where(Expr::col("status").is_in(super::outcome::OPEN))
									.to_owned(),
							)),
					)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run.id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?;
			if waiting {
				State::WaitingOnPerson
			} else {
				State::Asleep
			}
		}
		RunPhase::Completed => State::Asleep,
		_ if run.control == RunControl::Active => State::Awake,
		_ => State::Asleep,
	})
}

async fn cost(access: &mut Access, ids: Vec<Uuid>) -> Result<Option<i64>> {
	cost_at(access, ids, None).await
}

pub(super) async fn cost_at(
	access: &mut Access,
	ids: Vec<Uuid>,
	at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<i64>> {
	if ids.is_empty() {
		return Ok(Some(0));
	}
	let mut query = Query::select();
	query
		.expr_as(
			Func::count(Expr::col("attempt_id").into()),
			Alias::new("calls"),
		)
		.expr_as(
			Func::count(Expr::col("cost_nanocredits").into()),
			Alias::new("priced"),
		)
		.expr_as(
			Func::sum(Expr::col("cost_nanocredits").into()).cast_as("int8"),
			Alias::new("cost"),
		)
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col("run_id").is_in(ids.into_iter().map(Expr::value)));
	if let Some(at) = at {
		query.and_where(Expr::col("completed_at").lte(Expr::value(at)));
	}
	let row = native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_one(&mut **access.tx)
		.await?;
	let calls: i64 = row.try_get("calls")?;
	if calls == 0 {
		Ok(Some(0))
	} else if calls == row.try_get::<i64>("priced")? {
		Ok(row.try_get("cost")?)
	} else {
		Ok(None)
	}
}

#[derive(Deserialize)]
struct AppliedTeam {
	revision: i64,
	document: aidash_domain::topology::Topology,
	subnode: Option<aidash_domain::subnodes::SubnodeId>,
	#[serde(default)]
	runtime: TeamRuntime,
}

#[derive(Default, Deserialize)]
struct TeamRuntime {
	#[serde(default)]
	conductor: Option<Uuid>,
	#[serde(default)]
	work: aidash_domain::topology::team::Work,
	#[serde(default)]
	links: BTreeMap<String, Uuid>,
	#[serde(default)]
	members: BTreeMap<String, MemberTask>,
	#[serde(default)]
	node_tasks: BTreeMap<Uuid, String>,
	#[serde(default)]
	queues: BTreeMap<String, WorkQueueRuntime>,
}

#[derive(Deserialize)]
struct MemberTask {
	task: Uuid,
}

pub(crate) async fn visible_return(
	access: &mut Access,
	task: &Task,
) -> Result<Option<ReturnedWork>> {
	let mut unconfirmed = false;
	visible_return_checked(access, task, &mut unconfirmed).await
}

async fn visible_return_checked(
	access: &mut Access,
	task: &Task,
	unconfirmed: &mut bool,
) -> Result<Option<ReturnedWork>> {
	let message: Option<aidash_domain::Message> = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
			.and_where(Expr::cust("completion ->> 'task_id'").eq(Expr::value(task.id.to_string())))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	if let Some(message) = message {
		access.begin_row();
		let outcome = access.message_visible(&message).await;
		match access.classify_row(outcome).await? {
			crate::authorization::access::RowVisibility::Visible => {
				return Ok(Some(ReturnedWork {
					report: message
						.completion
						.map(|completion| completion.report)
						.unwrap_or_default(),
					answer: message.content,
				}));
			}
			crate::authorization::access::RowVisibility::Unconfirmed(_) => *unconfirmed = true,
			crate::authorization::access::RowVisibility::Hidden => {}
		}
	}
	Ok(None)
}

async fn node_activity(
	access: &mut Access,
	root: &Task,
	node: &str,
	runtime: &TeamRuntime,
	seat: &str,
	unconfirmed: &mut bool,
) -> Result<NodeActivity> {
	// The Home owns the delegated Task and its returned Message. The peer's
	// internal Thread, Runs and costs are outside the Card's read boundary.
	let delegated = Query::select()
		.column(Alias::new("task_id"))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("node_id").eq(node))
		.to_owned();
	let handoffs = if runtime.conductor.is_none() {
		Expr::col("parent_id").eq(Expr::value(root.id))
	} else {
		Expr::col("id").is_in(
			runtime
				.node_tasks
				.iter()
				.filter(|(_, owner)| owner.as_str() == seat)
				.map(|(id, _)| Expr::value(*id)),
		)
	};
	let matching: Option<Task> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(handoffs)
			.and_where(Expr::col("node_handoff").is_not_null())
			.and_where(Expr::col("id").in_subquery(delegated))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	if let Some(task) = matching {
		access.begin_row();
		let outcome = access.task_visible(&task).await;
		match access.classify_row(outcome).await? {
			crate::authorization::access::RowVisibility::Visible => {
				let state = match task.status {
					TaskStatus::Running | TaskStatus::Claimed => State::Awake,
					TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Abandoned => {
						State::Failed
					}
					_ => State::Asleep,
				};
				return Ok(NodeActivity {
					state,
					// The Card shows the peer's own words.
					result: visible_return_checked(access, &task, unconfirmed)
						.await?
						.map(|work| work.answer),
				});
			}
			crate::authorization::access::RowVisibility::Unconfirmed(_) => *unconfirmed = true,
			crate::authorization::access::RowVisibility::Hidden => {}
		}
	}
	Ok(NodeActivity {
		state: State::Asleep,
		result: None,
	})
}

async fn open_questions(access: &mut Access, run_ids: &[Uuid]) -> Result<usize> {
	if run_ids.is_empty() {
		return Ok(0);
	}
	let pending = Query::select()
		.column(Alias::new("pending_human_request_id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").is_in(run_ids.iter().copied().map(Expr::value)))
		.to_owned();
	let requests: Vec<aidash_domain::HumanRequest> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("human_requests"))
			.and_where(Expr::col("id").in_subquery(pending))
			.and_where(Expr::col("response").is_null())
			.and_where(Expr::col("kind").is_not_in(["APPROVAL_REQUIRED", "CONFIRMATION"]))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut count = 0;
	for question in requests {
		if access.human_visible(&question).await? {
			count += 1;
		}
	}
	Ok(count)
}

async fn person_activity(
	access: &mut Access,
	root: &Task,
	id: &str,
	person: &str,
	team: &AppliedTeam,
	links: &BTreeMap<String, Uuid>,
) -> Result<ParticipantActivity> {
	let mut threads: Vec<_> = links.values().copied().collect();
	threads.push(root.thread_id);
	let mut scope = reinhardt::query::Condition::any()
		.add(Expr::col("thread_id").is_in(threads.into_iter().map(Expr::value)));
	if let Some(subnode) = team.subnode {
		scope = scope.add(
			Expr::col("thread_id").in_subquery(
				Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode.0)))
					.to_owned(),
			),
		);
	}
	let recipient = if person == "requester" {
		root.created_by.as_str()
	} else {
		person
	};
	// Old question rows predate named recipients. Their absent field never matches.
	let requests: Vec<aidash_domain::HumanRequest> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("human_requests"))
			.cond_where(scope)
			.and_where(
				Expr::cust("to_jsonb(human_requests) ->> 'participant_recipient'").eq(recipient),
			)
			.and_where(Expr::col("response").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut waiting = false;
	let mut questions = 0;
	for req in requests {
		if access.human_visible(&req).await? {
			waiting = true;
			if !matches!(req.kind.as_str(), "APPROVAL_REQUIRED" | "CONFIRMATION") {
				questions += 1;
			}
		}
	}
	Ok(ParticipantActivity::Local(Participant {
		id: id.to_owned(),
		state: if waiting {
			State::WaitingOnPerson
		} else {
			State::Asleep
		},
		current_work: None,
		open_questions: questions,
		cost_nanocredits: Some(0),
	}))
}

async fn local_activity(
	access: &mut Access,
	id: String,
	tasks: Vec<Task>,
	has_work: bool,
	unconfirmed: &mut bool,
) -> Result<ParticipantActivity> {
	let mut current = None;
	let mut latest_state = None;
	let mut ids = Vec::new();
	for task in tasks {
		access.begin_row();
		let outcome = access.task_visible(&task).await;
		match access.classify_row(outcome).await? {
			crate::authorization::access::RowVisibility::Visible => {
				let work = runs_checked(access, task.id, unconfirmed).await?;
				if latest_state.is_none() || (current.is_none() && !task.status.is_terminal()) {
					latest_state = Some(state(access, work.first()).await?);
				}
				if has_work && current.is_none() && !task.status.is_terminal() {
					current = Some(Work {
						id: task.id,
						title: task.title,
						status: task.status,
					});
				}
				ids.extend(work.into_iter().map(|r| r.id));
			}
			crate::authorization::access::RowVisibility::Unconfirmed(_) => *unconfirmed = true,
			crate::authorization::access::RowVisibility::Hidden => {}
		}
	}
	Ok(ParticipantActivity::Local(Participant {
		id,
		state: latest_state.unwrap_or(State::Asleep),
		current_work: current,
		open_questions: open_questions(access, &ids).await?,
		cost_nanocredits: cost(access, ids).await?,
	}))
}

const MIGRATION_HISTORY_LIMIT: u64 = 200;

/// Project recorded migrations up to `sequence`, dropping private fields such
/// as mapping instructions and filtering every event by current visibility.
pub(super) async fn migrations_up_to(
	access: &mut Access,
	thread: Uuid,
	sequence: Option<i64>,
) -> Result<Vec<MigrationView>> {
	let mut unconfirmed = false;
	migrations_up_to_checked(access, thread, sequence, &mut unconfirmed).await
}

async fn migrations_up_to_checked(
	access: &mut Access,
	thread: Uuid,
	sequence: Option<i64>,
	unconfirmed: &mut bool,
) -> Result<Vec<MigrationView>> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("events"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("kind").eq("topology.updated"));
	if let Some(seq) = sequence {
		query.and_where(Expr::col("sequence").lte(seq));
	}
	query
		.order_by(Alias::new("sequence"), Order::Desc)
		.limit(MIGRATION_HISTORY_LIMIT);
	let events: Vec<aidash_domain::Event> =
		crate::database::query_as(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **access.tx)
			.await?;
	let mut visible = Vec::new();
	for event in events.into_iter().rev() {
		if !event.data["migration"].is_object() {
			continue;
		}
		access.begin_row();
		let outcome = access.event_visible(&event).await;
		match access.classify_row(outcome).await? {
			crate::authorization::access::RowVisibility::Visible => {
				visible.push(serde_json::from_value::<MigrationView>(
					event.data["migration"].clone(),
				)?);
			}
			crate::authorization::access::RowVisibility::Unconfirmed(_) => *unconfirmed = true,
			crate::authorization::access::RowVisibility::Hidden => {}
		}
	}
	Ok(visible)
}

pub(crate) async fn read(access: &mut Access, id: Uuid) -> Result<CardTopology> {
	read_with_timeout(
		access,
		id,
		crate::authorization::execution::conductor::plan::WHOLE_READ_TIMEOUT,
	)
	.await
}

pub(crate) async fn read_with_timeout(
	access: &mut Access,
	id: Uuid,
	timeout: std::time::Duration,
) -> Result<CardTopology> {
	crate::authorization::execution::conductor::plan::run_with_read_timeout(
		timeout,
		"Topology read timed out",
		Box::pin(read_inner(access, id, timeout)),
	)
	.await
}

async fn read_inner(
	access: &mut Access,
	id: Uuid,
	timeout: std::time::Duration,
) -> Result<CardTopology> {
	let missing = || Error::NotFound("Thread".into());
	access.begin_row();
	let thread_outcome = access.allowed(id, "thread.read").await;
	match access.classify_row(thread_outcome).await? {
		crate::authorization::access::RowVisibility::Visible => {}
		crate::authorization::access::RowVisibility::Unconfirmed(node) => {
			return Err(Error::NodeUnreachable {
				node,
				after_effect: false,
			});
		}
		crate::authorization::access::RowVisibility::Hidden => return Err(missing()),
	}
	let row = native::query(
		&Query::select()
			.column(Alias::new("conducted"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or_else(missing)?;
	let conducted: bool = row.try_get("conducted")?;
	let thread = access.thread(id).await?;
	// A stored read-only Thread refuses every write whatever the policy says:
	// an archived one, or a nested one its Card closed or a Topology update
	// dropped. The view must not offer a control the write path refuses.
	let can_write = !super::conducted::read_only(&mut access.tx, id).await?
		&& match access.decide_hint(&thread, "message.create").await {
			Ok(allowed) => allowed,
			Err(Error::ForbiddenBecause(_) | Error::Conflict(_) | Error::AuthorityRefused(_)) => {
				false
			}
			Err(error) => return Err(error),
		};
	let mut card = CardTopology {
		can_write,
		thread_ids: None,
		conducted,
		conductor: None,
		topology: None,
		participants: vec![],
		send_holds: vec![],
		can_lift_send_hold: false,
		work_queues: vec![],
		queue_limits: vec![],
		cleared_queue_revisions: Default::default(),
		rounds_cap: aidash_domain::topology::DEFAULT_MAX_ROUNDS as u32,
		task_plan: None,
		unconfirmed: false,
		migrations: vec![],
		work_pieces: vec![],
		migration_mode: None,
		duties: vec![],
	};
	if !conducted {
		return Ok(card);
	}
	card.migration_mode = Some(super::topology_requests::migration_mode(access, id).await?);
	card.migrations = migrations_up_to_checked(access, id, None, &mut card.unconfirmed).await?;
	card.rounds_cap = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **access.tx,
		&access.identity.tenant,
	)
	.await?;
	let (limits, cleared) = super::queue_limits::all(&mut **access.tx, id).await?;
	card.queue_limits = limits.into_values().collect();
	card.cleared_queue_revisions = cleared;
	let task = super::conducted::latest_root(access, id)
		.await?
		.ok_or_else(missing)?;
	access.begin_row();
	let task_outcome = access.task_visible(&task).await;
	match access.classify_row(task_outcome).await? {
		crate::authorization::access::RowVisibility::Visible => {}
		crate::authorization::access::RowVisibility::Unconfirmed(node) => {
			return Err(Error::NodeUnreachable {
				node,
				after_effect: false,
			});
		}
		crate::authorization::access::RowVisibility::Hidden => return Err(missing()),
	}
	let plan =
		crate::authorization::execution::conductor::plan::view_with_timeout(access, id, timeout)
			.await?;
	card.unconfirmed |= plan.unconfirmed;
	card.task_plan = Some(plan);
	let root_runs = runs_checked(access, task.id, &mut card.unconfirmed).await?;
	card.conductor = Some(Conductor {
		model: task.task_model.clone(),
		goal: super::goals::detail(&mut **access.tx, &task).await?,
		state: state(access, root_runs.first()).await?,
		cost_nanocredits: cost(access, root_runs.iter().map(|r| r.id).collect()).await?,
	});
	if let Some(team) = crate::authorization::execution::conductor::saved(access, id).await? {
		card.send_holds = team
			.send_holds()
			.map(|hold| SendHoldView {
				id: hold.id.to_string(),
				participant: hold.participant.clone(),
				reason: match &hold.item {
					// The same seat name may hold in several items.
					Some(scope) => format!(
						"{} (Work Queue {} item {}, attempt {})",
						hold.reason, scope.queue, scope.item, scope.attempt
					),
					None => hold.reason.to_string(),
				},
			})
			.collect();
		if !card.send_holds.is_empty() && !task.status.is_terminal() {
			match require_hold_person(access).await {
				Ok(()) => {
					let resource = access.task_resource(&task).await?;
					card.can_lift_send_hold = access.decide_hint(&resource, "task.abandon").await?;
				}
				Err(Error::ForbiddenBecause(_) | Error::Unauthorized) => {}
				Err(error) => return Err(error),
			}
		}
		card.work_pieces = team.runtime.work.pieces();
		let value = serde_json::to_value(team)?;
		let saved: AppliedTeam = serde_json::from_value(value)?;
		let mut links = BTreeMap::new();
		for thread in &saved.document.threads {
			if let Some(&nested) = saved.runtime.links.get(&thread.id) {
				access.begin_row();
				let outcome = access.allowed(nested, "thread.read").await;
				match access.classify_row(outcome).await? {
					crate::authorization::access::RowVisibility::Visible => {
						links.insert(thread.id.clone(), nested);
					}
					crate::authorization::access::RowVisibility::Unconfirmed(_) => {
						card.unconfirmed = true;
					}
					crate::authorization::access::RowVisibility::Hidden => {}
				}
			}
		}

		let mut stage_one = Vec::new();
		if saved.runtime.members.is_empty()
			&& saved.runtime.queues.is_empty()
			&& let Some(subnode) = saved.subnode
		{
			let team_thread: Uuid = native::query_scalar(
				&Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode.0)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?;
			let tasks: Vec<Task> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("tasks"))
					.and_where(Expr::col("thread_id").eq(Expr::value(team_thread)))
					.order_by(Alias::new("created_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;

			stage_one = tasks;
		}
		for person in &saved.document.participants {
			let id = person.id().to_owned();
			if let aidash_domain::topology::Participant::Node { node, .. } = person {
				let activity = node_activity(
					access,
					&task,
					node,
					&saved.runtime,
					&id,
					&mut card.unconfirmed,
				)
				.await?;
				card.participants
					.push(ParticipantActivity::Remote { id, activity });
				continue;
			}
			if let aidash_domain::topology::Participant::Person { person, .. } = person {
				card.participants
					.push(person_activity(access, &task, &id, person, &saved, &links).await?);
				continue;
			}
			let tasks = if let Some(member) = saved.runtime.members.get(&id) {
				vec![super::goals::task(&mut **access.tx, member.task, false).await?]
			} else if matches!(
				person,
				aidash_domain::topology::Participant::Agent { .. }
					| aidash_domain::topology::Participant::ExternalAgent { .. }
			) {
				std::mem::take(&mut stage_one)
			} else {
				continue;
			};
			let has_work =
				!saved.runtime.members.contains_key(&id) || saved.runtime.work.unfinished(&id);
			card.participants
				.push(local_activity(access, id, tasks, has_work, &mut card.unconfirmed).await?);
		}
		card.work_queues = saved
			.runtime
			.queues
			.values()
			.map(WorkQueueRuntime::summary)
			.collect();
		card.unconfirmed |= super::topology_history::filter_current_queues_for_card(
			access,
			id,
			&mut card.work_queues,
		)
		.await?;
		if card.work_queues.iter().any(|q| q.breaker_hold.is_some())
			&& !crate::authorization::execution::conductor::work_queues::conductor_may_resume(
				&mut access.tx,
				saved.runtime.conductor,
			)
			.await?
		{
			for hold in card
				.work_queues
				.iter_mut()
				.filter_map(|q| q.breaker_hold.as_mut())
			{
				hold.conductor_resumes_left = 0;
				hold.person_required = true;
			}
		}
		card.duties = super::duty_seats::open(&mut **access.tx, &access.identity.tenant, id)
			.await?
			.into_iter()
			.map(|seat| HeldDuty {
				id: seat.name,
				duty_id: seat.duty_id,
			})
			.collect();
		card.thread_ids = Some(links);
		card.topology = Some(TeamDocument {
			revision: saved.revision,
			document: saved.document,
		});
	}
	Ok(card)
}

#[cfg(test)]
#[path = "topology_tests/fixtures.rs"]
pub(crate) mod test_fixtures;

#[cfg(test)]
mod tests {
	use super::{
		super::topology_requests::MIGRATION_MODE_EVENT_KIND,
		test_fixtures::{FixtureEnv, doc_with_handoff},
		*,
	};
	use crate::apps::execution::{
		models::event_records,
		test_database::{DatabaseFuture, database},
	};
	use crate::database::fixture::AccessFixture as _;
	use aidash_domain::topology::migration::{Mode, PieceRef};
	use rstest::rstest;
	use serde_json::json;

	fn updated_payload(
		run_id: Uuid,
		revision: i64,
		doc: &serde_json::Value,
		migration_id: &str,
	) -> serde_json::Value {
		json!({
			"run_id": run_id,
			"revision": revision,
			"links": {},
			"reasons": [],
			"document": doc,
			"runs": {},
			"migration": {
				"id": migration_id,
				"reason": "Split remaining chapters",
				"evidence": "PRIVATE_EVIDENCE_ANSWER",
				"from_revision": revision - 1,
				"to_revision": revision,
				"status": "completed",
				"mappings": [{
					"sources": ["piece-2-0"],
					"units": ["ch1", "ch2"],
					"destinations": [{
						"holder": "writer_b",
						"instruction": "PRIVATE_MAPPING_INSTRUCTION",
						"units": ["ch1", "ch2"]
					}]
				}]
			}
		})
	}

	#[rstest]
	#[tokio::test]
	async fn read_projects_current_migration_work_pieces_and_mode_with_redaction(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "topology-read-mig").await;
		let doc = doc_with_handoff(&["writer_a", "writer_b"]);

		let (card_id, run) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Migration Read Card").await;
				env.seed_saved_topology(tx, card_id, run.id, &doc, Some("SECRET_HANDOFF_BODY"))
					.await;
				env.store
					.event(
						tx,
						Some(card_id),
						MIGRATION_MODE_EVENT_KIND,
						json!({"mode": "approval_required", "by": "alice"}),
					)
					.await
					.unwrap();
				event_records::append(
					&mut **tx,
					Some(card_id),
					"topology.updated",
					updated_payload(run.id, 2, &doc, "mig-1"),
				)
				.await
				.unwrap();
				Ok((card_id, run))
			})
			.await;
		let _ = run;

		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		let res = read(&mut access, card_id).await;
		let card = access.finish(res).await.unwrap();

		assert_eq!(card.migration_mode, Some(Mode::ApprovalRequired));
		assert_eq!(
			card.work_pieces,
			vec![PieceRef {
				id: "piece-2-0".into(),
				holder: "writer_a".into(),
			}]
		);
		assert_eq!(card.migrations.len(), 1);
		assert_eq!(card.migrations[0].id, "mig-1");
		assert_eq!(card.migrations[0].from_revision, 1);
		assert_eq!(card.migrations[0].to_revision, 2);
		assert_eq!(card.migrations[0].status, "completed");
		assert_eq!(
			card.migrations[0].mappings[0].destinations[0].holder,
			"writer_b"
		);

		let serialized = serde_json::to_string(&card).unwrap();
		assert!(!serialized.contains("PRIVATE_MAPPING_INSTRUCTION"));
		assert!(!serialized.contains("PRIVATE_EVIDENCE_ANSWER"));
		assert!(!serialized.contains("SECRET_HANDOFF_BODY"));
	}

	#[rstest]
	#[tokio::test]
	async fn read_filters_hidden_migration_events_while_keeping_card_mode(
		#[from(database)] database: DatabaseFuture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "topology-read-hide").await;
		let doc = doc_with_handoff(&["writer_a", "writer_b"]);

		let (card_id, run) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Hidden Migration Card").await;
				env.seed_saved_topology(tx, card_id, run.id, &doc, None)
					.await;
				env.store
					.event(
						tx,
						Some(card_id),
						MIGRATION_MODE_EVENT_KIND,
						json!({"mode": "approval_required", "by": "alice"}),
					)
					.await
					.unwrap();
				event_records::append(
					&mut **tx,
					Some(card_id),
					"topology.updated",
					updated_payload(run.id, 2, &doc, "mig-hidden"),
				)
				.await
				.unwrap();
				Ok((card_id, run))
			})
			.await;

		env.hide_run_from(1, "bob", run.id).await;
		let mut access = Access::begin(&env.store, &env.bob).await.unwrap();
		let res = read(&mut access, card_id).await;
		let card = access.finish(res).await.unwrap();

		assert!(card.migrations.is_empty());
		assert_eq!(card.migration_mode, Some(Mode::ApprovalRequired));
	}

	#[rstest]
	#[tokio::test]
	async fn migrations_up_to_respects_sequence_cutoff(#[from(database)] database: DatabaseFuture) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "topology-mig-seq").await;
		let doc = doc_with_handoff(&["writer_a", "writer_b"]);

		let (card_id, first) = env
			.with_tx(async |tx| {
				let (card_id, run) = env.seed_conducted_card(tx, "Sequence Cutoff Card").await;
				let first = env
					.store
					.event(
						tx,
						Some(card_id),
						"topology.updated",
						updated_payload(run.id, 2, &doc, "mig-1"),
					)
					.await
					.unwrap();
				env.store
					.event(
						tx,
						Some(card_id),
						"topology.updated",
						updated_payload(run.id, 3, &doc, "mig-2"),
					)
					.await
					.unwrap();
				Ok((card_id, first))
			})
			.await;

		let first = crate::database::test_root(async |outside| {
			env.store
				.committed_event(outside, &env.tenancy, first)
				.await
		})
		.await
		.unwrap();
		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		let at_first = migrations_up_to(&mut access, card_id, Some(first.sequence))
			.await
			.unwrap();
		let all = migrations_up_to(&mut access, card_id, None).await.unwrap();
		access.finish(Ok::<_, Error>(())).await.unwrap();

		assert_eq!(
			at_first.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
			vec!["mig-1"]
		);
		assert_eq!(
			all.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
			vec!["mig-1", "mig-2"]
		);
	}
}
