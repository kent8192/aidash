//! Project the caller's readable top-level Threads into independently paged columns.
use super::card_work::{CardWork, Sources, Waits};
use crate::{
	Result,
	authorization::{access::Access, execution::conductor::Saved},
	database::native,
};
use aidash_domain::{Task, nodes::NodeName, threads::kanban::*};
use chrono::{DateTime, Duration, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

pub(super) struct Candidate {
	pub(super) duty_id: Option<Uuid>,
	pub(super) id: Uuid,
	title: String,
	pub(super) created_by: String,
	card_number: i64,
	created_at: DateTime<Utc>,
	closed_at: Option<DateTime<Utc>>,
	conducted: bool,
	has_team: bool,
	from_another_node: bool,
	pub(super) archived: bool,
}
crate::native_record!(Candidate {
	duty_id,
	id,
	title,
	created_by,
	card_number,
	created_at,
	closed_at,
	conducted,
	from_another_node,
	archived,
	has_team
});

pub(crate) async fn board(access: &mut Access, node: NodeName, cursors: &Cursors) -> Result<Board> {
	access.use_node(node.clone()).await?;
	let mut board = Board::default();
	let cutoff = recent_cutoff();
	for column in Column::ALL {
		let page = board.page_mut(column);
		let mut before = column.cursor(cursors);
		'scan: loop {
			let mut q = candidates(access, &node);
			q.and_where(Expr::col("archived_at").is_null())
				.and_where(card_duty().is_null())
				.and_where(column_candidates(column))
				.order_by(Alias::new("card_number"), Order::Desc)
				.limit(CARD_WINDOW as u64 + 1);
			if let Some(n) = before {
				q.and_where(Expr::col("card_number").lt(Expr::value(n)));
			}
			let rows: Vec<Candidate> = native::query_as(&q.to_string(PostgresQueryBuilder))
				.fetch_all(&mut **access.tx)
				.await?;
			let more = rows.len() > CARD_WINDOW;
			for row in rows {
				before = Some(row.card_number);
				if !access.allowed(row.id, "thread.read").await? {
					continue;
				}
				if let Some(placed) = card(access, row, Some(cutoff)).await?
					&& placed.card.column == column
				{
					if page.cards.len() == CARD_WINDOW {
						page.next_cursor = page.cards.last().map(|card| card.number);
						break 'scan;
					}
					page.cards.push(placed.into_tile(access).await?);
				}
			}
			if !more {
				break;
			}
		}
	}
	let mut open = candidates(access, &node);
	open.and_where(card_duty().is_not_null())
		.and_where(Expr::col("closed_at").is_null())
		.order_by(Alias::new("card_number"), Order::Desc);
	let rows: Vec<Candidate> = native::query_as(&open.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	for row in rows {
		push_duty_card(access, &mut board, row).await?;
	}

	let mut ended = BTreeMap::<Uuid, usize>::new();
	let mut cursor = None;
	loop {
		let mut closed = candidates(access, &node);
		closed
			.and_where(card_duty().is_not_null())
			.and_where(Expr::col("closed_at").is_not_null())
			.order_by(Alias::new("closed_at"), Order::Desc)
			.order_by(Alias::new("card_number"), Order::Desc)
			.limit(CARD_WINDOW as u64);
		if let Some((at, number)) = cursor {
			closed.and_where(
				Expr::col("closed_at")
					.lt(Expr::value(at))
					.or(Expr::col("closed_at")
						.eq(Expr::value(at))
						.and(Expr::col("card_number").lt(Expr::value(number)))),
			);
		}
		let full: Vec<_> = ended
			.iter()
			.filter(|(_, n)| **n >= 5)
			.map(|(id, _)| Expr::value(*id))
			.collect();
		if !full.is_empty() {
			closed.and_where(card_duty().is_not_in(full));
		}
		let rows: Vec<Candidate> = native::query_as(&closed.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **access.tx)
			.await?;
		let more = rows.len() == CARD_WINDOW;
		for row in rows {
			cursor = row.closed_at.map(|at| (at, row.card_number));
			let Some(duty) = row.duty_id else { continue };
			if ended.get(&duty).copied().unwrap_or_default() < 5
				&& push_duty_card(access, &mut board, row).await?
			{
				*ended.entry(duty).or_default() += 1;
			}
		}
		if !more {
			break;
		}
	}
	Ok(board)
}

/// An ended Card older than this is history: the board leaves it out.
pub(super) fn recent_cutoff() -> DateTime<Utc> {
	Utc::now() - Duration::days(RECENT_DAYS)
}

/// Every Card the board of `node` would consider for this viewer, Duty Cards
/// included, and the ended ones it archived since. The caller decides `thread.read` and the Root, as the board does.
pub(super) async fn report_candidates(
	access: &mut Access,
	node: &NodeName,
) -> Result<Vec<Candidate>> {
	let mut q = candidates(access, node);
	q.order_by(Alias::new("card_number"), Order::Desc);
	native::query_as(&q.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await
}

/// Maps each readable top-level Card Thread in `node` (both regular and Duty
/// Cards, with no 30-day cutoff) to its exact Kanban column for the viewer.
pub(crate) async fn card_columns(
	access: &mut Access,
	node: NodeName,
) -> Result<BTreeMap<Uuid, Column>> {
	let resource = access
		.node_resource(&node)
		.await
		.map_err(|error| match error {
			crate::Error::NotFound(_) => {
				crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
			}
			other => other,
		})?;
	access
		.require(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_READ,
		)
		.await?;
	access.set_node(node.clone());
	let mut q = candidates(access, &node);
	q.and_where(Expr::col("archived_at").is_null())
		.order_by(Alias::new("card_number"), Order::Desc);
	let rows: Vec<Candidate> = native::query_as(&q.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	let mut out = BTreeMap::new();
	for row in rows {
		if !access.allowed(row.id, "thread.read").await? {
			continue;
		}
		if let Some(root) = visible_root(access, row.id).await? {
			out.insert(row.id, classify(access, &row, &root).await?.column);
		}
	}
	Ok(out)
}

/// One page of the Cards that work in a named Scratch Space (#724), newest
/// first. It lists exactly the Cards the caller may read with `thread.read`,
/// skipping any other without a trace. Closed Cards stay until they are
/// archived, because writing in them can reopen them; the Kanban's recent
/// window does not apply here.
pub(crate) async fn space_cards(
	access: &mut Access,
	node: &NodeName,
	space: Uuid,
	before: Option<i64>,
) -> Result<(Vec<(Card, Option<Uuid>)>, Option<i64>)> {
	access.use_node(node.clone()).await?;
	let mut cards = Vec::new();
	let mut before = before;
	loop {
		let mut q = readable_candidates(access, node);
		q.and_where(Expr::col("archived_at").is_null())
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by(Alias::new("card_number"), Order::Desc)
			.limit(CARD_WINDOW as u64 + 1);
		if let Some(n) = before {
			q.and_where(Expr::col("card_number").lt(Expr::value(n)));
		}
		let rows: Vec<Candidate> = native::query_as(&q.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **access.tx)
			.await?;
		let more = rows.len() > CARD_WINDOW;
		for row in rows {
			before = Some(row.card_number);
			if !access.allowed(row.id, "thread.read").await? {
				continue;
			}
			let duty = row.duty_id;
			if let Some(placed) = card(access, row, None).await? {
				if cards.len() == CARD_WINDOW {
					let next = cards.last().map(|(card, _): &(Card, _)| card.number);
					return Ok((cards, next));
				}
				cards.push((placed.into_tile(access).await?, duty));
			}
		}
		if !more {
			return Ok((cards, None));
		}
	}
}

/// The number of Cards `space_cards` lists in a named Scratch Space across
/// every page, so the clear and delete confirmations can say "and N more"
/// without learning it from the page cache (#724). It applies the list's own
/// rules: `thread.read` on the Thread and a Root Task the caller can see.
pub(crate) async fn space_card_total(
	access: &mut Access,
	node: &NodeName,
	space: Uuid,
) -> Result<i64> {
	let mut q = base_candidates(access, node);
	q.column(Alias::new("id"))
		.and_where(Expr::col("archived_at").is_null())
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)));
	let sql = q.to_string(PostgresQueryBuilder);
	let ids: Vec<Uuid> = native::query_scalar(&sql)
		.scalar_all(&mut **access.tx)
		.await?;
	let mut total = 0;
	for id in ids {
		if !access.allowed(id, "thread.read").await? {
			continue;
		}
		if visible_root(access, id).await?.is_some() {
			total += 1;
		}
	}
	Ok(total)
}

async fn push_duty_card(access: &mut Access, board: &mut Board, row: Candidate) -> Result<bool> {
	let Some(duty) = row.duty_id else {
		return Ok(false);
	};
	if access.allowed(row.id, "thread.read").await?
		&& let Some(placed) = card(access, row, Some(DateTime::<Utc>::MIN_UTC)).await?
	{
		board
			.duty_stacks
			.entry(duty)
			.or_default()
			.push(placed.into_tile(access).await?);
		return Ok(true);
	}
	Ok(false)
}

fn card_duty() -> Expr {
	Expr::subquery(
		Query::select()
			.column(Alias::new("duty_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").equals((Alias::new("threads"), Alias::new("id"))))
			.and_where(Expr::col("parent_id").is_null())
			.and_where(Expr::col((Alias::new("threads"), Alias::new("conducted"))).eq(true))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_owned(),
	)
}

fn base_candidates(access: &Access, node: &NodeName) -> reinhardt::query::SelectStatement {
	let mut q = Query::select();
	q.from(Alias::new("threads"))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("node").eq(node.as_str()))
		.and_where(Expr::col("card_thread_id").is_null())
		.and_where(Expr::col("deleted_at").is_null())
		.and_where(
			Expr::col("id").not_in_subquery(
				Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.to_owned(),
			),
		);
	q
}

/// The columns the Kanban and the Scratch Space list need. The caller decides
/// visibility with `Access::allowed(_, "thread.read")`.
fn readable_candidates(access: &Access, node: &NodeName) -> reinhardt::query::SelectStatement {
	let mut q = base_candidates(access, node);
	q.columns(
		[
			"id",
			"title",
			"created_by",
			"card_number",
			"created_at",
			"closed_at",
			"conducted",
		]
		.map(Alias::new),
	)
	.expr_as(
		Expr::col("incoming_admission").is_not_null(),
		Alias::new("from_another_node"),
	)
	.expr_as(
		Expr::col("archived_at").is_not_null(),
		Alias::new("archived"),
	)
	.expr_as(root_has_team(), Alias::new("has_team"))
	.expr_as(card_duty(), Alias::new("duty_id"));
	q
}

/// The Kanban narrows its scan to Threads that are likely readable before it
/// applies `thread.read` to each Card. The Scratch Space list must not: a Card
/// readable through `thread.read` alone has to appear (#724 decision 3).
fn candidates(access: &Access, node: &NodeName) -> reinhardt::query::SelectStatement {
	let mut q = readable_candidates(access, node);
	q.and_where(
		Expr::col("conducted")
			.eq(false)
			.or(Expr::col("node_readable").eq(true))
			.or(Expr::col("created_by").eq(access.identity.subject.as_str())),
	);
	q
}

// The Conductor stage supplies the team for the latest Root Task here.
fn root_has_team() -> Expr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("subnode_journal_events"))
			.and_where(
				Expr::col("subnode").eq(Expr::col((Alias::new("threads"), Alias::new("id")))),
			)
			.to_owned(),
	)
}

/// The Thread `card` and the Threads nested in its Card.
fn card_threads(
	card: impl Into<reinhardt::query::SimpleExpr>,
) -> reinhardt::query::SelectStatement {
	let card = card.into();
	// A planned Task owns a Card under the root. Its workers run one level below it.
	let planned = Query::select()
		.column("id")
		.from_as("threads", "planned_cards")
		.and_where(Expr::col(("planned_cards", "card_thread_id")).eq(card.clone()))
		.and_where(Expr::col(("planned_cards", "deleted_at")).is_null())
		.to_owned();
	Query::select()
		.column(Alias::new("id"))
		.from_as(Alias::new("threads"), Alias::new("card_threads"))
		.and_where(
			Expr::col((Alias::new("card_threads"), Alias::new("id")))
				.eq(card.clone())
				.or(Expr::col((Alias::new("card_threads"), Alias::new("card_thread_id"))).eq(card))
				.or(Expr::col(("card_threads", "card_thread_id")).in_subquery(planned)),
		)
		.to_owned()
}

/// The time of the latest write anywhere in the Card of `card`.
pub(crate) fn last_write(
	card: impl Into<reinhardt::query::SimpleExpr>,
) -> reinhardt::query::SimpleExpr {
	Expr::subquery(
		Query::select()
			.expr(reinhardt::query::Func::max(Expr::col("created_at").into()))
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").in_subquery(card_threads(card)))
			.to_owned(),
	)
	.into()
}

fn open_review(card: reinhardt::query::SimpleExpr) -> reinhardt::query::SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1))
			.from_as("execution_completion_reviews", Alias::new("review"))
			.inner_join(
				"task_executions",
				Expr::col(("task_executions", "id")).equals(("review", "run_id")),
			)
			.and_where(Expr::col(("review", "thread_id")).eq(card))
			.and_where(Expr::col(("review", "status")).is_in(super::outcome::OPEN))
			.and_where(Expr::col(("task_executions", "phase")).eq("WAITING"))
			.and_where(Expr::col(("task_executions", "control")).ne("CANCELLED"))
			.to_owned(),
	)
	.into()
}

/// Whether an unanswered question or a pending approval anywhere in the Card
/// of `card` still waits on a person who can act. A question whose Run no
/// longer waits for it and that names no participant is owed by nobody, so it
/// must not keep the Card open forever. This predicate belongs to Thread retention only.
pub(crate) fn waits_on_person(
	card: impl Into<reinhardt::query::SimpleExpr>,
) -> reinhardt::query::SimpleExpr {
	let card = card.into();
	let request = Alias::new("human_requests");
	open_review(card.clone())
		.or(Expr::exists(
			Query::select()
				.expr(Expr::value(1))
				.from(request.clone())
				.and_where(Expr::col("thread_id").in_subquery(card_threads(card.clone())))
				.and_where(Expr::col("response").is_null())
				.and_where(
					Expr::col((request.clone(), Alias::new("participant_recipient")))
						.is_not_null()
						.or(Expr::exists(
							Query::select()
								.expr(Expr::value(1))
								.from(Alias::new("task_executions"))
								.and_where(
									Expr::col("pending_human_request_id")
										.eq(Expr::col((request, Alias::new("id")))),
								)
								.to_owned(),
						)),
				)
				.to_owned(),
		))
		.or(Expr::exists(
			Query::select()
				.expr(Expr::value(1))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("thread_id").in_subquery(card_threads(card)))
				.and_where(approval_wait())
				.to_owned(),
		))
}

pub(super) fn approval_wait() -> reinhardt::query::SimpleExpr {
	Expr::col("phase")
		.eq("WAITING")
		.and(Expr::cust("COALESCE(pending #>> '{data,reason}', '')").eq("approval"))
}

// Card, Task Plan Subnode and internal Participant Threads.
pub(super) fn progress_threads(
	card: impl Into<reinhardt::query::SimpleExpr>,
) -> reinhardt::query::SelectStatement {
	let card = card.into();
	Query::select()
		.column("id")
		.from_as("threads", Alias::new("nested"))
		.and_where(
			Expr::col(("nested", "id")).eq(card.clone()).or(Expr::col((
				"nested",
				"card_thread_id",
			))
			.in_subquery(card_threads(card))),
		)
		.to_owned()
}

fn has_intervention() -> reinhardt::query::SimpleExpr {
	Expr::exists(
		Query::select()
			.expr(Expr::value(1))
			.from("run_interventions")
			.inner_join(
				"task_executions",
				Expr::col(("task_executions", "id")).equals(("run_interventions", "run_id")),
			)
			.and_where(Expr::col(("run_interventions", "state")).eq("open"))
			.and_where(
				Expr::col(("task_executions", "thread_id"))
					.in_subquery(progress_threads(Expr::col(("threads", "id")))),
			)
			.to_owned(),
	)
	.into()
}

// Narrow each independent cursor to possible matches before applying the
// caller's Task, Run and human-request visibility to each Card.
fn column_candidates(column: Column) -> reinhardt::query::SimpleExpr {
	let thread_id = (Alias::new("threads"), Alias::new("id"));
	let root_status = Query::select()
		.column(Alias::new("status"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("thread_id").equals(thread_id.clone()))
		.and_where(Expr::col("parent_id").is_null())
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(1)
		.to_owned();
	let ended = Expr::subquery(root_status.clone()).is_in(["COMPLETED", "CANCELLED", "ABANDONED"]);
	match column {
		Column::Ended => Expr::col("closed_at")
			.is_not_null()
			.or(Expr::col("conducted").eq(false).and(ended)),
		Column::Planning => Expr::col("conducted")
			.eq(true)
			.and(Expr::col("closed_at").is_null()),
		Column::Doing => Expr::col("conducted")
			.eq(false)
			.or(root_has_team())
			.or(has_intervention())
			.and(ended.not()),
		Column::YourTurn => has_intervention()
			.or(open_review(Expr::col(thread_id.clone()).into()))
			.or(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from("human_requests")
					.and_where(
						Expr::col("thread_id")
							.in_subquery(progress_threads(Expr::col(thread_id.clone()))),
					)
					.and_where(Expr::col("response").is_null())
					.to_owned(),
			))
			.or(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from("task_executions")
					.and_where(
						Expr::col("thread_id")
							.in_subquery(progress_threads(Expr::col(thread_id.clone()))),
					)
					.and_where(approval_wait())
					.to_owned(),
			)),
		Column::Stuck => Expr::subquery(root_status)
			.is_in(["BLOCKED", "FAILED"])
			.or(has_intervention())
			.or(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("thread_id").equals(thread_id))
					.and_where(Expr::col("control").eq("PAUSED"))
					.to_owned(),
			)),
	}
}

async fn progress(
	access: &mut Access,
	root: Uuid,
	ids: &HashSet<Uuid>,
	sources: &mut Sources,
) -> Result<(Vec<aidash_domain::intervention::Summary>, bool, bool)> {
	use aidash_domain::{
		RunState, WaitingState,
		intervention::Resolver,
		run_state::{RawRun, decode},
	};
	// Avoid fetching execution contexts on the ordinary, unblocked path.
	let affected = native::query_scalar::<Uuid>(
		&Query::select()
			.column(("run_interventions", "run_id"))
			.from("run_interventions")
			.inner_join(
				"task_executions",
				Expr::col(("task_executions", "id")).equals(("run_interventions", "run_id")),
			)
			.and_where(
				Expr::col(("task_executions", "task_id"))
					.is_in(ids.iter().copied().map(Expr::value)),
			)
			.and_where(Expr::col(("run_interventions", "state")).eq("open"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **access.tx)
	.await?;
	if affected.is_empty() {
		return Ok((Vec::new(), false, false));
	}
	let live: Vec<RawRun> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from("task_executions")
			.and_where(Expr::col("task_id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.order_by("id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;

	let mut open =
		crate::apps::execution::repositories::interventions::summaries(&mut **access.tx, &affected)
			.await?;
	if open.is_empty() {
		return Ok((Vec::new(), false, false));
	}
	let mut progress = Progress::default();
	let mut summaries = Vec::new();
	let mut actions = HashSet::new();
	let tasks: HashSet<_> = live.iter().map(|r| r.metadata.task_id).collect();
	for raw in live {
		let m = raw.metadata.clone();
		if let Some(summary) = open.remove(&m.id) {
			if !access.run_visible(&m).await? {
				continue;
			}
			sources.run(&m);
			let thread = access.thread(m.thread_id).await?;
			let resource = access.resource("run", m.id, thread.attributes);
			if summary.resolvers.contains(&Resolver::RunControl)
				&& access.decide_shown(&resource, "run.control").await?
				|| summary.resolvers.contains(&Resolver::SendInput)
					&& access.decide_shown(&resource, "run.message").await?
				|| summary.resolvers.contains(&Resolver::DeclineCall)
					&& m.control == aidash_domain::RunControl::Paused
					&& raw.paused_call().is_some()
					&& crate::apps::identity::repositories::execution::details::may_decline_run(
						access,
						&raw.inspect(),
					)
					.await?
			{
				actions.insert(m.task_id);
			}
			progress.blocked.insert(m.task_id);
			summaries.push(summary);
		} else if let Ok((RunState::Waiting(wait), recovery)) = decode(m.phase, raw.pending)
			&& matches!(*wait, WaitingState::TaskWait { .. })
			&& recovery.team_wait
		{
			progress.waits.insert(
				m.task_id,
				recovery
					.team_tasks
					.into_iter()
					.filter(|t| tasks.contains(t))
					.collect(),
			);
		} else {
			progress.independent.insert(m.task_id);
		}
	}
	let blocked = progress.stalled(root);
	let can_act = blocked
		&& if progress.blocked.contains(&root) {
			actions.contains(&root)
		} else {
			!actions.is_empty()
		};
	Ok((summaries, blocked, can_act))
}

async fn visible_root(access: &mut Access, thread: Uuid) -> Result<Option<Task>> {
	let Some(root) = super::conducted::latest_root(access, thread).await? else {
		return Ok(None);
	};
	Ok(access.task_visible(&root).await?.then_some(root))
}

async fn card(
	access: &mut Access,
	row: Candidate,
	cutoff: Option<DateTime<Utc>>,
) -> Result<Option<Placed>> {
	let Some(root) = visible_root(access, row.id).await? else {
		return Ok(None);
	};
	let ended = ended_at(access, undated(&row, &root).into_iter().collect())
		.await?
		.remove(&root.id);
	place(access, row, root, ended, cutoff).await
}

impl Placed {
	/// Compute badges only after a column has admitted this row. Reports and
	/// column-only callers never need a Budget or Drive read.
	async fn into_tile(mut self, access: &mut Access) -> Result<Card> {
		super::outcome::badges(access, &self.root, &self.work, &mut self.card).await?;
		Ok(self.card)
	}
}

/// A Card in its column, with the work the viewer can read in it.
pub(super) struct Placed {
	pub(super) card: Card,
	pub(super) root: Task,
	pub(super) root_paused: bool,
	pub(super) team: Option<Saved>,
	pub(super) work: CardWork,
	pub(super) waits: Waits,
	/// The Runs that say whether the Card is stopped.
	pub(super) sources: Sources,
}

struct Ended {
	root: Uuid,
	at: DateTime<Utc>,
}
crate::native_record!(Ended { root, at });

/// The Root of an ended Card whose Thread does not record when it ended.
pub(super) fn undated(row: &Candidate, root: &Task) -> Option<Uuid> {
	(!row.conducted && Ending::from_root(root.status).is_some()).then_some(root.id)
}

/// When `roots` ended, by their Task events. One statement dates them all: a Node
/// keeps every Card it ever ended.
pub(super) async fn ended_at(
	access: &mut Access,
	roots: Vec<Uuid>,
) -> Result<BTreeMap<Uuid, DateTime<Utc>>> {
	if roots.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows: Vec<Ended> = native::query_as(
		&Query::select()
			.distinct_on([(Alias::new("tasks"), Alias::new("id"))])
			.expr_as(Expr::col(("tasks", "id")), Alias::new("root"))
			.expr_as(Expr::col(("events", "created_at")), Alias::new("at"))
			.from(Alias::new("events"))
			.inner_join(
				"tasks",
				Expr::col(("events", "thread_id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).is_in(roots.into_iter().map(Expr::value)))
			.and_where(Expr::col(("events", "kind")).is_in([
				"task.completed",
				"task.updated",
				"task.abandoned",
			]))
			.and_where(Expr::cust(
				"COALESCE(events.data->'task'->>'id',events.data->>'id') = tasks.id::text",
			))
			.and_where(Expr::cust(
				"COALESCE(events.data->'task'->>'status',events.data->>'status') = tasks.status",
			))
			.order_by(("tasks", "id"), Order::Asc)
			.order_by(("events", "sequence"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	Ok(rows.into_iter().map(|row| (row.root, row.at)).collect())
}

/// The App API needs only the column. Full Cards also show the work that
/// determined it, and reports keep the sources for that work.
struct Classification {
	column: Column,
	root_paused: bool,
	team: Option<Saved>,
	work: CardWork,
	waits: Waits,
	sources: Sources,
	interventions: Vec<aidash_domain::intervention::Summary>,
	playbooks: Option<aidash_domain::threads::playbooks::PlaybookView>,
}

async fn classify(access: &mut Access, row: &Candidate, root: &Task) -> Result<Classification> {
	let playbooks = crate::apps::identity::services::execution::conductor::plan::playbooks(
		access,
		row.id,
		Ending::from_root(root.status).is_none(),
	)
	.await?;
	let team = if row.has_team {
		crate::authorization::execution::conductor::saved(access, row.id).await?
	} else {
		None
	};
	let work = CardWork::read(
		access,
		row.id,
		root,
		team.as_ref().and_then(|team| team.subnode).map(|id| id.0),
	)
	.await?;
	let mut waits = Waits::read(access, root, &work).await?;
	if super::outcome::awaiting_viewer(access, root).await? {
		waits.actionable = true;
		waits.tasks.insert(root.id);
		waits.sources.owned = true;
		waits.reason = Some(YourTurnReason::CompletionReview);
	}
	let ids: HashSet<Uuid> = work.tasks.keys().copied().collect();
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(super::topology::root_execution(root.id))
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	let latest: Option<crate::domain::RunMetadata> = crate::database::query_as(&sql)
		.fetch_optional(&mut **access.tx)
		.await?;
	let mut sources = Sources::default();
	let mut legacy_pause = false;
	if let Some(run) = latest
		&& run.control == aidash_domain::RunControl::Paused
		&& !run
			.causes
			.current_wait
			.as_ref()
			.is_some_and(|wait| wait.kind == aidash_domain::run_state::WaitKind::IdentityStatus)
		&& access.run_visible(&run).await?
	{
		sources.run(&run);
		legacy_pause = true;
	}
	let (interventions, blocked, can_act) = progress(access, root.id, &ids, &mut sources).await?;
	let root_paused = blocked || legacy_pause && interventions.is_empty();
	let column = CardState {
		conducted: row.conducted,
		closed: row.closed_at.is_some(),
		root: root.status,
		root_paused,
		waiting_for_person: waits.actionable || can_act,
		has_team: row.has_team || !interventions.is_empty(),
	}
	.column();
	Ok(Classification {
		column,
		root_paused,
		team,
		work,
		waits,
		sources,
		interventions,
		playbooks,
	})
}

/// Place a Card whose Thread and Root the caller has checked. `ended` is what
/// [`ended_at`] knows of it. `None` means the Card ended before `cutoff`, or that
/// nothing says when it did.
pub(super) async fn place(
	access: &mut Access,
	row: Candidate,
	root: Task,
	ended: Option<DateTime<Utc>>,
	cutoff: Option<DateTime<Utc>>,
) -> Result<Option<Placed>> {
	let ending = Ending::from_root(root.status);
	let at = if !row.conducted && ending.is_some() {
		ended
	} else {
		row.closed_at
	};
	// The Scratch Space list (no cutoff) shows a closed Card until it is
	// archived, however old its closing is. The Kanban keeps hiding an ended
	// Card it cannot date from its task events.
	let at = if cutoff.is_none() {
		at.or(row.closed_at)
	} else {
		at
	};
	if let Some(cutoff) = cutoff
		&& ending.is_some()
		&& at.is_none_or(|at| at < cutoff)
	{
		return Ok(None);
	}
	let Classification {
		column,
		root_paused,
		team,
		work,
		waits,
		sources,
		interventions,
		playbooks,
	} = classify(access, &row, &root).await?;
	let mut counts = BTreeMap::new();
	for task in work.tasks.values() {
		*counts.entry(task.status.as_str().to_owned()).or_default() += 1;
	}
	let sql = Query::select()
		.column(Alias::new("created_at"))
		.from(Alias::new("events"))
		.and_where(Expr::col("thread_id").eq(Expr::value(row.id)))
		.order_by(Alias::new("sequence"), Order::Desc)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	let last = native::query_scalar(&sql)
		.scalar_optional(&mut **access.tx)
		.await?
		.unwrap_or(row.created_at);
	let capacity_wait = native::query_scalar::<String>(
		&Query::select()
			.column(Alias::new("reason"))
			.from(Alias::new("execution_task_capacity_waits"))
			.and_where(Expr::col("task_id").is_in(work.tasks.keys().copied().map(Expr::value)))
			.order_by(Alias::new("since"), reinhardt::query::Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let closes_at = if row.conducted
		&& row.closed_at.is_none()
		&& root.status == aidash_domain::TaskStatus::Failed
	{
		idle_failure(access, row.id, row.created_at).await?
	} else {
		None
	};
	// Lineage belongs to the Thread's first Root; later Roots add to the same log.
	let has_tainted_deliverables = match super::lineage::root_task_id_of_thread_in(
		&mut **access.tx,
		&access.identity.tenant,
		row.id,
	)
	.await?
	{
		Some(origin) => !super::lineage::roots_with_confirmed_taints_in(
			&mut **access.tx,
			&access.identity.tenant,
			&[origin],
		)
		.await?
		.is_empty(),
		None => false,
	};
	let same_family_judge = root_same_family_judge(&mut **access.tx, &root).await?;
	let card = Card {
		thread_id: row.id,
		number: row.card_number,
		title: row.title,
		conducted: row.conducted,
		from_another_node: row.from_another_node,
		why: team.as_ref().map(|t| t.document.why_entry_exit.clone()),
		participant_count: team
			.as_ref()
			.map(|t| u32::try_from(t.document.participants.len()).unwrap_or(u32::MAX)),
		requester: row.created_by,
		column,
		ending,
		open_questions: waits.questions,
		open_approvals: waits.approvals,
		interventions,
		tasks_by_status: counts,
		last_changed_at: last,
		closed_at: at,
		closes_at,
		capacity_wait,
		playbooks,
		has_tainted_deliverables,
		changed_file_count: None,
		fold_status: None,
		goal_verdict: None,
		flow_spend_nanocredits: None,
		budget_limit_nanocredits: None,
		your_turn_reason: (column == Column::YourTurn)
			.then(|| waits.reason.unwrap_or(YourTurnReason::Intervention)),
		same_family_judge,
	};
	Ok(Some(Placed {
		card,
		root,
		root_paused,
		team,
		work,
		waits,
		sources,
	}))
}

/// Whether the Root Task's latest/adopted Goal verdict used a same-family
/// judge fallback (ADR 0270). `None` when no Goal verdict exists.
async fn root_same_family_judge(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	root: &Task,
) -> Result<Option<bool>> {
	if root.status.is_terminal()
		&& let Some(settlement) =
			crate::apps::execution::repositories::settlement::latest_for_task_in(tx, root.id)
				.await?
	{
		return Ok(settlement
			.outcome()
			.verdict_ref()
			.map(|verdict| verdict.same_family_judge()));
	}
	let Some(goal) = root.goal.as_deref() else {
		return Ok(None);
	};
	let verdicts = super::goals::detail(tx, root).await?.verdicts;
	Ok(verdicts
		.into_iter()
		.rfind(|verdict| verdict.goal == goal)
		.map(|verdict| verdict.same_family_judge))
}

/// A Card's last write, whether it waits on a person, its Root's failure time
/// and its Root's status.
type IdleCard = (
	Option<DateTime<Utc>>,
	bool,
	Option<DateTime<Utc>>,
	Option<aidash_domain::TaskStatus>,
);

/// The closing time to announce on a failed conducted Card. The Root's
/// status, its failure time and the last write are re-read here, with the same
/// rule the retention sweep applies, so a Card never announces a close for a
/// Thread that was reopened or that already passed its closing time.
async fn idle_failure(
	access: &mut Access,
	thread: Uuid,
	created_at: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
	use aidash_domain::threads::idle_failure::{Decision, IdleFailure};
	let root_status = Query::select()
		.column(Alias::new("status"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("parent_id").is_null())
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(1)
		.to_owned();
	let sql = Query::select()
		.expr_as(last_write(Expr::value(thread)), Alias::new("last_write"))
		.expr_as(waits_on_person(Expr::value(thread)), Alias::new("waiting"))
		.column(Alias::new("root_failed_at"))
		.expr_as(Expr::subquery(root_status), Alias::new("root"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_string(PostgresQueryBuilder);
	let (last_write, waiting, root_failed_at, root): IdleCard = native::query_as(&sql)
		.columns(&["last_write", "waiting", "root_failed_at", "root"])
		.fetch_one(&mut **access.tx)
		.await?;
	let Some(root) = root else {
		return Ok(None);
	};
	let state = IdleFailure {
		root,
		root_failed_at,
		last_write: last_write.unwrap_or(created_at),
		waiting_for_person: waiting,
	};
	Ok(match state.decide(Utc::now()) {
		Decision::Notice { closes_at } => Some(closes_at),
		// The closing time has passed: the notice period is over and the next
		// sweep closes the Thread.
		Decision::Close | Decision::Keep => None,
	})
}
