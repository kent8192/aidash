//! Tool input contracts for Versioned Collections (#1655).
use aidash_domain::collections::{
	AggregateSpec, EvidenceRef, FieldValueType, FilterExpr, GroupBySpec, SortSpec,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Input for the `collection_create` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollectionCreateInput {
	/// Target Node name in this Tenant.
	pub node: String,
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
	/// Target Node name in this Tenant.
	pub node: String,
	/// Collection name on `node`.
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
	/// Target collection name on the same Node when `rule_kind` is `reference`.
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
	/// Target Node name in this Tenant.
	pub node: String,
	/// Collection name on `node`.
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
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
}

/// Input for the `record_write` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordWriteInput {
	Insert {
		node: String,
		collection: String,
		#[serde(default)]
		id: Option<Uuid>,
		data: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Update {
		node: String,
		collection: String,
		id: Uuid,
		expected_version: i64,
		patch: Value,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Delete {
		node: String,
		collection: String,
		id: Uuid,
		expected_version: i64,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Restore {
		node: String,
		collection: String,
		id: Uuid,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
	Batch {
		node: String,
		collection: String,
		operations: Vec<RecordWriteOp>,
		#[serde(default)]
		evidence: Vec<EvidenceRef>,
	},
}
