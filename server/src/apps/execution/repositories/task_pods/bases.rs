//! Immutable Space Base versions. Their blobs are staged outside any
//! transaction by [`super::publication`]; the transactions here record them.
use super::{
	fold::Files,
	publication::{Draft, NewVersion, sha},
	*,
};
use crate::apps::execution::repositories::blob_fencing::staging::Purpose;
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource},
	native::Transaction,
};
use aidash_application::{scratch::space_base::SpaceBaseRepository, tenancy::TenancyScope};
use aidash_domain::capabilities::Digest;
use aidash_domain::scratch::lifecycle::MaterializationState;
use reinhardt::query::{
	ColumnRef, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use std::collections::BTreeSet;

/// The current version of `space`.
pub(super) async fn current_version(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
) -> Result<Option<SpaceBaseVersion>> {
	Ok(SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_is_current().eq(true))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop())
}

/// Make `next` the current version instead of `prior`, in the transaction
/// that holds the Space lock and promoted `next`'s manifest.
pub(super) async fn swap(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	prior: Option<SpaceBaseVersion>,
	next: &NewVersion,
) -> Result<SpaceBaseVersion> {
	if let Some(mut row) = prior {
		row.is_current = false;
		SpaceBaseVersion::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(DbError::from)?;
	}
	let mut version = next.record(tx, tenant, space).await?;
	version.is_current = true;
	SpaceBaseVersion::objects()
		.save_with_executor(&mut **tx, &version)
		.await
		.map_err(DbError::from)?;
	collect_versions(&mut **tx, space).await?;
	Ok(version)
}

/// The current version of `space`, created empty when the Space has none.
/// Runs outside any transaction, so placement and Fold find a base to read
/// from the database alone.
pub(super) async fn ensure(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
) -> Result<SpaceBaseVersion> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	let found = current_version(&mut **tx, space).await?;
	tx.commit().await?;
	if let Some(version) = found {
		return Ok(version);
	}
	let mut draft = Draft::new(store, tenant).await?;
	let empty = draft.version(Files::new())?;
	let staged = draft
		.stage(Purpose::SpaceBase, BTreeSet::new(), MISSING_MEMBER)
		.await?;
	let recorded: Result<_> = async {
		let mut tx = store.control_pool.begin_with(outside, &scope).await?;
		staged.lock(&mut tx).await?;
		locks::space(&mut **tx, tenant, space).await?;
		if let Some(version) = current_version(&mut **tx, space).await? {
			return Ok(version);
		}
		staged.promote(&mut tx).await?;
		let version = swap(&mut tx, tenant, space, None, &empty).await?;
		tx.commit().await?;
		Ok(version)
	}
	.await;
	staged.release().await;
	recorded
}

/// The digest of the empty Space Base manifest.
pub(super) fn empty_digest() -> Digest {
	sha(&SpaceBaseManifest::default().canonical_bytes())
}

/// Record a finished, non-current version of `space` whose manifest and
/// member blobs the caller promoted or pinned in this transaction. A row with
/// the same digest is reused. One a Checkpoint Tree is still constructing may
/// lack members (ADR 0255 §2b); it is completed here, and its Materializer
/// then adopts the finished row.
pub(super) async fn record_prepared(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	digest: Digest,
	bytes: u64,
	members: BTreeSet<String>,
) -> Result<SpaceBaseVersion> {
	let hash = digest.to_string();
	let size = i64::try_from(bytes)
		.map_err(|_| Error::Invalid("Space Base manifest size overflow".into()))?;
	crate::database::native::query(
		&Query::insert()
			.into_table("execution_space_base_versions")
			.columns([
				"id",
				"tenant",
				"scratch_space_id",
				"digest",
				"manifest_bytes",
				"is_current",
				"created_at",
			])
			.values(vec![
				Uuid::new_v4().into(),
				tenant.to_owned().into(),
				space.into(),
				hash.clone().into(),
				size.into(),
				false.into(),
				chrono::Utc::now().into(),
			])
			.map_err(Error::Invalid)?
			.on_conflict(
				reinhardt::query::OnConflict::columns(["tenant", "scratch_space_id", "digest"])
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	let mut row = lock_digest_version(&mut *tx, space, &hash)
		.await?
		// Collected between the insert and the read: try again.
		.ok_or(Error::TransactionPending)?;
	insert_members(tx, tenant, space, &row, members).await?;
	if row.constructing_for.is_some() {
		row.constructing_for = None;
		SpaceBaseVersion::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.map_err(DbError::from)?;
	}
	Ok(row)
}

/// The version of `space` with `digest`, locked. Several versions are locked in
/// the order of their digests, so the digest is the key. One that a caller asks
/// for out of that order is refused instead of waited for (ADR 0256).
pub(super) async fn lock_digest_version(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	digest: &str,
) -> Result<Option<SpaceBaseVersion>> {
	locked_version(
		tx,
		LockKey::Text(digest.to_owned()),
		Expr::col("scratch_space_id")
			.eq(Expr::value(space))
			.and(Expr::col("digest").eq(digest.to_owned())),
	)
	.await
}

async fn locked_version(
	tx: &mut dyn TransactionExecutor,
	key: LockKey,
	filter: SimpleExpr,
) -> Result<Option<SpaceBaseVersion>> {
	let versions = LockResource::ExecutionSpaceBaseVersions;
	let behavior = lock_order::late_in(&mut *tx, versions, std::slice::from_ref(&key)).await?;
	lock_order::queries::query_optional_model(
		tx,
		versions,
		vec![key],
		LockMode::Update,
		behavior,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("execution_space_base_versions")
			.and_where(filter)
			.to_owned(),
	)
	.await
}

/// Records each member once. A version under construction may already hold
/// some of them, and `(version_id, digest)` is unique.
pub(super) async fn insert_members(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	version: &SpaceBaseVersion,
	members: BTreeSet<String>,
) -> Result<()> {
	if members.is_empty() {
		return Ok(());
	}
	let mut insert = Query::insert();
	insert.into_table("execution_space_base_blobs").columns([
		"id",
		"tenant",
		"scratch_space_id",
		"version_id",
		"digest",
	]);
	for hash in members {
		insert
			.values(vec![
				Uuid::new_v4().into(),
				tenant.to_owned().into(),
				space.into(),
				version.id.into(),
				hash.into(),
			])
			.map_err(Error::Invalid)?;
	}
	insert.on_conflict(
		reinhardt::query::OnConflict::columns(["version_id", "digest"])
			.do_nothing()
			.to_owned(),
	);
	crate::database::native::query(&insert.to_string(PostgresQueryBuilder))
		.execute(tx)
		.await?;
	Ok(())
}

#[async_trait::async_trait]
impl SpaceBaseRepository for Store {
	async fn publish(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		space: Uuid,
		expected: Option<Digest>,
		manifest: &SpaceBaseManifest,
	) -> aidash_application::Result<Digest> {
		let scope = TenancyScope::tenant(tenant)?;
		let expected = expected.map(|digest| digest.to_string());
		let advanced = || aidash_application::Error::Conflict("Space Base advanced".into());
		let mut tx = self.control_pool.begin_with(outside, &scope).await?;
		let prior = current_version(&mut **tx, space).await?;
		if prior.as_ref().map(|row| &row.digest) != expected.as_ref() {
			return Err(advanced());
		}
		let owned = match &prior {
			Some(prior) => members(&mut **tx, prior.id).await?,
			None => BTreeSet::new(),
		};
		tx.commit().await?;

		// The prior version, checked again below, owns what it already names.
		let files: Files = manifest.files().map(|(p, d)| (p.to_owned(), d)).collect();
		let pins = files
			.values()
			.filter(|digest| !owned.contains(&digest.to_string()))
			.copied()
			.collect();
		let mut draft = Draft::new(self, tenant).await?;
		let next = draft.version(files)?;
		let staged = draft
			.stage(Purpose::SpaceBase, pins, MISSING_MEMBER)
			.await?;
		let published: aidash_application::Result<_> = async {
			let mut tx = self.control_pool.begin_with(outside, &scope).await?;
			staged.lock(&mut tx).await?;
			let mut locked = Locked::space(tx, tenant, space).await?;
			let current = locked_version(
				&mut **locked.tx(),
				LockKey::Uuid(space),
				Expr::col("scratch_space_id")
					.eq(Expr::value(space))
					.and(Expr::col("is_current").eq(true)),
			)
			.await?;
			if current.as_ref().map(|row| row.id) != prior.as_ref().map(|row| row.id) {
				return Err(advanced());
			}
			staged.promote(locked.tx()).await?;
			swap(locked.tx(), tenant, space, current, &next).await?;
			locked.commit().await?;
			Ok(next.digest)
		}
		.await;
		staged.release().await;
		published
	}
}

/// The refusal when a version names a file that is not stored.
const MISSING_MEMBER: &str = "Space Base file blob";

/// The digests `version` names.
pub(super) async fn members(
	tx: &mut dyn TransactionExecutor,
	version: Uuid,
) -> Result<BTreeSet<String>> {
	Ok(crate::database::native::query_scalar::<String>(
		&Query::select()
			.column("digest")
			.from("execution_space_base_blobs")
			.and_where(Expr::col("version_id").eq(Expr::value(version)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?
	.into_iter()
	.collect())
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
						)
						// What a snapshot's capture provenance will name
						// while it streams (ADR 0255 §2b).
						.or(Expr::col(("execution_layer_captures", "space_ancestor_id"))
							.equals(("execution_space_base_versions", "id")))
						.or(Expr::col(("execution_layer_captures", "patch_version_id"))
							.equals(("execution_space_base_versions", "id"))),
				)
				.to_owned(),
		))
		// Checkpoint Trees pin their capture inputs and published outputs
		// (ADR 0255 §2b). The patch provenance is JSON, so it has no foreign
		// key and must be named here.
		.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::value(1))
				.from("execution_layer_checkpoints")
				.and_where(
					Expr::col(("execution_layer_checkpoints", "tenant"))
						.equals(("execution_space_base_versions", "tenant")),
				)
				.and_where(
					Expr::col(("execution_layer_checkpoints", "scratch_space_id"))
						.equals(("execution_space_base_versions", "scratch_space_id")),
				)
				.and_where(
					[
						"input_base_version_id",
						"input_inherited_version_id",
						"space_ancestor_id",
						"output_upper_manifest_version_id",
						"output_effective_work_version_id",
						"output_inherited_layout_version_id",
					]
					.into_iter()
					.map(|column| {
						Expr::col(("execution_layer_checkpoints", column))
							.equals(("execution_space_base_versions", "id"))
					})
					.fold(
						SimpleExpr::from(Expr::cust(
							"(execution_layer_checkpoints.input_patch_provenance \
							 ->> 'patch_version_id')::uuid = execution_space_base_versions.id",
						)),
						|any, pinned| any.or(pinned),
					),
				)
				.to_owned(),
		))
		// A version under construction survives only while its tree is still
		// pending; an abandoned one is collected with its members.
		.and_where(
			Expr::col("constructing_for").is_null().or(Expr::not_exists(
				Query::select()
					.expr(Expr::value(1))
					.from("execution_layer_checkpoints")
					.and_where(
						Expr::col(("execution_layer_checkpoints", "id"))
							.equals(("execution_space_base_versions", "constructing_for")),
					)
					.and_where(
						Expr::col(("execution_layer_checkpoints", "materialization_state"))
							.eq(MaterializationState::Pending.as_str()),
					)
					.to_owned(),
			)),
		);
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
pub(super) async fn remove_thread(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	wipe: &ThreadWipe<'_>,
) -> Result<Current> {
	let tenant = wipe.tenant;
	let space = wipe.space;
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	wipe.lock(&mut **tx, true).await?;
	locks::space(&mut **tx, tenant, space).await?;
	let observed = current(&mut **tx, space).await?;
	let Some((id, _)) = &observed else {
		tx.commit().await?;
		return Ok(None);
	};
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(*id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::TransactionPending)?;
	tx.commit().await?;
	let mut draft = Draft::new(store, tenant).await?;
	let directory = format!("threads/{}", wipe.thread);
	let prefix = format!("{directory}/");
	let mut files = draft.files(&version).await?;
	files.retain(|p, _| *p != directory && !p.starts_with(&prefix));
	let next = draft.version(files)?;
	if next.digest.to_string() == version.digest {
		return Ok(observed);
	}
	let kept: BTreeSet<_> = next.files.values().copied().collect();
	if draft.sizes(outside, kept.iter().copied()).await?.len() != kept.len() {
		return Err(Error::NotFound(MISSING_MEMBER.into()));
	}

	// The observed version owns every file the next one keeps, so only the
	// new manifest is staged. Re-enter the earlier resources without waiting
	// and abandon publication on any change.
	let staged = draft
		.stage(Purpose::SpaceBase, BTreeSet::new(), MISSING_MEMBER)
		.await?;
	let published: Result<_> = async {
		let mut tx = store.control_pool.begin_with(outside, &scope).await?;
		wipe.lock(&mut **tx, true).await?;
		staged.lock(&mut tx).await?;
		locks::space(&mut **tx, tenant, space).await?;
		locks::versions(&mut **tx, space).await?;
		if current(&mut **tx, space).await? != observed {
			return Err(Error::TransactionPending);
		}
		staged.promote(&mut tx).await?;
		swap(&mut tx, tenant, space, Some(version), &next).await?;
		let published = current(&mut **tx, space).await?;
		tx.commit().await?;
		Ok(published)
	}
	.await;
	staged.release().await;
	published
}
