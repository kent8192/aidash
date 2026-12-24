//! Moves Closed journals out of PostgreSQL (ADR 0243). An archive is staged like
//! every other Tenant blob (ADR 0255): its bytes are uploaded and read back without
//! an open transaction, and the transaction that publishes the archive makes the
//! journal row their owner. Expiry and erasure only clear that row. The blob
//! collection then deletes the bytes and returns their quota.
use super::{EVENTS, HistoryEntry, has_memory_notice};
use crate::{
	Error, Result,
	apps::execution::repositories::blob_fencing::{
		self,
		staging::{self, Planned, Purpose, Reservations},
	},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::{self, Transaction},
		provider_io,
	},
	store::Store,
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobReader, BlobSource, FencedBlobs, StorageGeneration},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	capabilities::Digest,
	context::lifecycle::{ArchiveMode, ExtractionOutcome, JournalState},
};
use chrono::{DateTime, Duration, Utc};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use reinhardt::query::{
	Condition, Expr, ExprTrait, Func, IntoIden as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr, UpdateStatement,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
	collections::HashMap,
	io::{BufRead, BufReader, Write},
	num::NonZeroUsize,
	sync::Arc,
};
use uuid::Uuid;

pub(super) const JOURNALS: &str = "run_context_journals";
/// Events deleted per transaction.
const BATCH: u64 = 128;
/// Runs handled at once.
const WIDTH: usize = 2;
/// Runs found per pass.
const PAGE: u64 = 64;
/// Hard TTL of a journal that was closed without one.
const HARD_TTL_DAYS: i64 = 14;
const UPLOAD: std::time::Duration = std::time::Duration::from_secs(300);
const DOWNLOAD: std::time::Duration = std::time::Duration::from_secs(30);
const PASS: std::time::Duration = std::time::Duration::from_secs(10);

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

/// The compressed archive, held in memory for its upload.
struct Archive(Digest, Arc<Vec<u8>>);

#[async_trait::async_trait]
impl BlobSource for Archive {
	async fn open(&self, digest: Digest, _size: u64) -> aidash_application::Result<BlobReader> {
		if digest != self.0 {
			return Err(aidash_application::Error::NotFound(format!(
				"journal archive {digest}"
			)));
		}
		Ok(Box::pin(std::io::Cursor::new(self.1.as_ref().clone())))
	}
}

/// Where the archive of a journal is stored. Two reads that return the same
/// reference saw the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reference {
	tenant: String,
	run: Uuid,
	digest: Digest,
	generation: StorageGeneration,
	size: u64,
	last: i64,
}

async fn policy(
	tx: &mut Transaction,
	tenant: &str,
) -> Result<crate::apps::identity::repositories::execution_settings::Stored> {
	crate::apps::identity::repositories::execution_settings::get(&mut **tx, tenant).await
}

fn due(row: &native::Row, days: u32) -> Result<bool> {
	let archived: DateTime<Utc> = row.try_get("archived_at")?;
	Ok(archived + Duration::days(days.into()) <= Utc::now())
}

/// The archive that holds the events of this journal, or `None` while PostgreSQL
/// has them. The row stays locked until the caller's transaction ends, so no
/// maintenance removes the events before they are read.
pub(super) async fn reference(tx: &mut Transaction, run: Uuid) -> Result<Option<Reference>> {
	let row = locked(tx, run, LockMode::Share).await?;
	match row.try_get::<JournalState>("journal_state")? {
		JournalState::Active | JournalState::Closed => return Ok(None),
		JournalState::Archived => {}
		JournalState::Expired | JournalState::Erased => return Err(Error::JournalExpired),
	}
	let tenant: String = row.try_get("tenant")?;
	if due(&row, policy(tx, &tenant).await?.journal_archive_days)? {
		return Err(Error::JournalExpired);
	}
	let key: String = row.try_get("archive_digest")?;
	let size: i64 = row.try_get("archive_bytes")?;
	let Some((stored, generation)) = blob_fencing::catalogued(tx, &tenant, &key).await? else {
		return Err(corrupt());
	};
	if stored != size {
		return Err(corrupt());
	}
	Ok(Some(Reference {
		run,
		digest: key.parse().map_err(|_| corrupt())?,
		generation,
		size: u64::try_from(size).map_err(|_| corrupt())?,
		last: row.try_get("last_seq")?,
		tenant,
	}))
}

/// Download and check an archive. The caller holds no transaction, and checks
/// the reader's authority and the reference again before it returns anything.
pub(super) async fn read(store: &Store, archive: Reference) -> Result<Vec<HistoryEntry>> {
	let blobs = store.capabilities.blob_store().await?;
	let Reference {
		tenant,
		run,
		digest: key,
		generation,
		size,
		last,
	} = archive;
	let bytes = provider_io::blob_io(move |outside| {
		Box::pin(async move {
			let deadline = outside.deadline(DOWNLOAD);
			deadline
				.run(async {
					let mut bytes = Vec::new();
					blobs
						.read_generation(outside, &tenant, key, generation, None, &mut bytes)
						.await?
						.ok_or_else(|| Error::Unavailable("journal archive is missing".into()))?;
					Ok::<_, Error>(bytes)
				})
				.await
				.map_err(|_| Error::Unavailable("journal download timed out".into()))?
		})
	})
	.await?;
	tokio::task::spawn_blocking(move || {
		if bytes.len() as u64 != size || digest(&bytes) != key {
			return Err(corrupt());
		}
		decode(run, last, bytes)
	})
	.await
	.map_err(|e| Error::Internal(e.to_string()))?
}

/// What one transaction read of a journal that may leave PostgreSQL.
struct Prepared {
	mode: ArchiveMode,
	hard: bool,
	last: i64,
	rows: Vec<native::Row>,
}

impl Store {
	/// Runs until the server stops.
	pub(crate) async fn run_journal_maintenance(
		self,
		mut stopping: tokio::sync::watch::Receiver<bool>,
	) -> Result<()> {
		while !*stopping.borrow() {
			let swept = crate::database::run_owner(crate::database::run_root(async |outside| {
				self.sweep_context_journals(outside).await
			}))
			.await;
			if let Err(error) = swept {
				tracing::warn!(%error, "Context Journal sweep failed");
			}
			let _ = tokio::time::timeout(PASS, stopping.changed()).await;
		}
		Ok(())
	}

	/// Discovery is deployment-wide. All work on a Run re-enters its Tenant's
	/// scope, so Database fair share applies to each batch.
	pub async fn sweep_context_journals(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		let now = Utc::now();
		// Pending extraction and retained archives are left out by the query.
		// Otherwise a full page of them could hide Runs that became due.
		let days = Func::coalesce(vec![
			Expr::col("journal_archive_days").into(),
			Expr::value(365).into(),
		]);
		let zero = || Expr::value(0_i32).into();
		let retention = SimpleExpr::FunctionCall(
			"make_interval".into_iden(),
			vec![zero(), zero(), zero(), days],
		);
		let settled = Condition::all()
			.add(Expr::col("grace_until").lte(Expr::value(now)))
			.add(Expr::col("extraction_outcome").is_not_in(["pending", "partial"]));
		let without_deadline = Condition::all()
			.add(Expr::col("hard_ttl_at").is_null())
			.add(Expr::col("closed_at").lte(Expr::value(now - Duration::days(HARD_TTL_DAYS))));
		let closed = Condition::all()
			.add(Expr::col("journal_state").eq("Closed"))
			.add(
				Condition::any()
					.add(settled)
					.add(Expr::col("hard_ttl_at").lte(Expr::value(now)))
					.add(without_deadline),
			);
		let archived = Condition::all()
			.add(Expr::col("journal_state").eq("Archived"))
			.add(
				Expr::col("archived_at")
					.add(retention)
					.lte(Expr::value(now)),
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
					.add(closed)
					.add(archived)
					.add(Expr::col("purge_pending").eq(true))
					.add(Expr::col("erasure_pending").eq(true)),
			)
			.cond_where(
				Condition::any()
					.add(Expr::col("maintenance_at").is_null())
					.add(Expr::col("maintenance_at").lte(Expr::value(now))),
			)
			// Every journal waits since the time it became due. Neither new ones nor
			// retries can hold back the others.
			.order_by_expr(
				SimpleExpr::from(Func::coalesce(vec![
					Expr::col("maintenance_at").into(),
					Expr::col("grace_until").into(),
				])),
				Order::Asc,
			)
			.order_by((JOURNALS, "run_id"), Order::Asc)
			.limit(PAGE)
			.to_string(PostgresQueryBuilder);
		let jobs: Vec<(String, Uuid)> = native::query_as(&sql)
			.columns(&["tenant", "run_id"])
			.fetch_all(self.pool.in_scope_with(outside, &scope))
			.await?;
		let results = provider_io::map_isolated_roots(jobs, WIDTH, |(tenant, run)| {
			let store = self.clone();
			move |outside: &mut OutsideTx| {
				Box::pin(async move {
					let Err(error) = store.maintain_journal(outside, &tenant, run).await else {
						return;
					};
					tracing::error!(%run, %error, "Context Journal maintenance failed; retrying");
					if outside.is_usable()
						&& let Err(error) = store.retry_journal(outside, &tenant, run).await
					{
						tracing::error!(%run, %error, "Context Journal retry was not scheduled");
					}
				}) as std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>>
			}
		})
		.await;
		if results.iter().any(|result| result.is_err()) {
			tracing::debug!("Context Journal maintenance ended early: the node is draining");
		}
		Ok(())
	}

	async fn retry_journal(&self, outside: &mut OutsideTx, tenant: &str, run: Uuid) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		self.pool
			.scoped_with(outside, &scope, async |tx| {
				let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
				let failures = row
					.try_get::<Option<i32>>("archive_failures")?
					.unwrap_or_default()
					.clamp(0, 7) + 1;
				update(tx, run, |update| {
					update.value("archive_failures", failures).value(
						"maintenance_at",
						Utc::now() + Duration::seconds(30_i64 << (failures - 1)),
					);
				})
				.await
			})
			.await
	}

	async fn maintain_journal(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		run: Uuid,
	) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		let claimed = self
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let now = Utc::now();
				let days = policy(tx, tenant).await?.journal_archive_days;
				let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
				if row
					.try_get::<Option<DateTime<Utc>>>("maintenance_at")?
					.is_some_and(|at| at > now)
				{
					return Ok(None);
				}
				let state: JournalState = row.try_get("journal_state")?;
				let erasing = row.try_get::<Option<bool>>("erasure_pending")? == Some(true);
				let deadline = (state == JournalState::Closed
					&& row
						.try_get::<Option<DateTime<Utc>>>("hard_ttl_at")?
						.is_none())
				.then(|| row.try_get::<DateTime<Utc>>("closed_at"))
				.transpose()?
				.map(|closed| closed + Duration::days(HARD_TTL_DAYS));
				let expires = state == JournalState::Archived && !erasing && due(&row, days)?;
				let notice = if expires {
					Some(summary(tx, run).await?)
				} else {
					None
				};
				update(tx, run, |update| {
					update.value("maintenance_at", now + Duration::minutes(5));
					if let Some(deadline) = deadline {
						update.value("hard_ttl_at", deadline);
					}
					if let Some(notice) = notice {
						update
							.value("journal_state", "Expired")
							.value("expired_at", now)
							.value("purge_pending", true)
							.value("provider_activity_summary", notice);
					}
				})
				.await?;
				Ok(Some((state, erasing)))
			})
			.await?;
		let Some((state, erasing)) = claimed else {
			return Ok(());
		};
		if erasing {
			return self.finish_erasure(outside, tenant, run).await;
		}
		if state == JournalState::Closed {
			self.remove_events_of_closed(outside, &scope, tenant, run)
				.await?;
		}
		self.prune_journal(outside, &scope, run).await
	}

	/// Publish the archive of a Closed journal, or expire it without one.
	async fn remove_events_of_closed(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		tenant: &str,
		run: Uuid,
	) -> Result<()> {
		let prepared = self
			.pool
			.scoped_with(outside, scope, async |tx| {
				let mode = policy(tx, tenant).await?.journal_archive;
				if !Self::journal_evidence_released(tx, run).await? {
					return Ok(None);
				}
				let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
				let Some((_, hard)) = eligible(&row)? else {
					return Ok(None);
				};
				let rows = if mode == ArchiveMode::Disabled {
					vec![]
				} else {
					native::query(
						&Query::select()
							.columns(["seq", "origin", "event", "digest"])
							.from(EVENTS)
							.and_where(Expr::col("run_id").eq(Expr::value(run)))
							.order_by("seq", Order::Asc)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **tx)
					.await?
				};
				Ok(Some(Prepared {
					mode,
					hard,
					last: row.try_get("last_seq")?,
					rows,
				}))
			})
			.await?;
		let Some(Prepared {
			mode,
			hard,
			last,
			rows,
		}) = prepared
		else {
			return Ok(());
		};
		let archive = if mode == ArchiveMode::Disabled {
			None
		} else {
			match self.stage_archive(tenant, run, last, rows).await {
				Ok(archive) => Some(archive),
				Err(error) if mode.may_expire_without_archive(hard) => {
					tracing::warn!(%run, %error, "optional archive unavailable at the hard TTL");
					None
				}
				Err(error) => return Err(error),
			}
		};
		let published = self
			.pool
			.scoped_with(outside, scope, async |tx| {
				// Lock the digest and the Tenant first, because this can wait for
				// them. The locks of the Run come earlier in the order, so they are
				// taken without waiting, and a conflict retries the publication.
				let current = policy(tx, tenant).await?.journal_archive;
				if let Some((reservations, ..)) = &archive {
					staging::lock(tx, reservations).await?;
				}
				if !Self::journal_evidence_released(tx, run).await? {
					return Ok(false);
				}
				let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
				let Some((outcome, hard)) = eligible(&row)? else {
					return Ok(false);
				};
				if row.try_get::<i64>("last_seq")? != last
					|| current != mode
					|| (archive.is_none() && !mode.may_expire_without_archive(hard))
				{
					return Ok(false);
				}
				let notice = summary(tx, run).await?;
				if let Some((reservations, ..)) = &archive {
					staging::promote(tx, reservations)
						.await
						.map_err(Error::from)?;
				}
				let outcome = serde_json::to_value(outcome)?;
				let outcome = outcome.as_str().expect("unit variant").to_owned();
				update(tx, run, |update| {
					update
						.value("purge_pending", true)
						.value("archive_failures", 0)
						.value("extraction_outcome", outcome)
						.value("provider_activity_summary", notice);
					match &archive {
						Some((_, digest, size)) => update
							.value("journal_state", "Archived")
							.value("archive_location", "blob_store")
							.value("archive_digest", digest.to_string())
							.value("archive_bytes", *size)
							.value("archived_at", Utc::now()),
						None => update
							.value("journal_state", "Expired")
							.value("expired_at", Utc::now()),
					};
				})
				.await?;
				Ok(true)
			})
			.await?;
		if !published && let Some((reservations, ..)) = &archive {
			staging::abandon(&self.pool, outside, reservations).await?;
		}
		Ok(())
	}

	/// Compress the events, store them under a reservation and read them back.
	/// A reservation that is left behind by a failure lapses with its lease.
	async fn stage_archive(
		&self,
		tenant: &str,
		run: Uuid,
		last: i64,
		rows: Vec<native::Row>,
	) -> Result<(Reservations, Digest, i64)> {
		let (bytes, key) = tokio::task::spawn_blocking(move || {
			let bytes = compress(run, last, rows)?;
			let key = digest(&bytes);
			Ok::<_, Error>((bytes, key))
		})
		.await
		.map_err(|e| Error::Internal(e.to_string()))??;
		let size = i64::try_from(bytes.len()).map_err(|_| corrupt())?;
		let blobs = self.capabilities.blob_store().await?;
		let (runtime, pool) = (self.capabilities.clone(), self.pool.clone());
		let tenant = tenant.to_owned();
		let reservations = provider_io::blob_io(move |outside| {
			Box::pin(async move {
				let deadline = outside.deadline(UPLOAD);
				deadline
					.run(async {
						let mut reservations = staging::reserve(
							&runtime,
							&pool,
							outside,
							outside,
							&tenant,
							Purpose::JournalArchive,
							run,
							&[Planned {
								digest: key,
								size: size as u64,
							}],
							&HashMap::new(),
						)
						.await?;
						staging::upload(
							&pool,
							blobs.clone(),
							outside,
							&mut reservations,
							Arc::new(Archive(key, Arc::new(bytes))),
							NonZeroUsize::MIN,
						)
						.await?;
						let generation = reservations.get(key).ok_or_else(corrupt)?.generation;
						if !blobs
							.verify_generation(outside, &tenant, key, generation, size as u64)
							.await?
						{
							return Err(Error::Unavailable("journal archive is missing".into()));
						}
						Ok(reservations)
					})
					.await
					.map_err(|_| Error::Unavailable("journal upload timed out".into()))?
			})
		})
		.await?;
		Ok((reservations, key, size))
	}

	/// Delete the events of a journal that no longer serves them, one short
	/// transaction per batch.
	pub(super) async fn prune_journal(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
	) -> Result<()> {
		loop {
			let more = self
				.pool
				.scoped_with(outside, scope, async |tx| {
					let row = locked(tx, run, LockMode::NoKeyUpdate).await?;
					let state: JournalState = row.try_get("journal_state")?;
					// An erasure marks the events once the Run has ended. It can still
					// wait for an operation then.
					let erasing = row.try_get::<Option<bool>>("erasure_pending")? == Some(true);
					if row.try_get::<Option<bool>>("purge_pending")? != Some(true)
						|| matches!(state, JournalState::Active | JournalState::Closed)
					{
						return Ok(false);
					}
					let keys = Query::select()
						.column("seq")
						.from(EVENTS)
						.and_where(Expr::col("run_id").eq(Expr::value(run)))
						.order_by("seq", Order::Asc)
						.limit(BATCH)
						.to_owned();
					let deleted = lock_order::execute_delete_for(
						&mut **tx,
						LockResource::RunContextEvents,
						vec![LockKey::Uuid(run)],
						true,
						|delete| {
							delete
								.and_where(Expr::col("run_id").eq(Expr::value(run)))
								.and_where(Expr::col("seq").in_subquery(keys));
						},
					)
					.await?;
					if deleted > 0 {
						return Ok(true);
					}
					update(tx, run, |update| {
						update.value("purge_pending", false).value(
							"maintenance_at",
							Utc::now()
								+ if erasing {
									Duration::seconds(super::erasure::UNSETTLED)
								} else {
									Duration::hours(1)
								},
						);
						if state != JournalState::Archived {
							// Nothing names the bytes any more, so they are collected.
							update
								.value("archive_digest", Option::<String>::None)
								.value("archive_location", Option::<String>::None)
								.value("archive_bytes", Option::<i64>::None);
						}
					})
					.await?;
					Ok(false)
				})
				.await?;
			if !more {
				return Ok(());
			}
			tokio::task::yield_now().await;
		}
	}
}

/// What stays known about the events once they have left PostgreSQL.
async fn summary(tx: &mut Transaction, run: Uuid) -> Result<Value> {
	Ok(json!({"memory_notice_received": has_memory_notice(&mut **tx, run).await?}))
}

/// The journal row, locked until the transaction ends.
pub(super) async fn locked(tx: &mut Transaction, run: Uuid, mode: LockMode) -> Result<native::Row> {
	lock_order::late::query_one(
		&mut **tx,
		LockResource::RunContextJournals,
		vec![LockKey::Uuid(run)],
		mode,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(JOURNALS)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_owned(),
	)
	.await
}

/// Change the journal row that [`locked`] holds.
pub(super) async fn update(
	tx: &mut Transaction,
	run: Uuid,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<()> {
	let changed = lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::RunContextJournals,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			build(update);
			update.and_where(Expr::col("run_id").eq(Expr::value(run)));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::NotFound("context journal".into()));
	}
	Ok(())
}

fn eligible(row: &native::Row) -> Result<Option<(ExtractionOutcome, bool)>> {
	let now = Utc::now();
	let closed: DateTime<Utc> = row.try_get("closed_at")?;
	let hard = now
		>= row
			.try_get::<Option<DateTime<Utc>>>("hard_ttl_at")?
			.unwrap_or(closed + Duration::days(HARD_TTL_DAYS));
	if !hard && now < row.try_get::<DateTime<Utc>>("grace_until")? {
		return Ok(None);
	}
	Ok(row
		.try_get::<ExtractionOutcome>("extraction_outcome")?
		.after_grace(hard)
		.map(|outcome| (outcome, hard)))
}
