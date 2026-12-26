//! Lock source identities in UUID order before the final revision checks.
//! Withdrawals take an exclusive lock, so publication either precedes the
//! affected-revision scan or observes the new fence. That lock is NO KEY UPDATE:
//! a transaction that has the lock of an index and writes a row for a withdrawn
//! source must not wait in the foreign key check for a withdrawal that waits for
//! the same index. The withdrawal looks for such rows once it has the index.
use super::*;
use reinhardt::query::Condition;

fn kind(f: &Fence) -> Result<Kind> {
	Ok(match f.revocation_kind.as_str() {
		"unshare" => Kind::Unshare {
			grant_id: f.grant_id.ok_or_else(|| {
				Error::Internal("stored memory revocation fence is invalid".into())
			})?,
		},
		"access_loss" => Kind::AccessLoss {
			subject: f.subject.clone().ok_or_else(|| {
				Error::Internal("stored memory revocation fence is invalid".into())
			})?,
		},
		"deletion" => Kind::Deletion,
		"erasure" => Kind::Erasure,
		_ => {
			return Err(Error::Internal(
				"stored memory revocation fence is invalid".into(),
			));
		}
	})
}
pub(crate) fn denies(k: &Kind, r: &ProvenanceRef, reader: Option<&str>) -> bool {
	match k {
		Kind::Unshare { grant_id } => Some(*grant_id) == r.grant_id,
		Kind::AccessLoss { subject } => Some(subject.as_str()) == reader,
		Kind::Deletion | Kind::Erasure => true,
	}
}
async fn history(tx: &mut Tx, tenant: &str, id: Uuid) -> Result<Vec<Kind>> {
	Fence::objects()
		.filter(Fence::field_tenant().eq(tenant))
		.filter(Fence::field_source_id().eq(id))
		.order_by(&["fence_epoch"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.iter()
		.enumerate()
		.map(|(i, f)| {
			if f.fence_epoch != i as i64 + 1 {
				return Err(Error::Internal(
					"memory revocation fence history has a gap".into(),
				));
			}
			kind(f)
		})
		.collect()
}
/// The withdrawals of every source whose stored history is complete and equal to
/// the external ledger. A restored or rolled back database cannot prove that for
/// a source withdrawn since, and a server without the ledger cannot prove it for
/// any. Those sources are missing from the result, and no reader may see them.
pub(crate) async fn histories(
	tx: &mut Tx,
	tenant: &str,
	epochs: &BTreeMap<Uuid, i64>,
) -> Result<BTreeMap<Uuid, Vec<Kind>>> {
	let mut intact = BTreeMap::new();
	let Some(recovery) = tx.pool().memory_recovery() else {
		return Ok(intact);
	};
	if epochs.is_empty() {
		return Ok(intact);
	}
	let mut stored = BTreeMap::<Uuid, Vec<Fence>>::new();
	for fence in Fence::objects()
		.filter(Fence::field_tenant().eq(tenant))
		.filter(Fence::field_source_id().is_in(epochs.keys().copied().collect::<Vec<_>>()))
		.order_by(&["fence_epoch"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		stored.entry(fence.source_id).or_default().push(fence);
	}
	let external = recovery
		.withdrawals(&epochs.keys().copied().collect())
		.await?;
	for (id, epoch) in epochs {
		let fences = stored.remove(id).unwrap_or_default();
		let complete = fences.len() as i64 == *epoch
			&& (1..)
				.zip(&fences)
				.all(|(n, f): (i64, _)| f.fence_epoch == n);
		if let Ok(kinds) = fences.iter().map(kind).collect::<Result<Vec<_>>>()
			&& complete
			&& external.get(id) == Some(&kinds)
		{
			intact.insert(*id, kinds);
		}
	}
	Ok(intact)
}
/// Whether text may be used that rests on a set of sources. The worst source
/// decides.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Admission {
	Granted,
	/// The database and the external ledger differ, as they do while a withdrawal
	/// is being stored. Nobody may read the text now, but it can be valid later,
	/// so its records must not be dropped.
	Undecided,
	Refused,
}
pub(crate) async fn admit(
	tx: &mut Tx,
	tenant: &str,
	refs: &Sources,
	reader: Option<&str>,
	lock: bool,
) -> Result<bool> {
	Ok(decide(tx, tenant, refs, reader, lock).await? == Admission::Granted)
}
pub(super) async fn decide(
	tx: &mut Tx,
	tenant: &str,
	refs: &Sources,
	reader: Option<&str>,
	lock: bool,
) -> Result<Admission> {
	if tx.pool().memory_recovery().is_none() {
		return Err(Error::SemanticUnavailable);
	}
	// A document without cited sources reads no withdrawal, so the restore gate
	// is checked here for every document.
	tx.pool().require_memory_serving().await?;
	if refs.is_empty() {
		return Ok(Admission::Granted);
	}
	let mut q = Query::select();
	q.columns(["id", "source_revision", "fence_epoch"])
		.from("memory_sources")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").is_in(refs.iter().map(|r| Expr::value(r.source_id))))
		.and_where(Expr::col("do_not_relearn").eq(false))
		.and_where(Expr::col("status").ne("revoked"))
		.order_by("id", Order::Asc);
	let rows = if lock {
		let ids: BTreeSet<Uuid> = refs.iter().map(|r| r.source_id).collect();
		lock_order::late::query_all(
			&mut **tx,
			LockResource::MemorySources,
			ids.into_iter().map(LockKey::Uuid).collect(),
			LockMode::Share,
			q,
			Some("id"),
		)
		.await?
	} else {
		native::query(&q.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **tx)
			.await?
	};
	let mut revisions = BTreeMap::<Uuid, i64>::new();
	let mut epochs = BTreeMap::new();
	for row in rows {
		let id = row.try_get("id")?;
		revisions.insert(id, row.try_get("source_revision")?);
		epochs.insert(id, row.try_get("fence_epoch")?);
	}
	// Read the histories only once every source is locked. A withdrawal that
	// was faster is part of them, and the next one waits.
	let histories = histories(tx, tenant, &epochs).await?;
	let ids: Vec<Uuid> = refs.iter().filter_map(|r| r.grant_id).collect();
	let grants: BTreeMap<Uuid, Grant> = if ids.is_empty() {
		BTreeMap::new()
	} else {
		Grant::objects()
			.filter(Grant::field_tenant().eq(tenant))
			.filter(Grant::field_id().is_in(ids))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|g| (g.id, g))
			.collect()
	};
	Ok(refs
		.iter()
		.map(|r| {
			let live = revisions.get(&r.source_id) == Some(&r.source_revision)
				&& r.grant_id.is_none_or(|id| {
					grants.get(&id).is_some_and(|g| {
						g.revoked_at.is_none()
							&& g.source_id == r.source_id
							&& g.source_revision == r.source_revision
					})
				});
			match histories.get(&r.source_id) {
				_ if !live => Admission::Refused,
				None => Admission::Undecided,
				Some(kinds) if kinds.iter().any(|k| denies(k, r, reader)) => Admission::Refused,
				Some(_) => Admission::Granted,
			}
		})
		.max()
		.unwrap_or(Admission::Granted))
}

/// Only the host's delivery record contributes. In particular do not expand
/// a delivered subset of an index to the full document's source set.
pub(crate) async fn delivered(
	tx: &mut Tx,
	tenant: &str,
	run: Uuid,
	destination: &MemoryScope,
) -> Result<Sources> {
	let mut refs = Sources::new();
	for (table, key) in [
		("memory_document_reads", "run_id"),
		("memory_remote_document_reads", "grant_id"),
	] {
		if native::query(
			&Query::select()
				.column("tablename")
				.from("pg_tables")
				.and_where(Expr::col("schemaname").eq("public"))
				.and_where(Expr::col("tablename").eq(table))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		.is_none()
		{
			continue;
		}
		for row in native::query(
			&Query::select()
				.columns(["scope", "provenance"])
				.from(Alias::new(table))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col(key).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?
		{
			let from: MemoryScope = row.try_get("scope")?;
			if from != *destination
				&& from != MemoryScope::Tenant
				&& !matches!(
					(&from, destination),
					(MemoryScope::Node(_), MemoryScope::Personal(_))
				) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			refs.extend(row.try_get::<Vec<ProvenanceRef>>("provenance")?);
		}
	}
	Ok(refs)
}

/// Resolve an admitted document ID and exact revision. A partial index read
/// returns only the requested entry and its flattened tuples.
#[cfg(test)]
pub(crate) async fn read_revision(
	tx: &mut Tx,
	tenant: &str,
	reader: &str,
	id: Uuid,
	revision: i64,
	key: Option<&str>,
) -> Result<(String, Sources)> {
	let doc = documents(tx, tenant, vec![id])
		.await?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if doc.revoked || subject(&scope(&doc)?).is_some_and(|s| s != reader) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let snapshot = Version::objects()
		.filter(Version::field_tenant().eq(tenant))
		.filter(Version::field_document_id().eq(id))
		.filter(Version::field_revision().eq(revision))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let refs = links(tx, &doc, revision)
		.await?
		.iter()
		.filter(|l| key.is_none() || l.index_entry_key.as_deref() == key)
		.map(reference)
		.collect();
	if !admit(tx, tenant, &refs, Some(reader), true).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let body = if let Some(path) = key {
		if doc.doc_kind != "index" {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		snapshot
			.body
			.lines()
			.find(|line| synthesis::entry_path(line) == Some(path))
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?
			.to_owned()
	} else {
		snapshot.body
	};
	Ok((body, refs))
}

/// Lock a source or grant against readers and other withdrawals, but not against
/// the foreign key check of a new row that names it.
pub(crate) async fn hold_exclusively(
	tx: &mut Tx,
	tenant: &str,
	table: &'static str,
	id: Uuid,
) -> Result<()> {
	let resource = LockResource::from_table(table)
		.ok_or_else(|| Error::Internal("memory fence table has no lock resource".into()))?;
	lock_order::late::query_optional(
		&mut **tx,
		resource,
		vec![LockKey::Uuid(id)],
		LockMode::NoKeyUpdate,
		Query::select()
			.column("id")
			.from(table)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
	.await?;
	Ok(())
}

/// Serialize with index publication in every scope that a withdrawal of these
/// sources reaches. Topic writers hold the sources in SHARE mode. An independent
/// writer may still be copying links to a fresh index revision. The scopes are
/// locked in one order, so two withdrawals cannot wait for each other.
async fn lock_indexes(tx: &mut Tx, tenant: &str, ids: &[Uuid], action: &Kind) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let reader = match action {
		Kind::AccessLoss { subject } => Some(subject.as_str()),
		_ => None,
	};
	let documents_of = Link::objects()
		.filter(Link::field_tenant().eq(tenant))
		.filter(Link::field_source_id().is_in(ids.to_vec()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.filter(|l| denies(action, &reference(l), reader))
		.map(|l| l.document_id)
		.collect::<BTreeSet<_>>();
	let mut scopes = BTreeMap::new();
	for d in documents(tx, tenant, documents_of.into_iter().collect()).await? {
		let owner = scope(&d)?;
		if reader.is_none() || subject(&owner) == reader {
			scopes.insert(serde_json::to_string(&owner)?, owner);
		}
	}
	for scope in scopes.into_values() {
		let job = Job {
			tenant: tenant.into(),
			scope,
			path: String::new(),
		};
		publish::lock(tx, &job, "").await?;
	}
	Ok(())
}

pub(crate) async fn withdraw(tx: &mut Tx, tenant: &str, id: Uuid, action: Kind) -> Result<()> {
	let recovery = tx
		.pool()
		.memory_recovery()
		.ok_or(Error::SemanticUnavailable)?;
	hold_exclusively(tx, tenant, "memory_sources", id).await?;
	let mut source = Source::objects()
		.filter(Source::field_tenant().eq(tenant))
		.filter(Source::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let prior = history(tx, tenant, id).await?;
	if prior.contains(&action) {
		return Ok(());
	}
	if source.fence_epoch != prior.len() as i64 {
		return Err(Error::Internal(
			"memory source fence epoch does not match its history".into(),
		));
	}
	let mut fence = Fence {
		id: Uuid::new_v4(),
		tenant: tenant.into(),
		source_id: id,
		source_revision: source.source_revision,
		revocation_kind: String::new(),
		grant_id: None,
		subject: None,
		fence_epoch: source.fence_epoch + 1,
		created_at: Utc::now(),
	};
	let erase = matches!(action, Kind::Erasure);
	match &action {
		Kind::Unshare { grant_id } => {
			hold_exclusively(tx, tenant, "memory_sharing_grants", *grant_id).await?;
			let mut grant = Grant::objects()
				.filter(Grant::field_tenant().eq(tenant))
				.filter(Grant::field_id().eq(*grant_id))
				.filter(Grant::field_source_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			grant.revoked_at = Some(fence.created_at);
			fence.source_revision = grant.source_revision;
			Grant::objects()
				.save_with_executor(&mut **tx, &grant)
				.await
				.map_err(FrameworkError::from)?;
			fence.grant_id = Some(*grant_id);
			fence.revocation_kind = "unshare".into();
		}
		Kind::AccessLoss { subject } => {
			if subject.is_empty() {
				return Err(Error::Internal(
					"memory access-loss fence has no subject".into(),
				));
			}
			fence.subject = Some(subject.clone());
			fence.revocation_kind = "access_loss".into();
		}
		Kind::Deletion | Kind::Erasure => {
			fence.revocation_kind = if erase { "erasure" } else { "deletion" }.into();
			source.do_not_relearn = true;
			source.status = "revoked".into();
			source.revocation_kind = Some(fence.revocation_kind.clone());
			if erase {
				source.metadata = json!({}).into();
			}
		}
	}
	source.fence_epoch = fence.fence_epoch;
	Source::objects()
		.save_with_executor(&mut **tx, &source)
		.await
		.map_err(FrameworkError::from)?;
	Fence::objects()
		.insert_with_executor(&mut **tx, &fence)
		.await
		.map_err(FrameworkError::from)?;
	// The final link snapshot comes after these locks.
	lock_indexes(tx, tenant, &[id], &action).await?;
	let mut affected = BTreeMap::<Uuid, BTreeSet<i64>>::new();
	for l in Link::objects()
		.filter(Link::field_tenant().eq(tenant))
		.filter(Link::field_source_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if denies(&action, &reference(&l), fence.subject.as_deref()) {
			affected
				.entry(l.document_id)
				.or_default()
				.insert(l.document_revision);
		}
	}
	// Amendments outlive body history. Wipe even superseded directions, keeping
	// only the stable identifiers needed by the successor constraint.
	let mut erased_amendments = vec![];
	if erase {
		for mut a in Amendment::objects()
			.filter(Amendment::field_tenant().eq(tenant))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			if a.inherited_provenance.0.iter().any(|r| r.source_id == id) {
				a.exact_wording.clear();
				a.applicability.clear();
				a.erased_at = Some(fence.created_at);
				a.inherited_provenance = Vec::new().into();
				Amendment::objects()
					.save_with_executor(&mut **tx, &a)
					.await
					.map_err(FrameworkError::from)?;
				erased_amendments.push(a.id);
			}
		}
	}
	// A fact comes back when the verdict against it loses its winner or support.
	let verdicts =
		reconciliation_store::verdicts_on(tx, tenant, id, &action, fence.subject.as_deref())
			.await?;
	let mut indexes = BTreeMap::new();
	let ids: BTreeSet<Uuid> = affected.keys().chain(&verdicts.revived).copied().collect();
	let mut docs = documents(tx, tenant, ids.into_iter().collect()).await?;
	// The order in which several document rows are locked.
	docs.sort_unstable_by_key(|doc| doc.id);
	for mut doc in docs {
		let owner = scope(&doc)?;
		if fence.subject.is_some() && subject(&owner) != fence.subject.as_deref() {
			continue;
		}
		let Some(revisions) = affected.get(&doc.id) else {
			reconciliation_store::synthesize_again(tx, tenant, doc.id).await?;
			continue;
		};
		if erase {
			native::query(
				&Query::delete()
					.from_table("memory_document_versions")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("document_id").eq(Expr::value(doc.id)))
					.and_where(Expr::col("revision").is_in(revisions.iter().copied()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if !revisions.contains(&doc.revision) {
			if verdicts.revived.contains(&doc.id) {
				reconciliation_store::synthesize_again(tx, tenant, doc.id).await?;
			}
			continue;
		}
		let topic = root(&doc);
		let is_index_notes = doc.doc_kind == "index" && doc.metadata.0["topic"].is_string();
		// A part also carries the sources of the title and summary it repeats.
		// The edits on it that do not rest on the withdrawn source have no other
		// home, so they wait here, each with its own sources, for the rebuild.
		// A document that was retired earlier has handed its edits on already.
		let mut edits = vec![];
		let mut confirmed = BTreeMap::new();
		if doc.doc_kind == "topic" && (!doc.revoked || doc.metadata.0["rebuild"] == true) {
			let refs = sources(tx, &doc).await?;
			edits = stored_edits(&doc, &refs)?;
			edits.retain(|(_, _, from)| {
				!from.is_empty()
					&& !from
						.iter()
						.any(|r| r.source_id == id && denies(&action, r, fence.subject.as_deref()))
			});
			confirmed = confirmed_sections(&doc);
		}
		if doc.doc_kind == "index" {
			indexes.insert(serde_json::to_string(&owner)?, owner);
		}
		doc.revoked = true;
		if erase {
			doc.body.clear();
			doc.title.clear();
			doc.metadata = json!({}).into();
			doc.categories = None;
		}
		if doc.doc_kind == "topic" || is_index_notes {
			doc.metadata.0["topic"] = json!(topic);
			doc.metadata.0["rebuild"] = json!(true);
		}
		if doc.doc_kind == "topic" {
			doc.metadata.0["edits"] = json!(edits);
			doc.metadata.0["confirmed"] = json!(confirmed);
			// These are the edits now, whatever the body said.
			doc.metadata.0["processed"] = json!(doc.revision);
		}
		publish::save_locked(tx, &doc).await?;
	}
	if erase {
		reconciliation_store::erase(
			tx,
			tenant,
			verdicts.named,
			affected.into_keys().collect(),
			erased_amendments,
		)
		.await?;
	}
	super::candidates::revoke_for_source(tx, tenant, id, &action, fence.created_at).await?;
	recovery.withdraw(id, &prior, &action).await?;
	for owner in indexes.into_values() {
		publish::index(
			tx,
			&Job {
				tenant: tenant.into(),
				scope: owner,
				path: String::new(),
			},
		)
		.await?;
	}
	Ok(())
}

/// The immutable Drive entry in the evidence of a Phase 1 source.
pub(crate) fn drive_entry() -> Expr {
	Expr::cust("metadata #>> '{source,file,entry_id}'")
}

/// The caller keeps edits that rest on the Threads or Drive entries out already.
/// An edit that read one of them does the same with a deletion, so either its
/// source is found here or the edit sees the deletion. A Drive source names an
/// immutable entry; replacements alone do not withdraw earlier versions.
pub(crate) async fn delete_inputs(
	tx: &mut Tx,
	tenant: &str,
	ids: &[Uuid],
	drive: bool,
) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	// An edit also names the files and other Threads its Run had read.
	let (direct, read) = if drive {
		(
			Condition::all()
				.add(Expr::col("source_kind").eq("drive"))
				.add(drive_entry().is_in(ids.iter().map(Uuid::to_string))),
			"metadata->'drive_entries' @> ?",
		)
	} else {
		(
			Condition::all()
				.add(Expr::col("source_kind").ne("drive"))
				.add(metadata("thread_id").is_in(ids.iter().map(Uuid::to_string))),
			"metadata->'read_threads' @> ?",
		)
	};
	let affected = ids.iter().fold(Condition::any().add(direct), |any, id| {
		any.add(
			Condition::all()
				.add(Expr::col("source_kind").eq("memory_edit"))
				.add(Expr::cust_with_values(read, [Expr::value(json!([id]))])),
		)
	});
	// Nobody can open a deleted Thread, so a source that needs it would stay
	// hidden. Withdrawing it rebuilds the documents from what is left.
	let affected = ids.iter().filter(|_| !drive).fold(affected, |any, id| {
		any.add(Expr::cust_with_values(
			"metadata->'restricted_threads' @> ?",
			[Expr::value(json!([id]))],
		))
	});
	let mut q = Query::select();
	q.column("id")
		.from("memory_sources")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("do_not_relearn").eq(false))
		.cond_where(affected);
	withdraw_all(tx, tenant, q, Kind::Deletion).await
}

/// Withdraw what was learned from an erased Run, together with the versions that
/// name it. A Thread, a file or a Deliverable that the Run used or wrote is not a
/// copy of its journal, so its source stays. An erased source keeps no metadata,
/// so a repeated call finds only what is left.
pub(crate) async fn erase_run(tx: &mut Tx, tenant: &str, run: Uuid) -> Result<()> {
	let learned = Condition::all()
		.add(Expr::col("source_kind").is_not_in(["drive", "message", "deliverable"]))
		.add(Expr::cust("metadata #>> '{origin,origin_run_id}'").eq(run.to_string()));
	let edited = Condition::all()
		.add(Expr::col("source_kind").eq("memory_edit"))
		.add(metadata("run_id").eq(run.to_string()));
	let mut q = Query::select();
	q.column("id")
		.from("memory_sources")
		.and_where(Expr::col("tenant").eq(tenant))
		.cond_where(Condition::any().add(learned).add(edited));
	withdraw_all(tx, tenant, q, Kind::Erasure).await
}

async fn withdraw_all(
	tx: &mut Tx,
	tenant: &str,
	mut q: reinhardt::query::SelectStatement,
	action: Kind,
) -> Result<()> {
	q.order_by("id", Order::Asc);
	// Each withdrawal also locks indexes. Hold every source before the first
	// index, and every index before the first withdrawal, because that is the
	// order of an edit and of another deletion.
	let withdrawn = lock_order::late::query_all(
		&mut **tx,
		LockResource::MemorySources,
		vec![LockKey::All],
		LockMode::NoKeyUpdate,
		q,
		Some("id"),
	)
	.await?
	.iter()
	.map(|row| row.try_get("id"))
	.collect::<Result<Vec<Uuid>>>()?;
	lock_indexes(tx, tenant, &withdrawn, &action).await?;
	for id in withdrawn {
		withdraw(tx, tenant, id, action.clone()).await?;
	}
	Ok(())
}
