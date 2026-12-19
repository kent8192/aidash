//! ADR 0219. A Closed journal can have a staged digest, but only Archived
//! publishes it. Persist the key before I/O so a crash leaves recoverable work.
use super::{EVENTS, HistoryEntry};
use crate::{Error, Result, database::native, store::Store};
use aidash_application::{
	ports::blob_store::BlobStore,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	capabilities::Digest,
	context::lifecycle::{ArchiveMode, ExtractionOutcome, JournalState},
};
use chrono::{DateTime, Duration, Utc};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use futures_util::{StreamExt, stream};
use reinhardt::{
	db::backends::TransactionExecutor,
	query::{
		Condition, Expr, ExprTrait, Func, IntoIden as _, LockType, Order, PostgresQueryBuilder,
		Query, QueryStatementBuilder, SimpleExpr,
	},
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::io::{BufRead, BufReader, Write};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub(super) const JOURNALS: &str = "run_context_journals";
const BATCH: u64 = 128;
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn corrupt() -> Error {
	Error::Invalid("Context Journal archive integrity mismatch".into())
}
fn digest(bytes: &[u8]) -> Digest {
	Digest::from_bytes(Sha256::digest(bytes).into())
}

fn compress(run: Uuid, last: i64, rows: Vec<native::Row>) -> Result<Vec<u8>> {
	let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
	// Bind even an empty archive to its Run, keeping different erasure domains distinct.
	serde_json::to_writer(&mut gzip, &("aidash.journal/1", run, last))?;
	gzip.write_all(b"\n")?;
	let mut previous = 0;
	for row in rows {
		let seq: i64 = row.try_get("seq")?;
		let event: Value = row.try_get("event")?;
		let saved: String = row.try_get("digest")?;
		if seq <= previous || saved != aidash_domain::registry::rules::digest(&event) {
			return Err(corrupt());
		}
		previous = seq;
		let origin: String = row.try_get("origin")?;
		serde_json::to_writer(&mut gzip, &(seq, origin, event, saved))?;
		gzip.write_all(b"\n")?;
	}
	if previous != last {
		return Err(corrupt());
	}
	Ok(gzip.finish()?)
}

fn decode(run: Uuid, last: i64, bytes: Vec<u8>) -> Result<Vec<HistoryEntry>> {
	let mut lines = BufReader::new(GzDecoder::new(&bytes[..])).lines();
	let header = lines.next().ok_or_else(corrupt)??;
	if serde_json::from_str::<(String, Uuid, i64)>(&header)?
		!= ("aidash.journal/1".into(), run, last)
	{
		return Err(corrupt());
	}
	let mut entries = Vec::new();
	for line in lines {
		let (seq, _, event, saved): (u64, String, Value, String) = serde_json::from_str(&line?)?;
		if saved != aidash_domain::registry::rules::digest(&event)
			|| event["result"]["contract"] == "aidash.research/1"
		{
			return Err(corrupt());
		}
		entries.push(HistoryEntry::new(seq, serde_json::from_value(event)?));
	}
	Ok(entries)
}

async fn verified(blobs: &dyn BlobStore, tenant: &str, key: Digest, size: u64) -> Result<Vec<u8>> {
	let input = blobs.get(tenant, key, None).await?.ok_or_else(corrupt)?;
	let mut bytes = Vec::new();
	input
		.take(size.saturating_add(1))
		.read_to_end(&mut bytes)
		.await?;
	if bytes.len() as u64 != size || digest(&bytes) != key {
		return Err(corrupt());
	}
	Ok(bytes)
}

async fn policy(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<crate::apps::identity::repositories::execution_settings::Stored> {
	crate::apps::identity::repositories::execution_settings::get(tx, tenant).await
}

async fn due(tx: &mut dyn TransactionExecutor, row: &native::Row) -> Result<bool> {
	let archived: DateTime<Utc> = row.try_get("archived_at")?;
	let tenant: String = row.try_get("tenant")?;
	let days = policy(tx, &tenant).await?.journal_archive_days;
	Ok(archived + Duration::days(days.into()) <= Utc::now())
}

impl Store {
	// Only called inside the existing authorized Journal and inspection paths.
	pub(crate) async fn archived_entries(
		&self,
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Option<Vec<HistoryEntry>>> {
		let sql = Query::select()
			.columns([
				"tenant",
				"journal_state",
				"last_seq",
				"archive_digest",
				"archive_bytes",
				"archived_at",
			])
			.from(JOURNALS)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned();
		// Pin the hot path in one round trip. Never hold this lock over a GET.
		if native::query(
			&sql.clone()
				.and_where(Expr::col("journal_state").is_in(["Active", "Closed"]))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.is_some()
		{
			return Ok(None);
		}
		let row = native::query(&sql.to_string(PostgresQueryBuilder))
			.fetch_one(&mut *tx)
			.await?;
		if row.try_get::<JournalState>("journal_state")? != JournalState::Archived
			|| due(tx, &row).await?
		{
			return Err(Error::JournalExpired);
		}
		let key = row
			.try_get::<String>("archive_digest")?
			.parse()
			.map_err(|_| corrupt())?;
		let tenant: String = row.try_get("tenant")?;
		let last = row.try_get("last_seq")?;
		let size = row.try_get("archive_bytes")?;
		let blobs = self.capabilities.blob_store().await?;
		let result = tokio::time::timeout(TIMEOUT, verified(&*blobs, &tenant, key, size)).await;
		// Don't hold the journal lock over external I/O. Even a concurrent delete
		// that failed the GET must surface as journal_expired.
		let mut sql = sql;
		let current = native::query(&sql.lock(LockType::Share).to_string(PostgresQueryBuilder))
			.fetch_one(&mut *tx)
			.await?;
		if current.try_get::<JournalState>("journal_state")? != JournalState::Archived
			|| due(tx, &current).await?
		{
			return Err(Error::JournalExpired);
		}
		let bytes =
			result.map_err(|_| Error::Unavailable("journal download timed out".into()))??;
		Ok(Some(
			tokio::task::spawn_blocking(move || decode(run, last, bytes))
				.await
				.map_err(|e| Error::Internal(e.to_string()))??,
		))
	}

	/// Discovery is deployment-wide. All per-Run work re-enters the ordinary
	/// Tenant pool so Database fair share applies to each independent batch.
	pub async fn sweep_context_journals(&self) -> Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		let now = Utc::now();
		// Exclude pending extraction and retained archives in discovery itself.
		// Otherwise a full page of unexpired journals can starve newly due Runs.
		let days = Func::coalesce(vec![
			Expr::col("journal_archive_days").into(),
			Expr::value(365).into(),
		]);
		let zero = || Expr::value(0_i32).into();
		let retention = SimpleExpr::FunctionCall(
			"make_interval".into_iden(),
			vec![zero(), zero(), zero(), days],
		);
		let sql = Query::select()
			.columns([(JOURNALS, "tenant"), (JOURNALS, "run_id")])
			.from(JOURNALS)
			.left_join(
				"tenant_execution_settings",
				Expr::col((JOURNALS, "tenant")).equals(("tenant_execution_settings", "tenant")),
			)
			.cond_where(
				Condition::any()
					.add(
						Condition::all()
							.add(Expr::col("journal_state").eq("Closed"))
							.add(
								Condition::any()
									.add(
										Condition::all()
											.add(Expr::col("grace_until").lte(Expr::value(now)))
											.add(
												Expr::col("extraction_outcome")
													.is_not_in(["pending", "partial"]),
											),
									)
									.add(Expr::col("hard_ttl_at").lte(Expr::value(now)))
									.add(
										Condition::all()
											.add(Expr::col("hard_ttl_at").is_null())
											.add(
												Expr::col("closed_at")
													.lte(Expr::value(now - Duration::days(14))),
											),
									),
							),
					)
					.add(
						Condition::all()
							.add(Expr::col("journal_state").eq("Archived"))
							.add(
								Expr::col("archived_at")
									.add(retention)
									.lte(Expr::value(now)),
							),
					)
					.add(Expr::col("purge_pending").eq(true))
					.add(Expr::col("erasure_pending").eq(true)),
			)
			.cond_where(
				Condition::any()
					.add(Expr::col("maintenance_at").is_null())
					.add(Expr::col("maintenance_at").lte(Expr::value(now))),
			)
			.order_by("maintenance_at", Order::Asc)
			.order_by("run_id", Order::Asc)
			.limit(64)
			.to_string(PostgresQueryBuilder);
		let jobs: Vec<(String, Uuid)> = native::query_as(&sql)
			.columns(&["tenant", "run_id"])
			.fetch_all(self.pool.in_scope(&scope))
			.await?;
		let width = self.pool.usage().max.saturating_sub(1).clamp(1, 2) as usize;
		stream::iter(jobs)
			.for_each_concurrent(width, |(tenant, run)| async move {
				if let Err(error) = self.maintain_journal(&tenant, run).await {
					tracing::error!(%run,%error,"Context Journal maintenance failed; retrying");
					if let Err(error) = self.retry_journal(&tenant, run).await {
						tracing::error!(%run,%error,"Context Journal retry scheduling failed");
					}
				}
			})
			.await;
		Ok(())
	}

	async fn retry_journal(&self, tenant: &str, run: Uuid) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		let row = locked(&mut tx, run).await?;
		let attempts =
			row.try_get::<Option<i32>>("archive_failures")?
				.unwrap_or_default()
				.clamp(0, 7) + 1;
		let retry = Utc::now() + Duration::seconds(30_i64 << (attempts - 1));
		native::query(
			&Query::update()
				.table(JOURNALS)
				.value("archive_failures", attempts)
				.value("maintenance_at", retry)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		tx.commit().await
	}

	async fn maintain_journal(&self, tenant: &str, run: Uuid) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		let mut tx = self.pool.begin(&scope).await?;
		let now = Utc::now();
		let row = locked(&mut tx, run).await?;
		if row
			.try_get::<Option<DateTime<Utc>>>("maintenance_at")?
			.is_some_and(|at| at > now)
		{
			return Ok(());
		}
		let state: JournalState = row.try_get("journal_state")?;
		let mut claim = Query::update();
		if state == JournalState::Closed
			&& row
				.try_get::<Option<DateTime<Utc>>>("hard_ttl_at")?
				.is_none()
		{
			let closed: DateTime<Utc> = row.try_get("closed_at")?;
			claim.value("hard_ttl_at", closed + Duration::days(14));
		}
		claim
			.table(JOURNALS)
			.value(
				"maintenance_at",
				now + Duration::minutes(if state == JournalState::Archived {
					60
				} else {
					5
				}),
			)
			.and_where(Expr::col("run_id").eq(Expr::value(run)));
		if state == JournalState::Archived && due(&mut *tx, &row).await? {
			claim
				.value("journal_state", "Expired")
				.value("expired_at", now)
				.value("purge_pending", true);
		}
		native::query(&claim.to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await?;
		tx.commit().await?;
		if row.try_get::<Option<bool>>("erasure_pending")? == Some(true) {
			return self.erase_run_journal(tenant, run).await;
		}
		if state == JournalState::Closed {
			self.close_archive(&scope, tenant, run).await?;
		}
		self.prune_journal(&scope, tenant, run).await
	}

	async fn close_archive(&self, scope: &TenancyScope, tenant: &str, run: Uuid) -> Result<()> {
		let mut tx = self.pool.begin(scope).await?;
		let mode = policy(&mut *tx, tenant).await?.journal_archive;
		if !Self::journal_evidence_released(&mut tx, run).await? {
			return Ok(());
		}
		let row = locked(&mut tx, run).await?;
		let last: i64 = row.try_get("last_seq")?;
		let Some((_, hard)) = eligible(&row)? else {
			return Ok(());
		};
		let rows = if mode != ArchiveMode::Disabled {
			native::query(
				&Query::select()
					.columns(["seq", "origin", "event", "digest"])
					.from(EVENTS)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.order_by("seq", Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut *tx)
			.await?
		} else {
			vec![]
		};
		tx.commit().await?;
		let mut archive = None;
		if mode != ArchiveMode::Disabled {
			let bytes = tokio::task::spawn_blocking(move || compress(run, last, rows))
				.await
				.map_err(|e| Error::Internal(e.to_string()))??;
			let key = digest(&bytes);
			let size = bytes.len() as i64;
			let mut tx = self.pool.begin(scope).await?;
			let staged = locked(&mut tx, run).await?;
			if staged.try_get::<JournalState>("journal_state")? != JournalState::Closed
				|| staged.try_get::<i64>("last_seq")? != last
			{
				return Ok(());
			}
			if let Some(old) = staged.try_get::<Option<String>>("archive_digest")?
				&& old != key.to_string()
			{
				self.delete_archive(tenant, &old).await?;
			}
			native::query(
				&Query::update()
					.table(JOURNALS)
					.value("archive_digest", key.to_string())
					.value("archive_bytes", size)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			tx.commit().await?;
			archive = Some((key, bytes));
		}
		// The Run lock serializes the actual PUT with erasure cleanup. The
		// tombstone itself needs only the journal lock and can preempt the PUT.
		let mut tx = self.pool.begin(scope).await?;
		native::query(
			&Query::select()
				.column("id")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.lock(LockType::NoKeyUpdate)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await?;
		let mut uploaded = false;
		if let Some((key, bytes)) = archive {
			let staged = native::query(
				&Query::select()
					.column("run_id")
					.from(JOURNALS)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.and_where(Expr::col("journal_state").eq("Closed"))
					.and_where(Expr::col("archive_digest").eq(key.to_string()))
					.and_where(Expr::col("last_seq").eq(last))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?;
			if staged.is_none() {
				return Ok(());
			}
			let size = bytes.len() as u64;
			let result = tokio::time::timeout(TIMEOUT, async {
				let blobs = self.capabilities.blob_store().await?;
				blobs
					.put_if_absent(tenant, key, size, Box::pin(std::io::Cursor::new(bytes)))
					.await?;
				verified(&*blobs, tenant, key, size).await?;
				Ok::<_, Error>(())
			})
			.await
			.unwrap_or_else(|_| Err(Error::Unavailable("journal upload timed out".into())));
			match result {
				Ok(()) => uploaded = true,
				Err(error) if mode.may_expire_without_archive(hard) => {
					tracing::warn!(%run,%error,"optional archive unavailable at hard TTL")
				}
				Err(error) => return Err(error),
			}
		}
		let current = policy(&mut *tx, tenant).await?.journal_archive;
		if !Self::journal_evidence_released(&mut tx, run).await? {
			return Ok(());
		}
		let row = locked(&mut tx, run).await?;
		let Some((outcome, hard)) = eligible(&row)? else {
			return Ok(());
		};
		if row.try_get::<i64>("last_seq")? != last
			|| current != mode
			|| (!uploaded && !current.may_expire_without_archive(hard))
		{
			return Ok(());
		}
		let mut publish = Query::update();
		publish
			.table(JOURNALS)
			.value("purge_pending", true)
			.value("archive_failures", 0)
			.value(
				"extraction_outcome",
				serde_json::to_value(outcome)?
					.as_str()
					.expect("unit variant"),
			)
			.and_where(Expr::col("run_id").eq(Expr::value(run)));
		if uploaded {
			publish
				.value("journal_state", "Archived")
				.value("archive_location", "blob_store")
				.value("archived_at", Utc::now());
		} else {
			publish
				.value("journal_state", "Expired")
				.value("expired_at", Utc::now());
		}
		native::query(&publish.to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await?;
		tx.commit().await
	}

	async fn delete_archive(&self, tenant: &str, key: &str) -> Result<()> {
		let key = key.parse().map_err(|_| corrupt())?;
		tokio::time::timeout(
			TIMEOUT,
			self.capabilities.blob_store().await?.delete(tenant, key),
		)
		.await
		.map_err(|_| Error::Unavailable("journal deletion timed out".into()))??;
		Ok(())
	}

	pub(super) async fn prune_journal(
		&self,
		scope: &TenancyScope,
		tenant: &str,
		run: Uuid,
	) -> Result<()> {
		loop {
			let mut tx = self.pool.begin(scope).await?;
			let row = locked(&mut tx, run).await?;
			let state: JournalState = row.try_get("journal_state")?;
			if row.try_get::<Option<bool>>("purge_pending")? != Some(true)
				|| row.try_get::<Option<bool>>("erasure_pending")? == Some(true)
				|| !matches!(
					state,
					JournalState::Archived | JournalState::Expired | JournalState::Erased
				) {
				return Ok(());
			}
			let keys = Query::select()
				.column("seq")
				.from(EVENTS)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.order_by("seq", Order::Asc)
				.limit(BATCH)
				.to_owned();
			let n = native::query(
				&Query::delete()
					.from_table(EVENTS)
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.and_where(Expr::col("seq").in_subquery(keys))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?
			.rows_affected();
			// Commit the final PostgreSQL batch independently. A failed
			// object delete leaves its durable key for the next attempt.
			if n == 0 {
				let mut finish = Query::update();
				finish
					.table(JOURNALS)
					.value("purge_pending", false)
					.value("maintenance_at", Utc::now() + Duration::hours(1))
					.and_where(Expr::col("run_id").eq(Expr::value(run)));
				if state != JournalState::Archived
					&& let Some(key) = row.try_get::<Option<String>>("archive_digest")?
				{
					self.delete_archive(tenant, &key).await?;
					finish
						.value("archive_digest", Option::<String>::None)
						.value("archive_location", Option::<String>::None)
						.value("archive_bytes", Option::<i64>::None);
				}
				native::query(&finish.to_string(PostgresQueryBuilder))
					.execute(&mut *tx)
					.await?;
				return tx.commit().await;
			}
			tx.commit().await?;
			tokio::task::yield_now().await;
		}
	}
}

pub(super) async fn locked(tx: &mut native::Transaction, run: Uuid) -> Result<native::Row> {
	native::query(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(JOURNALS)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await
}

fn eligible(row: &native::Row) -> Result<Option<(ExtractionOutcome, bool)>> {
	let now = Utc::now();
	let closed: DateTime<Utc> = row.try_get("closed_at")?;
	let hard = now
		>= row
			.try_get::<Option<DateTime<Utc>>>("hard_ttl_at")?
			.unwrap_or(closed + Duration::days(14));
	if !hard && now < row.try_get::<DateTime<Utc>>("grace_until")? {
		return Ok(None);
	}
	Ok(row
		.try_get::<ExtractionOutcome>("extraction_outcome")?
		.after_grace(hard)
		.map(|outcome| (outcome, hard)))
}
