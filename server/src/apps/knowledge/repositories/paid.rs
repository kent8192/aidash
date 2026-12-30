//! Paid indexing has two independent identities. A build owns the pause and
//! the decision. A portion names reusable work even across builds, so a new
//! request ID cannot silently buy an uncertain input again.
//!
//! Only the dispatch transaction takes a build fence and then a portion lock.
//! Receipts need only the latter and never acquire the caller's source locks.
//! Both transactions use the control pool under the caller's authority lease.
//! Neither stays open during network I/O.
use super::super::models::EmbeddingAttempt;
use crate::{
	Error, Result,
	apps::identity::repositories::{budgets, embedding_settings},
	database::native::{self, Pool},
	store::Store,
};
use aidash_application::{
	OutsideTx, ports::semantic::embedding::EmbeddingDispatch, tenancy::TenancyScope,
};
use aidash_domain::semantic::indexing::content_digest;
use chrono::Utc;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{
		backends::TransactionExecutor,
		orm::{AtomicTransaction, Model, execution::convert_values},
	},
	query::{
		Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
		SelectStatement, SimpleExpr,
	},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::{
	Arc, Mutex, PoisonError,
	atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

mod admission;
use admission::{Admitted, admit};

const TABLE: &str = "embedding_attempts";
pub(crate) type Dispatch = Arc<dyn EmbeddingDispatch>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Build {
	Drive(Uuid),
	Switch(i64),
}

impl Build {
	pub(crate) fn key(self) -> String {
		match self {
			Self::Drive(id) => format!("drive/{id}"),
			Self::Switch(revision) => format!("switch/{revision}"),
		}
	}
}

#[derive(Clone)]
pub(crate) struct DriveOwner {
	pub token: Uuid,
	pub node: Option<String>,
}

pub(crate) struct Portion {
	owner: Option<DriveOwner>,
	key: String,
	source: &'static str,
	id: Uuid,
	revision: i64,
	digest: String,
	ordinal: i64,
	target: String,
	thread: Option<ThreadInput>,
}

struct ThreadInput {
	id: Uuid,
	point: Uuid,
	index_revision: i64,
	// A bare portion can look up a receipt but cannot authorize a send.
	owner: Option<(embedding_settings::SwitchClaim, serde_json::Value)>,
}

impl Portion {
	pub(crate) fn drive(
		target: &str,
		entry: Uuid,
		file: &aidash_domain::drive::File,
		ordinal: i64,
		input_digest: &str,
		owner: DriveOwner,
	) -> Self {
		// A new publication can reuse identical work. Include both the raw file
		// and exact passage (or image) to distinguish extraction/split changes.
		let key = content_digest(
			&serde_json::json!([
				"drive-v1",
				target,
				file.digest,
				file.media_type,
				ordinal,
				input_digest
			])
			.to_string(),
		);
		Self {
			key,
			source: "drive",
			id: entry,
			revision: file.added_in_version,
			digest: file.digest.clone(),
			ordinal,
			target: target.to_owned(),
			thread: None,
			owner: Some(owner),
		}
	}

	pub(crate) fn thread(
		target: &str,
		entry: &crate::apps::knowledge::serializers::contracts::Entry,
		digest: &str,
	) -> Self {
		let key = content_digest(
			&serde_json::json!([
				"thread-v1",
				target,
				entry.thread_id,
				entry.id,
				entry.revision,
				digest
			])
			.to_string(),
		);
		Self {
			key,
			source: "thread",
			id: entry.id,
			revision: entry.revision,
			digest: digest.to_owned(),
			ordinal: 0,
			target: target.to_owned(),
			thread: Some(ThreadInput {
				id: entry.thread_id,
				point: entry.point_id,
				index_revision: entry.index_revision,
				owner: None,
			}),
			owner: None,
		}
	}
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "EmbeddingRetry")]
pub struct Retry {
	// Only the requester may resolve the path under the current Drive grant.
	#[serde(skip)]
	pub(crate) source_id: Uuid,
	pub attempt: Uuid,
	pub source: String,
	pub ordinal: i64,
	pub target: String,
	pub cost_micros: Option<i64>,
}

#[derive(Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "EmbeddingRetryDecision")]
pub enum Decision {
	Approve,
	Decline,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DecideEmbeddingRetry")]
pub struct Answer {
	pub attempt: Uuid,
	pub decision: Decision,
}

fn attempts(tenant: &str) -> SelectStatement {
	Query::select()
		.from(Alias::new(TABLE))
		.and_where(Expr::col("tenant").eq(tenant))
		.to_owned()
}

fn gate(tenant: &str, build: Build) -> SelectStatement {
	attempts(tenant)
		.and_where(Expr::col("build").eq(Expr::value(build.key())))
		.and_where(Expr::col("state").is_in(["sending", "uncertain"]))
		.to_owned()
}

pub(crate) async fn blocked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	build: Build,
) -> Result<bool> {
	let sql = gate(tenant, build)
		.column(Alias::new("id"))
		.to_string(PostgresQueryBuilder);
	Ok(native::query(&sql).fetch_optional(tx).await?.is_some())
}

// A lost worker cannot report an error. Let the person decide after the
// transport deadline (20 s) plus a margin. Age NEVER permits a paid retry.
fn decidable() -> SimpleExpr {
	Expr::col("state").eq("uncertain").or(Expr::col("state")
		.eq("sending")
		.and(Expr::col("started_at").lte(Expr::cust("clock_timestamp() - INTERVAL '90 seconds'"))))
}

pub(crate) async fn pending(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	build: Build,
) -> Result<Option<Retry>> {
	let sql = gate(tenant, build)
		.columns(["id", "source_id", "source", "ordinal", "target"].map(Alias::new))
		.and_where(decidable())
		.to_string(PostgresQueryBuilder);
	let Some(row) = native::query(&sql).fetch_optional(tx).await? else {
		return Ok(None);
	};
	Ok(Some(Retry {
		source_id: row.try_get("source_id")?,
		attempt: row.try_get("id")?,
		source: row.try_get("source")?,
		ordinal: row.try_get("ordinal")?,
		target: row.try_get("target")?,
		cost_micros: None,
	}))
}

fn changed() -> Error {
	Error::Conflict("embedding attempt changed; reload before deciding".into())
}

/// The caller has checked current authority and locked the request or Tenant.
/// A late receipt, second click or older revision cannot consume this answer.
pub(crate) async fn decide(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	build: Build,
	actor: &str,
	answer: &Answer,
) -> Result<()> {
	let (state, decision) = match answer.decision {
		Decision::Approve => (EmbeddingState::decision(true), "approve"),
		Decision::Decline => (EmbeddingState::decision(false), "decline"),
	};
	let sql = Query::update()
		.table(Alias::new(TABLE))
		.value_expr(Alias::new("state"), Expr::value(state.as_str()))
		.value_expr(Alias::new("decision"), Expr::value(decision))
		.value_expr(Alias::new("decided_by"), Expr::value(actor))
		.value_expr(Alias::new("decided_at"), Expr::cust("clock_timestamp()"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("build").eq(Expr::value(build.key())))
		.and_where(Expr::col("id").eq(Expr::value(answer.attempt)))
		.and_where(decidable())
		.to_string(PostgresQueryBuilder);
	if native::query(&sql).execute(tx).await?.rows_affected() != 1 {
		return Err(changed());
	}
	Ok(())
}

async fn saved(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	portion: &str,
) -> Result<Option<Vec<f32>>> {
	let sql = attempts(tenant)
		.column(Alias::new("vector"))
		.and_where(Expr::col("portion").eq(portion))
		.and_where(Expr::col("vector").is_not_null())
		.limit(1)
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&sql).scalar_optional(tx).await
}

// Thread publication consumes only a saved result for this exact source.
// Re-reading a receipt must never trigger a new provider dispatch.
pub(super) async fn receipt(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	portion: &Portion,
) -> Result<Vec<f32>> {
	saved(tx, tenant, &portion.key).await?.ok_or_else(changed)
}

/// Preserve a result independently of publication and never let a late
/// failure overwrite it. No searchable table is changed here.
struct DispatchAttempt {
	pool: Pool,
	tenant: String,
	build: Build,
	portion: Portion,
	id: Uuid,
	/// Set while this attempt may have reached the provider.
	admitted: Mutex<Option<Admitted>>,
	/// A record of this attempt ended without confirmation. Its owner starts no
	/// other write, and the row becomes a question for a person by itself.
	unconfirmed: AtomicBool,
}

impl DispatchAttempt {
	fn admitted(&self) -> std::sync::MutexGuard<'_, Option<Admitted>> {
		self.admitted.lock().unwrap_or_else(PoisonError::into_inner)
	}
	/// Run one record of this attempt in its own transaction.
	async fn record<T>(
		&self,
		outside: Option<&mut OutsideTx>,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		let scope = TenancyScope::tenant(&self.tenant)?;
		let result = match outside {
			Some(outside) => self.pool.atomic_with(outside, &scope, work).await,
			// The one send under a policy lease has no token to open with.
			None => {
				self.pool
					.atomic_beside("embedding_dispatch", &scope, work)
					.await
			}
		};
		if result.as_ref().is_err_and(native::is_unconfirmed_disposal) {
			self.unconfirmed.store(true, Ordering::SeqCst);
		}
		result
	}
	async fn finish(&self, outside: Option<&mut OutsideTx>, vector: Option<&[f32]>) -> Result<()> {
		self.record(outside, async |tx| {
			let tenant = &self.tenant;
			let key = &self.portion.key;
			admission::lock_portion(tx, tenant, key, true).await?;
			let mut update = Query::update();
			update
				.table(Alias::new(TABLE))
				.and_where(Expr::col("tenant").eq(tenant.as_str()))
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("origin").eq(Expr::value(self.id)))
				.and_where(Expr::col("portion").eq(key.as_str()))
				.and_where(Expr::col("vector").is_null());
			if let Some(vector) = vector {
				update
					.value_expr(Alias::new("state"), Expr::value("saved"))
					.value_expr(
						Alias::new("vector"),
						Expr::value(serde_json::to_value(vector)?),
					);
			} else {
				let state = EmbeddingState::lost_response(saved(tx, tenant, key).await?.is_some());
				update
					.value_expr(Alias::new("state"), Expr::value(state.as_str()))
					.and_where(Expr::col("state").eq("sending"));
			}
			let (sql, values) = update.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
			if vector.is_some() {
				// Resolve prompts and unused approvals in other builds, too.
				// A newer dispatch can still save its own receipt. Its loss no
				// longer calls for a retry once any exact result has arrived.
				let sql = Query::update()
					.table(Alias::new(TABLE))
					.value_expr(Alias::new("state"), Expr::value("reconciled"))
					.and_where(Expr::col("tenant").eq(tenant.as_str()))
					.and_where(Expr::col("portion").eq(key.as_str()))
					.and_where(Expr::col("state").is_in(["uncertain", "approved", "sending"]))
					.to_string(PostgresQueryBuilder);
				native::query(&sql).execute(tx).await?;
			}
			Ok(())
		})
		.await
	}
}

#[async_trait::async_trait]
impl EmbeddingDispatch for DispatchAttempt {
	async fn begin(&self, outside: Option<&mut OutsideTx>) -> aidash_application::Result<()> {
		let start = std::time::Instant::now();
		let admitted = self
			.record(outside, async |tx| {
				let admitted = admit(tx, self).await?;
				// A slow budget write must roll back the charge, approval and
				// sending row together. A refusal can persist a consent prompt.
				if admitted.is_some() && start.elapsed() >= std::time::Duration::from_secs(30) {
					return Err(changed());
				}
				Ok(admitted)
			})
			.await?;
		if admitted.is_none() {
			return Err(changed().into());
		}
		*self.admitted() = admitted;
		Ok(())
	}
	async fn withdraw(&self, outside: Option<&mut OutsideTx>) -> aidash_application::Result<()> {
		let Some(admitted) = self.admitted().clone() else {
			return Ok(());
		};
		self.record(outside, async |tx| {
			admission::withdraw(tx, self, &admitted).await
		})
		.await?;
		*self.admitted() = None;
		Ok(())
	}
	async fn received(
		&self,
		outside: Option<&mut OutsideTx>,
		vector: &[f32],
	) -> aidash_application::Result<()> {
		self.finish(outside, Some(vector)).await.map_err(Into::into)
	}
}

/// A Thread switch passes this through the existing source, Memory Unit and
/// origin checks. Only then may it reuse a receipt or authorize a dispatch.
pub(crate) struct Replacement {
	pub tenant: String,
	pub revision: i64,
	pub portion: Portion,
}

impl Replacement {
	pub(super) fn claimed(
		claim: &embedding_settings::SwitchClaim,
		entry: &crate::apps::knowledge::serializers::contracts::Entry,
		authority: &serde_json::Value,
		digest: &str,
	) -> Self {
		let mut portion = Portion::thread(&claim.key(), entry, digest);
		if let Some(thread) = &mut portion.thread {
			thread.owner = Some((claim.clone(), authority.clone()));
		}
		Self {
			tenant: claim.tenant.clone(),
			revision: claim.revision,
			portion,
		}
	}
}

type Allowance =
	Option<Box<dyn aidash_application::ports::semantic::embedding::EmbeddingAllowance>>;

/// The attempt that a paid call sends with. A type of its own, because a closure
/// that takes the trait object itself cannot be shown `Send`.
pub(crate) struct Attempt(pub(crate) Dispatch);

/// What a reserved index call sends with, for the same reason one value.
pub(crate) struct Reserved {
	pub(crate) dispatch: Option<Dispatch>,
	pub(crate) allowance: Allowance,
}

pub(crate) async fn run_reserved_index(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	replacement: Option<Replacement>,
	reserve: impl AsyncFnOnce(
		&mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Allowance>,
	invoke: impl AsyncFnOnce(
		&mut aidash_application::OutsideTx,
		Reserved,
	) -> aidash_application::Result<Vec<f32>>,
) -> aidash_application::Result<Vec<f32>> {
	// A saved vector or blocked switch bypasses the reservation entirely.
	run_index(outside, store, replacement, async |outside, attempt| {
		let dispatch = attempt.map(|Attempt(dispatch)| dispatch);
		let allowance = reserve(outside).await?;
		invoke(
			outside,
			Reserved {
				dispatch,
				allowance,
			},
		)
		.await
	})
	.await
}

pub(crate) async fn run_index(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	replacement: Option<Replacement>,
	invoke: impl AsyncFnOnce(
		&mut aidash_application::OutsideTx,
		Option<Attempt>,
	) -> aidash_application::Result<Vec<f32>>,
) -> aidash_application::Result<Vec<f32>> {
	match replacement {
		None => invoke(outside, None).await,
		Some(work) => {
			run(
				outside,
				store,
				&work.tenant,
				Build::Switch(work.revision),
				work.portion,
				async |outside, attempt| invoke(outside, Some(attempt)).await,
			)
			.await
		}
	}
}

/// The closure retains the normal authority, provider, reservation and settlement
/// path. A preflight refusal never creates a possibly charged attempt.
pub(crate) async fn run(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	build: Build,
	portion: Portion,
	invoke: impl AsyncFnOnce(
		&mut aidash_application::OutsideTx,
		Attempt,
	) -> aidash_application::Result<Vec<f32>>,
) -> aidash_application::Result<Vec<f32>> {
	let pool = &store.control_pool;
	let cached = pool
		.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			if let Some(vector) = saved(tx, tenant, &portion.key).await? {
				return Ok(Some(vector));
			}
			if blocked(tx, tenant, build).await? {
				return Err(changed());
			}
			Ok(None)
		})
		.await?;
	if let Some(vector) = cached {
		return Ok(vector);
	}
	let send = Arc::new(DispatchAttempt {
		pool: pool.clone(),
		tenant: tenant.to_owned(),
		build,
		portion,
		id: Uuid::new_v4(),
		admitted: Mutex::new(None),
		unconfirmed: AtomicBool::new(false),
	});
	let result = invoke(outside, Attempt(send.clone())).await;
	let dispatched = send.admitted().is_some();
	if result.is_err() && dispatched && !send.unconfirmed.load(Ordering::SeqCst) {
		send.finish(Some(outside), None).await?;
	}
	result
}

/// Retain spending evidence, but discard reusable vectors once their ordinary
/// source retention expires. Drive digests can still belong to another Node.
pub(crate) async fn retain_vectors(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	let attempt = |column: &str| Expr::col((Alias::new(TABLE), Alias::new(column)));
	let drive = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("drive_entries"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("digest").eq(attempt("digest")))
		.to_owned();
	let thread = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("semantic_entries"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(attempt("source_id")))
		.and_where(Expr::col("revision").eq(attempt("source_revision")))
		.and_where(Expr::col("deleted").eq(false))
		.and_where(Expr::col("state").eq("READY"))
		.to_owned();
	for (source, referenced) in [("drive", drive), ("thread", thread)] {
		let sql = Query::update()
			.table(Alias::new(TABLE))
			.value_expr(Alias::new("vector"), Expr::null())
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("source").eq(source))
			.and_where(Expr::col("vector").is_not_null())
			.and_where(Expr::not_exists(referenced))
			.to_string(PostgresQueryBuilder);
		native::query(&sql).execute(&mut *tx).await?;
	}
	Ok(())
}

use aidash_domain::semantic::embedding_attempt::EmbeddingState;
