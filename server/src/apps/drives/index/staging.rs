//! Private work is bound to a request (or a switch revision) and a worker.
//! Only a complete file can supply the public cache. Lost workers leave either
//! a complete file or a prefix whose paid inputs are reusable via dispatch receipts.
use super::*;
use crate::database::leased_settlement::{
	self, AttemptFence, AttemptState, OutcomeInquirySupport, PreDispatchProof,
	ReconciliationOutcome, ReleaseApplyOutcome, RetentionReason, RevocationDecision,
	SettlementDeadline, SettlementError, SettlementPolicy,
};
use chrono::{DateTime, Utc};
use reinhardt::query::SelectStatement;

mod publication;

pub(super) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

const BUILDS: &str = "drive_index_builds";
const INPUTS: &str = "drive_index_inputs";
const PARTS: &str = "drive_index_parts";

#[derive(Deserialize)]
struct Build {
	id: Uuid,
	target: String,
	revision: i64,
	owner: Option<Uuid>,
	lease_until: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Pin {
	id: Uuid,
	entry_id: Uuid,
	version: i64,
	digest: String,
	embedding_key: String,
	passage_count: Option<i64>,
	state: String,
}

pub(super) struct Claim {
	pub id: Uuid,
	pub owner: paid::DriveOwner,
	pub revision: i64,
	pub target: String,
}

pub(super) struct File {
	pub id: Uuid,
	pub entry: db::Entry,
}

pub(super) struct Plan {
	pub claim: Claim,
	pub missing: Vec<File>,
}

fn changed() -> Error {
	Error::Conflict("Drive index ownership or inputs changed".into())
}

fn builds(tenant: &str, work: IndexWork<'_>) -> SelectStatement {
	let mut query = db::select(BUILDS, tenant);
	match work {
		IndexWork::Personal(request) => {
			query.and_where(db::col("request_id").eq(Expr::value(request.id)));
		}
		IndexWork::Switch(revision) => {
			query
				.and_where(db::col("request_id").is_null())
				.and_where(db::col("revision").eq(revision));
		}
	}
	query
}

fn sources(tenant: &str, work: IndexWork<'_>) -> SelectStatement {
	let mut query = db::select("drive_entries", tenant);
	query
		.and_where(db::col("indexed").eq(true))
		.and_where(db::col("removed_in_version").is_null())
		.order_by(Alias::new("id"), Order::Asc);
	match work {
		IndexWork::Personal(request) => {
			query
				.and_where(db::col("drive_id").eq(Expr::value(request.drive_id)))
				.and_where(db::col("added_in_version").eq(request.version));
		}
		IndexWork::Switch(_) => {
			query.and_where(Expr::exists(ready_publication(tenant)));
		}
	}
	query
}

// Keep the original key for ordinary plain text. A digest interpreted as
// an image, document, unsupported type or another media type is a different
// computation. Bump the recipe when the extractor or passage rules change.
pub(super) fn cache_key(target: &str, file: &aidash_domain::drive::File) -> String {
	let extractor = if document(&file.media_type, &file.path) {
		"document"
	} else if !supported(&file.media_type, &file.path) {
		"unsupported"
	} else if file.media_type.starts_with("image/") {
		"image"
	} else if file.media_type == "text/plain" {
		return target.to_owned();
	} else {
		"text"
	};
	let recipe = aidash_domain::semantic::indexing::content_digest(
		&serde_json::json!(["drive-v1", extractor, file.media_type]).to_string(),
	);
	format!("{target}/{recipe}")
}

fn pins(tenant: &str, build: Uuid) -> SelectStatement {
	db::select(INPUTS, tenant)
		.and_where(db::col("build_id").eq(Expr::value(build)))
		.to_owned()
}

type Content = (String, String);

async fn published(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	live: &[db::Entry],
) -> Result<BTreeSet<Content>> {
	#[derive(Deserialize)]
	struct Cached {
		digest: String,
		embedding_key: String,
	}
	let mut cache = BTreeSet::new();
	for chunk in live.chunks(10_000) {
		let exists = Query::select()
			.expr(Expr::value(1))
			.from(Alias::new("drive_passages"))
			.and_where(db::col("tenant").eq(Expr::value(tenant)))
			.and_where(db::col("digest").equals(("drive_index_files", "digest")))
			.and_where(db::col("embedding_key").equals(("drive_index_files", "embedding_key")))
			.to_owned();
		let rows = db::rows::<Cached>(
			tx,
			db::select("drive_index_files", tenant)
				.and_where(db::col("digest").is_in(chunk.iter().map(|e| e.file.digest.as_str())))
				.and_where(db::col("state").is_in(["indexed", "not_indexed"]))
				.and_where(Expr::exists(exists)),
		)
		.await?;
		cache.extend(rows.into_iter().map(|row| (row.digest, row.embedding_key)));
	}
	Ok(cache)
}

struct Snapshot {
	missing: Vec<File>,
	complete: BTreeMap<Content, (Uuid, i64)>,
	unpinned: Vec<db::Entry>,
}

impl Snapshot {
	// Compare immutable entry identities, never paths. Removed entries cease to
	// contribute. A later ready publication is a new set, pinned only once the
	// preceding set has finished. It must also finish before Tenant activation.
	async fn read(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		work: IndexWork<'_>,
		build: Uuid,
		target: &str,
		lock: bool,
		deadline: Option<&SettlementDeadline>,
	) -> Result<Self> {
		let query = sources(tenant, work);
		let live = if lock {
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("drive_index_snapshot", &mut *tx)
						.await?,
				),
				None => None,
			};
			let held = crate::database::lock_order::queries::query_all_models::<db::Entry>(
				&mut *tx,
				crate::database::lock_order::LockResource::DriveEntries,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Share,
				Some(crate::database::lock_order::NonBlocking::Nowait),
				query,
				None,
			)
			.await;
			match guard {
				Some(guard) => guard.settle(&mut *tx, held).await?,
				None => held?,
			}
		} else {
			db::rows::<db::Entry>(tx, &query).await?
		};
		let cache = published(tx, tenant, &live).await?;
		let mut pinned: BTreeMap<_, _> = db::rows::<Pin>(tx, &pins(tenant, build))
			.await?
			.into_iter()
			.map(|pin| (pin.entry_id, pin))
			.collect();
		let mut complete = BTreeMap::new();
		let mut missing = Vec::new();
		let mut unpinned = Vec::new();
		let mut seen = BTreeSet::new();
		for entry in live {
			let Some(pin) = pinned.remove(&entry.id) else {
				unpinned.push(entry);
				continue;
			};
			let key = cache_key(target, &entry.file);
			if pin.version != entry.file.added_in_version
				|| pin.digest != entry.file.digest
				|| pin.embedding_key != key
			{
				return Err(changed());
			}
			let content = (pin.digest, key);
			if cache.contains(&content) {
				continue;
			}
			if let Some(count) = pin.passage_count {
				if count < 1 || !matches!(pin.state.as_str(), "indexed" | "not_indexed") {
					return Err(changed());
				}
				complete.insert(content, (pin.id, count));
			} else if seen.insert(content.clone()) {
				missing.push((content, File { id: pin.id, entry }));
			}
		}
		let missing = missing
			.into_iter()
			.filter_map(|(content, file)| (!complete.contains_key(&content)).then_some(file))
			.collect();
		Ok(Self {
			missing,
			complete,
			unpinned,
		})
	}

	fn ready(&self) -> bool {
		self.missing.is_empty() && self.unpinned.is_empty()
	}
}

async fn pin(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	claim: &Claim,
	entries: &[db::Entry],
) -> Result<()> {
	let rows = entries
		.iter()
		.map(|entry| {
			[
				Uuid::new_v4().into(),
				tenant.into(),
				claim.id.into(),
				entry.id.into(),
				entry.file.added_in_version.into(),
				entry.file.digest.clone().into(),
				cache_key(&claim.target, &entry.file).into(),
				"pending".into(),
			]
		})
		.collect();
	db::insert_batch(
		tx,
		INPUTS,
		[
			"id",
			"tenant",
			"build_id",
			"entry_id",
			"version",
			"digest",
			"embedding_key",
			"state",
		],
		rows,
	)
	.await
}

// Admission and expiry use the same clock even across worker hosts.
async fn now(tx: &mut dyn TransactionExecutor) -> Result<DateTime<Utc>> {
	let clock = Query::select()
		.expr(Expr::cust("clock_timestamp()"))
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar(&clock)
		.scalar_one(&mut *tx)
		.await
}

const LEASE: chrono::Duration = chrono::Duration::seconds(90);

/// Caller holds the request or pending setting. Each takeover installs a
/// fresh owner, including a retry of the same model and the same revision.
pub(super) async fn claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	work: IndexWork<'_>,
	target: String,
	revision: i64,
) -> Result<Option<Plan>> {
	let request_id = match work {
		IndexWork::Personal(request) => Some(request.id),
		IndexWork::Switch(_) => None,
	};
	let current = crate::database::lock_order::queries::query_optional_model::<Build>(
		tx,
		crate::database::lock_order::LockResource::DriveIndexBuilds,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		None,
		builds(tenant, work).to_owned(),
	)
	.await?;
	let clock = now(tx).await?;
	let mut existing = None;
	if let Some(build) = current {
		if build.target != target {
			// A new active model invalidates a personal build. The physical
			// receipts survive and cannot be used for a different model.
			db::delete(tx, BUILDS, tenant, db::col("id").eq(Expr::value(build.id))).await?;
		} else {
			if build.revision == revision && build.owner.is_some() && build.lease_until > clock {
				return Ok(None);
			}
			existing = Some(build);
		}
	}
	let id = if let Some(build) = &existing {
		build.id
	} else {
		// A Thread-only switch needs no Drive claim.
		if request_id.is_none()
			&& db::rows::<db::Entry>(tx, sources(tenant, work).limit(1))
				.await?
				.is_empty()
		{
			return Ok(None);
		}
		let id = Uuid::new_v4();
		db::insert(
			tx,
			BUILDS,
			[
				"id",
				"tenant",
				"request_id",
				"revision",
				"target",
				"lease_until",
			],
			[
				id.into(),
				tenant.into(),
				request_id.into_value(),
				revision.into(),
				target.clone().into(),
				clock.into(),
			],
		)
		.await?;
		id
	};
	let owner = Uuid::new_v4();
	let node = if let IndexWork::Personal(request) = work {
		Some(
			db::rows::<db::Drive>(
				tx,
				db::select("drives", tenant)
					.and_where(db::col("id").eq(Expr::value(request.drive_id))),
			)
			.await?
			.pop()
			.ok_or_else(changed)?
			.node,
		)
	} else {
		None
	};
	let claim = Claim {
		id,
		owner: paid::DriveOwner { token: owner, node },
		revision,
		target,
	};
	let mut snapshot = Snapshot::read(tx, tenant, work, id, &claim.target, false, None).await?;
	if snapshot.missing.is_empty() && !snapshot.unpinned.is_empty() {
		pin(tx, tenant, &claim, &snapshot.unpinned).await?;
		snapshot = Snapshot::read(tx, tenant, work, id, &claim.target, false, None).await?;
	}
	// Keep finished switches continuously available to the activation
	// transaction, even if Drive ticks continue while Threads catch up.
	if request_id.is_none() && snapshot.missing.is_empty() {
		if existing.is_some_and(|build| build.owner.is_some()) {
			db::update(tx, BUILDS, tenant, id, [("owner", Expr::null().into())]).await?;
		}
		return Ok(None);
	}
	db::update(
		tx,
		BUILDS,
		tenant,
		id,
		[
			("revision", Expr::value(revision).into()),
			("owner", Expr::value(owner).into()),
			("lease_until", Expr::value(clock + LEASE).into()),
		],
	)
	.await?;
	Ok(Some(Plan {
		claim,
		missing: snapshot.missing,
	}))
}

pub(super) async fn owned(tx: &mut dyn TransactionExecutor, request: &Pending) -> Result<bool> {
	let query = builds(&request.tenant, IndexWork::Personal(request))
		.and_where(db::col("owner").is_not_null())
		.and_where(db::col("lease_until").gt(Expr::cust("clock_timestamp()")))
		.to_owned();
	Ok(!db::rows::<Build>(tx, &query).await?.is_empty())
}

/// Whether durable paid or partial embedding work exists for this build.
/// When true, staging or publication commit failures must never release the
/// lease unsafely or discard staged parts or dispatch receipts.
pub(super) async fn has_paid_or_partial_work(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	build_id: Uuid,
	work_build: paid::Build,
) -> Result<bool> {
	let input_exists = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new(INPUTS))
		.and_where(Expr::col((Alias::new(INPUTS), Alias::new("tenant"))).eq(tenant))
		.and_where(
			Expr::col((Alias::new(INPUTS), Alias::new("build_id"))).eq(Expr::value(build_id)),
		)
		.and_where(
			Expr::col((Alias::new(INPUTS), Alias::new("id")))
				.equals((Alias::new(PARTS), Alias::new("input_id"))),
		)
		.to_owned();
	let parts = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new(PARTS))
		.and_where(Expr::col((Alias::new(PARTS), Alias::new("tenant"))).eq(tenant))
		.and_where(Expr::exists(input_exists))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	if crate::database::native::query(&parts)
		.fetch_optional(&mut *tx)
		.await?
		.is_some()
	{
		return Ok(true);
	}
	let completed = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new(INPUTS))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("build_id").eq(Expr::value(build_id)))
		.and_where(db::col("passage_count").is_not_null())
		.limit(1)
		.to_string(PostgresQueryBuilder);
	if crate::database::native::query(&completed)
		.fetch_optional(&mut *tx)
		.await?
		.is_some()
	{
		return Ok(true);
	}
	let attempts = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("embedding_attempts"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("build").eq(Expr::value(work_build.key())))
		.and_where(db::col("state").is_in(["sending", "uncertain", "saved"]))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query(&attempts)
		.fetch_optional(&mut *tx)
		.await?
		.is_some())
}

pub(super) async fn reconcile_release_with<RevokeFn, RevokeFut, ReleaseFn, ReleaseFut>(
	fence: AttemptFence,
	revocation_key: String,
	state: AttemptState,
	policy: SettlementPolicy,
	atomic_revoke: RevokeFn,
	apply_release: ReleaseFn,
) -> Result<ReconciliationOutcome>
where
	RevokeFn: FnMut(SettlementDeadline) -> RevokeFut,
	RevokeFut: Future<Output = Result<RevocationDecision>>,
	ReleaseFn: FnMut(PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: Future<Output = Result<ReleaseApplyOutcome>>,
{
	let revoke_retry_exhausted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let exhausted_flag = revoke_retry_exhausted.clone();
	let result = leased_settlement::reconcile_unpaid_release(
		"drive_index_release",
		fence.clone(),
		revocation_key.clone(),
		state,
		OutcomeInquirySupport::Unsupported,
		policy,
		|_fence| async move {
			match leased_settlement::retry_settlement("drive_index_revoke", policy, atomic_revoke)
				.await
			{
				Ok(decision) => Ok(decision),
				Err(SettlementError::RetryExhausted { error, .. }) => {
					exhausted_flag.store(true, std::sync::atomic::Ordering::Release);
					Err(error)
				}
				Err(other) => Err(other.into_error()),
			}
		},
		apply_release,
	)
	.await;
	match result {
		Ok(outcome) => Ok(outcome),
		Err(error) if revoke_retry_exhausted.load(std::sync::atomic::Ordering::Acquire) => {
			tracing::debug!(
				stage = "drive_index_revoke",
				subject = %fence.subject_id(),
				generation = fence.generation(),
				%revocation_key,
				%error,
				"deferring fenced Drive index revocation to next sweep"
			);
			Ok(ReconciliationOutcome::DeferredForNextSweep {
				fence,
				revocation_key,
			})
		}
		Err(error) => Err(error),
	}
}

impl Claim {
	pub(super) fn attempt_fence(&self, tenant: &str) -> AttemptFence {
		let generation = u64::try_from(self.revision.max(0)).unwrap_or(0);
		let attempt_key = format!(
			"drive-index:{}:{}:{}",
			self.id, self.owner.token, self.target
		);
		AttemptFence::new(tenant, self.id, attempt_key, generation)
	}

	pub(super) fn revocation_key(&self) -> String {
		format!(
			"drive-index:{}:{}:r{}:{}",
			self.id, self.owner.token, self.revision, self.target
		)
	}

	fn matches_build(&self, build: &Build) -> bool {
		build.owner == Some(self.owner.token)
			&& build.revision == self.revision
			&& build.target == self.target
	}

	pub(super) async fn lock_with_deadline(
		&self,
		tx: &mut dyn TransactionExecutor,
		deadline: &SettlementDeadline,
		stage: &'static str,
		tenant: &str,
	) -> Result<()> {
		let query = db::select(BUILDS, tenant)
			.and_where(db::col("id").eq(Expr::value(self.id)))
			.and_where(db::col("owner").eq(Expr::value(self.owner.token)))
			.and_where(db::col("revision").eq(self.revision))
			.and_where(db::col("target").eq(Expr::value(&self.target)))
			.and_where(db::col("lease_until").gt(Expr::cust("clock_timestamp()")))
			.to_owned();
		let guard = deadline.begin_lock(stage, &mut *tx).await?;
		let held = crate::database::lock_order::query_optional(
			&mut *tx,
			crate::database::lock_order::LockResource::DriveIndexBuilds,
			vec![crate::database::lock_order::LockKey::Uuid(self.id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
			None,
		)
		.await;
		guard.settle(&mut *tx, held).await?.ok_or_else(changed)?;
		Ok(())
	}

	async fn lock_for_release_with_deadline(
		&self,
		tx: &mut dyn TransactionExecutor,
		deadline: &SettlementDeadline,
		stage: &'static str,
		tenant: &str,
	) -> Result<Option<Build>> {
		let query = db::select(BUILDS, tenant)
			.and_where(db::col("id").eq(Expr::value(self.id)))
			.to_owned();
		let guard = deadline.begin_lock(stage, &mut *tx).await?;
		let held = crate::database::lock_order::queries::query_optional_model::<Build>(
			&mut *tx,
			crate::database::lock_order::LockResource::DriveIndexBuilds,
			vec![crate::database::lock_order::LockKey::Uuid(self.id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await;
		guard.settle(&mut *tx, held).await
	}

	async fn clear_owner_fenced(
		&self,
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<bool> {
		let (sql, values) = Query::update()
			.table(Alias::new(BUILDS))
			.value_expr(Alias::new("owner"), Expr::null())
			.and_where(db::col("tenant").eq(Expr::value(tenant)))
			.and_where(db::col("id").eq(Expr::value(self.id)))
			.and_where(db::col("owner").eq(Expr::value(self.owner.token)))
			.and_where(db::col("revision").eq(self.revision))
			.and_where(db::col("target").eq(Expr::value(&self.target)))
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await?
			.rows_affected
			== 1)
	}

	pub(super) async fn renew(&self, store: &Store, tenant: &str) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		leased_settlement::retry_settlement("drive_index_renew", SETTLE_POLICY, |deadline| {
			let scope = scope.clone();
			async move {
				store
					.pool
					.atomic(&scope, async |tx| {
						self.lock_with_deadline(tx, &deadline, "drive_index_renew", tenant)
							.await?;
						let deadline = now(tx).await? + LEASE;
						db::update(
							tx,
							BUILDS,
							tenant,
							self.id,
							[("lease_until", Expr::value(deadline).into())],
						)
						.await
					})
					.await
			}
		})
		.await
		.map_err(SettlementError::into_error)
	}

	pub(super) async fn release(&self, store: &Store, tenant: &str) -> Result<()> {
		let scope = TenancyScope::tenant(tenant)?;
		leased_settlement::retry_settlement("drive_index_release", SETTLE_POLICY, |deadline| {
			let scope = scope.clone();
			async move {
				store
					.pool
					.atomic(&scope, async |tx| {
						let Some(build) = self
							.lock_for_release_with_deadline(
								tx,
								&deadline,
								"drive_index_release",
								tenant,
							)
							.await?
						else {
							return Ok(());
						};
						if !self.matches_build(&build) {
							return Ok(());
						}
						let _ = self.clear_owner_fenced(tx, tenant).await?;
						Ok(())
					})
					.await
			}
		})
		.await
		.map_err(SettlementError::into_error)
	}

	/// Safely reconcile lease release through `LeasedSettlement`.
	/// Retains the lease whenever paid/partial embedding work exists or the
	/// attempt is past `ReservedNeverDispatched`, and preserves the generation
	/// fence across transient `55P03` failures and takeovers.
	pub(super) async fn reconcile_release(
		&self,
		store: &Store,
		tenant: &str,
		work_build: paid::Build,
		state: AttemptState,
	) -> Result<ReconciliationOutcome> {
		let scope = TenancyScope::tenant(tenant)?;
		let fence = self.attempt_fence(tenant);
		let revocation_key = self.revocation_key();
		let expected_fence = fence.clone();
		reconcile_release_with(
			fence,
			revocation_key,
			state,
			SETTLE_POLICY,
			|deadline| {
				let scope = scope.clone();
				async move {
					store
						.pool
						.atomic(&scope, async |tx| {
							let Some(build) = self
								.lock_for_release_with_deadline(
									tx,
									&deadline,
									"drive_index_revoke",
									tenant,
								)
								.await?
							else {
								return Ok(RevocationDecision::AlreadyRevokedNeverDispatched);
							};
							if build.owner.is_none() {
								return Ok(RevocationDecision::AlreadyRevokedNeverDispatched);
							}
							if !self.matches_build(&build) {
								return Ok(RevocationDecision::Retain(
									RetentionReason::FenceMismatch,
								));
							}
							if has_paid_or_partial_work(tx, tenant, self.id, work_build).await? {
								return Ok(RevocationDecision::Retain(
									RetentionReason::ReceiptPresent,
								));
							}
							if self.clear_owner_fenced(tx, tenant).await? {
								Ok(RevocationDecision::RevokedNeverDispatched)
							} else {
								Ok(RevocationDecision::Retain(RetentionReason::FenceMismatch))
							}
						})
						.await
				}
			},
			|proof, deadline| {
				let scope = scope.clone();
				let expected_fence = expected_fence.clone();
				async move {
					if let Err(reason) = leased_settlement::verify_fence(&proof, &expected_fence) {
						return Ok(ReleaseApplyOutcome::Retained(reason));
					}
					store
						.pool
						.atomic(&scope, async |tx| {
							let Some(build) = self
								.lock_for_release_with_deadline(
									tx,
									&deadline,
									"drive_index_release",
									tenant,
								)
								.await?
							else {
								return Ok(ReleaseApplyOutcome::AlreadyReleased);
							};
							if build.owner.is_none() {
								return Ok(ReleaseApplyOutcome::AlreadyReleased);
							}
							if !self.matches_build(&build) {
								return Ok(ReleaseApplyOutcome::Retained(
									RetentionReason::FenceMismatch,
								));
							}
							if has_paid_or_partial_work(tx, tenant, self.id, work_build).await? {
								return Ok(ReleaseApplyOutcome::Retained(
									RetentionReason::ReceiptPresent,
								));
							}
							if self.clear_owner_fenced(tx, tenant).await? {
								Ok(ReleaseApplyOutcome::Released)
							} else {
								Ok(ReleaseApplyOutcome::Retained(
									RetentionReason::FenceMismatch,
								))
							}
						})
						.await
				}
			},
		)
		.await
	}
}

/// Vectors become durable in the paid ledger as soon as the provider returns.
/// Buffer only a bounded number of passages. A truncated stream leaves no
/// completion marker, even when its last full buffer has already committed.
#[derive(Default)]
pub(super) struct Parts {
	rows: Vec<[reinhardt::query::Value; 8]>,
	count: i64,
}

enum Batch<'a> {
	Prefix,
	Complete(Option<&'a str>),
}

impl Parts {
	pub(super) async fn push(
		&mut self,
		op: &Embedding<'_>,
		passage: Option<&aidash_application::drive::OwnedPassage>,
		vector: Vec<f32>,
	) -> Result<()> {
		self.rows.push([
			Uuid::new_v4().into(),
			op.tenant.into(),
			op.input.into(),
			self.count.into(),
			passage.map(|p| p.start_line as i64).into_value(),
			passage.map(|p| p.end_line as i64).into_value(),
			passage.map(|p| p.text.clone()).into_value(),
			serde_json::to_value(vector)?.into(),
		]);
		self.count += 1;
		if self.rows.len() >= 32 {
			self.flush(op, Batch::Prefix).await?;
		}
		Ok(())
	}

	pub(super) async fn finish(mut self, op: &Embedding<'_>, reason: Option<&str>) -> Result<()> {
		if self.count == 0 {
			// Empty and unsupported inputs keep the legacy empty-vector marker.
			self.push(op, None, vec![]).await?;
		}
		self.flush(op, Batch::Complete(reason)).await
	}

	async fn flush(&mut self, op: &Embedding<'_>, batch: Batch<'_>) -> Result<()> {
		let tenant = op.tenant;
		let first = self.count == self.rows.len() as i64;
		let rows = std::mem::take(&mut self.rows);
		let count = self.count;
		let scope = TenancyScope::tenant(tenant)?;
		let reason = match batch {
			Batch::Complete(reason) => Some(reason.map(str::to_owned)),
			Batch::Prefix => None,
		};
		leased_settlement::retry_settlement("drive_index_parts_flush", SETTLE_POLICY, |deadline| {
			let rows = rows.clone();
			let reason = reason.clone();
			let scope = scope.clone();
			async move {
				op.store
					.pool
					.atomic(&scope, async |tx| {
						op.claim
							.lock_with_deadline(tx, &deadline, "drive_index_parts_flush", tenant)
							.await?;
						if first {
							// A previous worker may have died mid-file. The new stream
							// must not inherit a stale suffix from that extraction.
							db::delete(
								tx,
								PARTS,
								tenant,
								db::col("input_id").eq(Expr::value(op.input)),
							)
							.await?;
						}
						db::insert_batch(
							tx,
							PARTS,
							[
								"id",
								"tenant",
								"input_id",
								"ordinal",
								"start_line",
								"end_line",
								"body",
								"vector",
							],
							rows,
						)
						.await?;
						if let Some(reason) = reason {
							let state = if reason.is_some() {
								"not_indexed"
							} else {
								"indexed"
							};
							db::update(
								tx,
								INPUTS,
								tenant,
								op.input,
								[
									("passage_count", Expr::value(count).into()),
									("state", Expr::value(state).into()),
									("reason", Expr::value(reason).into()),
								],
							)
							.await?;
						}
						Ok(())
					})
					.await
			}
		})
		.await
		.map_err(SettlementError::into_error)
	}
}

pub(super) async fn waiting(
	store: &Store,
	tenant: &str,
	claim: &Claim,
	files: &[&File],
	reason: &str,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	leased_settlement::retry_settlement("drive_index_waiting", SETTLE_POLICY, |deadline| {
		let scope = scope.clone();
		async move {
			store
				.pool
				.atomic(&scope, async |tx| {
					claim
						.lock_with_deadline(tx, &deadline, "drive_index_waiting", tenant)
						.await?;
					for file in files {
						db::update(
							tx,
							INPUTS,
							tenant,
							file.id,
							[
								("state", Expr::value("waiting").into()),
								("reason", Expr::value(reason).into()),
							],
						)
						.await?;
					}
					Ok(())
				})
				.await
		}
	})
	.await
	.map_err(SettlementError::into_error)
}

pub(super) async fn publish_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	request: &Pending,
	claim: &Claim,
) -> Result<()> {
	let tenant = &request.tenant;
	claim
		.lock_with_deadline(tx, deadline, "drive_index_publish", tenant)
		.await?;
	let snapshot = Snapshot::read(
		tx,
		tenant,
		IndexWork::Personal(request),
		claim.id,
		&claim.target,
		true,
		Some(deadline),
	)
	.await?;
	publication::adopt(tx, tenant, claim.id, snapshot).await
}

pub(super) async fn switch(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	target: &EmbeddingRef,
	revision: i64,
	publish: bool,
) -> Result<bool> {
	let settings = embedding_settings::read(tx, tenant).await?;
	let work = IndexWork::Switch(revision);
	if settings.revision != revision
		|| settings.pending.as_ref() != Some(target)
		|| paid::blocked(tx, tenant, work.build()).await?
	{
		return Ok(false);
	}
	let query = builds(tenant, work);
	let found = if publish {
		crate::database::lock_order::queries::query_optional_model::<Build>(
			tx,
			crate::database::lock_order::LockResource::DriveIndexBuilds,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?
	} else {
		db::rows::<Build>(tx, &query).await?.pop()
	};
	let Some(build) = found else {
		// A Thread-only Tenant need not wait for a Drive worker.
		return Ok(db::rows::<db::Entry>(tx, sources(tenant, work).limit(1))
			.await?
			.is_empty());
	};
	if build.target != embedding_key(target) || build.owner.is_some() {
		return Ok(false);
	}
	let snapshot = Snapshot::read(tx, tenant, work, build.id, &build.target, publish, None).await?;
	if !snapshot.ready() {
		return Ok(false);
	}
	if publish {
		publication::adopt(tx, tenant, build.id, snapshot).await?;
	}
	Ok(true)
}

pub(super) async fn progress(
	tx: &mut dyn TransactionExecutor,
	request: &Pending,
) -> Result<Option<Progress>> {
	let tenant = &request.tenant;
	let work = IndexWork::Personal(request);
	let Some(build) = db::rows::<Build>(tx, &builds(tenant, work)).await?.pop() else {
		return Ok(None);
	};
	let settings = embedding_settings::read(tx, tenant).await?;
	if embedding_key(&settings.active) != build.target {
		return Ok(None);
	}
	let live = db::rows::<db::Entry>(tx, &sources(tenant, work)).await?;
	let mut completed = published(tx, tenant, &live).await?;
	let pinned = db::rows::<Pin>(tx, &pins(tenant, build.id)).await?;
	let current: BTreeSet<_> = live.iter().map(|entry| entry.id).collect();
	let mut files = Vec::new();
	for pin in pinned {
		if !current.contains(&pin.entry_id) {
			continue;
		}
		let content = (pin.digest, pin.embedding_key);
		if pin.passage_count.is_some() {
			completed.insert(content.clone());
		}
		files.push(content);
	}
	if files.is_empty() {
		return Ok(None);
	}
	Ok(Some(Progress {
		version: request.version,
		total: files.len() as i64,
		prepared: files.iter().filter(|key| completed.contains(*key)).count() as i64,
	}))
}

/// Discard temporary copies once their source expires or the build ends.
/// Reusable paid results follow normal digest retention independently.
pub(crate) async fn retain(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	let entry = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("drive_entries"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("id").equals((INPUTS, "entry_id")))
		.to_owned();
	db::delete(tx, INPUTS, tenant, Expr::not_exists(entry).into()).await?;
	let request = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("drive_index_requests"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("id").equals((BUILDS, "request_id")))
		.and_where(db::col("state").is_in(["pending", "confirmed", "awaiting_confirmation"]))
		.to_owned();
	let switch = Query::select()
		.expr(Expr::value(1))
		.from(Alias::new("tenant_embedding_settings"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("revision").equals((BUILDS, "revision")))
		.and_where(db::col("pending").is_not_null())
		.to_owned();
	db::delete(
		tx,
		BUILDS,
		tenant,
		db::col("request_id")
			.is_not_null()
			.and(Expr::not_exists(request))
			.or(db::col("request_id")
				.is_null()
				.and(Expr::not_exists(switch))),
	)
	.await
}

pub(super) async fn waits(
	tx: &mut dyn TransactionExecutor,
	request: &Pending,
	target: &str,
	files: &[aidash_domain::drive::File],
) -> Result<Vec<FileIndexState>> {
	let tenant = &request.tenant;
	let work = IndexWork::Personal(request);
	let Some(build) = db::rows::<Build>(
		tx,
		builds(tenant, work).and_where(db::col("target").eq(Expr::value(target))),
	)
	.await?
	.pop() else {
		return Ok(Vec::new());
	};
	#[derive(Deserialize)]
	struct Wait {
		entry_id: Uuid,
		reason: Option<String>,
	}
	let rows = db::rows::<Wait>(
		tx,
		pins(tenant, build.id).and_where(db::col("state").eq("waiting")),
	)
	.await?;
	if rows.is_empty() {
		return Ok(Vec::new());
	}
	let paths: BTreeMap<_, _> = db::rows::<db::Entry>(
		tx,
		sources(tenant, work).and_where(
			db::col("path").is_in(
				files
					.iter()
					.filter(|f| f.added_in_version == request.version)
					.map(|f| f.path.as_str()),
			),
		),
	)
	.await?
	.into_iter()
	.map(|e| (e.id, e.file.path))
	.collect();
	Ok(rows
		.into_iter()
		.filter_map(|wait| {
			Some(FileIndexState {
				path: paths.get(&wait.entry_id)?.clone(),
				state: "waiting".into(),
				reason: wait.reason,
			})
		})
		.collect())
}
