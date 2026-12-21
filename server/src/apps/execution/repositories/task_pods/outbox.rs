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
use crate::database::sweep;
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode,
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
	/// The slot moved on: nobody waits for an answer any more.
	Obsolete,
}

/// An answer for the seam.
enum Answer {
	Ensured(Uuid, NonZeroU64),
	WarmEnsured(Uuid, NonZeroU64),
	Layer(Uuid, Event),
	Warm(Uuid, Option<NonZeroU64>, ObservationKind),
	Snapshot {
		layer: Uuid,
		task_generation: NonZeroU64,
		checkpoint: CheckpointKey,
		digest: Digest,
		bytes: u64,
	},
}

/// Commands run at once, so a long snapshot does not hold up a Pod start.
const PARALLEL: usize = 8;

/// Run the commands that are due.
pub(crate) async fn run(store: &Store) -> Result<()> {
	run_due(store, None).await
}

/// Run the due commands of one Layer now, for a caller that waits on them.
pub(crate) async fn run_layer_now(store: &Store, layer: Uuid) -> Result<()> {
	run_due(store, Some(layer)).await
}

struct Claim {
	row: TaskLayerCommand,
	previous_due: DateTime<Utc>,
	previous_attempts: i32,
}

async fn run_due(store: &Store, layer: Option<Uuid>) -> Result<()> {
	use futures_util::{StreamExt as _, stream};
	let _pass = sweep::Pass::start("layer_outbox");
	let mut due = Query::select();
	due.from_as("execution_task_layer_commands", "c")
		.and_where(Expr::col("next_attempt_at").lte(Expr::value(Utc::now())));
	if let Some(layer) = layer {
		due.and_where(Expr::col("layer_id").eq(Expr::value(layer)));
	}
	let mut after = None;
	let mut claims = Vec::new();
	let mut result = Ok(());
	loop {
		let candidates =
			match events::page(store, due.clone(), "next_attempt_at", "id", after).await {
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
			match sweep::attempt("layer_claim", item.id, claim(store, item)).await {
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
	let results: Vec<_> = stream::iter(claims)
		.map(|claim| async move {
			let id = claim.row.id;
			sweep::attempt("layer_command", id, async {
				let result = execute(store, &claim.row).await;
				if result.as_ref().is_err_and(sweep::busy) {
					// The call is over. A live worker can release its own
					// lease early; crash recovery still has the full lease.
					restore_due(store, &claim).await?;
				}
				result
			})
			.await
		})
		.buffer_unordered(PARALLEL)
		.collect()
		.await;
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
	Ok(TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_id().eq(id))
		.select_for_update()
		.nowait()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop())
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
async fn claim(store: &Store, item: events::Candidate) -> Result<Option<Claim>> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let Some(mut row) = lock_command(&mut *tx, item.id).await? else {
		return Ok(None);
	};
	if row.next_attempt_at != item.at {
		return Ok(None);
	}
	let command: Command = serde_json::from_value(row.command.0.clone())?;
	if let Some(layer) = row.layer_id {
		let rows = lifecycle::load(&mut tx, layer).await?;
		if matches!(command, Command::DeleteVolume { .. })
			&& lifecycle::deletion_generation(&row).is_none()
		{
			// Queued before deletions named their issuer: never send it, or
			// a hand-over could let it delete the successor's volume.
			let now = lifecycle::clock(Utc::now());
			lifecycle::reissue_unbound_deletion(&mut *tx, rows.as_ref(), &row, now).await?;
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
				&& snapshot_head(&mut *tx, &slot).await? != Some(row.id)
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
		.save_with_executor(&mut *tx, &row)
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

async fn restore_due(store: &Store, claim: &Claim) -> Result<()> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	if let Some(mut row) = owned(&mut *tx, &claim.row).await? {
		row.next_attempt_at = claim.previous_due;
		row.attempts = claim.previous_attempts;
		TaskLayerCommand::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.map_err(DbError::from)?;
	}
	tx.commit().await?;
	Ok(())
}

async fn execute(store: &Store, row: &TaskLayerCommand) -> Result<()> {
	let command: Command = serde_json::from_value(row.command.0.clone())?;
	let outcome = match row.layer_id {
		Some(layer) => run_layer(store, row, layer, &command).await,
		None => run_warm(store, row, &command).await,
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
	let mut fold_layer = None;
	let mut poll = false;
	let mut released = false;

	let mut tx = store.control_pool.begin(&scope()).await?;
	let Some(mut current) = owned(&mut *tx, row).await? else {
		// A late answer must not complete another worker's delivery.
		return Ok(());
	};
	match outcome {
		Outcome::Answered(answer) => {
			if let Some(answer) = answer {
				if let Answer::Snapshot { layer, .. } = &answer {
					fold_layer = Some(*layer);
				}
				poll = matches!(&answer, Answer::Ensured(..) | Answer::WarmEnsured(..));
				released = answer_with(store, &mut tx, answer).await?;
			}
			forget(&mut tx, row.id).await?;
		}
		Outcome::Obsolete => forget(&mut tx, row.id).await?,
		Outcome::Repeat(after) => {
			current.next_attempt_at = Utc::now() + after;
			TaskLayerCommand::objects()
				.save_with_executor(&mut *tx, &current)
				.await
				.map_err(DbError::from)?;
		}
	}
	tx.commit().await?;
	if released {
		cluster::invalidate(store);
		wait_release::notify();
	}
	if poll {
		super::observations::wake();
	}
	if let Some(layer) = fold_layer {
		super::fold::complete_pending(store, layer).await?;
	}
	Ok(())
}

async fn forget(tx: &mut crate::database::native::Transaction, id: Uuid) -> Result<()> {
	TaskLayerCommand::objects()
		.delete_with_executor(&mut **tx, id)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// Apply an answer through the seam. A committed snapshot is registered as a
/// Tenant blob, with its capture provenance, in the transaction that records
/// `snapshot_uploaded`.
/// Wake capacity waiters only after the reducer actually returned the
/// reservation and its transaction committed.
async fn answer_with(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	answer: Answer,
) -> Result<bool> {
	let now = Utc::now();
	match answer {
		Answer::Ensured(layer, generation) => {
			lifecycle::record_ensured(tx, layer, generation, now).await?
		}
		Answer::WarmEnsured(pod, generation) => {
			lifecycle::record_warm_ensured(tx, pod, generation, now).await?
		}
		Answer::Layer(layer, event) => {
			return Ok(lifecycle::apply(tx, layer, &event, now)
				.await?
				.is_some_and(|applied| {
					applied.step.commands.contains(&Command::ReturnReservation)
				}));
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
		} => {
			let Some(rows) = lifecycle::load(tx, layer).await? else {
				return Ok(false);
			};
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
				let rows = &mut applied.rows;
				bases::register_content(store, tx, &rows.layer.tenant, digest, bytes).await?;
				preservation::captured(tx, rows, checkpoint, &hash).await?;
				rows.layer.restore_bytes = Some(i64::try_from(bytes).unwrap_or(i64::MAX));
				if matches!(checkpoint, CheckpointKey::Stint(_)) {
					rows.layer.stint_delta = Some(hash);
				}
				TaskLayer::objects()
					.save_with_executor(&mut **tx, &rows.layer)
					.await
					.map_err(DbError::from)?;
			}
		}
	}
	Ok(false)
}

/// What a command needs from the database, read without the Space lock.
struct Current {
	layer: TaskLayer,
	pod: Option<TaskPod>,
	slot: Slot,
	version: Option<SpaceBaseVersion>,
}

async fn current(store: &Store, layer: Uuid) -> Result<Option<Current>> {
	let mut tx = store.control_pool.begin(&scope()).await?;
	let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let mut checkpoints = crate::apps::execution::models::task_pods::LayerCheckpoint::objects()
		.filter(
			crate::apps::execution::models::task_pods::LayerCheckpoint::field_layer_id()
				.eq(layer.id),
		)
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	checkpoints.sort_by_key(|c| c.position);
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(&mut *tx)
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

async fn run_layer(
	store: &Store,
	row: &TaskLayerCommand,
	layer_id: Uuid,
	command: &Command,
) -> Result<Outcome> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| run_layer_with_outside(store, outside, row, layer_id, command).await,
	))
	.await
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
		let mut tx = store.control_pool.begin(&scope()).await?;
		let commands = TaskLayerCommand::objects()
			.filter(TaskLayerCommand::field_layer_id().eq(Some(layer_id)))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?;
		tx.commit().await?;
		for pending in commands {
			if let Command::IdleStop { .. } = serde_json::from_value(pending.command.0)? {
				return Ok(Outcome::Repeat(chrono::Duration::zero()));
			}
		}
	}
	let Some(current) = current(store, layer_id).await? else {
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
			let mut body =
				serde_json::to_value(ensure_settings(store, &current, &placement).await?)?;
			let fields = body
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("invalid Task Pod settings".into()))?;
			fields.insert("pod_generation".into(), json!(pod_generation));
			fields.insert("task_generation".into(), json!(task_generation));
			fields.insert("claim_uid".into(), json!(claim_uid));
			fields.insert("restore".into(), json!(restore));
			fields.insert("fresh".into(), json!(fresh));
			let runner = bound_runner(store, &current.layer.tenant, placement).await?;
			match runner.ensure_at_placement(outside, &body).await {
				Ok(_) => Ok(Outcome::Answered(Some(Answer::Ensured(
					layer_id,
					*pod_generation,
				)))),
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
					Ok(repeat)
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
			let body = json!({
				"scratch_space_id": current.layer.scratch_space_id,
				"pod_generation": pod_generation,
			});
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
			let Some(placement) = placement(&current, Some(*pod_generation))? else {
				return Ok(Outcome::Obsolete);
			};
			let runner = crate::bootstrap::operation_runner(store)?;
			match runner.quiesce_layer(outside, &placement).await {
				Ok(true) => Ok(Outcome::Answered(Some(Answer::Layer(
					layer_id,
					Event::Observed(Observation {
						pod_id: pod.map(|p| p.id),
						task_layer_id: Some(layer_id),
						pod_generation: Some(*pod_generation),
						task_generation: Some(slot.layer.task_generation),
						observed_at: Utc::now(),
						kind: ObservationKind::PodGone {
							uid: pod.and_then(|p| p.uid.clone()).unwrap_or_default(),
							reason: PodEndReason::Stopped,
						},
					}),
				)))),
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
			preservation::pin_inputs(store, &current.layer, placement.fence).await?;
			// The Runner names a non-final reader by UUID. Only the server
			// distinguishes on-demand copies from real Stints.
			let wire_checkpoint = match checkpoint {
				CheckpointKey::Copy(id) => json!({ "of": "stint", "id": id }),
				_ => json!(checkpoint),
			};
			let body = json!({
				"checkpoint": wire_checkpoint,
				"task_generation": task_generation,
				"versions": {
					"base": current.layer.base_version_id,
					"inherited": current.layer.inherited_version_id,
				},
			});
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
			let stream = match runner.snapshot_stream(outside, &body, &placement).await {
				Ok(stream) => stream,
				Err(error) if refused(&error, ExecutionPodErrorCode::LayerGone) => {
					return Ok(Outcome::Answered(Some(volume_gone(
						&current,
						slot.layer.claim_uid.clone(),
						*task_generation,
					))));
				}
				// Another generation's Pod of this row still lives on the
				// Runner's side; it goes before the snapshot can be taken, so
				// the refusal is not the Layer's failure.
				Err(error) if refused(&error, ExecutionPodErrorCode::StaleGeneration) => {
					return Ok(failed(false));
				}
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot failed");
					return Ok(failed(!unreachable(&error)));
				}
			};
			let blobs = store.capabilities.blob_store().await?;
			match blobs
				.put_stream(&current.layer.tenant, Box::pin(stream))
				.await
			{
				Ok(stored) => Ok(Outcome::Answered(Some(Answer::Snapshot {
					task_generation: *task_generation,
					layer: layer_id,
					checkpoint: *checkpoint,
					digest: stored.digest,
					bytes: stored.size,
				}))),
				Err(error) => {
					tracing::debug!(%error, layer_id = %layer_id, "Task Layer snapshot upload failed");
					Ok(failed(true))
				}
			}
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
			let body = json!({
				"scratch_space_id": current.layer.scratch_space_id,
				"claim_uid": claim_uid,
				"task_generation": slot.layer.task_generation,
			});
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
			let body = json!({
				"pod_id": pod.id,
				"generation": pod.generation,
				"layer_id": layer_id,
				"claim_uid": claim,
				"pool_id": pool,
				"target_bytes": target,
			});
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
					store
						.capabilities
						.blob_store()
						.await?
						.exists(&current.layer.tenant, digest)
						.await?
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
		// Server-only commands run inside `lifecycle::apply`.
		_ => Ok(Outcome::Obsolete),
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
	store: &Store,
	current: &Current,
	placement: &TaskPlacement,
) -> Result<ExecutionPodSettings> {
	let tenant = &current.layer.tenant;
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	let space = crate::apps::workspaces::repositories::scratch::hold_for_use(
		&mut *tx,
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
	settings.use_task_placement(placement);
	Ok(settings)
}

/// A Warm Pod's commands go through the pool route: it has no Task, so the
/// `/v3/tasks/{task}/` routes cannot address it.
async fn run_warm(store: &Store, row: &TaskLayerCommand, command: &Command) -> Result<Outcome> {
	use aidash_application::ports::capabilities::runner::RunnerTransport as _;
	let Some(pod_id) = row.pod_id else {
		return Ok(Outcome::Obsolete);
	};
	let mut tx = store.control_pool.begin(&scope()).await?;
	let found = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.filter(TaskPod::field_layer_id().is_null())
		.all_with_executor(&mut *tx)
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
				pool::warm_settings(store, &found.tenant, found.scratch_space_id).await?
			else {
				return Ok(Outcome::Repeat(chrono::Duration::seconds(30)));
			};
			settings.use_task_capacity(recorded_capacity(&found));
			if let Some(reservation) = recorded_reservation(&found) {
				settings.task_reservation = reservation;
			}
			let body = json!({
				"action": "warm",
				"pod_id": pod_id,
				"generation": found.generation,
				"scratch_space_id": found.scratch_space_id,
				"settings": settings,
			});
			match crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					runner
						.request(outside, "POST", "/v3/task-pool/reconcile", Some(&body))
						.await
				},
			))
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
			let body = json!({
				"action": "retire",
				"pod_id": pod_id,
				"generation": pod_generation,
				"scratch_space_id": found.scratch_space_id,
			});
			match crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async |outside| {
					runner
						.request(outside, "POST", "/v3/task-pool/reconcile", Some(&body))
						.await
				},
			))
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
		_ => Ok(Outcome::Obsolete),
	}
}
