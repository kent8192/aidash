//! One optimistic merge attempt plus durable staging reservation recovery.
//! Stage blobs under committed reservations with no transaction open during
//! I/O. Final publication checks both the observed write revisions and all
//! Run reads under the exact job claim owner.
use super::*;
use crate::database::lock_order::{LockMode, LockResource, NonBlocking, queries};
use aidash_domain::{
	drive::{BaseVersion, NewFile},
	merge::{self, ContentLoader, Resolution},
};
use dependencies::Reason;
use reinhardt::{
	db::orm::execution::convert_values,
	query::{OnConflict, PostgresQueryBuilder, QueryStatementBuilder},
};
use staging::StagingRow;
use tokio::io::AsyncReadExt;

#[derive(Serialize, Deserialize)]
pub(super) struct Prepared {
	pub(super) base: PublishBase,
	pub(super) changes: Vec<Change>,
	pub(super) evidence: Vec<dependencies::Evidence>,
	sources: BTreeSet<Uuid>,
	pub(super) changed_proposals: Vec<dependencies::Evidence>,
	observed_keys: Vec<(Option<String>, dependencies::Evidence)>,
}

impl Prepared {
	pub(super) fn retain_paths(&mut self, changes: &[Change]) {
		let paths: BTreeSet<_> = changes.iter().map(Change::path).collect();
		self.changes.retain(|change| paths.contains(change.path()));
		self.evidence.retain(|e| paths.contains(e.path.as_str()));
		self.changed_proposals
			.retain(|e| paths.contains(e.path.as_str()));
		self.observed_keys
			.retain(|(_, e)| paths.contains(e.path.as_str()));
		if let PublishBase::Paths(base) = &mut self.base {
			base.retain(|path, _| paths.contains(path.as_str()));
		}
	}

	pub(super) async fn recheck_goal(&mut self, access: &mut Access, run: &Run) -> Result<()> {
		if !self.changed_proposals.is_empty() {
			// The current Goal contract stores verdicts without artifact digest
			// references. A verdict on the previous proposal cannot certify new bytes.
			use crate::apps::workspaces::repositories::goals;
			let task = goals::locked_task(access.tx.as_mut(), run.task_id).await?;
			if let Some(goal) = task.goal.as_deref() {
				let detail = goals::detail(access.tx.as_mut(), &task).await?;
				if detail
					.verdicts
					.iter()
					.rev()
					.find(|v| v.run_id == run.id && v.goal == goal)
					.is_some_and(|v| v.judgment.verdict == aidash_domain::goal::Verdict::Met)
				{
					self.evidence.append(&mut self.changed_proposals);
				}
			}
		}
		Ok(())
	}

	pub(super) async fn revalidate(
		&mut self,
		access: &mut Access,
		run: &Run,
		drive: &db::Drive,
		grant: &db::Grant,
	) -> Result<()> {
		for id in &self.sources {
			if !db::source_visible(access, *id).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
		}
		if self.evidence.is_empty() {
			db::record_reads(access, run, self.sources.iter().copied()).await?;
		}
		for (observed, mut evidence) in self.observed_keys.drain(..) {
			if csv_key(access.tx.as_mut(), drive, grant, &evidence.path).await? != observed {
				evidence.current_version = drive.head;
				evidence.current_digest = db::find_file(access, drive, grant, &evidence.path, None)
					.await?
					.map(|entry| entry.file.digest);
				self.evidence.push(evidence);
			}
		}
		Ok(())
	}
}

struct Loaded(BTreeMap<String, Vec<u8>>);
impl ContentLoader for Loaded {
	type Error = ();
	fn load(&self, digest: &str) -> std::result::Result<&[u8], ()> {
		self.0.get(digest).map(Vec::as_slice).ok_or(())
	}
}

async fn csv_key(
	tx: &mut dyn TransactionExecutor,
	drive: &db::Drive,
	grant: &db::Grant,
	path: &str,
) -> Result<Option<String>> {
	#[derive(Deserialize)]
	struct Key {
		key_column: String,
	}
	let query = db::select("drive_csv_keys", &grant.tenant)
		.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
		.and_where(db::col("path").eq(Expr::value(path)))
		.to_owned();
	Ok(db::rows::<Key>(tx, &query)
		.await?
		.pop()
		.map(|k| k.key_column))
}

pub(super) async fn save_keys(
	tx: &mut dyn TransactionExecutor,
	drive: &db::Drive,
	grant: &db::Grant,
	keys: &BTreeMap<String, String>,
) -> Result<()> {
	for (path, key) in keys {
		dependencies::put(
			tx,
			"drive_csv_keys",
			["id", "tenant", "drive_id", "path", "key_column"],
			[
				Uuid::new_v4().into(),
				grant.tenant.clone().into(),
				drive.id.into(),
				path.clone().into(),
				key.clone().into(),
			],
			OnConflict::columns(["tenant", "drive_id", "path"].map(Alias::new))
				.update_columns([Alias::new("key_column")]),
		)
		.await?;
	}
	Ok(())
}

/// Recover staging reservations left by an earlier crashed or interrupted
/// claim owner. Live foreign reservations block takeover without burning
/// backoff; expired `'uploaded'` reservations with a matching catalogue blob
/// transfer cleanly to the new owner. Every other expired row stays for
/// `Staging::reserve` to replace or for the reaper: nothing here waits for the
/// blob store while the job is locked.
pub(super) async fn recover_staging(
	outside: &mut OutsideTx,
	staging: &Staging<'_>,
	owner: &Claim<'_>,
) -> Result<()> {
	let job = owner.job;
	let store = staging.store;
	let owner_token = owner.owner_token();
	let scope = TenancyScope::tenant(&job.tenant)?;
	let needed: BTreeMap<String, i64> = job
		.plan
		.files
		.iter()
		.filter_map(|file| {
			i64::try_from(file.size)
				.ok()
				.map(|size| (file.sha256.clone(), size))
		})
		.collect();
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			owner.require(tx.as_mut()).await?;
			let query = db::select("drive_job_staging", &job.tenant)
				.and_where(db::col("job_id").eq(Expr::value(job.id)))
				.order_by("id", Order::Asc)
				.to_owned();
			let rows = queries::query_all_models::<StagingRow>(
				tx.as_mut(),
				LockResource::DriveJobStaging,
				Vec::new(),
				LockMode::Update,
				Some(NonBlocking::Nowait),
				query,
				Some("id"),
			)
			.await?;
			if rows.is_empty() {
				return Ok(());
			}
			let now = ownership::now(tx.as_mut()).await?;
			let next_lease = now + ownership::LEASE;
			for row in rows {
				if row.owner_token == owner_token && row.lease_until > now {
					continue;
				}
				if row.owner_token != owner_token && row.lease_until > now {
					return Err(Error::SweepBusy("Drive staging"));
				}
				let reusable = row.state == aidash_domain::drive::pipeline::StagingState::Uploaded
					&& needed.get(row.digest.as_str()) == Some(&row.size)
					&& store
						.capabilities
						.drive_staging_blob_matches(tx, &row.tenant, &row.digest, row.size)
						.await?;
				if reusable {
					store
						.capabilities
						.ensure_drive_staging_upload(
							tx,
							&row.tenant,
							row.id,
							job.id,
							&row.digest,
							row.size,
							next_lease,
						)
						.await?;
					let (sql, values) = Query::update()
						.table("drive_job_staging")
						.value("owner_token", owner_token)
						.value("lease_until", next_lease)
						.and_where(db::col("tenant").eq(row.tenant.as_str()))
						.and_where(db::col("id").eq(Expr::value(row.id)))
						.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values)).await?;
				}
			}
			Ok(())
		})
		.await
}

/// Expire the staging rows of `current_owner` inside the caller's claim-locked
/// settlement or finalization transaction. An immediate retry then never waits
/// on its own lease, and the result commits whatever the blob store does: the
/// sweeps release the rows and delete unreferenced bytes afterwards.
pub(super) async fn expire_job_staging_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	job_id: Uuid,
	current_owner: Uuid,
) -> Result<()> {
	let query = Query::select()
		.column("id")
		.from("drive_job_staging")
		.and_where(db::col("tenant").eq(tenant))
		.and_where(db::col("job_id").eq(Expr::value(job_id)))
		.and_where(db::col("owner_token").eq(Expr::value(current_owner)))
		.order_by("id", Order::Asc)
		.to_owned();
	let ids = queries::locked_ids(
		tx.as_mut(),
		LockResource::DriveJobStaging,
		Vec::new(),
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		query,
		"id",
	)
	.await?;
	if ids.is_empty() {
		return Ok(());
	}
	let (sql, values) = Query::update()
		.table("drive_job_staging")
		.value_expr("lease_until", ownership::clock())
		.and_where(db::col("tenant").eq(tenant))
		.and_where(db::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	store
		.capabilities
		.expire_drive_staging_uploads(tx, tenant, &ids)
		.await
}

/// Remove expired `drive_job_staging` rows across Tenants so crashed workers
/// never pin unreferenced blobs or quota indefinitely. The paired upload row
/// has expired as well, and the transfer sweep releases it with any bytes that
/// were never catalogued.
///
/// An uploaded row of a pending job is left alone: the next claim reuses it,
/// even when its source file has changed or gone since. Locked rows are passed
/// over, so nothing at the head of the queue can hold up the rows behind it.
pub(super) async fn reap_expired_staging(outside: &mut OutsideTx, store: &Store) -> Result<usize> {
	const BATCH: u64 = 32;
	let staging = |column: &str| Expr::col((Alias::new("drive_job_staging"), Alias::new(column)));
	let job = |column: &str| Expr::col((Alias::new("drive_jobs"), Alias::new(column)));
	let resumable = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("drive_jobs"))
		.and_where(job("tenant").equals((Alias::new("drive_job_staging"), Alias::new("tenant"))))
		.and_where(job("id").equals((Alias::new("drive_job_staging"), Alias::new("job_id"))))
		.and_where(job("state").eq("pending"))
		.to_owned();
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("drive_job_staging"))
		.and_where(db::col("lease_until").lte(ownership::clock()))
		.and_where(
			staging("state")
				.ne("uploaded")
				.or(Expr::not_exists(resumable)),
		)
		.order_by(Alias::new("lease_until"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(BATCH)
		.to_owned();
	store
		.pool
		.atomic_with(outside, &MAINTENANCE, async |tx| {
			let tx: &mut dyn TransactionExecutor = tx;
			let ids = queries::locked_ids(
				tx,
				LockResource::DriveJobStaging,
				Vec::new(),
				LockMode::Update,
				Some(NonBlocking::SkipLocked),
				query,
				"id",
			)
			.await?;
			if ids.is_empty() {
				return Ok(0);
			}
			let (sql, values) = Query::delete()
				.from_table(Alias::new("drive_job_staging"))
				.and_where(db::col("id").is_in(ids.iter().copied().map(Expr::value)))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
			Ok(ids.len())
		})
		.await
}

struct Candidate {
	observation: dependencies::Evidence,
	current: Option<db::Entry>,
	csv_key: Option<String>,
}

#[allow(clippy::large_enum_variant)]
enum ScanOutcome {
	Done,
	Conflicts {
		drive: db::Drive,
		grant: db::Grant,
		candidates: BTreeMap<String, Candidate>,
		sources: BTreeSet<Uuid>,
		evidence: Vec<dependencies::Evidence>,
		observed_keys: Vec<(Option<String>, dependencies::Evidence)>,
	},
}

pub(super) async fn prepare(
	outside: &mut OutsideTx,
	staging: &Staging<'_>,
	owner: &mut Claim<'_>,
) -> Result<Prepared> {
	let job = owner.job;
	let run = staging.run;
	let store = staging.store;
	let mut prepared = Prepared {
		base: job.plan.base.clone(),
		changes: job.plan.changes.clone(),
		evidence: Vec::new(),
		sources: BTreeSet::new(),
		changed_proposals: Vec::new(),
		observed_keys: Vec::new(),
	};
	if job.plan.dependencies.is_empty() {
		return Ok(prepared);
	}
	let metadata = run.metadata();
	let base_for_scan = prepared.base.clone();
	let changes_for_scan = prepared.changes.clone();
	let scan = crate::apps::identity::services::execution::with_run_access(
		outside,
		store,
		&metadata,
		false,
		async |access| {
			let (drive, grant) =
				db::drive(access, &NodeName::parse(&job.plan.node)?, false).await?;
			if drive.id != job.drive_id || grant.person != job.author || !grant.may_request_work {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::DriveAccessDenied,
				));
			}
			let states =
				db::path_states(access.tx.as_mut(), &drive, &grant.tenant, &changes_for_scan)
					.await?;
			let conflicts = aidash_application::drive::conflicts(
				drive.head,
				&base_for_scan,
				&states,
				&changes_for_scan,
			);
			if conflicts.is_empty() {
				return Ok(ScanOutcome::Done);
			}
			let proposed: BTreeMap<_, _> = changes_for_scan
				.iter()
				.map(|change| (change.path(), change.digest()))
				.collect();
			let mut candidates = BTreeMap::new();
			let mut sources = BTreeSet::new();
			let mut evidence = Vec::new();
			let mut observed_keys = Vec::new();
			for path in conflicts {
				if !grant.authority().writes(&path) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::DriveAccessDenied,
					));
				}
				let ancestor = match base_for_scan.for_path(&path) {
					Some(BaseVersion::Version(v)) if v > 0 && v <= drive.head => {
						db::find_file(access, &drive, &grant, &path, Some(v)).await?
					}
					Some(BaseVersion::New(_)) => None,
					_ => continue, // Invalid or missing bases still fail the locked base check.
				};
				let current =
					db::find_file(access, &drive, &grant, &path, Some(drive.head)).await?;
				for e in ancestor.iter().chain(&current) {
					sources.insert(e.id);
				}
				let disconnected = match (&ancestor, &current) {
					(Some(ancestor), Some(current)) => {
						!continuous(access, &drive, &grant, ancestor, current).await?
					}
					// A numeric base claims a known ancestor. Never infer its content
					// from a missing historical row after retention.
					(None, _) => {
						matches!(base_for_scan.for_path(&path), Some(BaseVersion::Version(_)))
					}
					_ => false,
				};
				let mut observation = dependencies::Evidence::write(
					&drive,
					&path,
					match base_for_scan.for_path(&path) {
						Some(BaseVersion::Version(v)) => Some(v),
						_ => None,
					},
					[
						ancestor.as_ref().map(|e| e.file.digest.as_str()),
						proposed[path.as_str()],
						current.as_ref().map(|e| e.file.digest.as_str()),
					],
					Reason::WriteBaseChanged,
				);
				if disconnected {
					observation.kind = Reason::AncestorDisconnected;
					evidence.push(observation);
					continue;
				}
				let key = if path.to_ascii_lowercase().ends_with(".csv") {
					let stored = csv_key(access.tx.as_mut(), &drive, &grant, &path).await?;
					observed_keys.push((
						stored.clone(),
						dependencies::Evidence {
							kind: Reason::CsvKeyChanged,
							..observation.clone()
						},
					));
					job.plan.csv_keys.get(&path).cloned().or(stored)
				} else {
					None
				};
				candidates.insert(
					path,
					Candidate {
						observation,
						current,
						csv_key: key,
					},
				);
			}
			Ok(ScanOutcome::Conflicts {
				drive,
				grant,
				candidates,
				sources,
				evidence,
				observed_keys,
			})
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;

	let (drive, grant, mut candidates) = match scan {
		ScanOutcome::Done => return Ok(prepared),
		ScanOutcome::Conflicts {
			drive,
			grant,
			candidates,
			sources,
			evidence,
			observed_keys,
		} => {
			prepared.sources = sources;
			prepared.evidence = evidence;
			prepared.observed_keys = observed_keys;
			(drive, grant, candidates)
		}
	};
	if candidates.is_empty() {
		return Ok(prepared);
	}
	let mut bases = BTreeMap::new();
	for change in &mut prepared.changes {
		let path = change.path().to_owned();
		if let Some(base) = prepared.base.for_path(&path) {
			bases.insert(path.clone(), base);
		}
		let Some(candidate) = candidates.remove(&path) else {
			continue;
		};
		let observation = candidate.observation;
		let owned_digests = [
			observation.expected_digest.clone(),
			observation.proposed_digest.clone(),
			observation.current_digest.clone(),
		];
		let resolve_store = store.clone();
		let resolve_tenant = grant.tenant.clone();
		let resolve_path = path.clone();
		let resolve_key = candidate.csv_key.clone();
		let result = match owner
			.during(outside, store, async move {
				resolve(
					&resolve_store,
					&resolve_tenant,
					&resolve_path,
					owned_digests,
					resolve_key.as_deref(),
				)
				.await
			})
			.await
		{
			Ok(resolution) => resolution,
			Err(Error::NotFound(_)) => {
				prepared.evidence.push(dependencies::Evidence {
					kind: Reason::ContentUnavailable,
					..observation
				});
				continue;
			}
			Err(error) => return Err(error),
		};
		if matches!(result, Resolution::Merged(_) | Resolution::TakeTheirs) {
			prepared.changed_proposals.push(dependencies::Evidence {
				kind: Reason::GoalEvidenceRequired,
				mergeable: true,
				..observation.clone()
			});
		}

		match result {
			Resolution::Conflict(conflict) => {
				prepared.evidence.push(dependencies::Evidence {
					kind: Reason::Content(conflict.kind),
					..observation
				});
				continue;
			}
			Resolution::Merged(bytes) => {
				let _slot = owner.transfer_slot(outside, store).await?;
				let size = bytes.len() as u64;
				let merged_digest =
					crate::apps::execution::repositories::capability_objects::digest(&bytes);
				let mut reservations = staging
					.reserve(outside, owner, &[(&merged_digest, size)], false)
					.await?;
				let reservation = reservations.pop().expect("one merged staging reservation");
				let upload_store = store.clone();
				let job_key = owner.lease_key();
				let upload_reservation = reservation.clone();
				owner
					.during_root(outside, store, move |child_outside| {
						Box::pin(async move {
							upload_bytes_reserved(
								child_outside,
								&upload_store,
								&job_key,
								&upload_reservation,
								bytes,
							)
							.await
						})
					})
					.await?;
				let Change::Put {
					digest, size: len, ..
				} = change
				else {
					return Err(Error::Conflict(
						"merged Drive path has no proposed file".into(),
					));
				};
				*digest = reservation.digest.clone();
				*len = reservation.size;
				let adopted_digest = reservation.digest.clone();
				staging
					.adopt(outside, owner, &[adopted_digest.as_str()], &[reservation])
					.await?;
			}
			Resolution::TakeTheirs | Resolution::Identical | Resolution::Unchanged => {
				let requested_index = matches!(change, Change::Put { index: true, .. });
				*change = match candidate.current {
					Some(entry) => Change::Put {
						path: path.clone(),
						digest: entry.file.digest,
						size: entry.file.size,
						media_type: entry.file.media_type,
						index: requested_index && !entry.indexed,
					},
					None => Change::Trash { path: path.clone() },
				};
			}
			Resolution::TakeOurs => {}
		}
		bases.insert(
			path,
			if drive.head == 0 {
				BaseVersion::New(NewFile::New)
			} else {
				BaseVersion::Version(drive.head)
			},
		);
	}
	prepared.base = PublishBase::Paths(bases);
	Ok(prepared)
}

async fn resolve(
	store: &Store,
	tenant: &str,
	path: &str,
	[base, ours, theirs]: [Option<String>; 3],
	csv_key: Option<&str>,
) -> Result<Resolution> {
	// The engine can answer identity, absence and lockfile cases from
	// manifests alone. Fetch bytes only when the engine requests content.
	let mut inputs = Loaded(BTreeMap::new());
	if let Ok(resolution) = merge::merge_path(
		path,
		base.as_deref(),
		ours.as_deref(),
		theirs.as_deref(),
		csv_key,
		&inputs,
	) {
		return Ok(resolution);
	}
	crate::database::provider_io::require_no_transaction("Drive merge input read");
	let store = store.capabilities.blob_store().await?;
	for id in [base.as_deref(), ours.as_deref(), theirs.as_deref()]
		.into_iter()
		.flatten()
	{
		let digest = id
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let mut reader = store
			.get(tenant, digest, None)
			.await?
			.ok_or_else(|| Error::NotFound("Drive merge input missing".into()))?;
		let mut content = Vec::new();
		reader.read_to_end(&mut content).await?;
		if crate::apps::execution::repositories::capability_objects::digest(&content) != id {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		inputs.0.insert(id.to_owned(), content);
	}
	let key = csv_key.map(str::to_owned);
	let path = path.to_owned();
	tokio::task::spawn_blocking(move || {
		merge::merge_path(
			&path,
			base.as_deref(),
			ours.as_deref(),
			theirs.as_deref(),
			key.as_deref(),
			&inputs,
		)
	})
	.await
	.map_err(|err| Error::Internal(err.to_string()))?
	.map_err(|()| Error::Conflict("missing Drive merge input".into()))
}

/// An entry that disappeared between the base and head is a different file,
/// even when recreation restored exactly the old digest. A pruned link in the
/// temporal history likewise cannot prove continuity.
async fn continuous(
	access: &mut Access,
	drive: &db::Drive,
	grant: &db::Grant,
	ancestor: &db::Entry,
	current: &db::Entry,
) -> Result<bool> {
	if ancestor.id == current.id {
		return Ok(true);
	}
	let query = db::select("drive_entries", &grant.tenant)
		.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
		.and_where(db::col("path").eq(Expr::value(ancestor.file.path.as_str())))
		.and_where(db::col("added_in_version").gte(Expr::value(ancestor.file.added_in_version)))
		.and_where(db::col("added_in_version").lte(Expr::value(current.file.added_in_version)))
		.order_by(Alias::new("added_in_version"), Order::Asc)
		.to_owned();
	let entries = db::rows::<db::Entry>(access.tx.as_mut(), &query).await?;
	Ok(entries.first().is_some_and(|e| e.id == ancestor.id)
		&& entries.last().is_some_and(|e| e.id == current.id)
		&& entries
			.windows(2)
			.all(|pair| pair[0].removed_in_version == Some(pair[1].file.added_in_version)))
}

/// A new write can win after preparation. Return its authorized revision with
/// the original candidate, leaving retry/rebase to the caller.
pub(super) async fn describe_write_conflicts(
	access: &mut Access,
	drive: &db::Drive,
	grant: &db::Grant,
	job: &Job,
	result: &mut db::Publication,
) -> Result<()> {
	let db::Publication::Conflict { paths, evidence } = result else {
		return Ok(());
	};
	if job.plan.dependencies.is_empty() {
		return Ok(());
	}
	let known: BTreeSet<_> = evidence
		.iter()
		.filter(|e| e.drive_id == drive.id)
		.map(|e| e.path.clone())
		.collect();
	let changes: BTreeMap<_, _> = job.plan.changes.iter().map(|c| (c.path(), c)).collect();
	for path in paths.iter().filter(|p| !known.contains(*p)) {
		let Some(change) = changes.get(path.as_str()) else {
			continue;
		};
		let expected_version = match job.plan.base.for_path(path) {
			Some(BaseVersion::Version(v)) => Some(v),
			_ => None,
		};
		let expected = match expected_version {
			Some(v) if v > 0 && v <= drive.head => {
				db::find_file(access, drive, grant, path, Some(v)).await?
			}
			_ => None,
		};
		let current = db::find_file(access, drive, grant, path, None).await?;
		evidence.push(dependencies::Evidence {
			drive_id: drive.id,
			path: path.clone(),
			kind: Reason::WriteBaseChanged,
			expected_version,
			current_version: drive.head,
			expected_digest: expected.map(|e| e.file.digest),
			current_digest: current.map(|e| e.file.digest),
			proposed_digest: change.digest().map(str::to_owned),
			mergeable: false,
		});
	}
	Ok(())
}
