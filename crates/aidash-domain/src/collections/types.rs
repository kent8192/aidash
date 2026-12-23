//! Core identifiers, entities, rules, provenance, and evidence types for
//! versioned collections (#1655).
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, str::FromStr};
use uuid::Uuid;

/// Validated collection name: 1..=128 ASCII characters, starting with `[a-z]`
/// and containing only `[a-z0-9_-]`.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct CollectionName(String);

impl CollectionName {
	pub const MAX_LEN: usize = 128;

	pub fn parse(value: &str) -> Result<Self> {
		let bytes = value.as_bytes();
		if bytes.is_empty() || bytes.len() > Self::MAX_LEN {
			return Err(Error::Invalid(format!(
				"collection name must be 1 to {} ASCII characters",
				Self::MAX_LEN
			)));
		}
		if !bytes[0].is_ascii_lowercase() {
			return Err(Error::Invalid(
				"collection name must start with an ASCII lowercase letter".into(),
			));
		}
		if !bytes
			.iter()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
		{
			return Err(Error::Invalid(
				"collection name may contain only lowercase letters, digits, '_' and '-'".into(),
			));
		}
		Ok(Self(value.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn into_string(self) -> String {
		self.0
	}
}

impl fmt::Display for CollectionName {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl FromStr for CollectionName {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self> {
		Self::parse(value)
	}
}

impl TryFrom<String> for CollectionName {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(&value)
	}
}

impl From<CollectionName> for String {
	fn from(value: CollectionName) -> Self {
		value.0
	}
}

impl AsRef<str> for CollectionName {
	fn as_ref(&self) -> &str {
		&self.0
	}
}

/// Dot-separated path into a JSON object record (non-empty segments, no
/// control characters or NUL, maximum depth 32).
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct FieldPath {
	raw: String,
	segments: Vec<String>,
}

impl FieldPath {
	pub const MAX_DEPTH: usize = 32;

	pub fn parse(value: &str) -> Result<Self> {
		if value.is_empty() {
			return Err(Error::Invalid("field path must not be empty".into()));
		}
		if value.chars().any(char::is_control) {
			return Err(Error::Invalid(
				"field path must not contain control characters".into(),
			));
		}
		let segments: Vec<String> = value.split('.').map(str::to_owned).collect();
		if segments.len() > Self::MAX_DEPTH {
			return Err(Error::Invalid(format!(
				"field path depth must be at most {}",
				Self::MAX_DEPTH
			)));
		}
		if segments.iter().any(String::is_empty) {
			return Err(Error::Invalid(
				"field path segments must not be empty".into(),
			));
		}
		Ok(Self {
			raw: value.to_owned(),
			segments,
		})
	}

	pub fn segments(&self) -> &[String] {
		&self.segments
	}

	pub fn as_str(&self) -> &str {
		&self.raw
	}

	pub fn into_string(self) -> String {
		self.raw
	}
}

impl fmt::Display for FieldPath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.raw)
	}
}

impl FromStr for FieldPath {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self> {
		Self::parse(value)
	}
}

impl TryFrom<String> for FieldPath {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(&value)
	}
}

impl From<FieldPath> for String {
	fn from(value: FieldPath) -> Self {
		value.raw
	}
}

impl AsRef<str> for FieldPath {
	fn as_ref(&self) -> &str {
		&self.raw
	}
}

/// Scalar type used for rule checks and typed JSONB queries (#1655 decision 23).
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FieldValueType {
	Text,
	Number,
	Integer,
	Boolean,
	Datetime,
}

impl FieldValueType {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Text => "text",
			Self::Number => "number",
			Self::Integer => "integer",
			Self::Boolean => "boolean",
			Self::Datetime => "datetime",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		Ok(match value {
			"text" => Self::Text,
			"number" => Self::Number,
			"integer" => Self::Integer,
			"boolean" => Self::Boolean,
			"datetime" => Self::Datetime,
			other => return Err(Error::Invalid(format!("unknown field value type {other}"))),
		})
	}
}

impl fmt::Display for FieldValueType {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Integrity rule kind attached to a collection field path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CollectionRuleKind {
	Unique,
	Required,
	Type(FieldValueType),
	Reference {
		target_collection_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		target_collection_name: Option<String>,
	},
}

impl CollectionRuleKind {
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::Unique => "unique",
			Self::Required => "required",
			Self::Type(_) => "type",
			Self::Reference { .. } => "reference",
		}
	}
}

/// A versioned collection belonging to a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Collection {
	pub id: Uuid,
	pub node: String,
	pub name: CollectionName,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retention_days: Option<i32>,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deleted_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deleted_by: Option<String>,
}

/// A rule attached to a field path of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CollectionRule {
	pub id: Uuid,
	pub collection_id: Uuid,
	pub field_path: FieldPath,
	pub kind: CollectionRuleKind,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
}

/// Mutation kind stored on each record version entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
	Inserted,
	Updated,
	Deleted,
	Restored,
}

impl ChangeKind {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Inserted => "inserted",
			Self::Updated => "updated",
			Self::Deleted => "deleted",
			Self::Restored => "restored",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		Ok(match value {
			"inserted" => Self::Inserted,
			"updated" => Self::Updated,
			"deleted" => Self::Deleted,
			"restored" => Self::Restored,
			other => return Err(Error::Invalid(format!("unknown change kind {other}"))),
		})
	}
}

impl fmt::Display for ChangeKind {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Provenance recorded alongside every version of a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WriteProvenance {
	pub changed_by: String,
	pub changed_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub app_version_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub script_tool_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cause_event_id: Option<Uuid>,
}

/// Reference to supporting evidence attached to a record write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceRef {
	DriveVersion { drive_version_id: Uuid },
	Event { event_id: Uuid },
	Url { url: String },
}

/// Current state of a collection record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Record {
	pub id: Uuid,
	pub collection_id: Uuid,
	pub version: i64,
	pub data: Value,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
	pub updated_by: String,
	pub updated_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deleted_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deleted_by: Option<String>,
}

/// Immutable historical snapshot of one record mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordVersion {
	pub id: Uuid,
	pub record_id: Uuid,
	pub collection_id: Uuid,
	pub version: i64,
	pub change_kind: ChangeKind,
	pub data: Value,
	#[serde(default)]
	pub changed_fields: Vec<String>,
	pub provenance: WriteProvenance,
	#[serde(default)]
	pub evidence: Vec<EvidenceRef>,
}

/// A single rule violation found when validating a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuleViolation {
	pub rule_id: Uuid,
	pub field_path: String,
	pub rule_kind: String,
	pub message: String,
}

/// Resolution result for a `reference` rule field when queried with `include_references`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedReference {
	pub deleted: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub record: Option<Record>,
}
