//! Versioned Workspace Collections and conditional writes.
use crate::{Error, OutsideTx, Result};
use aidash_domain::collections::{
	self, AggregateSpec, ChangeKind, CollectionName, CollectionRule, CollectionRuleKind,
	EvidenceRef, FieldValueType, FilterExpr, GroupBySpec, Record, SortSpec,
};
use aidash_domain::{
	RunId, WorkspaceId, identity::Principal, registry::rules::digest, task::Actor,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Input for the `collection_create` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollectionCreateInput {
	/// Collection name (1..=128 ASCII lowercase letters, digits, `_`, or `-`, starting with `[a-z]`).
	pub name: String,
	/// Optional retention period in days for version history.
	#[serde(default)]
	pub retention_days: Option<i32>,
}

/// Action performed by `collection_rule_set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleSetAction {
	Add,
	Remove,
	ListViolations,
}

/// Rule kind accepted by `collection_rule_set` when `action` is `add`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleKindInput {
	Unique,
	Required,
	Type,
	Reference,
}

/// Input for the `collection_rule_set` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollectionRuleSetInput {
	/// Collection name.
	pub collection: String,
	/// Rule operation to perform.
	pub action: RuleSetAction,
	/// Dot-separated field path for `add` (or optional filter for `list_violations`).
	#[serde(default)]
	pub field_path: Option<String>,
	/// Rule kind when `action` is `add`.
	#[serde(default)]
	pub rule_kind: Option<RuleKindInput>,
	/// Scalar type when `rule_kind` is `type`.
	#[serde(default)]
	pub value_type: Option<FieldValueType>,
	/// Target collection name on the same Workspace when `rule_kind` is `reference`.
	#[serde(default)]
	pub target_collection: Option<String>,
	/// Rule identifier when `action` is `remove`.
	#[serde(default)]
	pub rule_id: Option<Uuid>,
}

/// Input for the `record_query` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordQueryInput {
	/// Collection name.
	pub collection: String,
	#[serde(default)]
	pub filter: Option<FilterExpr>,
	#[serde(default)]
	pub sort: Option<Vec<SortSpec>>,
	#[serde(default)]
	pub limit: Option<usize>,
	#[serde(default)]
	pub offset: Option<usize>,
	#[serde(default)]
	pub include_deleted: Option<bool>,
	#[serde(default)]
	pub include_references: Option<Vec<String>>,
	#[serde(default)]
	pub group_by: Option<Vec<GroupBySpec>>,
	#[serde(default)]
	pub aggregates: Option<Vec<AggregateSpec>>,
	#[serde(default)]
	pub record_id: Option<Uuid>,
	#[serde(default)]
	pub versions_of: Option<Uuid>,
}

/// Single non-batch record mutation carried inside [`RecordWriteInput::Batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordWriteOp {
	Insert {
		#[serde(default)]
		id: Option<Uuid>,
		data: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Update {
		id: Uuid,
		expected_version: i64,
		patch: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Delete {
		id: Uuid,
		expected_version: i64,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Restore {
		id: Uuid,
		expected_version: i64,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
}

/// Input for the `record_write` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordWriteInput {
	Insert {
		collection: String,
		#[serde(default)]
		id: Option<Uuid>,
		data: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Update {
		collection: String,
		id: Uuid,
		expected_version: i64,
		patch: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Delete {
		collection: String,
		id: Uuid,
		expected_version: i64,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Restore {
		collection: String,
		id: Uuid,
		expected_version: i64,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Batch {
		collection: String,
		operations: Vec<RecordWriteOp>,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCollection {
	pub workspace_id: WorkspaceId,
	pub id: Uuid,
	pub slug: CollectionName,
	pub label: String,
	pub retention_days: Option<i32>,
}

impl CollectionCreateInput {
	pub fn prepare(&self, workspace_id: WorkspaceId) -> Result<WorkspaceCollection> {
		if self.retention_days.is_some_and(|days| days < 1) {
			return Err(Error::Invalid("retention_days must be positive".into()));
		}
		Ok(WorkspaceCollection {
			workspace_id,
			id: Uuid::now_v7(),
			slug: CollectionName::parse(&self.name)?,
			label: self.name.clone(),
			retention_days: self.retention_days,
		})
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordChange {
	pub workspace_id: WorkspaceId,
	pub record: Record,
	pub change_kind: ChangeKind,
	pub changed_fields: Vec<String>,
	pub evidence: Vec<EvidenceRef>,
	pub run_id: Option<RunId>,
	pub script_call_id: Option<Uuid>,
	pub request_key: String,
	pub request_sha256: String,
}

/// The adapter loads only the rows addressed by this request and their unique
/// values and reference targets. All five tables are scoped to one Workspace.
#[derive(Default)]
pub struct WriteView {
	pub rules: Vec<CollectionRule>,
	pub current: BTreeMap<Uuid, Record>,
	pub prior: BTreeMap<String, RecordChange>,
	/// (rule ID, canonical value) to live holder
	pub unique: BTreeMap<(Uuid, String), Uuid>,
	/// (target collection, record) pairs from live records
	pub live: BTreeSet<(Uuid, Uuid)>,
}

/// Implement write in a short transaction. Lock the named live Collection,
/// re-read the actor and rows, run [WriteView::apply], and persist all new
/// versions, current records and unique key changes together on success.
#[async_trait]
pub trait CollectionRepository: Send + Sync {
	async fn create(
		&self,
		outside: &mut OutsideTx,
		by: Principal,
		collection: &WorkspaceCollection,
	) -> Result<()>;
	async fn list(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		by: Principal,
	) -> Result<Vec<WorkspaceCollection>>;
	async fn rules(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		by: Principal,
		request: &CollectionRuleSetInput,
	) -> Result<Vec<collections::RuleViolation>>;
	async fn query(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		by: Principal,
		request: &RecordQueryInput,
	) -> Result<Value>;
	async fn write(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		by: Principal,
		key: &str,
		request: &RecordWriteInput,
	) -> Result<Vec<RecordChange>>;
}

impl RecordWriteInput {
	fn parts(self) -> (String, Vec<RecordWriteOp>, Vec<EvidenceRef>) {
		let (collection, op) = match self {
			Self::Batch {
				collection,
				operations,
				evidence,
			} => return (collection, operations, evidence),
			Self::Insert {
				collection,
				id,
				data,
				evidence,
			} => (collection, RecordWriteOp::Insert { id, data, evidence }),
			Self::Update {
				collection,
				id,
				expected_version,
				patch,
				evidence,
			} => (
				collection,
				RecordWriteOp::Update {
					id,
					expected_version,
					patch,
					evidence,
				},
			),
			Self::Delete {
				collection,
				id,
				expected_version,
				evidence,
			} => (
				collection,
				RecordWriteOp::Delete {
					id,
					expected_version,
					evidence,
				},
			),
			Self::Restore {
				collection,
				id,
				expected_version,
				evidence,
			} => (
				collection,
				RecordWriteOp::Restore {
					id,
					expected_version,
					evidence,
				},
			),
		};
		(collection, vec![op], vec![])
	}
}

/// This write view is consumed, so an error cannot expose a partially
/// applied batch. Replay returns the original versions, even after an edit.
impl WriteView {
	pub fn apply(
		mut self,
		collection: &WorkspaceCollection,
		by: Actor<'_>,
		script_call_id: Option<Uuid>,
		request_key: &str,
		request: RecordWriteInput,
		now: DateTime<Utc>,
	) -> Result<Vec<RecordChange>> {
		by.within(collection.workspace_id, now)?;
		let (changed_by, run_id) = match by {
			Actor::Person(access) => (access.identity_id().to_string(), None),
			Actor::Run(run, authority) => {
				run.admits_work_on(collection.workspace_id, run.task_id, authority, now)
					.map_err(aidash_domain::Error::from)?;
				(run.agent_id.clone(), Some(run.id))
			}
		};
		let request_sha256 = digest(
			&json!({"collection":collection.id,"request":request,"by":changed_by,"run":run_id,"script":script_call_id}),
		);
		let (name, operations, evidence) = request.parts();
		if name != collection.slug.as_str()
			|| operations.is_empty()
			|| request_key.trim().is_empty()
		{
			return Err(Error::Invalid(
				"invalid collection, batch or request key".into(),
			));
		}
		if self.rules.iter().any(|r| r.collection_id != collection.id)
			|| self
				.current
				.values()
				.any(|r| r.collection_id != collection.id)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mut changes = Vec::with_capacity(operations.len());
		let mut replayed = 0;
		for (index, op) in operations.into_iter().enumerate() {
			let key = Self::version_key(request_key, index);
			if let Some(prior) = self.prior.get(&key) {
				if prior.workspace_id != collection.workspace_id
					|| prior.record.collection_id != collection.id
					|| prior.request_sha256 != request_sha256
				{
					return Err(Error::Conflict(
						"collection request key already used".into(),
					));
				}
				replayed += 1;
				changes.push(prior.clone());
				continue;
			}
			let (record, change_kind, changed_fields, mut refs) =
				op.apply(&self.current, collection.id, &changed_by, now)?;
			self.index(&record)?;
			refs.extend(evidence.iter().cloned());
			self.current.insert(record.id, record.clone());
			changes.push(RecordChange {
				workspace_id: collection.workspace_id,
				record,
				change_kind,
				changed_fields,
				evidence: refs,
				run_id,
				script_call_id,
				request_key: key,
				request_sha256: request_sha256.clone(),
			});
		}
		if replayed > 0 && replayed != changes.len() {
			return Err(Error::Conflict(
				"incomplete collection request history".into(),
			));
		}
		Ok(changes)
	}

	/// Distinct database keys for a user-supplied request and each of its rows.
	pub fn version_key(request_key: &str, index: usize) -> String {
		format!("{index}:{request_key}")
	}

	fn index(&mut self, record: &Record) -> Result<()> {
		self.unique.retain(|_, id| *id != record.id);
		let target = (record.collection_id, record.id);
		if record.deleted_at.is_some() {
			self.live.remove(&target);
			return Ok(());
		}
		if !record.data.is_object() {
			return Err(Error::Invalid("expected a record object".into()));
		}
		collections::validate_record_size(&record.data)?;
		if let Some(violation) = collections::validate_record(&record.data, &self.rules).first() {
			return Err(Error::Invalid(violation.message.clone()));
		}
		self.live.insert(target);
		for rule in &self.rules {
			let Some(value) =
				collections::extract_path(&record.data, &rule.field_path).filter(|v| !v.is_null())
			else {
				continue;
			};
			match rule.kind {
				CollectionRuleKind::Unique => {
					let key = collections::normalize_unique_key(value)
						.ok_or_else(|| Error::Invalid(rule.field_path.to_string()))?;
					if self.unique.insert((rule.id, key), record.id).is_some() {
						return Err(Error::Conflict(format!("duplicate {}", rule.field_path)));
					}
				}
				CollectionRuleKind::Reference {
					target_collection_id,
					..
				} => {
					let id = serde_json::from_value::<Uuid>(value.clone())?;
					if !self.live.contains(&(target_collection_id, id)) {
						return Err(Error::Invalid(format!(
							"missing reference at {}",
							rule.field_path
						)));
					}
				}
				_ => {}
			}
		}
		Ok(())
	}
}

type Mutation = (Record, ChangeKind, Vec<String>, Vec<EvidenceRef>);
impl RecordWriteOp {
	fn apply(
		self,
		current: &BTreeMap<Uuid, Record>,
		collection_id: Uuid,
		by: &str,
		now: DateTime<Utc>,
	) -> Result<Mutation> {
		let existing = |id, expected_version, deleted| -> Result<Record> {
			let mut r = current
				.get(&id)
				.cloned()
				.ok_or_else(|| Error::NotFound("record".into()))?;
			if r.version != expected_version || r.deleted_at.is_some() != deleted {
				return Err(Error::Conflict(format!("record version is {}", r.version)));
			}
			r.version = r
				.version
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("record version overflow".into()))?;
			r.updated_at = now;
			r.updated_by = by.into();
			Ok(r)
		};
		match self {
			Self::Insert { id, data, evidence } => {
				let id = id.unwrap_or_else(Uuid::now_v7);
				if current.contains_key(&id) {
					return Err(Error::Conflict("record exists".into()));
				}
				let changed = data
					.as_object()
					.ok_or_else(|| Error::Invalid("expected a record object".into()))?
					.keys()
					.cloned()
					.collect();
				let record = Record {
					id,
					collection_id,
					version: 1,
					data,
					created_at: now,
					updated_at: now,
					created_by: by.into(),
					updated_by: by.into(),
					deleted_at: None,
					deleted_by: None,
				};
				Ok((record, ChangeKind::Inserted, changed, evidence))
			}
			Self::Update {
				id,
				expected_version,
				patch,
				evidence,
			} => {
				let mut r = existing(id, expected_version, false)?;
				let (merged, changed) = collections::apply_merge_patch(&r.data, &patch)?;
				r.data = merged;
				Ok((r, ChangeKind::Updated, changed, evidence))
			}
			Self::Delete {
				id,
				expected_version,
				evidence,
			} => {
				let mut r = existing(id, expected_version, false)?;
				r.deleted_at = Some(now);
				r.deleted_by = Some(by.into());
				Ok((r, ChangeKind::Deleted, vec![], evidence))
			}
			Self::Restore {
				id,
				expected_version,
				evidence,
			} => {
				let mut r = existing(id, expected_version, true)?;
				if r.deleted_at.is_none_or(|at| {
					now.signed_duration_since(at)
						>= Duration::days(collections::RECORD_RESTORE_DAYS)
				}) {
					return Err(Error::Conflict("record restore window expired".into()));
				}
				r.deleted_at = None;
				r.deleted_by = None;
				Ok((r, ChangeKind::Restored, vec![], evidence))
			}
		}
	}
}

#[cfg(test)]
mod tests;
