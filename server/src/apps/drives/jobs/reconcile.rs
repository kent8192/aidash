//! One optimistic merge attempt. Stage blobs before acquiring manifest locks.
//! Final publication checks both the observed write revisions and all Run reads.
use super::*;
use aidash_domain::{
	drive::{BaseVersion, NewFile},
	merge::{self, ContentLoader, Resolution},
};
use dependencies::Reason;
use reinhardt::query::OnConflict;
use tokio::io::AsyncReadExt;

pub(super) struct Prepared {
	pub(super) base: PublishBase,
	pub(super) changes: Vec<Change>,
	pub(super) evidence: Vec<dependencies::Evidence>,
	sources: BTreeSet<Uuid>,
	changed_proposals: Vec<dependencies::Evidence>,
	observed_keys: Vec<(Option<String>, dependencies::Evidence)>,
}

impl Prepared {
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
				return Err(Error::Forbidden);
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

struct Candidate {
	observation: dependencies::Evidence,
	current: Option<db::Entry>,
	csv_key: Option<String>,
}

pub(super) async fn prepare(store: &Store, run: &Run, job: &Job) -> Result<Prepared> {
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
	let mut access = recheck(store, run).await?;
	let (drive, grant) = db::drive(&mut access, &NodeName::parse(&job.plan.node)?, false).await?;
	if drive.id != job.drive_id || grant.person != job.author || !grant.may_request_work {
		return access.finish(Err(Error::Forbidden)).await;
	}
	let states =
		db::path_states(access.tx.as_mut(), &drive, &grant.tenant, &prepared.changes).await?;
	let conflicts = aidash_application::drive::conflicts(
		drive.head,
		&prepared.base,
		&states,
		&prepared.changes,
	);
	if conflicts.is_empty() {
		return access.finish(Ok(prepared)).await;
	}
	let proposed: BTreeMap<_, _> = prepared
		.changes
		.iter()
		.map(|change| (change.path(), change.digest()))
		.collect();
	let mut candidates = BTreeMap::new();
	for path in conflicts {
		if !grant.authority().writes(&path) {
			return access.finish(Err(Error::Forbidden)).await;
		}
		let ancestor = match prepared.base.for_path(&path) {
			Some(BaseVersion::Version(v)) if v > 0 && v <= drive.head => {
				db::find_file(&mut access, &drive, &grant, &path, Some(v)).await?
			}
			Some(BaseVersion::New(_)) => None,
			_ => continue, // Invalid or missing bases still fail the locked base check.
		};
		let current = db::find_file(&mut access, &drive, &grant, &path, Some(drive.head)).await?;
		for e in ancestor.iter().chain(&current) {
			prepared.sources.insert(e.id);
		}
		let disconnected = match (&ancestor, &current) {
			(Some(ancestor), Some(current)) => {
				!continuous(&mut access, &drive, &grant, ancestor, current).await?
			}
			// A numeric base claims a known ancestor. Never infer its content
			// from a missing historical row after retention.
			(None, _) => matches!(prepared.base.for_path(&path), Some(BaseVersion::Version(_))),
			_ => false,
		};
		let mut observation = dependencies::Evidence::write(
			&drive,
			&path,
			match prepared.base.for_path(&path) {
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
			prepared.evidence.push(observation);
			continue;
		}
		let key = if path.to_ascii_lowercase().ends_with(".csv") {
			let stored = csv_key(access.tx.as_mut(), &drive, &grant, &path).await?;
			prepared.observed_keys.push((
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
	access.finish(Ok(())).await?;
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
		let digests = [
			observation.expected_digest.as_deref(),
			observation.proposed_digest.as_deref(),
			observation.current_digest.as_deref(),
		];
		let result = match resolve(
			store,
			&grant.tenant,
			&path,
			digests,
			candidate.csv_key.as_deref(),
		)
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
				let size = bytes.len() as u64;
				let _slot = store
					.scratch_upload_slots
					.acquire()
					.await
					.map_err(|error| Error::Internal(error.to_string()))?;
				let mut tx = store
					.scratch_upload_pool
					.begin(&TenancyScope::tenant(&grant.tenant)?)
					.await?;
				let mut pending = store
					.capabilities
					.begin_object_for(&mut tx, &grant.tenant, None, "drive", size, false)
					.await?;
				pending.write_block(&bytes).await?;
				let sealed = pending.seal(None).await?;
				let Change::Put {
					digest, size: len, ..
				} = change
				else {
					return Err(Error::Conflict(
						"merged Drive path has no proposed file".into(),
					));
				};
				*digest = sealed.digest().to_owned();
				*len = size as i64;
				// Transfer the reservation to the same durable job ownership as
				// the original candidate before releasing the staging transaction.
				dependencies::put(
					tx.as_mut(),
					"drive_job_blobs",
					["id", "tenant", "job_id", "digest"],
					[
						Uuid::new_v4().into(),
						grant.tenant.clone().into(),
						job.id.into(),
						sealed.digest().into(),
					],
					OnConflict::columns(["job_id", "digest"].map(Alias::new))
						.do_nothing()
						.to_owned(),
				)
				.await?;
				tx.commit().await?;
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
	[base, ours, theirs]: [Option<&str>; 3],
	csv_key: Option<&str>,
) -> Result<Resolution> {
	// The engine can answer identity, absence and lockfile cases from
	// manifests alone. Fetch bytes only when the engine requests content.
	let mut inputs = Loaded(BTreeMap::new());
	if let Ok(resolution) = merge::merge_path(path, base, ours, theirs, csv_key, &inputs) {
		return Ok(resolution);
	}
	let store = store.capabilities.blob_store().await?;
	for id in [base, ours, theirs].into_iter().flatten() {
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
	let [b, o, t] = [base, ours, theirs].map(|id| id.map(str::to_owned));
	let key = csv_key.map(str::to_owned);
	let path = path.to_owned();
	tokio::task::spawn_blocking(move || {
		merge::merge_path(
			&path,
			b.as_deref(),
			o.as_deref(),
			t.as_deref(),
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
