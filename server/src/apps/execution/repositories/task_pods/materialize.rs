//! The dedicated Checkpoint Tree Materializer (ADR 0255 §3b).
//!
//! Materialize commands live in the Layer command table with
//! `command_kind = 'materialize_checkpoint'`; neither `outbox::run` nor
//! `run_layer_now` sees them. This module runs them on its own loops: a few
//! workers, a heartbeat that renews their claims and a maintenance pass. A
//! worker reserves its archive's spool bytes before it claims a command, so
//! it never holds a claim while waiting for budget, then derives the tree
//! outside any transaction and publishes it in one lease-fenced transaction
//! through the lifecycle seam.
//!
//! `command.attempts` counts claims (including lost ones and contention);
//! the checkpoint's `materialization_attempts`, which the reducer owns,
//! counts only archive failures.
use super::{bases, fold, lifecycle, locks, snapshot, waits};
use crate::{
	Error, Result,
	apps::execution::models::task_pods::{LayerCheckpoint, SpaceBaseVersion},
	database::native::{query, query_scalar},
	store::Store,
};
use aidash_domain::scratch::lifecycle::{
	CheckpointState, DERIVATION_FORMAT, Event, MaterializationErrorKind, MaterializationState,
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as DbError,
	db::orm::Model,
	query::{Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _},
};
use std::{
	sync::{
		LazyLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

mod claim;
mod construct;
mod derive;
/// Readers of published trees for the Checkpoint Tree consumers (ADR 0255
/// §2c).
pub(super) mod read;
#[cfg(test)]
mod tests;

/// Concurrent materializations per server process.
pub(crate) const WORKERS: usize = 2;

/// The Materializer's clocks; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
	/// How long a claim lasts without a heartbeat.
	pub lease: Duration,
	/// How often the heartbeat extends live claims.
	pub heartbeat: Duration,
	/// How long an idle worker waits before looking again.
	pub idle: Duration,
	/// The wait before a command that met contention runs again.
	pub busy_retry: Duration,
	/// How long a tree stays paused on a full Tenant before maintenance
	/// asks for it again.
	pub quota_retry: Duration,
	/// How often maintenance runs.
	pub maintenance: Duration,
}

impl Timing {
	pub(crate) const PRODUCTION: Self = Self {
		lease: Duration::from_secs(300),
		heartbeat: Duration::from_secs(60),
		idle: Duration::from_secs(5),
		busy_retry: Duration::from_secs(30),
		quota_retry: Duration::from_secs(600),
		maintenance: Duration::from_secs(60),
	};
}

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Wake idle workers: a command became due.
pub(crate) fn wake() {
	WAKE.notify_waiters();
}

/// Why a materialization did not publish.
#[derive(Debug)]
pub(super) enum Failure {
	/// The checkpoint is no longer publishable, or the claim was lost: the
	/// work is dropped without an event, and nobody who waits is told.
	Stale,
	/// Contention, a temporary database failure, a deleting blob, a lost
	/// reservation or the spool budget: the command runs again without
	/// counting a failure.
	Busy(String),
	/// The Tenant's storage or this server's spool disk is full.
	Blocked(String),
	/// The archive cannot be derived now (`Transient`) or ever.
	Failed(MaterializationErrorKind, String),
}

impl Failure {
	/// Classify an error of a step whose own failures are `kind`.
	pub(super) fn classify(error: Error, kind: MaterializationErrorKind) -> Self {
		// A refused connection or a lost serialization race says nothing about
		// the archive, so it never spends the archive's attempts.
		if error.is_transient_database() {
			return Self::Busy(error.to_string());
		}
		match error {
			// Space comes back when other work ends; the archive is sound.
			Error::Io(error)
				if matches!(
					error.kind(),
					std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
				) =>
			{
				Self::Blocked(format!("the server's archive spool is full: {error}"))
			}
			Error::TransactionPending | Error::Unavailable(_) => Self::Busy(error.to_string()),
			Error::Conflict(message) if message.starts_with("STORAGE_QUOTA") => {
				Self::Blocked(message)
			}
			Error::Conflict(message)
				if message
					.starts_with(crate::apps::execution::repositories::blob_fencing::DELETING)
					|| message == "UPLOAD_RESERVATION_CHANGED" =>
			{
				Self::Busy(message)
			}
			error @ (Error::NotFound(_)
			| Error::Conflict(_)
			| Error::Invalid(_)
			| Error::ToolRefused(_)) => Self::Failed(kind, error.to_string()),
			error => Self::Failed(MaterializationErrorKind::Transient, error.to_string()),
		}
	}
}

impl From<crate::apps::execution::repositories::blob_fencing::staging::StagingError> for Failure {
	fn from(
		error: crate::apps::execution::repositories::blob_fencing::staging::StagingError,
	) -> Self {
		use crate::apps::execution::repositories::blob_fencing::staging::StagingError;
		match error {
			StagingError::QuotaBlocked(message) => Self::Blocked(message),
			StagingError::Deleting(_) | StagingError::ReservationChanged => {
				Self::Busy(error.to_string())
			}
			StagingError::Integrity => Self::Failed(
				MaterializationErrorKind::Archive,
				"a Checkpoint Tree blob disagrees with the catalogue".into(),
			),
			StagingError::Other(error) => {
				Self::classify(error, MaterializationErrorKind::Transient)
			}
		}
	}
}

/// One worker loop. It never multiplexes futures: an idle worker waits on
/// its wake-up with a timeout and checks `stopping` between attempts.
pub(crate) async fn worker(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	stopping: watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	worker_with(outside, store, stopping, Timing::PRODUCTION).await
}

pub(super) async fn worker_with(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	stopping: watch::Receiver<bool>,
	timing: Timing,
) -> aidash_application::Result<()> {
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		let worked = match once(outside, store, timing, &stopping).await {
			Ok(worked) => {
				repeats.recover("materialize");
				worked
			}
			Err(error) if crate::database::sweep::busy(&error) => false,
			Err(error) => {
				repeats.warn(
					"materialize",
					&error.repeat_key(),
					&error,
					"Checkpoint Tree materialization failed",
				);
				false
			}
		};
		outside.require_disposed("the next pass")?;
		if !worked {
			let _ = tokio::time::timeout(timing.idle, WAKE.notified()).await;
		}
	}
	Ok(())
}

/// The heartbeat loop: extends this process's live claims.
pub(crate) async fn heartbeat(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	stopping: watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	heartbeat_with(outside, store, stopping, Timing::PRODUCTION).await
}

pub(super) async fn heartbeat_with(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut stopping: watch::Receiver<bool>,
	timing: Timing,
) -> aidash_application::Result<()> {
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		match claim::renew(outside, store, timing).await {
			Ok(()) => repeats.recover("materialize_heartbeat"),
			Err(error) => repeats.warn(
				"materialize_heartbeat",
				&error.repeat_key(),
				&error,
				"Checkpoint Tree claim renewal failed",
			),
		}
		outside.require_disposed("the next pass")?;
		let _ = tokio::time::timeout(timing.heartbeat, stopping.changed()).await;
	}
	Ok(())
}

/// The maintenance loop: requeues orphaned and quota-paused trees and
/// collects abandoned versions under construction.
pub(crate) async fn maintenance(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut stopping: watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		match maintain(outside, store, Timing::PRODUCTION).await {
			Ok(()) => repeats.recover("materialize_maintenance"),
			Err(error) if crate::database::sweep::busy(&error) => {}
			Err(error) => repeats.warn(
				"materialize_maintenance",
				&error.repeat_key(),
				&error,
				"Checkpoint Tree maintenance failed",
			),
		}
		outside.require_disposed("the next pass")?;
		let _ = tokio::time::timeout(Timing::PRODUCTION.maintenance, stopping.changed()).await;
	}
	Ok(())
}

/// Run at most one command. `false` when none was due.
pub(super) async fn once(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	timing: Timing,
	stopping: &watch::Receiver<bool>,
) -> Result<bool> {
	let capacity = snapshot::spool_capacity();
	let mut missed = None;
	let (claimed, permit) = loop {
		let Some((command, size)) = claim::peek(outside, store).await? else {
			return Ok(false);
		};
		if missed == Some(command) {
			// Still due and still not ours: its row is being written. Wait
			// instead of asking again at once.
			return Ok(false);
		}
		// Reserve the spool before claiming. An archive larger than the whole
		// budget is claimed without one and fails without being read.
		let permit = if size <= capacity {
			match snapshot::spool_permit(size).await {
				Ok(permit) => Some(permit),
				// Other archives hold the budget; nothing is claimed.
				Err(Error::Unavailable(_)) => return Ok(false),
				Err(error) => return Err(error),
			}
		} else {
			None
		};
		match claim::claim(outside, store, command, timing).await? {
			Some(claimed) => break (claimed, permit),
			// Another worker took it: look at what is due now.
			None => missed = Some(command),
		}
	};
	let heartbeat = claim::Heartbeat::start(&claimed);
	let outcome = construct::run(
		outside,
		store,
		&claimed,
		permit,
		capacity,
		heartbeat.lost(),
		stopping,
	)
	.await;
	let concluded = conclude(outside, store, &claimed, outcome, timing).await;
	drop(heartbeat);
	concluded?;
	Ok(true)
}

/// Publish what an attempt built, or record why it did not, and let the waiters
/// go on once this attempt committed the tree's end. An attempt that lost its
/// claim changes nothing: its successor's tree may still be pending.
async fn conclude(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
	outcome: std::result::Result<construct::Built, Failure>,
	timing: Timing,
) -> Result<()> {
	let outcome = match outcome {
		Ok(built) => construct::finalize(outside, store, claimed, built).await,
		Err(failure) => Err(failure),
	};
	let terminal = match outcome {
		Ok(()) => true,
		Err(failure) => settle(outside, store, claimed, failure, timing).await?,
	};
	if terminal {
		// A Fold uploads for as long as the storage takes; it must not hold
		// this worker from the next tree.
		fold::wake();
		if let Err(error) =
			waits::retry_checkpoint_waiters(outside, store, claimed.checkpoint).await
		{
			// The outcome is committed; the waiters retry after their backoff.
			tracing::debug!(%error, checkpoint = %claimed.checkpoint, "Checkpoint Tree waiters keep their backoff");
		}
	}
	Ok(())
}

/// Record a materialization that did not publish, in one transaction
/// fenced by the claim. `true` when the tree will never be built.
async fn settle(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
	failure: Failure,
	timing: Timing,
) -> Result<bool> {
	let mut tx = store
		.control_pool
		.begin_with(outside, &claim::scope())
		.await?;
	let Some(rows) = lifecycle::load(&mut **tx, claimed.layer).await? else {
		// The Layer is gone with its checkpoints and commands.
		tx.commit().await?;
		return Ok(false);
	};
	if !claim::hold(&mut **tx, claimed).await? {
		// Another worker owns the command now; its outcome counts.
		tx.commit().await?;
		return Ok(false);
	}
	let now = Utc::now();
	let fails = matches!(failure, Failure::Failed(..));
	let event = match failure {
		Failure::Stale => None,
		Failure::Busy(detail) => {
			tracing::debug!(checkpoint = %claimed.checkpoint, %detail, "Checkpoint Tree materialization deferred");
			claim::release(&mut **tx, claimed, timing.busy_retry).await?;
			tx.commit().await?;
			return Ok(false);
		}
		Failure::Blocked(detail) => Some(Event::MaterializationBlocked {
			checkpoint: claimed.checkpoint,
			detail,
		}),
		Failure::Failed(kind, detail) => Some(Event::MaterializationFailed {
			checkpoint: claimed.checkpoint,
			kind,
			detail,
		}),
	};
	let mut settled = false;
	if let Some(event) = event {
		let applied = lifecycle::apply_rows(&mut **tx, rows, &event, now).await?;
		// A counted failure with budget left repeats the command: the seam
		// rescheduled this row after its backoff and ended our claim.
		settled = applied.step.ignored.is_none();
		if applied
			.step
			.commands
			.iter()
			.any(aidash_domain::scratch::lifecycle::Command::materializes)
		{
			tx.commit().await?;
			return Ok(false);
		}
	}
	claim::finish(&mut **tx, claimed).await?;
	tx.commit().await?;
	if settled {
		super::wait_release::notify();
	}
	Ok(settled && fails)
}

use claim::Claimed;

/// Requeue a pending tree whose command is gone, ask again for a tree paused
/// on a full Tenant once `quota_retry` passed, and collect versions whose
/// construction was abandoned.
pub(super) async fn maintain(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	timing: Timing,
) -> Result<()> {
	let _pass = crate::database::sweep::Pass::start("checkpoint_trees");
	let mut tx = store
		.control_pool
		.begin_with(outside, &claim::scope())
		.await?;
	let orphaned = query(
		&Query::select()
			.columns(["id", "layer_id"])
			.from("execution_layer_checkpoints")
			.and_where(Expr::col("state").eq(CheckpointState::Saved.as_str()))
			.and_where(
				Expr::col("materialization_state").eq(MaterializationState::Pending.as_str()),
			)
			.and_where(Expr::not_exists(
				Query::select()
					.expr(Expr::value(1))
					.from("execution_task_layer_commands")
					.and_where(
						Expr::col(("execution_task_layer_commands", "checkpoint_id"))
							.equals(("execution_layer_checkpoints", "id")),
					)
					.to_owned(),
			))
			.limit(64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
	.await?;
	let paused_before = Utc::now()
		- chrono::Duration::from_std(timing.quota_retry)
			.unwrap_or_else(|_| chrono::Duration::zero());
	let paused = query(
		&Query::select()
			.columns(["id", "layer_id"])
			.from("execution_layer_checkpoints")
			.and_where(Expr::col("state").eq(CheckpointState::Saved.as_str()))
			.and_where(
				Expr::col("materialization_state").eq(MaterializationState::QuotaBlocked.as_str()),
			)
			.and_where(Expr::col("materialization_updated_at").lte(Expr::value(paused_before)))
			.limit(64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
	.await?;
	let abandoned = query_scalar::<Uuid>(
		&Query::select()
			.distinct()
			.column("scratch_space_id")
			.from("execution_space_base_versions")
			.and_where(Expr::col("constructing_for").is_not_null())
			.and_where(Expr::not_exists(
				Query::select()
					.expr(Expr::value(1))
					.from("execution_layer_checkpoints")
					.and_where(
						Expr::col(("execution_layer_checkpoints", "id"))
							.equals(("execution_space_base_versions", "constructing_for")),
					)
					.and_where(
						Expr::col(("execution_layer_checkpoints", "materialization_state"))
							.eq(MaterializationState::Pending.as_str()),
					)
					.to_owned(),
			))
			.limit(64)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	tx.commit().await?;

	let mut outcome = Ok(());
	let requests = orphaned
		.into_iter()
		.map(|row| (row, true))
		.chain(paused.into_iter().map(|row| (row, false)));
	for (row, requeue) in requests {
		let checkpoint: Uuid = row.try_get("id")?;
		let layer: Uuid = row.try_get("layer_id")?;
		let event = if requeue {
			Event::MaterializationRequeued { checkpoint }
		} else {
			Event::MaterializationRequested { checkpoint }
		};
		let result = async {
			let mut tx = store
				.control_pool
				.begin_with(outside, &claim::scope())
				.await?;
			lifecycle::apply(&mut tx, layer, &event, Utc::now()).await?;
			tx.commit().await?;
			Ok::<_, Error>(())
		}
		.await;
		if let Err(error) = result
			&& !crate::database::sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	for space in abandoned {
		if let Err(error) = collect_abandoned(outside, store, space).await
			&& !crate::database::sweep::busy(&error)
			&& !matches!(error, Error::TransactionPending)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	outcome
}

/// Collect the Space's unreferenced versions, including those whose
/// construction no pending tree owns any more.
async fn collect_abandoned(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	space: Uuid,
) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin_with(outside, &claim::scope())
		.await?;
	let tenant = query_scalar::<String>(
		&Query::select()
			.column("tenant")
			.from("scratch_spaces")
			.and_where(Expr::col("id").eq(Expr::value(space)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	let Some(tenant) = tenant else {
		tx.commit().await?;
		return Ok(());
	};
	locks::space(&mut **tx, &tenant, space).await?;
	locks::versions(&mut **tx, space).await?;
	bases::collect_versions(&mut **tx, space).await?;
	tx.commit().await?;
	Ok(())
}

/// The stored checkpoint a claimed command derives, and whether it is
/// still publishable.
async fn checkpoint_row(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> Result<Option<LayerCheckpoint>> {
	Ok(LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop())
}

fn publishable(row: &LayerCheckpoint) -> bool {
	row.state == CheckpointState::Saved.as_str()
		&& row.digest.is_some()
		&& row.materialization_state == MaterializationState::Pending.as_str()
}

/// The capture inputs of a checkpoint, or why it cannot be derived.
struct Provenance {
	archive: aidash_domain::capabilities::Digest,
	archive_bytes: u64,
	base: SpaceBaseVersion,
	inherited: Option<SpaceBaseVersion>,
}

async fn provenance(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	row: &LayerCheckpoint,
) -> std::result::Result<Provenance, Failure> {
	let (Some(format), Some(base), Some(archive_bytes), Some(digest)) = (
		row.derivation_format_version,
		row.input_base_version_id,
		row.archive_bytes,
		row.digest.as_deref(),
	) else {
		return Err(Failure::Failed(
			MaterializationErrorKind::LegacyUnreconstructable,
			"the checkpoint was saved before its capture inputs were recorded".into(),
		));
	};
	if u32::try_from(format).ok() != Some(DERIVATION_FORMAT) {
		return Err(Failure::Failed(
			MaterializationErrorKind::Format,
			format!("the checkpoint was captured for derivation format {format}"),
		));
	}
	let archive = digest.parse().map_err(|_| {
		Failure::Failed(
			MaterializationErrorKind::Archive,
			"invalid checkpoint archive digest".into(),
		)
	})?;
	let base = input_version(&mut *tx, base).await?;
	let inherited = match row.input_inherited_version_id {
		Some(id) => Some(input_version(&mut *tx, id).await?),
		None => None,
	};
	Ok(Provenance {
		archive,
		archive_bytes: u64::try_from(archive_bytes).unwrap_or_default(),
		base,
		inherited,
	})
}

async fn input_version(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> std::result::Result<SpaceBaseVersion, Failure> {
	SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)
		.map_err(Error::from)
		.map_err(|error| Failure::classify(error, MaterializationErrorKind::Transient))?
		.pop()
		.ok_or_else(|| {
			Failure::Failed(
				MaterializationErrorKind::Input,
				format!("capture input version {id} is gone"),
			)
		})
}

/// Whether the claim was lost; checked between steps.
fn lost(flag: &AtomicBool) -> bool {
	flag.load(Ordering::Acquire)
}
