//! The Root Task's committed plan. Structural edits compare the stored plan,
//! and each participating Subnode gets its execution state from its Journal.
#[path = "plan/authoring.rs"]
pub(crate) mod authoring;
#[cfg(test)]
#[path = "plan/cache_tests.rs"]
mod cache_tests;
#[path = "plan/migration.rs"]
mod migration;

use super::entry_inputs::PlanInputsSpec;
use super::*;
use crate::apps::workspaces::{models::Publisher, repositories::card_work::Silence};
use crate::authorization::access::{RowVisibility, read_lookups::PlanSources};
use aidash_application::ports::execution::{
	PlanActivity, PlanFailure, PlanSettlement, PlanTaskActivity, QueueProgress,
};
use aidash_domain::agent_result::TeamNotice;
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::plan::PlanRefusal;
use aidash_domain::threads::playbooks::{
	FilledSeat, PendingTask, PendingTaskStatus, PlaybookItem, PlaybookUse, PlaybookView,
	SeatAssignment,
};
use aidash_domain::topology::{EntryPoint, journal::ConfirmedPlanInput};
use aidash_domain::{
	HandoffOutcome, Message, Task, ToolOutcome,
	topology::task_plan::{
		ActivePlan, Change, Confirmation, DutyObservation, Execution, Operation, PlannedTask,
		TaskDependency,
	},
};
use reinhardt::db::backends::TransactionExecutor;
use std::collections::BTreeSet;

#[derive(Default, Serialize, Deserialize)]
struct State {
	#[serde(skip)]
	stored: Option<Value>,
	plan: ActivePlan,
	#[serde(rename = "cards")]
	subnodes: BTreeMap<String, Uuid>,
	results: Vec<Confirmed>,
	#[serde(default)]
	proposals: Vec<Proposal>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	draft: Option<authoring::PendingDraft>,
}

#[derive(Serialize, Deserialize)]
struct Proposal {
	id: Uuid,
	author: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	reviewer: Option<Uuid>,
	reason: String,
	change: Change,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	migrations: BTreeMap<String, topology::migration::Plan>,
	status: ProposalStatus,
	/// The Conductor Request the proposal opened when it was admitted for
	/// review under the Conductor Request contract (ADR 0240 §3). Only the
	/// proposal's own transitions (adopt, reject, withdraw) close it; a
	/// proposal written before the contract has none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	request: Option<aidash_domain::conductor_request::ConductorRequestId>,
}

impl Proposal {
	/// Whether `change` with `migrations` is what the proposal asks for. The
	/// plan may have moved on since it was written, so the base revision is
	/// left to the apply's own check.
	fn holds(
		&self,
		change: &Change,
		migrations: &BTreeMap<String, topology::migration::Plan>,
	) -> Result<bool> {
		Ok(serde_json::to_value(&self.change.operations)?
			== serde_json::to_value(&change.operations)?
			&& serde_json::to_value(&self.migrations)? == serde_json::to_value(migrations)?)
	}
}

/// How a new proposal meets one already under review (ADR 0240 §3).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProposalConflict {
	/// Keep it as an unadmitted Draft: a Graph View edit, or any proposal
	/// before the Conductor Request contract.
	Draft,
	/// Refuse it at once; the Participant may resubmit later.
	Refuse,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProposalStatus {
	Reviewing,
	Draft,
	Adopted,
	Rejected,
	Withdrawn,
}

#[derive(Serialize, Deserialize)]
struct Confirmed {
	task: String,
	name: String,
	version: Uuid,
	thread: Uuid,
	by: Confirmation,
}

type ResultKey<'a> = (&'a str, &'a str, &'a Confirmation, Option<Uuid>);

/// Unpinned requests match the first confirmation in plan order, while
/// handoffs require the exact version. Build both indexes in one pass.
struct Confirmations<'a>(BTreeMap<ResultKey<'a>, &'a Confirmed>);

impl<'a> Confirmations<'a> {
	fn new(results: &'a [Confirmed]) -> Self {
		let mut index = BTreeMap::new();
		for record in results {
			for version in [None, Some(record.version)] {
				let key = (
					record.task.as_str(),
					record.name.as_str(),
					&record.by,
					version,
				);
				index.entry(key).or_insert(record);
			}
		}
		Self(index)
	}

	fn find(&self, dependency: &TaskDependency) -> Option<&'a Confirmed> {
		self.0
			.get(&(
				dependency.producer.as_str(),
				dependency.result.as_str(),
				&dependency.confirmed_by,
				dependency.version,
			))
			.copied()
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResultWait {
	AwaitingConfirmation,
	ChooseVersion,
	ProducerEnded,
}

#[derive(Serialize)]
struct ProposalWait<'a> {
	consumer: &'a str,
	dependency: &'a TaskDependency,
	status: ResultWait,
}

fn proposal_waits<'a>(
	state: &State,
	confirmed: &Confirmations<'_>,
	proposal: &'a Proposal,
) -> Vec<ProposalWait<'a>> {
	if !matches!(
		proposal.status,
		ProposalStatus::Reviewing | ProposalStatus::Draft
	) {
		return vec![];
	}
	proposal
		.change
		.operations
		.iter()
		.filter_map(|operation| match operation {
			Operation::Append { task } | Operation::Edit { task } => Some(task),
			Operation::Replace { successor, .. } => successor.as_ref(),
			Operation::Stop { .. } => None,
		})
		.flat_map(|task| {
			task.dependencies.iter().filter_map(move |dependency| {
				let producer = state.plan.entries.get(&dependency.producer)?;
				let status = if confirmed.find(dependency).is_some() {
					if dependency.version.is_some() {
						return None;
					}
					ResultWait::ChooseVersion
				} else if producer.retired.is_some()
					|| matches!(
						producer.execution,
						Execution::Finished | Execution::Stopped | Execution::Failed
					) {
					ResultWait::ProducerEnded
				} else {
					ResultWait::AwaitingConfirmation
				};
				Some(ProposalWait {
					consumer: &task.id,
					dependency,
					status,
				})
			})
		})
		.collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmationInput {
	task: String,
	result: String,
	message: Uuid,
}

/// Structural lookups do not need execution state from any Journal.
async fn stored(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<State> {
	let raw: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_plan"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	.ok_or_else(|| Error::NotFound("thread".into()))?;
	let mut state = raw
		.as_ref()
		.map(State::deserialize)
		.transpose()?
		.unwrap_or_default();
	state.stored = raw;
	Ok(state)
}

type Teams = BTreeMap<Uuid, Saved>;

/// Only valid for this read. Writers must fetch the affected streams again
/// after applying changes, including events staged in their own transaction.
async fn read_with_teams(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<(State, Teams)> {
	let mut state = stored(tx, thread).await?;
	let teams = super::journal::read_many(tx, state.subnodes.values().copied().collect()).await?;
	refresh(&mut state, &teams);
	Ok((state, teams))
}

async fn read_cached_teams(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	deployment: &str,
	cache: &crate::cache::JournalCache,
) -> Result<(State, Teams)> {
	let mut state = stored(tx, thread).await?;
	let ids: Vec<_> = state.subnodes.values().copied().collect();
	let teams = super::journal::load_batch(tx, &ids, deployment, cache)
		.await?
		.into_iter()
		.map(|(id, team)| {
			Ok((
				id,
				team.ok_or_else(|| Error::NotFound("Subnode Journal".into()))?,
			))
		})
		.collect::<Result<Teams>>()?;
	refresh(&mut state, &teams);
	Ok((state, teams))
}

async fn read(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<State> {
	Ok(read_with_teams(tx, thread).await?.0)
}

async fn write(access: &mut Access, thread: Uuid, state: &State) -> Result<()> {
	write_tx(&mut **access.tx, thread, state).await
}

async fn write_tx(tx: &mut dyn TransactionExecutor, thread: Uuid, state: &State) -> Result<()> {
	let mut structural = serde_json::to_value(state)?;
	for id in state.subnodes.keys() {
		if let Some(entry) = structural["plan"]["entries"][id].as_object_mut() {
			entry.remove("execution");
			entry.remove("last_change_at");
		}
	}
	let affected = crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("task_plan"), structural)
				.and_where(Expr::col("id").eq(Expr::value(thread)));
			match &state.stored {
				Some(raw) => {
					update.and_where(Expr::col("task_plan").eq(Expr::value(raw.clone())));
				}
				None => {
					update.and_where(Expr::col("task_plan").is_null());
				}
			}
		},
	)
	.await?;
	if affected != 1 {
		return Err(crate::apps::execution::models::subnode_journal::batch::conflict());
	}
	Ok(())
}

async fn read_team(tx: &mut dyn TransactionExecutor, subnode: Uuid) -> Result<Saved> {
	super::journal::read(tx, subnode)
		.await?
		.ok_or_else(|| Error::NotFound("Subnode Journal".into()))
}

/// How far the work of `team` is. Stopping also waits for physical acknowledgements.
pub(super) fn execution_of(team: &Saved) -> Execution {
	if !team.state.deferred_stops.is_empty() {
		Execution::Stopping
	} else if team.state.orphaned_by.is_some() {
		// Orphaned Work failed the team; its other work is being stopped (ADR 0216).
		Execution::Failed
	} else if team.state.stopped.is_some() {
		if team.is_stop_settled() {
			Execution::Stopped
		} else {
			Execution::Stopping
		}
	} else if team.state.finished() && teams::is_settled(team) {
		Execution::Finished
	} else {
		Execution::Running
	}
}

/// Read execution from the Subnode.
fn refresh(state: &mut State, teams: &Teams) {
	for (id, entry) in &mut state.plan.entries {
		let Some(stream) = state.subnodes.get(id) else {
			continue;
		};
		let team = &teams[stream];
		entry.execution = execution_of(team);
		entry.last_change_at = team.state.last_change_at.or(entry.started_at);
	}
	state.plan.include_active_descendants();
}

/// The plan Task whose team runs on `subnode`, when `conductor` is the Run of a
/// Task Plan that started it.
pub(crate) async fn subnode_name(
	tx: &mut dyn TransactionExecutor,
	conductor: Uuid,
	subnode: Uuid,
) -> Result<Option<String>> {
	let thread: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(conductor)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(thread) = thread else {
		return Ok(None);
	};
	let state = stored(tx, thread).await?;
	Ok(state
		.subnodes
		.into_iter()
		.find_map(|(name, id)| (id == subnode).then_some(name)))
}

/// Read the committed Task Plan and its Subnode thread map for `thread`.
pub(crate) async fn stored_plan_and_subnodes(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<(ActivePlan, BTreeMap<String, Uuid>)> {
	let state = stored(tx, thread).await?;
	Ok((state.plan, state.subnodes))
}

/// The Task Plan of a Card with every team it started.
pub(crate) struct StoredPlan {
	pub(crate) plan: ActivePlan,
	/// The Subnode Thread of each plan entry.
	pub(crate) subnodes: BTreeMap<String, Uuid>,
	pub(crate) teams: BTreeMap<Uuid, Saved>,
}

/// Read the Task Plan on `thread` and its teams through the read's own journal
/// cache. A Card without a plan has an empty one.
pub(crate) async fn stored_with_teams(access: &mut Access, thread: Uuid) -> Result<StoredPlan> {
	let (state, teams) = read_cached_teams(
		&mut **access.tx,
		thread,
		&access.node_id,
		&access.journal_cache,
	)
	.await?;
	Ok(StoredPlan {
		plan: state.plan,
		subnodes: state.subnodes,
		teams,
	})
}

/// The Subnode Threads of the Task Plan on `thread`.
pub(crate) async fn subnode_threads(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<Vec<Uuid>> {
	Ok(stored(tx, thread).await?.subnodes.into_values().collect())
}

/// Whether the Task Plan on `thread` has an entry that has not ended. The
/// Thread's own team cannot be applied or handed work next to it (#1408).
pub(crate) async fn has_active_entries(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<bool> {
	let state = read(tx, thread).await?;
	Ok(state.plan.entries.values().any(|entry| {
		entry.retired.is_none()
			&& matches!(
				entry.execution,
				Execution::Ready | Execution::Running | Execution::Stopping
			)
	}))
}

/// The member and Node Tasks the Conductor waits on. Work Queue item Tasks are
/// left out: their results alone never wake it (#1418).
fn active_cards(state: &State) -> impl Iterator<Item = Uuid> + '_ {
	state
		.plan
		.entries
		.iter()
		.filter(|(_, entry)| {
			entry.retired.is_none()
				&& matches!(entry.execution, Execution::Running | Execution::Stopping)
		})
		.filter_map(|(id, _)| state.subnodes.get(id).copied())
}

fn active_team_tasks(state: &State, teams: &Teams) -> BTreeSet<Uuid> {
	let mut tasks = BTreeSet::new();
	for card in active_cards(state) {
		let team = &teams[&card];
		tasks.extend(team.runtime.members.values().map(|member| member.task));
		tasks.extend(team.runtime.node_tasks.keys().copied());
	}
	tasks
}

/// Whether a running entry's team still has Work Queue items to settle.
fn unsettled_queues(state: &State, teams: &Teams) -> bool {
	state.plan.entries.iter().any(|(id, entry)| {
		entry.retired.is_none()
			&& matches!(entry.execution, Execution::Running)
			&& state.subnodes.get(id).is_some_and(|card| {
				let team = &teams[card];
				team.state.has_unfinished_items()
					|| team.state.has_live_item_runs()
					|| !work_queues::settled(&team.document, &team.runtime)
			})
	})
}

fn seconds_ago(
	now: chrono::DateTime<chrono::Utc>,
	at: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<i64> {
	at.map(|at| (now - at).num_seconds().max(0))
}

/// Per-Task times and Work Queue progress of the committed plan (#1418).
fn task_activities(
	teams: &Teams,
	state: &State,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<PlanTaskActivity>> {
	let mut tasks = Vec::new();
	for (id, entry) in &state.plan.entries {
		if entry.retired.is_some() {
			continue;
		}
		let mut last_change_at = entry.last_change_at;
		let mut queue = None;
		if let Some(subnode) = state.subnodes.get(id) {
			let team = &teams[subnode];
			// Work returned and items settled change the team, not the entry.
			last_change_at = last_change_at.max(team.runtime.last_change_at);
			if !team.runtime.queues.is_empty() {
				let counts = aidash_domain::settlement::summarize_queue_items(
					team.runtime
						.queues
						.values()
						.flat_map(|queue| queue.state.items.values())
						.map(|item| item.status),
				);
				queue = Some(QueueProgress::from(counts));
			}
		}
		tasks.push(PlanTaskActivity {
			task: id.clone(),
			execution: serde_json::to_value(entry.execution)?
				.as_str()
				.unwrap_or_default()
				.to_owned(),
			started_at: entry.started_at,
			started_seconds_ago: seconds_ago(now, entry.started_at),
			last_change_at,
			last_change_seconds_ago: seconds_ago(now, last_change_at),
			queue,
		});
	}
	Ok(tasks)
}

/// Ready, not retired Tasks whose dependencies have all finished: the Conductor
/// has to start them, nothing else will (#1418 decision 8).
fn not_started(state: &State) -> Vec<String> {
	state
		.plan
		.entries
		.iter()
		.filter(|(_, entry)| entry.retired.is_none() && entry.execution == Execution::Ready)
		.filter(|(_, entry)| {
			entry.task.dependencies.iter().all(|dependency| {
				state
					.plan
					.entries
					.get(&dependency.producer)
					.is_some_and(|producer| producer.execution == Execution::Finished)
			})
		})
		.map(|(id, _)| id.clone())
		.collect()
}

/// The wait logic's view of the Task Plan on the Conductor's local Card.
pub(crate) async fn activity_cached(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	deployment: &str,
	cache: &crate::cache::JournalCache,
) -> Result<Option<PlanActivity>> {
	let (state, teams) = read_cached_teams(tx, thread, deployment, cache).await?;
	activity_of(&state, &teams)
}

/// `None` without a Task Plan.
fn activity_of(state: &State, teams: &Teams) -> Result<Option<PlanActivity>> {
	if state.plan.entries.is_empty() {
		return Ok(None);
	}
	plan_activity(state, teams).map(Some)
}

/// What the entries of the Task Plan are doing; nothing where it has none.
fn plan_activity(state: &State, teams: &Teams) -> Result<PlanActivity> {
	let now = chrono::Utc::now();
	Ok(PlanActivity {
		now,
		wait_tasks: active_team_tasks(state, teams).into_iter().collect(),
		not_started: not_started(state),
		tasks: task_activities(teams, state, now)?,
		settlement: None,
	})
}

async fn has_pending_observation(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<bool> {
	let pending: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(pending.is_some())
}

/// What the Root's completion rests on now: `own`, which is what the Root itself
/// answers for, and for each Task still in the plan what it took in and what was
/// confirmed of it last. A replaced Task and an earlier confirmation are history.
fn current_work(
	graph: &aidash_domain::settlement::LineageGraph,
	own: BTreeSet<aidash_domain::settlement::DeliverableId>,
	state: &State,
) -> BTreeSet<aidash_domain::settlement::DeliverableId> {
	let mut current = own;
	let mut latest: BTreeMap<(&str, &str), Uuid> = BTreeMap::new();
	for result in &state.results {
		latest.insert((&result.task, &result.name), result.version);
	}
	for (id, entry) in &state.plan.entries {
		if entry.retired.is_some() {
			continue;
		}
		current.extend(graph.current_inputs(id));
		current.extend(
			entry
				.task
				.dependencies
				.iter()
				.flat_map(|dep| dep.consumed_deliverables.iter().copied()),
		);
	}
	for ((task, _), message) in latest {
		if state
			.plan
			.entries
			.get(task)
			.is_some_and(|entry| entry.retired.is_none())
			&& let Some(confirmed) = graph.confirmed_deliverables(message)
		{
			current.extend(confirmed);
		}
	}
	current
}

/// What a completion of `root_task`, conducted in `thread`, may rest on now. The
/// completion is not written yet, so every file the Root handed over counts, and
/// every one it published.
pub(super) async fn current_deliverables(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task: Uuid,
	thread: Uuid,
) -> Result<BTreeSet<aidash_domain::settlement::DeliverableId>> {
	use crate::apps::workspaces::repositories::lineage;
	let state = stored(&mut *tx, thread).await?;
	let graph = lineage::load_graph_in(&mut *tx, tenant, root_task).await?;
	let versions: Vec<_> =
		crate::apps::drives::repository::published_versions(&mut *tx, tenant, root_task)
			.await?
			.into_iter()
			.map(|version| aidash_domain::deliverable::DriveVersionRef {
				drive_id: version.drive_id,
				version: version.version,
				paths: version.paths,
			})
			.collect();
	let mut own = lineage::outputs::handed_over_in(&mut *tx, &graph, root_task).await?;
	own.extend(lineage::outputs::published_in(tx, &graph, &[], &versions).await?);
	Ok(current_work(&graph, own, &state))
}

/// Refuse `completion` of the Root of `thread` while the plan still has work, or
/// while a confirmed taint reaches what the completion rests on.
pub(crate) async fn require_finished(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	completion: &aidash_domain::deliverable::Completion,
) -> Result<()> {
	use crate::apps::workspaces::repositories::lineage;
	let (state, teams) = read_with_teams(tx, thread).await?;
	if let Some((id, _)) = state.plan.entries.iter().find(|(_, entry)| {
		entry.retired.is_none()
			&& !matches!(entry.execution, Execution::Finished | Execution::Stopped)
	}) {
		return Err(Error::ToolRefused(
			PlanRefusal::TaskStillActive {
				words: id.to_string(),
			}
			.refused(),
		));
	}
	let setups = setup_waits(&state);
	let observed = setup_events(&mut *tx, &setups).await?;
	if let Some((id, _)) = setups
		.iter()
		.find(|(_, wait)| !observed.get(*wait).is_some_and(Option::is_some))
	{
		return Err(Error::ToolRefused(
			PlanRefusal::ObservationOwed {
				words: id.to_string(),
			}
			.refused(),
		));
	}
	let tenant: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if let Some(tenant) = tenant
		&& let Some(root_task_id) =
			lineage::root_task_id_of_thread_in(&mut *tx, &tenant, thread).await?
	{
		let graph = lineage::load_graph_in(&mut *tx, &tenant, root_task_id).await?;
		let own =
			lineage::outputs::completed_in(&mut *tx, &graph, root_task_id, completion).await?;
		let current = current_work(&graph, own, &state);
		let eval = lineage::verify_clean_parent_completion_in(
			&mut *tx,
			&tenant,
			root_task_id,
			&root_task_id.to_string(),
			&current,
		)
		.await?;
		if let aidash_domain::settlement::TaintEvaluation::Blocked { unresolved_taints } = eval {
			return Err(Error::ToolRefused(
				PlanRefusal::UnresolvedTaint {
					count: unresolved_taints.len(),
				}
				.refused(),
			));
		}
	}
	let required = state
		.plan
		.entries
		.iter()
		.filter(|(_, entry)| {
			entry.retired.is_none()
				&& entry.execution == Execution::Finished
				&& !entry.task.required_byproducts.is_empty()
		})
		.collect::<Vec<_>>();
	if !required.is_empty() {
		let root: (Uuid, String) = native::query_as(
			&Query::select()
				.columns([Alias::new("id"), Alias::new("created_by")])
				.from(Alias::new("tasks"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("parent_id").is_null())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "created_by"])
		.fetch_one(&mut *tx)
		.await?;
		for (id, entry) in required {
			let subnode =
				state.subnodes.get(id).copied().ok_or_else(|| {
					Error::Internal("a required plan entry has no Subnode".into())
				})?;
			let team = &teams[&subnode];
			let producers = team
				.runtime
				.members
				.values()
				.map(|member| member.task)
				.chain(queue_producers(&team.runtime).map(|(task, _)| task))
				.collect::<Vec<_>>();
			crate::apps::drives::jobs::require_byproducts(
				tx,
				&format!("private/{}/tasks/{}/byproducts", root.1, root.0),
				id,
				&entry.task.required_byproducts,
				&producers,
			)
			.await?;
		}
	}
	Ok(())
}

pub(crate) const WHOLE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) async fn run_with_read_timeout<T>(
	timeout: std::time::Duration,
	message: &str,
	fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
	tokio::time::timeout(timeout, fut)
		.await
		.map_err(|_| Error::ReadTimeout(message.to_owned()))?
}

struct CheckedCards {
	visible: BTreeSet<String>,
	silent_node: Option<String>,
}

type MemberCheckHook = Box<dyn FnOnce() -> futures_util::future::BoxFuture<'static, ()> + Send>;

static MEMBER_CHECK_HOOKS: std::sync::LazyLock<std::sync::Mutex<BTreeMap<Uuid, MemberCheckHook>>> =
	std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

static TIMEOUT_THREADS: std::sync::LazyLock<std::sync::Mutex<BTreeSet<Uuid>>> =
	std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeSet::new()));

/// Register an async hook fired once after checking the first member of `root`
/// during a Task Plan read. Keyed by `root` for parallel test isolation.
#[doc(hidden)]
pub(crate) fn on_next_member_check(root: Uuid, hook: MemberCheckHook) {
	MEMBER_CHECK_HOOKS.lock().unwrap().insert(root, hook);
}

/// Force a real PostgreSQL `statement_timeout` (`57014`) on the next Task Plan
/// read of `root`. Keyed by `root` for parallel test isolation.
#[doc(hidden)]
pub(crate) fn force_next_plan_read_timeout(root: Uuid) {
	TIMEOUT_THREADS.lock().unwrap().insert(root);
}

async fn maybe_force_timeout(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	let force_timeout = TIMEOUT_THREADS
		.lock()
		.ok()
		.is_some_and(|mut threads| threads.remove(&thread));
	if force_timeout {
		native::query("SET LOCAL statement_timeout = '10ms'")
			.execute(&mut *tx)
			.await?;
		native::query("SELECT pg_sleep(0.05)")
			.execute(&mut *tx)
			.await?;
	}
	Ok(())
}

async fn batch_member_runs(
	tx: &mut dyn TransactionExecutor,
	run_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, aidash_domain::RunMetadata>> {
	if run_ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows: Vec<aidash_domain::RunMetadata> = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").is_in(run_ids.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	Ok(rows.into_iter().map(|run| (run.id, run)).collect())
}

#[allow(clippy::too_many_arguments)]
async fn member_details(
	access: &mut Access,
	root: Uuid,
	card: Uuid,
	team: &Saved,
	attempts: &BTreeMap<Uuid, (Task, Option<Uuid>)>,
	runs: &BTreeMap<Uuid, aidash_domain::RunMetadata>,
	interventions: &BTreeMap<Uuid, aidash_domain::intervention::Summary>,
	sources: &mut Option<Box<PlanSources>>,
	silent_node: &mut Option<String>,
) -> Result<Vec<Value>> {
	let local = team.runtime.members.values().map(|member| {
		(
			member.task,
			format!("{}@{}", member.agent.id, member.agent.version),
			member.run,
		)
	});
	let nodes = team.runtime.node_tasks.iter().map(|(id, seat)| {
		(
			*id,
			seat.clone(),
			runs.values()
				.find(|r| r.task_id == *id && interventions.contains_key(&r.id))
				.map(|r| r.id),
		)
	});
	let internal = work_queues::plan_participants(team)
		.filter(|(_, _, run)| run.is_some_and(|id| interventions.contains_key(&id)));
	let mut details = Vec::new();
	for (index, (id, agent, member_run_id)) in local.chain(nodes).chain(internal).enumerate() {
		let (task, completion) = attempts
			.get(&id)
			.ok_or_else(|| Error::Internal("a plan participant has no recorded attempt".into()))?;
		let member_run = member_run_id.and_then(|rid| runs.get(&rid));
		let read_threads: Vec<Uuid> = member_run
			.map(|run| run.thread_id)
			.into_iter()
			.chain([card, task.thread_id])
			.collect();
		let mut reader = access
			.publisher_view(access.identity.clone(), access.subjects.clone())
			.await?;
		reader.context = json!({
			"thread_id": root,
			"subnode_read_threads": read_threads,
		});
		// Each member has a new publication authority. Only move raw rows and reachability back
		// to the caller. Cancellation or error drops them with the view.
		reader.begin_plan_projection(sources);
		reader.begin_row();
		let visibility: Result<RowVisibility> = async {
			let outcome = async {
				Ok(reader.allowed(task.thread_id, "thread.read").await?
					&& reader.task_visible(task).await?)
			}
			.await;
			let task_status = reader.classify_row(outcome).await?;
			if task_status == RowVisibility::Hidden {
				return Ok(task_status);
			}
			let run_status = match member_run {
				Some(run) => {
					reader.begin_row();
					let outcome = reader.run_visible(run).await;
					reader.classify_row(outcome).await?
				}
				None if member_run_id.is_some() => RowVisibility::Hidden,
				None => RowVisibility::Visible,
			};
			Ok(task_status.and(&run_status))
		}
		.await;
		reader.end_plan_projection(sources);
		drop(reader);
		if index == 0 {
			let hook = MEMBER_CHECK_HOOKS
				.lock()
				.ok()
				.and_then(|mut hooks| hooks.remove(&root));
			if let Some(hook) = hook {
				hook().await;
			}
		}
		match visibility? {
			RowVisibility::Visible => {}
			RowVisibility::Hidden => continue,
			RowVisibility::Unconfirmed(node) => {
				silent_node.get_or_insert(node);
				continue;
			}
		}
		let mut detail = json!({
				   "task_id":id,"agent":agent,"status":task.status,"outcome":task.outcome,
				   "outcome_reason":task.outcome_reason,"thread_id":task.thread_id,
				   "completion_message_id":completion,
		});
		if let Some(summary) = member_run_id.and_then(|id| interventions.get(&id)) {
			detail["intervention"] = json!(summary);
		}
		details.push(detail);
	}
	Ok(details)
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct TaskPlanSnapshot {
	playbooks: Option<PlaybookView>,
	pub(crate) unconfirmed: bool,
	/// Absent on an earlier revision: what had settled then is not kept, and
	/// today's counts would misstate it.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) settlement_rollup: Option<aidash_domain::settlement::WorkRollupSnapshot>,
	/// Absent on an earlier revision, like `settlement_rollup`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub(crate) deliverables: Option<aidash_domain::settlement::DeliverableCounts>,
	#[serde(flatten)]
	fields: BTreeMap<String, Value>,
}

impl TaskPlanSnapshot {
	fn entries(&self) -> Option<&serde_json::Map<String, Value>> {
		self.fields.get("plan")?["entries"].as_object()
	}

	fn set_activity(&mut self, mut activity: Vec<PlanTaskActivity>) {
		let entries = self.entries();
		activity.retain(|item| entries.is_some_and(|entries| entries.contains_key(&item.task)));
		self.fields.insert("activity".into(), json!(activity));
	}
}

pub(crate) async fn view(access: &mut Access, thread: Uuid) -> Result<TaskPlanSnapshot> {
	view_with_timeout(access, thread, WHOLE_READ_TIMEOUT).await
}

pub(crate) async fn view_with_timeout(
	access: &mut Access,
	thread: Uuid,
	timeout: std::time::Duration,
) -> Result<TaskPlanSnapshot> {
	let (snapshot, _) = run_with_read_timeout(timeout, "Task Plan read timed out", async {
		maybe_force_timeout(&mut **access.tx, thread).await?;
		let (state, teams) = read_cached_teams(
			&mut **access.tx,
			thread,
			&access.node_id,
			&access.journal_cache,
		)
		.await?;
		Box::pin(view_state(access, thread, state, teams)).await
	})
	.await?;
	Ok(snapshot)
}

pub(crate) async fn view_for_conductor(
	access: &mut Access,
	thread: Uuid,
) -> Result<TaskPlanSnapshot> {
	view_for_conductor_with_timeout(access, thread, WHOLE_READ_TIMEOUT).await
}

// A timeout drops the read future. Restore the caller's authority context
// on that path as well as on success, failure and external cancellation.
struct PlanRead<'a> {
	access: &'a mut Access,
	original: Value,
}
impl Drop for PlanRead<'_> {
	fn drop(&mut self) {
		self.access.context = self.original.take();
	}
}

/// Let a read under the Conductor's lease reach the Threads of its teams: those
/// of the plan, and the one the Card at `card` runs without a plan.
async fn admit_subnode_threads(access: &mut Access, card: Uuid, state: &State) -> Result<()> {
	if !access.inherited_lease {
		return Ok(());
	}
	let mut threads: Vec<Uuid> = state.subnodes.values().copied().collect();
	for subnode in state.subnodes.values() {
		threads.extend(super::teams::delivery_proof_threads(access, *subnode).await?);
	}
	let journals = state.subnodes.values().copied().chain([card]);
	let children: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(Expr::value(access.identity.tenant.clone())))
			.and_where(Expr::col("card_thread_id").is_in(journals.map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **access.tx)
	.await?;
	threads.extend(children);
	threads.sort_unstable();
	threads.dedup();
	access.context["subnode_read_threads"] = json!(threads);
	Ok(())
}

pub(crate) async fn view_for_conductor_with_timeout(
	access: &mut Access,
	thread: Uuid,
	timeout: std::time::Duration,
) -> Result<TaskPlanSnapshot> {
	let read = PlanRead {
		original: access.context.clone(),
		access,
	};
	let access = &mut *read.access;
	let (snapshot, silent_node) =
		run_with_read_timeout(timeout, "Task Plan read timed out", async {
			maybe_force_timeout(&mut **access.tx, thread).await?;
			let (state, teams) = read_cached_teams(
				&mut **access.tx,
				thread,
				&access.node_id,
				&access.journal_cache,
			)
			.await?;
			admit_subnode_threads(access, thread, &state).await?;
			Box::pin(view_state(access, thread, state, teams)).await
		})
		.await?;
	if let Some(node) = silent_node {
		return Err(Error::NodeUnreachable {
			node,
			after_effect: false,
		});
	}
	Ok(snapshot)
}

/// Keep the first Node that hid a row. The Conductor gets it as the error of the
/// whole read, everybody else only as a warning without its name (ADR 0133).
fn note_silence(silent_node: &mut Option<String>, silence: &Silence) {
	if let Some(node) = silence.by_node().into_keys().next() {
		silent_node.get_or_insert(node);
	}
}

async fn view_state(
	access: &mut Access,
	thread: Uuid,
	mut state: State,
	teams: Teams,
) -> Result<(TaskPlanSnapshot, Option<String>)> {
	let now = chrono::Utc::now();
	let owner = access.thread(thread).await?.attributes["owner"] == access.identity.subject;
	let mut sources = Some(access.new_plan_sources());
	let (mut projection, mut silent_node) = Box::pin(project_with_status(
		access,
		thread,
		&mut state,
		Some(&teams),
		owner,
		&mut sources,
	))
	.await?;
	// Use the same visible entries for progress and member details.
	let activity = task_activities(&teams, &state, now)?;
	if owner {
		let ids = teams
			.values()
			.flat_map(|team| {
				team.runtime
					.members
					.values()
					.map(|member| member.task)
					.chain(team.runtime.node_tasks.keys().copied())
					.chain(work_queues::plan_participants(team).map(|p| p.0))
			})
			.collect();
		let mut run_ids: Vec<Uuid> = teams
			.values()
			.flat_map(|team| {
				team.runtime
					.members
					.values()
					.filter_map(|member| member.run)
					.chain(work_queues::plan_participants(team).filter_map(|p| p.2))
			})
			.collect();
		let node_tasks: Vec<_> = teams
			.values()
			.flat_map(|team| team.runtime.node_tasks.keys().copied())
			.collect();
		if !node_tasks.is_empty() {
			run_ids.extend(
				native::query_scalar::<Uuid>(
					&Query::select()
						.column("id")
						.from("task_executions")
						.and_where(
							Expr::col("task_id").is_in(node_tasks.into_iter().map(Expr::value)),
						)
						.and_where(Expr::col("phase").is_not_in([
							"COMPLETED",
							"CANCELLED",
							"FAILED",
						]))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_all(&mut **access.tx)
				.await?,
			);
		}
		let interventions = crate::apps::execution::repositories::interventions::summaries(
			&mut **access.tx,
			&run_ids,
		)
		.await?;
		let attempts =
			goals::member_attempts(&mut **access.tx, &access.identity.tenant, ids).await?;
		let runs = batch_member_runs(&mut **access.tx, &run_ids).await?;
		if let Some(entries) = projection
			.fields
			.get_mut("plan")
			.and_then(|plan| plan["entries"].as_object_mut())
		{
			for (id, entry) in entries {
				entry["members"] = match state.subnodes.get(id) {
					Some(&card) => Value::Array(
						Box::pin(member_details(
							access,
							thread,
							card,
							&teams[&card],
							&attempts,
							&runs,
							&interventions,
							&mut sources,
							&mut silent_node,
						))
						.await?,
					),
					None => json!([]),
				};
			}
		}
	}
	// Say why an entry's work ended. Only entries the reader's projection kept
	// are enriched.
	for (id, entry) in &state.plan.entries {
		if matches!(
			entry.execution,
			Execution::Failed | Execution::Stopped | Execution::Stopping
		) && let Some(subnode) = state.subnodes.get(id)
			&& let Some(reason) = &teams[subnode].state.stopped
			&& let Some(entry) = projection
				.fields
				.get_mut("plan")
				.and_then(|plan| plan["entries"].get_mut(id))
		{
			entry["execution_reason"] = json!(reason);
		}
	}
	if silent_node.is_some() {
		projection.unconfirmed = true;
	}
	// A stopping entry names the Runs it still waits for (#1408).
	for (id, entry) in &state.plan.entries {
		if entry.execution == Execution::Stopping
			&& let Some(subnode) = state.subnodes.get(id)
			&& let Some(entry) = projection
				.fields
				.get_mut("plan")
				.and_then(|plan| plan["entries"].get_mut(id))
		{
			entry["unended_runs"] =
				json!(Box::pin(stops::unended_runs(&mut **access.tx, &teams[subnode])).await?);
		}
	}
	let recoveries =
		super::work_queues::expert::plan_recoveries(access, thread, &state.subnodes, &teams)
			.await?;
	if let Some(node) = recoveries.silent_node {
		silent_node.get_or_insert(node);
	}
	if silent_node.is_some() {
		projection.unconfirmed = true;
	}
	for (id, list) in recoveries.entries {
		if let Some(entry) = projection
			.fields
			.get_mut("plan")
			.and_then(|plan| plan["entries"].get_mut(&id))
		{
			entry["expert_recoveries"] = json!(list);
		}
	}
	projection
		.fields
		.insert("expert_recoveries".into(), json!(recoveries.all));
	let work_pieces = migration::work_pieces(&state, &teams);
	projection
		.fields
		.insert("work_pieces".into(), json!(work_pieces));
	projection.fields.insert(
		"observations".into(),
		json!(observations(access, thread).await?),
	);
	// Elapsed times let a Conductor tell a quiet team from a stuck one (#1418).
	projection.fields.insert("now".into(), json!(now));
	if let Some(root_task_id) =
		crate::apps::workspaces::repositories::lineage::root_task_id_of_thread_in(
			&mut **access.tx,
			&access.identity.tenant,
			thread,
		)
		.await?
	{
		let graph = crate::apps::workspaces::repositories::lineage::load_graph_in(
			&mut **access.tx,
			&access.identity.tenant,
			root_task_id,
		)
		.await?;
		let mut tainted_tasks = state.plan.taint_affected_tasks(&graph);
		let mut confirmed_taints: Vec<_> = graph.taints().values().cloned().collect();
		let mut open_disputes: Vec<_> = state
			.plan
			.open_disputes(&graph)
			.into_iter()
			.cloned()
			.collect();
		if !owner {
			let visible_entries: BTreeSet<&str> =
				state.plan.entries.keys().map(String::as_str).collect();
			tainted_tasks.retain(|id| visible_entries.contains(id.as_str()));
			let visible_deliverables: BTreeSet<_> = state
				.plan
				.entries
				.values()
				.flat_map(|entry| entry.task.dependencies.iter())
				.flat_map(|dep| dep.consumed_deliverables.iter().copied())
				.chain(
					graph
						.produced()
						.iter()
						.filter(|(_, p)| visible_entries.contains(p.producer_task()))
						.map(|(id, _)| *id),
				)
				.collect();
			confirmed_taints.retain(|taint| visible_deliverables.contains(&taint.deliverable_id));
			open_disputes.retain(|dispute| {
				visible_deliverables.contains(&dispute.deliverable_id)
					|| visible_entries.contains(dispute.reported_by_task.as_str())
			});
		}
		let mut silence = Silence::default();
		let confirmed_taints =
			super::taint::taint_views(access, &graph, &confirmed_taints, owner, &mut silence)
				.await?;
		if !owner {
			open_disputes =
				super::taint::visible_disputes(access, open_disputes, &mut silence).await?;
		}
		// Where a taint comes from is part of the plan, so a silent source leaves
		// the Conductor's read as incomplete as a silent team does.
		note_silence(&mut silent_node, &silence);
		projection
			.fields
			.insert("tainted_tasks".into(), json!(tainted_tasks));
		projection
			.fields
			.insert("confirmed_taints".into(), json!(confirmed_taints));
		projection
			.fields
			.insert("open_disputes".into(), json!(open_disputes));
	} else {
		projection.fields.insert("tainted_tasks".into(), json!([]));
		projection
			.fields
			.insert("confirmed_taints".into(), json!([]));
		projection.fields.insert("open_disputes".into(), json!([]));
	}
	projection.set_activity(activity);
	let mut settlement = Box::pin(settlement(access, thread, &state, &teams, owner)).await?;
	// A plan only warns that it is partial (ADR 0133). The Conductor's read names
	// the Node in its error instead of returning a partial plan.
	if let Some(node) = std::mem::take(&mut settlement.rollup.silent_nodes)
		.into_keys()
		.next()
	{
		silent_node.get_or_insert(node);
	}
	projection.unconfirmed |= silent_node.is_some();
	projection.settlement_rollup = Some(settlement.rollup);
	projection.deliverables = Some(settlement.deliverables);
	Ok((projection, silent_node))
}

/// The settled state of the Card's work for the viewer of `access`. The plan
/// read and the wake both use it, so a Conductor reads the same counts in both
/// (ADR 0253 Section 5.6).
async fn settlement(
	access: &mut Access,
	thread: Uuid,
	state: &State,
	teams: &Teams,
	owner: bool,
) -> Result<PlanSettlement> {
	use crate::apps::workspaces::repositories::{
		card_work::{CardWork, Waits},
		conducted, reports,
	};
	let mut silence = Silence::default();
	let mut collected = None;
	if let Some(root) = conducted::latest_root(access, thread).await?
		&& silence.task(access, &root).await?
	{
		let direct = super::saved(access, thread).await?;
		let team = direct.as_ref().and_then(|team| team.subnode).map(|id| id.0);
		let work = CardWork::read(access, thread, &root, team).await?;
		let waits = Waits::read(access, &root, &work).await?;
		let card = reports::CardScope {
			thread,
			owner,
			root: &root,
			work: &work,
			waits: &waits,
			plan: &state.plan,
			subnodes: &state.subnodes,
			teams: teams
				.iter()
				.map(|(id, team)| (*id, team))
				.chain(direct.as_ref().map(|team| (thread, team)))
				.collect(),
		};
		collected = reports::collect(access, std::slice::from_ref(&card), reports::Detail::Counts)
			.await?
			.pop();
	}
	let collected = collected.unwrap_or_default();
	silence.merge(&collected.silence);
	let node = access
		.node
		.as_ref()
		.map(ToString::to_string)
		.unwrap_or_else(|| access.node_id.clone());
	let scoped = aidash_domain::settlement::ScopedWorkProjection::new(
		aidash_domain::settlement::ViewerProjectionScope {
			viewer_id: access.identity.subject.clone(),
			placement_scope: format!("node:{node}"),
			policy_revision: access.snapshot.revision,
			silent_nodes: silence.by_node(),
		},
		collected.items,
	)?;
	Ok(PlanSettlement {
		rollup: aidash_domain::settlement::build_rollup(&scoped),
		deliverables: collected.deliverables,
		failures_omitted: collected
			.causes
			.len()
			.saturating_sub(PlanFailure::LIST_LIMIT),
		failures: collected
			.causes
			.into_iter()
			.take(PlanFailure::LIST_LIMIT)
			.collect(),
	})
}

/// The plan as the Conductor's own Run is told of it when it wakes. The progress
/// and the settled counts come from one state of the plan and its teams, so an
/// item that ends in between cannot be open in one and settled in the other.
///
/// Work the Conductor handed out without a Task Plan comes with an empty plan:
/// how such a Task failed is as important to it (#1736). `None` when there is no
/// work beside the Root.
pub(crate) async fn wake_for_conductor(
	access: &mut Access,
	thread: Uuid,
) -> Result<Option<PlanActivity>> {
	let read = PlanRead {
		original: access.context.clone(),
		access,
	};
	let access = &mut *read.access;
	run_with_read_timeout(
		WHOLE_READ_TIMEOUT,
		"Task Plan settlement read timed out",
		async {
			let (state, teams) = read_cached_teams(
				&mut **access.tx,
				thread,
				&access.node_id,
				&access.journal_cache,
			)
			.await?;
			let mut activity = plan_activity(&state, &teams)?;
			admit_subnode_threads(access, thread, &state).await?;
			let owner = access.thread(thread).await?.attributes["owner"] == access.identity.subject;
			let settled = Box::pin(settlement(access, thread, &state, &teams, owner)).await?;
			if state.plan.entries.is_empty()
				&& settled.rollup.total <= 1
				&& settled.rollup.silent_nodes.is_empty()
			{
				return Ok(None);
			}
			activity.settlement = Some(settled);
			Ok(Some(activity))
		},
	)
	.await
}

async fn project_with_status(
	access: &mut Access,
	thread: Uuid,
	state: &mut State,
	teams: Option<&Teams>,
	owner: bool,
	sources: &mut Option<Box<PlanSources>>,
) -> Result<(TaskPlanSnapshot, Option<String>)> {
	let mut silent_node = None;
	if !owner {
		let checked = Box::pin(visible_cards_checked(
			access,
			thread,
			&state.subnodes,
			teams,
		))
		.await?;
		silent_node = checked.silent_node;
		state.subnodes.retain(|id, _| checked.visible.contains(id));
		filter_plan(&mut state.plan, &checked.visible);
		state
			.proposals
			.retain(|proposal| proposal.author == access.identity.subject);
	}
	let mut visible_results = Vec::new();
	for result in std::mem::take(&mut state.results) {
		if !owner && !state.subnodes.contains_key(&result.task) {
			continue;
		}
		match source(access, result.version).await {
			Ok(message) if message.thread_id == result.thread => {
				match result_visible(
					access,
					thread,
					state.subnodes.get(&result.task).copied(),
					&message,
					sources,
				)
				.await?
				{
					RowVisibility::Visible => visible_results.push(result),
					RowVisibility::Unconfirmed(node) => {
						silent_node.get_or_insert(node);
					}
					RowVisibility::Hidden => {}
				}
			}
			Ok(_) => {}
			Err(
				error @ (Error::ForbiddenBecause(_)
				| Error::NotFound(_)
				| Error::NodeUnreachable { .. }),
			) => {
				access.begin_row();
				if let RowVisibility::Unconfirmed(node) = access.classify_row(Err(error)).await? {
					silent_node.get_or_insert(node);
				}
			}
			Err(error) => return Err(error),
		}
	}
	state.results = visible_results;
	let mut projection = serde_json::to_value(&*state)?;
	projection
		.as_object_mut()
		.expect("plan state is an object")
		.remove("draft");
	let confirmed = Confirmations::new(&state.results);
	for (value, proposal) in projection["proposals"]
		.as_array_mut()
		.into_iter()
		.flatten()
		.zip(&state.proposals)
	{
		value["waits"] = json!(proposal_waits(state, &confirmed, proposal));
		value["can_withdraw"] = json!(
			proposal.author == access.identity.subject
				&& matches!(
					proposal.status,
					ProposalStatus::Reviewing | ProposalStatus::Draft
				)
		);
	}
	projection["observations"] = json!([]);
	let root_open = crate::apps::workspaces::repositories::conducted::latest_root(access, thread)
		.await?
		.is_some_and(|root| {
			aidash_domain::threads::kanban::Ending::from_root(root.status).is_none()
		});
	let playbooks = playbooks_view(access, thread, &state.plan, root_open).await?;
	Ok((
		TaskPlanSnapshot {
			playbooks,
			unconfirmed: silent_node.is_some(),
			settlement_rollup: None,
			deliverables: None,
			fields: serde_json::from_value(projection)?,
		},
		silent_node,
	))
}

#[allow(dead_code)]
async fn visible_cards(
	access: &mut Access,
	thread: Uuid,
	cards: &BTreeMap<String, Uuid>,
) -> Result<BTreeSet<String>> {
	Ok(visible_cards_checked(access, thread, cards, None)
		.await?
		.visible)
}

async fn visible_cards_checked(
	access: &mut Access,
	_thread: Uuid,
	cards: &BTreeMap<String, Uuid>,
	teams: Option<&Teams>,
) -> Result<CheckedCards> {
	let mut visible = BTreeSet::new();
	let mut silent_node = None;
	for (id, card) in cards {
		access.begin_row();
		let thread_outcome = access.allowed(*card, "thread.read").await;
		match access.classify_row(thread_outcome).await? {
			RowVisibility::Visible => {}
			RowVisibility::Hidden => continue,
			RowVisibility::Unconfirmed(node) => {
				silent_node.get_or_insert(node);
				continue;
			}
		}
		let owned_team;
		let team = if let Some(cached) = teams.and_then(|map| map.get(card)) {
			cached
		} else {
			owned_team = read_team(&mut **access.tx, *card).await?;
			&owned_team
		};
		let sight = Box::pin(TeamSight::of(access, *card, team)).await?;
		if let Some((_, node)) = sight.silent.into_iter().next() {
			silent_node.get_or_insert(node);
		}
		if sight.visible {
			visible.insert(id.clone());
		}
	}
	Ok(CheckedCards {
		visible,
		silent_node,
	})
}

/// What a viewer who does not own the Card can tell about one team. Its Thread
/// is checked by the caller.
pub(crate) struct TeamSight {
	/// Whether the viewer may see the team's work as a whole, its Work Queues
	/// included: they can read a member's Task and the Run it works in, or a
	/// Task given to another Node, or the team has no work yet.
	pub(crate) visible: bool,
	/// The Nodes that did not answer, once per member they hide.
	pub(crate) silent: Vec<(Uuid, String)>,
	/// The members' Tasks and Runs the viewer can read.
	pub(crate) sources: crate::apps::workspaces::repositories::card_work::Sources,
}

impl TeamSight {
	pub(crate) async fn of(access: &mut Access, card: Uuid, team: &Saved) -> Result<Self> {
		let member_task_ids: BTreeSet<Uuid> = team
			.runtime
			.members
			.values()
			.map(|member| member.task)
			.collect();
		let node_task_ids: BTreeSet<Uuid> = team.runtime.node_tasks.keys().copied().collect();
		let member_run_ids: BTreeSet<Uuid> = team
			.runtime
			.members
			.values()
			.filter_map(|member| member.run)
			.collect();
		let all_task_ids: BTreeSet<Uuid> = member_task_ids
			.iter()
			.chain(node_task_ids.iter())
			.copied()
			.collect();
		// Only a team without work is judged by what else its Thread holds, so a
		// long history of settled work costs nothing here.
		let idle = all_task_ids.is_empty();
		let among = |column: &'static str, ids: &BTreeSet<Uuid>| {
			Expr::col(column).is_in(ids.iter().copied().map(Expr::value))
		};
		let task_filter = if idle {
			Expr::col("thread_id").eq(Expr::value(card))
		} else {
			among("id", &all_task_ids)
		};
		let tasks: Vec<aidash_domain::Task> = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("tasks"))
				.and_where(task_filter)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let run_filter = if idle {
			Expr::col("thread_id").eq(Expr::value(card))
		} else {
			among("id", &member_run_ids)
		};
		let runs: Vec<aidash_domain::RunMetadata> = if !idle && member_run_ids.is_empty() {
			Vec::new()
		} else {
			crate::database::query_as(
				&Query::select()
					.columns(
						crate::database::RUN_METADATA_COLUMNS
							.iter()
							.copied()
							.map(Alias::new),
					)
					.from(Alias::new("task_executions"))
					.and_where(run_filter)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?
		};
		let checked_outcome: Result<(_, _)> = async {
			let mut task_status = std::collections::HashMap::with_capacity(tasks.len());
			for task in &tasks {
				access.begin_row();
				let outcome = access.task_visible(task).await;
				task_status.insert(task.id, access.classify_row(outcome).await?);
			}
			let mut run_status = std::collections::HashMap::with_capacity(runs.len());
			for run in &runs {
				access.begin_row();
				let outcome = access.run_visible(run).await;
				run_status.insert(run.id, access.classify_row(outcome).await?);
			}
			Ok((task_status, run_status))
		}
		.await;
		let (task_status, run_status) = checked_outcome?;
		let mut sources = crate::apps::workspaces::repositories::card_work::Sources::default();
		for task in &tasks {
			if matches!(task_status.get(&task.id), Some(RowVisibility::Visible)) {
				sources.task(task);
			}
		}
		for run in &runs {
			if matches!(run_status.get(&run.id), Some(RowVisibility::Visible)) {
				sources.run(run);
			}
		}
		let mut card_visible = false;
		let mut silent = Vec::new();
		let mut record = |row: Uuid, status: &RowVisibility| match status {
			RowVisibility::Visible => card_visible = true,
			RowVisibility::Unconfirmed(node) => silent.push((row, node.clone())),
			RowVisibility::Hidden => {}
		};
		for member in team.runtime.members.values() {
			let task = task_status
				.get(&member.task)
				.unwrap_or(&RowVisibility::Hidden);
			let run = match member.run {
				Some(id) => run_status.get(&id).unwrap_or(&RowVisibility::Hidden),
				None => &RowVisibility::Visible,
			};
			let row = match (member.run, task) {
				(Some(run), RowVisibility::Visible) => run,
				_ => member.task,
			};
			record(row, &task.and(run));
		}
		for id in &node_task_ids {
			record(*id, task_status.get(id).unwrap_or(&RowVisibility::Hidden));
		}
		if team.runtime.members.is_empty() && node_task_ids.is_empty() {
			for (row, direct) in task_status.iter().chain(&run_status) {
				record(*row, direct);
			}
			card_visible |= tasks.is_empty() && runs.is_empty();
		}
		Ok(Self {
			visible: card_visible,
			silent,
			sources,
		})
	}
}

fn filter_plan(plan: &mut ActivePlan, visible: &BTreeSet<String>) {
	plan.entries.retain(|id, _| visible.contains(id));
	for entry in plan.entries.values_mut() {
		if entry
			.task
			.parent
			.as_ref()
			.is_some_and(|parent| !visible.contains(parent))
		{
			entry.task.parent = None;
		}
		entry
			.task
			.dependencies
			.retain(|dependency| visible.contains(&dependency.producer));
	}
}

fn revision_id(thread: Uuid, revision: u64) -> Uuid {
	Uuid::new_v5(&thread, &revision.to_be_bytes())
}

pub(crate) async fn replay(
	access: &mut Access,
	thread: Uuid,
	revision: u64,
) -> Result<Option<TaskPlanSnapshot>> {
	let snapshot: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("snapshot"))
			.from(Alias::new("task_plan_revisions"))
			.and_where(Expr::col("id").eq(Expr::value(revision_id(thread, revision))))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	let Some(snapshot) = snapshot else {
		return Ok(None);
	};
	let mut state: State = serde_json::from_value(snapshot)?;
	state.proposals.clear();
	let owner = access.thread(thread).await?.attributes["owner"] == access.identity.subject;
	let mut sources = Some(access.new_plan_sources());
	let (projection, _) =
		project_with_status(access, thread, &mut state, None, owner, &mut sources).await?;
	Ok(Some(projection))
}

/// A new Conductor Run can resume reviewing proposals after an interruption.
/// A proposal whose base has since changed remains available as a draft.
fn recover_review(state: &mut State, reviewer: Uuid) {
	for proposal in &mut state.proposals {
		if proposal.status == ProposalStatus::Reviewing
			&& (proposal.reviewer != Some(reviewer)
				|| proposal.change.revision != state.plan.revision)
		{
			proposal.status = ProposalStatus::Draft;
			proposal.reviewer = None;
		}
	}
}

/// Save a Task Plan proposal. Under the Conductor Request contract an
/// admitted (Reviewing) proposal carries `request`, the Conductor Request
/// its admission opens; a Draft never does.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn propose(
	access: &mut Access,
	thread: Uuid,
	id: Uuid,
	author: &str,
	reviewer: Uuid,
	change: Value,
	reason: &str,
	request: Option<aidash_domain::conductor_request::ConductorRequestId>,
	conflict: ProposalConflict,
) -> Result<Value> {
	teams::require_open_root(access, thread).await?;
	let mut state = read(&mut **access.tx, thread).await?;
	recover_review(&mut state, reviewer);
	if let Some(prior) = state.proposals.iter().find(|proposal| proposal.id == id) {
		return Ok(json!({"proposal":id,"status":prior.status,
			"request_id":prior.request.map(|request| request.to_string())}));
	}
	let (change, migrations) = match topology::task_plan::decode_change_with_migrations(
		&serde_json::to_string(&change)?,
	) {
		Ok(decoded) => decoded,
		Err(violations) => {
			let refusal = aidash_domain::coordination::Refusal::PlanChangeUnreadable {
				words: serde_json::to_string(&violations)?,
			};
			let mut output = refusal.receipt("refused");
			output["violations"] = json!(violations);
			return Ok(output);
		}
	};
	if change.revision != state.plan.revision {
		return Err(Error::Conflict("The Task Plan revision changed.".into()));
	}
	let reviewing = state
		.proposals
		.iter()
		.find(|p| p.status == ProposalStatus::Reviewing)
		.map(|p| p.id);
	if let Some(current) = reviewing
		&& conflict == ProposalConflict::Refuse
	{
		let mut output =
			aidash_domain::coordination::Refusal::ProposalUnderReview { proposal: current }
				.receipt("refused");
		output["code"] = json!("proposal_under_review");
		output["reviewing"] = json!(current);
		output["reason"] = json!(format!("Proposal {current} is already under review."));
		return Ok(output);
	}
	let status = if reviewing.is_some() {
		ProposalStatus::Draft
	} else {
		ProposalStatus::Reviewing
	};
	let request = request.filter(|_| status == ProposalStatus::Reviewing);
	state.proposals.push(Proposal {
		id,
		author: author.into(),
		reviewer: (status == ProposalStatus::Reviewing).then_some(reviewer),
		reason: reason.into(),
		change,
		migrations,
		status,
		request,
	});
	write(access, thread, &state).await?;
	Ok(json!({"proposal":id,"status":status,"reviewing":reviewing,
		"request_id":request.map(|request| request.to_string())}))
}

/// `WithdrawProposal` (ADR 0240 §3): the request's origin ended or moved,
/// so its proposal leaves review and ADR 0177's single review slot frees.
pub(crate) async fn withdraw_for_request(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	id: Uuid,
) -> Result<()> {
	let mut state = read(&mut *tx, thread).await?;
	let Some(proposal) = state
		.proposals
		.iter_mut()
		.find(|proposal| proposal.id == id)
	else {
		return Ok(());
	};
	if matches!(
		proposal.status,
		ProposalStatus::Reviewing | ProposalStatus::Draft
	) {
		proposal.status = ProposalStatus::Withdrawn;
		proposal.reviewer = None;
		write_tx(tx, thread, &state).await?;
	}
	Ok(())
}

pub(super) async fn reject(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: Value,
) -> Result<Value> {
	let id: Uuid = serde_json::from_value(input["proposal"].clone())?;
	let reason = input["reason"].as_str().map(str::trim).unwrap_or("");
	// The Conductor Request tool set requires the reason the proposer reads
	// (ADR 0240 §3); an older binding's schema has no reason.
	let requests_contract = super::requests::binds_requests(run);
	if requests_contract && reason.is_empty() {
		return Err(Error::ToolRefused(
			CallRefusal::RejectionUnexplained.refused(),
		));
	}
	// Take the Card's head before mutating the Task Plan so lock ordering
	// stays `card_heads -> task_plans` (ADR 0240 §6).
	let mut ledger = super::requests::lock(&mut **access.tx, run.thread_id).await?;
	let mut state = read(&mut **access.tx, run.thread_id).await?;
	recover_review(&mut state, run.id);
	let proposal = state
		.proposals
		.iter_mut()
		.find(|proposal| proposal.id == id)
		.ok_or(Error::NotFound("Task Plan proposal".into()))?;
	let request = proposal.request;
	match proposal.status {
		ProposalStatus::Reviewing | ProposalStatus::Draft => {
			proposal.status = ProposalStatus::Rejected;
			proposal.reviewer = None;
		}
		ProposalStatus::Rejected => {
			return Ok(json!({"proposal":id,"status":"rejected",
				"request_id":request.map(|request| request.to_string())}));
		}
		_ => {
			return Err(Error::ToolRefused(
				PlanRefusal::ProposalNotUnderReview.refused(),
			));
		}
	}
	write(access, run.thread_id, &state).await?;
	if request.is_some() {
		let mut ledger = ledger
			.take()
			.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
		super::requests::decide(
			&f.store,
			&mut **access.tx,
			&mut ledger,
			aidash_domain::conductor_request::LedgerCommand::Proposal {
				proposal: id,
				transition: aidash_domain::conductor_request::ProposalTransition::Reject {
					reason: reason.into(),
				},
			},
			Some(run.id),
			None,
		)
		.await?;
	}
	Ok(json!({"proposal":id,"status":"rejected",
		"request_id":request.map(|request| request.to_string())}))
}

pub(crate) async fn withdraw(
	access: &mut Access,
	store: &crate::store::Store,
	thread: Uuid,
	id: Uuid,
) -> Result<()> {
	// The Card's head comes before the Task Plan and any Run row (ADR 0240
	// §6), and stays held for the coupled request below.
	let mut ledger = super::requests::lock(&mut **access.tx, thread).await?;
	teams::require_open_root(access, thread).await?;
	let mut state = read(&mut **access.tx, thread).await?;
	let proposal = state
		.proposals
		.iter_mut()
		.find(|proposal| proposal.id == id && proposal.author == access.identity.subject)
		.ok_or(Error::NotFound("Task Plan proposal".into()))?;
	let request = proposal.request;
	match proposal.status {
		ProposalStatus::Reviewing | ProposalStatus::Draft => {
			proposal.status = ProposalStatus::Withdrawn;
			proposal.reviewer = None;
		}
		ProposalStatus::Withdrawn => return Ok(()),
		_ => return Err(Error::ToolRefused(PlanRefusal::ProposalNotOpen.refused())),
	}
	write(access, thread, &state).await?;
	if request.is_some() {
		let mut ledger = ledger
			.take()
			.ok_or_else(|| Error::Conflict("The Card is closed or unavailable.".into()))?;
		super::requests::decide(
			store,
			&mut **access.tx,
			&mut ledger,
			aidash_domain::conductor_request::LedgerCommand::Proposal {
				proposal: id,
				transition: aidash_domain::conductor_request::ProposalTransition::Withdraw {
					reason: "The person withdrew the proposal.".into(),
				},
			},
			None,
			None,
		)
		.await?;
	}
	Ok(())
}

async fn source(access: &mut Access, id: Uuid) -> Result<Message> {
	crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or_else(|| Error::NotFound("Task result message".into()))
}

async fn result_visible(
	access: &mut Access,
	root: Uuid,
	subnode: Option<Uuid>,
	message: &Message,
	sources: &mut Option<Box<PlanSources>>,
) -> Result<crate::authorization::access::RowVisibility> {
	let identity = access.identity.clone();
	let subjects = access.subjects.clone();
	let mut reader = access.publisher_view(identity, subjects).await?;
	reader.begin_plan_projection(sources);
	reader.begin_row();
	let decision = async {
		let mut threads = teams::delivery_proof_threads(&mut reader, message.thread_id).await?;
		if let Some(card) = subnode {
			threads.push(card);
		}
		reader.context = json!({
			"thread_id": root,
			"subnode_read_threads": threads,
		});
		let thread = reader.thread(message.thread_id).await?;
		Ok(reader.decide(&thread, "thread.read").await? && reader.message_visible(message).await?)
	}
	.await;
	let visibility = reader.classify_row(decision).await;
	reader.end_plan_projection(sources);
	visibility
}

// A queue seat has no persistent Member. Only recorded item Tasks and
// their own Participants may supply results, never a feeder or an external request.
fn queue_producers(team: &teams::Runtime) -> impl Iterator<Item = (Uuid, Option<Uuid>)> + '_ {
	team.queues.values().flat_map(|queue| {
		queue
			.state
			.items
			.values()
			.filter_map(|item| item.child_task_id.map(|id| (id, None)))
			.chain(
				queue
					.executions
					.values()
					.flat_map(|execution| execution.participants.values().map(|p| (p.task, p.run))),
			)
	})
}

pub(super) async fn confirm(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: Value,
) -> Result<Value> {
	let input: ConfirmationInput = serde_json::from_value(input)?;
	aidash_domain::nonempty(&input.result, "Task result name")?;
	let (mut state, teams) = read_with_teams(&mut **access.tx, run.thread_id).await?;
	let entry = state
		.plan
		.entries
		.get(&input.task)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
		))?;
	if entry.execution == Execution::Ready {
		return Err(Error::ToolRefused(
			PlanRefusal::ResultOfUnstartedTask.refused(),
		));
	}
	let message = source(access, input.message).await?;
	let subnode = state
		.subnodes
		.get(&input.task)
		.copied()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
		))?;
	let team = &teams[&subnode];
	let local_result = message.run_id.is_some_and(|producer| {
		team.runtime
			.members
			.values()
			.any(|member| member.run == Some(producer))
	});
	let node_result = message
		.completion
		.as_ref()
		.is_some_and(|completion| team.runtime.node_tasks.contains_key(&completion.task_id));
	let item_result = queue_producers(&team.runtime).any(|(task, producer)| {
		producer.is_some_and(|id| message.run_id == Some(id))
			|| message
				.completion
				.as_ref()
				.is_some_and(|completion| completion.task_id == task)
	});
	if !local_result && !node_result && !item_result {
		return Err(Error::ToolRefused(
			PlanRefusal::ResultNotPublishedByProducer.refused(),
		));
	}
	if !matches!(
		result_visible(access, run.thread_id, None, &message, &mut None).await?,
		crate::authorization::access::RowVisibility::Visible
	) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
		));
	}
	if !state.results.iter().any(|record| {
		record.task == input.task
			&& record.name == input.result
			&& record.version == input.message
			&& record.by == Confirmation::Conductor
	}) {
		state.results.push(Confirmed {
			task: input.task,
			name: input.result,
			version: input.message,
			thread: message.thread_id,
			by: Confirmation::Conductor,
		});
		write(access, run.thread_id, &state).await?;
	}
	confirm_deliverables(access, &message, "conductor").await?;
	// The host commits the next as-written Tasks in the same transaction.
	let committed = commit_playbook_tasks(access, f, run, "confirm").await?;
	let mut output = json!({"version":input.message});
	for key in ["revision", "team_tasks", "dispatch"] {
		if let Some(value) = committed.get(key) {
			output[key] = value.clone();
		}
	}
	// Confirming is an ordinary call: it reports the Tasks it started and the
	// Conductor goes on. Its receipt must not announce a wait nobody enters.
	ToolOutcome::Handoff(HandoffOutcome::Committed).write_receipt(&mut output);
	Ok(output)
}

/// Fix which Deliverables the confirmed Message stands for.
async fn confirm_deliverables(access: &mut Access, message: &Message, by: &str) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	crate::apps::workspaces::repositories::lineage::outputs::confirm_in(
		&mut **access.tx,
		&tenant,
		message,
		by,
	)
	.await
}

pub(super) async fn confirm_exit(
	access: &mut Access,
	f: &Federation,
	root: Uuid,
	subnode: Uuid,
	seat: &str,
	result: &str,
	message: &Message,
) -> Result<Vec<Value>> {
	aidash_domain::nonempty(result, "Task result name")?;
	let mut state = read(&mut **access.tx, root).await?;
	let (task, _) = state
		.subnodes
		.iter()
		.find(|(_, id)| **id == subnode)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
		))?;
	let entry = &state.plan.entries[task];
	if entry.retired.is_some() || entry.stop_reason.is_some() {
		return Err(Error::ToolRefused(PlanRefusal::ProducerStopping.refused()));
	}
	state.results.push(Confirmed {
		task: task.clone(),
		name: result.into(),
		version: message.id,
		thread: message.thread_id,
		by: Confirmation::ExitPoint(seat.into()),
	});
	write(access, root, &state).await?;
	confirm_deliverables(access, message, seat).await?;
	let super::PlaybookChoice::Chosen(record) = super::choice(access, root).await? else {
		return Ok(Vec::new());
	};
	if record.as_written_item().is_none() {
		return Ok(Vec::new());
	}
	// The producing seat confirms the result. The root's Conductor authority
	// starts its consumer in the same transaction.
	let root_task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
		.await?
		.ok_or_else(|| Error::NotFound("Root Task".into()))?;
	let conductor = crate::apps::execution::capabilities::services::endpoints::run_of_task(
		access,
		root_task.id,
	)
	.await?;
	let identity = access.identity.clone();
	let subjects = super::recipient_subjects(access, conductor.id).await?;
	let mut scope = access.publisher_view(identity, subjects).await?;
	scope.context = json!({"thread_id":root,"task_id":root_task.id,"run_id":conductor.id});
	scope.read_run = Some(conductor.id);
	// Reprove approvals for the Conductor. The Participant's admission set
	// cannot be reused under the Conductor's subject chain.
	let inherited = std::mem::replace(&mut scope.inherited_lease, false);
	let catalog = crate::authorization::catalog::list_in(&mut scope, &Default::default()).await;
	scope.inherited_lease = inherited;
	catalog?;
	let mut output = commit_playbook_tasks(&mut scope, f, &conductor, "confirm-exit").await?;
	let mut dispatches = output
		.get_mut("dispatch")
		.and_then(Value::as_array_mut)
		.map(std::mem::take)
		.unwrap_or_default();
	for dispatch in &mut dispatches {
		dispatch["playbook_conductor"] = json!(conductor.id);
	}
	Ok(dispatches)
}

pub(crate) async fn fills_person_seat(
	access: &mut Access,
	thread: Uuid,
	assignments: &[aidash_domain::tool::conductor::PersonAssignment],
) -> Result<bool> {
	let super::PlaybookChoice::Chosen(record) = super::choice(access, thread).await? else {
		return Ok(false);
	};
	let mut books = Vec::new();
	for reference in record.items {
		let (_, book) = super::playbook_document(access, &reference).await?;
		books.push((reference, book));
	}
	let plan = read(&mut **access.tx, thread).await?.plan;
	let saved = super::saved(access, thread).await?;
	for assignment in assignments {
		if !aidash_domain::playbook::fills_open_seat(&books, assignment) {
			continue;
		}
		let previous = match &assignment.task {
			Some(id) => plan
				.entries
				.get(id)
				.and_then(|entry| entry.task.topology.as_ref()),
			None => saved.as_ref().map(|team| &team.document),
		};
		let unchanged = previous.is_some_and(|team| {
			team.participants.iter().any(|p| {
				matches!(p, Participant::Person { id, person, .. }
					if id == &assignment.seat && person == &assignment.person)
			})
		});
		if !unchanged {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Every Task needs its own current approvals. The Tasks share one key order,
/// so the approvals of the whole transition are locked in one read (ADR 0256).
async fn require_approvals(access: &mut Access, root: Uuid, tasks: &[&PlannedTask]) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource, SortedIds};
	let ids = SortedIds::new(tasks.iter().flat_map(|task| task.approvals.iter().copied()));
	if ids.is_empty() {
		return Ok(());
	}
	let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
	let resource = LockResource::HumanRequests;
	let behavior = lock_order::late_in(&mut **access.tx, resource, &keys).await?;
	let rows = lock_order::query_all(
		&mut **access.tx,
		resource,
		keys,
		LockMode::Share,
		behavior,
		Query::select()
			.columns(["id", "response", "answered_by"].map(Alias::new))
			.from(Alias::new("human_requests"))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("thread_id").eq(Expr::value(root)))
			.and_where(Expr::col("kind").eq("APPROVAL_REQUIRED"))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_owned(),
		None,
		Some("id"),
	)
	.await?;
	let mut approved = BTreeSet::new();
	for row in rows {
		let answer: Option<Value> = row.try_get("response")?;
		let approver: Option<String> = row.try_get("answered_by")?;
		if approver.is_some_and(|name| {
			access
				.snapshot
				.bundle
				.subjects
				.get(&name)
				.is_some_and(|subject| subject.enabled)
		}) && answer.is_some_and(|answer| answer == true || answer["approved"] == true)
		{
			approved.insert(row.try_get::<Uuid>("id")?);
		}
	}
	for task in tasks {
		if let Some(approval) = task.approvals.iter().find(|id| !approved.contains(*id)) {
			return Err(Error::ToolRefused(
				PlanRefusal::ApprovalRequired {
					words: format!("Task {}, approval {approval}", task.id),
				}
				.refused(),
			));
		}
	}
	Ok(())
}

async fn evidence(
	access: &mut Access,
	root: Uuid,
	confirmed: &Confirmations<'_>,
	task: &PlannedTask,
) -> Result<Vec<Message>> {
	let mut messages = Vec::new();
	for dependency in &task.dependencies {
		let record = dependency
			.version
			.and_then(|_| confirmed.find(dependency))
			.ok_or_else(|| {
				Error::ToolRefused(
					PlanRefusal::ResultRequired {
						words: format!(
							"Task {}: {} from {}",
							task.id, dependency.result, dependency.producer
						),
					}
					.refused(),
				)
			})?;
		let message = source(access, record.version).await?;
		if message.thread_id != record.thread
			|| !matches!(
				result_visible(access, root, None, &message, &mut None).await?,
				crate::authorization::access::RowVisibility::Visible
			) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		messages.push(message);
	}
	Ok(messages)
}

async fn create_subnode_thread(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &PlannedTask,
) -> Result<Task> {
	let tenant = access.identity.tenant.clone();
	let owner = access.identity.subject.clone();
	let resource = access.thread(run.thread_id).await?;
	access.require(&resource, "task.create").await?;
	let id = Uuid::new_v4();
	let space = crate::apps::workspaces::repositories::scratch::thread_space_id(
		&mut **access.tx,
		&tenant,
		run.thread_id,
	)
	.await?;
	f.store
		.create_thread_in(
			&mut access.tx,
			crate::store::ThreadInsert {
				id,
				tenant: &tenant,
				node: &run.node,
				title: &task.id,
				scratch_space_id: space,
				created_by: &owner,
				card_thread_id: Some(run.thread_id),
				completion_review: None,
			},
		)
		.await?;
	f.store
		.record_thread_tenant_in(&mut access.tx, id, &tenant, &owner)
		.await?;
	let mut description = format!(
		"{}\n\nCompletion criteria\n{}",
		task.deliverable, task.completion_criteria,
	);
	if let Some(setup) = &task.duty_observation {
		use std::fmt::Write as _;
		let _ = write!(
			&mut description,
			"\n\nDuty observation\n{}\nExact payload matches\n{}",
			setup.condition, setup.matches,
		);
	}
	let root = f
		.store
		.create_task_in(
			&mut access.tx,
			id,
			&aidash_domain::NewTask {
				task_model: None,
				title: task.id.clone(),
				description,
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			&owner,
			None,
		)
		.await?;
	// Seal the Subnode Thread after inserting its Root Task.
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("conducted"), true)
				.and_where(Expr::col("id").eq(Expr::value(id)));
		},
	)
	.await?;
	access.tx.forget_thread_owner(id);
	Ok(root)
}

/// A planned Subnode inherits the Approval Mode of its Card
/// (#1439): its own Thread and every member Thread of its team take the parent
/// Card's mode, when the owner set one.
async fn inherit_approval_mode(access: &mut Access, parent: Uuid, subnode: &Task) -> Result<()> {
	use crate::apps::identity::repositories::approval_preferences;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let Some(mode) =
		approval_preferences::thread_mode(&mut **access.tx, &tenant, &subject, parent).await?
	else {
		return Ok(());
	};
	approval_preferences::set_thread_mode(
		&mut *access.tx,
		&tenant,
		&subject,
		subnode.thread_id,
		Some(mode),
	)
	.await?;
	super::set_participant_mode(access, subnode.thread_id, mode).await
}

async fn stop_task(
	access: &mut Access,
	f: &Federation,
	source: &Run,
	subnode: Uuid,
	id: &str,
	reason: &str,
) -> Result<()> {
	teams::require_open_root(access, subnode).await?;
	let sender = source.executor_subject(f.config.deployment.as_str());
	release_setup_wait(access, subnode).await?;
	let key = format!("task-stop:{}:{id}", source.id);
	let audience = crate::store::Store::resolve_thread_audience(&mut **access.tx, subnode).await?;
	crate::apps::workspaces::models::Message::publish_message(
		&mut **access.tx,
		crate::apps::workspaces::models::NewMessage {
			thread: subnode,
			sender: &sender,
			content: &format!("Stop requested for {id}\n\n{reason}"),
			key: Some(&key),
			publisher: Publisher::Run(source.id),
			cause: None,
		},
		audience,
	)
	.await?;
	Box::pin(stops::stop_team(access, f, source, subnode, reason)).await?;
	Ok(())
}

/// D12 applies to the first Conductor change of a multi-Task Playbook.
/// The proposed change and its free-text reason cannot supply the trigger.
async fn takeover_block(
	access: &mut Access,
	run: &Run,
	state: &State,
) -> Result<Option<Violation>> {
	if state
		.plan
		.entries
		.values()
		.any(|entry| entry.execution == Execution::Failed)
	{
		return Ok(None);
	}

	// Include Topology Requests from a participant's own Thread, which
	// belongs to the Task Card, as well as requests on the Card itself.
	let cards: Vec<_> = state
		.subnodes
		.values()
		.copied()
		.chain([run.thread_id])
		.collect();
	let members = Query::select()
		.column("id")
		.from("threads")
		.and_where(Expr::col("card_thread_id").is_in(cards.iter().copied().map(Expr::value)))
		.and_where(Expr::col("deleted_at").is_null())
		.to_owned();
	let request: Option<Uuid> = native::query_scalar(
		&crate::apps::execution::models::event_records::readable(&mut **access.tx)
			.await?
			.column("id")
			.and_where(Expr::col("kind").eq("topology.requested"))
			.and_where(
				Expr::col("thread_id")
					.is_in(cards.into_iter().map(Expr::value))
					.or(Expr::col("thread_id").in_subquery(members)),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	if request.is_some() {
		return Ok(None);
	}

	// The initial request is the Root Task description. Only a subsequent
	// human message included in this turn counts, never a team notice.
	let turn = run.state.tool()?;
	let seen = turn
		.media_inferred_through_seq
		.unwrap_or(turn.included_input_seq);
	let inputs =
		crate::apps::execution::models::RunInput::for_run(&mut **access.tx, run.id).await?;
	if inputs.iter().any(|input| {
		input.seq <= seen
			&& input.message_id.is_some()
			&& (input.is_channel_message() || input.idempotency_key.starts_with("subject-human:"))
			&& access
				.snapshot
				.bundle
				.subjects
				.get(&input.sender)
				.is_some_and(|subject| {
					subject.enabled && subject.kind == aidash_domain::policy::SubjectKind::User
				})
	}) {
		return Ok(None);
	}
	// A local human_request resumes through ContextEvent::Human, without
	// adding a channel message. Its answer must belong to this very Run.
	let questions = crate::apps::execution::models::HumanRequest::for_run(
		&mut **access.tx,
		run.id,
		run.thread_id,
	)
	.await?;
	if questions.iter().any(|question| {
		aidash_application::capabilities::approvals::observed_question_answer(
			&access.snapshot.bundle,
			question,
			&run.context,
		)
	}) {
		return Ok(None);
	}
	Ok(Some(Violation::new(
		Rule::Form,
		"playbook_takeover_trigger_required",
		"/departure_reasons/left_as_written",
		"Change an as-written plan only after a Task failure, a Topology Request or a person's follow-up.",
	)))
}

pub(super) async fn thread_takeover_block(
	access: &mut Access,
	run: &Run,
) -> Result<Option<Violation>> {
	let state = read(&mut **access.tx, run.thread_id).await?;
	takeover_block(access, run, &state).await
}

/// Who asks to commit the next group: the Conductor's tool, or the host
/// running a Playbook as written. Both share one path (contract section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApplyOrigin {
	Conductor,
	Host,
}

pub(super) fn apply<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	run: &'a Run,
	input: Value,
	recovery_files: &'a super::work_queues::judge::storage::FetchedFiles,
	key: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<Value>> {
	// Keep per-team admission futures out of the enclosing worker coroutine.
	Box::pin(apply_next_group(
		access,
		f,
		run,
		input,
		recovery_files,
		key,
		ApplyOrigin::Conductor,
	))
}

async fn apply_next_group(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: Value,
	recovery_files: &super::work_queues::judge::storage::FetchedFiles,
	key: &str,
	origin: ApplyOrigin,
) -> Result<Value> {
	use crate::apps::execution::models::subnodes::SubnodeOperationReceipt;
	let document = input["document"]
		.as_str()
		.ok_or_else(|| Error::ToolRefused(CallRefusal::PlanChangeMissing.refused()))?;
	// The host builds the change from a validated Playbook, which has
	// its own size limit. The smaller tool budget applies to model input.
	if origin == ApplyOrigin::Conductor && document.len() > topology::MAX_DOCUMENT_BYTES {
		return Err(Error::ToolRefused(
			CallRefusal::PlanChangeTooLarge.refused(),
		));
	}
	let signature = crate::registry::digest(&json!([run.id, "task_plan_apply", input]));
	let tenant = access.identity.tenant.clone();
	if let Some(result) =
		SubnodeOperationReceipt::replay(&mut **access.tx, &tenant, run.id, key, &signature).await?
	{
		return Ok(result);
	}
	// What the change resolves is checked whole before anything is applied
	// (ADR 0240 §3). This also takes the Card's head before the plan.
	let resolution = match origin {
		ApplyOrigin::Conductor => {
			super::requests::resolution::Resolution::prepare(access, run, &input, false).await?
		}
		ApplyOrigin::Host => None,
	};
	let (mut state, teams) = read_with_teams(&mut **access.tx, run.thread_id).await?;
	let (change, migrations) = match origin {
		ApplyOrigin::Host => (serde_json::from_str(document)?, BTreeMap::new()),
		ApplyOrigin::Conductor => {
			match topology::task_plan::decode_change_with_migrations(document) {
				Ok(decoded) => decoded,
				Err(violations) => return Ok(json!({"violations":violations})),
			}
		}
	};
	let departure_reasons = super::departure_reasons(&input)?;
	if change.operations.is_empty() && migrations.is_empty() && input["proposal"].is_null() {
		if change.revision != state.plan.revision {
			return Err(Error::Conflict("The Task Plan revision changed.".into()));
		}
		if resolution.as_ref().is_some_and(|r| !r.is_empty()) {
			return Err(Error::ToolRefused(
				CallRefusal::ResolvesWithoutChange.refused(),
			));
		}
		// A final omission changes only the Thread's reasons. No Task
		// operation, new plan revision or team wait is needed.
		if !departure_reasons.is_empty() {
			let Some(view) = playbooks_view(access, run.thread_id, &state.plan, true).await? else {
				return Err(Error::ToolRefused(PlanRefusal::NoPlaybooks.refused()));
			};
			let missing = omission_keys(view);
			if departure_reasons.keys().any(|key| !missing.contains(key)) {
				return Err(Error::ToolRefused(
					PlanRefusal::OmissionNotPending.refused(),
				));
			}
			let super::PlaybookChoice::Chosen(mut record) =
				super::choice(access, run.thread_id).await?
			else {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
				));
			};
			record.reasons.extend(departure_reasons);
			super::write_playbooks(access, run.thread_id, &record).await?;
			let result = json!({"revision":state.plan.revision,"violations":[]});
			f.store
				.event(
					&mut access.tx,
					Some(run.thread_id),
					"task_plan.changed",
					json!({"revision":state.plan.revision,"run_id":run.id}),
				)
				.await?;
			SubnodeOperationReceipt::save(
				&mut **access.tx,
				&tenant,
				run.id,
				key,
				&signature,
				result.clone(),
			)
			.await?;
			return Ok(result);
		}
		let tasks = active_team_tasks(&state, &teams);
		// Pending queue items have no child Task until dispatch (#1395).
		if tasks.is_empty()
			&& !unsettled_queues(&state, &teams)
			&& !has_pending_observation(&mut **access.tx, run.id).await?
		{
			let setups = setup_waits(&state);
			let registered = setup_events(&mut **access.tx, &setups).await?;
			if let Some((id, _)) = setups
				.iter()
				.find(|(_, wait)| !registered.contains_key(*wait))
			{
				return Err(Error::ToolRefused(
					PlanRefusal::EndedWithoutObservation {
						words: id.to_string(),
					}
					.refused(),
				));
			}
			return Err(Error::ToolRefused(PlanRefusal::NothingToWaitOn.refused()));
		}
		let recoveries = super::work_queues::expert::plan_recoveries(
			access,
			run.thread_id,
			&state.subnodes,
			&teams,
		)
		.await?;
		if let Some(node) = recoveries.silent_node {
			return Err(Error::NodeUnreachable {
				node,
				after_effect: false,
			});
		}
		// A wait that changes nothing is refused outright while the Card Writer
		// would deny it (ADR 0240 §6): nothing committed to go on with.
		let tasks: Vec<Uuid> = tasks.into_iter().collect();
		if let Some((denial, open)) = super::requests::conductor_wait(
			&f.store,
			&mut **access.tx,
			run,
			true,
			Some(aidash_domain::conductor_wait::AbandoningWait::TeamWait),
			&tasks,
		)
		.await?
		{
			return Err(Error::ToolRefused(
				PlanRefusal::OpenConductorRequests {
					words: format!("{} {open}", denial.message()),
				}
				.refused(),
			));
		}
		let mut response = ToolOutcome::Handoff(HandoffOutcome::Team {
			tasks,
			wait_tasks: None,
		})
		.receipt();
		response["revision"] = json!(state.plan.revision);
		response["violations"] = json!([]);
		if !recoveries.all.is_empty() {
			response["expert_recoveries"] = json!(recoveries.all);
		}
		return Ok(response);
	}
	drop(teams);
	recover_review(&mut state, run.id);
	let proposal = input
		.get("proposal")
		.filter(|v| !v.is_null())
		.map(|id| serde_json::from_value::<Uuid>(id.clone()))
		.transpose()?;
	if let Some(id) = proposal
		&& let Some(current) = state
			.proposals
			.iter()
			.find(|p| p.status == ProposalStatus::Reviewing && p.id != id)
	{
		return Err(Error::Conflict(format!(
			"Proposal {} is already under review.",
			current.id
		)));
	}
	if let Some(id) = proposal
		&& !state.proposals.iter().any(|p| {
			p.id == id && matches!(p.status, ProposalStatus::Reviewing | ProposalStatus::Draft)
		}) {
		return Err(Error::ToolRefused(PlanRefusal::ProposalNotOpen.refused()));
	}
	// Adopting a Proposal applies what it holds, nothing else (ADR 0240 §3),
	// whether or not it opened a Conductor Request.
	let adopted = proposal.and_then(|id| state.proposals.iter().find(|p| p.id == id));
	if let Some(stored) = adopted
		&& !stored.holds(&change, &migrations)?
	{
		return Err(Error::ToolRefused(
			PlanRefusal::StoredChangeDiffers {
				proposal: stored.id,
			}
			.refused(),
		));
	}
	let adopted_request = adopted.and_then(|stored| stored.request);
	let migrated_tasks: BTreeSet<String> = migrations.keys().cloned().collect();
	let transition = match state
		.plan
		.transition_with_migrations(change, &migrated_tasks)
	{
		Ok(value) => value,
		Err(violations) => return Ok(json!({"violations":violations})),
	};
	// Departures (contract section 4): compare the Playbooks with the plan as it
	// now stands. A change without a reason, stored or given here, commits
	// nothing; taking over an as-written Thread needs `left_as_written`.
	let playbooks_update = if origin == ApplyOrigin::Conductor
		&& let super::PlaybookChoice::Chosen(mut record) =
			super::choice(access, run.thread_id).await?
	{
		let mut books = Vec::new();
		for reference in &record.items {
			let (_, playbook) = super::playbook_document(access, reference).await?;
			books.push((reference.clone(), playbook));
		}
		let mut reasons = record.reasons.clone();
		for (id, entry) in &transition.plan.entries {
			let previous = state
				.plan
				.entries
				.get(id)
				.and_then(|old| old.task.topology.as_ref());
			aidash_domain::playbook::retain_team_reasons(
				&mut reasons,
				id,
				previous,
				entry.task.topology.as_ref(),
			);
		}
		reasons.extend(departure_reasons);
		let mut declared: BTreeSet<_> = reasons.keys().cloned().collect();
		if record.r#use == PlaybookUse::AsWritten {
			declared.insert("left_as_written".into());
		}
		let report =
			aidash_domain::playbook::departures(&books, &transition.plan, &declared, &reasons);
		match report.checked_reasons() {
			Ok(checked) => record.reasons.extend(checked),
			Err(violations) => return Ok(json!({"violations": violations})),
		}
		// An explicitly selected, open Graph View proposal was verified above.
		if record.r#use == PlaybookUse::AsWritten
			&& books.iter().any(|(_, book)| book.tasks.len() > 1)
			&& proposal.is_none()
			&& let Some(violation) = takeover_block(access, run, &state).await?
		{
			return Ok(json!({"violations":[violation]}));
		}
		record.r#use = PlaybookUse::Adapted;
		Some(record)
	} else {
		None
	};
	// Work runs either in the Task Plan or in this Thread's own team, never in
	// both, or the same work is done twice (#1408).
	if !transition.admit.is_empty() && Box::pin(stops::team_running(access, run.thread_id)).await? {
		return Err(Error::ToolRefused(PlanRefusal::OwnTeamRunning.refused()));
	}
	for id in migrations.keys() {
		if !transition.reconfigure.contains(id) {
			return Err(Error::ToolRefused(
				PlanRefusal::NotEligibleForMigration {
					words: id.to_string(),
				}
				.refused(),
			));
		}
	}
	let mut checked = BTreeMap::new();
	let mut violations = Vec::new();
	let confirmed = Confirmations::new(&state.results);
	let root_task_id = crate::apps::workspaces::repositories::lineage::root_task_id_of_thread_in(
		&mut **access.tx,
		&tenant,
		run.thread_id,
	)
	.await?;
	let mut lineage_graph = match root_task_id {
		Some(root_id) => Some(
			crate::apps::workspaces::repositories::lineage::load_graph_in(
				&mut **access.tx,
				&tenant,
				root_id,
			)
			.await?,
		),
		None => None,
	};
	let mut admitted_inputs: BTreeMap<String, BTreeSet<aidash_domain::settlement::DeliverableId>> =
		BTreeMap::new();
	let mut replace_taints = Vec::new();
	if let (Some(_root_id), Some(graph)) = (root_task_id, lineage_graph.as_mut()) {
		let changed_at = chrono::Utc::now();
		for invalidation in &transition.invalidate_deliverables {
			let source_event_id = Uuid::new_v5(
				&run.thread_id,
				format!(
					"task_plan_replace:{}:{}:{key}",
					state.plan.revision, invalidation.replaced_task_id
				)
				.as_bytes(),
			);
			let reason = crate::apps::workspaces::repositories::lineage::format_reason_or_default(
				&invalidation.reason,
				"Conductor Replace invalidation",
			);
			let created = graph.apply_replace(
				&invalidation.replaced_task_id,
				&invalidation.deliverable_ids,
				source_event_id,
				reason,
				changed_at,
			)?;
			replace_taints.extend(created);
		}
	}
	for id in transition.admit.iter().chain(&transition.reconfigure) {
		let task = &transition.plan.entries[id].task;
		let mut pinned_inputs: BTreeSet<aidash_domain::settlement::DeliverableId> = task
			.dependencies
			.iter()
			.flat_map(|dep| dep.consumed_deliverables.iter().copied())
			.collect();
		if let Some(graph) = &lineage_graph {
			for (index, dep) in task.dependencies.iter().enumerate() {
				let handed_over = dep
					.version
					.and_then(|message| graph.confirmed_deliverables(message));
				if dep.consumed_deliverables.is_empty() {
					pinned_inputs.extend(handed_over.into_iter().flatten());
				} else if !dep
					.consumed_deliverables
					.iter()
					.all(|id| handed_over.as_ref().is_some_and(|known| known.contains(id)))
				{
					violations.push(Violation::new(
						Rule::Form,
						"deliverable_not_confirmed",
						format!("/tasks/{id}/dependencies/{index}/consumed_deliverables"),
						"Name only Deliverables that the confirmed result of this dependency handed over.".to_owned(),
					));
				}
			}
			if transition.admit.contains(id) && !pinned_inputs.is_empty() {
				let eval = graph.evaluate_taint(
					&aidash_domain::settlement::TaintTarget::Task {
						task_id: id.clone(),
					},
					aidash_domain::settlement::WaiverOperation::Dispatch,
					&pinned_inputs,
				);
				if let aidash_domain::settlement::TaintEvaluation::Blocked { unresolved_taints } =
					eval
				{
					violations.push(Violation::new(
						Rule::Form,
						"deliverable_tainted",
						format!("/tasks/{id}"),
						format!(
							"Task {id} depends on tainted Deliverables. Give it a sound input, or accept each with taint_waive: {}.",
							unresolved_taints
								.iter()
								.flat_map(|taint| {
									pinned_inputs
										.iter()
										.filter(|pinned| graph.reaches(taint.taint_id, **pinned))
										.map(|pinned| {
											format!(
												"taint_id {} with pinned_input {}",
												taint.taint_id.as_uuid(),
												pinned.as_uuid()
											)
										})
								})
								.collect::<Vec<_>>()
								.join(", ")
						),
					));
					continue;
				}
			}
		}
		if transition.admit.contains(id) && !pinned_inputs.is_empty() {
			admitted_inputs.insert(id.clone(), pinned_inputs);
		}
		let mut topology = task.topology.clone().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?;
		let previous = if let Some(subnode) = state.subnodes.get(id) {
			Some(read_team(&mut **access.tx, *subnode).await?)
		} else {
			None
		};
		let (errors, team) = check(access, &f.store, &mut topology, Some((f, run))).await?;
		let valid = errors.is_empty();
		violations.extend(errors.into_iter().map(|mut error| {
			error.path = format!("/tasks/{id}/topology{}", error.path);
			error
		}));
		if let Some(plan) = migrations.get(id.as_str()) {
			if transition.admit.contains(id) {
				return Err(Error::ToolRefused(
					PlanRefusal::NotStarted {
						words: id.to_string(),
					}
					.refused(),
				));
			}
			if valid {
				migration::check_task(id, previous.as_ref(), &topology, plan)?;
			}
		}
		let messages = evidence(access, run.thread_id, &confirmed, task).await?;
		let to_node = topology
			.classified_entry_points()
			.into_iter()
			.any(|entry| match entry {
				EntryPoint::Node { .. } => true,
				// A local Entry Point receives the Messages themselves.
				EntryPoint::Persistent { .. } | EntryPoint::Queued { .. } => false,
			});
		let node_inputs = if to_node {
			nodes::confirmed_inputs(access, &messages).await?
		} else {
			Vec::new()
		};
		checked.insert(id, (topology, team, messages, node_inputs, previous));
	}
	let tasks: Vec<&PlannedTask> = transition
		.admit
		.iter()
		.chain(&transition.reconfigure)
		.map(|id| &transition.plan.entries[id].task)
		.collect();
	require_approvals(access, run.thread_id, &tasks).await?;
	if !violations.is_empty() {
		return Ok(json!({"violations":violations}));
	}
	if let Some(root_id) = root_task_id {
		let changed_at = chrono::Utc::now();
		for invalidation in &transition.invalidate_deliverables {
			let source_event_id = Uuid::new_v5(
				&run.thread_id,
				format!(
					"task_plan_replace:{}:{}:{key}",
					state.plan.revision, invalidation.replaced_task_id
				)
				.as_bytes(),
			);
			let reason = crate::apps::workspaces::repositories::lineage::format_reason_or_default(
				&invalidation.reason,
				"Conductor Replace invalidation",
			);
			crate::apps::workspaces::repositories::lineage::apply_replace_in(
				&mut **access.tx,
				&tenant,
				root_id,
				&invalidation.replaced_task_id,
				&invalidation.deliverable_ids,
				source_event_id,
				&reason,
				changed_at,
			)
			.await?;
		}
		if !replace_taints.is_empty() {
			super::work_queues::notify_run_caused(
				&f.store,
				access.tx.native_mut(),
				run.id,
				&[TeamNotice::PlanReplaceTainted {
					count: replace_taints.len(),
				}
				.into()],
				format!(
					"plan-replace-taint:{}:{}:{key}",
					run.thread_id, state.plan.revision
				),
				None,
			)
			.await?;
		}
	}
	if let Some(record) = playbooks_update {
		super::write_playbooks(access, run.thread_id, &record).await?;
	}
	let wait_for_team = !transition.admit.is_empty() || !transition.stop.is_empty();
	for (id, entry) in &transition.plan.entries {
		if entry.retired.is_some()
			&& state.plan.entries.get(id).is_some_and(|prior| {
				prior.retired.is_none() && prior.task.duty_observation.is_some()
			}) && let Some(subnode) = state.subnodes.get(id)
		{
			release_setup_wait(access, *subnode).await?;
		}
	}
	state.plan = transition.plan;
	let changed_at = chrono::Utc::now();
	for id in &transition.stop {
		if let Some(entry) = state.plan.entries.get_mut(id) {
			entry.last_change_at = Some(changed_at);
		}
	}
	for id in transition.stop {
		let entry = &state.plan.entries[&id];
		if let Some(&subnode) = state.subnodes.get(&id) {
			stop_task(
				access,
				f,
				run,
				subnode,
				&id,
				entry.stop_reason.as_deref().ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))?,
			)
			.await?;
		}
	}
	let root_context = access.context.clone();
	let root_subjects = access.subjects.clone();
	let mut dispatch = Vec::new();
	for (id, (mut document, team, messages, node_inputs, previous)) in checked {
		access.context.clone_from(&root_context);
		access.subjects.clone_from(&root_subjects);
		let entry = state
			.plan
			.entries
			.get_mut(id)
			.ok_or_else(|| Error::Internal("an applied plan entry is missing".into()))?;
		entry.task.topology = Some(document.clone());
		let subnode = if let Some(subnode) = state.subnodes.get(id) {
			teams::require_open_root(access, *subnode).await?;
			crate::apps::workspaces::repositories::conducted::latest_root(access, *subnode)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
				))?
		} else {
			create_subnode_thread(access, f, run, &entry.task).await?
		};
		let revision = previous.as_ref().map_or(0, |team| team.revision);
		let operation = format!("{key}:{id}");
		let mut apply = json!({"revision":revision,"document":serde_json::to_string(&document)?});
		if let Some(plan) = migrations.get(id.as_str()) {
			apply["migration"] = serde_json::to_value(plan)?;
		}
		if origin == ApplyOrigin::Host
			&& let Some(written) = input
				.get("playbook_instructions")
				.and_then(|all| all.get(id))
		{
			apply["playbook_instructions"] = written.clone();
		}
		let plan_inputs = messages
			.iter()
			.map(|message| ConfirmedPlanInput {
				message_id: message.id,
				thread_id: message.thread_id,
			})
			.collect();
		teams::conduct(
			access,
			f,
			run,
			&subnode,
			document.clone(),
			team,
			"topology_apply",
			&apply,
			&format!("{operation}:apply"),
			&[],
			PlanInputsSpec::Set(plan_inputs),
		)
		.await?;
		inherit_approval_mode(access, run.thread_id, &subnode).await?;
		if let Some(root_id) = root_task_id
			&& let Some(deliverables) = admitted_inputs.remove(id.as_str())
		{
			crate::apps::workspaces::repositories::lineage::record_consumed_input_in(
				&mut **access.tx,
				&tenant,
				root_id,
				&aidash_domain::settlement::ConsumedInput {
					consumer_attempt: aidash_domain::settlement::AttemptId::for_plan_entry(
						subnode.thread_id,
					),
					consumer_task: id.clone(),
					source: aidash_domain::settlement::ConsumptionSource::TaskPlanDependency,
					deliverables,
				},
			)
			.await?;
		}
		if previous.is_some() {
			let current = read_team(&mut **access.tx, subnode.thread_id).await?;
			entry_inputs::require_entry_inputs(access, f, &current).await?;
			continue;
		}
		let mut text = format!("Task {id}\n\n{}", subnode.description);
		for message in &messages {
			use std::fmt::Write as _;
			let _ = write!(
				&mut text,
				"\n\nConfirmed input from Thread {} Message {}",
				message.thread_id, message.id
			);
		}
		if let Some(graph) = &lineage_graph {
			describe_selection(&mut text, graph, &entry.task);
		}
		let applied = read_team(&mut **access.tx, subnode.thread_id).await?;
		let (errors, workers) = check(access, &f.store, &mut document, Some((f, run))).await?;
		if !errors.is_empty() {
			return Err(Error::ToolRefused(
				PlanRefusal::DocumentInvalid {
					words: json!(errors).to_string(),
				}
				.refused(),
			));
		}
		entry_inputs::require_entry_inputs(access, f, &applied).await?;
		let handoff = teams::conduct(
			access,
			f,
			run,
			&subnode,
			document,
			workers,
			"work_handoff",
			&json!({"instruction":text}),
			&format!("{operation}:handoff"),
			&node_inputs,
			PlanInputsSpec::Preserve,
		)
		.await?;
		if let Some(requests) = handoff["dispatch"].as_array() {
			dispatch.extend(requests.iter().cloned());
		}
		inherit_approval_mode(access, run.thread_id, &subnode).await?;
		state.subnodes.insert(id.clone(), subnode.thread_id);
		entry.execution = Execution::Running;
		let started = chrono::Utc::now();
		entry.started_at = Some(started);
		entry.last_change_at = Some(started);
	}
	access.context = root_context;
	access.subjects = root_subjects;
	if let Some(id) = proposal
		&& let Some(proposal) = state
			.proposals
			.iter_mut()
			.find(|proposal| proposal.id == id)
	{
		proposal.status = ProposalStatus::Adopted;
		proposal.reviewer = None;
	}
	recover_review(&mut state, run.id);
	write(access, run.thread_id, &state).await?;
	native::query(
		&Query::insert()
			.into_table(Alias::new("task_plan_revisions"))
			.columns(["id", "tenant", "thread_id", "snapshot"].map(Alias::new))
			.values_panic([
				Expr::value(revision_id(run.thread_id, state.plan.revision)),
				Expr::value(&tenant),
				Expr::value(run.thread_id),
				Expr::value(serde_json::to_value(&state)?),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	f.store
		.event(
			&mut access.tx,
			Some(run.thread_id),
			"task_plan.changed",
			json!({"revision":state.plan.revision,"run_id":run.id}),
		)
		.await?;
	let current =
		super::journal::read_many(&mut **access.tx, active_cards(&state).collect()).await?;
	let team_tasks = active_team_tasks(&state, &current);
	let outcome = if wait_for_team && (!team_tasks.is_empty() || unsettled_queues(&state, &current))
	{
		HandoffOutcome::Team {
			tasks: team_tasks.iter().copied().collect(),
			wait_tasks: None,
		}
	} else {
		HandoffOutcome::Committed
	};
	let mut result = json!({"team_tasks":team_tasks});
	ToolOutcome::Handoff(outcome).write_receipt(&mut result);
	result["revision"] = json!(state.plan.revision);
	result["violations"] = json!([]);
	if let Some(graph) = &lineage_graph {
		let tainted_tasks = state.plan.taint_affected_tasks(graph);
		if !tainted_tasks.is_empty() {
			result["tainted_tasks"] = json!(tainted_tasks);
		}
		if !graph.taints().is_empty() {
			// The Conductor is shown the whole plan, but a person may have asked for
			// the correction in a Thread it cannot read. Its lease reaches the same
			// Threads as in `task_plan_read`.
			let read = PlanRead {
				original: access.context.clone(),
				access: &mut *access,
			};
			admit_subnode_threads(read.access, run.thread_id, &state).await?;
			let mut silence = Silence::default();
			let taints = super::taint::taint_views(
				read.access,
				graph,
				graph.taints().values(),
				true,
				&mut silence,
			)
			.await?;
			drop(read);
			result["confirmed_taints"] = json!(taints);
			// The change stands, so a silent Node cannot refuse it. The Conductor
			// is told that a source is missing and reads the plan for the rest.
			if !silence.is_empty() {
				result["unconfirmed"] = json!(true);
			}
		}
	}
	if !dispatch.is_empty() {
		result["dispatch"] = json!(dispatch);
	}
	let change = format!(
		"task_plan_apply: Task Plan revision {}",
		state.plan.revision
	);
	if let (Some(id), Some(request)) = (proposal, adopted_request) {
		super::requests::resolution::adopt_proposal(
			f,
			&mut **access.tx,
			run.thread_id,
			run.id,
			id,
			&change,
		)
		.await?;
		result["resolved_proposal_request"] = json!(request.to_string());
	}
	if let Some(resolution) = resolution.filter(|r| !r.is_empty()) {
		let report = resolution
			.commit(access, f, run, &change, &change, recovery_files, key)
			.await?;
		if let (Some(fields), Value::Object(report)) = (result.as_object_mut(), report) {
			fields.extend(report);
		}
	}
	SubnodeOperationReceipt::save(
		&mut **access.tx,
		&tenant,
		run.id,
		key,
		&signature,
		result.clone(),
	)
	.await?;
	Ok(result)
}

/// Tell the consumer which Deliverables of a confirmed result it is to use when
/// the plan selected only some of them.
fn describe_selection(
	text: &mut String,
	graph: &aidash_domain::settlement::LineageGraph,
	task: &PlannedTask,
) {
	use std::fmt::Write as _;
	for dependency in &task.dependencies {
		if dependency.consumed_deliverables.is_empty() {
			continue;
		}
		let _ = write!(
			text,
			"\n\nUse only these Deliverables of result {:?} from Task {}. The rest of that result is not an input of this Task.",
			dependency.result, dependency.producer
		);
		for reference in graph.resolve_settled_deliverable_references(
			&dependency.consumed_deliverables,
			Some(&task.id),
		) {
			let _ = write!(text, "\n- {}", json!(reference));
		}
	}
}

/// Commit the Tasks of the Thread's as-written Playbook whose dependencies
/// have a confirmed result and whose parent is already in the plan, through
/// the same path as `task_plan_apply`. The host calls this when the Goal
/// stands, when a Duty starts its Task, and after each confirmation, so a
/// several-Task Playbook runs with no Conductor model call (contract
/// section 3).
pub(crate) async fn commit_playbook_tasks(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	key: &str,
) -> Result<Value> {
	let mut state = read(&mut **access.tx, run.thread_id).await?;
	let mut output = json!({"revision":state.plan.revision,"violations":[]});
	let super::PlaybookChoice::Chosen(record) = super::choice(access, run.thread_id).await? else {
		return Ok(output);
	};
	let Some(reference) = record.as_written_item() else {
		return Ok(output);
	};
	let (_, playbook) = super::playbook_document(access, reference).await?;
	if playbook.single_topology().is_some() {
		return Ok(output);
	}
	let tasks = playbook.task_plan().map_err(Error::InvalidDocument)?;
	let mut dispatch = Vec::new();
	loop {
		let confirmed = Confirmations::new(&state.results);
		let mut operations = Vec::new();
		let mut instructions = serde_json::Map::new();
		for task in &tasks.tasks {
			if state.plan.entries.contains_key(&task.id)
				|| task
					.parent
					.as_ref()
					.is_some_and(|parent| !state.plan.entries.contains_key(parent))
			{
				continue;
			}
			let mut task = task.clone();
			let ready = task.dependencies.iter_mut().all(|dependency| {
				if let Some(confirmed) = confirmed.find(dependency) {
					dependency.version = Some(confirmed.version);
					true
				} else {
					false
				}
			});
			if ready {
				let written = playbook.seat_instructions(&task.id);
				if !written.is_empty() {
					instructions.insert(task.id.clone(), json!(written));
				}
				operations.push(Operation::Append { task });
			}
		}
		if operations.is_empty() {
			if state.plan.entries.is_empty() {
				return Err(Error::ToolRefused(
					PlanRefusal::NoPlaybookTaskCanStart.refused(),
				));
			}
			break;
		}
		let change = Change {
			revision: state.plan.revision,
			operations,
		};
		let input = json!({"document":serde_json::to_string(&change)?, "playbook_instructions":instructions});
		let no_recovery_files = super::work_queues::judge::storage::FetchedFiles::default();
		output = Box::pin(apply_next_group(
			access,
			f,
			run,
			input,
			&no_recovery_files,
			&format!("{key}:{}", state.plan.revision),
			ApplyOrigin::Host,
		))
		.await?;
		if output["revision"]
			.as_u64()
			.is_none_or(|revision| revision <= state.plan.revision)
		{
			return Err(Error::ToolRefused(
				PlanRefusal::NotApplied {
					words: output.to_string(),
				}
				.refused(),
			));
		}
		if let Some(group) = output.get_mut("dispatch").and_then(Value::as_array_mut) {
			dispatch.append(group);
		}
		// A newly committed parent can unblock an independent child.
		state = read(&mut **access.tx, run.thread_id).await?;
	}
	if !dispatch.is_empty() {
		output["dispatch"] = json!(dispatch);
	}
	Ok(output)
}

/// The Playbooks object the Graph View and the Kanban card read (contract
/// section 8): how the Thread uses them, their names, the host-derived
/// departures, the Open Seats the plan filled, and the Playbook Tasks that are
/// not committed yet. `null` when the Thread uses no Playbook.
async fn playbooks_view(
	access: &mut Access,
	thread: Uuid,
	plan: &ActivePlan,
	root_open: bool,
) -> Result<Option<PlaybookView>> {
	let super::PlaybookChoice::Chosen(record) = super::choice(access, thread).await? else {
		return Ok(None);
	};
	let allow_unqualified = record.items.len() == 1;
	let mut books = Vec::new();
	let mut items = Vec::new();
	for reference in &record.items {
		let name = match super::playbook_document(access, reference).await {
			Ok((entry, playbook)) => {
				books.push((reference.clone(), playbook));
				entry.name.get("en").cloned().unwrap_or_default()
			}
			Err(Error::Invalid(_) | Error::InvalidDocument(_)) => String::new(),
			Err(error) => return Err(error),
		};
		items.push(PlaybookItem {
			reference: reference.clone(),
			name,
		});
	}
	// A single Task can run on the Thread's own team without a plan entry.
	let direct = if allow_unqualified
		&& plan.entries.is_empty()
		&& let [(reference, book)] = books.as_slice()
		&& let [task] = book.tasks.as_slice()
		&& let Some(team) = super::saved(access, thread).await?.filter(Saved::is_team)
	{
		Some(aidash_domain::playbook::thread_team_departures(
			reference,
			task,
			&team.document,
			&record.reasons,
		))
	} else {
		None
	};
	let started_on_thread = direct.is_some();
	let report = direct.unwrap_or_else(|| {
		let declared = record.reasons.keys().cloned().collect();
		aidash_domain::playbook::departures(&books, plan, &declared, &record.reasons)
	});
	let seat_filled = report
		.seat_filled
		.into_iter()
		.map(|filled| FilledSeat {
			key: filled.key,
			playbook: filled.playbook,
			description: filled.description,
			seat: SeatAssignment {
				kind: filled.kind,
				r#ref: filled.definition,
			},
		})
		.collect();
	let mut tasks = Vec::new();
	for (reference, playbook) in &books {
		for task in &playbook.tasks {
			let qualified = format!("{}.{}", reference.id, task.id);
			if started_on_thread
				|| plan.entries.contains_key(&qualified)
				|| (allow_unqualified && plan.entries.contains_key(&task.id))
				|| record
					.reasons
					.contains_key(&format!("task_removed:{qualified}"))
			{
				continue;
			}
			tasks.push(PendingTask {
				playbook: reference.clone(),
				task: task.id.clone(),
				status: if root_open {
					PendingTaskStatus::NotStarted
				} else {
					PendingTaskStatus::LeftOut
				},
			});
		}
	}
	Ok(Some(PlaybookView {
		r#use: record.r#use,
		items,
		departures: report.departures,
		seat_filled,
		tasks,
	}))
}

pub(super) fn omission_keys(view: PlaybookView) -> Vec<String> {
	if view.r#use != PlaybookUse::Adapted {
		return Vec::new();
	}
	view.tasks
		.into_iter()
		.map(|pending| format!("task_removed:{}.{}", pending.playbook.id, pending.task))
		.collect()
}

pub(crate) async fn playbooks(
	access: &mut Access,
	thread: Uuid,
	root_open: bool,
) -> Result<Option<PlaybookView>> {
	if !matches!(
		super::choice(access, thread).await?,
		super::PlaybookChoice::Chosen(_)
	) {
		return Ok(None);
	}
	let mut state = read(&mut **access.tx, thread).await?;
	if access.thread(thread).await?.attributes["owner"] != access.identity.subject {
		let visible = visible_cards(access, thread, &state.subnodes).await?;
		filter_plan(&mut state.plan, &visible);
	}
	playbooks_view(access, thread, &state.plan, root_open).await
}

fn setup_wait_id(subnode: Uuid) -> Uuid {
	Uuid::new_v5(&subnode, b"task-plan-duty-setup")
}

fn setup_observation(task: &topology::task_plan::PlanEntry) -> Option<&DutyObservation> {
	(task.retired.is_none()
		&& task.stop_reason.is_none()
		&& matches!(task.execution, Execution::Running | Execution::Finished))
	.then_some(task.task.duty_observation.as_ref())
	.flatten()
}

fn setup_waits(state: &State) -> BTreeMap<&str, Uuid> {
	state
		.subnodes
		.iter()
		.filter_map(|(id, subnode)| {
			setup_observation(&state.plan.entries[id])
				.map(|_| (id.as_str(), setup_wait_id(*subnode)))
		})
		.collect()
}

async fn setup_events(
	tx: &mut dyn TransactionExecutor,
	setups: &BTreeMap<&str, Uuid>,
) -> Result<BTreeMap<Uuid, Option<Uuid>>> {
	if setups.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows: Vec<(Uuid, Option<Uuid>)> = native::query_as(
		&Query::select()
			.columns(["id", "event_id"].map(Alias::new))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("id").is_in(setups.values().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "event_id"])
	.fetch_all(tx)
	.await?;
	Ok(rows.into_iter().collect())
}

async fn release_setup_wait(access: &mut Access, subnode: Uuid) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("duty_plan_waits"))
			.value(Alias::new("released_at"), chrono::Utc::now())
			.and_where(Expr::col("id").eq(Expr::value(setup_wait_id(subnode))))
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("event_id").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}

pub(crate) struct DutySetup {
	root: Uuid,
	subnode: Uuid,
	creator: Uuid,
}

impl DutySetup {
	/// Acquire the plan lock before the caller locks the Duty.
	pub(crate) async fn lock(access: &mut Access, duty: Uuid) -> Result<Option<Self>> {
		let tenant = access.identity.tenant.clone();
		let Some(duty) = crate::apps::workspaces::repositories::duties::load(
			&mut **access.tx,
			&tenant,
			duty,
			false,
		)
		.await?
		.filter(|duty| duty.requester == access.identity.subject) else {
			return Ok(None);
		};
		let Some(creator) = duty.created_by_run_id else {
			return Ok(None);
		};
		let Some(origin) = duty.origin_thread_id else {
			return Ok(None);
		};
		let Some(subnode) = teams::parent_thread(access, origin).await? else {
			return Ok(None);
		};
		let Some(root) = teams::parent_thread(access, subnode).await? else {
			return Ok(None);
		};
		let state = read(&mut **access.tx, root).await?;
		let scheduled = state.subnodes.iter().any(|(id, candidate)| {
			*candidate == subnode && setup_observation(&state.plan.entries[id]).is_some()
		});
		if !scheduled || !teams::root_is_open(access, root).await? {
			return Ok(None);
		}
		Ok(Some(Self {
			root,
			subnode,
			creator,
		}))
	}

	pub(crate) async fn register(
		self,
		access: &mut Access,
		duty: Uuid,
		trigger: Uuid,
	) -> Result<()> {
		let state = read(&mut **access.tx, self.root).await?;
		let Some((id, _)) = state
			.subnodes
			.iter()
			.find(|(_, subnode)| **subnode == self.subnode)
		else {
			return Ok(());
		};
		let Some(setup) = setup_observation(&state.plan.entries[id]) else {
			return Ok(());
		};
		let team = read_team(&mut **access.tx, self.subnode).await?;
		if !team
			.runtime
			.members
			.values()
			.any(|member| member.run == Some(self.creator))
		{
			return Ok(());
		}
		let Some(run) = team.runtime.conductor else {
			return Ok(());
		};
		let Some(task) =
			crate::apps::workspaces::repositories::conducted::latest_root(access, self.root)
				.await?
				.filter(|task| {
					task.status == aidash_domain::TaskStatus::Running
						&& task.created_by == access.identity.subject
				})
		else {
			return Ok(());
		};
		let live: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.and_where(Expr::col("thread_id").eq(Expr::value(self.root)))
				.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		if live.is_none() {
			return Ok(());
		}
		let input = Observation {
			duty,
			trigger,
			condition: setup.condition.clone(),
			observation_only: true,
			matches: setup.matches.clone(),
		};
		register_observation(
			access,
			setup_wait_id(self.subnode),
			self.root,
			task.id,
			run,
			input,
		)
		.await
	}
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
	duty: Uuid,
	trigger: Uuid,
	condition: String,
	#[serde(default)]
	observation_only: bool,
	#[serde(default = "aidash_domain::empty_object")]
	matches: Value,
}

pub(super) async fn observe(
	access: &mut Access,
	run: &Run,
	input: Value,
	key: &str,
) -> Result<Value> {
	use crate::apps::workspaces::repositories::{duties, duty_events};

	let input: Observation = serde_json::from_value(input)?;
	if !DutyObservation::valid(&input.condition, &input.matches) {
		return Err(Error::ToolRefused(
			CallRefusal::WaitConditionMissing.refused(),
		));
	}
	let tenant = access.identity.tenant.clone();
	let duty = duties::load(&mut **access.tx, &tenant, input.duty, true)
		.await?
		.filter(|duty| duty.requester == access.identity.subject && duty.halt.is_none())
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
		))?;
	access.require_thread(duty.thread_id, "thread.read").await?;
	if input.observation_only {
		let (_, teams) = read_cached_teams(
			&mut **access.tx,
			run.thread_id,
			&access.node_id,
			&access.journal_cache,
		)
		.await?;
		let creator = duty.created_by_run_id.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let owned = teams.values().any(|team| {
			team.runtime
				.members
				.values()
				.any(|member| member.run == Some(creator))
		});
		if !owned {
			return Err(Error::ToolRefused(
				PlanRefusal::ObservationStopNotOwnDuty.refused(),
			));
		}
	}
	let watcher = input.trigger == duty.id && duty.definition.watcher.is_some();
	if !watcher
		&& !duty_events::triggers(&mut **access.tx, &tenant, duty.id)
			.await?
			.iter()
			.any(|trigger| trigger.id == input.trigger)
	{
		return Err(Error::NotFound("Duty trigger".into()));
	}
	let id = Uuid::new_v5(&run.id, format!("task-plan-observe:{key}").as_bytes());
	register_observation(access, id, run.thread_id, run.task_id, run.id, input).await?;
	let (state, teams) = read_cached_teams(
		&mut **access.tx,
		run.thread_id,
		&access.node_id,
		&access.journal_cache,
	)
	.await?;
	let team_tasks = active_team_tasks(&state, &teams);
	let now = chrono::Utc::now();
	let activity = task_activities(&teams, &state, now)?;
	let mut result = ToolOutcome::Handoff(HandoffOutcome::Team {
		tasks: team_tasks.into_iter().collect(),
		wait_tasks: None,
	})
	.receipt();
	result["wait_id"] = json!(id);
	result["now"] = json!(now);
	result["activity"] = json!(activity);
	Ok(result)
}

async fn register_observation(
	access: &mut Access,
	id: Uuid,
	thread: Uuid,
	task: Uuid,
	run: Uuid,
	input: Observation,
) -> Result<()> {
	use reinhardt::query::OnConflict;
	native::query(
		&Query::insert()
			.into_table(Alias::new("duty_plan_waits"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"root_task_id",
					"run_id",
					"duty_id",
					"trigger_id",
					"requester",
					"matches",
					"condition",
					"observation_only",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(id),
				Expr::value(&access.identity.tenant),
				Expr::value(thread),
				Expr::value(task),
				Expr::value(run),
				Expr::value(input.duty),
				Expr::value(input.trigger),
				Expr::value(access.identity.subject.clone()),
				Expr::value(input.matches),
				Expr::value(input.condition),
				Expr::value(input.observation_only),
			])
			.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}

async fn observations(access: &mut Access, thread: Uuid) -> Result<Vec<Value>> {
	let rows = native::query(
		&Query::select()
			.columns(
				[
					"id",
					"duty_id",
					"trigger_id",
					"condition",
					"event_id",
					"released_at",
				]
				.map(Alias::new),
			)
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("requester").eq(Expr::value(&access.identity.subject)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	rows.into_iter()
		.map(|row| {
			Ok(json!({
				"id": row.try_get::<Uuid>("id")?,
				"duty_id":row.try_get::<Uuid>("duty_id")?,
				"trigger_id":row.try_get::<Uuid>("trigger_id")?,
				"condition":row.try_get::<String>("condition")?,
				"event_id":row.try_get::<Option<Uuid>>("event_id")?,
				"released":row.try_get::<Option<chrono::DateTime<chrono::Utc>>>("released_at")?.is_some(),
			}))
		})
		.collect()
}

pub(crate) async fn release_waits(tx: &mut dyn TransactionExecutor, root: Uuid) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("duty_plan_waits"))
			.value(Alias::new("released_at"), chrono::Utc::now())
			.and_where(Expr::col("root_task_id").eq(Expr::value(root)))
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refusal_masks_silence_on_the_other_participant_dependency() {
		use RowVisibility::*;
		let silent = Unconfirmed("peer".into());
		assert_eq!(silent.and(&Hidden), Hidden);
		assert_eq!(Hidden.and(&silent), Hidden);
		assert_eq!(silent.and(&Visible), silent);
		assert_eq!(Visible.and(&silent), silent);
	}

	/// A plan whose only silent row is the source of a taint is partial as well,
	/// so the Conductor gets the Node as an error and never the plan (GvO-H).
	#[test]
	fn a_silent_taint_source_makes_the_whole_read_unconfirmed() {
		let mut silent_node = None;
		let mut silence = Silence::default();
		note_silence(&mut silent_node, &silence);
		assert_eq!(silent_node, None);
		silence.note(Uuid::from_u128(1), "aidash://peer/source".into());
		note_silence(&mut silent_node, &silence);
		assert_eq!(silent_node.as_deref(), Some("aidash://peer/source"));
		// A Node that was silent before keeps its place.
		let mut earlier = Some("aidash://peer/member".to_owned());
		note_silence(&mut earlier, &silence);
		assert_eq!(earlier.as_deref(), Some("aidash://peer/member"));
	}

	#[test]
	fn a_draft_identifies_the_result_missing_from_a_finished_producer() {
		let mut state: State = serde_json::from_value(json!({
			"plan": {"revision": 1, "entries": {
				"ledger": {"task": {
					"id": "ledger",
					"deliverable": "Signed ledger",
					"completion_criteria": "Every receipt signed"
				}, "execution": "finished"}
			}},
			"cards": {},
			"results": []
		}))
		.unwrap();
		let mut proposal: Proposal = serde_json::from_value(json!({
			"id": Uuid::from_u128(1),
			"author": "alice",
			"reason": "Verify the ledger",
			"status": "draft",
			"change": {"revision": 1, "operations": [{
				"operation": "append",
				"task": {
					"id": "verify",
					"deliverable": "Audit",
					"completion_criteria": "Record any discrepancies",
					"dependencies": [{"producer": "ledger", "result": "signed version", "confirmed_by": "conductor"}]
				}
			}]}
		})).unwrap();
		// The same operations on a later plan are still this proposal, with or
		// without a Conductor Request; any other content is not.
		assert_eq!(proposal.request, None);
		let mut change = proposal.change.clone();
		change.revision = 4;
		assert!(proposal.holds(&change, &BTreeMap::new()).unwrap());
		change.operations.clear();
		assert!(!proposal.holds(&change, &BTreeMap::new()).unwrap());
		let waits = proposal_waits(&state, &Confirmations::new(&state.results), &proposal);
		assert_eq!(waits.len(), 1);
		assert_eq!(waits[0].consumer, "verify");
		assert_eq!(waits[0].dependency.result, "signed version");
		assert_eq!(waits[0].status, ResultWait::ProducerEnded);

		let version = Uuid::from_u128(2);
		state.results.push(Confirmed {
			task: "ledger".into(),
			name: "signed version".into(),
			version,
			thread: Uuid::from_u128(3),
			by: Confirmation::Conductor,
		});
		assert_eq!(
			proposal_waits(&state, &Confirmations::new(&state.results), &proposal)[0].status,
			ResultWait::ChooseVersion
		);
		let Operation::Append { task } = &mut proposal.change.operations[0] else {
			panic!("Expected appended Task");
		};
		let later = Uuid::from_u128(1);
		state.results.push(Confirmed {
			task: "ledger".into(),
			name: "signed version".into(),
			version: later,
			thread: Uuid::from_u128(4),
			by: Confirmation::Conductor,
		});
		let confirmed = Confirmations::new(&state.results);
		let dependency = &mut task.dependencies[0];
		assert_eq!(confirmed.find(dependency).unwrap().version, version);
		dependency.version = Some(later);
		assert_eq!(
			confirmed.find(dependency).unwrap().thread,
			Uuid::from_u128(4)
		);
		dependency.confirmed_by = Confirmation::ExitPoint("writer".into());
		assert!(confirmed.find(dependency).is_none());
		dependency.confirmed_by = Confirmation::Conductor;
		assert!(proposal_waits(&state, &confirmed, &proposal).is_empty());
	}

	fn entry(execution: &str, dependencies: Value) -> Value {
		json!({"task": {
			"id": "t",
			"deliverable": "d",
			"completion_criteria": "c",
			"dependencies": dependencies
		}, "execution": execution})
	}

	#[test]
	fn plan_activity_only_exposes_tasks_in_the_readers_projection() {
		let mut plan: ActivePlan = serde_json::from_value(json!({
			"revision": 1,
			"entries": {
				"private": entry("running", json!([])),
				"shared": entry("finished", json!([]))
			}
		}))
		.unwrap();
		let activity: Vec<PlanTaskActivity> = serde_json::from_value(json!([
			{"task": "private", "execution": "running", "started_seconds_ago": 90,
				"queue": {"done": 2, "running": 1, "left": 3}},
			{"task": "shared", "execution": "finished", "last_change_seconds_ago": 12}
		]))
		.unwrap();
		filter_plan(&mut plan, &BTreeSet::from(["shared".into()]));
		let mut snapshot = TaskPlanSnapshot {
			playbooks: None,
			unconfirmed: false,
			settlement_rollup: None,
			deliverables: None,
			fields: BTreeMap::from([("plan".into(), json!(plan))]),
		};
		snapshot.set_activity(activity);

		let response = json!(snapshot);
		let activity = response["activity"].as_array().unwrap();
		assert_eq!(activity.len(), 1);
		assert_eq!(activity[0]["task"], "shared");
		assert_eq!(activity[0]["last_change_seconds_ago"], 12);
		// An earlier revision gives no counts rather than zeros.
		assert!(response.get("settlement_rollup").is_none());
		assert!(response.get("deliverables").is_none());
	}

	#[test]
	fn only_ready_tasks_with_finished_dependencies_are_not_started() {
		let state: State = serde_json::from_value(json!({
			"plan": {"revision": 1, "entries": {
				"done": entry("finished", json!([])),
				"busy": entry("running", json!([])),
				"after_done": entry("ready", json!([{"producer":"done","result":"r","confirmed_by":"conductor"}])),
				"after_busy": entry("ready", json!([{"producer":"busy","result":"r","confirmed_by":"conductor"}])),
				"free": entry("ready", json!([])),
				"retired": {"task": {"id":"r","deliverable":"d","completion_criteria":"c"},
					"execution": "ready", "retired": "replaced"}
			}},
			"cards": {},
			"results": []
		}))
		.unwrap();
		// A Task behind a running dependency needs no entry: the running
		// dependency's Tasks are already waited on.
		assert_eq!(not_started(&state), ["after_done", "free"]);
	}

	#[test]
	fn a_plan_stored_without_times_still_decodes() {
		let state: State = serde_json::from_value(json!({
			"plan": {"revision": 1, "entries": {"a": entry("running", json!([]))}},
			"cards": {},
			"results": []
		}))
		.unwrap();
		let entry = &state.plan.entries["a"];
		assert!(entry.started_at.is_none() && entry.last_change_at.is_none());
		assert_eq!(seconds_ago(chrono::Utc::now(), entry.started_at), None);
		let at = chrono::Utc::now() - chrono::Duration::seconds(90);
		assert_eq!(seconds_ago(chrono::Utc::now(), Some(at)), Some(90));
	}

	#[tokio::test]
	async fn whole_read_timeout_fails_with_gateway_timeout_distinct_from_empty_plan() {
		let outcome: Result<()> = run_with_read_timeout(
			std::time::Duration::from_millis(10),
			"Task Plan read timed out",
			async {
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
				Ok(())
			},
		)
		.await;
		let err = outcome.expect_err("timed out read must fail");
		assert!(matches!(err, Error::ReadTimeout(_)), "{err:?}");
		let app_err = aidash_application::Error::from(err);
		assert!(
			matches!(app_err, aidash_application::Error::Unavailable(_)),
			"Conductor tool failure must be distinct from empty plan and ToolRetry: {app_err:?}"
		);
		let http_resp = Error::ReadTimeout("Topology read timed out".into()).http_response();
		assert_eq!(http_resp.status, http::StatusCode::GATEWAY_TIMEOUT);
	}

	#[test]
	fn proposal_preserves_optional_task_migrations_and_reports_retired_open_waits() {
		let state: State = serde_json::from_value(json!({
			"plan": {"revision": 2, "entries": {
				"old": {"task": {
					"id": "old",
					"deliverable": "Draft",
					"completion_criteria": "Complete"
				}, "execution": "stopped", "retired": "Split across tasks"}
			}},
			"cards": {},
			"results": []
		}))
		.unwrap();
		let proposal: Proposal = serde_json::from_value(json!({
			"id": Uuid::from_u128(9),
			"author": "alice",
			"reason": "Rebalance work",
			"status": "reviewing",
			"change": {"revision": 2, "operations": [{
				"operation": "append",
				"task": {
					"id": "follow",
					"deliverable": "Review",
					"completion_criteria": "Approved",
					"dependencies": [{"producer": "old", "result": "draft", "confirmed_by": "conductor"}]
				}
			}]},
			"migrations": {
				"active": {
					"id": "mig-proposal",
					"reason": "Move piece",
					"evidence": "Queue wait",
					"mappings": [{
						"sources": ["piece-1-0"],
						"destinations": [{"holder": "b", "instruction": "Continue"}]
					}]
				}
			}
		}))
		.unwrap();
		assert!(proposal.migrations.contains_key("active"));
		let confirmed = Confirmations::new(&state.results);
		let waits = proposal_waits(&state, &confirmed, &proposal);
		assert_eq!(waits.len(), 1);
		assert_eq!(waits[0].status, ResultWait::ProducerEnded);
	}
}
