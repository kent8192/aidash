//! Transactional persistence for versioned collections (#1655).
//!
//! Enforces strict lock ordering (ascending Collection UUID, then ascending
//! Record UUID), validates rules and same-Node references, maintains
//! `collection_unique_values`, appends immutable provenance versions, enforces
//! `retained_bytes` quota, and enqueues pointer-only `data_change` Duty events
//! in the writer's transaction.
use super::framework;
use super::models::{
	CollectionRow, CollectionRuleRow, RecordRow, RecordVersionRow, UniqueValueRow,
};
use super::query_builder::{self, AggregateRowResult};
use crate::Error;
use crate::apps::workspaces::repositories::duty_events::{
	self, DataChangeNotice, EventCause, WatchingDuties,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use aidash_domain::collections::{
	AggregateSpec, COLLECTION_RESTORE_DAYS, ChangeKind, CollectionName, CollectionRule,
	CollectionRuleKind, DEFAULT_PAGE_LIMIT, EvidenceRef, FieldPath, FieldValueType, FilterExpr,
	MAX_VALUE_BYTES, RECORD_RESTORE_DAYS, RuleViolation, SortSpec, WriteProvenance,
	apply_merge_patch, extract_path, normalize_unique_key, validate_record, validate_record_size,
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Json, Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod keyed;
pub(crate) mod request_keys;
pub use keyed::{KeyedOperation, WriteKey};

fn is_unique_violation(error: &Error) -> Option<String> {
	let Error::Framework(fw) = error else {
		return None;
	};
	let db_err = fw.database_error()?;
	(db_err.code() == Some("23505")).then(|| db_err.message().to_owned())
}

/// Stable error codes mapped by GraphQL (`extensions.code`) and tool callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CollectionsErrorCode {
	Forbidden,
	NotFound,
	VersionConflict,
	DuplicateKey,
	BrokenReference,
	RuleViolation,
	QuotaExceeded,
	Invalid,
}

impl CollectionsErrorCode {
	pub const fn as_str(self) -> &'static str {
		use aidash_domain::app_api::AppApiErrorCode;
		match self {
			Self::Forbidden => AppApiErrorCode::Forbidden,
			Self::NotFound => AppApiErrorCode::NotFound,
			Self::VersionConflict => AppApiErrorCode::VersionConflict,
			Self::DuplicateKey => AppApiErrorCode::DuplicateKey,
			Self::BrokenReference => AppApiErrorCode::BrokenReference,
			Self::RuleViolation => AppApiErrorCode::RuleViolation,
			Self::QuotaExceeded => AppApiErrorCode::QuotaExceeded,
			Self::Invalid => AppApiErrorCode::Invalid,
		}
		.as_str()
	}
}

/// Structured error returned by collection repository and service operations.
#[derive(Debug, thiserror::Error)]
pub enum CollectionsError {
	#[error("{message}")]
	Domain {
		code: CollectionsErrorCode,
		message: String,
		details: Option<Value>,
	},
	#[error(transparent)]
	Server(Error),
}

impl CollectionsError {
	pub fn domain(
		code: CollectionsErrorCode,
		message: impl Into<String>,
		details: Option<Value>,
	) -> Self {
		Self::Domain {
			code,
			message: message.into(),
			details,
		}
	}

	pub fn forbidden(message: impl Into<String>) -> Self {
		Self::domain(CollectionsErrorCode::Forbidden, message, None)
	}

	pub fn not_found(message: impl Into<String>) -> Self {
		Self::domain(CollectionsErrorCode::NotFound, message, None)
	}

	pub fn version_conflict(record_id: Uuid, expected: i64, actual: i64) -> Self {
		Self::domain(
			CollectionsErrorCode::VersionConflict,
			format!("record {record_id} version conflict: expected {expected}, found {actual}"),
			Some(json!({
				"record_id": record_id,
				"expected_version": expected,
				"actual_version": actual,
			})),
		)
	}

	pub fn duplicate_key(message: impl Into<String>, details: Option<Value>) -> Self {
		Self::domain(CollectionsErrorCode::DuplicateKey, message, details)
	}

	pub fn broken_reference(message: impl Into<String>, details: Option<Value>) -> Self {
		Self::domain(CollectionsErrorCode::BrokenReference, message, details)
	}

	pub fn rule_violation(message: impl Into<String>, details: Option<Value>) -> Self {
		Self::domain(CollectionsErrorCode::RuleViolation, message, details)
	}

	pub fn quota_exceeded(message: impl Into<String>) -> Self {
		Self::domain(CollectionsErrorCode::QuotaExceeded, message, None)
	}

	pub fn invalid(message: impl Into<String>) -> Self {
		Self::domain(CollectionsErrorCode::Invalid, message, None)
	}

	pub fn code(&self) -> Option<CollectionsErrorCode> {
		match self {
			Self::Domain { code, .. } => Some(*code),
			Self::Server(Error::ForbiddenBecause(_) | Error::Unauthorized)
			| Self::Server(Error::AccountSuspended { .. })
			| Self::Server(Error::CredentialForbidden(_))
			| Self::Server(Error::CredentialUnauthorized(_)) => Some(CollectionsErrorCode::Forbidden),
			Self::Server(Error::NotFound(_)) => Some(CollectionsErrorCode::NotFound),
			Self::Server(Error::Invalid(_) | Error::Unprocessable(_)) => {
				Some(CollectionsErrorCode::Invalid)
			}
			Self::Server(Error::Conflict(msg)) if msg.starts_with("STORAGE_QUOTA") => {
				Some(CollectionsErrorCode::QuotaExceeded)
			}
			Self::Server(_) => None,
		}
	}

	pub fn details(&self) -> Option<&Value> {
		match self {
			Self::Domain { details, .. } => details.as_ref(),
			Self::Server(_) => None,
		}
	}

	pub fn into_server_error(self) -> Error {
		match self {
			Self::Server(err) => err,
			Self::Domain { code, message, .. } => match code {
				CollectionsErrorCode::Forbidden => {
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
				}
				CollectionsErrorCode::NotFound => Error::NotFound(message),
				CollectionsErrorCode::VersionConflict
				| CollectionsErrorCode::DuplicateKey
				| CollectionsErrorCode::QuotaExceeded => Error::Conflict(message),
				CollectionsErrorCode::BrokenReference | CollectionsErrorCode::RuleViolation => {
					Error::Unprocessable(message)
				}
				CollectionsErrorCode::Invalid => Error::Invalid(message),
			},
		}
	}
}

impl From<Error> for CollectionsError {
	fn from(error: Error) -> Self {
		match error {
			Error::Conflict(ref msg) if msg.starts_with("STORAGE_QUOTA") => {
				Self::quota_exceeded(msg.clone())
			}
			other => Self::Server(other),
		}
	}
}

impl From<aidash_domain::Error> for CollectionsError {
	fn from(error: aidash_domain::Error) -> Self {
		match error {
			aidash_domain::Error::Invalid(msg) => Self::invalid(msg),
			other => Self::Server(Error::from(other)),
		}
	}
}

pub type CollectionsResult<T> = std::result::Result<T, CollectionsError>;

/// Server view of a collection, carrying the live PostgreSQL `node` name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionView {
	pub id: Uuid,
	pub node: String,
	pub name: CollectionName,
	pub retention_days: Option<i32>,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
	pub deleted_at: Option<DateTime<Utc>>,
	pub deleted_by: Option<String>,
	pub purge_after: Option<DateTime<Utc>>,
}

/// Server view of an integrity rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionRuleView {
	pub id: Uuid,
	pub collection_id: Uuid,
	pub field_path: FieldPath,
	pub kind: CollectionRuleKind,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
}

/// Server view of a collection record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordView {
	pub id: Uuid,
	pub collection_id: Uuid,
	pub version: i64,
	pub data: Value,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
	pub updated_by: String,
	pub updated_at: DateTime<Utc>,
	pub deleted_at: Option<DateTime<Utc>>,
	pub deleted_by: Option<String>,
	pub purge_after: Option<DateTime<Utc>>,
}

/// Server view of an immutable record version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordVersionView {
	pub id: Uuid,
	pub record_id: Uuid,
	pub collection_id: Uuid,
	pub version: i64,
	pub change_kind: ChangeKind,
	pub data: Value,
	pub changed_fields: Vec<String>,
	pub provenance: WriteProvenance,
	pub evidence: Vec<EvidenceRef>,
}

/// One-level expanded reference target for a `reference` rule field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedReferenceView {
	pub deleted: bool,
	pub record: Option<RecordView>,
}

/// Paginated record query result with optional one-level reference expansion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordPage {
	pub records: Vec<RecordView>,
	pub total: usize,
	pub limit: usize,
	pub offset: usize,
	pub references: BTreeMap<Uuid, BTreeMap<String, ResolvedReferenceView>>,
}

/// One violating live record returned by [`list_rule_violations`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRuleViolationView {
	pub record_id: Uuid,
	pub violation: RuleViolation,
}

/// Reference to a target collection on the same `(tenant, node)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionRef {
	Id(Uuid),
	Name(String),
}

/// Rule specification supplied to [`set_rule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionRuleSpec {
	Unique,
	Required,
	Type(FieldValueType),
	Reference { target_collection: CollectionRef },
}

/// Provenance and evidence metadata attached to a record write.
#[derive(Debug, Clone)]
pub struct WriteMeta {
	pub provenance: WriteProvenance,
	pub evidence: Vec<EvidenceRef>,
	/// Set when the caller gave an idempotency key.
	pub keyed: Option<KeyedOperation>,
}

/// Result of a write operation along with subscribed Duty IDs to wake post-commit.
#[derive(Debug, Clone)]
pub struct WriteOutcome<T> {
	pub value: T,
	pub affected_duties: Vec<Uuid>,
}

/// Single operation inside an atomic [`batch_write`].
pub use aidash_application::collections::RecordWriteOp as BatchOp;

/// Outcome of one operation inside [`batch_write`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchOpOutcome {
	pub change_kind: ChangeKind,
	pub record: RecordView,
}

/// Query parameters for [`query_records`].
#[derive(Debug, Clone, Default)]
pub struct RecordQueryParams {
	pub filter: Option<FilterExpr>,
	pub sort: Vec<SortSpec>,
	pub limit: Option<usize>,
	pub offset: Option<usize>,
	pub include_deleted: bool,
	pub include_references: Vec<String>,
}

/// Aggregation parameters for [`aggregate_records`].
#[derive(Debug, Clone, Default)]
pub struct AggregateParams {
	pub filter: Option<FilterExpr>,
	pub group_by: Vec<aidash_domain::collections::GroupBySpec>,
	pub aggregates: Vec<AggregateSpec>,
	pub include_deleted: bool,
}

fn collection_view(row: CollectionRow) -> CollectionsResult<CollectionView> {
	Ok(CollectionView {
		id: row.id,
		node: row.node,
		name: CollectionName::parse(&row.name)?,
		retention_days: row.retention_days,
		created_by: row.created_by,
		created_at: row.created_at,
		deleted_at: row.deleted_at,
		deleted_by: row.deleted_by,
		purge_after: row.purge_after,
	})
}

fn record_view(row: RecordRow) -> RecordView {
	RecordView {
		id: row.id,
		collection_id: row.collection_id,
		version: row.version,
		data: row.data.0,
		created_by: row.created_by,
		created_at: row.created_at,
		updated_by: row.updated_by,
		updated_at: row.updated_at,
		deleted_at: row.deleted_at,
		deleted_by: row.deleted_by,
		purge_after: row.purge_after,
	}
}

fn version_view(row: RecordVersionRow) -> CollectionsResult<RecordVersionView> {
	let changed_fields: Vec<String> =
		serde_json::from_value(row.changed_fields.0).map_err(Error::from)?;
	let evidence: Vec<EvidenceRef> = serde_json::from_value(row.evidence.0).map_err(Error::from)?;
	Ok(RecordVersionView {
		id: row.id,
		record_id: row.record_id,
		collection_id: row.collection_id,
		version: row.version,
		change_kind: ChangeKind::parse(&row.change_kind)?,
		data: row.data.0,
		changed_fields,
		provenance: WriteProvenance {
			changed_by: row.changed_by,
			changed_at: row.changed_at,
			run_id: row.run_id,
			app_version_id: row.app_version_id,
			script_tool_version: row.script_tool_version,
			cause_event_id: row.cause_event_id,
		},
		evidence,
	})
}

fn rule_kind_of(
	row: &CollectionRuleRow,
	target_names: &BTreeMap<Uuid, String>,
) -> CollectionsResult<CollectionRuleKind> {
	match row.kind.as_str() {
		"unique" => Ok(CollectionRuleKind::Unique),
		"required" => Ok(CollectionRuleKind::Required),
		"type" => {
			let raw = row
				.value_type
				.as_deref()
				.ok_or_else(|| CollectionsError::invalid("type rule is missing value_type"))?;
			Ok(CollectionRuleKind::Type(FieldValueType::parse(raw)?))
		}
		"reference" => {
			let target_collection_id = row.target_collection_id.ok_or_else(|| {
				CollectionsError::invalid("reference rule is missing target_collection_id")
			})?;
			Ok(CollectionRuleKind::Reference {
				target_collection_id,
				target_collection_name: target_names.get(&target_collection_id).cloned(),
			})
		}
		other => Err(CollectionsError::invalid(format!(
			"unknown collection rule kind {other}"
		))),
	}
}

fn domain_rules(
	rows: &[CollectionRuleRow],
	target_names: &BTreeMap<Uuid, String>,
) -> CollectionsResult<Vec<CollectionRule>> {
	rows.iter()
		.map(|row| {
			Ok(CollectionRule {
				id: row.id,
				collection_id: row.collection_id,
				field_path: FieldPath::parse(&row.field_path)?,
				kind: rule_kind_of(row, target_names)?,
				created_by: row.created_by.clone(),
				created_at: row.created_at,
			})
		})
		.collect()
}

fn json_bytes(value: &Value) -> CollectionsResult<i64> {
	Ok(serde_json::to_vec(value).map_err(Error::from)?.len() as i64)
}

fn ensure_object(data: &Value) -> CollectionsResult<()> {
	if !data.is_object() {
		return Err(CollectionsError::invalid(
			"record data must be a JSON object",
		));
	}
	Ok(())
}

fn all_top_level_fields(data: &Value) -> Vec<String> {
	let Some(obj) = data.as_object() else {
		return Vec::new();
	};
	let mut keys: Vec<String> = obj.keys().cloned().collect();
	keys.sort();
	keys
}

async fn lock_collection(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	id: Uuid,
	mode: LockMode,
) -> CollectionsResult<Option<CollectionRow>> {
	let query = Query::select()
		.columns(
			[
				"id",
				"tenant",
				"node",
				"name",
				"retention_days",
				"created_by",
				"created_at",
				"deleted_at",
				"deleted_by",
				"purge_after",
			]
			.map(Alias::new),
		)
		.from(Alias::new("collections"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	let row = lock_order::late::query_optional(
		tx,
		LockResource::Collections,
		vec![LockKey::Uuid(id)],
		mode,
		query,
	)
	.await?;
	Ok(row
		.map(|row| serde_json::from_value(QueryRow::from_backend_row(row.into_inner()).data))
		.transpose()
		.map_err(Error::from)?)
}

async fn lock_collection_for_share(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	id: Uuid,
) -> CollectionsResult<Option<CollectionRow>> {
	lock_collection(tx, tenant, node, id, LockMode::Share).await
}

async fn lock_collections_for_share(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	ids: &BTreeSet<Uuid>,
) -> CollectionsResult<BTreeMap<Uuid, CollectionRow>> {
	let mut map = BTreeMap::new();
	for &id in ids {
		if let Some(row) = lock_collection_for_share(&mut *tx, tenant, node, id).await? {
			map.insert(id, row);
		}
	}
	Ok(map)
}

async fn lock_collection_for_update(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	id: Uuid,
) -> CollectionsResult<Option<CollectionRow>> {
	lock_collection(tx, tenant, node, id, LockMode::Update).await
}

async fn lock_records_for_update(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	ids: &BTreeSet<Uuid>,
) -> CollectionsResult<BTreeMap<Uuid, RecordRow>> {
	if ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	lock_order::late::query_all(
		&mut *tx,
		LockResource::CollectionRecords,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		LockMode::Update,
		Query::select()
			.column("id")
			.from("collection_records")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("node").eq(node.to_owned()))
			.and_where(Expr::col("collection_id").eq(Expr::value(collection_id)))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.order_by("id", Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let mut map = BTreeMap::new();
	for &id in ids {
		let row = RecordRow::objects()
			.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
			.filter(RecordRow::field_node().eq(node.to_owned()))
			.filter(RecordRow::field_collection_id().eq(collection_id))
			.filter(RecordRow::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?
			.pop();
		if let Some(row) = row {
			map.insert(id, row);
		}
	}
	Ok(map)
}

async fn load_rule_rows(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<Vec<CollectionRuleRow>> {
	Ok(CollectionRuleRow::objects()
		.filter(CollectionRuleRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRuleRow::field_node().eq(node.to_owned()))
		.filter(CollectionRuleRow::field_collection_id().eq(collection_id))
		.order_by(&["created_at", "id"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?)
}

async fn load_target_names(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	rule_rows: &[CollectionRuleRow],
) -> CollectionsResult<BTreeMap<Uuid, String>> {
	let target_ids: BTreeSet<Uuid> = rule_rows
		.iter()
		.filter_map(|row| row.target_collection_id)
		.collect();
	if target_ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_node().eq(node.to_owned()))
		.filter(CollectionRow::field_id().is_in(target_ids.into_iter().collect::<Vec<_>>()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	Ok(rows.into_iter().map(|row| (row.id, row.name)).collect())
}

async fn resolve_collection_ref(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<Option<CollectionRow>> {
	let row = match collection_ref {
		CollectionRef::Id(id) => CollectionRow::objects()
			.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
			.filter(CollectionRow::field_node().eq(node.to_owned()))
			.filter(CollectionRow::field_id().eq(*id))
			.filter(CollectionRow::field_deleted_at().is_null())
			.all_with_executor(tx)
			.await
			.map_err(framework)?
			.pop(),
		CollectionRef::Name(name) => {
			let parsed = CollectionName::parse(name)?;
			CollectionRow::objects()
				.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
				.filter(CollectionRow::field_node().eq(node.to_owned()))
				.filter(CollectionRow::field_name().eq(parsed.as_str().to_owned()))
				.filter(CollectionRow::field_deleted_at().is_null())
				.all_with_executor(tx)
				.await
				.map_err(framework)?
				.pop()
		}
	};
	Ok(row)
}

pub(crate) async fn create_collection(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	name: &CollectionName,
	retention_days: Option<i32>,
	created_by: &str,
	now: DateTime<Utc>,
) -> CollectionsResult<CollectionView> {
	if let Some(days) = retention_days
		&& days < 1
	{
		return Err(CollectionsError::invalid(
			"retention_days must be at least 1",
		));
	}
	let row = CollectionRow::build()
		.id(Uuid::now_v7())
		.tenant(tenant.to_owned())
		.node(node.to_owned())
		.name(name.as_str().to_owned())
		.retention_days(retention_days)
		.created_by(created_by.to_owned())
		.created_at(now)
		.deleted_at(None)
		.deleted_by(None)
		.purge_after(None)
		.finish();
	if let Err(err) = CollectionRow::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)
	{
		if is_unique_violation(&err).is_some() {
			return Err(CollectionsError::duplicate_key(
				format!("collection '{name}' already exists on node '{node}'"),
				Some(json!({"node": node, "name": name.as_str()})),
			));
		}
		return Err(err.into());
	}
	collection_view(row)
}

pub(crate) async fn list_collections(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	include_deleted: bool,
) -> CollectionsResult<Vec<CollectionView>> {
	let mut qs = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_node().eq(node.to_owned()));
	if !include_deleted {
		qs = qs.filter(CollectionRow::field_deleted_at().is_null());
	}
	qs.order_by(&["name", "id"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(collection_view)
		.collect()
}

pub(crate) async fn get_collection(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<CollectionView> {
	let row = resolve_collection_ref(tx, tenant, node, collection_ref)
		.await?
		.ok_or_else(|| CollectionsError::not_found("Collection not found"))?;
	collection_view(row)
}

pub(crate) async fn get_collection_by_id(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	id: Uuid,
	include_deleted: bool,
) -> CollectionsResult<CollectionView> {
	let mut qs = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_node().eq(node.to_owned()))
		.filter(CollectionRow::field_id().eq(id));
	if !include_deleted {
		qs = qs.filter(CollectionRow::field_deleted_at().is_null());
	}
	let row = qs
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| CollectionsError::not_found("Collection not found"))?;
	collection_view(row)
}

pub(crate) async fn delete_collection(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	deleted_by: &str,
	now: DateTime<Utc>,
) -> CollectionsResult<CollectionView> {
	let Some(mut row) = lock_collection_for_update(&mut *tx, tenant, node, collection_id).await?
	else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if row.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Collection not found"));
	}
	row.deleted_at = Some(now);
	row.deleted_by = Some(deleted_by.to_owned());
	row.purge_after = Some(now + Duration::days(COLLECTION_RESTORE_DAYS));
	CollectionRow::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	collection_view(row)
}

pub(crate) async fn restore_collection(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<CollectionView> {
	let Some(mut row) = lock_collection_for_update(&mut *tx, tenant, node, collection_id).await?
	else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if row.deleted_at.is_none() {
		return Err(CollectionsError::invalid("collection is not deleted"));
	}
	row.deleted_at = None;
	row.deleted_by = None;
	row.purge_after = None;
	if let Err(err) = CollectionRow::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)
	{
		if is_unique_violation(&err).is_some() {
			return Err(CollectionsError::duplicate_key(
				format!("another live collection named '{}' exists", row.name),
				Some(json!({"node": node, "name": row.name})),
			));
		}
		return Err(err.into());
	}
	collection_view(row)
}

pub(crate) async fn update_collection_retention(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	retention_days: Option<i32>,
) -> CollectionsResult<CollectionView> {
	if let Some(days) = retention_days
		&& days < 1
	{
		return Err(CollectionsError::invalid(
			"retention_days must be at least 1",
		));
	}
	let Some(mut row) = lock_collection_for_update(&mut *tx, tenant, node, collection_id).await?
	else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if row.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Collection not found"));
	}
	row.retention_days = retention_days;
	CollectionRow::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	collection_view(row)
}

pub(crate) async fn list_rules(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<Vec<CollectionRuleView>> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let rows = load_rule_rows(&mut *tx, tenant, node, collection_id).await?;
	let names = load_target_names(&mut *tx, tenant, node, &rows).await?;
	rows.into_iter()
		.map(|row| {
			let kind = rule_kind_of(&row, &names)?;
			Ok(CollectionRuleView {
				id: row.id,
				collection_id: row.collection_id,
				field_path: FieldPath::parse(&row.field_path)?,
				kind,
				created_by: row.created_by,
				created_at: row.created_at,
			})
		})
		.collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn set_rule(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	field_path: &FieldPath,
	spec: &CollectionRuleSpec,
	created_by: &str,
	now: DateTime<Utc>,
) -> CollectionsResult<CollectionRuleView> {
	let target_collection = match spec {
		CollectionRuleSpec::Reference { target_collection } => {
			let target = resolve_collection_ref(&mut *tx, tenant, node, target_collection)
				.await?
				.ok_or_else(|| {
					CollectionsError::broken_reference("target collection not found", None)
				})?;
			Some(target.id)
		}
		_ => None,
	};

	// Lock collection(s) in ascending UUID order.
	let mut lock_ids = BTreeSet::new();
	lock_ids.insert(collection_id);
	if let Some(target_id) = target_collection {
		lock_ids.insert(target_id);
	}
	let mut locked = BTreeMap::new();
	for id in lock_ids {
		let row = if id == collection_id {
			lock_collection_for_update(&mut *tx, tenant, node, id).await?
		} else {
			lock_collection_for_share(&mut *tx, tenant, node, id).await?
		};
		if let Some(row) = row {
			locked.insert(id, row);
		}
	}
	let Some(collection) = locked.get(&collection_id) else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if collection.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Collection not found"));
	}
	let target_name = if let Some(target_id) = target_collection {
		let Some(target) = locked.get(&target_id) else {
			return Err(CollectionsError::broken_reference(
				"target collection not found",
				None,
			));
		};
		if target.deleted_at.is_some() {
			return Err(CollectionsError::broken_reference(
				"target collection is deleted",
				None,
			));
		}
		Some(target.name.clone())
	} else {
		None
	};

	let (kind_str, value_type_str, domain_kind) = match spec {
		CollectionRuleSpec::Unique => ("unique", None, CollectionRuleKind::Unique),
		CollectionRuleSpec::Required => ("required", None, CollectionRuleKind::Required),
		CollectionRuleSpec::Type(vt) => (
			"type",
			Some(vt.as_str().to_owned()),
			CollectionRuleKind::Type(*vt),
		),
		CollectionRuleSpec::Reference { .. } => {
			let target_collection_id = target_collection.expect("resolved above");
			(
				"reference",
				None,
				CollectionRuleKind::Reference {
					target_collection_id,
					target_collection_name: target_name,
				},
			)
		}
	};

	let mut to_index: Vec<(Uuid, String)> = Vec::new();
	if matches!(spec, CollectionRuleSpec::Unique) {
		let live_records = RecordRow::objects()
			.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
			.filter(RecordRow::field_node().eq(node.to_owned()))
			.filter(RecordRow::field_collection_id().eq(collection_id))
			.filter(RecordRow::field_deleted_at().is_null())
			.order_by(&["id"])
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?;
		let mut seen = BTreeMap::<String, Vec<Uuid>>::new();
		for record in live_records {
			if let Some(val) = extract_path(&record.data.0, field_path)
				&& let Some(norm) = checked_unique_key(tenant, node, val)?
			{
				seen.entry(norm).or_default().push(record.id);
			}
		}
		let duplicates: Vec<Value> = seen
			.iter()
			.filter(|(_, ids)| ids.len() > 1)
			.map(|(norm, ids)| json!({"normalized_value": norm, "record_ids": ids}))
			.collect();
		if !duplicates.is_empty() {
			return Err(CollectionsError::duplicate_key(
				format!(
					"existing live records contain duplicate values for field '{}'",
					field_path
				),
				Some(json!({
					"field_path": field_path.as_str(),
					"duplicates": duplicates,
				})),
			));
		}
		for (norm, ids) in seen {
			if let Some(&record_id) = ids.first() {
				to_index.push((record_id, norm));
			}
		}
	}

	let rule_id = Uuid::now_v7();
	let row = CollectionRuleRow::build()
		.id(rule_id)
		.tenant(tenant.to_owned())
		.node(node.to_owned())
		.collection(collection_id)
		.field_path(field_path.as_str().to_owned())
		.kind(kind_str.to_owned())
		.value_type(value_type_str)
		.target_collection_id(target_collection)
		.created_by(created_by.to_owned())
		.created_at(now)
		.finish();
	if let Err(err) = CollectionRuleRow::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.map_err(framework)
	{
		if is_unique_violation(&err).is_some() {
			return Err(CollectionsError::duplicate_key(
				format!("rule '{kind_str}' already exists on field '{}'", field_path),
				Some(json!({"field_path": field_path.as_str(), "kind": kind_str})),
			));
		}
		return Err(err.into());
	}

	for (record_id, normalized_value) in to_index {
		let unique_row = UniqueValueRow::build()
			.id(Uuid::now_v7())
			.tenant(tenant.to_owned())
			.node(node.to_owned())
			.collection(collection_id)
			.rule(rule_id)
			.record_id(record_id)
			.normalized_value(normalized_value)
			.finish();
		UniqueValueRow::objects()
			.insert_with_executor(&mut *tx, &unique_row)
			.await
			.map_err(framework)?;
	}

	Ok(CollectionRuleView {
		id: rule_id,
		collection_id,
		field_path: field_path.clone(),
		kind: domain_kind,
		created_by: created_by.to_owned(),
		created_at: now,
	})
}

pub(crate) async fn remove_rule(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	rule_id: Uuid,
) -> CollectionsResult<()> {
	let Some(collection) =
		lock_collection_for_update(&mut *tx, tenant, node, collection_id).await?
	else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if collection.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Collection not found"));
	}
	let existing = CollectionRuleRow::objects()
		.filter(CollectionRuleRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRuleRow::field_node().eq(node.to_owned()))
		.filter(CollectionRuleRow::field_collection_id().eq(collection_id))
		.filter(CollectionRuleRow::field_id().eq(rule_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop();
	if existing.is_none() {
		return Err(CollectionsError::not_found("Collection rule not found"));
	}
	let (del_uv_sql, del_uv_vals) = Query::delete()
		.from_table(Alias::new("collection_unique_values"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("rule_id").eq(Expr::value(rule_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&del_uv_sql, convert_values(del_uv_vals))
		.await
		.map_err(framework)?;
	let (del_rule_sql, del_rule_vals) = Query::delete()
		.from_table(Alias::new("collection_rules"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("collection_id").eq(Expr::value(collection_id)))
		.and_where(Expr::col("id").eq(Expr::value(rule_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&del_rule_sql, convert_values(del_rule_vals))
		.await
		.map_err(framework)?;
	Ok(())
}

pub(crate) async fn list_rule_violations(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	field_path_filter: Option<&FieldPath>,
) -> CollectionsResult<Vec<RecordRuleViolationView>> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let rule_rows = load_rule_rows(&mut *tx, tenant, node, collection_id).await?;
	let target_names = load_target_names(&mut *tx, tenant, node, &rule_rows).await?;
	let rules: Vec<CollectionRule> = domain_rules(&rule_rows, &target_names)?
		.into_iter()
		.filter(|rule| field_path_filter.is_none_or(|fp| &rule.field_path == fp))
		.collect();
	if rules.is_empty() {
		return Ok(Vec::new());
	}

	let live_records = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_node().eq(node.to_owned()))
		.filter(RecordRow::field_collection_id().eq(collection_id))
		.filter(RecordRow::field_deleted_at().is_null())
		.order_by(&["created_at", "id"])
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?;

	let mut violations = Vec::new();
	// Track reference lookups per target collection.
	let mut ref_ids_by_target = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
	let mut unique_seen = BTreeMap::<Uuid, BTreeMap<String, Vec<Uuid>>>::new();

	for record in &live_records {
		for violation in validate_record(&record.data.0, &rules) {
			violations.push(RecordRuleViolationView {
				record_id: record.id,
				violation,
			});
		}
		for rule in &rules {
			match &rule.kind {
				CollectionRuleKind::Reference {
					target_collection_id,
					..
				} => {
					if let Some(val) = extract_path(&record.data.0, &rule.field_path)
						&& let Some(id_str) = val.as_str()
						&& let Ok(target_id) = Uuid::parse_str(id_str)
					{
						ref_ids_by_target
							.entry(*target_collection_id)
							.or_default()
							.insert(target_id);
					}
				}
				CollectionRuleKind::Unique => {
					if let Some(val) = extract_path(&record.data.0, &rule.field_path)
						&& let Some(norm) = checked_unique_key(tenant, node, val)?
					{
						unique_seen
							.entry(rule.id)
							.or_default()
							.entry(norm)
							.or_default()
							.push(record.id);
					}
				}
				_ => {}
			}
		}
	}

	let live_targets =
		fetch_live_reference_targets(&mut *tx, tenant, node, &ref_ids_by_target).await?;
	for record in &live_records {
		for rule in &rules {
			let CollectionRuleKind::Reference {
				target_collection_id,
				..
			} = &rule.kind
			else {
				continue;
			};
			if let Some(val) = extract_path(&record.data.0, &rule.field_path)
				&& let Some(id_str) = val.as_str()
				&& let Ok(target_id) = Uuid::parse_str(id_str)
			{
				let is_live = live_targets
					.get(target_collection_id)
					.is_some_and(|set| set.contains(&target_id));
				if !is_live {
					violations.push(RecordRuleViolationView {
						record_id: record.id,
						violation: RuleViolation {
							rule_id: rule.id,
							field_path: rule.field_path.as_str().to_owned(),
							rule_kind: rule.kind.as_str().to_owned(),
							message: format!(
								"field '{}' references missing or deleted record {}",
								rule.field_path, target_id
							),
						},
					});
				}
			}
		}
	}

	for rule in &rules {
		if let Some(by_value) = unique_seen.get(&rule.id) {
			for (norm, ids) in by_value {
				if ids.len() > 1 {
					for &record_id in ids {
						violations.push(RecordRuleViolationView {
							record_id,
							violation: RuleViolation {
								rule_id: rule.id,
								field_path: rule.field_path.as_str().to_owned(),
								rule_kind: rule.kind.as_str().to_owned(),
								message: format!(
									"field '{}' duplicates unique value {norm}",
									rule.field_path
								),
							},
						});
					}
				}
			}
		}
	}

	Ok(violations)
}

async fn fetch_live_reference_targets(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	ref_ids_by_target: &BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> CollectionsResult<BTreeMap<Uuid, BTreeSet<Uuid>>> {
	let mut live = BTreeMap::new();
	if ref_ids_by_target.is_empty() {
		return Ok(live);
	}
	let target_col_ids: Vec<Uuid> = ref_ids_by_target.keys().copied().collect();
	let live_cols: BTreeSet<Uuid> = CollectionRow::objects()
		.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
		.filter(CollectionRow::field_node().eq(node.to_owned()))
		.filter(CollectionRow::field_id().is_in(target_col_ids))
		.filter(CollectionRow::field_deleted_at().is_null())
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|row| row.id)
		.collect();
	for (&target_col_id, record_ids) in ref_ids_by_target {
		if !live_cols.contains(&target_col_id) || record_ids.is_empty() {
			continue;
		}
		let found: BTreeSet<Uuid> = RecordRow::objects()
			.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
			.filter(RecordRow::field_node().eq(node.to_owned()))
			.filter(RecordRow::field_collection_id().eq(target_col_id))
			.filter(RecordRow::field_id().is_in(record_ids.iter().copied().collect::<Vec<_>>()))
			.filter(RecordRow::field_deleted_at().is_null())
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?
			.into_iter()
			.map(|row| row.id)
			.collect();
		live.insert(target_col_id, found);
	}
	Ok(live)
}

async fn validate_record_rules_and_refs(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	data: &Value,
	rules: &[CollectionRule],
	locked_collections: &BTreeMap<Uuid, CollectionRow>,
) -> CollectionsResult<()> {
	let violations = validate_record(data, rules);
	if !violations.is_empty() {
		return Err(CollectionsError::rule_violation(
			format!("record violates {} collection rule(s)", violations.len()),
			Some(json!({"violations": violations})),
		));
	}
	for rule in rules {
		let CollectionRuleKind::Reference {
			target_collection_id,
			..
		} = &rule.kind
		else {
			continue;
		};
		let Some(val) = extract_path(data, &rule.field_path) else {
			continue;
		};
		if val.is_null() {
			continue;
		}
		let Some(id_str) = val.as_str() else {
			return Err(CollectionsError::broken_reference(
				format!("field '{}' must be a UUID string", rule.field_path),
				Some(json!({"field_path": rule.field_path.as_str()})),
			));
		};
		let target_record_id = Uuid::parse_str(id_str).map_err(|_| {
			CollectionsError::broken_reference(
				format!("field '{}' must be a valid UUID", rule.field_path),
				Some(json!({"field_path": rule.field_path.as_str(), "value": id_str})),
			)
		})?;
		let target_col_live = locked_collections
			.get(target_collection_id)
			.is_some_and(|col| col.deleted_at.is_none());
		if !target_col_live {
			return Err(CollectionsError::broken_reference(
				format!(
					"field '{}' references deleted or missing collection {}",
					rule.field_path, target_collection_id
				),
				Some(json!({
					"field_path": rule.field_path.as_str(),
					"target_collection_id": target_collection_id,
					"target_record_id": target_record_id,
				})),
			));
		}
		let exists = RecordRow::objects()
			.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
			.filter(RecordRow::field_node().eq(node.to_owned()))
			.filter(RecordRow::field_collection_id().eq(*target_collection_id))
			.filter(RecordRow::field_id().eq(target_record_id))
			.filter(RecordRow::field_deleted_at().is_null())
			.limit(1)
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?
			.pop()
			.is_some();
		if !exists {
			return Err(CollectionsError::broken_reference(
				format!(
					"field '{}' references missing or deleted record {}",
					rule.field_path, target_record_id
				),
				Some(json!({
					"field_path": rule.field_path.as_str(),
					"target_collection_id": target_collection_id,
					"target_record_id": target_record_id,
				})),
			));
		}
	}
	Ok(())
}

async fn clear_unique_values(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	record_id: Uuid,
) -> CollectionsResult<()> {
	let (sql, values) = Query::delete()
		.from_table(Alias::new("collection_unique_values"))
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("node").eq(node.to_owned()))
		.and_where(Expr::col("record_id").eq(Expr::value(record_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

// Leave room for the two UUIDs, tuple metadata and alignment in the
// composite B-tree entry. All three text columns share the byte budget.
fn checked_unique_key(
	tenant: &str,
	node: &str,
	value: &Value,
) -> CollectionsResult<Option<String>> {
	const MAX_KEY_TEXT_BYTES: usize = 2500;
	let key = normalize_unique_key(value);
	if key
		.as_ref()
		.is_some_and(|text| tenant.len() + node.len() + text.len() > MAX_KEY_TEXT_BYTES)
	{
		return Err(CollectionsError::invalid(format!(
			"normalized unique value, tenant and node exceed {MAX_KEY_TEXT_BYTES} bytes"
		)));
	}
	Ok(key)
}

async fn insert_unique_values(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	data: &Value,
	rules: &[CollectionRule],
) -> CollectionsResult<()> {
	for rule in rules {
		if !matches!(rule.kind, CollectionRuleKind::Unique) {
			continue;
		}
		let Some(val) = extract_path(data, &rule.field_path) else {
			continue;
		};
		let Some(norm) = checked_unique_key(tenant, node, val)? else {
			continue;
		};
		let uv = UniqueValueRow::build()
			.id(Uuid::now_v7())
			.tenant(tenant.to_owned())
			.node(node.to_owned())
			.collection(collection_id)
			.rule(rule.id)
			.record_id(record_id)
			.normalized_value(norm.clone())
			.finish();
		if let Err(err) = UniqueValueRow::objects()
			.insert_with_executor(&mut *tx, &uv)
			.await
			.map_err(framework)
		{
			if is_unique_violation(&err).is_some() {
				return Err(CollectionsError::duplicate_key(
					format!("duplicate value for unique field '{}'", rule.field_path),
					Some(json!({
						"rule_id": rule.id,
						"field_path": rule.field_path.as_str(),
						"normalized_value": norm,
					})),
				));
			}
			return Err(err.into());
		}
	}
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_version_row(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	version: i64,
	change_kind: ChangeKind,
	data: &Value,
	payload_bytes: i64,
	changed_fields: &[String],
	meta: &WriteMeta,
) -> CollectionsResult<()> {
	let changed_fields_json = serde_json::to_value(changed_fields).map_err(Error::from)?;
	let evidence_json = serde_json::to_value(&meta.evidence).map_err(Error::from)?;
	let row = RecordVersionRow::build()
		.id(meta
			.keyed
			.as_ref()
			.map_or_else(Uuid::now_v7, KeyedOperation::version_id))
		.tenant(tenant.to_owned())
		.node(node.to_owned())
		.collection(collection_id)
		.record_id(record_id)
		.version(version)
		.change_kind(change_kind.as_str().to_owned())
		.data(Json(data.clone()))
		.payload_bytes(payload_bytes)
		.changed_fields(Json(changed_fields_json))
		.changed_by(meta.provenance.changed_by.clone())
		.changed_at(meta.provenance.changed_at)
		.run_id(meta.provenance.run_id)
		.app_version_id(meta.provenance.app_version_id)
		.script_tool_version(meta.provenance.script_tool_version.clone())
		.cause_event_id(meta.provenance.cause_event_id)
		.evidence(Json(evidence_json))
		.finish();
	RecordVersionRow::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Takes the shared per-Collection subscription fence and locks the Duties
/// that watch the Collection. Every record write calls this first, since
/// `AdvisoryDataChangeSubscription` and `Duties` rank before `Collections`
/// (ADR 0256).
async fn lock_watching_duties(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	cause: Option<&EventCause>,
) -> CollectionsResult<WatchingDuties> {
	let collection = get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	Ok(
		duty_events::lock_watching_duties(tx, tenant, node, collection.name.as_str(), cause)
			.await?,
	)
}

/// Takes the locks that every record write begins with, for a request that locks
/// later resources before the write itself, such as the Placement of its app.
/// The write asks for them again and finds them held. A Collection that is not
/// there has none; the write reports it once the caller is authorized.
pub(crate) async fn lock_before_write(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	cause: Option<&EventCause>,
) -> crate::Result<()> {
	match lock_watching_duties(tx, tenant, node, collection_id, cause).await {
		Ok(_) | Err(CollectionsError::Domain { .. }) => Ok(()),
		Err(CollectionsError::Server(error)) => Err(error),
	}
}

async fn load_collection_and_rules_locked(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<(
	CollectionRow,
	Vec<CollectionRule>,
	BTreeMap<Uuid, CollectionRow>,
)> {
	// Read rules first to discover referenced target collection IDs, then lock
	// all collections in ascending UUID order and re-read rules under lock.
	let initial_rules = load_rule_rows(&mut *tx, tenant, node, collection_id).await?;
	let mut col_ids = BTreeSet::new();
	col_ids.insert(collection_id);
	for rule in &initial_rules {
		if let Some(target_id) = rule.target_collection_id {
			col_ids.insert(target_id);
		}
	}
	let mut locked = lock_collections_for_share(&mut *tx, tenant, node, &col_ids).await?;
	let Some(collection) = locked.get(&collection_id).cloned() else {
		return Err(CollectionsError::not_found("Collection not found"));
	};
	if collection.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Collection not found"));
	}
	let rule_rows = load_rule_rows(&mut *tx, tenant, node, collection_id).await?;
	let missing_targets: BTreeSet<Uuid> = rule_rows
		.iter()
		.filter_map(|row| row.target_collection_id)
		.filter(|id| !locked.contains_key(id))
		.collect();
	if !missing_targets.is_empty() {
		let extra = lock_collections_for_share(&mut *tx, tenant, node, &missing_targets).await?;
		locked.extend(extra);
	}
	let target_names = load_target_names(&mut *tx, tenant, node, &rule_rows).await?;
	let rules = domain_rules(&rule_rows, &target_names)?;
	Ok((collection, rules, locked))
}

fn evidence_bytes(meta: &WriteMeta) -> CollectionsResult<i64> {
	let value = serde_json::to_value(&meta.evidence).map_err(Error::from)?;
	json_bytes(&value)
}

#[allow(clippy::too_many_arguments)]
async fn apply_insert_in_tx(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	id: Option<Uuid>,
	data: &Value,
	meta: &WriteMeta,
	rules: &[CollectionRule],
	locked_collections: &BTreeMap<Uuid, CollectionRow>,
) -> CollectionsResult<(RecordRow, DataChangeNotice)> {
	ensure_object(data)?;
	validate_record_size(data).map_err(CollectionsError::from)?;
	validate_record_rules_and_refs(&mut *tx, tenant, node, data, rules, locked_collections).await?;
	let bytes = json_bytes(data)?;
	let version_bytes = bytes.saturating_add(evidence_bytes(meta)?);
	duty_events::enforce_retained_quota(&mut *tx, tenant, bytes.saturating_add(version_bytes))
		.await
		.map_err(CollectionsError::from)?;
	let record_id = id.unwrap_or_else(|| {
		meta.keyed
			.as_ref()
			.map_or_else(Uuid::now_v7, KeyedOperation::record_id)
	});
	let row = RecordRow::build()
		.id(record_id)
		.tenant(tenant.to_owned())
		.node(node.to_owned())
		.collection(collection_id)
		.version(1)
		.data(Json(data.clone()))
		.payload_bytes(bytes)
		.created_by(meta.provenance.changed_by.clone())
		.created_at(meta.provenance.changed_at)
		.updated_by(meta.provenance.changed_by.clone())
		.updated_at(meta.provenance.changed_at)
		.deleted_at(None)
		.deleted_by(None)
		.purge_after(None)
		.finish();
	if let Err(err) = RecordRow::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.map_err(framework)
	{
		if is_unique_violation(&err).is_some() {
			return Err(CollectionsError::duplicate_key(
				format!("record {record_id} already exists"),
				Some(json!({"record_id": record_id})),
			));
		}
		return Err(err.into());
	}
	insert_unique_values(
		&mut *tx,
		tenant,
		node,
		collection_id,
		record_id,
		data,
		rules,
	)
	.await?;
	let changed_fields = all_top_level_fields(data);
	insert_version_row(
		&mut *tx,
		tenant,
		node,
		collection_id,
		record_id,
		1,
		ChangeKind::Inserted,
		data,
		version_bytes,
		&changed_fields,
		meta,
	)
	.await?;
	let notice = DataChangeNotice {
		collection_id,
		record_id,
		version: 1,
		change_kind: ChangeKind::Inserted,
		changed_fields,
		changed_by: meta.provenance.changed_by.clone(),
		changed_at: meta.provenance.changed_at,
	};
	Ok((row, notice))
}

#[allow(clippy::too_many_arguments)]
async fn apply_update_in_tx(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	row: &mut RecordRow,
	expected_version: i64,
	patch: &Value,
	meta: &WriteMeta,
	rules: &[CollectionRule],
	locked_collections: &BTreeMap<Uuid, CollectionRow>,
) -> CollectionsResult<DataChangeNotice> {
	if row.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Record not found"));
	}
	if row.version != expected_version {
		return Err(CollectionsError::version_conflict(
			row.id,
			expected_version,
			row.version,
		));
	}
	let (patched, changed_fields) = apply_merge_patch(&row.data.0, patch)?;
	validate_record_size(&patched).map_err(CollectionsError::from)?;
	validate_record_rules_and_refs(&mut *tx, tenant, node, &patched, rules, locked_collections)
		.await?;
	let new_bytes = json_bytes(&patched)?;
	let version_bytes = new_bytes.saturating_add(evidence_bytes(meta)?);
	let delta = (new_bytes - row.payload_bytes).saturating_add(version_bytes);
	duty_events::enforce_retained_quota(&mut *tx, tenant, delta)
		.await
		.map_err(CollectionsError::from)?;
	let new_version = row.version.saturating_add(1);
	row.version = new_version;
	row.data = Json(patched.clone());
	row.payload_bytes = new_bytes;
	row.updated_by = meta.provenance.changed_by.clone();
	row.updated_at = meta.provenance.changed_at;
	RecordRow::objects()
		.save_with_executor(&mut *tx, row)
		.await
		.map_err(framework)?;
	clear_unique_values(&mut *tx, tenant, node, row.id).await?;
	insert_unique_values(
		&mut *tx,
		tenant,
		node,
		collection_id,
		row.id,
		&patched,
		rules,
	)
	.await?;
	insert_version_row(
		&mut *tx,
		tenant,
		node,
		collection_id,
		row.id,
		new_version,
		ChangeKind::Updated,
		&patched,
		version_bytes,
		&changed_fields,
		meta,
	)
	.await?;
	Ok(DataChangeNotice {
		collection_id,
		record_id: row.id,
		version: new_version,
		change_kind: ChangeKind::Updated,
		changed_fields,
		changed_by: meta.provenance.changed_by.clone(),
		changed_at: meta.provenance.changed_at,
	})
}

#[allow(clippy::too_many_arguments)]
async fn apply_delete_in_tx(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	row: &mut RecordRow,
	expected_version: i64,
	meta: &WriteMeta,
) -> CollectionsResult<DataChangeNotice> {
	if row.deleted_at.is_some() {
		return Err(CollectionsError::not_found("Record not found"));
	}
	if row.version != expected_version {
		return Err(CollectionsError::version_conflict(
			row.id,
			expected_version,
			row.version,
		));
	}
	let version_bytes = row.payload_bytes.saturating_add(evidence_bytes(meta)?);
	duty_events::enforce_retained_quota(&mut *tx, tenant, version_bytes)
		.await
		.map_err(CollectionsError::from)?;
	let new_version = row.version.saturating_add(1);
	row.version = new_version;
	row.updated_by = meta.provenance.changed_by.clone();
	row.updated_at = meta.provenance.changed_at;
	row.deleted_at = Some(meta.provenance.changed_at);
	row.deleted_by = Some(meta.provenance.changed_by.clone());
	row.purge_after = Some(meta.provenance.changed_at + Duration::days(RECORD_RESTORE_DAYS));
	RecordRow::objects()
		.save_with_executor(&mut *tx, row)
		.await
		.map_err(framework)?;
	clear_unique_values(&mut *tx, tenant, node, row.id).await?;
	let snapshot = row.data.0.clone();
	insert_version_row(
		&mut *tx,
		tenant,
		node,
		collection_id,
		row.id,
		new_version,
		ChangeKind::Deleted,
		&snapshot,
		version_bytes,
		&[],
		meta,
	)
	.await?;
	Ok(DataChangeNotice {
		collection_id,
		record_id: row.id,
		version: new_version,
		change_kind: ChangeKind::Deleted,
		changed_fields: Vec::new(),
		changed_by: meta.provenance.changed_by.clone(),
		changed_at: meta.provenance.changed_at,
	})
}

#[allow(clippy::too_many_arguments)]
async fn apply_restore_in_tx(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	row: &mut RecordRow,
	meta: &WriteMeta,
	rules: &[CollectionRule],
	locked_collections: &BTreeMap<Uuid, CollectionRow>,
) -> CollectionsResult<DataChangeNotice> {
	if row.deleted_at.is_none() {
		return Err(CollectionsError::invalid("record is not deleted"));
	}
	let snapshot = row.data.0.clone();
	validate_record_size(&snapshot).map_err(CollectionsError::from)?;
	validate_record_rules_and_refs(&mut *tx, tenant, node, &snapshot, rules, locked_collections)
		.await?;
	let version_bytes = row.payload_bytes.saturating_add(evidence_bytes(meta)?);
	duty_events::enforce_retained_quota(&mut *tx, tenant, version_bytes)
		.await
		.map_err(CollectionsError::from)?;
	let new_version = row.version.saturating_add(1);
	row.version = new_version;
	row.updated_by = meta.provenance.changed_by.clone();
	row.updated_at = meta.provenance.changed_at;
	row.deleted_at = None;
	row.deleted_by = None;
	row.purge_after = None;
	RecordRow::objects()
		.save_with_executor(&mut *tx, row)
		.await
		.map_err(framework)?;
	insert_unique_values(
		&mut *tx,
		tenant,
		node,
		collection_id,
		row.id,
		&snapshot,
		rules,
	)
	.await?;
	insert_version_row(
		&mut *tx,
		tenant,
		node,
		collection_id,
		row.id,
		new_version,
		ChangeKind::Restored,
		&snapshot,
		version_bytes,
		&[],
		meta,
	)
	.await?;
	Ok(DataChangeNotice {
		collection_id,
		record_id: row.id,
		version: new_version,
		change_kind: ChangeKind::Restored,
		changed_fields: Vec::new(),
		changed_by: meta.provenance.changed_by.clone(),
		changed_at: meta.provenance.changed_at,
	})
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	id: Option<Uuid>,
	data: &Value,
	meta: &WriteMeta,
	cause: Option<&EventCause>,
) -> CollectionsResult<WriteOutcome<RecordView>> {
	let watching = lock_watching_duties(&mut *tx, tenant, node, collection_id, cause).await?;
	if let Some(done) = keyed::earlier(&mut *tx, tenant, node, collection_id, 1, meta).await?
		&& let Some(outcome) = done.into_iter().next()
	{
		return Ok(WriteOutcome {
			value: outcome.record,
			affected_duties: vec![],
		});
	}
	let (collection, rules, locked_collections) =
		load_collection_and_rules_locked(&mut *tx, tenant, node, collection_id).await?;
	let (row, notice) = apply_insert_in_tx(
		&mut *tx,
		tenant,
		node,
		collection_id,
		id,
		data,
		meta,
		&rules,
		&locked_collections,
	)
	.await?;
	let affected_duties = duty_events::enqueue_data_changes(
		&mut *tx,
		tenant,
		node,
		&collection.name,
		&[notice],
		cause,
		&watching,
	)
	.await
	.map_err(CollectionsError::from)?;
	Ok(WriteOutcome {
		value: record_view(row),
		affected_duties,
	})
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn update_record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	patch: &Value,
	meta: &WriteMeta,
	cause: Option<&EventCause>,
) -> CollectionsResult<WriteOutcome<RecordView>> {
	let watching = lock_watching_duties(&mut *tx, tenant, node, collection_id, cause).await?;
	if let Some(done) = keyed::earlier(&mut *tx, tenant, node, collection_id, 1, meta).await?
		&& let Some(outcome) = done.into_iter().next()
	{
		return Ok(WriteOutcome {
			value: outcome.record,
			affected_duties: vec![],
		});
	}
	let (collection, rules, locked_collections) =
		load_collection_and_rules_locked(&mut *tx, tenant, node, collection_id).await?;
	let mut ids = BTreeSet::new();
	ids.insert(record_id);
	let mut locked_records =
		lock_records_for_update(&mut *tx, tenant, node, collection_id, &ids).await?;
	let Some(mut row) = locked_records.remove(&record_id) else {
		return Err(CollectionsError::not_found("Record not found"));
	};
	let notice = apply_update_in_tx(
		&mut *tx,
		tenant,
		node,
		collection_id,
		&mut row,
		expected_version,
		patch,
		meta,
		&rules,
		&locked_collections,
	)
	.await?;
	let affected_duties = duty_events::enqueue_data_changes(
		&mut *tx,
		tenant,
		node,
		&collection.name,
		&[notice],
		cause,
		&watching,
	)
	.await
	.map_err(CollectionsError::from)?;
	Ok(WriteOutcome {
		value: record_view(row),
		affected_duties,
	})
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn delete_record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	meta: &WriteMeta,
	cause: Option<&EventCause>,
) -> CollectionsResult<WriteOutcome<RecordView>> {
	let watching = lock_watching_duties(&mut *tx, tenant, node, collection_id, cause).await?;
	if let Some(done) = keyed::earlier(&mut *tx, tenant, node, collection_id, 1, meta).await?
		&& let Some(outcome) = done.into_iter().next()
	{
		return Ok(WriteOutcome {
			value: outcome.record,
			affected_duties: vec![],
		});
	}
	let (collection, _rules, _locked_collections) =
		load_collection_and_rules_locked(&mut *tx, tenant, node, collection_id).await?;
	let mut ids = BTreeSet::new();
	ids.insert(record_id);
	let mut locked_records =
		lock_records_for_update(&mut *tx, tenant, node, collection_id, &ids).await?;
	let Some(mut row) = locked_records.remove(&record_id) else {
		return Err(CollectionsError::not_found("Record not found"));
	};
	let notice = apply_delete_in_tx(
		&mut *tx,
		tenant,
		node,
		collection_id,
		&mut row,
		expected_version,
		meta,
	)
	.await?;
	let affected_duties = duty_events::enqueue_data_changes(
		&mut *tx,
		tenant,
		node,
		&collection.name,
		&[notice],
		cause,
		&watching,
	)
	.await
	.map_err(CollectionsError::from)?;
	Ok(WriteOutcome {
		value: record_view(row),
		affected_duties,
	})
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn restore_record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	meta: &WriteMeta,
	cause: Option<&EventCause>,
) -> CollectionsResult<WriteOutcome<RecordView>> {
	let watching = lock_watching_duties(&mut *tx, tenant, node, collection_id, cause).await?;
	if let Some(done) = keyed::earlier(&mut *tx, tenant, node, collection_id, 1, meta).await?
		&& let Some(outcome) = done.into_iter().next()
	{
		return Ok(WriteOutcome {
			value: outcome.record,
			affected_duties: vec![],
		});
	}
	let (collection, rules, locked_collections) =
		load_collection_and_rules_locked(&mut *tx, tenant, node, collection_id).await?;
	let mut ids = BTreeSet::new();
	ids.insert(record_id);
	let mut locked_records =
		lock_records_for_update(&mut *tx, tenant, node, collection_id, &ids).await?;
	let Some(mut row) = locked_records.remove(&record_id) else {
		return Err(CollectionsError::not_found("Record not found"));
	};
	let notice = apply_restore_in_tx(
		&mut *tx,
		tenant,
		node,
		collection_id,
		&mut row,
		meta,
		&rules,
		&locked_collections,
	)
	.await?;
	let affected_duties = duty_events::enqueue_data_changes(
		&mut *tx,
		tenant,
		node,
		&collection.name,
		&[notice],
		cause,
		&watching,
	)
	.await
	.map_err(CollectionsError::from)?;
	Ok(WriteOutcome {
		value: record_view(row),
		affected_duties,
	})
}

/// Applies all operations atomically inside the caller's transaction, locking
/// collections in ascending UUID order and existing records in ascending UUID
/// order before applying mutations.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn batch_write(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	operations: &[BatchOp],
	base_meta: &WriteMeta,
	cause: Option<&EventCause>,
) -> CollectionsResult<WriteOutcome<Vec<BatchOpOutcome>>> {
	if operations.is_empty() {
		return Err(CollectionsError::invalid(
			"batch write requires at least one operation",
		));
	}
	let watching = lock_watching_duties(&mut *tx, tenant, node, collection_id, cause).await?;
	if let Some(done) = keyed::earlier(
		&mut *tx,
		tenant,
		node,
		collection_id,
		operations.len(),
		base_meta,
	)
	.await?
	{
		return Ok(WriteOutcome {
			value: done,
			affected_duties: vec![],
		});
	}
	let (collection, rules, locked_collections) =
		load_collection_and_rules_locked(&mut *tx, tenant, node, collection_id).await?;
	let mut record_ids = BTreeSet::new();
	for op in operations {
		match op {
			BatchOp::Update { id, .. }
			| BatchOp::Delete { id, .. }
			| BatchOp::Restore { id, .. } => {
				record_ids.insert(*id);
			}
			BatchOp::Insert { .. } => {}
		}
	}
	let mut locked_records =
		lock_records_for_update(&mut *tx, tenant, node, collection_id, &record_ids).await?;
	let mut outcomes = Vec::with_capacity(operations.len());
	let mut notices = Vec::with_capacity(operations.len());

	for (index, op) in operations.iter().enumerate() {
		let op_evidence = match op {
			BatchOp::Insert { evidence, .. }
			| BatchOp::Update { evidence, .. }
			| BatchOp::Delete { evidence, .. }
			| BatchOp::Restore { evidence, .. } => evidence,
		};
		let mut evidence = base_meta.evidence.clone();
		evidence.extend(op_evidence.iter().cloned());
		let meta = WriteMeta {
			provenance: base_meta.provenance.clone(),
			evidence,
			keyed: base_meta.keyed.as_ref().map(|keyed| keyed.at(index)),
		};
		match op {
			BatchOp::Insert { id, data, .. } => {
				let (row, notice) = apply_insert_in_tx(
					&mut *tx,
					tenant,
					node,
					collection_id,
					*id,
					data,
					&meta,
					&rules,
					&locked_collections,
				)
				.await?;
				let record_id = row.id;
				outcomes.push(BatchOpOutcome {
					change_kind: ChangeKind::Inserted,
					record: record_view(row.clone()),
				});
				locked_records.insert(record_id, row);
				notices.push(notice);
			}
			BatchOp::Update {
				id,
				expected_version,
				patch,
				..
			} => {
				let Some(row) = locked_records.get_mut(id) else {
					return Err(CollectionsError::not_found(format!(
						"Record {id} not found"
					)));
				};
				let notice = apply_update_in_tx(
					&mut *tx,
					tenant,
					node,
					collection_id,
					row,
					*expected_version,
					patch,
					&meta,
					&rules,
					&locked_collections,
				)
				.await?;
				outcomes.push(BatchOpOutcome {
					change_kind: ChangeKind::Updated,
					record: record_view(row.clone()),
				});
				notices.push(notice);
			}
			BatchOp::Delete {
				id,
				expected_version,
				..
			} => {
				let Some(row) = locked_records.get_mut(id) else {
					return Err(CollectionsError::not_found(format!(
						"Record {id} not found"
					)));
				};
				let notice = apply_delete_in_tx(
					&mut *tx,
					tenant,
					node,
					collection_id,
					row,
					*expected_version,
					&meta,
				)
				.await?;
				outcomes.push(BatchOpOutcome {
					change_kind: ChangeKind::Deleted,
					record: record_view(row.clone()),
				});
				notices.push(notice);
			}
			BatchOp::Restore { id, .. } => {
				let Some(row) = locked_records.get_mut(id) else {
					return Err(CollectionsError::not_found(format!(
						"Record {id} not found"
					)));
				};
				let notice = apply_restore_in_tx(
					&mut *tx,
					tenant,
					node,
					collection_id,
					row,
					&meta,
					&rules,
					&locked_collections,
				)
				.await?;
				outcomes.push(BatchOpOutcome {
					change_kind: ChangeKind::Restored,
					record: record_view(row.clone()),
				});
				notices.push(notice);
			}
		}
	}

	let affected_duties = duty_events::enqueue_data_changes(
		&mut *tx,
		tenant,
		node,
		&collection.name,
		&notices,
		cause,
		&watching,
	)
	.await
	.map_err(CollectionsError::from)?;
	Ok(WriteOutcome {
		value: outcomes,
		affected_duties,
	})
}

pub(crate) async fn get_record(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	include_deleted: bool,
) -> CollectionsResult<RecordView> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let mut qs = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_node().eq(node.to_owned()))
		.filter(RecordRow::field_collection_id().eq(collection_id))
		.filter(RecordRow::field_id().eq(record_id));
	if !include_deleted {
		qs = qs.filter(RecordRow::field_deleted_at().is_null());
	}
	let row = qs
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| CollectionsError::not_found("Record not found"))?;
	Ok(record_view(row))
}

pub(crate) async fn list_record_versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	limit: Option<usize>,
	offset: Option<usize>,
) -> CollectionsResult<Vec<RecordVersionView>> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let exists = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_node().eq(node.to_owned()))
		.filter(RecordRow::field_collection_id().eq(collection_id))
		.filter(RecordRow::field_id().eq(record_id))
		.limit(1)
		.all_with_executor(&mut *tx)
		.await
		.map_err(framework)?
		.pop()
		.is_some();
	if !exists {
		return Err(CollectionsError::not_found("Record not found"));
	}
	let rows = RecordVersionRow::objects()
		.filter(RecordVersionRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordVersionRow::field_node().eq(node.to_owned()))
		.filter(RecordVersionRow::field_collection_id().eq(collection_id))
		.filter(RecordVersionRow::field_record_id().eq(record_id))
		.order_by(&["-version"])
		.offset(offset.unwrap_or(0))
		.limit(limit.unwrap_or(DEFAULT_PAGE_LIMIT))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.into_iter().map(version_view).collect()
}

pub(crate) async fn get_record_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	version: i64,
) -> CollectionsResult<Option<RecordVersionView>> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let row = RecordVersionRow::objects()
		.filter(RecordVersionRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordVersionRow::field_node().eq(node.to_owned()))
		.filter(RecordVersionRow::field_collection_id().eq(collection_id))
		.filter(RecordVersionRow::field_record_id().eq(record_id))
		.filter(RecordVersionRow::field_version().eq(version))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop();
	row.map(version_view).transpose()
}

pub(crate) async fn query_records(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	params: &RecordQueryParams,
) -> CollectionsResult<RecordPage> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
	let offset = params.offset.unwrap_or(0);
	let (rows, total) = query_builder::execute_record_query(
		&mut *tx,
		tenant,
		node,
		collection_id,
		params.filter.as_ref(),
		&params.sort,
		limit,
		offset,
		params.include_deleted,
	)
	.await
	.map_err(CollectionsError::from)?;

	let mut references = BTreeMap::new();
	if !params.include_references.is_empty() && !rows.is_empty() {
		let rule_rows = load_rule_rows(&mut *tx, tenant, node, collection_id).await?;
		let target_names = load_target_names(&mut *tx, tenant, node, &rule_rows).await?;
		let rules = domain_rules(&rule_rows, &target_names)?;
		let mut requested_rules = Vec::with_capacity(params.include_references.len());
		for raw_path in &params.include_references {
			let fp = FieldPath::parse(raw_path)?;
			let Some(rule) = rules.iter().find(|r| {
				r.field_path == fp && matches!(r.kind, CollectionRuleKind::Reference { .. })
			}) else {
				return Err(CollectionsError::invalid(format!(
					"field '{raw_path}' has no reference rule on this collection"
				)));
			};
			let CollectionRuleKind::Reference {
				target_collection_id,
				..
			} = rule.kind
			else {
				unreachable!()
			};
			requested_rules.push((fp, target_collection_id));
		}

		// Collect all referenced target record IDs per target collection.
		let mut ids_by_target = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
		for row in &rows {
			for (fp, target_col_id) in &requested_rules {
				if let Some(val) = extract_path(&row.data.0, fp)
					&& let Some(id_str) = val.as_str()
					&& let Ok(target_id) = Uuid::parse_str(id_str)
				{
					ids_by_target
						.entry(*target_col_id)
						.or_default()
						.insert(target_id);
				}
			}
		}

		// Fetch live target collections and their referenced records (one level).
		let target_col_ids: Vec<Uuid> = ids_by_target.keys().copied().collect();
		let live_target_cols: BTreeSet<Uuid> = if target_col_ids.is_empty() {
			BTreeSet::new()
		} else {
			CollectionRow::objects()
				.filter(CollectionRow::field_tenant().eq(tenant.to_owned()))
				.filter(CollectionRow::field_node().eq(node.to_owned()))
				.filter(CollectionRow::field_id().is_in(target_col_ids))
				.filter(CollectionRow::field_deleted_at().is_null())
				.all_with_executor(&mut *tx)
				.await
				.map_err(framework)?
				.into_iter()
				.map(|col| col.id)
				.collect()
		};
		let mut resolved_targets = BTreeMap::<(Uuid, Uuid), RecordRow>::new();
		for (target_col_id, record_ids) in ids_by_target {
			if !live_target_cols.contains(&target_col_id) || record_ids.is_empty() {
				continue;
			}
			let fetched = RecordRow::objects()
				.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
				.filter(RecordRow::field_node().eq(node.to_owned()))
				.filter(RecordRow::field_collection_id().eq(target_col_id))
				.filter(RecordRow::field_id().is_in(record_ids.into_iter().collect::<Vec<_>>()))
				.all_with_executor(&mut *tx)
				.await
				.map_err(framework)?;
			for target_row in fetched {
				resolved_targets.insert((target_col_id, target_row.id), target_row);
			}
		}

		for row in &rows {
			let mut entry = BTreeMap::new();
			for (fp, target_col_id) in &requested_rules {
				let Some(val) = extract_path(&row.data.0, fp) else {
					continue;
				};
				let Some(id_str) = val.as_str() else {
					continue;
				};
				let Ok(target_id) = Uuid::parse_str(id_str) else {
					continue;
				};
				let resolved = match resolved_targets.get(&(*target_col_id, target_id)) {
					Some(target_row) if target_row.deleted_at.is_none() => ResolvedReferenceView {
						deleted: false,
						record: Some(record_view(target_row.clone())),
					},
					_ => ResolvedReferenceView {
						deleted: true,
						record: None,
					},
				};
				entry.insert(fp.as_str().to_owned(), resolved);
			}
			if !entry.is_empty() {
				references.insert(row.id, entry);
			}
		}
	}

	let records = rows.into_iter().map(record_view).collect();
	let page = RecordPage {
		records,
		total,
		limit,
		offset,
		references,
	};
	let encoded_bytes = serde_json::to_vec(&page).map_err(Error::from)?.len();
	if encoded_bytes > MAX_VALUE_BYTES {
		return Err(CollectionsError::invalid(format!(
			"query response exceeds maximum size of {MAX_VALUE_BYTES} bytes"
		)));
	}
	Ok(page)
}

pub(crate) async fn aggregate_records(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	params: &AggregateParams,
) -> CollectionsResult<Vec<AggregateRowResult>> {
	get_collection_by_id(&mut *tx, tenant, node, collection_id, false).await?;
	query_builder::execute_aggregate_query(
		tx,
		tenant,
		node,
		collection_id,
		params.filter.as_ref(),
		&params.group_by,
		&params.aggregates,
		params.include_deleted,
	)
	.await
	.map_err(CollectionsError::from)
}

#[cfg(test)]
mod unique_key_size_tests {
	use super::*;

	#[test]
	fn unique_index_counts_encoded_bytes_and_scope() {
		let value = json!("界".repeat(831) + "a");
		assert!(checked_unique_key("a", "b", &value).is_ok());
		assert!(checked_unique_key("aa", "bb", &value).is_err());
		assert!(matches!(
			checked_unique_key("a", "b", &Value::Null),
			Ok(None)
		));
	}
}
