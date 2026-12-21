//! Lock source identities in UUID order before the final revision checks.
//! Withdrawals take an exclusive lock, so publication either precedes the
//! affected-revision scan or observes the new fence.
use super::*;

pub(crate) fn decode_kind(
	revocation_kind: &str,
	grant_id: Option<Uuid>,
	subject: Option<&str>,
) -> Result<Kind> {
	Ok(match revocation_kind {
		"unshare" => Kind::Unshare {
			grant_id: grant_id.ok_or(Error::Forbidden)?,
		},
		"access_loss" => Kind::AccessLoss {
			subject: subject.ok_or(Error::Forbidden)?.to_owned(),
		},
		"deletion" => Kind::Deletion,
		"erasure" => Kind::Erasure,
		_ => return Err(Error::Forbidden),
	})
}

fn kind(f: &Fence) -> Result<Kind> {
	decode_kind(f.revocation_kind.as_str(), f.grant_id, f.subject.as_deref())
}

pub(crate) fn denies_any(k: &Kind, r: &ProvenanceRef, subjects: &[String]) -> bool {
	match k {
		Kind::Unshare { grant_id } => Some(*grant_id) == r.grant_id,
		Kind::AccessLoss { subject } => subjects.contains(subject),
		Kind::Deletion | Kind::Erasure => true,
	}
}

fn denies(k: &Kind, r: &ProvenanceRef, reader: Option<&str>) -> bool {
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
				return Err(Error::Forbidden);
			}
			kind(f)
		})
		.collect()
}
pub(crate) async fn admit(
	tx: &mut Tx,
	tenant: &str,
	refs: &Sources,
	reader: Option<&str>,
	lock: bool,
) -> Result<bool> {
	let recovery = tx
		.pool()
		.memory_recovery()
		.ok_or(Error::SemanticUnavailable)?;
	for r in refs {
		let mut q = Query::select();
		q.column("fence_epoch")
			.from("memory_sources")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(r.source_id)))
			.and_where(Expr::col("source_revision").eq(r.source_revision))
			.and_where(Expr::col("do_not_relearn").eq(false))
			.and_where(Expr::col("status").ne("revoked"));
		if lock {
			q.lock(LockType::Share);
		}
		let Some(epoch) = native::query_scalar::<i64>(&q.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **tx)
			.await?
		else {
			return Ok(false);
		};
		let logged = history(tx, tenant, r.source_id).await?;
		let external = recovery.withdrawals(r.source_id)?;
		if epoch != logged.len() as i64
			|| logged != external
			|| logged.iter().any(|k| denies(k, r, reader))
		{
			return Ok(false);
		}
		if let Some(id) = r.grant_id {
			let grants = Grant::objects()
				.filter(Grant::field_tenant().eq(tenant))
				.filter(Grant::field_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?;
			if !grants.iter().any(|g| {
				g.revoked_at.is_none()
					&& g.source_id == r.source_id
					&& g.source_revision == r.source_revision
			}) {
				return Ok(false);
			}
		}
	}
	Ok(true)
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
				return Err(Error::Forbidden);
			}
			refs.extend(row.try_get::<Vec<ProvenanceRef>>("provenance")?);
		}
	}
	Ok(refs)
}

/// Resolve an admitted document ID and exact revision. A partial index read
/// returns only the requested entry and its flattened tuples.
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
		.ok_or(Error::Forbidden)?;
	if doc.revoked || subject(&scope(&doc)?).is_some_and(|s| s != reader) {
		return Err(Error::Forbidden);
	}
	let snapshot = Version::objects()
		.filter(Version::field_tenant().eq(tenant))
		.filter(Version::field_document_id().eq(id))
		.filter(Version::field_revision().eq(revision))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let refs = links(tx, &doc, revision)
		.await?
		.iter()
		.filter(|l| key.is_none() || l.index_entry_key.as_deref() == key)
		.map(reference)
		.collect();
	if !admit(tx, tenant, &refs, Some(reader), true).await? {
		return Err(Error::Forbidden);
	}
	let body = if let Some(path) = key {
		if doc.doc_kind != "index" {
			return Err(Error::Forbidden);
		}
		snapshot
			.body
			.lines()
			.find(|line| line.ends_with(&format!("]({path})")))
			.ok_or(Error::Forbidden)?
			.to_owned()
	} else {
		snapshot.body
	};
	Ok((body, refs))
}

pub(crate) async fn withdraw(tx: &mut Tx, tenant: &str, id: Uuid, action: Kind) -> Result<()> {
	let recovery = tx
		.pool()
		.memory_recovery()
		.ok_or(Error::SemanticUnavailable)?;
	let mut source = Source::objects()
		.filter(Source::field_tenant().eq(tenant))
		.filter(Source::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let prior = history(tx, tenant, id).await?;
	if prior.contains(&action) {
		return Ok(());
	}
	if source.fence_epoch != prior.len() as i64 {
		return Err(Error::Forbidden);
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
			let mut grant = Grant::objects()
				.filter(Grant::field_tenant().eq(tenant))
				.filter(Grant::field_id().eq(*grant_id))
				.filter(Grant::field_source_id().eq(id))
				.select_for_update()
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or(Error::Forbidden)?;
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
				return Err(Error::Forbidden);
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
	// Serialize with index publication before taking the final link snapshot.
	// Topic writers hold this source in SHARE mode. An independent writer may
	// still be copying links to a fresh index revision.
	let mut scopes = BTreeMap::new();
	let ids = Link::objects()
		.filter(Link::field_tenant().eq(tenant))
		.filter(Link::field_source_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.filter(|l| denies(&action, &reference(l), fence.subject.as_deref()))
		.map(|l| l.document_id)
		.collect::<BTreeSet<_>>();
	for d in documents(tx, tenant, ids.into_iter().collect()).await? {
		let owner = scope(&d)?;
		if fence.subject.is_none() || subject(&owner) == fence.subject.as_deref() {
			scopes.insert(serde_json::to_string(&owner)?, owner);
		}
	}
	for owner in scopes.into_values() {
		publish::lock(
			tx,
			&Job {
				tenant: tenant.into(),
				scope: owner,
				path: String::new(),
			},
			"",
		)
		.await?;
	}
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
			}
		}
	}
	let mut indexes = BTreeMap::new();
	for mut doc in documents(tx, tenant, affected.keys().copied().collect()).await? {
		let owner = scope(&doc)?;
		if fence.subject.is_some() && subject(&owner) != fence.subject.as_deref() {
			continue;
		}
		let revisions = &affected[&doc.id];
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
			continue;
		}
		if doc.revoked && doc.body.is_empty() && doc.title.is_empty() {
			// Already wiped by an earlier Erasure fence; never touch metadata again
			// (`aidash_memory_erasure_fence()` forbids non-empty metadata on erased rows).
			continue;
		}
		let topic = root(&doc);
		let is_index_notes = doc.doc_kind == "index" && doc.metadata.0["topic"].is_string();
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
		publish::save_locked(tx, &doc).await?;
	}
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

/// The caller holds the Thread or Drive write lock already. A Drive source
/// names an immutable entry; replacements alone do not withdraw earlier versions.
pub(crate) async fn delete_inputs(
	tx: &mut Tx,
	tenant: &str,
	ids: &[Uuid],
	drive: bool,
) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let mut q = Query::select();
	q.columns(["id", "metadata"])
		.from("memory_sources")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("do_not_relearn").eq(false));
	if drive {
		q.and_where(Expr::col("source_kind").eq("drive"));
	} else {
		q.and_where(Expr::col("source_kind").ne("drive"))
			.and_where(metadata("thread_id").is_in(ids.iter().map(Uuid::to_string)));
	}
	for row in native::query(&q.order_by("id", Order::Asc).to_string(PostgresQueryBuilder))
		.fetch_all(&mut **tx)
		.await?
	{
		let meta: Value = row.try_get("metadata")?;
		if !drive
			|| ids
				.iter()
				.any(|k| meta["source"]["file"]["entry_id"] == json!(k))
		{
			withdraw(tx, tenant, row.try_get("id")?, Kind::Deletion).await?;
		}
	}
	Ok(())
}
