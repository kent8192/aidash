//! The outbox of the Task Layer machine (#1731, ADR 0217). `lifecycle::apply`
//! records each Runner or blob-store command in the transaction that decided
//! it; this executor carries it out after the commit and turns the answer
//! into an event applied through the seam. A command is repeated until it is
//! answered, so one committed before a crash runs after the restart.
//!
//! Each command is run in three steps: a short transaction checks that it is
//! still current and reads the placement and capacity it needs (#1716a);
//! the Runner or blob-store call runs with no lock held; the answer is
//! applied under the Space lock, where the reducer drops a stale one. A copy
//! being verified therefore never holds the Space (#1716b).
use super::*;
use crate::apps::execution::models::task_pods::TaskLayerCommand;
use crate::apps::execution::repositories::blob_fencing::{self, staging};
use crate::apps::execution::repositories::operations;
use crate::database::sweep;
use aidash_application::OutsideTx;
use aidash_application::ports::blob_store::{
	BlobStore, FencedBlobs as _, PutResult, StagedBlob, StorageGeneration,
};
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode, ExecutionPodErrorRecovery as _, RunnerRefusal,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::capabilities::Digest;
use aidash_domain::scratch::lifecycle::{
	CheckpointKey, Command, Observation, ObservationKind, PodEndReason, Slot, StorageState,
};
use reinhardt::query::{Expr, ExprTrait as _, Query};
use serde_json::json;
use std::sync::LazyLock;
use tokio::sync::Notify;

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Run the outbox now; call after committing a transaction that queued work.
pub(crate) fn wake() {
	WAKE.notify_one();
}

pub(crate) fn woken() -> tokio::sync::futures::Notified<'static> {
	WAKE.notified()
}

fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

/// How long one server holds a command before another may run it again.
fn claim_for(command: &Command) -> chrono::Duration {
	match command {
		Command::TakeSnapshot { .. } => chrono::Duration::hours(1),
		_ => chrono::Duration::minutes(5),
	}
}

/// The wait before repeating a call that got no answer.
fn backoff(attempts: i32) -> chrono::Duration {
	chrono::Duration::seconds(5 << attempts.clamp(1, 4).saturating_sub(1))
		.min(chrono::Duration::minutes(1))
}

/// What one run of a command came to.
enum Outcome {
	/// Answered; apply this event, if any, and forget the command.
	Answered(Option<Answer>),
	/// No answer yet; ask again after this wait.
	Repeat(chrono::Duration),
	/// Only a person can end the Runner's refusal. Ask again after this wait,
	/// and tell the workers that wait for the Pod (#2824).
	Refused(chrono::Duration, Refusal),
	/// The slot moved on: nobody waits for an answer any more.
	Obsolete,
	/// The copy was not where the catalogue said. It answers the command only
	/// if the catalogue still says so when the answer is recorded.
	CopyLost(CopyLost),
}

/// A Runner refusal as its command keeps it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Refusal {
	code: String,
	message: String,
}

/// The refusal that keeps the first Pod of `placement` from starting. Before
/// the volume has a claim, only the outbox asks the Runner for the Pod, so its
/// command is the one place that heard the answer.
pub(super) async fn first_start_refusal(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	placement: &TaskPlacement,
) -> Result<Option<RunnerRefusal>> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let commands = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(placement.layer_id)))
		.filter(TaskLayerCommand::field_command_kind().eq(lifecycle::LIFECYCLE_COMMANDS))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	for row in commands {
		let Some(refusal) = row.refusal else { continue };
		if let Command::EnsurePod { pod_generation, .. } = serde_json::from_value(row.command.0)?
			&& pod_generation == placement.fence.pod_generation
		{
			let Refusal { code, message } = serde_json::from_value(refusal.0)?;
			return Ok(Some(RunnerRefusal {
				code: ExecutionPodErrorCode::from(code.as_str()),
				message,
				call: None,
			}));
		}
	}
	Ok(None)
}

/// A checkpoint's copy the store did not hold.
struct CopyLost {
	layer: Uuid,
	tenant: String,
	checkpoint: CheckpointKey,
	digest: Digest,
	/// The generation the store was asked for; `None` when the digest was not
	/// catalogued.
	inspected: Option<StorageGeneration>,
}

impl CopyLost {
	/// Whether the catalogue still names what was inspected. True holds until
	/// `tx` ends, because it keeps the digest lock; a writer that has stored the
	/// bytes again, or holds the lock to, makes it false.
	async fn confirmed(&self, tx: &mut crate::database::native::Transaction) -> Result<bool> {
		// The slot before the digest, as a promotion takes them.
		lifecycle::load(tx, self.layer).await?;
		let digest = self.digest.to_string();
		Ok(
			blob_fencing::try_lock_digest(tx, &self.tenant, &digest).await?
				&& blob_fencing::catalogued(tx, &self.tenant, &digest)
					.await?
					.map(|(_, generation)| generation)
					== self.inspected,
		)
	}
}

/// An answer for the seam.
enum Answer {
	Ensured(Uuid, NonZeroU64, NonZeroU64, Option<String>),
	WarmEnsured(Uuid, NonZeroU64),
	Layer(Uuid, Event),
	/// Idle-stop quiesce answer fenced to the exact Pod and Task generations
	/// checked before calling the Runner (ADR 0278).
	IdleStopped {
		layer: Uuid,
		pod_generation: NonZeroU64,
		task_generation: NonZeroU64,
	},
	Warm(Uuid, Option<NonZeroU64>, ObservationKind),
	Snapshot {
		layer: Uuid,
		task_generation: NonZeroU64,
		checkpoint: CheckpointKey,
		digest: Digest,
		bytes: u64,
		/// The staging reservation that protects the published object until
		/// the answer's transaction promotes it (ADR 0255 §1b).
		reservations: staging::Reservations,
		/// The inputs the snapshot was asked against: a Stint Rebase can
		/// move the live Layer before the answer arrives (ADR 0255 §2b).
		capture: lifecycle::Capture,
	},
}

/// Commands run at once, so a long snapshot does not hold up a Pod start.
const PARALLEL: usize = 8;

/// Run the commands that are due.
pub(crate) async fn run(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	run_due(outside, store, None).await
}

/// Run the due commands of one Layer now, for a caller that waits on them.
pub(crate) async fn run_layer_now(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	layer: Uuid,
) -> Result<()> {
	run_due(outside, store, Some(layer)).await
}

struct Claim {
	row: TaskLayerCommand,
	previous_due: DateTime<Utc>,
	previous_attempts: i32,
}

async fn run_due(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	layer: Option<Uuid>,
) -> Result<()> {
	let _pass = sweep::Pass::start("layer_outbox");
	let mut due = Query::select();
	// Materialize commands run only on the dedicated Materializer (ADR 0255
	// §3b): neither this pass nor `run_layer_now` may wait on one.
	due.from_as("execution_task_layer_commands", "c")
		.and_where(Expr::col("command_kind").eq(Expr::value(lifecycle::LIFECYCLE_COMMANDS)))
		.and_where(Expr::col("next_attempt_at").lte(Expr::value(Utc::now())));
	if let Some(layer) = layer {
		due.and_where(Expr::col("layer_id").eq(Expr::value(layer)));
	}
	let mut after = None;
	let mut claims = Vec::new();
	let mut result = Ok(());
	loop {
		let candidates =
			match events::page(outside, store, due.clone(), "next_attempt_at", "id", after).await {
				Ok(candidates) => candidates,
				Err(error) => {
					// Do not strand the leases already acquired in this pass.
					result = Err(error);
					break;
				}
			};
		let full = candidates.len() == events::BATCH as usize;
		for item in candidates {
			after = Some(item);
			match sweep::attempt("layer_claim", item.id, claim(outside, store, item)).await {
				Ok(Some(claim)) => claims.push(claim),
				Ok(None) => {}
				Err(error) if sweep::busy(&error) => {
					if layer.is_some() && result.is_ok() {
						result = Err(error);
					}
				}
				Err(error) => {
					result = Err(error);
				}
			}
			if claims.len() == events::BATCH as usize {
				break;
			}
		}
		if !full || claims.len() == events::BATCH as usize {
			break;
		}
	}
	let outcomes = crate::database::provider_io::map_isolated_roots(claims, PARALLEL, |claim| {
		let store = store.clone();
		move |outside| {
			Box::pin(async move {
				let id = claim.row.id;
				sweep::attempt("layer_command", id, async {
					let result = execute(&store, outside, &claim.row).await;
					if result.as_ref().is_err_and(sweep::busy) {
						// The call is over. A live worker can release its own
						// lease early; crash recovery still has the full lease.
						restore_due(outside, &store, &claim).await?;
					}
					result
				})
				.await
			})
		}
	})
	.await;
	let results: Vec<_> = outcomes
		.into_iter()
		.map(|outcome| outcome.map_err(|error| Error::Conflict(error.to_string()))?)
		.collect();
	for error in results.into_iter().filter_map(Result::err) {
		if !sweep::busy(&error) || (layer.is_some() && result.is_ok()) {
			result = Err(error);
		}
	}
	result
}

async fn lock_command(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
) -> Result<Option<TaskLayerCommand>> {
	crate::database::lock_order::queries::query_optional_model(
		tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayerCommands,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayerCommand::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
	.await
}

/// A Pod stop advances the Task fence. A Stint can still be marked
/// requested even though only a command for its old generation remains.
/// Choose in checkpoint order among actual requests for this generation.
/// Include leased and locked predecessors, regardless of their due time.
async fn snapshot_head(tx: &mut dyn TransactionExecutor, slot: &Slot) -> Result<Option<Uuid>> {
	let peers = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(slot.layer.id)))
		.order_by(&["created_at", "id"])
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
	let mut outstanding = std::collections::HashMap::new();
	for peer in peers {
		if let Command::TakeSnapshot {
			checkpoint,
			task_generation,
		} = serde_json::from_value::<Command>(peer.command.0)?
			&& task_generation == slot.layer.task_generation
		{
			// A timed-out request can be queued twice for the same key.
			outstanding.entry(checkpoint).or_insert(peer.id);
		}
	}
	if slot.layer.state == LayerState::Saving {
		let final_key = CheckpointKey::Final(slot.layer.task_generation);
		if let Some(id) = slot
			.checkpoints
			.iter()
			.find(|c| {
				c.key == final_key
					&& c.requested && c.state
					== aidash_domain::scratch::lifecycle::CheckpointState::Pending
			})
			.and_then(|c| outstanding.get(&c.key).copied())
		{
			return Ok(Some(id));
		}
	}
	Ok(slot
		.checkpoints
		.iter()
		.filter(|c| {
			c.requested && c.state == aidash_domain::scratch::lifecycle::CheckpointState::Pending
		})
		.find_map(|c| outstanding.get(&c.key).copied()))
}

/// Inspect the complete slot before charging an attempt. Only snapshot
/// requests are ordered. Stop and delete must still be able to make progress.
async fn claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	item: events::Candidate,
) -> Result<Option<Claim>> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let Some(mut row) = lock_command(&mut **tx, item.id).await? else {
		return Ok(None);
	};
	if row.next_attempt_at != item.at {
		return Ok(None);
	}
	let command: Command = serde_json::from_value(row.command.0.clone())?;
	if let Some(layer) = row.layer_id {
		let rows = lifecycle::load(&mut **tx, layer).await?;
		if matches!(command, Command::DeleteVolume { .. })
			&& lifecycle::deletion_generation(&row).is_none()
		{
			// Queued before deletions named their issuer: never send it, or
			// a hand-over could let it delete the successor's volume.
			let now = lifecycle::clock(Utc::now());
			lifecycle::reissue_unbound_deletion(&mut **tx, rows.as_ref(), &row, now).await?;
			tx.commit().await?;
			wake();
			return Ok(None);
		}
		if let Some(rows) = rows
			&& let Command::TakeSnapshot {
				checkpoint,
				task_generation,
			} = &command
		{
			let slot = lifecycle::slot_of(&rows)?;
			if slot.can_snapshot(*checkpoint, *task_generation)
				&& snapshot_head(&mut **tx, &slot).await? != Some(row.id)
			{
				return Ok(None);
			}
		}
	} else if let Some(pod) = row.pod_id {
		lifecycle::load_warm(&mut tx, pod).await?;
	}
	let previous_due = row.next_attempt_at;
	let previous_attempts = row.attempts;
	row.attempts = row.attempts.saturating_add(1);
	row.next_attempt_at = lifecycle::clock(Utc::now()) + claim_for(&command);
	TaskLayerCommand::objects()
		.save_with_executor(&mut **tx, &row)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	Ok(Some(Claim {
		row,
		previous_due,
		previous_attempts,
	}))
}

async fn owned(
	tx: &mut dyn TransactionExecutor,
	row: &TaskLayerCommand,
) -> Result<Option<TaskLayerCommand>> {
	Ok(lock_command(tx, row.id).await?.filter(|current| {
		current.attempts == row.attempts && current.next_attempt_at == row.next_attempt_at
	}))
}

async fn restore_due(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claim: &Claim,
) -> Result<()> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	if let Some(mut row) = owned(&mut **tx, &claim.row).await? {
		row.next_attempt_at = claim.previous_due;
		row.attempts = claim.previous_attempts;
		TaskLayerCommand::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(DbError::from)?;
	}
	tx.commit().await?;
	Ok(())
}

async fn execute(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	row: &TaskLayerCommand,
) -> Result<()> {
	let command: Command = serde_json::from_value(row.command.0.clone())?;
	let outcome = match row.layer_id {
		Some(layer) => run_layer_with_outside(store, outside, row, layer, &command).await,
		None => run_warm(store, outside, row, &command).await,
	};
	let outcome = match outcome {
		Ok(outcome) => outcome,
		Err(error) if sweep::busy(&error) => return Err(error),
		Err(error) => {
			// A server-side failure (database, policy): ask again later.
			tracing::warn!(%error, command = %row.id, "Task Layer command deferred");
			Outcome::Repeat(backoff(row.attempts))
		}
	};
	let reservations = match &outcome {
		Outcome::Answered(Some(Answer::Snapshot { reservations, .. })) => {
			Some(reservations.clone())
		}
		_ => None,
	};
	let Some(reservations) = reservations else {
		return settle(outside, store, row, outcome)
			.await?
			.after(store)
			.await;
	};
	match settle(outside, store, row, outcome).await {
		Ok(settled) => {
			if !settled.promoted {
				// A late or ignored answer: nothing took the object over.
				abandon_isolated(store, row, reservations).await;
			}
			settled.after(store).await
		}
		Err(error) => {
			abandon_isolated(store, row, reservations).await;
			let error = staging::StagingError::from(error);
			if !error.retryable() {
				return Err(error.into());
			}
			// The object is being collected, the reservation changed or the
			// Tenant's storage is full: take the snapshot again later.
			tracing::debug!(%error, command = %row.id, "Task Layer snapshot promotion deferred");
			settle(outside, store, row, Outcome::Repeat(backoff(row.attempts)))
				.await?
				.after(store)
				.await
		}
	}
}

/// What applying an outcome left to do after its commit.
struct Settled {
	released: bool,
	poll: bool,
	/// A copy was saved, which a completed Task's Fold may wait for.
	saved: bool,
	promoted: bool,
	/// The step queued a Checkpoint Tree materialization.
	materialize: bool,
}

impl Settled {
	fn take(&mut self, answered: &Answered) {
		self.released = answered.released;
		self.saved |= answered.fold;
		self.promoted = answered.promoted;
		self.materialize = answered.materialize;
	}

	async fn after(self, store: &Store) -> Result<()> {
		if self.released {
			cluster::invalidate(store);
			wait_release::notify();
		}
		if self.poll {
			super::observations::wake();
		}
		if self.materialize {
			super::materialize::wake();
		}
		if self.saved {
			super::fold::wake();
		}
		Ok(())
	}
}

async fn settle(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	row: &TaskLayerCommand,
	outcome: Outcome,
) -> Result<Settled> {
	let mut settled = Settled {
		released: false,
		poll: false,
		saved: false,
		promoted: false,
		materialize: false,
	};
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	if let Outcome::Answered(Some(Answer::Snapshot { reservations, .. })) = &outcome {
		// Digests come before the command, the Space and the Layer (ADR 0256).
		staging::lock(&mut tx, reservations).await?;
	}
	let Some(mut current) = owned(&mut **tx, row).await? else {
		// A late answer must not complete another worker's delivery.
		tx.rollback().await?;
		return Ok(settled);
	};
	match outcome {
		Outcome::Answered(answer) => {
			if let Some(answer) = answer {
				settled.saved = matches!(&answer, Answer::Snapshot { .. });
				settled.poll = matches!(&answer, Answer::Ensured(..) | Answer::WarmEnsured(..));
				settled.take(&answer_with(&mut tx, answer).await?);
			}
			forget(&mut tx, row.id).await?;
		}
		Outcome::CopyLost(lost) => {
			if lost.confirmed(&mut tx).await? {
				let event = Event::CopyChecked {
					checkpoint: lost.checkpoint,
					present: false,
				};
				settled.take(&answer_with(&mut tx, Answer::Layer(lost.layer, event)).await?);
				forget(&mut tx, row.id).await?;
			} else {
				// Look again, at the generation the catalogue names now.
				defer(&mut tx, &mut current, chrono::Duration::zero()).await?;
			}
		}
		Outcome::Obsolete => forget(&mut tx, row.id).await?,
		Outcome::Repeat(after) => {
			current.refusal = None;
			defer(&mut tx, &mut current, after).await?;
		}
		Outcome::Refused(after, refusal) => {
			current.refusal = Some(reinhardt::db::orm::Json(serde_json::to_value(refusal)?));
			defer(&mut tx, &mut current, after).await?;
		}
	}
	tx.commit().await?;
	Ok(settled)
}

/// Run the command again `after` a wait.
async fn defer(
	tx: &mut crate::database::native::Transaction,
	command: &mut TaskLayerCommand,
	after: chrono::Duration,
) -> Result<()> {
	command.next_attempt_at = Utc::now() + after;
	TaskLayerCommand::objects()
		.save_with_executor(&mut **tx, command)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

async fn forget(tx: &mut crate::database::native::Transaction, id: Uuid) -> Result<()> {
	TaskLayerCommand::objects()
		.delete_with_executor(&mut **tx, id)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// Apply an answer through the seam. A committed snapshot's staging
/// reservation is promoted to a Tenant blob at its storage generation, with
/// its capture provenance, in the transaction that records
/// `snapshot_uploaded` (ADR 0255 §1b step 4).
async fn answer_with(
	tx: &mut crate::database::native::Transaction,
	answer: Answer,
) -> Result<Answered> {
	let now = Utc::now();
	match answer {
		Answer::Ensured(layer, generation, task_generation, claim_uid) => {
			if lifecycle::record_ensured_with_claim(
				tx,
				layer,
				generation,
				Some(task_generation),
				claim_uid.as_deref(),
				now,
			)
			.await?
			{
				return Ok(Answered {
					fold: true,
					..Answered::default()
				});
			}
		}
		Answer::WarmEnsured(pod, generation) => {
			lifecycle::record_warm_ensured(tx, pod, generation, now).await?
		}
		Answer::Layer(layer, event) => {
			let Some(applied) = lifecycle::apply(tx, layer, &event, now).await? else {
				return Ok(Answered::default());
			};
			return Ok(Answered {
				released: applied.step.commands.contains(&Command::ReturnReservation),
				fold: false,
				promoted: false,
				materialize: materializes(&applied),
			});
		}
		Answer::IdleStopped {
			layer,
			pod_generation,
			task_generation,
		} => {
			let Some(rows) = lifecycle::load(tx, layer).await? else {
				return Ok(Answered::default());
			};
			let slot = lifecycle::slot_of(&rows)?;
			if slot.layer.task_generation != task_generation || !slot.can_stop_idle(pod_generation)
			{
				return Ok(Answered::default());
			}
			let applied = lifecycle::apply_rows(tx, rows, &Event::Wait, now).await?;
			return Ok(Answered {
				released: applied.step.commands.contains(&Command::ReturnReservation),
				fold: false,
				promoted: false,
				materialize: materializes(&applied),
			});
		}
		Answer::Warm(pod, generation, kind) => {
			lifecycle::apply_warm(tx, pod, Some((generation, &kind)), now).await?;
		}
		Answer::Snapshot {
			layer,
			task_generation,
			checkpoint,
			digest,
			bytes,
			reservations,
			capture,
		} => {
			let Some(rows) = lifecycle::load(tx, layer).await? else {
				return Ok(Answered::default());
			};
			if capture.overtaken(&rows) {
				// Its provenance would have a consumer lay the patch over newer
				// writes. The next copy is asked against the inputs of this Pod.
				let event = Event::SaveFailed {
					task_generation,
					checkpoint,
					counted: false,
				};
				lifecycle::apply_rows(tx, rows, &event, now).await?;
				return Ok(Answered::default());
			}
			let hash = digest.to_string();
			let observation = Observation {
				pod_id: rows.pod.as_ref().map(|p| p.id),
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(task_generation),
				observed_at: now,
				kind: ObservationKind::SnapshotUploaded {
					checkpoint,
					digest: hash.clone(),
					bytes,
				},
			};
			let mut applied =
				lifecycle::apply_rows(tx, rows, &Event::Observed(observation), now).await?;
			if applied.step.ignored.is_none() {
				// A deferred tree request starts once its checkpoint is saved.
				let materialize = materializes(&applied);
				let rows = &mut applied.rows;
				staging::promote(tx, &reservations).await?;
				lifecycle::record_capture(tx, rows, checkpoint, &capture, bytes).await?;
				preservation::captured(tx, rows, checkpoint, &hash, &capture).await?;
				rows.layer.restore_bytes = Some(i64::try_from(bytes).unwrap_or(i64::MAX));
				if matches!(checkpoint, CheckpointKey::Stint(_)) {
					rows.layer.stint_delta = Some(hash);
				}
				TaskLayer::objects()
					.save_with_executor(&mut **tx, &rows.layer)
					.await
					.map_err(DbError::from)?;
				return Ok(Answered {
					released: false,
					fold: false,
					promoted: true,
					materialize,
				});
			}
		}
	}
	Ok(Answered::default())
}

/// What an applied answer leaves to do after its transaction commits.
#[derive(Default)]
struct Answered {
	/// The reducer returned the reservation of capacity: wake capacity
	/// waiters.
	released: bool,
	/// A newly recorded volume claim can unblock a waiting Fold.
	fold: bool,
	/// The snapshot's staging reservation was promoted.
	promoted: bool,
	/// The step queued a Checkpoint Tree materialization: wake the
	/// Materializer.
	materialize: bool,
}

fn materializes(applied: &lifecycle::Applied) -> bool {
	applied.step.commands.iter().any(Command::materializes)
}

/// What a command needs from the database, read without the Space lock.
struct Current {
	layer: TaskLayer,
	pod: Option<TaskPod>,
	slot: Slot,
	version: Option<SpaceBaseVersion>,
}

async fn current(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	layer: Uuid,
) -> Result<Option<Current>> {
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let mut checkpoints = crate::apps::execution::models::task_pods::LayerCheckpoint::objects()
		.filter(
			crate::apps::execution::models::task_pods::LayerCheckpoint::field_layer_id()
				.eq(layer.id),
		)
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	checkpoints.sort_by_key(|c| c.position);
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	let rows = lifecycle::Rows {
		layer,
		pod,
		checkpoints,
		template: None,
	};
	let slot = lifecycle::slot_of(&rows)?;
	Ok(Some(Current {
		layer: rows.layer,
		pod: rows.pod,
		slot,
		version,
	}))
}

/// The placement a Runner call carries: the generations it is about and
/// the placement and capacity the server holds now (#1716a).
fn placement(
	current: &Current,
	pod_generation: Option<NonZeroU64>,
) -> Result<Option<TaskPlacement>> {
	let (Some(pod), Some(version)) = (&current.pod, &current.version) else {
		return Ok(None);
	};
	let mut placement = to_binding(pod, &current.layer, version.clone())?;
	if let Some(generation) = pod_generation {
		placement.fence.pod_generation = generation;
	}
	Ok(Some(placement))
}

/// The Runner could not be reached: the call proved nothing.
fn unreachable(error: &ExecutionPodError) -> bool {
	matches!(error, ExecutionPodError::Transport(_))
}

fn refused(error: &ExecutionPodError, code: ExecutionPodErrorCode) -> bool {
	matches!(error, ExecutionPodError::Remote { code: c, .. } if *c == code)
}

async fn run_layer_with_outside(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	row: &TaskLayerCommand,
	layer_id: Uuid,
	command: &Command,
) -> Result<Outcome> {
	// The two commands of a pinned Stint can be claimed by different
	// workers. Read the placement only after its idle stop has committed.
	if matches!(
		command,
		Command::TakeSnapshot {
			checkpoint: CheckpointKey::Copy(_),
			..
		}
	) {
		let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
		let commands = TaskLayerCommand::objects()
			.filter(TaskLayerCommand::field_layer_id().eq(Some(layer_id)))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?;
		tx.commit().await?;
		for pending in commands {
			if let Command::IdleStop { .. } = serde_json::from_value(pending.command.0)? {
				return Ok(Outcome::Repeat(chrono::Duration::zero()));
			}
		}
	}
	let Some(current) = current(outside, store, layer_id).await? else {
		return Ok(Outcome::Obsolete);
	};
	let slot = &current.slot;
	let pod = slot.pod.as_ref();
	let repeat = Outcome::Repeat(backoff(row.attempts));
	match command {
		Command::EnsurePod {
			pod_generation,
			task_generation,
			claim_uid,
			restore,
			fresh,
		} => {
			if !pod.is_some_and(|p| {
				p.generation == *pod_generation && p.state == PodState::Provisioning
			}) {
				return Ok(Outcome::Obsolete);
			}
			let Some(placement) = placement(&current, None)? else {
				return Ok(Outcome::Obsolete);
			};
			let body = aidash_application::ports::capabilities::runner::ensure_pod(
				serde_json::to_value(ensure_settings(outside, store, &current, &placement).await?)?,
				*pod_generation,
				*task_generation,
				claim_uid.as_deref(),
				restore.as_deref(),
				*fresh,
			)?;
			let runner = bound_runner(store, &current.layer.tenant, placement).await?;
			match runner.ensure_at_placement(outside, &body).await {
				Ok(reply) => {
					let claim_uid = reply
						.get("claim_uid")
						.and_then(serde_json::Value::as_str)
						.filter(|uid| !uid.is_empty())
						.map(str::to_owned);
					Ok(Outcome::Answered(Some(Answer::Ensured(
						layer_id,
						*pod_generation,
						*task_generation,
						claim_uid,
					))))
				}
				Err(error)
					if refused(&error, ExecutionPodErrorCode::LayerGone) && claim_uid.is_some() =>
				{
					// The claim the Pod must mount does not exist: the volume
					// is gone, and no blank one replaces it.
					Ok(Outcome::Answered(Some(volume_gone(
						&current,
						claim_uid.clone(),
						*task_generation,
					))))
				}
				// A refusal names no answer: the Runner may still see an older
				// generation's Pod, so the call repeats until the server's
				// slot moves on and drops it.
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Pod ensure repeats");
					// A worker asks for the Pod itself only once the volume has
					// a claim. Before that, this is the only place that hears
					// the refusal, so whoever waits learns it from here.
					match error {
						ExecutionPodError::Remote {
							code: code @ ExecutionPodErrorCode::AdmissionFailed,
							message,
							..
						} if claim_uid.is_none() => {
							operations::pods::refuse_prepared(
								outside,
								store,
								current.layer.task_id,
								code,
								&message,
							)
							.await?;
							Ok(repeat)
						}
						ExecutionPodError::Remote { code, message, .. }
							if claim_uid.is_none() && code.wait_class().needs_person() =>
						{
							Ok(Outcome::Refused(
								backoff(row.attempts),
								Refusal {
									code: code.to_string(),
									message,
								},
							))
						}
						_ => Ok(repeat),
					}
				}
			}
		}
		Command::StopPod { pod_generation } | Command::DeletePod { pod_generation } => {
			let stop = matches!(command, Command::StopPod { .. });
			let current_generation = pod
				.is_some_and(|p| p.generation == *pod_generation && p.state == PodState::Draining);
			let retiring = pod.is_some_and(|p| {
				p.retiring
					.iter()
					.any(|old| old.generation == *pod_generation)
			});
			if !(current_generation || retiring) {
				return Ok(Outcome::Obsolete);
			}
			let Some(placement) = placement(&current, Some(*pod_generation))? else {
				return Ok(Outcome::Obsolete);
			};
			let path = if stop {
				"/v2/pods/stop"
			} else {
				"/v2/pods/delete"
			};
			let body = aidash_application::ports::capabilities::runner::pod_lifecycle(
				current.layer.scratch_space_id,
				*pod_generation,
			);
			let runner = crate::bootstrap::operation_runner(store)?;
			match runner
				.lifecycle_call(outside, path, &body, &placement)
				.await
			{
				// No Pod of that generation exists: it is gone (contract).
				Ok(reply) if reply["gone"] == true => {
					let uid = pod
						.and_then(|p| {
							p.retiring
								.iter()
								.find(|old| old.generation == *pod_generation)
								.and_then(|old| old.uid.clone())
								.or_else(|| p.uid.clone())
						})
						.unwrap_or_default();
					let reason = if stop {
						PodEndReason::Stopped
					} else {
						PodEndReason::Lost
					};
					Ok(Outcome::Answered(Some(Answer::Layer(
						layer_id,
						Event::Observed(Observation {
							pod_id: pod.map(|p| p.id),
							task_layer_id: Some(layer_id),
							pod_generation: Some(*pod_generation),
							task_generation: Some(slot.layer.task_generation),
							observed_at: Utc::now(),
							kind: ObservationKind::PodGone { uid, reason },
						}),
					))))
				}
				// Still stopping: ask again until the Runner shows it gone.
				Ok(_) => Ok(Outcome::Repeat(chrono::Duration::seconds(5))),
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Pod stop repeats");
					Ok(repeat)
				}
			}
		}
		Command::IdleStop { pod_generation } => {
			if !slot.can_stop_idle(*pod_generation) {
				return Ok(Outcome::Obsolete);
			}
			let task_generation = slot.layer.task_generation;
			let Some(placement) = placement(&current, Some(*pod_generation))? else {
				return Ok(Outcome::Obsolete);
			};
			let runner = crate::bootstrap::operation_runner(store)?;
			match runner.quiesce_layer(outside, &placement).await {
				// Under ADR 0278, quiescing freezes command admission on the idle
				// live Pod without deleting its ephemeral volume. Transitioning
				// to Wait drives the pre-stop checkpoint guard (Final snapshot
				// from the live Pod -> StopPod -> DeleteVolume -> Stowed) so the
				// next Stint rebases from the saved Checkpoint Tree. Fence the
				// answer to the checked Pod and Task generations so a successor
				// started during the call is never stowed.
				Ok(true) => Ok(Outcome::Answered(Some(Answer::IdleStopped {
					layer: layer_id,
					pod_generation: *pod_generation,
					task_generation,
				}))),
				Ok(false) => Ok(Outcome::Answered(None)),
				Err(error) if refused(&error, ExecutionPodErrorCode::StaleGeneration) => {
					Ok(Outcome::Obsolete)
				}
				Err(error) if refused(&error, ExecutionPodErrorCode::LayerGone) => {
					Ok(Outcome::Answered(Some(volume_gone(
						&current,
						slot.layer.claim_uid.clone(),
						slot.layer.task_generation,
					))))
				}
				Err(error) => {
					// This Stint already pinned. A later Stint can ask again.
					tracing::debug!(%error, layer_id = %layer_id, "Task Pod idle stop deferred to next Stint");
					Ok(Outcome::Answered(None))
				}
			}
		}
		Command::TakeSnapshot {
			checkpoint,
			task_generation,
		} => {
			if !slot.can_snapshot(*checkpoint, *task_generation) {
				return Ok(Outcome::Obsolete);
			}
			let Some(placement) = placement(&current, None)? else {
				return Ok(Outcome::Obsolete);
			};
			preservation::pin_inputs(outside, store, &current.layer, placement.fence).await?;
			let capture = lifecycle::Capture::of(&current.layer, *task_generation);
			let body = aidash_application::ports::capabilities::runner::layer_snapshot(
				checkpoint,
				slot.layer.claim_uid.as_deref(),
				*task_generation,
				capture.base,
				capture.inherited,
			);
			let runner = crate::bootstrap::operation_runner(store)?;
			let failed = |counted| {
				Outcome::Answered(Some(Answer::Layer(
					layer_id,
					Event::SaveFailed {
						task_generation: *task_generation,
						checkpoint: *checkpoint,
						counted,
					},
				)))
			};
			// Two-phase publication (ADR 0255 §1b): read the archive, stage it,
			// reserve its digest and publish it to the reserved generation on
			// one isolated task root that lends the token; the answer's
			// transaction promotes it.
			let staged = stage_snapshot(
				store,
				runner,
				body,
				placement,
				current.layer.tenant.clone(),
				layer_id,
			)
			.await?;
			let (digest, bytes, reservations) = match staged {
				SnapshotStaging::Ready {
					digest,
					bytes,
					reservations,
				} => (digest, bytes, reservations),
				SnapshotStaging::Refused(error)
					if refused(&error, ExecutionPodErrorCode::LayerGone) =>
				{
					return Ok(Outcome::Answered(Some(volume_gone(
						&current,
						slot.layer.claim_uid.clone(),
						*task_generation,
					))));
				}
				// Another generation's Pod of this row still lives on the
				// Runner's side; it goes before the snapshot can be taken, so
				// the refusal is not the Layer's failure.
				SnapshotStaging::Refused(error)
					if refused(&error, ExecutionPodErrorCode::StaleGeneration) =>
				{
					return Ok(failed(false));
				}
				SnapshotStaging::Refused(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot failed");
					return Ok(failed(!unreachable(&error)));
				}
				SnapshotStaging::Failed => return Ok(failed(true)),
				SnapshotStaging::Deferred => return Ok(Outcome::Repeat(backoff(row.attempts))),
			};
			Ok(Outcome::Answered(Some(Answer::Snapshot {
				task_generation: *task_generation,
				layer: layer_id,
				checkpoint: *checkpoint,
				digest,
				bytes,
				reservations,
				capture,
			})))
		}
		Command::DeleteVolume { claim_uid } => {
			let issued = lifecycle::deletion_generation(row);
			if !slot.layer.has_volume
				|| slot.layer.state != LayerState::Releasing
				|| *claim_uid != slot.layer.claim_uid
				|| issued != Some(slot.layer.task_generation.get())
			{
				return Ok(Outcome::Obsolete);
			}
			let Some(placement) = placement(&current, None)? else {
				return Ok(Outcome::Obsolete);
			};
			let body = aidash_application::ports::capabilities::runner::layer_release(
				current.layer.scratch_space_id,
				claim_uid.as_deref(),
				slot.layer.task_generation,
			);
			let runner = crate::bootstrap::operation_runner(store)?;
			match runner
				.lifecycle_call(outside, "/v2/layer/release", &body, &placement)
				.await
			{
				// Deleted or absent: the volume is gone, as the server named it.
				Ok(_) => Ok(Outcome::Answered(Some(volume_gone(
					&current,
					claim_uid.clone(),
					slot.layer.task_generation,
				)))),
				Err(error) if refused(&error, ExecutionPodErrorCode::LayerGone) => {
					Ok(Outcome::Answered(Some(volume_gone(
						&current,
						claim_uid.clone(),
						slot.layer.task_generation,
					))))
				}
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer volume deletion repeats");
					Ok(repeat)
				}
			}
		}
		Command::ExpandVolume { target } => {
			if !(slot.storage.state == StorageState::Growing
				&& slot.storage.target == Some(*target))
			{
				return Ok(Outcome::Obsolete);
			}
			let (Some(pod), Some(claim), Some(pool)) = (
				&current.pod,
				&current.layer.claim_uid,
				&current.layer.storage_pool,
			) else {
				return Ok(Outcome::Repeat(chrono::Duration::seconds(30)));
			};
			let previous = current.layer.storage_bytes - current.layer.pending_bytes.unwrap_or(0);
			let body = aidash_application::ports::capabilities::runner::expand_volume(
				pod.id,
				pod.generation,
				layer_id,
				claim,
				pool,
				*target,
			);
			use aidash_application::ports::capabilities::runner::RunnerTransport as _;
			let runner = crate::bootstrap::operation_runner(store)?;
			let answer = runner
				.request(outside, "POST", "/v3/task-pods/expand", Some(&body))
				.await;
			match answer {
				// Only a definitive refusal of this exact request releases
				// the increase; a lost reply or a resize in progress keeps it.
				Ok(answer)
					if answer["rejected"] == true
						&& answer["claim_uid"] == json!(claim)
						&& answer["target_bytes"] == json!(target)
						&& answer["requested_bytes"] == json!(previous)
						&& answer["provisioned_bytes"]
							.as_i64()
							.is_some_and(|v| v <= previous) =>
				{
					Ok(Outcome::Answered(Some(Answer::Layer(
						layer_id,
						Event::GrowthRefused,
					))))
				}
				// The resize is under way; its answer is the volume growing,
				// seen by the storage reconciliation (`VolumeResized`).
				_ => Ok(Outcome::Repeat(chrono::Duration::seconds(30))),
			}
		}
		Command::VerifyCopy { checkpoint, digest } => {
			if slot.layer.state != LayerState::Recovering {
				return Ok(Outcome::Obsolete);
			}
			let present = match digest.parse::<Digest>() {
				Ok(digest) => {
					let tenant = current.layer.tenant.clone();
					let (inspected, present) = inspect_copy(store, tenant.clone(), digest).await?;
					if !present {
						return Ok(Outcome::CopyLost(CopyLost {
							layer: layer_id,
							tenant,
							checkpoint: *checkpoint,
							digest,
							inspected,
						}));
					}
					true
				}
				Err(_) => false,
			};
			Ok(Outcome::Answered(Some(Answer::Layer(
				layer_id,
				Event::CopyChecked {
					checkpoint: *checkpoint,
					present,
				},
			))))
		}
		// Never here: `run_due` selects lifecycle commands only. Repeat rather
		// than forget, so a checkpoint's tree is never dropped.
		Command::MaterializeCheckpoint { .. } => Ok(Outcome::Repeat(backoff(row.attempts))),
		// Server-only commands run inside `lifecycle::apply`.
		_ => Ok(Outcome::Obsolete),
	}
}

/// The generation the digest's catalogue row names, and whether the store
/// still holds it. Another generation is no proof: nothing protects it.
async fn inspect_copy(
	store: &Store,
	tenant: String,
	digest: Digest,
) -> Result<(Option<StorageGeneration>, bool)> {
	let blobs = store.capabilities.blob_store().await?;
	let pool = store.control_pool.clone();
	crate::database::provider_io::blob_io_beside_siblings(move |outside| {
		Box::pin(async move {
			let scope = TenancyScope::tenant(&tenant)?;
			let hash = digest.to_string();
			let row = pool
				.scoped_with(outside, &scope, async |tx| {
					blob_fencing::catalogued(tx, &tenant, &hash).await
				})
				.await?;
			let Some((_, generation)) = row else {
				return Ok((None, false));
			};
			let present = blobs
				.exists_generation(outside, &tenant, digest, generation)
				.await?;
			Ok((Some(generation), present))
		})
	})
	.await
}

/// What staging a snapshot stream left for the command.
enum SnapshotStaging {
	/// Published to (or pinned at) a reserved generation; the answer
	/// promotes the reservations.
	Ready {
		digest: Digest,
		bytes: u64,
		reservations: staging::Reservations,
	},
	/// The Runner took no snapshot.
	Refused(ExecutionPodError),
	/// Staging, publication or verification failed: the save failed.
	Failed,
	/// A retryable refusal (a deleting marker, a full Tenant, a lost
	/// reservation): the command repeats later.
	Deferred,
}

/// Stage the Layer's archive, reserve its digest and publish it to the reserved
/// generation, all outside any transaction on one isolated task root. The
/// outbox runs sibling commands on its own task, so it never holds a token.
async fn stage_snapshot(
	store: &Store,
	runner: aidash_integrations::runner::RunnerHttp,
	body: serde_json::Value,
	placement: TaskPlacement,
	tenant: String,
	layer_id: Uuid,
) -> Result<SnapshotStaging> {
	let runtime = store.capabilities.clone();
	let pool = store.control_pool.clone();
	crate::database::provider_io::blob_io_beside_siblings(move |outside| {
		Box::pin(async move {
			let stream = match runner.snapshot_stream(outside, &body, &placement).await {
				Ok(stream) => stream,
				Err(error) => return Ok(SnapshotStaging::Refused(error)),
			};
			// Only now: a Runner that lost the Layer says so even while the
			// blob store cannot open.
			let blobs = runtime.blob_store().await?;
			let staged = match stream.stage_into(blobs.as_ref(), &tenant).await {
				Ok(staged) => staged,
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot upload failed");
					return Ok(SnapshotStaging::Failed);
				}
			};
			let (digest, bytes) = (staged.digest(), staged.size());
			let reserved = staging::reserve(
				&runtime,
				&pool, outside,
				&tenant,
				staging::Purpose::Snapshot,
				layer_id,
				&[staging::Planned {
					digest,
					size: bytes,
				}],
				&Default::default(),
			)
			.await;
			let mut reservations = match reserved {
				Ok(reservations) => reservations,
				Err(error) => {
					discard_staged(blobs.as_ref(), outside, staged).await;
					if error.retryable() {
						tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot reservation deferred");
						return Ok(SnapshotStaging::Deferred);
					}
					if matches!(error, staging::StagingError::Integrity) {
						return Ok(SnapshotStaging::Failed);
					}
					return Err(error.into());
				}
			};
			let reserved = reservations
				.get(digest)
				.cloned()
				.ok_or_else(|| Error::Internal("the snapshot's reservation is missing".into()))?;
			let mut generation = reserved.generation;
			let renewal = staging::Renewal::start(&pool, outside, &reservations);
			if !reserved.upload {
				// Already catalogued: the reservation pins it. The last volume
				// may be deleted once this snapshot is saved, so a catalogue
				// row alone does not prove the copy (ADR 0180), and neither
				// does another generation, which nothing protects. While the
				// pin holds, nothing collects the catalogued one.
				let present = blobs
					.exists_generation(outside, &tenant, digest, generation)
					.await;
				let gone = match present {
					Ok(true) => {
						renewal.finish().await;
						discard_staged(blobs.as_ref(), outside, staged).await;
						return Ok(SnapshotStaging::Ready {
							digest,
							bytes,
							reservations,
						});
					}
					// Its bytes are gone: store them again from this stream.
					Ok(false) => {
						tracing::warn!(layer_id = %layer_id, %digest, "a catalogued snapshot lost its bytes; storing it again");
						staging::repair(&pool, outside, &mut reservations, digest)
							.await
							.map(|repair| generation = repair)
					}
					Err(error) => Err(error.into()),
				};
				if let Err(error) = gone {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot check failed");
					renewal.finish().await;
					discard_staged(blobs.as_ref(), outside, staged).await;
					staging::abandon(&pool, outside, &reservations).await?;
					return Ok(if error.retryable() {
						SnapshotStaging::Deferred
					} else {
						SnapshotStaging::Failed
					});
				}
			}
			// An object already at the reserved generation is not catalogued
			// yet, so read it back before promote may vouch for it (ADR 0255
			// §1c, the `store_verified` guarantee).
			let proven = match blobs.publish_staged(outside, staged, generation).await {
				Ok(PutResult::Inserted) => Ok(true),
				Ok(PutResult::AlreadyPresent) => {
					blobs
						.verify_generation(outside, &tenant, digest, generation, bytes)
						.await
				}
				Err(error) => Err(error),
			};
			renewal.finish().await;
			match proven {
				Ok(true) => {
					if reserved.upload {
						reservations.record(digest, generation)?;
					} else {
						reservations.record_repair(digest)?;
					}
					Ok(SnapshotStaging::Ready {
						digest,
						bytes,
						reservations,
					})
				}
				Ok(false) => {
					// Reported present, then gone: the bytes this reservation
					// protects are lost. Take the snapshot again.
					staging::abandon(&pool, outside, &reservations).await?;
					tracing::debug!(layer_id = %layer_id, "Task Layer snapshot generation vanished");
					Ok(SnapshotStaging::Deferred)
				}
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot publication failed");
					staging::abandon(&pool, outside, &reservations).await?;
					Ok(SnapshotStaging::Failed)
				}
			}
		})
	})
	.await
}

/// Remove a staged snapshot that will not be published. A failure leaves the
/// temporary object to the store's lifecycle cleanup and Tenant purge.
async fn discard_staged(blobs: &dyn BlobStore, outside: &mut OutsideTx, staged: StagedBlob) {
	if let Err(error) = blobs.abort_staged(outside, staged).await {
		tracing::warn!(%error, "staged snapshot cleanup failed");
	}
}

/// Expire reservations nothing took over, on an isolated task root: the
/// outbox's own task carries sibling commands' transactions. A refusal (a
/// busy lock in a sweep pass) leaves them to lapse at their lease, so the
/// settled command's follow-up work still runs.
async fn abandon_isolated(
	store: &Store,
	row: &TaskLayerCommand,
	reservations: staging::Reservations,
) {
	let pool = store.control_pool.clone();
	if let Err(error) = crate::database::provider_io::blob_io_beside_siblings(move |outside| {
		Box::pin(async move { staging::abandon(&pool, outside, &reservations).await })
	})
	.await
	{
		tracing::warn!(%error, command = %row.id, "Task Layer snapshot reservation left to lapse");
	}
}

fn volume_gone(
	current: &Current,
	claim_uid: Option<String>,
	task_generation: NonZeroU64,
) -> Answer {
	Answer::Layer(
		current.layer.id,
		Event::Observed(Observation {
			pod_id: current.pod.as_ref().map(|p| p.id),
			task_layer_id: Some(current.layer.id),
			pod_generation: None,
			task_generation: Some(task_generation),
			observed_at: Utc::now(),
			kind: ObservationKind::VolumeGone { claim_uid },
		}),
	)
}

/// The Scratch Space settings an `EnsurePod` carries, with the placement and
/// capacity from the database.
async fn ensure_settings(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	current: &Current,
	placement: &TaskPlacement,
) -> Result<ExecutionPodSettings> {
	let tenant = &current.layer.tenant;
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let space = crate::apps::workspaces::repositories::scratch::hold_for_use(
		&mut **tx,
		tenant,
		current.layer.scratch_space_id,
	)
	.await?
	.ok_or_else(|| Error::NotFound("Scratch Space".into()))?;
	tx.commit().await?;
	let policy = &store
		.in_process
		.get()
		.ok_or_else(|| Error::Conflict("no execution policy".into()))?
		.config
		.scratch_policy;
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or_else(|| Error::Conflict("Runner unavailable".into()))?
		.image;
	let mut settings = crate::apps::execution::services::execution_pod_command::pod_settings(
		&space, tenant, policy, image,
	)?;
	if let Some(reservation) = placement.reservation {
		settings.task_reservation = reservation;
	}
	if current.layer.judgment_source.is_some() {
		settings.docker_enabled = false;
		settings.command_slots = 1;
	}
	settings.use_task_placement(placement);
	Ok(settings)
}

/// A Warm Pod's commands go through the pool route: it has no Task, so the
/// `/v3/tasks/{task}/` routes cannot address it.
async fn run_warm(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	row: &TaskLayerCommand,
	command: &Command,
) -> Result<Outcome> {
	use aidash_application::ports::capabilities::runner::RunnerTransport as _;
	let Some(pod_id) = row.pod_id else {
		return Ok(Outcome::Obsolete);
	};
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let found = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.filter(TaskPod::field_layer_id().is_null())
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	let Some(found) = found else {
		return Ok(Outcome::Obsolete);
	};
	let pod = lifecycle::pod_of(&found)?;
	let runner = crate::bootstrap::operation_runner(store)?;
	match command {
		Command::EnsurePod { pod_generation, .. } => {
			if pod.generation != *pod_generation || pod.state != PodState::Provisioning {
				return Ok(Outcome::Obsolete);
			}
			let Some(mut settings) =
				pool::warm_settings(outside, store, &found.tenant, found.scratch_space_id).await?
			else {
				return Ok(Outcome::Repeat(chrono::Duration::seconds(30)));
			};
			settings.use_task_capacity(recorded_capacity(&found));
			if let Some(reservation) = recorded_reservation(&found) {
				settings.task_reservation = reservation;
			}
			let body = aidash_application::ports::capabilities::runner::warm_pod(
				pod_id,
				found.generation,
				found.scratch_space_id,
				&settings,
			);
			match runner
				.request(outside, "POST", "/v3/task-pool/reconcile", Some(&body))
				.await
			{
				Ok(_) => Ok(Outcome::Answered(Some(Answer::WarmEnsured(
					pod_id,
					*pod_generation,
				)))),
				Err(_) => Ok(Outcome::Repeat(backoff(row.attempts))),
			}
		}
		Command::StopPod { pod_generation } | Command::DeletePod { pod_generation } => {
			let current = pod.generation == *pod_generation && pod.state.live();
			let retiring = pod
				.retiring
				.iter()
				.any(|old| old.generation == *pod_generation);
			if !(current || retiring) {
				return Ok(Outcome::Obsolete);
			}
			let body = aidash_application::ports::capabilities::runner::retire_warm_pod(
				pod_id,
				pod_generation,
				found.scratch_space_id,
			);
			match runner
				.request(outside, "POST", "/v3/task-pool/reconcile", Some(&body))
				.await
			{
				Ok(reply) if reply["retired"] == true => {
					let reason = if matches!(command, Command::StopPod { .. }) {
						PodEndReason::Stopped
					} else {
						PodEndReason::Lost
					};
					Ok(Outcome::Answered(Some(Answer::Warm(
						pod_id,
						Some(*pod_generation),
						ObservationKind::PodGone {
							uid: found.uid.clone().unwrap_or_default(),
							reason,
						},
					))))
				}
				_ => Ok(Outcome::Repeat(backoff(row.attempts))),
			}
		}
		// A Warm Pod has no checkpoint; `run_due` never selects one anyway.
		Command::MaterializeCheckpoint { .. } => Ok(Outcome::Repeat(backoff(row.attempts))),
		_ => Ok(Outcome::Obsolete),
	}
}
