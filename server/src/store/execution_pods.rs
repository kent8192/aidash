//! Server-side persistence of Run Execution Pods (`execution_pods`, ADR 0295).
//!
//! Every transition locks the Run row first (rank 420), updates `harness.activities` if an
//! `execution_pod` activity is emitted (rank 420), writes `execution_pods` (rank 425), inserts
//! `run_activities` (rank 640), and assigns `stream_seq` (rank 1000).

use super::*;
use crate::database::{native::Row, scope::SystemScan};
use aidash_domain::{
	AgentEngine, Attach, ExecutionGeneration, HarnessKind, PodLeave, PodReason, RunActivity,
	RunActivityKind, RunAuthority, RunPod, RunPodState, RuntimeKind,
	run_activity::{ActivityUsage, NewActivity},
};
use chrono::Duration;
use reinhardt::query::{ExprTrait, Order};
use serde_json::{Map, Value, json};
use std::num::NonZeroU64;
use uuid::Uuid;

macro_rules! retry_pod_tx {
	($what:expr, $store:expr, $outside:expr, $ws:expr, |$tx:ident| $body:expr) => {{
		let mut waits = crate::database::retry::Waits::begin($what);
		loop {
			match $store.workspace_tx($outside, $ws, async |$tx| $body).await {
				Ok(value) => break Ok(value),
				Err(error)
					if ["55P03", "40001", "40P01"]
						.iter()
						.any(|code| error.has_database_code(code)) =>
				{
					waits.refused(&error).await;
				}
				Err(error) => break Err(error),
			}
		}
	}};
}

/// Mode controlling [`Store::claim_pod_release`] eligibility checks (H2-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseClaim {
	/// Standard due-pod sweep: re-evaluate [`RunPod::is_due`] under the Run lock.
	Due,
	/// Resource-pressure eviction: claim only an `Idle` Pod and mark it
	/// `Releasing(ResourcePressure)`.
	ResourcePressure,
}

/// Verified checkpoint record that was actually restored into the Worker mirror and
/// uploaded to a replacement Pod during a mid-lease recovery (ADR 0295 R3-H1).
#[derive(Clone, Debug)]
pub(crate) struct RestoredSeedSource {
	/// The exact checkpoint restored into `/work`, or `None` if all checkpoints failed verification.
	pub record: Option<aidash_domain::CheckpointRecord>,
	/// Whether a newer checkpoint failed verification and an older one (or empty) was used.
	pub fallback_used: bool,
}

/// One Execution Pod row whose release is due now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuePod {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub pod_generation: NonZeroU64,
	pub execution_generation: ExecutionGeneration,
	pub state: RunPodState,
	pub reason: PodReason,
}

fn pod_from_row(row: &ExecutionPods) -> Result<RunPod> {
	let pod_generation = u64::try_from(row.pod_generation)
		.ok()
		.and_then(NonZeroU64::new)
		.ok_or_else(|| Error::Invalid("invalid execution_pods.pod_generation".into()))?;
	let bound_execution_generation = row
		.bound_execution_generation
		.map(TryInto::try_into)
		.transpose()?;
	let retire_through = match row.retire_through {
		Some(value) => Some(
			u64::try_from(value)
				.ok()
				.and_then(NonZeroU64::new)
				.ok_or_else(|| Error::Invalid("invalid execution_pods.retire_through".into()))?,
		),
		None => None,
	};
	let replacements = u32::try_from(row.replacements)
		.map_err(|_| Error::Invalid("invalid execution_pods.replacements".into()))?;
	Ok(RunPod {
		workspace_id: row.workspace_id.into(),
		task_id: row.task_id.into(),
		run_id: row.run_id.into(),
		pod_generation,
		execution_generation: row.execution_generation.try_into()?,
		bound_execution_generation,
		retire_through,
		state: row.state.parse()?,
		pod_uid: row.pod_uid.clone(),
		node: row.node.clone(),
		image: row.image.clone(),
		runtime: row.runtime.parse()?,
		idle_since: row.idle_since,
		release_at: row.release_at,
		replacements,
		reason: row.reason.parse()?,
		replaced_reason: row.replaced_reason.as_deref().map(str::parse).transpose()?,
		updated_at: row.updated_at,
	})
}

pub(crate) fn row_from_pod(pod: &RunPod) -> Result<ExecutionPods> {
	let pod_generation = i64::try_from(pod.pod_generation.get())
		.map_err(|_| Error::Invalid("pod_generation exceeds bigint".into()))?;
	let retire_through = pod
		.retire_through
		.map(|value| {
			i64::try_from(value.get())
				.map_err(|_| Error::Invalid("retire_through exceeds bigint".into()))
		})
		.transpose()?;
	let replacements = i32::try_from(pod.replacements)
		.map_err(|_| Error::Invalid("replacements exceeds integer".into()))?;
	Ok(ExecutionPods {
		run_id: pod.run_id.get(),
		workspace_id: pod.workspace_id.get(),
		task_id: pod.task_id.get(),
		pod_generation,
		execution_generation: pod.execution_generation.get(),
		bound_execution_generation: pod.bound_execution_generation.map(ExecutionGeneration::get),
		retire_through,
		state: pod.state.to_string(),
		pod_uid: pod.pod_uid.clone(),
		node: pod.node.clone(),
		image: pod.image.clone(),
		runtime: pod.runtime.to_string(),
		idle_since: pod.idle_since.map(crate::database::postgres_timestamp),
		release_at: pod.release_at.map(crate::database::postgres_timestamp),
		replacements,
		reason: pod.reason.to_string(),
		replaced_reason: pod.replaced_reason.map(|reason| reason.to_string()),
		updated_at: crate::database::postgres_timestamp(pod.updated_at),
	})
}

/// Lock only `TaskRuns (Update)` for transactions that update non-FK columns on
/// `task_runs` without inserting into `execution_pods` or `run_activities`, so they never
/// block on concurrent Tenant/Workspace locks (`a_sync_waits_for_no_lock_of_somebody_else`).
async fn load_locked_run_only(
	tx: &mut Tx,
	ws: WorkspaceId,
	task_id: TaskId,
	run_id: RunId,
) -> Result<aidash_domain::TaskRun> {
	if lock_rows::<lock_order::TaskRuns, lock_order::Update>(tx, SortedIds::new([run_id.get()]))
		.await?
		.is_empty()
	{
		return Err(Error::NotFound("Run".into()));
	}
	let row = TaskRuns::objects()
		.defer(&["context_state"])
		.filter(TaskRuns::field_workspace_id().eq(ws.get()))
		.filter(TaskRuns::field_task_id().eq(task_id.get()))
		.filter(TaskRuns::field_id().eq(run_id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Run".into()))?;
	tasks_db::run_from_row(&row)
}

async fn load_locked_run(
	tx: &mut Tx,
	ws: WorkspaceId,
	task_id: TaskId,
	run_id: RunId,
) -> Result<aidash_domain::TaskRun> {
	// Lock parents in KeyShare strictly before TaskRuns (Update) so FK checks on
	// execution_pods and run_activities never invert the global lock order (210 -> 400 -> 420).
	if lock_rows::<lock_order::Workspaces, lock_order::KeyShare>(tx, SortedIds::new([ws.get()]))
		.await?
		.is_empty()
	{
		return Err(Error::NotFound("Workspace".into()));
	}
	if lock_rows::<lock_order::Tasks, lock_order::KeyShare>(tx, SortedIds::new([task_id.get()]))
		.await?
		.is_empty()
	{
		return Err(Error::NotFound("Task".into()));
	}
	if lock_rows::<lock_order::TaskRuns, lock_order::Update>(tx, SortedIds::new([run_id.get()]))
		.await?
		.is_empty()
	{
		return Err(Error::NotFound("Run".into()));
	}
	let row = TaskRuns::objects()
		.defer(&["context_state"])
		.filter(TaskRuns::field_workspace_id().eq(ws.get()))
		.filter(TaskRuns::field_task_id().eq(task_id.get()))
		.filter(TaskRuns::field_id().eq(run_id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Run".into()))?;
	tasks_db::run_from_row(&row)
}

async fn load_pod(tx: &mut Tx, ws: WorkspaceId, run_id: RunId) -> Result<Option<RunPod>> {
	ExecutionPods::objects()
		.filter(ExecutionPods::field_workspace_id().eq(ws.get()))
		.filter(ExecutionPods::field_run_id().eq(run_id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.map(|row| pod_from_row(&row))
		.transpose()
}

/// Read only `context_state->'scratch_settling'` for `run_id` without loading conversation history.
async fn load_scratch_settling(
	tx: &mut Tx,
	ws: WorkspaceId,
	run_id: RunId,
) -> Result<Option<aidash_domain::ScratchSettling>> {
	// orm-query-exception: read one small JSON scalar without loading megabytes of context_state.
	let (sql, args) = Query::select()
		.expr_as(
			Expr::cust("context_state -> 'scratch_settling'"),
			Alias::new("settling"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id.get())))
		.build(PostgresQueryBuilder);
	let raw = TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?;
	let value = Row::from_backend(raw).try_get::<Option<Value>>("settling")?;
	Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

/// Reserve the next `run_activities.sequence` on `task_runs` while still at rank 420.
async fn reserve_activity_sequence(
	tx: &mut Tx,
	ws: WorkspaceId,
	run_id: RunId,
) -> Result<(u64, HarnessKind)> {
	// orm-query-exception: read two JSON scalars without loading megabytes of conversation history.
	let (sql, args) = Query::select()
		.expr_as(
			Expr::cust("COALESCE((context_state #>> '{harness,activities}')::bigint, 0)"),
			Alias::new("kept_seq"),
		)
		.expr_as(
			Expr::cust("context_state #> '{harness,engine}'"),
			Alias::new("engine"),
		)
		.from(Alias::new("task_runs"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id.get())))
		.build(PostgresQueryBuilder);
	let meta =
		Row::from_backend(TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?);
	let kept_seq = u64::try_from(meta.try_get::<i64>("kept_seq")?).unwrap_or(0);
	let harness_kind = meta
		.try_get::<Option<Value>>("engine")?
		.and_then(|value| serde_json::from_value::<AgentEngine>(value).ok())
		.map_or(HarnessKind::InternalModel, |engine| engine.harness_kind());

	// orm-query-exception: aggregate sequence next-value under the TaskRuns row lock.
	let (sql, args) = Query::select()
		.expr_as(
			Expr::cust("COALESCE(MAX(sequence) + 1, 0)"),
			Alias::new("next_seq"),
		)
		.from(Alias::new("run_activities"))
		.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
		.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run_id.get())))
		.build(PostgresQueryBuilder);
	let db_row =
		Row::from_backend(TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?);
	let db_seq = u64::try_from(db_row.try_get::<i64>("next_seq")?).unwrap_or(0);
	let seq = kept_seq.max(db_seq);
	let next =
		i64::try_from(seq + 1).map_err(|_| Error::Invalid("activity sequence overflow".into()))?;

	// orm-query-exception: update only harness.activities counter without loading conversation bytes.
	lock_order::execute_update_for(
		tx,
		lock_order::LockResource::TaskRuns,
		vec![lock_order::LockKey::Uuid(run_id.get())],
		true,
		|update| {
			update
				.value_expr(
					Alias::new("context_state"),
					Expr::cust_with_values(
						"jsonb_set(jsonb_set(COALESCE(context_state, '{}'::jsonb), '{harness}', \
						 COALESCE(context_state->'harness', '{}'::jsonb), true), \
						 '{harness,activities}', to_jsonb(?::bigint), true)",
						[Expr::value(next)],
					),
				)
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run_id.get())));
		},
	)
	.await?;
	Ok((seq, harness_kind))
}

fn pod_activity(pod: &RunPod, event: &'static str, now: DateTime<Utc>) -> NewActivity {
	let mut payload = Map::new();
	payload.insert("event".into(), json!(event));
	payload.insert("reason".into(), json!(pod.reason.as_str()));
	payload.insert("pod_generation".into(), json!(pod.pod_generation.get()));
	payload.insert(
		"execution_generation".into(),
		json!(pod.execution_generation.get()),
	);
	payload.insert("image".into(), json!(pod.image));
	payload.insert("runtime".into(), json!(pod.runtime.as_str()));
	payload.insert("replacements".into(), json!(pod.replacements));
	NewActivity {
		kind: RunActivityKind::ExecutionPod,
		label: format!("Execution Pod {event} ({})", pod.reason),
		status: Some(event.to_owned()),
		started_at: now,
		finished_at: Some(now),
		usage: ActivityUsage::default(),
		payload,
	}
}

async fn write_pod_activity(
	tx: &mut Tx,
	run: &aidash_domain::TaskRun,
	pod: &RunPod,
	event: &'static str,
	seq: u64,
	harness_kind: HarnessKind,
	now: DateTime<Utc>,
) -> Result<()> {
	let activity = RunActivity::record(
		Uuid::now_v7().into(),
		run,
		harness_kind,
		seq,
		pod_activity(pod, event, now),
	)?;
	let row = RunActivities {
		stream_seq: 0,
		id: activity.id.get(),
		workspace_id: activity.workspace_id.get(),
		task_id: activity.task_id.get(),
		run_id: activity.run_id.get(),
		sequence: i64::try_from(activity.sequence)
			.map_err(|_| Error::Invalid("activity sequence exceeds bigint".into()))?,
		harness_kind: activity.harness_kind.to_string(),
		activity_kind: activity.activity_kind.to_string(),
		label: activity.label,
		status: activity.status,
		started_at: crate::database::postgres_timestamp(activity.started_at),
		finished_at: activity
			.finished_at
			.map(crate::database::postgres_timestamp),
		input_tokens: None,
		output_tokens: None,
		cost_nanocredits: None,
		source_bytes_read: 0,
		payload: serde_json::to_value(&activity.payload)?,
	};
	let id = row.id;
	row.add(tx).await?;
	tasks_db::stream::number_activity(tx, pod.workspace_id.get(), id).await
}

fn gone_event(why: PodReason) -> &'static str {
	match why {
		PodReason::TerminationUnconfirmed | PodReason::ImageRevoked => "discarded",
		PodReason::PodLost | PodReason::OutOfMemory | PodReason::Evicted => "lost",
		_ => "released",
	}
}

pub(crate) struct PreparedPodLeaves {
	pub(crate) wake_pods: bool,
	/// Diverged Execution Pods transitioned to `Releasing` atomically with a merged-dirty
	/// checkpoint commit so in-memory Pod tracking can be cleared after commit (R5-H1).
	pub(crate) released_merged_runs: Vec<(RunId, ExecutionGeneration, NonZeroU64)>,
}

/// Prepare atomic post-lease `execution_pods` transitions recorded in `TaskState::pod_leaves`
/// (and release any Pod diverged by a merged-dirty checkpoint, ADR 0295 R5-H1) inside
/// `Store::write` BEFORE `tasks_db::save` so the Run update (rank 420), ExecutionPod update
/// (rank 425), `suspended` RunActivity (rank 640), and `stream_seq` numbering (rank 1000) all
/// commit in one transaction (H6).
pub(crate) async fn prepare_pod_leaves(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	metadata: &mut tasks_db::Metadata,
	now: DateTime<Utc>,
) -> Result<PreparedPodLeaves> {
	let mut pending: std::collections::BTreeMap<
		(aidash_domain::TaskId, RunId),
		(RunAuthority, PodLeave, Option<NonZeroU64>),
	> = std::collections::BTreeMap::new();
	for (&task_id, task) in &state.tasks {
		for (&run_id, &(exec_gen, leave)) in &task.pod_leaves {
			let Some(run) = task.runs.get(&run_id) else {
				continue;
			};
			if run.phase.has_ended() || run.execution_generation != exec_gen {
				continue;
			}
			pending.insert((task_id, run_id), (run.authority(), leave, None));
		}
		for (&run_id, run) in &task.runs {
			if run.phase.has_ended() {
				continue;
			}
			let Some((pod_gen, rec_id)) =
				crate::worker::scratch::peek_merged_dirty_pod(run_id, run.execution_generation)
			else {
				continue;
			};
			// R6-M1: Match ONLY the newly committed record UUID (never SHA-256) so an earlier
			// checkpoint with identical digest cannot trigger premature Pod release during an
			// unrelated write (such as `record_disk_usage`).
			let committed_matches = task
				.scratch_ledger(run_id)
				.ok()
				.and_then(|ledger| ledger.newest().cloned())
				.is_some_and(|newest| newest.id == rec_id);
			if !committed_matches {
				continue;
			}
			// R5-H1: A checkpoint that merged unflushed local edits makes this Pod incarnation
			// stale relative to the committed checkpoint. Never keep it `Idle` for reuse across
			// execution generations; upgrade `Idle` (or a standalone Step commit) to `Release`.
			pending
				.entry((task_id, run_id))
				.and_modify(|(_, leave, diverged)| {
					if matches!(leave, PodLeave::Idle) {
						*leave = PodLeave::Release(PodReason::LeaseEnded);
					}
					*diverged = Some(pod_gen);
				})
				.or_insert((
					run.authority(),
					PodLeave::Release(PodReason::LeaseEnded),
					Some(pod_gen),
				));
		}
	}
	if pending.is_empty() {
		return Ok(PreparedPodLeaves {
			wake_pods: false,
			released_merged_runs: Vec::new(),
		});
	}
	let grace = crate::execution_pods::configured_idle_grace()?;
	let ws = state.workspace.id;
	let mut wake_pods = false;
	let mut released_merged_runs = Vec::new();
	for ((task_id, run_id), (auth, leave, diverged_pod_gen)) in pending {
		let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
			if let Some(pod_gen) = diverged_pod_gen {
				released_merged_runs.push((run_id, auth.generation, pod_gen));
			}
			continue;
		};
		if pod.execution_generation > auth.generation || pod.state == RunPodState::Gone {
			if let Some(pod_gen) = diverged_pod_gen
				&& pod.pod_generation == pod_gen
			{
				released_merged_runs.push((run_id, auth.generation, pod_gen));
			}
			continue;
		}
		if let Some(pod_gen) = diverged_pod_gen
			&& pod.pod_generation != pod_gen
		{
			continue;
		}
		let changed = match leave {
			PodLeave::Idle => {
				if matches!(pod.state, RunPodState::Starting | RunPodState::Running) {
					pod.idle(&auth, grace, now)?;
					true
				} else {
					false
				}
			}
			PodLeave::Release(why) => {
				if pod.state != RunPodState::Releasing || pod.reason != why {
					pod.release(why, now);
					true
				} else {
					false
				}
			}
		};
		if let Some(pod_gen) = diverged_pod_gen {
			if let Ok(task) = state.task_mut(task_id)
				&& let Ok(Some(mut seeded)) = task.seeded_pod(run_id)
				&& seeded.pod_generation == pod_gen.get()
				&& seeded.mirror_unsynced
			{
				seeded.mirror_unsynced = false;
				let _ = task.keep_seeded_pod(run_id, &seeded);
			}
			released_merged_runs.push((run_id, auth.generation, pod_gen));
		}
		if changed {
			if pod.state == RunPodState::Releasing {
				wake_pods = true;
			}
			state.record_activity(task_id, run_id, pod_activity(&pod, "suspended", now))?;
			metadata.pod_updates.insert(run_id, pod);
		}
	}
	Ok(PreparedPodLeaves {
		wake_pods,
		released_merged_runs,
	})
}

impl Store {
	pub(crate) async fn get_execution_pod(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		run_id: RunId,
	) -> Result<Option<RunPod>> {
		self.look(outside, ws, async move |tx, _| {
			load_pod(tx, ws, run_id).await
		})
		.await
	}

	/// Admit `auth` and attach it to the Run's Execution Pod row (create, rebind, or same).
	/// `created`/`reused` activities are recorded in [`Self::pod_attached`] once the Runner confirms.
	pub(crate) async fn attach_pod(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		image: &str,
		runtime: RuntimeKind,
	) -> Result<(RunPod, Attach)> {
		let image = image.to_owned();
		retry_pod_tx!(
			"Execution Pod attach",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
				let existing = load_pod(tx, auth.workspace_id, auth.run_id).await?;
				let (pod, decision, existed) = match existing {
					None => (
						RunPod::start(auth, image.clone(), runtime, now),
						Attach::Create {
							retire_through: None,
						},
						false,
					),
					Some(mut pod) => {
						let decision = pod.attach(&auth, &image, runtime, now)?;
						(pod, decision, true)
					}
				};
				let row = row_from_pod(&pod)?;
				if existed {
					row.put(tx).await?;
				} else {
					row.add(tx).await?;
				}
				Ok((pod, decision))
			}
		)
	}

	/// Record the Runner's confirmation (`pod_uid`, `node`, `reused`) for the current incarnation,
	/// emitting the `created` or `reused` `execution_pod` activity on initial confirmation (M9).
	pub(crate) async fn pod_attached(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		pod_generation: NonZeroU64,
		uid: Option<String>,
		node: Option<String>,
		reused: bool,
	) -> Result<RunPod> {
		retry_pod_tx!(
			"Execution Pod attached",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
				let mut pod = load_pod(tx, auth.workspace_id, auth.run_id)
					.await?
					.ok_or_else(|| Error::NotFound("Execution Pod".into()))?;
				let was_starting = pod.state == RunPodState::Starting;
				pod.attached(
					&auth,
					pod_generation,
					uid.clone(),
					node.clone(),
					reused,
					now,
				)?;
				let activity = if was_starting {
					let event = if reused { "reused" } else { "created" };
					let (seq, harness_kind) =
						reserve_activity_sequence(tx, auth.workspace_id, auth.run_id).await?;
					Some((event, seq, harness_kind))
				} else {
					None
				};
				row_from_pod(&pod)?.put(tx).await?;
				if let Some((event, seq, harness_kind)) = activity {
					write_pod_activity(tx, &run, &pod, event, seq, harness_kind, now).await?;
				}
				Ok(pod)
			}
		)
	}

	/// Atomically persist `pod_seeded` for `(pod_generation, pod_uid)` together with any
	/// Execution Pod replacement `RecoveryReport`, `RunEnvironment`, and `harness.gap` update
	/// strictly under the `TaskRuns` row lock (never acquiring the Tenant lock, ADR 0287 /
	/// ADR 0295 M5, R3-M6, R3-H1).
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn finalize_pod_seed(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		pod_generation: NonZeroU64,
		pod_uid: &str,
		replaced_reason: Option<&str>,
		image_after: &str,
		restored_source: Option<RestoredSeedSource>,
	) -> Result<()> {
		use aidash_application::coordination::SeededPod;
		use aidash_domain::{
			CheckpointLedger, ImageIdentity, RecoveryReport, RunEnvironment,
			run_environment::RecoveryView, scratch::RestoredCheckpoint,
		};

		let ws = auth.workspace_id;
		let pod_uid = pod_uid.to_owned();
		let replaced_reason = replaced_reason.map(str::to_owned);
		let image_after = image_after.to_owned();
		retry_pod_tx!("finalize_pod_seed", self, outside, ws, |tx| {
			let run = load_locked_run_only(tx, ws, auth.task_id, auth.run_id).await?;
			let now = clock(tx).await?;
			run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
			let seeded = SeededPod {
				pod_generation: pod_generation.get(),
				pod_uid: pod_uid.clone(),
				mirror_unsynced: false,
				packages_pending: false,
			};
			let seeded_json = serde_json::to_string(&seeded)?;
			if replaced_reason.is_none() && restored_source.is_none() {
				// orm-query-exception: patch harness.pod_seeded under TaskRuns lock without loading conversation history.
				lock_order::execute_update_for(
					tx,
					lock_order::LockResource::TaskRuns,
					vec![lock_order::LockKey::Uuid(auth.run_id.get())],
					true,
					|update| {
						update
							.value_expr(
								Alias::new("context_state"),
								Expr::cust_with_values(
									"jsonb_set(jsonb_set(COALESCE(context_state, '{}'::jsonb), \
									 '{harness}', COALESCE(context_state->'harness', '{}'::jsonb), true), \
									 '{harness,pod_seeded}', ?::jsonb, true)",
									[Expr::value(seeded_json.clone())],
								),
							)
							.and_where(
								Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())),
							)
							.and_where(
								Expr::col(Alias::new("id")).eq(Expr::value(auth.run_id.get())),
							);
					},
				)
				.await?;
				return Ok(());
			}
			// orm-query-exception: read small environment/ledger scalars without loading full conversation history.
			let (sql, args) = Query::select()
				.expr_as(
					Expr::cust("context_state #> '{harness,scratch_ledger}'"),
					Alias::new("ledger"),
				)
				.expr_as(
					Expr::cust("context_state #> '{harness,environment}'"),
					Alias::new("environment"),
				)
				.expr_as(
					Expr::cust("context_state #>> '{harness,execution_image}'"),
					Alias::new("execution_image"),
				)
				.expr_as(
					Expr::cust("context_state #> '{harness,harness,gap}'"),
					Alias::new("gap"),
				)
				.expr_as(
					Expr::cust(
						"COALESCE(jsonb_typeof(context_state #> '{harness,harness}') = 'object', false)",
					),
					Alias::new("has_progress"),
				)
				.from(Alias::new("task_runs"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(auth.run_id.get())))
				.build(PostgresQueryBuilder);
			let row = Row::from_backend(
				TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?,
			);
			let mut ledger: CheckpointLedger = row
				.try_get::<Option<Value>>("ledger")?
				.and_then(|v| serde_json::from_value(v).ok())
				.unwrap_or_default();
			let mut env: RunEnvironment = row
				.try_get::<Option<Value>>("environment")?
				.and_then(|v| serde_json::from_value(v).ok())
				.unwrap_or_default();
			let exec_image: Option<String> = row.try_get("execution_image")?;
			let existing_gap: Option<Value> = row.try_get("gap")?;
			let has_progress: bool = row.try_get("has_progress")?;

			let image_before = env
				.base_image
				.as_ref()
				.map(|id| {
					id.digest
						.as_ref()
						.map_or_else(|| id.name.clone(), |d| format!("{}@{d}", id.name))
				})
				.or(exec_image);
			let prior_packages = env.os_packages.total_changes();
			// R4-H1, R3-H1 & R2-M7: When a mid-lease remount restored a specific verified
			// checkpoint, report that exact restored record WITHOUT mutating or pruning
			// `ledger.records` (damaged checkpoints were already removed by `recover_scratch`
			// during `refresh_mirror_on_pod_loss`, and a later Step commit may have replaced the
			// record UUID with a new ID). Otherwise reuse an existing report ONLY when recorded
			// in this exact execution generation with no newer checkpoint since.
			let mut report = if let Some(source) = restored_source.as_ref() {
				let last_step = ledger
					.newest()
					.map_or(0, |r| r.through_step)
					.max(source.record.as_ref().map_or(0, |r| r.through_step));
				RecoveryReport {
					at: now,
					checkpoint: source.record.as_ref().map(|record| RestoredCheckpoint {
						saved_at: record.saved_at,
						purpose: record.purpose,
						through_step: record.through_step,
						excluded: record.excluded.clone(),
						excluded_more: record.excluded_more,
					}),
					last_step,
					fallback_used: source.fallback_used,
					failure: ledger.failure().map(|f| f.kind.clone()),
					unsaved_since: env.save.unsaved_since,
					pod_replaced: false,
					pod_replacement_reason: None,
					image_before: None,
					image_after: None,
					os_packages_changed: 0,
					rebuild_needed: false,
				}
			} else if ledger.recovery_generation() == Some(auth.generation)
				&& let Some(existing) = ledger.recovery()
			{
				existing.clone()
			} else {
				RecoveryReport {
					at: now,
					checkpoint: ledger.newest().map(|record| RestoredCheckpoint {
						saved_at: record.saved_at,
						purpose: record.purpose,
						through_step: record.through_step,
						excluded: record.excluded.clone(),
						excluded_more: record.excluded_more,
					}),
					last_step: ledger.newest().map_or(0, |record| record.through_step),
					fallback_used: false,
					failure: ledger.failure().map(|f| f.kind.clone()),
					unsaved_since: env.save.unsaved_since,
					pod_replaced: false,
					pod_replacement_reason: None,
					image_before: None,
					image_after: None,
					os_packages_changed: 0,
					rebuild_needed: false,
				}
			};
			report.at = now;
			let effective_after = if image_after.is_empty() {
				image_before.clone()
			} else {
				Some(image_after.clone())
			};
			if let Some(reason) = replaced_reason.as_ref() {
				report.apply_environment_facts(
					true,
					Some(reason.clone()),
					image_before,
					effective_after,
					prior_packages,
				);
			}
			ledger.set_recovery_for_generation(report.clone(), auth.generation);
			if !image_after.is_empty() {
				env.base_image = Some(ImageIdentity::from_reference(&image_after));
			}
			env.recovery = RecoveryView::from_report(Some(&report));

			let ledger_json = serde_json::to_string(&ledger)?;
			let env_json = serde_json::to_string(&env)?;
			let gap_json = serde_json::to_string(&aidash_harness::pod_replacement_gap(
				existing_gap.as_ref(),
				&report,
				run.role_kind,
			))?;
			// orm-query-exception: atomically patch harness.{pod_seeded,scratch_ledger,environment,harness.gap} under TaskRuns lock.
			lock_order::execute_update_for(
				tx,
				lock_order::LockResource::TaskRuns,
				vec![lock_order::LockKey::Uuid(auth.run_id.get())],
				true,
				|update| {
					if has_progress {
						update.value_expr(
							Alias::new("context_state"),
							Expr::cust_with_values(
								"jsonb_set(jsonb_set(jsonb_set(jsonb_set(jsonb_set(COALESCE(context_state, '{}'::jsonb), \
								 '{harness}', COALESCE(context_state->'harness', '{}'::jsonb), true), \
								 '{harness,pod_seeded}', ?::jsonb, true), \
								 '{harness,scratch_ledger}', ?::jsonb, true), \
								 '{harness,environment}', ?::jsonb, true), \
								 '{harness,harness,gap}', ?::jsonb, true)",
								[
									Expr::value(seeded_json.clone()),
									Expr::value(ledger_json.clone()),
									Expr::value(env_json.clone()),
									Expr::value(gap_json.clone()),
								],
							),
						);
					} else {
						update.value_expr(
							Alias::new("context_state"),
							Expr::cust_with_values(
								"jsonb_set(jsonb_set(jsonb_set(jsonb_set(COALESCE(context_state, '{}'::jsonb), \
								 '{harness}', COALESCE(context_state->'harness', '{}'::jsonb), true), \
								 '{harness,pod_seeded}', ?::jsonb, true), \
								 '{harness,scratch_ledger}', ?::jsonb, true), \
								 '{harness,environment}', ?::jsonb, true)",
								[
									Expr::value(seeded_json.clone()),
									Expr::value(ledger_json.clone()),
									Expr::value(env_json.clone()),
								],
							),
						);
					}
					update
						.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(auth.run_id.get())));
				},
			)
			.await?;
			Ok(())
		})
	}

	/// Update durable `pod_seeded.mirror_unsynced` and/or `packages_pending` flags for
	/// `pod_generation` under the `TaskRuns` row lock (ADR 0295 R3-H2, R4-M2, R5-M2, R5-L1).
	pub(crate) async fn set_seeded_pod_flags(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		pod_generation: NonZeroU64,
		mirror_unsynced: Option<bool>,
		packages_pending: Option<bool>,
	) -> Result<()> {
		use aidash_application::coordination::SeededPod;

		let ws = auth.workspace_id;
		retry_pod_tx!("set_seeded_pod_flags", self, outside, ws, |tx| {
			let run = load_locked_run_only(tx, ws, auth.task_id, auth.run_id).await?;
			let now = clock(tx).await?;
			run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
			// orm-query-exception: read harness.pod_seeded without loading conversation history.
			let (sql, args) = Query::select()
				.expr_as(
					Expr::cust("context_state #> '{harness,pod_seeded}'"),
					Alias::new("seeded"),
				)
				.from(Alias::new("task_runs"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(auth.run_id.get())))
				.build(PostgresQueryBuilder);
			let row = Row::from_backend(
				TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?,
			);
			let Some(mut seeded) = row
				.try_get::<Option<Value>>("seeded")?
				.and_then(|v| serde_json::from_value::<SeededPod>(v).ok())
			else {
				return Ok(());
			};
			if seeded.pod_generation != pod_generation.get() {
				return Ok(());
			}
			let mut changed = false;
			if let Some(value) = mirror_unsynced
				&& seeded.mirror_unsynced != value
			{
				seeded.mirror_unsynced = value;
				changed = true;
			}
			if let Some(value) = packages_pending
				&& seeded.packages_pending != value
			{
				seeded.packages_pending = value;
				changed = true;
			}
			if !changed {
				return Ok(());
			}
			let seeded_json = serde_json::to_string(&seeded)?;
			// orm-query-exception: update harness.pod_seeded flags under TaskRuns lock.
			lock_order::execute_update_for(
				tx,
				lock_order::LockResource::TaskRuns,
				vec![lock_order::LockKey::Uuid(auth.run_id.get())],
				true,
				|update| {
					update
						.value_expr(
							Alias::new("context_state"),
							Expr::cust_with_values(
								"jsonb_set(COALESCE(context_state, '{}'::jsonb), \
								 '{harness,pod_seeded}', ?::jsonb, true)",
								[Expr::value(seeded_json.clone())],
							),
						)
						.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(auth.run_id.get())));
				},
			)
			.await?;
			Ok(())
		})
	}

	/// Clear `retire_through` once the Runner confirms `pods/retire` for `pod_generation` (H2-3).
	pub(crate) async fn pod_retired(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		pod_generation: NonZeroU64,
		through: NonZeroU64,
	) -> Result<RunPod> {
		retry_pod_tx!(
			"Execution Pod retired",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
				let mut pod = load_pod(tx, auth.workspace_id, auth.run_id)
					.await?
					.ok_or_else(|| Error::NotFound("Execution Pod".into()))?;
				pod.retired(&auth, pod_generation, through, now)?;
				row_from_pod(&pod)?.put(tx).await?;
				Ok(pod)
			}
		)
	}

	/// Clear `retire_through` after confirmed `pods/retire(through)` with exact CAS on
	/// `(pod_generation, execution_generation)`, without requiring an active Worker lease
	/// so the always-on server loop and Run-end cleanup can finish prior-generation
	/// retirement after pause or Run end (H3-2).
	pub(crate) async fn clear_pod_retire_through(
		&self,
		outside: &mut OutsideTx,
		space: aidash_domain::ScratchSpace,
		expected_pod_generation: NonZeroU64,
		expected_exec_generation: ExecutionGeneration,
		through: NonZeroU64,
	) -> Result<bool> {
		let (ws, task_id, run_id) = (space.workspace_id, space.task_id, space.run_id);
		retry_pod_tx!(
			"Execution Pod clear retire_through",
			self,
			outside,
			ws,
			|tx| {
				let _run = load_locked_run(tx, ws, task_id, run_id).await?;
				let now = clock(tx).await?;
				let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
					return Ok(false);
				};
				if pod.pod_generation != expected_pod_generation
					|| pod.execution_generation != expected_exec_generation
					|| pod.state == RunPodState::Gone
				{
					return Ok(false);
				}
				if pod.retire_through.is_some_and(|pending| pending <= through) {
					pod.retire_through = None;
					pod.updated_at = now;
					row_from_pod(&pod)?.put(tx).await?;
					return Ok(true);
				}
				Ok(pod.retire_through.is_none())
			}
		)
	}

	/// Advance to the next `pod_generation` once after confirmed Pod loss/discard.
	/// Logs the `lost`/`discarded` activity against the OLD `failed_generation` (M9).
	pub(crate) async fn replace_pod(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		failed_generation: NonZeroU64,
		why: PodReason,
	) -> Result<RunPod> {
		retry_pod_tx!(
			"Execution Pod replace",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
				let mut pod = load_pod(tx, auth.workspace_id, auth.run_id)
					.await?
					.ok_or_else(|| Error::NotFound("Execution Pod".into()))?;
				let mut failed = pod.clone();
				pod.replace(&auth, failed_generation, why, now)?;
				let effective = pod.replaced_reason.unwrap_or(why);
				failed.reason = effective;
				let (seq, harness_kind) =
					reserve_activity_sequence(tx, auth.workspace_id, auth.run_id).await?;
				row_from_pod(&pod)?.put(tx).await?;
				write_pod_activity(
					tx,
					&run,
					&failed,
					gone_event(effective),
					seq,
					harness_kind,
					now,
				)
				.await?;
				Ok(pod)
			}
		)
	}

	/// Record durable cross-process scheduling pressure on this Run's `Starting` Pod row (M6)
	/// and wake the Server release loop (both in-process and via NATS `DemandChanged`).
	pub(crate) async fn note_pod_pressure_for(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<()> {
		retry_pod_tx!(
			"Execution Pod pressure",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let _run =
					load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				let Some(mut pod) = load_pod(tx, auth.workspace_id, auth.run_id).await? else {
					return Ok(());
				};
				if pod.execution_generation == auth.generation && pod.state == RunPodState::Starting
				{
					pod.reason = PodReason::ResourcePressure;
					pod.updated_at = now;
					row_from_pod(&pod)?.put(tx).await?;
				}
				Ok(())
			}
		)?;
		self.note_pod_pressure();
		if let Some(publisher) = &self.signals
			&& let Err(error) = publisher
				.publish(
					outside,
					app::ports::CoreNatsSignal::DemandChanged {
						workspace_id: auth.workspace_id,
					},
				)
				.await
		{
			tracing::warn!(%error, workspace_id = %auth.workspace_id, "failed to publish Execution Pod pressure wake");
		}
		Ok(())
	}

	/// Mark the Run's Pod `Idle` for `grace` after a committed checkpoint at lease end.
	/// Idempotent when `Store::write` (`prepare_pod_leaves`) already transitioned this generation.
	pub(crate) async fn pod_idle(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		grace: Duration,
	) -> Result<Option<RunPod>> {
		let updated = retry_pod_tx!(
			"Execution Pod idle",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				let Some(mut pod) = load_pod(tx, auth.workspace_id, auth.run_id).await? else {
					return Ok(None);
				};
				if run.execution_generation != auth.generation
					|| pod.execution_generation > auth.generation
					|| matches!(
						pod.state,
						RunPodState::Idle | RunPodState::Releasing | RunPodState::Gone
					) {
					return Ok(Some(pod));
				}
				pod.idle(&auth, grace, now)?;
				let (seq, harness_kind) =
					reserve_activity_sequence(tx, auth.workspace_id, auth.run_id).await?;
				row_from_pod(&pod)?.put(tx).await?;
				write_pod_activity(tx, &run, &pod, "suspended", seq, harness_kind, now).await?;
				Ok(Some(pod))
			}
		)?;
		if updated
			.as_ref()
			.is_some_and(|pod| pod.state == RunPodState::Releasing)
		{
			self.pod_wakeup.notify_one();
		}
		Ok(updated)
	}

	/// Schedule immediate release of the Run's Execution Pod, fenced on `auth.generation`
	/// and optional `expected_pod_generation` (H1, H2-2, M2-1).
	/// Allows the current authoritative Run generation to release an older generation's
	/// Pod (e.g., an Idle Pod left by G1 when G2 pauses without re-ensuring), while
	/// rejecting stale Workers and mismatched Pod generations.
	pub(crate) async fn release_pod_for(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		expected_pod_generation: Option<NonZeroU64>,
		why: PodReason,
	) -> Result<Option<RunPod>> {
		let updated = retry_pod_tx!(
			"Execution Pod release for generation",
			self,
			outside,
			auth.workspace_id,
			|tx| {
				let run = load_locked_run(tx, auth.workspace_id, auth.task_id, auth.run_id).await?;
				let now = clock(tx).await?;
				if run.execution_generation != auth.generation {
					return Ok(None);
				}
				let Some(mut pod) = load_pod(tx, auth.workspace_id, auth.run_id).await? else {
					return Ok(None);
				};
				if pod.execution_generation > auth.generation
					|| expected_pod_generation
						.is_some_and(|expected| pod.pod_generation != expected)
				{
					return Ok(None);
				}
				if matches!(pod.state, RunPodState::Releasing | RunPodState::Gone) {
					let resolved = PodReason::resolve_loss(pod.reason, why);
					if resolved != pod.reason {
						pod.reason = resolved;
						pod.updated_at = now;
						row_from_pod(&pod)?.put(tx).await?;
					}
					return Ok(Some(pod));
				}
				pod.release(why, now);
				let (seq, harness_kind) =
					reserve_activity_sequence(tx, auth.workspace_id, auth.run_id).await?;
				row_from_pod(&pod)?.put(tx).await?;
				write_pod_activity(tx, &run, &pod, "suspended", seq, harness_kind, now).await?;
				Ok(Some(pod))
			}
		)?;
		if updated
			.as_ref()
			.is_some_and(|pod| pod.state == RunPodState::Releasing)
		{
			self.pod_wakeup.notify_one();
		}
		Ok(updated)
	}

	/// Atomically claim a candidate Pod for release under the Run lock with exact CAS on
	/// `(state, pod_generation, execution_generation)` and fresh eligibility re-evaluation
	/// (H1, H2-1, M2-6). Returns `None` if the Pod was rebound, replaced, or is no longer eligible.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn claim_pod_release(
		&self,
		outside: &mut OutsideTx,
		space: aidash_domain::ScratchSpace,
		expected_state: RunPodState,
		expected_pod_generation: NonZeroU64,
		expected_exec_generation: ExecutionGeneration,
		mode: ReleaseClaim,
		grace: Duration,
	) -> Result<Option<RunPod>> {
		let (ws, task_id, run_id) = (space.workspace_id, space.task_id, space.run_id);
		let (claimed, newly_releasing) =
			retry_pod_tx!("Execution Pod release claim", self, outside, ws, |tx| {
				let run = load_locked_run(tx, ws, task_id, run_id).await?;
				let now = clock(tx).await?;
				let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
					return Ok((None, false));
				};
				if pod.state != expected_state
					|| pod.pod_generation != expected_pod_generation
					|| pod.execution_generation != expected_exec_generation
					|| pod.state == RunPodState::Gone
				{
					return Ok((None, false));
				}
				let why = match mode {
					ReleaseClaim::ResourcePressure => {
						if pod.state != RunPodState::Idle {
							return Ok((None, false));
						}
						PodReason::ResourcePressure
					}
					ReleaseClaim::Due => {
						if run.phase == aidash_domain::RunPhase::Stopped
							&& load_scratch_settling(tx, ws, run_id)
								.await?
								.is_some_and(|s| s.active(run.execution_generation, now))
						{
							return Ok((None, false));
						}
						let Some(due_reason) = pod.is_due(&run, grace, now) else {
							return Ok((None, false));
						};
						due_reason
					}
				};
				let was_not_releasing = pod.state != RunPodState::Releasing;
				let emit_suspended =
					matches!(pod.state, RunPodState::Starting | RunPodState::Running);
				if was_not_releasing || pod.reason != why {
					pod.release(why, now);
					let activity = if emit_suspended {
						let (seq, harness_kind) = reserve_activity_sequence(tx, ws, run_id).await?;
						Some((seq, harness_kind))
					} else {
						None
					};
					row_from_pod(&pod)?.put(tx).await?;
					if let Some((seq, harness_kind)) = activity {
						write_pod_activity(tx, &run, &pod, "suspended", seq, harness_kind, now)
							.await?;
					}
				}
				Ok((Some(pod), was_not_releasing))
			})?;
		if newly_releasing {
			self.pod_wakeup.notify_one();
		}
		Ok(claimed)
	}

	/// Mark a Pod `Releasing` on an out-of-band loss or absent observation with exact CAS on
	/// `(state, pod_generation, execution_generation)` and optional `pod_uid` (M7, H8, M2-1).
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn release_pod_matching(
		&self,
		outside: &mut OutsideTx,
		space: aidash_domain::ScratchSpace,
		expected_state: RunPodState,
		expected_pod_generation: NonZeroU64,
		expected_exec_generation: ExecutionGeneration,
		expected_uid: Option<&str>,
		why: PodReason,
	) -> Result<bool> {
		let (ws, task_id, run_id) = (space.workspace_id, space.task_id, space.run_id);
		let expected_uid = expected_uid.map(str::to_owned);
		let marked = retry_pod_tx!("Execution Pod observed loss", self, outside, ws, |tx| {
			let run = load_locked_run(tx, ws, task_id, run_id).await?;
			let now = clock(tx).await?;
			let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
				return Ok(false);
			};
			if pod.state != expected_state
				|| pod.pod_generation != expected_pod_generation
				|| pod.execution_generation != expected_exec_generation
				|| pod.state == RunPodState::Gone
			{
				return Ok(false);
			}
			if let (Some(want), Some(have)) = (expected_uid.as_deref(), pod.pod_uid.as_deref())
				&& want != have
			{
				return Ok(false);
			}
			if pod.state == RunPodState::Releasing {
				// M3-3 / M4-1: Upgrade a generic PodLost reason when a confirmed specific
				// cause (OOM, Eviction, TerminationUnconfirmed) arrives for the same incarnation.
				if pod.reason == PodReason::PodLost && why.is_specific_loss() {
					pod.reason = why;
					pod.updated_at = now;
					row_from_pod(&pod)?.put(tx).await?;
				}
				return Ok(true);
			}
			let emit_suspended = matches!(pod.state, RunPodState::Starting | RunPodState::Running);
			pod.release(why, now);
			let activity = if emit_suspended {
				let (seq, harness_kind) = reserve_activity_sequence(tx, ws, run_id).await?;
				Some((seq, harness_kind))
			} else {
				None
			};
			row_from_pod(&pod)?.put(tx).await?;
			if let Some((seq, harness_kind)) = activity {
				write_pod_activity(tx, &run, &pod, "suspended", seq, harness_kind, now).await?;
			}
			Ok(true)
		})?;
		if marked {
			self.pod_wakeup.notify_one();
		}
		Ok(marked)
	}

	/// Schedule immediate release of the Run's Execution Pod (terminal Run end / explicit cleanup).
	pub(crate) async fn release_pod(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		task_id: TaskId,
		run_id: RunId,
		why: PodReason,
	) -> Result<Option<RunPod>> {
		let updated = retry_pod_tx!("Execution Pod release", self, outside, ws, |tx| {
			let run = load_locked_run(tx, ws, task_id, run_id).await?;
			let now = clock(tx).await?;
			let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
				return Ok(None);
			};
			if pod.state == RunPodState::Gone {
				return Ok(Some(pod));
			}
			// Keep the Pod alive while an active Worker is settling an explicit-stop
			// checkpoint (ADR 0295 CK15); the Worker releases it immediately after settling.
			if why == PodReason::RunEnded
				&& run.phase == aidash_domain::RunPhase::Stopped
				&& load_scratch_settling(tx, ws, run_id)
					.await?
					.is_some_and(|s| s.active(run.execution_generation, now))
			{
				return Ok(Some(pod));
			}
			let emit_suspended = matches!(pod.state, RunPodState::Starting | RunPodState::Running);
			let changed = pod.state != RunPodState::Releasing || pod.reason != why;
			pod.release(why, now);
			let activity = if changed && emit_suspended {
				let (seq, harness_kind) = reserve_activity_sequence(tx, ws, run_id).await?;
				Some((seq, harness_kind))
			} else {
				None
			};
			row_from_pod(&pod)?.put(tx).await?;
			if let Some((seq, harness_kind)) = activity {
				write_pod_activity(tx, &run, &pod, "suspended", seq, harness_kind, now).await?;
			}
			Ok(Some(pod))
		})?;
		if updated
			.as_ref()
			.is_some_and(|pod| pod.state == RunPodState::Releasing)
		{
			self.pod_wakeup.notify_one();
		}
		Ok(updated)
	}

	/// Compare-and-set transition to `Gone` on `(state, pod_generation, execution_generation)` (H1).
	/// Returns `true` when this call moved the incarnation to `Gone`.
	pub(crate) async fn pod_gone(
		&self,
		outside: &mut OutsideTx,
		space: aidash_domain::ScratchSpace,
		expected_pod_generation: NonZeroU64,
		expected_exec_generation: Option<ExecutionGeneration>,
		why: PodReason,
		only_if_releasing: bool,
	) -> Result<bool> {
		let (ws, task_id, run_id) = (space.workspace_id, space.task_id, space.run_id);
		retry_pod_tx!("Execution Pod gone", self, outside, ws, |tx| {
			let run = load_locked_run(tx, ws, task_id, run_id).await?;
			let now = clock(tx).await?;
			let Some(mut pod) = load_pod(tx, ws, run_id).await? else {
				return Ok(false);
			};
			if pod.pod_generation != expected_pod_generation
				|| expected_exec_generation
					.is_some_and(|expected| pod.execution_generation != expected)
				|| pod.state == RunPodState::Gone
				|| (only_if_releasing && pod.state != RunPodState::Releasing)
			{
				return Ok(false);
			}
			pod.gone(why, now)?;
			let (seq, harness_kind) = reserve_activity_sequence(tx, ws, run_id).await?;
			row_from_pod(&pod)?.put(tx).await?;
			// M4-1: Use the resolved pod.reason (preserving OOM/Evicted over stale PodLost)
			// for both the row and the final RunActivity.
			write_pod_activity(
				tx,
				&run,
				&pod,
				gone_event(pod.reason),
				seq,
				harness_kind,
				now,
			)
			.await?;
			Ok(true)
		})
	}

	/// Scan across all Workspaces (read-only `SystemScan::ExecutionPods`) for Pods due for release.
	/// Eligibility predicates are pushed into SQL and `skip` prevents failing rows from starving
	/// later candidates (L1).
	pub(crate) async fn due_pods(
		&self,
		outside: &mut OutsideTx,
		grace: Duration,
		limit: usize,
		skip: &[(Uuid, NonZeroU64)],
	) -> Result<Vec<DuePod>> {
		let scope = DatabaseScope::System(SystemScan::ExecutionPods);
		let skip = skip.to_vec();
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				let now = clock(tx).await?;
				let now_ts = crate::database::postgres_timestamp(now);
				let cutoff_ts =
					crate::database::postgres_timestamp(now - grace.max(Duration::zero()));
				let pod_cols = ExecutionPods::field_metadata()
					.into_iter()
					.map(|f| f.db_column_name().to_owned())
					.collect::<Vec<_>>();
				// orm-query-exception: cross-table SystemScan joining execution_pods with task_runs
				// to filter and evaluate RunPod::is_due without loading megabytes of context_state.
				let mut query = Query::select();
				for col in &pod_cols {
					query.expr_as(
						Expr::col((Alias::new("ep"), Alias::new(col.as_str()))),
						Alias::new(format!("ep_{col}")),
					);
				}
				for col in [
					"id",
					"workspace_id",
					"task_id",
					"role_kind",
					"agent_id",
					"agent_version",
					"is_task_local_specialist",
					"phase",
					"wait_reason",
					"execution_generation",
					"lease_holder_worker_id",
					"lease_expires_at",
					"last_progress_at",
					"stall_warned_at",
					"stall_paused_at",
					"paused_at",
					"scratch_checkpoint_id",
					"scratch_gap_detected",
				] {
					query.expr_as(
						Expr::col((Alias::new("r"), Alias::new(col))),
						Alias::new(format!("r_{col}")),
					);
				}
				query
					.expr_as(
						Expr::cust("r.context_state -> 'scratch_settling'"),
						Alias::new("r_scratch_settling"),
					)
					.from_as(Alias::new("execution_pods"), Alias::new("ep"))
					.inner_join(
						reinhardt::query::TableRef::table_alias(
							Alias::new("task_runs"),
							Alias::new("r"),
						),
						Expr::cust("r.workspace_id = ep.workspace_id AND r.id = ep.run_id"),
					)
					.and_where(Expr::cust("ep.state <> 'gone'"))
					.and_where(Expr::cust_with_values(
						"(r.phase IN ('retired', 'completed', 'stopped', 'failed') \
						 OR (ep.state = 'releasing' AND (ep.release_at IS NULL OR ep.release_at <= ?)) \
						 OR (ep.state = 'idle' AND (r.paused_at IS NOT NULL OR (ep.release_at IS NOT NULL AND ep.release_at <= ?))) \
						 OR (ep.state IN ('starting', 'running') AND ( \
							 (r.phase = 'running' AND ( \
								 (r.paused_at IS NOT NULL AND (r.lease_expires_at IS NULL OR r.lease_expires_at <= ?)) \
								 OR COALESCE(r.lease_expires_at, ep.updated_at) <= ? \
							 )) \
							 OR (r.phase <> 'running' AND (r.paused_at IS NOT NULL OR ep.updated_at <= ?)) \
						 )))",
						[
							Expr::value(now_ts),
							Expr::value(now_ts),
							Expr::value(now_ts),
							Expr::value(cutoff_ts),
							Expr::value(cutoff_ts),
						],
					))
					.order_by_expr(
						Expr::cust("COALESCE(ep.release_at, ep.updated_at)"),
						Order::Asc,
					)
					.limit(u64::try_from(limit.saturating_add(skip.len())).unwrap_or(u64::MAX));
				let (sql, args) = query.build(PostgresQueryBuilder);
				let rows = TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await?;
				let mut due = Vec::new();
				for raw in rows {
					let row = Row::from_backend(raw);
					let pod = pod_from_row(&ExecutionPods {
						run_id: row.try_get("ep_run_id")?,
						workspace_id: row.try_get("ep_workspace_id")?,
						task_id: row.try_get("ep_task_id")?,
						pod_generation: row.try_get("ep_pod_generation")?,
						execution_generation: row.try_get("ep_execution_generation")?,
						bound_execution_generation: row
							.try_get("ep_bound_execution_generation")?,
						retire_through: row.try_get("ep_retire_through")?,
						state: row.try_get("ep_state")?,
						pod_uid: row.try_get("ep_pod_uid")?,
						node: row.try_get("ep_node")?,
						image: row.try_get("ep_image")?,
						runtime: row.try_get("ep_runtime")?,
						idle_since: row.try_get("ep_idle_since")?,
						release_at: row.try_get("ep_release_at")?,
						replacements: row.try_get("ep_replacements")?,
						reason: row.try_get("ep_reason")?,
						replaced_reason: row.try_get("ep_replaced_reason")?,
						updated_at: row.try_get("ep_updated_at")?,
					})?;
					if skip.contains(&(pod.run_id.get(), pod.pod_generation)) {
						continue;
					}
					let run = aidash_domain::TaskRun {
						id: row.try_get::<Uuid>("r_id")?.into(),
						workspace_id: row.try_get::<Uuid>("r_workspace_id")?.into(),
						task_id: row.try_get::<Uuid>("r_task_id")?.into(),
						role_kind: row.try_get::<String>("r_role_kind")?.parse()?,
						agent_id: row.try_get("r_agent_id")?,
						agent_version: row.try_get("r_agent_version")?,
						is_task_local_specialist: row.try_get("r_is_task_local_specialist")?,
						phase: row.try_get::<String>("r_phase")?.parse()?,
						wait_reason: row
							.try_get::<Option<String>>("r_wait_reason")?
							.filter(|r| r != "released")
							.map(|r| r.parse())
							.transpose()?,
						execution_generation: row
							.try_get::<i64>("r_execution_generation")?
							.try_into()?,
						lease_holder_worker_id: row.try_get("r_lease_holder_worker_id")?,
						lease_expires_at: row.try_get("r_lease_expires_at")?,
						last_progress_at: row.try_get("r_last_progress_at")?,
						stall_warned_at: row.try_get("r_stall_warned_at")?,
						stall_paused_at: row.try_get("r_stall_paused_at")?,
						paused_at: row.try_get("r_paused_at")?,
						peer_wait: None,
						peer_wait_history: Default::default(),
						scratch_checkpoint_id: row.try_get("r_scratch_checkpoint_id")?,
						scratch_gap_detected: row.try_get("r_scratch_gap_detected")?,
						image_digest: None,
					};
					if run.phase == aidash_domain::RunPhase::Stopped
						&& row
							.try_get::<Option<Value>>("r_scratch_settling")?
							.and_then(|v| serde_json::from_value::<aidash_domain::ScratchSettling>(v).ok())
							.is_some_and(|s| s.active(run.execution_generation, now))
					{
						continue;
					}
					if let Some(reason) = pod.is_due(&run, grace, now) {
						due.push(DuePod {
							workspace_id: pod.workspace_id,
							task_id: pod.task_id,
							run_id: pod.run_id,
							pod_generation: pod.pod_generation,
							execution_generation: pod.execution_generation,
							state: pod.state,
							reason,
						});
						if due.len() >= limit {
							break;
						}
					}
				}
				Ok(due)
			})
			.await
	}

	/// Whether any Worker has durably marked a `Starting` Pod as blocked by resource pressure (M6).
	pub(crate) async fn has_pressure_waiting_pod(&self, outside: &mut OutsideTx) -> Result<bool> {
		let scope = DatabaseScope::System(SystemScan::ExecutionPods);
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				let rows = ExecutionPods::objects()
					.filter(
						ExecutionPods::field_state().eq(RunPodState::Starting.as_str().to_owned()),
					)
					.filter(
						ExecutionPods::field_reason()
							.eq(PodReason::ResourcePressure.as_str().to_owned()),
					)
					.limit(1)
					.all_with_executor(tx)
					.await?;
				Ok(!rows.is_empty())
			})
			.await
	}

	/// Whether any non-`Gone` Execution Pod row exists across all Workspaces (M7).
	pub(crate) async fn has_live_pods(&self, outside: &mut OutsideTx) -> Result<bool> {
		let scope = DatabaseScope::System(SystemScan::ExecutionPods);
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				let rows = ExecutionPods::objects()
					.filter(ExecutionPods::field_state().ne(RunPodState::Gone.as_str().to_owned()))
					.limit(1)
					.all_with_executor(tx)
					.await?;
				Ok(!rows.is_empty())
			})
			.await
	}

	/// Look up an Execution Pod row across Workspaces by `run_id` for observation reconciliation (M7).
	pub(crate) async fn find_pod_by_run(
		&self,
		outside: &mut OutsideTx,
		run_id: RunId,
	) -> Result<Option<RunPod>> {
		let scope = DatabaseScope::System(SystemScan::ExecutionPods);
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				ExecutionPods::objects()
					.filter(ExecutionPods::field_run_id().eq(run_id.get()))
					.limit(1)
					.all_with_executor(tx)
					.await?
					.pop()
					.map(|row| pod_from_row(&row))
					.transpose()
			})
			.await
	}

	/// Return the longest-idle Pods across all Workspaces (read-only `SystemScan::ExecutionPods`).
	pub(crate) async fn idle_pods(
		&self,
		outside: &mut OutsideTx,
		limit: usize,
	) -> Result<Vec<RunPod>> {
		let scope = DatabaseScope::System(SystemScan::ExecutionPods);
		self.pool
			.atomic_read_only_with(outside, &scope, async move |tx| {
				let rows = ExecutionPods::objects()
					.filter(ExecutionPods::field_state().eq(RunPodState::Idle.as_str().to_owned()))
					.order_by(&["idle_since", "run_id"])
					.limit(limit)
					.all_with_executor(tx)
					.await?;
				rows.iter().map(pod_from_row).collect()
			})
			.await
	}
}
