//! Typed Goal scope and criteria projection for standalone tasks and Work Queue items (ADR 0238).

use crate::{
	Error, Result,
	topology::{
		EvidenceRequirement, LoadBalancing, QueueItemSpec,
		work_queue::{valid_item_id, valid_queue_name},
	},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;

/// A validated, non-empty, trimmed Goal or completion-criteria string.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct NonEmptyGoal(String);

impl NonEmptyGoal {
	pub fn new(raw: impl Into<String>) -> Result<Self> {
		let raw = raw.into();
		super::validate_goal(Some(&raw))?;
		Ok(Self(raw.trim().to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn into_inner(self) -> String {
		self.0
	}

	pub fn validate_window(&self, context_window: usize) -> Result<()> {
		super::validate_goal_window(&self.0, context_window)
	}
}

impl AsRef<str> for NonEmptyGoal {
	fn as_ref(&self) -> &str {
		&self.0
	}
}

impl fmt::Display for NonEmptyGoal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl TryFrom<String> for NonEmptyGoal {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::new(value)
	}
}

impl TryFrom<&str> for NonEmptyGoal {
	type Error = Error;

	fn try_from(value: &str) -> Result<Self> {
		Self::new(value)
	}
}

impl From<NonEmptyGoal> for String {
	fn from(goal: NonEmptyGoal) -> Self {
		goal.0
	}
}

/// Monotonically incremented edit revision distinguishing `A -> B -> A` Goal edits.
#[derive(
	Debug,
	Clone,
	Copy,
	Default,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(transparent)]
pub struct GoalRevision(pub u64);

impl GoalRevision {
	pub const INITIAL: Self = Self(1);

	pub const fn new(value: u64) -> Self {
		Self(value)
	}

	pub const fn get(self) -> u64 {
		self.0
	}

	pub const fn checked_next(self) -> Option<Self> {
		match self.0.checked_add(1) {
			Some(next) => Some(Self(next)),
			None => None,
		}
	}

	pub fn next(self) -> Result<Self> {
		self.checked_next()
			.ok_or_else(|| Error::Invalid("Goal revision overflow".into()))
	}
}

/// Distinguishes shared queue criteria from an item-level override (#1504).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "origin", content = "criteria", rename_all = "snake_case")]
pub enum WorkQueueCriteria {
	QueueShared(NonEmptyGoal),
	ItemOverride(NonEmptyGoal),
}

impl WorkQueueCriteria {
	pub fn criteria(&self) -> &NonEmptyGoal {
		match self {
			Self::QueueShared(goal) | Self::ItemOverride(goal) => goal,
		}
	}

	pub const fn origin_str(&self) -> &'static str {
		match self {
			Self::QueueShared(_) => "queue_shared",
			Self::ItemOverride(_) => "item_override",
		}
	}
}

/// Structured input assigned to a Work Queue item, compatible with both legacy
/// plain text inputs and typed media references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScopedItemInput {
	Text {
		value: String,
	},
	Reference {
		path: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		media_type: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		digest: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		page: Option<u32>,
	},
	Structured {
		label: String,
		value: Value,
	},
}

impl ScopedItemInput {
	/// Judge-facing JSON representation omitting internal-only reference digests.
	fn judge_value(&self) -> Value {
		match self {
			Self::Text { value } => json!({ "kind": "text", "value": value }),
			Self::Reference {
				path,
				media_type,
				page,
				..
			} => {
				let mut obj = json!({ "kind": "reference", "path": path });
				if let Some(media_type) = media_type {
					obj["media_type"] = json!(media_type);
				}
				if let Some(page) = page {
					obj["page"] = json!(page);
				}
				obj
			}
			Self::Structured { label, value } => {
				json!({ "kind": "structured", "label": label, "value": value })
			}
		}
	}
}

// The pinned queue contract returns either legacy requirements or a fallible
// projection that binds typed media before it reaches the judge.
trait ProjectEvidence {
	fn project(self) -> Result<Vec<EvidenceRequirement>>;
}
impl ProjectEvidence for Vec<EvidenceRequirement> {
	fn project(self) -> Result<Vec<EvidenceRequirement>> {
		Ok(self)
	}
}
impl ProjectEvidence for std::result::Result<Vec<EvidenceRequirement>, String> {
	fn project(self) -> Result<Vec<EvidenceRequirement>> {
		self.map_err(Error::Invalid)
	}
}

/// Authoritative scope passed to the Goal judge request builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum GoalScope {
	SingleTask {
		goal: NonEmptyGoal,
		revision: GoalRevision,
	},
	WorkQueueItem {
		queue_name: String,
		item_id: String,
		item_instruction: String,
		assigned_inputs: Vec<ScopedItemInput>,
		criteria: WorkQueueCriteria,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		evidence_requirements: Vec<EvidenceRequirement>,
		revision: GoalRevision,
	},
}

impl GoalScope {
	pub fn single_task(goal: impl Into<String>, revision: GoalRevision) -> Result<Self> {
		Ok(Self::SingleTask {
			goal: NonEmptyGoal::new(goal)?,
			revision,
		})
	}

	/// Project a Work Queue item scope from pinned queue criteria and item spec.
	pub fn for_work_queue_item(
		load_balancing: &LoadBalancing,
		spec: &QueueItemSpec,
		revision: GoalRevision,
	) -> Result<Self> {
		let assigned_inputs = spec
			.inputs
			.iter()
			.map(|input| {
				match serde_json::to_value(input).map_err(|e| Error::Invalid(e.to_string()))? {
					Value::String(value) => Ok(ScopedItemInput::Text { value }),
					value @ Value::Object(_) => Ok(ScopedItemInput::Structured {
						label: "media".into(),
						value,
					}),
					_ => Err(Error::Invalid("Unsupported queue input".into())),
				}
			})
			.collect::<Result<_>>()?;
		Self::for_work_queue_item_with_inputs(load_balancing, spec, assigned_inputs, revision)
	}

	/// Project a Work Queue item scope with pre-parsed typed inputs.
	pub fn for_work_queue_item_with_inputs(
		load_balancing: &LoadBalancing,
		spec: &QueueItemSpec,
		assigned_inputs: Vec<ScopedItemInput>,
		revision: GoalRevision,
	) -> Result<Self> {
		if !valid_queue_name(&load_balancing.queue) {
			return Err(Error::Invalid("Invalid Work Queue name".into()));
		}
		if !valid_item_id(&spec.item_id) {
			return Err(Error::Invalid("Invalid Work Queue item_id".into()));
		}
		let effective = NonEmptyGoal::new(load_balancing.effective_criteria(spec))?;
		let has_override = spec
			.completion_criteria
			.as_deref()
			.is_some_and(|own| !own.trim().is_empty());
		let criteria = if has_override {
			WorkQueueCriteria::ItemOverride(effective)
		} else {
			WorkQueueCriteria::QueueShared(effective)
		};
		Ok(Self::WorkQueueItem {
			queue_name: load_balancing.queue.clone(),
			item_id: spec.item_id.clone(),
			item_instruction: spec.instruction.clone(),
			assigned_inputs,
			criteria,
			evidence_requirements: load_balancing.effective_evidence(spec).project()?,
			revision,
		})
	}

	pub const fn revision(&self) -> GoalRevision {
		match self {
			Self::SingleTask { revision, .. } | Self::WorkQueueItem { revision, .. } => *revision,
		}
	}

	pub fn criteria(&self) -> &NonEmptyGoal {
		match self {
			Self::SingleTask { goal, .. } => goal,
			Self::WorkQueueItem { criteria, .. } => criteria.criteria(),
		}
	}

	pub fn validate_window(&self, context_window: usize) -> Result<()> {
		self.criteria().validate_window(context_window)
	}

	/// Structured payload separating item boundaries from shared queue criteria.
	pub fn judge_payload(&self) -> Value {
		match self {
			Self::SingleTask { goal, revision } => json!({
				"scope": "single_task",
				"goal_revision": revision.get(),
				"goal": goal.as_str(),
			}),
			Self::WorkQueueItem {
				queue_name,
				item_id,
				item_instruction,
				assigned_inputs,
				criteria,
				evidence_requirements,
				revision,
			} => {
				let inputs: Vec<Value> = assigned_inputs
					.iter()
					.map(ScopedItemInput::judge_value)
					.collect();
				let mut payload = json!({
					"scope": "work_queue_item",
					"goal_revision": revision.get(),
					"queue_name": queue_name,
					"item_id": item_id,
					"item_instruction": item_instruction,
					"assigned_inputs": inputs,
					"criteria": criteria.criteria().as_str(),
					"criteria_origin": criteria.origin_str(),
					"evidence_requirements": evidence_requirements,
				});
				if matches!(criteria, WorkQueueCriteria::QueueShared(_)) {
					payload["boundary_instruction"] = json!(format!(
						"Evaluate only single item `{item_id}` using its instruction and assigned inputs. Do not penalize this item for deliverables belonging to sibling items in queue `{queue_name}`."
					));
				}
				payload
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::topology::QueueScaling;

	fn queue(criteria: &str) -> LoadBalancing {
		LoadBalancing {
			acceptance: None,
			queue: "reports".into(),
			members: vec!["worker".into()],
			source: None,
			scaling: Some(QueueScaling::default()),
			completion_criteria: criteria.into(),
			evidence_requirements: vec![],
			why: "parallel work".into(),
		}
	}

	fn item(item_id: &str, own_criteria: Option<&str>) -> QueueItemSpec {
		QueueItemSpec {
			item_id: item_id.into(),
			instruction: format!("Process {item_id}"),
			inputs: serde_json::from_value(json!([format!("input/{item_id}.pdf")])).unwrap(),
			completion_criteria: own_criteria.map(str::to_owned),
			evidence_requirements: vec![],
		}
	}

	#[test]
	fn non_empty_goal_trims_and_rejects_blank() {
		assert!(NonEmptyGoal::new("").is_err());
		assert!(NonEmptyGoal::new("   \n\t ").is_err());
		let goal = NonEmptyGoal::new("  ship report  ").unwrap();
		assert_eq!(goal.as_str(), "ship report");
		assert!(goal.validate_window(110).is_ok());
		assert!(goal.validate_window(109).is_err());
	}

	#[test]
	fn queue_shared_payload_includes_single_item_boundary_and_omits_reference_digest() {
		let spec = item("ch-01", None);
		let scope = GoalScope::for_work_queue_item_with_inputs(
			&queue("All items must publish markdown"),
			&spec,
			vec![ScopedItemInput::Reference {
				path: "books/ch-01.pdf".into(),
				media_type: Some("application/pdf".into()),
				digest: Some("secret-internal-digest".into()),
				page: Some(3),
			}],
			GoalRevision(2),
		)
		.unwrap();

		let payload = scope.judge_payload();
		assert_eq!(payload["criteria_origin"], "queue_shared");
		assert_eq!(payload["item_id"], "ch-01");
		assert_eq!(payload["goal_revision"], 2);
		assert!(
			payload["boundary_instruction"]
				.as_str()
				.unwrap()
				.contains("ch-01")
		);
		assert!(!payload.to_string().contains("secret-internal-digest"));
	}

	#[test]
	fn item_override_payload_marks_override_without_shared_boundary() {
		let scope = GoalScope::for_work_queue_item(
			&queue("shared rule"),
			&item("ch-02", Some("override rule")),
			GoalRevision(4),
		)
		.unwrap();
		let payload = scope.judge_payload();
		assert_eq!(payload["criteria_origin"], "item_override");
		assert_eq!(payload["criteria"], "override rule");
		assert!(payload.get("boundary_instruction").is_none());
	}

	#[test]
	fn work_queue_scope_projects_effective_evidence_with_dedup_and_input_substitution() {
		let shared_file = EvidenceRequirement::File {
			path: "part.md".into(),
			participant: None,
		};
		let page_image = EvidenceRequirement::PageImage {
			source: serde_json::from_value(json!("$input")).unwrap(),
			page: 1,
			participant: "worker".into(),
		};
		let mut lb = queue("shared rule");
		lb.evidence_requirements = vec![shared_file.clone(), page_image];
		let mut spec = item("ch-03", None);
		spec.evidence_requirements = vec![
			shared_file,
			EvidenceRequirement::ReadBack {
				path: "part.md".into(),
				participant: Some("worker".into()),
			},
		];

		let drive = json!({"kind":"drive","node":"calm-river-abcd1234","path":"input/ch-03.pdf"});
		let mut expected = json!("input/ch-03.pdf");
		if let Ok(inputs) = serde_json::from_value(json!([drive])) {
			assert!(GoalScope::for_work_queue_item(&lb, &spec, GoalRevision(1)).is_err());
			spec.inputs = serde_json::from_value(json!([drive, drive])).unwrap();
			assert!(GoalScope::for_work_queue_item(&lb, &spec, GoalRevision(1)).is_err());
			spec.inputs = inputs;
			expected = drive;
		}
		let scope = GoalScope::for_work_queue_item(&lb, &spec, GoalRevision(1)).unwrap();
		let payload = scope.judge_payload();
		let reqs = payload["evidence_requirements"].as_array().unwrap();
		assert_eq!(reqs.len(), 3);
		assert_eq!(reqs[0]["kind"], "file");
		assert_eq!(reqs[1]["source"], expected);
		assert_eq!(payload["assigned_inputs"][0]["value"], expected);
		assert_eq!(reqs[2]["kind"], "read_back");
	}
}
