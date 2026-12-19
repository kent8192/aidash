//! The logical upper at the instant a parent completes. Its immutable child inputs
//! can be committed with the parent without changing a still-running preview's PVC.
use super::*;
use std::collections::BTreeSet;

pub(super) async fn retain(
	children: FinalChildren,
	store: &Store,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	accepted: &BTreeSet<String>,
) -> Result<()> {
	let Some((mut manifest, bytes)) = children.leftovers(accepted) else {
		return Ok(());
	};
	let bytes = serde_json::to_vec(&bytes)?;
	let d = Digest::from_bytes(Sha256::digest(&bytes).into());
	bases::store_content(
		store,
		tx,
		&layer.tenant,
		d,
		bytes.len() as u64,
		Box::pin(Cursor::new(bytes)),
	)
	.await?;
	manifest.insert("index.json".into(), d);
	let sizes = sizes(tx, &layer.tenant, manifest.values()).await?;
	let total = sizes
		.values()
		.try_fold(0i64, |sum, v| sum.checked_add(*v))
		.ok_or_else(|| Error::Conflict("retained layer size overflow".into()))?;
	let version = bases::version(
		store,
		tx,
		&layer.tenant,
		layer.scratch_space_id,
		&SpaceBaseManifest::new(manifest)?,
		false,
	)
	.await?;
	layer.retained_version_id = Some(version.id);
	layer.retained_bytes = Some(total);
	Ok(())
}

pub(super) async fn sizes<'a>(
	tx: &mut Transaction,
	tenant: &str,
	digests: impl Iterator<Item = &'a Digest>,
) -> Result<BTreeMap<String, i64>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let keys: BTreeSet<_> = digests.map(ToString::to_string).collect();
	let keys: Vec<_> = keys.into_iter().collect();
	let mut sizes = BTreeMap::new();
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(
			&Query::select()
				.columns(["digest", "size"])
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("digest").is_in(batch.iter().cloned()))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for row in rows {
			sizes.insert(row.try_get("digest")?, row.try_get("size")?);
		}
	}
	if sizes.len() != keys.len() || sizes.values().any(|size| *size < 0) {
		return Err(Error::Conflict("invalid child Fold blob inventory".into()));
	}
	Ok(sizes)
}

/// Apply unaccepted edits and the parent's side of conflicts. Child variants
/// stay rooted in the private archive and never appear as ordinary paths.
pub(super) async fn restore(
	store: &Store,
	tenant: &str,
	files: &Files,
	work: &mut Files,
) -> Result<()> {
	#[derive(serde::Deserialize)]
	struct Index {
		edits: BTreeMap<String, Option<String>>,
		parent: BTreeMap<String, Option<String>>,
	}
	let invalid = || Error::Invalid("invalid retained Task Layer archive".into());
	let index = files.get("index.json").ok_or_else(invalid)?;
	let index: Index = serde_json::from_slice(&blob(store, tenant, *index, MAX_BYTES).await?)?;
	for (path, value) in index.edits.into_iter().chain(index.parent) {
		if let Some(hash) = value {
			let digest = files.get(&format!("files/{hash}")).ok_or_else(invalid)?;
			if digest.to_string() != hash {
				return Err(invalid());
			}
			work.insert(path, *digest);
		} else {
			work.remove(&path);
		}
	}
	Ok(())
}
