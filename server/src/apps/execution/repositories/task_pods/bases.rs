//! Immutable Space Base versions share the blob publication lock with garbage collection.
use super::*;
use crate::apps::execution::capabilities::services::core::Runtime;
use crate::apps::execution::models::task_pods::SpaceBaseBlob;
use crate::database::native::Transaction;
use aidash_application::{
	ports::blob_store::{BlobReader, BlobStore},
	scratch::space_base::SpaceBaseRepository,
	tenancy::TenancyScope,
};
use aidash_domain::capabilities::Digest;
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

async fn lock_content(tx: &mut Transaction, tenant: &str, digest: Digest) -> Result<()> {
	if crate::database::sweep::active() {
		use reinhardt::query::IntoIden as _;
		let key = SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(format!("core-blob:{tenant}:{digest}")).into(),
				Expr::value(0_i64).into(),
			],
		);
		let locked = crate::database::native::query_scalar::<bool>(
			&Query::select()
				.expr(SimpleExpr::FunctionCall(
					"pg_try_advisory_xact_lock".into_iden(),
					vec![key],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await?;
		return if locked {
			Ok(())
		} else {
			Err(Error::SweepBusy("Blob publication"))
		};
	}
	crate::database::native::query(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				// lock-wait: foreground publication excludes blob collection through commit.
				"pg_advisory_xact_lock(hashtextextended(?, 0))".into(),
				vec![Expr::value(format!("core-blob:{tenant}:{digest}")).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

#[cfg(test)]
pub(super) async fn store_content(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	digest: Digest,
	bytes: u64,
	reader: BlobReader,
) -> Result<()> {
	let blobs = store.capabilities.blob_store().await?;
	store_content_with(blobs.as_ref(), tx, tenant, digest, bytes, reader).await
}

pub(super) async fn store_content_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	digest: Digest,
	bytes: u64,
	reader: BlobReader,
) -> Result<()> {
	lock_content(tx, tenant, digest).await?;
	let size = i64::try_from(bytes).map_err(|_| Error::Invalid("blob size overflow".into()))?;
	let hash = digest.to_string();
	let prior = crate::database::native::query_scalar::<i64>(
		&Query::select()
			.column("size")
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("digest").eq(hash.clone()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if prior.is_some_and(|n| n != size) {
		return Err(Error::Conflict("blob size changed".into()));
	}
	crate::database::held::check_released("blob_upload");
	blobs.put_if_absent(tenant, digest, bytes, reader).await?;
	if prior.is_none() {
		Runtime::adjust_quota_with_deployment_tx(tx, tenant, size, "used_bytes", false, 0).await?;
		crate::database::native::query(
			&Query::insert()
				.into_table("core_blobs")
				.columns(["tenant", "digest", "size"])
				.values(vec![tenant.to_owned().into(), hash.into(), size.into()])
				.map_err(Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}

/// Register a blob already published under `digest` (a streamed snapshot,
/// #1731) as a Tenant blob, under the same content lock as collection. The
/// caller records the row that names it in this transaction.
pub(super) async fn register_content(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	digest: Digest,
	bytes: u64,
) -> Result<()> {
	let blobs = store.capabilities.blob_store().await?;
	register_content_with(blobs.as_ref(), tx, tenant, digest, bytes).await
}

pub(super) async fn register_content_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	digest: Digest,
	bytes: u64,
) -> Result<()> {
	lock_content(tx, tenant, digest).await?;
	let size = i64::try_from(bytes).map_err(|_| Error::Invalid("blob size overflow".into()))?;
	let hash = digest.to_string();
	let prior = crate::database::native::query_scalar::<i64>(
		&Query::select()
			.column("size")
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("digest").eq(hash.clone()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if prior.is_some_and(|n| n != size) {
		return Err(Error::Conflict("blob size changed".into()));
	}
	// Collection may have removed an unreferenced copy before the lock.
	if !blobs.exists(tenant, digest).await? {
		return Err(Error::Conflict("the stored snapshot disappeared".into()));
	}
	if prior.is_none() {
		Runtime::adjust_quota_with_deployment_tx(tx, tenant, size, "used_bytes", false, 0).await?;
		crate::database::native::query(
			&Query::insert()
				.into_table("core_blobs")
				.columns(["tenant", "digest", "size"])
				.values(vec![tenant.to_owned().into(), hash.into(), size.into()])
				.map_err(Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}

pub(super) async fn install_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	manifest: &SpaceBaseManifest,
) -> Result<SpaceBaseVersion> {
	version_with(blobs, tx, tenant, space, manifest, true).await
}

#[cfg(test)]
pub(super) async fn version(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	manifest: &SpaceBaseManifest,
	current: bool,
) -> Result<SpaceBaseVersion> {
	let blobs = store.capabilities.blob_store().await?;
	version_with(blobs.as_ref(), tx, tenant, space, manifest, current).await
}

pub(crate) fn is_missing_blob(error: &Error) -> bool {
	match error {
		Error::Conflict(msg) => msg == "the stored snapshot disappeared",
		Error::NotFound(msg) => msg == "Space Base file blob",
		_ => false,
	}
}

/// Look up already-registered `core_blobs` sizes for `digests` in a short
/// read-only transaction that commits before any external upload runs.
pub(super) async fn existing_sizes(
	store: &Store,
	tenant: &str,
	digests: impl IntoIterator<Item = Digest>,
) -> Result<std::collections::HashMap<Digest, u64>> {
	let keys: Vec<String> = digests
		.into_iter()
		.map(|d| d.to_string())
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	let mut sizes = std::collections::HashMap::new();
	if keys.is_empty() {
		return Ok(sizes);
	}
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(
			&Query::select()
				.columns(["digest", "size"])
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("digest").is_in(batch.iter().cloned()))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for row in rows {
			let hash: String = row.try_get("digest")?;
			let size: i64 = row.try_get("size")?;
			if size >= 0
				&& let Ok(parsed) = hash.parse()
			{
				sizes.insert(parsed, size as u64);
			}
		}
	}
	tx.commit().await?;
	Ok(sizes)
}

pub(super) struct PreparedVersion {
	pub digest: Digest,
	pub length: u64,
	pub bytes: Vec<u8>,
	pub members: BTreeSet<String>,
}

impl PreparedVersion {
	pub(super) fn from_manifest(manifest: &SpaceBaseManifest) -> Self {
		let bytes = manifest.canonical_bytes();
		let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
		let length = bytes.len() as u64;
		let members: BTreeSet<_> = manifest.files().map(|(_, d)| d.to_string()).collect();
		Self {
			digest,
			length,
			bytes,
			members,
		}
	}
}

/// Register a Space Base version whose manifest and member blobs were already
/// published outside the database transaction (#2101, ADR 0220). Performs no
/// `put_if_absent` I/O while holding locks.
#[allow(clippy::too_many_arguments)]
pub(super) async fn register_version_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	digest: Digest,
	length: u64,
	members: BTreeSet<String>,
	current: bool,
) -> Result<SpaceBaseVersion> {
	let mut locks = members.clone();
	locks.insert(digest.to_string());
	for hash in locks {
		let d = hash
			.parse()
			.map_err(|_| Error::Invalid("invalid digest".into()))?;
		lock_content(tx, tenant, d).await?;
		if members.contains(&hash) && !blobs.exists(tenant, d).await? {
			return Err(Error::NotFound("Space Base file blob".into()));
		}
	}
	register_content_with(blobs, tx, tenant, digest, length).await?;
	record_version(tx, tenant, space, digest, length, members, current).await
}

pub(super) async fn version_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	manifest: &SpaceBaseManifest,
	current: bool,
) -> Result<SpaceBaseVersion> {
	let prepared = PreparedVersion::from_manifest(manifest);
	let mut locks = prepared.members.clone();
	locks.insert(prepared.digest.to_string());
	for hash in locks {
		let d = hash
			.parse()
			.map_err(|_| Error::Invalid("invalid digest".into()))?;
		lock_content(tx, tenant, d).await?;
		if prepared.members.contains(&hash) && !blobs.exists(tenant, d).await? {
			return Err(Error::NotFound("Space Base file blob".into()));
		}
	}
	store_content_with(
		blobs,
		tx,
		tenant,
		prepared.digest,
		prepared.length,
		Box::pin(std::io::Cursor::new(prepared.bytes)),
	)
	.await?;
	record_version(
		tx,
		tenant,
		space,
		prepared.digest,
		prepared.length,
		prepared.members,
		current,
	)
	.await
}

async fn record_version(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	digest: Digest,
	length: u64,
	members: BTreeSet<String>,
	current: bool,
) -> Result<SpaceBaseVersion> {
	let mut version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_digest().eq(digest.to_string()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(row) = version.as_mut() {
		if !current || row.is_current {
			return Ok(row.clone());
		}
		row.is_current = true;
		SpaceBaseVersion::objects()
			.save_with_executor(&mut **tx, row)
			.await
			.map_err(DbError::from)?;
		return Ok(row.clone());
	}
	let version = SpaceBaseVersion::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.scratch_space(space)
		.digest(digest.to_string())
		.manifest_bytes(length as i64)
		.is_current(current)
		.created_at(Utc::now())
		.finish();
	SpaceBaseVersion::objects()
		.insert_with_executor(&mut **tx, &version)
		.await
		.map_err(DbError::from)?;
	for hash in members {
		let blob = SpaceBaseBlob::build()
			.id(Uuid::new_v4())
			.tenant(tenant.to_owned())
			.scratch_space_id(space)
			.version(&version)
			.digest(hash)
			.finish();
		SpaceBaseBlob::objects()
			.insert_with_executor(&mut **tx, &blob)
			.await
			.map_err(DbError::from)?;
	}
	Ok(version)
}

#[async_trait::async_trait]
impl SpaceBaseRepository for Store {
	async fn publish(
		&self,
		tenant: &str,
		space: Uuid,
		expected: Option<Digest>,
		manifest: &SpaceBaseManifest,
	) -> aidash_application::Result<Digest> {
		let tx = self
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		let mut locked = Locked::space(tx, tenant, space).await?;
		let prior = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
			.filter(SpaceBaseVersion::field_is_current().eq(true))
			.select_for_update()
			.all_with_executor(&mut **locked.tx())
			.await
			.map_err(DbError::from)
			.map_err(Error::from)?
			.pop();
		if prior.as_ref().map(|row| row.digest.clone()) != expected.map(|digest| digest.to_string())
		{
			return Err(aidash_application::Error::Conflict(
				"Space Base advanced".into(),
			));
		}
		let version = replace(self, locked.tx(), tenant, space, prior, manifest).await?;
		locked.commit().await?;
		version
			.digest
			.parse()
			.map_err(|_| aidash_application::Error::Invalid("invalid Space Base digest".into()))
	}
}

pub(super) async fn replace(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	prior: Option<SpaceBaseVersion>,
	manifest: &SpaceBaseManifest,
) -> Result<SpaceBaseVersion> {
	let blobs = store.capabilities.blob_store().await?;
	replace_with(blobs.as_ref(), tx, tenant, space, prior, manifest).await
}

pub(super) async fn replace_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	prior: Option<SpaceBaseVersion>,
	manifest: &SpaceBaseManifest,
) -> Result<SpaceBaseVersion> {
	if let Some(mut row) = prior {
		row.is_current = false;
		SpaceBaseVersion::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(DbError::from)?;
	}
	let version = install_with(blobs, tx, tenant, space, manifest).await?;
	collect_versions(&mut **tx, space).await?;
	Ok(version)
}

fn unreferenced_version_filter(space: Uuid) -> reinhardt::query::DeleteStatement {
	// A rebase can move a live Layer. Its older captures still pin their exact versions.
	let mut stmt = Query::delete();
	stmt.from_table("execution_space_base_versions")
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
		.and_where(Expr::col("is_current").eq(false))
		.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from("execution_task_layers")
				.and_where(
					Expr::col(("execution_task_layers", "base_version_id"))
						.equals(("execution_space_base_versions", "id"))
						.or(Expr::col(("execution_task_layers", "inherited_version_id"))
							.equals(("execution_space_base_versions", "id")))
						.or(Expr::col(("execution_task_layers", "retained_version_id"))
							.equals(("execution_space_base_versions", "id")))
						.or(Expr::col(("execution_task_layers", "patch_version_id"))
							.equals(("execution_space_base_versions", "id")))
						.or(Expr::col(("execution_task_layers", "space_ancestor_id"))
							.equals(("execution_space_base_versions", "id")))
						.or(Expr::col(("execution_task_layers", "result_version_id"))
							.equals(("execution_space_base_versions", "id"))),
				)
				.to_owned(),
		))
		.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from("execution_layer_captures")
				.and_where(
					Expr::col(("execution_layer_captures", "tenant"))
						.equals(("execution_space_base_versions", "tenant")),
				)
				.and_where(
					Expr::col(("execution_layer_captures", "base_version_id"))
						.equals(("execution_space_base_versions", "id"))
						.or(
							Expr::col(("execution_layer_captures", "inherited_version_id"))
								.equals(("execution_space_base_versions", "id")),
						),
				)
				.to_owned(),
		));
	stmt
}

pub(super) async fn collect_versions(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<()> {
	crate::database::native::query(
		&unreferenced_version_filter(space).to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// A previously retained version can become current again with the same digest
/// and id. Include the publishing transaction to distinguish that case.
pub(super) type Current = Option<(Uuid, String)>;

pub(super) async fn current(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<Current> {
	let row = crate::database::native::query(
		&Query::select()
			.column("id")
			.expr_as(
				Expr::col("xmin").cast_as("text"),
				reinhardt::query::Alias::new("publisher"),
			)
			.from("execution_space_base_versions")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("is_current").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	row.map(|r| Ok((r.try_get("id")?, r.try_get("publisher")?)))
		.transpose()
}

/// Existing Layers keep their immutable base and receive the corresponding
/// whiteout. The original version pins all retained members until the swap.
pub(super) async fn remove_thread(store: &Store, wipe: &ThreadWipe<'_>) -> Result<Current> {
	let tenant = wipe.tenant;
	let space = wipe.space;
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin(&scope).await?;
	wipe.lock(&mut *tx, true).await?;
	locks::space(&mut *tx, tenant, space).await?;
	let observed = current(&mut *tx, space).await?;
	let Some((id, _)) = &observed else {
		tx.commit().await?;
		return Ok(None);
	};
	let mut version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(*id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::TransactionPending)?;
	tx.commit().await?;
	let digest = version
		.digest
		.parse()
		.map_err(|_| Error::Invalid("invalid Space Base digest".into()))?;
	let blobs = store.capabilities.blob_store().await?;
	let manifest = aidash_application::scratch::space_base::read_manifest(
		blobs.as_ref(),
		tenant,
		digest,
		version.manifest_bytes as u64,
	)
	.await?;
	let directory = format!("threads/{}", wipe.thread);
	let prefix = format!("{directory}/");
	let files = manifest
		.files()
		.filter(|(p, _)| *p != directory && !p.starts_with(&prefix))
		.map(|(p, d)| (p.to_owned(), d))
		.collect();
	let replacement = SpaceBaseManifest::new(files)?;
	let bytes = replacement.canonical_bytes();
	let next = Digest::from_bytes(Sha256::digest(&bytes).into());
	if next == digest {
		return Ok(observed);
	}
	let members: BTreeSet<_> = replacement.files().map(|(_, d)| d.to_string()).collect();
	for member in &members {
		let d = member
			.parse()
			.map_err(|_| Error::Invalid("invalid digest".into()))?;
		if !blobs.exists(tenant, d).await? {
			return Err(Error::NotFound("Space Base file blob".into()));
		}
	}

	// Unpublished bytes can be collected by a concurrent upload cleanup.
	// Keep only the manifest's digest lock during PUT. Re-enter the earlier
	// resources without waiting and abandon publication on any change.
	let length = bytes.len() as u64;
	let mut tx = store.control_pool.begin(&scope).await?;
	store_content_with(
		blobs.as_ref(),
		&mut tx,
		tenant,
		next,
		length,
		Box::pin(std::io::Cursor::new(bytes)),
	)
	.await?;
	wipe.lock(&mut *tx, true).await?;
	locks::space(&mut *tx, tenant, space).await?;
	locks::versions(&mut *tx, space).await?;
	if current(&mut *tx, space).await? != observed {
		return Err(Error::TransactionPending);
	}
	version.is_current = false;
	SpaceBaseVersion::objects()
		.save_with_executor(&mut *tx, &version)
		.await
		.map_err(DbError::from)?;
	record_version(&mut tx, tenant, space, next, length, members, true).await?;
	collect_versions(&mut *tx, space).await?;
	let published = current(&mut *tx, space).await?;
	tx.commit().await?;
	Ok(published)
}
