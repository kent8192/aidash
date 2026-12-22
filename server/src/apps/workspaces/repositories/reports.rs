//! What one viewer may know of the work on a Node or a Card (ADR 0253 Section
//! 5.6). Nothing is stored: every read decides each Thread, Task and Run under
//! the caller's own `Access` and counts the rows a silent Node hid (ADR 0133).
//!
//! The Kanban decides which Cards there are and where they stand; this module
//! only counts what they hold. A Conductor's plan and wake use [`collect`] for
//! their own Card, so all of them agree for the same viewer.

use super::{
	card_work::{CardWork, Silence, Sources, Waits},
	kanban, lineage,
};
use crate::{
	Result,
	apps::execution::repositories::settlement::{self, TaskSettlement},
	authorization::{
		access::Access,
		execution::conductor::{
			Saved,
			plan::{self, TeamSight},
		},
	},
	database::native,
};
use aidash_application::ports::execution::PlanFailure;
use aidash_domain::{
	RunControl, RunMetadata, Task, TaskStatus,
	nodes::NodeName,
	run_state::{self, RunActivity, RunControlState, WaitKind},
	settlement::{
		CurrentWorkState, DeliverableCounts, EndedCardHistory, FailedWorkSummary, LineageGraph,
		ReportSnapshot, ScopedWorkProjection, SettledDisposition, SettledOutcomeCounts,
		SettlementFacts, SettlementId, StopReason, StoppedCardSummary, ViewerProjectionScope,
		WorkItemRollupInput, build_rollup, current_state_from_task_and_settlement,
		current_state_of_running_item, settlement_failure, summarize_queue_items,
	},
	threads::kanban::{Column, Ending},
	topology::{
		task_plan::ActivePlan,
		work_queue::{QueueItemRecord, QueueItemStatus},
	},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// One Card as the caller already read it.
pub(crate) struct CardScope<'a> {
	pub(crate) thread: Uuid,
	pub(crate) owner: bool,
	pub(crate) root: &'a Task,
	pub(crate) work: &'a CardWork,
	pub(crate) waits: &'a Waits,
	pub(crate) plan: &'a ActivePlan,
	/// The Subnode Thread of each plan entry.
	pub(crate) subnodes: &'a BTreeMap<String, Uuid>,
	/// The teams of the plan by Subnode Thread, and a team the Card runs without
	/// a plan by the Card's own Thread.
	pub(crate) teams: BTreeMap<Uuid, &'a Saved>,
}

/// How much a caller needs to know of each piece of work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Detail {
	/// States and counts. An end that its Task's status already tells is not
	/// looked into, which keeps the interactive plan read short.
	Counts,
	/// Also how each piece ended, for `outcomes`, `failed` and `stopped`.
	Facts,
}

#[derive(Default)]
pub(crate) struct CardProjection {
	pub(crate) items: Vec<WorkItemRollupInput>,
	pub(crate) silence: Silence,
	pub(crate) deliverables: DeliverableCounts,
	pub(crate) outcomes: SettledOutcomeCounts,
	pub(crate) failed: Vec<FailedWorkSummary>,
	/// The technical failures that ended Tasks of the Card, newest first.
	pub(crate) causes: Vec<PlanFailure>,
	/// How the Root's current attempt ended.
	root: Option<SettlementFacts>,
	root_tainted: bool,
	/// Present when the viewer may see a team that has Work Queues.
	queues: Option<Vec<QueueItemStatus>>,
	/// The records this projection read.
	sources: Sources,
}

/// The Runs a projection needs, each decided once.
#[derive(Default)]
struct RunSight {
	runs: BTreeMap<Uuid, RunMetadata>,
	latest: BTreeMap<Uuid, Uuid>,
	readable: BTreeMap<Uuid, bool>,
	/// The latest Runs that are suspended on something other than a person.
	suspended: BTreeSet<Uuid>,
}

struct Continuation {
	id: Uuid,
	pending: serde_json::Value,
}
crate::native_record!(Continuation { id, pending });

fn run_columns() -> impl Iterator<Item = Alias> {
	crate::database::RUN_METADATA_COLUMNS
		.iter()
		.copied()
		.map(Alias::new)
}

impl RunSight {
	/// The latest Run of each of `tasks`.
	async fn latest_of(access: &mut Access, tasks: &[Uuid]) -> Result<Self> {
		let mut sight = Self::default();
		if tasks.is_empty() {
			return Ok(sight);
		}
		let runs: Vec<RunMetadata> = crate::database::query_as(
			&Query::select()
				.distinct_on([Alias::new("task_id")])
				.columns(run_columns())
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
				.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
				.order_by(Alias::new("task_id"), Order::Asc)
				.order_by(Alias::new("created_at"), Order::Desc)
				.order_by(Alias::new("id"), Order::Desc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for run in runs {
			sight.latest.insert(run.task_id, run.id);
			sight.runs.insert(run.id, run);
		}
		sight.find_suspended(access).await?;
		Ok(sight)
	}

	/// Tell the Runs that wait for a timer, an outage, a retry, room or other work
	/// from those that run, by the same rule that wakes them (ADR 0231).
	async fn find_suspended(&mut self, access: &mut Access) -> Result<()> {
		let mut active = Vec::new();
		for run in self.runs.values().filter(|run| !run.phase.is_terminal()) {
			match run.control {
				RunControl::Paused => {
					self.suspended.insert(run.id);
				}
				RunControl::Active => active.push(run.id),
				RunControl::Cancelled => {}
			}
		}
		if active.is_empty() {
			return Ok(());
		}
		let rows: Vec<Continuation> = native::query_as(
			&Query::select()
				.columns(["id", "pending"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").is_in(active.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for row in rows {
			let run = &self.runs[&row.id];
			// A state this version cannot read says nothing about a wait.
			let Ok((state, recovery)) = run_state::decode(run.phase, row.pending) else {
				continue;
			};
			let settling = run
				.causes
				.current_wait
				.as_ref()
				.is_some_and(|wait| wait.kind == WaitKind::Settle);
			let activity = RunActivity::derive(
				&state,
				&recovery,
				RunControlState::Active,
				settling.then_some(None),
			);
			if activity.waits_on_system() {
				self.suspended.insert(row.id);
			}
		}
		Ok(())
	}

	async fn load(&mut self, access: &mut Access, ids: BTreeSet<Uuid>) -> Result<()> {
		let missing: Vec<Uuid> = ids
			.into_iter()
			.filter(|id| !self.runs.contains_key(id))
			.collect();
		if missing.is_empty() {
			return Ok(());
		}
		let runs: Vec<RunMetadata> = crate::database::query_as(
			&Query::select()
				.columns(run_columns())
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
				.and_where(Expr::col("id").is_in(missing.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		self.runs.extend(runs.into_iter().map(|run| (run.id, run)));
		Ok(())
	}

	fn latest(&self, task: Uuid) -> Option<&RunMetadata> {
		self.latest.get(&task).and_then(|run| self.runs.get(run))
	}

	/// Whether the viewer may use what `run` says. A Run that is gone says
	/// nothing. One that is readable becomes a source of the projection.
	async fn shows(
		&mut self,
		access: &mut Access,
		out: &mut CardProjection,
		run: Uuid,
	) -> Result<bool> {
		if let Some(readable) = self.readable.get(&run) {
			return Ok(*readable);
		}
		let readable = match self.runs.get(&run) {
			Some(row) => {
				let readable = out.silence.run(access, row).await?;
				if readable {
					out.sources.run(row);
				}
				readable
			}
			None => false,
		};
		self.readable.insert(run, readable);
		Ok(readable)
	}

	/// Whether the viewer may use an end that names no Run. It rests on every
	/// Task that worked for `task` and on the Run each of them had, so one hidden
	/// piece keeps the whole back.
	async fn shows_work(
		&mut self,
		access: &mut Access,
		out: &mut CardProjection,
		readable: &BTreeMap<Uuid, &Task>,
		workers: Option<&BTreeSet<Uuid>>,
		task: Uuid,
	) -> Result<bool> {
		for worker in std::iter::once(&task).chain(workers.into_iter().flatten()) {
			if !readable.contains_key(worker) {
				return Ok(false);
			}
			if let Some(run) = self.latest.get(worker).copied()
				&& !self.shows(access, out, run).await?
			{
				return Ok(false);
			}
		}
		Ok(true)
	}
}

/// A Work Queue item: the team's key in [`CardScope::teams`], the queue and the
/// item ID.
type ItemKey<'a> = (Uuid, &'a str, &'a str);

/// The rows of one Card the viewer may use, before anything is counted.
struct Readable<'a> {
	tasks: BTreeMap<Uuid, &'a Task>,
	/// Teams whose queues the viewer may see, with the Thread that shows them.
	/// The team's key names its items on record; the Thread never does.
	queues: BTreeMap<Uuid, Uuid>,
	items: BTreeMap<Uuid, ItemKey<'a>>,
	/// The Tasks whose latest Run is suspended on something other than a person.
	suspended: BTreeSet<Uuid>,
	failures: BTreeMap<Uuid, u64>,
	/// The Tasks whose latest settlement the viewer may use.
	ended: BTreeSet<Uuid>,
}

/// The Thread each team works in, by its Subnode. A team is named by the Thread
/// its journal is on, which is the parent of this one.
async fn work_threads(
	access: &mut Access,
	cards: &[CardScope<'_>],
) -> Result<BTreeMap<Uuid, Uuid>> {
	let ids: Vec<Uuid> = cards
		.iter()
		.flat_map(|card| card.teams.values())
		.filter_map(|team| team.subnode)
		.map(|subnode| subnode.0)
		.collect();
	if ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	native::query(
		&Query::select()
			.columns(["id", "thread_id"].map(Alias::new))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?
	.into_iter()
	.map(|row| -> Result<(Uuid, Uuid)> { Ok((row.try_get("id")?, row.try_get("thread_id")?)) })
	.collect()
}

/// The Tasks and queues of `card` the viewer may see. A queue shows whole or not
/// at all, by the rule the Conductor's plan uses for a team.
async fn readable<'a>(
	access: &mut Access,
	card: &'a CardScope<'a>,
	work_threads: &BTreeMap<Uuid, Uuid>,
	detail: Detail,
	out: &mut CardProjection,
) -> Result<Readable<'a>> {
	out.silence.merge(&card.work.silence);
	out.silence.merge(&card.waits.silence);
	out.sources.merge(&card.waits.sources);
	let mut threads = card.work.threads.clone();
	let mut tasks = BTreeMap::new();
	for task in card.work.tasks.values() {
		out.sources.task(task);
		tasks.insert(task.id, task);
	}
	let mut queues = BTreeMap::new();
	let mut items = BTreeMap::new();
	for (&key, &team) in &card.teams {
		if team.runtime.queues.is_empty() {
			continue;
		}
		let thread = team
			.subnode
			.filter(|_| key == card.thread)
			.and_then(|subnode| work_threads.get(&subnode.0).copied())
			.unwrap_or(key);
		let shown = match threads.get(&thread) {
			Some(shown) => *shown,
			None => {
				let shown = out.silence.thread(access, thread).await?;
				threads.insert(thread, shown);
				shown
			}
		};
		if !shown {
			continue;
		}
		if card.owner {
			// The owner is shown every queue. Only a report keeps what it read,
			// so only a report asks who else would be shown this one.
			if detail == Detail::Facts {
				let sight = Box::pin(TeamSight::of(access, thread, team)).await?;
				if sight.visible {
					out.sources.merge(&sight.sources);
				} else {
					out.sources.owned = true;
				}
			}
		} else {
			let sight = Box::pin(TeamSight::of(access, thread, team)).await?;
			for (row, node) in sight.silent {
				out.silence.note(row, node);
			}
			if !sight.visible {
				continue;
			}
			out.sources.merge(&sight.sources);
		}
		out.sources.threads.insert(thread);
		queues.insert(key, thread);
		items.extend(
			team.item_tasks()
				.into_iter()
				.map(|(task, (queue, item))| (task, (key, queue, item))),
		);
	}
	Ok(Readable {
		tasks,
		queues,
		items,
		suspended: BTreeSet::new(),
		failures: BTreeMap::new(),
		ended: BTreeSet::new(),
	})
}

/// Every Task that works for one of `items`, readable or not, with its Item Task.
async fn workers(access: &mut Access, items: &[Uuid]) -> Result<BTreeMap<Uuid, Uuid>> {
	if items.is_empty() {
		return Ok(BTreeMap::new());
	}
	native::query(
		&Query::select()
			.columns(["id", "work_queue_item_task_id"].map(Alias::new))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(
				Expr::col("work_queue_item_task_id").is_in(items.iter().copied().map(Expr::value)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?
	.into_iter()
	.map(|row| -> Result<(Uuid, Uuid)> {
		Ok((row.try_get("id")?, row.try_get("work_queue_item_task_id")?))
	})
	.collect()
}

/// What the lineage of a Card says about its work.
struct Marks<'a> {
	graph: Option<&'a LineageGraph>,
	/// The Thread each team works in, by its Subnode.
	work_threads: &'a BTreeMap<Uuid, Uuid>,
	/// Tainted work by its name in the lineage: a Task ID, a queue item or a
	/// plan entry.
	work: BTreeSet<String>,
	/// Whoever has inputs of its own on record. Its own inputs and waivers decide,
	/// not those of the plan entry it works in.
	consumers: BTreeSet<&'a str>,
	/// Tainted plan entries by Subnode Thread.
	teams: BTreeSet<Uuid>,
}

impl<'a> Marks<'a> {
	fn of(
		card: &CardScope<'_>,
		graph: Option<&'a LineageGraph>,
		work_threads: &'a BTreeMap<Uuid, Uuid>,
	) -> Self {
		let Some(graph) = graph else {
			return Self {
				graph: None,
				work_threads,
				work: BTreeSet::new(),
				consumers: BTreeSet::new(),
				teams: BTreeSet::new(),
			};
		};
		let mut work = graph.tainted_work();
		work.extend(card.plan.taint_affected_tasks(graph));
		let teams = card
			.subnodes
			.iter()
			.filter(|(entry, _)| work.contains(entry.as_str()))
			.map(|(_, thread)| *thread)
			.collect();
		Self {
			graph: Some(graph),
			work_threads,
			work,
			consumers: graph
				.consumptions()
				.iter()
				.map(|input| input.consumer_task.as_str())
				.collect(),
			teams,
		}
	}

	fn task(&self, card: &CardScope<'_>, task: &Task) -> bool {
		let id = task.id.to_string();
		if self.work.contains(&id) {
			return true;
		}
		!self.consumers.contains(id.as_str())
			&& self
				.teams
				.iter()
				.any(|thread| works_in(card, self.work_threads, *thread, task))
	}

	/// `workers` are the Tasks of the item's current attempt. What an earlier
	/// attempt made is not the item's result.
	fn item(&self, team: Uuid, name: &str, workers: &BTreeSet<Uuid>) -> bool {
		let workers: Vec<String> = workers.iter().map(Uuid::to_string).collect();
		if self.work.contains(name) || workers.iter().any(|id| self.work.contains(id)) {
			return true;
		}
		self.teams.contains(&team)
			&& !self.consumers.contains(name)
			&& !workers
				.iter()
				.any(|id| self.consumers.contains(id.as_str()))
	}

	/// The readable Deliverables. `made` counts them where no taint made it
	/// necessary to load the lineage itself.
	fn deliverables(
		&self,
		made: Option<&BTreeMap<String, u64>>,
		shown: impl Fn(&str) -> bool,
	) -> DeliverableCounts {
		let mut counts = DeliverableCounts::default();
		if let Some(graph) = self.graph {
			for (id, output) in graph.produced() {
				if shown(output.producer_task()) {
					counts.produced += 1;
					counts.tainted += u64::from(graph.is_tainted(*id));
				}
			}
			return counts;
		}
		counts.produced = made
			.into_iter()
			.flatten()
			.filter(|(producer, _)| shown(producer.as_str()))
			.map(|(_, made)| made)
			.sum();
		counts
	}
}

/// Whether `task` is the work of the team whose journal is on `thread`.
fn works_in(
	card: &CardScope<'_>,
	work_threads: &BTreeMap<Uuid, Uuid>,
	thread: Uuid,
	task: &Task,
) -> bool {
	task.thread_id == thread
		|| card.teams.get(&thread).is_some_and(|team| {
			team.subnode
				.and_then(|subnode| work_threads.get(&subnode.0))
				.is_some_and(|works| *works == task.thread_id)
				|| team.runtime.node_tasks.contains_key(&task.id)
				|| team
					.runtime
					.members
					.values()
					.chain(team.runtime.draining_members.values())
					.any(|member| member.task == task.id)
		})
}

/// Whether the state shown for a piece of work agrees with `facts`. A Fold
/// conflict fails an item whose Task completed; that Task's end does not
/// explain it.
fn explains(state: CurrentWorkState, facts: &SettlementFacts) -> bool {
	(state == CurrentWorkState::Completed) == (facts.disposition == SettledDisposition::Completed)
}

/// Count the work of `cards` for the viewer of `access`. The statements do not
/// grow with the number of Cards, Tasks or earlier attempts; the policy
/// decisions grow with the rows they are about.
pub(crate) async fn collect(
	access: &mut Access,
	cards: &[CardScope<'_>],
	detail: Detail,
) -> Result<Vec<CardProjection>> {
	let mut projections = Vec::with_capacity(cards.len());
	let mut shown = Vec::with_capacity(cards.len());
	let work_threads = work_threads(access, cards).await?;
	for card in cards {
		let mut out = CardProjection::default();
		shown.push(readable(access, card, &work_threads, detail, &mut out).await?);
		projections.push(out);
	}

	let tenant = access.identity.tenant.clone();
	let tasks: Vec<Uuid> = shown
		.iter()
		.flat_map(|rows| rows.tasks.keys().copied())
		.collect();
	// An Item Task is one even where its queue is hidden.
	let item_tasks: Vec<Uuid> = shown
		.iter()
		.flat_map(|rows| rows.items.keys())
		.chain(&tasks)
		.copied()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	let item_of = workers(access, &item_tasks).await?;
	let mut workers_of = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
	for (&task, &item) in &item_of {
		workers_of.entry(item).or_default().insert(task);
	}
	let mut runs = RunSight::latest_of(access, &tasks).await?;
	let settled = settlement::latest_of_tasks_in(&mut **access.tx, &tenant, &tasks).await?;
	let mut failed = BTreeMap::<Uuid, Vec<(Option<Uuid>, u64)>>::new();
	for row in settlement::failed_attempts_of_tasks_in(&mut **access.tx, &tenant, &tasks).await? {
		failed
			.entry(row.task)
			.or_default()
			.push((row.run, row.attempts));
	}
	let earlier = failed
		.values()
		.flatten()
		.filter_map(|(run, _)| *run)
		.collect();
	runs.load(access, earlier).await?;

	let mut answered = Vec::<SettlementId>::new();
	let mut ended_by = Vec::with_capacity(cards.len());
	for (rows, out) in shown.iter_mut().zip(&mut projections) {
		let mut causes = Vec::<(Uuid, Uuid, &TaskSettlement)>::new();
		for (&id, task) in &rows.tasks {
			// The failure of an attempt says why the Task ended when it is the
			// one that ended it.
			let last = settled.get(&id).filter(|end| {
				task.status == TaskStatus::Failed
					&& end.run.is_none_or(|run| runs.latest.get(&id) == Some(&run))
			});
			if !task.status.is_terminal()
				&& let Some(run) = runs.latest(id).map(|run| run.id)
				&& runs.suspended.contains(&run)
				&& runs.shows(access, out, run).await?
			{
				rows.suspended.insert(id);
			}
			for (run, attempts) in failed.get(&id).into_iter().flatten() {
				let readable = match run {
					Some(run) => runs.shows(access, out, *run).await?,
					None => {
						runs.shows_work(access, out, &rows.tasks, workers_of.get(&id), id)
							.await?
					}
				};
				if readable {
					*rows.failures.entry(id).or_default() += attempts;
					if let Some(end) = last.filter(|end| end.run == *run)
						&& settlement_failure(end.record.outcome()).is_some()
					{
						causes.push((id, task.thread_id, end));
						answered.push(end.record.id());
					}
				}
			}
			let Some(end) = settled.get(&id).filter(|_| task.status.is_terminal()) else {
				continue;
			};
			if detail == Detail::Counts
				&& (task.status != TaskStatus::Completed || end.record.outcome().is_completed())
			{
				continue;
			}
			// An end of an earlier attempt says nothing about this one.
			let current = end.run.is_none_or(|run| runs.latest.get(&id) == Some(&run));
			if current
				&& runs
					.shows_work(access, out, &rows.tasks, workers_of.get(&id), id)
					.await?
			{
				rows.ended.insert(id);
				answered.push(end.record.id());
			}
		}
		causes.sort_by_key(|(_, _, end)| std::cmp::Reverse(end.record.settled_at()));
		ended_by.push(causes);
	}
	// A call nobody recorded keeps its failure with a person until somebody has
	// answered for it, so the wake needs the answers as much as a report does.
	let answers = settlement::acknowledgements_of_in(&mut **access.tx, &answered).await?;
	for (causes, out) in ended_by.into_iter().zip(&mut projections) {
		out.causes = causes
			.into_iter()
			.filter_map(|(task, thread, end)| {
				let failure = settlement_failure(end.record.outcome())?;
				let given = answers.get(&end.record.id()).map_or(&[][..], Vec::as_slice);
				let retry_class = end.record.effective_retry_class(given);
				Some(PlanFailure::new(task, thread, failure, retry_class))
			})
			.collect();
	}

	// An item that ended while it waited has no Task to find its end by.
	let mut waited = Vec::new();
	if detail == Detail::Facts {
		for (card, rows) in cards.iter().zip(&shown) {
			for key in rows.queues.keys() {
				for (queue, runtime) in &card.teams[key].runtime.queues {
					let items = runtime.state.items.iter();
					waited.extend(
						items
							.filter(|(_, item)| item.status == QueueItemStatus::Cancelled)
							.map(|(id, _)| SettlementId::for_unstarted_item(*key, queue, id)),
					);
				}
			}
		}
	}
	let waited = settlement::by_ids_in(&mut **access.tx, &tenant, &waited).await?;

	let threads: Vec<Uuid> = cards.iter().map(|card| card.thread).collect();
	let origins = lineage::lineage_roots_in(&mut **access.tx, &tenant, &threads).await?;
	let roots: Vec<Uuid> = origins.values().copied().collect();
	let mut graphs = BTreeMap::new();
	for root in lineage::roots_with_confirmed_taints_in(&mut **access.tx, &tenant, &roots).await? {
		let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root).await?;
		graphs.insert(root, graph);
	}
	let clean: Vec<Uuid> = roots
		.into_iter()
		.filter(|root| !graphs.contains_key(root))
		.collect();
	let made = lineage::produced_counts_in(&mut **access.tx, &tenant, &clean).await?;

	for ((card, rows), out) in cards.iter().zip(&shown).zip(&mut projections) {
		let origin = origins.get(&card.thread);
		let marks = Marks::of(
			card,
			origin.and_then(|root| graphs.get(root)),
			&work_threads,
		);
		let facts = |task: Uuid| -> Option<SettlementFacts> {
			let end: &TaskSettlement = settled.get(&task).filter(|_| rows.ended.contains(&task))?;
			let answers = answers.get(&end.record.id()).map_or(&[][..], Vec::as_slice);
			Some(SettlementFacts::new(&end.record, answers))
		};

		let mut any_tainted = false;
		let mut root_at = None;
		for (&id, &task) in &rows.tasks {
			let item = item_of.get(&id).unwrap_or(&id);
			if rows.items.contains_key(item) {
				continue;
			}
			let end = settled.get(&id).filter(|_| rows.ended.contains(&id));
			let state = current_state_from_task_and_settlement(
				task.status,
				card.waits.tasks.contains(&id),
				rows.suspended.contains(&id),
				end.map(|end| end.record.outcome()),
			);
			let tainted = marks.task(card, task);
			any_tainted |= tainted;
			let facts = (detail == Detail::Facts)
				.then(|| facts(id).filter(|facts| explains(state, facts)))
				.flatten();
			if let Some(facts) = &facts {
				out.outcomes.record(facts);
			}
			if state == CurrentWorkState::Failed {
				out.failed.push(FailedWorkSummary {
					thread_id: task.thread_id,
					task_id: Some(id),
					queue: None,
					item_id: None,
					settlement: facts.clone(),
					tainted,
				});
			}
			if id == card.root.id {
				root_at = Some(out.items.len());
				out.root = facts;
			}
			out.items.push(WorkItemRollupInput {
				current_state: state,
				tainted,
				historical_failed_attempts: rows.failures.get(&id).copied().unwrap_or_default(),
			});
		}

		let mut failures = BTreeMap::<ItemKey<'_>, u64>::new();
		for (task, key) in &rows.items {
			*failures.entry(*key).or_default() +=
				rows.failures.get(task).copied().unwrap_or_default();
		}
		for (&key, &thread) in &rows.queues {
			let team = card.teams[&key];
			let statuses = out.queues.get_or_insert_default();
			for (queue, runtime) in &team.runtime.queues {
				for (id, item) in &runtime.state.items {
					statuses.push(item.status);
					let current = current_workers(item, &workers_of);
					let state = current_state_of_running_item(
						item.status,
						!current.is_disjoint(&card.waits.tasks),
						!current.is_disjoint(&rows.suspended),
					);
					let name = (key, queue.as_str(), id.as_str());
					let tainted = marks.item(
						key,
						&lineage::work_queue_consumer_key(key, queue, id),
						&current,
					);
					any_tainted |= tainted;
					let facts = waited
						.get(&SettlementId::for_unstarted_item(key, queue, id))
						.map(|end| SettlementFacts::new(end, &[]))
						.or_else(|| {
							item.child_task_id
								.filter(|_| detail == Detail::Facts && item.status.is_terminal())
								.and_then(&facts)
						})
						.filter(|facts| explains(state, facts));
					if let Some(facts) = &facts {
						out.outcomes.record(facts);
					}
					if state == CurrentWorkState::Failed {
						out.failed.push(FailedWorkSummary {
							thread_id: thread,
							task_id: item
								.child_task_id
								.filter(|task| rows.tasks.contains_key(task)),
							queue: Some(queue.clone()),
							item_id: Some(id.clone()),
							settlement: facts,
							tainted,
						});
					}
					out.items.push(WorkItemRollupInput {
						current_state: state,
						tainted,
						historical_failed_attempts: failures
							.get(&name)
							.copied()
							.unwrap_or_default(),
					});
				}
			}
		}

		// The Root answers for the Card. A plan entry that has not started shows
		// its taint only to the owner, who can read the whole plan.
		out.root_tainted = any_tainted;
		if !any_tainted
			&& card.owner
			&& card
				.plan
				.entries
				.keys()
				.any(|entry| marks.work.contains(entry))
		{
			out.root_tainted = true;
			out.sources.owned = true;
		}
		if let Some(root) = root_at {
			out.items[root].tainted = out.root_tainted;
		}
		out.deliverables = marks.deliverables(origin.and_then(|root| made.get(root)), |producer| {
			match Uuid::parse_str(producer) {
				Ok(task) => rows.tasks.contains_key(&task),
				Err(_) => card.subnodes.get(producer).is_some_and(|thread| {
					rows.tasks
						.values()
						.any(|task| works_in(card, &work_threads, *thread, task))
				}),
			}
		});
	}
	Ok(projections)
}

/// The Tasks of an item's current attempt, its Item Task among them.
fn current_workers(
	item: &QueueItemRecord,
	workers_of: &BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> BTreeSet<Uuid> {
	let Some(task) = item.child_task_id else {
		return BTreeSet::new();
	};
	let mut tasks = workers_of.get(&task).cloned().unwrap_or_default();
	tasks.insert(task);
	tasks
}

/// The report of `node` for a person who may use it.
pub(crate) async fn node_report(access: &mut Access, node: NodeName) -> Result<ReportSnapshot> {
	access.use_node(node.clone()).await?;
	Ok(report(access, node).await?.0)
}

struct ReportedCard {
	thread: Uuid,
	duty: Option<Uuid>,
	owner: bool,
	placed: kanban::Placed,
	plan: plan::StoredPlan,
}

/// The report of a Node the caller has already admitted, and what it read.
pub(crate) async fn report(
	access: &mut Access,
	node: NodeName,
) -> Result<(ReportSnapshot, Sources)> {
	access.set_node(node.clone());
	let candidates = kanban::report_candidates(access, &node).await?;
	let cutoff = kanban::recent_cutoff();
	let mut silence = Silence::default();
	let mut history = EndedCardHistory::default();
	let mut sources = Sources::default();
	let mut readable = Vec::new();
	for row in candidates {
		if silence.thread(access, row.id).await? {
			readable.push(row);
		}
	}
	let ids: Vec<Uuid> = readable.iter().map(|row| row.id).collect();
	let mut roots = super::conducted::latest_roots(access, &ids).await?;
	let mut rooted = Vec::new();
	for row in readable {
		let Some(root) = roots.remove(&row.id) else {
			continue;
		};
		if silence.task(access, &root).await? {
			// A Card that is only counted as history was read as well.
			sources.task(&root);
			if row.archived {
				// The retention pass archived it, so the board no longer has it.
				if let Some(ending) = Ending::from_root(root.status) {
					history.record(ending);
				}
				continue;
			}
			rooted.push((row, root));
		}
	}
	let undated = rooted
		.iter()
		.filter_map(|(row, root)| kanban::undated(row, root))
		.collect();
	let mut ended = kanban::ended_at(access, undated).await?;
	let mut cards = Vec::new();
	for (row, root) in rooted {
		let ended = ended.remove(&root.id);
		let ending = Ending::from_root(root.status);
		let (thread, duty) = (row.id, row.duty_id);
		let owner = row.created_by == access.identity.subject;
		match Box::pin(kanban::place(access, row, root, ended, Some(cutoff))).await? {
			Some(placed) => cards.push(ReportedCard {
				thread,
				duty,
				owner,
				placed,
				plan: plan::stored_with_teams(access, thread).await?,
			}),
			None => {
				if let Some(ending) = ending {
					history.record(ending);
				}
			}
		}
	}
	let scopes: Vec<CardScope<'_>> = cards
		.iter()
		.map(|card| CardScope {
			thread: card.thread,
			owner: card.owner,
			root: &card.placed.root,
			work: &card.placed.work,
			waits: &card.placed.waits,
			plan: &card.plan.plan,
			subnodes: &card.plan.subnodes,
			teams: card
				.plan
				.teams
				.iter()
				.map(|(thread, team)| (*thread, team))
				.chain(card.placed.team.as_ref().map(|team| (card.thread, team)))
				.collect(),
		})
		.collect();
	let collected = collect(access, &scopes, Detail::Facts).await?;

	let mut items = Vec::new();
	let mut outcomes = SettledOutcomeCounts::default();
	let mut deliverables = DeliverableCounts::default();
	let mut stopped = Vec::new();
	let mut failed = Vec::new();
	let mut queues = None::<Vec<QueueItemStatus>>;
	for (card, projection) in cards.iter().zip(collected) {
		silence.merge(&projection.silence);
		outcomes += projection.outcomes;
		deliverables += projection.deliverables;
		items.extend(projection.items);
		failed.extend(projection.failed);
		sources.merge(&projection.sources);
		sources.merge(&card.placed.sources);
		if let Some(statuses) = projection.queues {
			queues.get_or_insert_default().extend(statuses);
		}
		if card.placed.card.column == Column::Stuck {
			let reason = StopReason::of_stuck(card.placed.root_paused, card.placed.root.status);
			stopped.push(StoppedCardSummary {
				thread_id: card.thread,
				root_task_id: card.placed.root.id,
				duty_id: card.duty,
				reason,
				settlement: projection.root.filter(|_| reason == StopReason::Failed),
				closes_at: card.placed.card.closes_at,
				tainted: projection.root_tainted,
			});
		}
	}
	let scope = ViewerProjectionScope {
		viewer_id: access.identity.subject.clone(),
		placement_scope: format!("node:{node}"),
		policy_revision: access.snapshot.revision,
		silent_nodes: silence.by_node(),
	};
	let projection = ScopedWorkProjection::new(scope, items)?;
	let snapshot = ReportSnapshot {
		scope: projection.scope().clone(),
		rollup: build_rollup(&projection),
		outcomes,
		deliverables,
		// The board stacks Duty Cards apart from its columns.
		kanban_columns: cards
			.iter()
			.filter(|card| card.duty.is_none())
			.map(|card| card.placed.card.column)
			.collect(),
		stopped,
		failed,
		queue_counts: queues.map(summarize_queue_items),
		history,
	};
	Ok((snapshot, sources))
}

#[cfg(test)]
mod tests;
