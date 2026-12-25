//! Record writes under an idempotency key (#1657, ADR 0106).
//!
//! The IDs of the Record and of its versions follow from the key, so the
//! version history itself remembers the write and no second store is needed.
use super::{
	BatchOpOutcome, CollectionsError, CollectionsResult, RecordView, WriteMeta, framework,
	get_collection_by_id,
	request_keys::{self, Claim, RequestKey},
};
use crate::Error;
use crate::apps::collections::models::{RecordRow, RecordVersionRow};
use crate::database::lock_order::{self, LockKey, LockResource};
use aidash_domain::collections::{ChangeKind, RECORD_RESTORE_DAYS};
use chrono::Duration;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{Expr, IntoIden as _, SimpleExpr};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// One caller's key for one kind of write to one Collection, with the digest of
/// the whole request made under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteKey {
	id: Uuid,
	request: String,
}

impl WriteKey {
	/// `id` must follow from the caller, the operation, the Collection and the
	/// key, and `request` from everything the caller sent.
	pub(in crate::apps::collections) const fn new(id: Uuid, request: String) -> Self {
		Self { id, request }
	}

	pub(in crate::apps::collections) fn operation(&self, index: usize) -> KeyedOperation {
		KeyedOperation {
			key: self.clone(),
			index,
		}
	}
}

/// The place of one operation in a keyed write; a single write has index 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedOperation {
	key: WriteKey,
	index: usize,
}

impl KeyedOperation {
	pub(super) fn version_id(&self) -> Uuid {
		self.derive("version")
	}

	/// Without an ID of the caller's own, a repeated insert names the same
	/// Record. It is refused as a duplicate even after its version was pruned.
	pub(super) fn record_id(&self) -> Uuid {
		self.derive("record")
	}

	/// The same key at another place of the batch.
	pub(super) fn at(&self, index: usize) -> Self {
		self.key.operation(index)
	}

	/// Kept with the version, so that a repeat is known by the request alone.
	pub(super) fn digest(&self) -> &str {
		&self.key.request
	}

	fn derive(&self, part: &str) -> Uuid {
		Uuid::new_v5(&self.key.id, format!("{part}:{}", self.index).as_bytes())
	}
}

fn reused() -> CollectionsError {
	Error::Conflict(
		"this idempotency_key was used for another write, or the result of that write is no longer kept"
			.into(),
	)
	.into()
}

/// What the write under the key of `meta` did before, or `None` if it has not
/// happened. Holds the key until the transaction ends, so of two equal requests
/// at once the second one sees the result of the first.
///
/// The answer shows each Record as that write left it. Another request under the
/// same key is refused by its digest alone: a comparison with stored data would
/// tell a caller who may not read it whether a guess was right.
pub(super) async fn earlier(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	operations: usize,
	meta: &WriteMeta,
) -> CollectionsResult<Option<Vec<BatchOpOutcome>>> {
	let Some(KeyedOperation { key, .. }) = &meta.keyed else {
		return Ok(None);
	};
	// An equal request waits for the outcome of the first one.
	let lock_key = format!("record-write:{tenant}:{}", key.id);
	lock_order::advisory_xact(
		tx,
		LockResource::AdvisoryRecordWrite,
		LockKey::Text(lock_key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(lock_key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await?;

	let ids: Vec<Uuid> = (0..operations)
		.map(|index| key.operation(index).version_id())
		.collect();
	let mut versions: BTreeMap<Uuid, RecordVersionRow> = RecordVersionRow::objects()
		.filter(RecordVersionRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordVersionRow::field_node().eq(node.to_owned()))
		.filter(RecordVersionRow::field_collection_id().eq(collection_id))
		.filter(RecordVersionRow::field_id().is_in(ids.clone()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|row| (row.id, row))
		.collect();
	if versions.is_empty() {
		return Ok(None);
	}
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	if versions.len() != operations
		|| versions
			.values()
			.any(|row| row.write_digest.as_ref() != Some(&key.request))
	{
		return Err(reused());
	}
	let record_ids: BTreeSet<Uuid> = versions.values().map(|row| row.record_id).collect();
	let records: BTreeMap<Uuid, RecordRow> = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_node().eq(node.to_owned()))
		.filter(RecordRow::field_collection_id().eq(collection_id))
		.filter(RecordRow::field_id().is_in(record_ids.into_iter().collect::<Vec<_>>()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|row| (row.id, row))
		.collect();

	let mut outcomes = Vec::with_capacity(operations);
	for id in ids {
		let version = versions.remove(&id).ok_or_else(reused)?;
		let record = records.get(&version.record_id).ok_or_else(reused)?;
		outcomes.push(as_written(record, version)?);
	}
	Ok(Some(outcomes))
}

/// Uses the key of a restore up. Retention may prune the version that remembers
/// it, and unlike the other writes a restore names no version it expects, so
/// nothing else would stop an old request from bringing a Record back.
pub(super) async fn use_up_restore(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	meta: &WriteMeta,
) -> CollectionsResult<()> {
	let Some(operation) = &meta.keyed else {
		return Ok(());
	};
	let key = RequestKey {
		id: operation.version_id(),
		digest: operation.digest().to_owned(),
	};
	match request_keys::claim(tx, tenant, node, &key).await? {
		Claim::New => Ok(()),
		Claim::Repeated(_) => Err(reused()),
	}
}

fn as_written(record: &RecordRow, version: RecordVersionRow) -> CollectionsResult<BatchOpOutcome> {
	let change_kind = ChangeKind::parse(&version.change_kind)?;
	let deleted = change_kind == ChangeKind::Deleted;
	Ok(BatchOpOutcome {
		change_kind,
		record: RecordView {
			id: version.record_id,
			collection_id: version.collection_id,
			version: version.version,
			data: version.data.0,
			created_by: record.created_by.clone(),
			created_at: record.created_at,
			deleted_at: deleted.then_some(version.changed_at),
			deleted_by: deleted.then(|| version.changed_by.clone()),
			purge_after: deleted.then(|| version.changed_at + Duration::days(RECORD_RESTORE_DAYS)),
			updated_by: version.changed_by,
			updated_at: version.changed_at,
		},
	})
}
