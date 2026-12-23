//! Record writes under an idempotency key (#1657, ADR 0106).
//!
//! The IDs of the Record and of its versions follow from the key, so the
//! version history itself remembers the write and no second store is needed.
use super::{
	BatchOp, BatchOpOutcome, CollectionsError, CollectionsResult, RecordView, WriteMeta, framework,
	get_collection_by_id,
};
use crate::Error;
use crate::apps::collections::models::{RecordRow, RecordVersionRow};
use crate::database::lock_order::{self, LockKey, LockResource};
use aidash_domain::collections::{ChangeKind, EvidenceRef, RECORD_RESTORE_DAYS, apply_merge_patch};
use chrono::Duration;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{Expr, IntoIden as _, SimpleExpr};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// One caller's key for one kind of write to one Collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteKey(Uuid);

impl WriteKey {
	/// `id` must follow from the caller, the operation, the Collection and the key.
	pub(in crate::apps::collections) const fn new(id: Uuid) -> Self {
		Self(id)
	}

	pub(in crate::apps::collections) const fn operation(self, index: usize) -> KeyedOperation {
		KeyedOperation { key: self, index }
	}
}

/// The place of one operation in a keyed write; a single write has index 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyedOperation {
	key: WriteKey,
	index: usize,
}

impl KeyedOperation {
	pub(super) fn version_id(self) -> Uuid {
		self.derive("version")
	}

	/// Without an ID of the caller's own, a repeated insert names the same
	/// Record. It is refused as a duplicate even after its version was pruned.
	pub(super) fn record_id(self) -> Uuid {
		self.derive("record")
	}

	/// The same key at another place of the batch.
	pub(super) const fn at(self, index: usize) -> Self {
		self.key.operation(index)
	}

	fn derive(self, part: &str) -> Uuid {
		Uuid::new_v5(&self.key.0, format!("{part}:{}", self.index).as_bytes())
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
/// same key is refused.
pub(super) async fn earlier(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	operations: impl FnOnce() -> Vec<BatchOp>,
	meta: &WriteMeta,
) -> CollectionsResult<Option<Vec<BatchOpOutcome>>> {
	let Some(KeyedOperation { key, .. }) = meta.keyed else {
		return Ok(None);
	};
	// An equal request waits for the outcome of the first one.
	let lock_key = format!("record-write:{tenant}:{}", key.0);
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

	let operations = operations();
	// One ID more than asked for shows that the earlier batch was longer.
	let ids: Vec<Uuid> = (0..=operations.len())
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
	if versions.len() != operations.len() {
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

	let mut outcomes = Vec::with_capacity(operations.len());
	for (index, operation) in operations.iter().enumerate() {
		let version = versions.remove(&ids[index]).ok_or_else(reused)?;
		let before = match operation {
			BatchOp::Update { .. } => {
				data_before(&mut *tx, tenant, node, collection_id, &version).await?
			}
			_ => None,
		};
		if !did(
			operation,
			&meta.evidence,
			key.operation(index),
			&version,
			before.as_ref(),
		)? {
			return Err(reused());
		}
		let record = records.get(&version.record_id).ok_or_else(reused)?;
		outcomes.push(as_written(record, version)?);
	}
	Ok(Some(outcomes))
}

async fn data_before(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	version: &RecordVersionRow,
) -> CollectionsResult<Option<Value>> {
	Ok(RecordVersionRow::objects()
		.filter(RecordVersionRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordVersionRow::field_node().eq(node.to_owned()))
		.filter(RecordVersionRow::field_collection_id().eq(collection_id))
		.filter(RecordVersionRow::field_record_id().eq(version.record_id))
		.filter(RecordVersionRow::field_version().eq(version.version - 1))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| row.data.0))
}

/// Whether `operation` asks for exactly what `version` recorded.
fn did(
	operation: &BatchOp,
	shared_evidence: &[EvidenceRef],
	keyed: KeyedOperation,
	version: &RecordVersionRow,
	before: Option<&Value>,
) -> CollectionsResult<bool> {
	let kind = ChangeKind::parse(&version.change_kind)?;
	let mut asked_evidence = shared_evidence.to_vec();
	let same = match operation {
		BatchOp::Insert { id, data, evidence } => {
			asked_evidence.extend(evidence.iter().cloned());
			kind == ChangeKind::Inserted
				&& version.record_id == id.unwrap_or_else(|| keyed.record_id())
				&& version.data.0 == *data
		}
		BatchOp::Update {
			id,
			expected_version,
			patch,
			evidence,
		} => {
			asked_evidence.extend(evidence.iter().cloned());
			kind == ChangeKind::Updated
				&& version.record_id == *id
				&& version.version == expected_version.saturating_add(1)
				&& patched_to(patch, version, before)?
		}
		BatchOp::Delete {
			id,
			expected_version,
			evidence,
		} => {
			asked_evidence.extend(evidence.iter().cloned());
			kind == ChangeKind::Deleted
				&& version.record_id == *id
				&& version.version == expected_version.saturating_add(1)
		}
		BatchOp::Restore { id, evidence } => {
			asked_evidence.extend(evidence.iter().cloned());
			kind == ChangeKind::Restored && version.record_id == *id
		}
	};
	Ok(same && serde_json::to_value(asked_evidence).map_err(Error::from)? == version.evidence.0)
}

/// The history keeps results, not patches: a patch is the same one if it leads
/// from the version before to the recorded one. When retention has pruned the
/// version before, it must explain every recorded change and change nothing more.
fn patched_to(
	patch: &Value,
	version: &RecordVersionRow,
	before: Option<&Value>,
) -> CollectionsResult<bool> {
	if let Some(before) = before {
		return Ok(apply_merge_patch(before, patch)?.0 == version.data.0);
	}
	let changed: Vec<String> =
		serde_json::from_value(version.changed_fields.0.clone()).map_err(Error::from)?;
	Ok(changed.iter().all(|field| patch.get(field).is_some())
		&& apply_merge_patch(&version.data.0, patch)?.0 == version.data.0)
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
