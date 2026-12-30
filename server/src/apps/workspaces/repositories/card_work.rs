//! The work of one Card as one viewer may see it: which Tasks they can read, and
//! what among those waits for a person. The Kanban places a Card with it and a
//! report counts it, so both answer the same question once (#1868).

use crate::{
	Result,
	authorization::access::{Access, RowVisibility},
	database::native,
};
use aidash_domain::{HumanRequest, RunMetadata, Task};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Rows left out because a Node did not answer, each with the first Node it
/// waited for (ADR 0133). A row that several reads meet counts once.
#[derive(Clone, Debug, Default)]
pub(crate) struct Silence(BTreeMap<Uuid, String>);

impl Silence {
	pub(crate) fn note(&mut self, row: Uuid, node: String) {
		self.0.entry(row).or_insert(node);
	}

	pub(crate) fn merge(&mut self, other: &Self) {
		for (row, node) in &other.0 {
			self.note(*row, node.clone());
		}
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// How many rows each Node left out.
	pub(crate) fn by_node(&self) -> BTreeMap<String, u64> {
		let mut nodes = BTreeMap::new();
		for node in self.0.values() {
			*nodes.entry(node.clone()).or_default() += 1;
		}
		nodes
	}

	fn shows(&mut self, row: Uuid, verdict: RowVisibility) -> bool {
		match verdict {
			RowVisibility::Visible => true,
			RowVisibility::Hidden => false,
			RowVisibility::Unconfirmed(node) => {
				self.note(row, node);
				false
			}
		}
	}

	pub(crate) async fn thread(&mut self, access: &mut Access, thread: Uuid) -> Result<bool> {
		access.begin_row();
		let outcome = access.allowed(thread, "thread.read").await;
		Ok(self.shows(thread, access.classify_row(outcome).await?))
	}

	/// [`Self::task`] for a Task known only by its ID. A missing one is hidden.
	pub(crate) async fn task_id(&mut self, access: &mut Access, task: Uuid) -> Result<bool> {
		access.begin_row();
		let outcome = match access.task_read(task).await {
			Ok(task) => access.allowed(task.thread_id, "thread.read").await,
			Err(error) => Err(error),
		};
		Ok(self.shows(task, access.classify_row(outcome).await?))
	}

	/// Whether the viewer can read `task` and the Thread it is in. `task.read` alone
	/// never asks for the Thread, so a policy that hides only the Thread would let
	/// its work through (ADR 0173).
	pub(crate) async fn task(&mut self, access: &mut Access, task: &Task) -> Result<bool> {
		access.begin_row();
		let outcome = match access.allowed(task.thread_id, "thread.read").await {
			Ok(true) => access.task_visible(task).await,
			refused => refused,
		};
		Ok(self.shows(task.id, access.classify_row(outcome).await?))
	}

	pub(crate) async fn run(&mut self, access: &mut Access, run: &RunMetadata) -> Result<bool> {
		access.begin_row();
		let outcome = access.run_visible(run).await;
		Ok(self.shows(run.id, access.classify_row(outcome).await?))
	}

	async fn human(&mut self, access: &mut Access, request: &HumanRequest) -> Result<bool> {
		access.begin_row();
		let outcome = access.human_visible(request).await;
		Ok(self.shows(request.id, access.classify_row(outcome).await?))
	}
}

/// What a read of a Card rested on. An App Run keeps it as its read
/// dependencies, so losing any of it later closes what the Run made of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sources {
	/// A Thread, the kind of record read in it and the record.
	pub(crate) records: BTreeSet<(Uuid, &'static str, Uuid)>,
	/// Threads whose team was read.
	pub(crate) threads: BTreeSet<Uuid>,
	/// Human requests with the Thread each is in.
	pub(crate) requests: BTreeSet<(Uuid, Uuid)>,
	/// It holds a fact the caller was shown only because the Card is theirs.
	/// Nobody else may be shown what is made of it.
	pub(crate) owned: bool,
}

impl Sources {
	pub(crate) fn task(&mut self, task: &Task) {
		self.records.insert((task.thread_id, "task", task.id));
	}

	pub(crate) fn run(&mut self, run: &RunMetadata) {
		self.records.insert((run.thread_id, "run", run.id));
	}

	pub(crate) fn merge(&mut self, other: &Self) {
		self.records.extend(&other.records);
		self.threads.extend(&other.threads);
		self.requests.extend(&other.requests);
		self.owned |= other.owned;
	}
}

/// The Tasks of a Card this viewer can read, its Root among them.
pub(crate) struct CardWork {
	pub(crate) tasks: BTreeMap<Uuid, Task>,
	/// The Threads checked for it and whether this viewer can read each.
	pub(crate) threads: BTreeMap<Uuid, bool>,
	pub(crate) silence: Silence,
}

impl CardWork {
	/// `root` is the Card's Root Task and `thread` its Thread. The caller has already
	/// checked both.
	/// `team` is the Subnode of a team the Card runs without a Task Plan.
	pub(crate) async fn read(
		access: &mut Access,
		thread: Uuid,
		root: &Task,
		team: Option<Uuid>,
	) -> Result<Self> {
		let direct = Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("id").eq(Expr::value(team)))
			.to_owned();
		let rows: Vec<Task> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("tasks"))
				.and_where(
					Expr::col("thread_id")
						.in_subquery(super::kanban::progress_threads(Expr::value(thread)))
						.or(Expr::col("thread_id").in_subquery(direct)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		// A Thread can hold several Roots. Only the tree of this one is the Card's
		// current work; the nested Threads belong to it whole.
		let mut children = BTreeMap::<Option<Uuid>, Vec<Task>>::new();
		let mut queue = vec![root.clone()];
		let mut work = Self {
			tasks: BTreeMap::new(),
			threads: BTreeMap::from([(thread, true)]),
			silence: Silence::default(),
		};
		for task in rows {
			if task.thread_id == thread {
				children.entry(task.parent_id).or_default().push(task);
				continue;
			}
			// Reading the Card says nothing about the Thread of a team. A Task its
			// policy still lets through would otherwise count for a hidden one.
			let shown = match work.threads.get(&task.thread_id) {
				Some(shown) => *shown,
				None => {
					let shown = work.silence.thread(access, task.thread_id).await?;
					work.threads.insert(task.thread_id, shown);
					shown
				}
			};
			if shown {
				queue.push(task);
			}
		}
		let mut seen = BTreeSet::new();
		let mut unconfirmed = BTreeMap::new();
		while let Some(task) = queue.pop() {
			if !seen.insert(task.id) {
				continue;
			}
			queue.extend(children.remove(&Some(task.id)).unwrap_or_default());
			if task.id != root.id {
				access.begin_row();
				let outcome = access.task_visible(&task).await;
				match access.classify_row(outcome).await? {
					RowVisibility::Visible => {}
					RowVisibility::Hidden => continue,
					RowVisibility::Unconfirmed(node) => {
						unconfirmed.insert(task.id, node);
						continue;
					}
				}
			}
			work.tasks.insert(task.id, task);
		}
		// A viewer who may not see the Run learns nothing of the Task it works on,
		// so not that a Node is silent about it either (ADR 0116).
		let ids: Vec<Uuid> = unconfirmed.keys().copied().collect();
		for run in latest_runs(access, &ids).await? {
			access.begin_row();
			let outcome = access.run_visible(&run).await;
			if access.classify_row(outcome).await? == RowVisibility::Hidden {
				unconfirmed.remove(&run.task_id);
			}
		}
		for (task, node) in unconfirmed {
			work.silence.note(task, node);
		}
		Ok(work)
	}
}

/// The latest Run of each of `tasks`.
pub(super) async fn latest_runs(access: &mut Access, tasks: &[Uuid]) -> Result<Vec<RunMetadata>> {
	if tasks.is_empty() {
		return Ok(Vec::new());
	}
	crate::database::query_as(
		&Query::select()
			.distinct_on([Alias::new("task_id")])
			.columns(
				crate::database::RUN_METADATA_COLUMNS
					.iter()
					.copied()
					.map(Alias::new),
			)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
			.order_by(Alias::new("task_id"), Order::Asc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await
}

struct PendingRequest {
	pending_human_request_id: Uuid,
	task_id: Uuid,
}
crate::native_record!(PendingRequest {
	pending_human_request_id,
	task_id
});

/// What waits for a person in the readable work of a Card.
#[derive(Default)]
pub(crate) struct Waits {
	pub(crate) questions: u64,
	pub(crate) approvals: u64,
	/// Whether this viewer can answer one of them.
	pub(crate) actionable: bool,
	pub(crate) reason: Option<aidash_domain::threads::kanban::YourTurnReason>,
	/// The Tasks that wait, whoever can answer.
	pub(crate) tasks: BTreeSet<Uuid>,
	pub(crate) silence: Silence,
	pub(crate) sources: Sources,
}

impl Waits {
	pub(crate) async fn read(access: &mut Access, root: &Task, work: &CardWork) -> Result<Self> {
		let ids = || work.tasks.keys().copied().map(Expr::value);
		let mut waits = Self::default();
		let waiting: Vec<aidash_domain::RawRun> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").is_in(ids()))
				.and_where(super::kanban::approval_wait())
				.and_where(Expr::col("pending_human_request_id").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for run in waiting {
			if !waits.silence.run(access, &run.metadata).await? {
				continue;
			}
			waits.sources.run(&run.metadata);
			waits.approvals += 1;
			waits.tasks.insert(run.metadata.task_id);
			if may_approve(access, run).await? {
				waits.actionable = true;
				waits.reason = Some(aidash_domain::threads::kanban::YourTurnReason::Approval);
			}
		}

		let requests: Vec<HumanRequest> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("human_requests"))
				.and_where(
					Expr::col("id")
						.in_subquery(
							Query::select()
								.column(Alias::new("pending_human_request_id"))
								.from(Alias::new("task_executions"))
								.and_where(Expr::col("task_id").is_in(ids()))
								.to_owned(),
						)
						.or(Expr::col("thread_id").eq(Expr::value(root.thread_id)).and(
							Expr::col("participant_recipient").eq(access.identity.subject.as_str()),
						)),
				)
				.and_where(
					Expr::col("participant_recipient")
						.is_null()
						.or(Expr::col("participant_recipient").eq(access.identity.subject.as_str())),
				)
				.and_where(Expr::col("response").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		if requests.is_empty() {
			return Ok(waits);
		}
		let mut asking = BTreeMap::<Uuid, Vec<Uuid>>::new();
		let links: Vec<PendingRequest> = native::query_as(
			&Query::select()
				.columns(["pending_human_request_id", "task_id"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").is_in(ids()))
				.and_where(
					Expr::col("pending_human_request_id")
						.is_in(requests.iter().map(|request| Expr::value(request.id))),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for link in links {
			asking
				.entry(link.pending_human_request_id)
				.or_default()
				.push(link.task_id);
		}
		for request in requests {
			if !waits.silence.human(access, &request).await? {
				continue;
			}
			waits
				.sources
				.requests
				.insert((request.thread_id, request.id));
			let resource = access.human_resource(&request).await?;
			if access.decide(&resource, "human.answer").await? {
				use aidash_domain::threads::kanban::YourTurnReason;
				waits.actionable = true;
				if request.kind == "APPROVAL_REQUIRED" || request.kind == "CONFIRMATION" {
					waits.reason.get_or_insert(YourTurnReason::Approval);
				} else {
					waits.reason = Some(YourTurnReason::HumanRequest);
				}
			}
			if request.kind == "APPROVAL_REQUIRED" || request.kind == "CONFIRMATION" {
				waits.approvals += 1;
			} else {
				waits.questions += 1;
			}
			// A question to a Participant that no Run waits for holds the Card itself.
			waits
				.tasks
				.extend(asking.remove(&request.id).unwrap_or_else(|| vec![root.id]));
		}
		Ok(waits)
	}
}

/// Whether the viewer can decide the capability approval `run` waits for.
async fn may_approve(access: &mut Access, run: aidash_domain::RawRun) -> Result<bool> {
	use aidash_domain::{RunState, WaitingState, run_state::ApprovalRef};
	let Ok((RunState::Waiting(wait), _)) =
		aidash_domain::run_state::decode(run.metadata.phase, run.pending)
	else {
		return Ok(false);
	};
	let WaitingState::Approval {
		approval: ApprovalRef::Capability { approval_id },
		..
	} = *wait
	else {
		return Ok(false);
	};
	let record: Option<crate::apps::execution::capabilities::services::records::Record> =
		native::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from("core_records")
				.and_where(Expr::col("id").eq(Expr::value(approval_id)))
				.and_where(Expr::col("state").eq("pending"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
	let Some(record) = record else {
		return Ok(false);
	};
	let saved = access.context.clone();
	let reader =
		crate::apps::execution::capabilities::services::approvals::reader(access, &record).await;
	access.context = saved;
	Ok(reader?.approver)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A row a silent Node hides is left out and named, never read as absent
	/// (ADR 0133).
	#[test]
	fn a_silent_row_is_counted_under_its_node_and_not_shown() {
		let mut silence = Silence::default();
		let [first, second, third] = [1, 2, 3].map(Uuid::from_u128);
		assert!(silence.shows(first, RowVisibility::Visible));
		assert!(!silence.shows(first, RowVisibility::Hidden));
		assert!(silence.is_empty(), "a refusal is not silence");
		for row in [first, second, second] {
			assert!(!silence.shows(row, RowVisibility::Unconfirmed("peer".into())));
		}
		assert_eq!(
			silence.by_node(),
			BTreeMap::from([("peer".to_owned(), 2)]),
			"two rows behind one Node are two, and one row read twice is one"
		);
		let mut all = Silence::default();
		all.note(second, "other".into());
		all.note(third, "peer".into());
		all.merge(&silence);
		assert_eq!(
			all.by_node(),
			BTreeMap::from([("other".to_owned(), 1), ("peer".to_owned(), 2)])
		);
	}
}
