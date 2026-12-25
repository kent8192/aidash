//! Heartbeat-renewed claims on materialize commands (ADR 0255 §3b). A claim
//! is a token and an expiry on the command row; the worker that holds it is
//! the only one that may publish, and a process-local registry tells the
//! heartbeat loop which claims to renew.
use super::super::lifecycle::MATERIALIZE_COMMANDS;
use super::Timing;
use crate::{
	Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::query,
	},
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use std::{
	collections::HashMap,
	sync::{
		Arc, LazyLock, Mutex, PoisonError,
		atomic::{AtomicBool, Ordering},
	},
};
use uuid::Uuid;

pub(super) fn scope() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
}

const COMMANDS: &str = "execution_task_layer_commands";

fn clock() -> SimpleExpr {
	SimpleExpr::Custom("clock_timestamp()".into())
}

fn interval(duration: std::time::Duration) -> SimpleExpr {
	SimpleExpr::Custom(format!(
		"clock_timestamp() + interval '{} milliseconds'",
		duration.as_millis()
	))
}

/// A command whose claim is due: unclaimed, or its claim lapsed.
fn claimable(query: &mut reinhardt::query::SelectStatement) {
	query
		.and_where(Expr::col((COMMANDS, "command_kind")).eq(MATERIALIZE_COMMANDS))
		.and_where(Expr::col((COMMANDS, "next_attempt_at")).lte(clock()))
		.and_where(
			Expr::col((COMMANDS, "claim_expires_at"))
				.is_null()
				.or(Expr::col((COMMANDS, "claim_expires_at")).lte(clock())),
		);
}

/// The next claimable command and its recorded archive size, without
/// claiming it, so the worker can reserve its spool first. The size is 0 for
/// a checkpoint without a recorded one: it predates provenance and fails
/// without reading its archive.
pub(super) async fn peek(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Option<(Uuid, u64)>> {
	let mut next = Query::select();
	next.expr_as(Expr::col((COMMANDS, "id")), "command")
		.expr_as(
			SimpleExpr::Custom("COALESCE(execution_layer_checkpoints.archive_bytes, 0)".into()),
			"archive_bytes",
		)
		.from(COMMANDS)
		.inner_join(
			"execution_layer_checkpoints",
			Expr::col(("execution_layer_checkpoints", "id")).equals((COMMANDS, "checkpoint_id")),
		);
	claimable(&mut next);
	next.order_by((COMMANDS, "next_attempt_at"), Order::Asc)
		.limit(1);
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let row = query(&next.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **tx)
		.await?;
	tx.commit().await?;
	row.map(|row| {
		let bytes: i64 = row.try_get("archive_bytes")?;
		Ok((
			row.try_get("command")?,
			u64::try_from(bytes).unwrap_or_default(),
		))
	})
	.transpose()
}

/// A claimed materialize command.
#[derive(Clone, Debug)]
pub(super) struct Claimed {
	pub command: Uuid,
	pub tenant: String,
	pub space: Uuid,
	pub layer: Uuid,
	pub checkpoint: Uuid,
	pub token: Uuid,
}

/// Claim `command`, whose spool the worker prepared for. `None` when another
/// worker took it, or holds its row, since [`peek`]. The worker's reservation
/// was sized for this command alone, so it never claims another instead.
pub(super) async fn claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	command: Uuid,
	timing: Timing,
) -> Result<Option<Claimed>> {
	let mut next = Query::select();
	next.column((COMMANDS, "id"))
		.from(COMMANDS)
		.and_where(Expr::col((COMMANDS, "id")).eq(Expr::value(command)));
	claimable(&mut next);
	let token = Uuid::new_v4();
	let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
	let Some(id) = lock_order::scalar_optional::<Uuid>(
		&mut **tx,
		LockResource::MaterializeClaims,
		vec![LockKey::Uuid(command)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		next,
	)
	.await?
	else {
		tx.commit().await?;
		return Ok(None);
	};
	let row = query(
		&Query::update()
			.table(Alias::new(COMMANDS))
			.value(Alias::new("claim_token"), token)
			.value_expr(Alias::new("claim_expires_at"), interval(timing.lease))
			.value_expr(
				Alias::new("attempts"),
				Expr::col("attempts").add(Expr::value(1)),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.returning(["tenant", "scratch_space_id", "layer_id", "checkpoint_id"].map(Alias::new))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	tx.commit().await?;
	let layer: Option<Uuid> = row.try_get("layer_id")?;
	let checkpoint: Option<Uuid> = row.try_get("checkpoint_id")?;
	let (Some(layer), Some(checkpoint)) = (layer, checkpoint) else {
		return Err(crate::Error::Invalid(
			"a materialize command names no Layer or checkpoint".into(),
		));
	};
	Ok(Some(Claimed {
		command: id,
		tenant: row.try_get("tenant")?,
		space: row.try_get("scratch_space_id")?,
		layer,
		checkpoint,
		token,
	}))
}

/// Lock the claimed command row in `tx` while the claim is still ours and
/// unexpired. `false` when another worker took it over, or it is gone.
pub(super) async fn hold(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	claimed: &Claimed,
) -> Result<bool> {
	// The only other writer of this row while the claim is ours is this
	// process's heartbeat renewing it in a one-statement transaction; NOWAIT
	// would turn that brief overlap into a lost build. After the wait the row is
	// re-checked against the token and expiry, so a takeover still reads as not
	// held.
	// lock-wait: finalize and settle wait briefly for this process's own claim heartbeat on the single command row.
	let held = lock_order::scalar_optional::<Uuid>(
		tx,
		LockResource::MaterializeClaims,
		vec![LockKey::Uuid(claimed.command)],
		LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from(COMMANDS)
			.and_where(Expr::col("id").eq(Expr::value(claimed.command)))
			.and_where(Expr::col("claim_token").eq(Expr::value(claimed.token)))
			.and_where(Expr::col("claim_expires_at").gt(clock()))
			.to_owned(),
	)
	.await?;
	Ok(held.is_some())
}

/// Delete the claimed command if it still carries our token.
pub(super) async fn finish(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	claimed: &Claimed,
) -> Result<()> {
	query(
		&Query::delete()
			.from_table(Alias::new(COMMANDS))
			.and_where(Expr::col("id").eq(Expr::value(claimed.command)))
			.and_where(Expr::col("claim_token").eq(Expr::value(claimed.token)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Give the claimed command back for another attempt after `after`, without
/// counting a materialization failure.
pub(super) async fn release(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	claimed: &Claimed,
	after: std::time::Duration,
) -> Result<()> {
	query(
		&Query::update()
			.table(Alias::new(COMMANDS))
			.value_expr(Alias::new("claim_token"), Expr::null())
			.value_expr(Alias::new("claim_expires_at"), Expr::null())
			.value_expr(Alias::new("next_attempt_at"), interval(after))
			.and_where(Expr::col("id").eq(Expr::value(claimed.command)))
			.and_where(Expr::col("claim_token").eq(Expr::value(claimed.token)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// The claims this process holds, for the heartbeat, by command and token. Two
/// workers of one process may hold a lapsed claim and its successor on one
/// command, in either order of registration, and neither may touch the other's.
type HeldClaims = HashMap<(Uuid, Uuid), Arc<AtomicBool>>;
static HELD: LazyLock<Mutex<HeldClaims>> = LazyLock::new(Default::default);

/// Registers a claim with the heartbeat until dropped.
pub(super) struct Heartbeat {
	command: Uuid,
	token: Uuid,
	lost: Arc<AtomicBool>,
}

impl Heartbeat {
	pub(super) fn start(claimed: &Claimed) -> Self {
		let lost = Arc::new(AtomicBool::new(false));
		HELD.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert((claimed.command, claimed.token), lost.clone());
		Self {
			command: claimed.command,
			token: claimed.token,
			lost,
		}
	}

	/// The claim lapsed or was taken over; the work must stop.
	pub(super) fn lost(&self) -> Arc<AtomicBool> {
		self.lost.clone()
	}
}

impl Drop for Heartbeat {
	fn drop(&mut self) {
		HELD.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&(self.command, self.token));
	}
}

/// Extend every claim this process holds. A claim that already lapsed, or
/// that another worker took over, is marked lost and not extended.
pub(super) async fn renew(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	timing: Timing,
) -> Result<()> {
	let held: Vec<(Uuid, Uuid, Arc<AtomicBool>)> = HELD
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.iter()
		.map(|((command, token), lost)| (*command, *token, lost.clone()))
		.collect();
	for (command, token, lost) in held {
		if lost.load(Ordering::Acquire) {
			continue;
		}
		let mut tx = store.control_pool.begin_with(outside, &scope()).await?;
		let renewed = query(
			&Query::update()
				.table(Alias::new(COMMANDS))
				.value_expr(Alias::new("claim_expires_at"), interval(timing.lease))
				.and_where(Expr::col("id").eq(Expr::value(command)))
				.and_where(Expr::col("claim_token").eq(Expr::value(token)))
				.and_where(Expr::col("claim_expires_at").gt(clock()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		tx.commit().await?;
		if renewed == 0 {
			lost.store(true, Ordering::Release);
		}
	}
	Ok(())
}
