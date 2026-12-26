//! Versioned collections of structured JSON records, validation rules, merge
//! patches, and typed query expressions (#1655).

pub mod patch;
pub mod query;
pub mod refusal;
pub mod rules;
pub mod types;

pub use patch::apply_merge_patch;
pub use query::{
	AggregateOp, AggregateSpec, FieldCondition, FilterExpr, GroupBySpec, LookupOp, SortDirection,
	SortSpec, matches_filter,
};
pub use rules::{
	extract_path, is_empty_value, normalize_unique_key, validate_record, validate_record_size,
};
pub use types::{
	ChangeKind, Collection, CollectionName, CollectionRule, CollectionRuleKind, EvidenceRef,
	FieldPath, FieldValueType, Record, RecordVersion, ResolvedReference, RuleViolation,
	WriteProvenance,
};

/// Maximum serialized byte size of a single record JSON document (16 MiB).
pub const MAX_VALUE_BYTES: usize = 16 * 1024 * 1024;
/// Grace period for restoring a deleted collection, in days.
pub const COLLECTION_RESTORE_DAYS: i64 = 30;
/// Grace period for restoring a deleted record, in days.
pub const RECORD_RESTORE_DAYS: i64 = 90;
/// Default page limit when querying records.
pub const DEFAULT_PAGE_LIMIT: usize = 100;

#[cfg(test)]
mod tests;
