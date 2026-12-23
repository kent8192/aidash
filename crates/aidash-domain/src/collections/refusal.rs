//! Why a call on the versioned collections did not succeed (#2199). Every collection write is
//! one transaction, so a refused call has written nothing.
#![deny(clippy::wildcard_enum_match_arm)]

use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall, Statement};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Arguments that do not fit each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionArguments {
	AddWithoutFieldPath,
	AddWithoutRuleKind,
	UniqueWithExtras,
	RequiredWithExtras,
	TypeWithTarget,
	TypeWithoutValueType,
	ReferenceWithValueType,
	ReferenceWithoutTarget,
	RemoveWithoutRuleId,
	VersionsOfCombined,
	RecordIdCombined,
	AggregateCombined,
}

impl CollectionArguments {
	fn statement(self) -> Statement {
		match self {
			Self::AddWithoutFieldPath => {
				statement!("collection_rule_set with action add needs field_path.")
			}
			Self::AddWithoutRuleKind => {
				statement!("collection_rule_set with action add needs rule_kind.")
			}
			Self::UniqueWithExtras => {
				statement!("A unique rule takes no value_type and no target_collection.")
			}
			Self::RequiredWithExtras => {
				statement!("A required rule takes no value_type and no target_collection.")
			}
			Self::TypeWithTarget => statement!("A type rule takes no target_collection."),
			Self::TypeWithoutValueType => statement!("A type rule needs value_type."),
			Self::ReferenceWithValueType => statement!("A reference rule takes no value_type."),
			Self::ReferenceWithoutTarget => {
				statement!("A reference rule needs target_collection.")
			}
			Self::RemoveWithoutRuleId => {
				statement!("collection_rule_set with action remove needs rule_id.")
			}
			Self::VersionsOfCombined => statement!(
				"versions_of cannot be combined with record_id, filter, sort, group_by, aggregates or include_references."
			),
			Self::RecordIdCombined => statement!(
				"record_id cannot be combined with filter, sort, group_by, aggregates or include_references."
			),
			Self::AggregateCombined => {
				statement!("An aggregate query cannot be combined with sort or include_references.")
			}
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionRefusal {
	/// A collection, record or rule that is missing or hidden.
	NotFound,
	VersionConflict {
		record: Uuid,
		expected: i64,
		actual: i64,
	},
	DuplicateKey {
		message: String,
		details: Option<String>,
	},
	BrokenReference {
		message: String,
		details: Option<String>,
	},
	RuleViolation {
		message: String,
		details: Option<String>,
	},
	QuotaExceeded {
		message: String,
	},
	Invalid {
		message: String,
		details: Option<String>,
	},
	Conflict {
		message: String,
	},
	/// The Run arrived through Federation.
	RemoteRun,
	/// The Run's delegation chain does not start at a person.
	NoPerson,
	Arguments(CollectionArguments),
}

impl Explain for CollectionRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let quoting = |explanation: Explanation, message: &str, details: &Option<String>| {
			details.iter().fold(
				explanation.quoting(Quote::new(QuoteAuthor::Node, message)),
				|explanation, details| {
					explanation.quoting(Quote::new(QuoteAuthor::Node, details.as_str()))
				},
			)
		};
		match self {
			Self::NotFound => crate::forbidden::not_found(),
			Self::VersionConflict {
				record,
				expected,
				actual,
			} => Explanation::new(
				agent_code!("version_conflict"),
				statement!(
					"Record {record} is at version {actual}, not at the expected version {expected}.",
					record = *record,
					actual = *actual,
					expected = *expected
				),
				FailsAgain,
			),
			Self::DuplicateKey { message, details } => quoting(
				Explanation::new(
					agent_code!("duplicate_key"),
					statement!("The write would repeat a value that must be unique."),
					Unknown,
				),
				message,
				details,
			),
			Self::BrokenReference { message, details } => quoting(
				Explanation::new(
					agent_code!("broken_reference"),
					statement!("The write would break a reference between records."),
					Unknown,
				),
				message,
				details,
			),
			Self::RuleViolation { message, details } => quoting(
				Explanation::new(
					agent_code!("rule_violation"),
					statement!("The data does not satisfy a rule of the collection."),
					Unknown,
				),
				message,
				details,
			),
			Self::QuotaExceeded { message } => quoting(
				Explanation::new(
					agent_code!("quota_exceeded"),
					statement!("The Tenant's storage quota does not allow this write."),
					MaySucceed,
				),
				message,
				&None,
			),
			Self::Invalid { message, details } => quoting(
				Explanation::new(
					agent_code!("collection_invalid_input"),
					statement!("The collection call was not accepted; the reason is quoted here."),
					FailsAgain,
				),
				message,
				details,
			),
			Self::Conflict { message } => quoting(
				Explanation::new(
					agent_code!("collection_conflict"),
					statement!(
						"The collection call does not fit the current state; the reason is quoted here."
					),
					Unknown,
				),
				message,
				&None,
			),
			Self::RemoteRun => Explanation::new(
				agent_code!("collections_local_only"),
				statement!("A Run that arrived through Federation cannot use collections."),
				FailsAgain,
			),
			Self::NoPerson => Explanation::new(
				agent_code!("collections_need_person"),
				statement!("Collections need a Run whose delegation chain starts at a person."),
				FailsAgain,
			),
			Self::Arguments(arguments) => Explanation::new(
				agent_code!("collection_arguments_invalid"),
				arguments.statement(),
				FailsAgain,
			),
		}
	}
}
