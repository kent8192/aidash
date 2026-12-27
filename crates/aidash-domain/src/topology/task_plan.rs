//! The proposed Tasks under one Root Task (ADR 0177).
use super::{MAX_DOCUMENT_BYTES, Rule, Topology, Violation};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskPlan {
	pub tasks: Vec<PlannedTask>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedTask {
	pub id: String,
	/// A plan-local Task ID. An omitted parent places the Task under the Root Task.
	#[serde(default)]
	pub parent: Option<String>,
	pub deliverable: String,
	pub completion_criteria: String,
	/// Paths relative to the Root Task's private Node Drive by-products folder.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub required_byproducts: Vec<String>,
	/// Human approval records required before this Task may start.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub approvals: Vec<Uuid>,
	/// An observation the assigned team is setting up as a Duty.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duty_observation: Option<DutyObservation>,
	#[serde(default)]
	pub topology: Option<Topology>,
	#[serde(default)]
	pub dependencies: Vec<TaskDependency>,
	// Serial Fold Verification evaluated when this Task finishes before
	// merging into its parent's Task Layer or Space Base (ADR 0271).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fold_verification: Option<crate::scratch::FoldVerificationPolicy>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DutyObservation {
	pub condition: String,
	pub matches: serde_json::Value,
}

impl DutyObservation {
	pub fn valid(condition: &str, matches: &serde_json::Value) -> bool {
		!condition.trim().is_empty()
			&& condition.len() <= 4000
			&& matches.is_object()
			&& matches.to_string().len() <= 8000
	}
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskDependency {
	pub producer: String,
	pub result: String,
	pub confirmed_by: Confirmation,
	/// Persistent evidence accepted for this particular handoff.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<Uuid>,
	/// Generation-time Deliverable IDs bound to this dependency (ADR 0253, #1510).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub consumed_deliverables: Vec<crate::settlement::DeliverableId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Confirmation {
	Conductor,
	ExitPoint(String),
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
	pub revision: u64,
	pub operations: Vec<Operation>,
}

/// Wire envelope for `task_plan_apply` documents: accepts optional per-Task
/// migrations without altering [`Change`]'s fields or derived JSON Schema.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeEnvelope {
	revision: u64,
	operations: Vec<Operation>,
	#[serde(default, deserialize_with = "deserialize_optional_migrations")]
	migrations: BTreeMap<String, super::migration::Plan>,
}

fn deserialize_optional_migrations<'de, D>(
	deserializer: D,
) -> Result<BTreeMap<String, super::migration::Plan>, D::Error>
where
	D: serde::Deserializer<'de>,
{
	let map = Option::<BTreeMap<String, super::migration::Plan>>::deserialize(deserializer)?
		.unwrap_or_default();
	if map.keys().any(|id| id.trim().is_empty()) {
		return Err(serde::de::Error::custom(
			"Migration Task ID keys must be nonempty.",
		));
	}
	Ok(map)
}

impl<'de> Deserialize<'de> for Change {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		let envelope = ChangeEnvelope::deserialize(deserializer)?;
		Ok(Self {
			revision: envelope.revision,
			operations: envelope.operations,
		})
	}
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
	Append {
		task: PlannedTask,
	},
	Edit {
		task: PlannedTask,
	},
	Replace {
		id: String,
		reason: String,
		#[serde(default)]
		successor: Option<PlannedTask>,
		/// Explicit Deliverable IDs invalidated by this replacement. Leaving
		/// this empty keeps ordinary plan-improvement replacements taint-free.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		invalidate_deliverables: Vec<crate::settlement::DeliverableId>,
	},
	Stop {
		id: String,
		reason: String,
	},
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
	#[default]
	Ready,
	Running,
	Stopping,
	Stopped,
	Finished,
	Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanEntry {
	pub task: PlannedTask,
	#[serde(default)]
	pub execution: Execution,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replaced_by: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retired: Option<String>,
	/// When the entry went from Ready to Running (#1418).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub started_at: Option<DateTime<Utc>>,
	/// When the entry's execution last changed (#1418).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_change_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivePlan {
	pub revision: u64,
	pub entries: BTreeMap<String, PlanEntry>,
}

/// Explicit invalidation requested by a validated `Operation::Replace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceInvalidation {
	pub replaced_task_id: String,
	pub reason: String,
	pub deliverable_ids: Vec<crate::settlement::DeliverableId>,
}

pub struct Transition {
	pub plan: ActivePlan,
	/// Tasks that must pass current host admission before persistence.
	pub admit: BTreeSet<String>,
	/// Running Tasks whose current team can be changed without changing their work contract.
	pub reconfigure: BTreeSet<String>,
	/// Tasks that must have new work fenced and current work asked to stop.
	pub stop: BTreeSet<String>,
	/// Explicit Deliverable invalidations declared on `Operation::Replace`.
	/// Empty for ordinary plan-improvement replacements.
	pub invalidate_deliverables: Vec<ReplaceInvalidation>,
}

impl ActivePlan {
	/// Call after recomputing each entry from its own team. A returned parent
	/// remains stoppable until the last live descendant has settled.
	pub fn include_active_descendants(&mut self) {
		let mut pending: Vec<_> = self
			.entries
			.values()
			.filter(|entry| matches!(entry.execution, Execution::Running | Execution::Stopping))
			.filter_map(|entry| entry.task.parent.clone())
			.collect();
		while let Some(id) = pending.pop() {
			if let Some(entry) = self.entries.get_mut(&id)
				&& entry.execution == Execution::Finished
			{
				entry.execution = Execution::Running;
				pending.extend(entry.task.parent.clone());
			}
		}
	}

	pub fn transition(&self, change: Change) -> Result<Transition, Vec<Violation>> {
		self.transition_with_migrations(change, &BTreeSet::new())
	}

	/// Validate and apply `change` atomically, treating Tasks in `migrated_tasks`
	/// as running Team reconfigurations even when their Topology document is unchanged.
	pub fn transition_with_migrations(
		&self,
		change: Change,
		migrated_tasks: &BTreeSet<String>,
	) -> Result<Transition, Vec<Violation>> {
		fn invalid(code: &'static str, id: &str, reason: &str) -> Vec<Violation> {
			vec![Violation::new(
				Rule::Form,
				code,
				format!("/tasks/{id}"),
				reason,
			)]
		}
		if change.revision != self.revision || self.revision == u64::MAX {
			return Err(invalid(
				"task_plan_revision",
				"",
				"The Task plan revision changed.",
			));
		}
		if change.operations.is_empty() && migrated_tasks.is_empty() {
			return Err(invalid(
				"empty_task_change",
				"",
				"Submit one or more plan operations.",
			));
		}
		let mut plan = self.clone();
		let mut admit = BTreeSet::new();
		let mut reconfigure = BTreeSet::new();
		let mut stop = BTreeSet::new();
		let mut invalidate_deliverables = Vec::new();
		let mut touched = BTreeSet::new();
		for operation in change.operations {
			let id = match &operation {
				Operation::Append { task } | Operation::Edit { task } => &task.id,
				Operation::Replace { id, .. } | Operation::Stop { id, .. } => id,
			};
			if !touched.insert(id.clone()) {
				return Err(invalid(
					"repeated_task_change",
					id,
					"Change each Task at most once per decision.",
				));
			}
			match operation {
				Operation::Append { task } => plan.append(task, &mut admit)?,
				Operation::Edit { task } => {
					let entry = plan
						.entries
						.get_mut(&task.id)
						.filter(|entry| entry.retired.is_none())
						.ok_or_else(|| {
							invalid("unknown_active_task", &task.id, "Choose an active Task.")
						})?;
					if entry.execution == Execution::Ready {
						admit.insert(task.id.clone());
					} else {
						let mut original = entry.task.clone();
						original.parent.clone_from(&task.parent);
						let topology_changed = serde_json::to_value(&original.topology).ok()
							!= serde_json::to_value(&task.topology).ok();
						if entry.execution == Execution::Running
							&& (topology_changed || migrated_tasks.contains(&task.id))
						{
							if task.topology.is_none() {
								return Err(invalid(
									"task_topology_required",
									&task.id,
									"Choose a Topology for the running Task.",
								));
							}
							original.topology.clone_from(&task.topology);
							reconfigure.insert(task.id.clone());
						}
						if serde_json::to_value(&original).ok() != serde_json::to_value(&task).ok()
						{
							return Err(invalid(
								"task_already_started",
								&task.id,
								"Keep the accepted deliverable and input versions of a started Task.",
							));
						}
					}
					entry.task = task;
				}
				Operation::Replace {
					id,
					reason,
					successor,
					invalidate_deliverables: invalidations,
				} => {
					if reason.trim().is_empty() {
						return Err(invalid(
							"task_reason_required",
							&id,
							"Explain the replacement.",
						));
					}
					let entry = plan
						.entries
						.get_mut(&id)
						.filter(|entry| entry.retired.is_none())
						.ok_or_else(|| {
							invalid("unknown_active_task", &id, "Choose an active Task.")
						})?;
					if matches!(entry.execution, Execution::Running | Execution::Stopping) {
						return Err(invalid(
							"task_stop_pending",
							&id,
							"Wait for the Task to stop before replacing it.",
						));
					}
					entry.retired = Some(reason.clone());
					entry.replaced_by = successor.as_ref().map(|task| task.id.clone());
					if !invalidations.is_empty() {
						invalidate_deliverables.push(ReplaceInvalidation {
							replaced_task_id: id,
							reason,
							deliverable_ids: invalidations,
						});
					}
					if let Some(task) = successor {
						plan.append(task, &mut admit)?;
					}
				}
				Operation::Stop { id, reason } => {
					if reason.trim().is_empty() {
						return Err(invalid("task_reason_required", &id, "Explain the stop."));
					}
					let entry = plan
						.entries
						.get_mut(&id)
						.filter(|entry| entry.retired.is_none())
						.ok_or_else(|| {
							invalid("unknown_active_task", &id, "Choose an active Task.")
						})?;
					if !matches!(entry.execution, Execution::Ready | Execution::Running) {
						return Err(invalid(
							"task_cannot_stop",
							&id,
							"This Task has no active execution to stop.",
						));
					}
					entry.stop_reason = Some(reason);
					stop.insert(id);
				}
			}
		}
		for id in migrated_tasks {
			if id.trim().is_empty() {
				return Err(invalid(
					"unknown_active_task",
					id,
					"Migration Task ID must be nonempty.",
				));
			}
			let entry = plan
				.entries
				.get(id)
				.filter(|entry| entry.retired.is_none())
				.ok_or_else(|| invalid("unknown_active_task", id, "Choose an active Task."))?;
			if admit.contains(id) || entry.execution != Execution::Running {
				return Err(invalid(
					"task_migration_not_running",
					id,
					"Only an already running Task can migrate work.",
				));
			}
			if entry.task.topology.is_none() {
				return Err(invalid(
					"task_topology_required",
					id,
					"Choose a Topology for the running Task.",
				));
			}
			reconfigure.insert(id.clone());
		}
		let active = TaskPlan {
			tasks: plan
				.entries
				.values()
				.filter(|entry| entry.retired.is_none())
				.map(|entry| entry.task.clone())
				.collect(),
		};
		let retired: BTreeSet<&str> = plan
			.entries
			.iter()
			.filter(|(_, entry)| entry.retired.is_some())
			.map(|(id, _)| id.as_str())
			.collect();
		let violations = validate_with_retired(&active, &retired);
		if !violations.is_empty() {
			return Err(violations);
		}
		let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
		for task in &active.tasks {
			if let Some(parent) = &task.parent {
				children
					.entry(parent.clone())
					.or_default()
					.push(task.id.clone());
			}
		}
		let mut pending = stop.iter().cloned().collect::<Vec<_>>();
		while let Some(id) = pending.pop() {
			let entry = plan.entries.get_mut(&id).expect("active Task");
			if admit.contains(&id) {
				return Err(invalid(
					"task_start_and_stop",
					&id,
					"Move new work outside the stopped subtree.",
				));
			}
			let reason = entry
				.stop_reason
				.clone()
				.expect("a stop includes its reason");
			if matches!(entry.execution, Execution::Ready | Execution::Running) {
				entry.execution = Execution::Stopping;
				stop.insert(id.clone());
			}
			for child in children.get(&id).into_iter().flatten() {
				let child = plan.entries.get_mut(child).expect("active child Task");
				if child.stop_reason.is_none() {
					child.stop_reason = Some(reason.clone());
					pending.push(child.task.id.clone());
				}
			}
		}
		for id in &admit {
			let task = &plan.entries[id].task;
			if task.topology.is_none() {
				return Err(invalid(
					"task_topology_required",
					id,
					"Choose a Topology for this executable Task.",
				));
			}
			if let Some(parent) = &task.parent
				&& matches!(
					plan.entries[parent].execution,
					Execution::Stopping
						| Execution::Stopped
						| Execution::Finished
						| Execution::Failed
				) {
				return Err(invalid(
					"task_parent_inactive",
					id,
					"Choose an active parent Task.",
				));
			}
			for dependency in &task.dependencies {
				if dependency.version.is_none() || admit.contains(&dependency.producer) {
					return Err(invalid(
						"task_result_unconfirmed",
						id,
						"Every required result needs a confirmed version already available.",
					));
				}
			}
		}
		if let Some(id) = reconfigure.intersection(&stop).next() {
			return Err(invalid(
				"task_reconfigure_and_stop",
				id,
				"Move the reconfigured Task outside the stopped subtree.",
			));
		}
		plan.revision += 1;
		Ok(Transition {
			plan,
			admit,
			reconfigure,
			stop,
			invalidate_deliverables,
		})
	}

	/// Deliverable IDs carrying a confirmed taint in `graph`.
	pub fn tainted_deliverables(
		&self,
		graph: &crate::settlement::LineageGraph,
	) -> BTreeSet<crate::settlement::DeliverableId> {
		graph.tainted_deliverables()
	}

	/// All Task IDs in this plan (including already-finished Tasks) affected
	/// by an unwaived confirmed upstream taint in `graph`.
	pub fn taint_affected_tasks(
		&self,
		graph: &crate::settlement::LineageGraph,
	) -> BTreeSet<String> {
		let mut affected = graph.affected_consumers();
		for (task_id, entry) in &self.entries {
			let pinned: BTreeSet<crate::settlement::DeliverableId> = entry
				.task
				.dependencies
				.iter()
				.flat_map(|dep| dep.consumed_deliverables.iter().copied())
				.collect();
			if pinned.is_empty() {
				continue;
			}
			let eval = graph.evaluate_taint(
				&crate::settlement::TaintTarget::Task {
					task_id: task_id.clone(),
				},
				crate::settlement::WaiverOperation::Dispatch,
				&pinned,
			);
			if !eval.is_clear() {
				affected.insert(task_id.clone());
			}
		}
		affected
	}

	/// Unconfirmed downstream disputes recorded in `graph`.
	pub fn open_disputes<'a>(
		&self,
		graph: &'a crate::settlement::LineageGraph,
	) -> Vec<&'a crate::settlement::TaintDispute> {
		graph.open_disputes()
	}

	fn append(
		&mut self,
		task: PlannedTask,
		admit: &mut BTreeSet<String>,
	) -> Result<(), Vec<Violation>> {
		if self.entries.contains_key(&task.id) {
			return Err(vec![Violation::new(
				Rule::Form,
				"task_id_used",
				format!("/tasks/{}", task.id),
				"Use a new Task ID.",
			)]);
		}
		admit.insert(task.id.clone());
		self.entries.insert(
			task.id.clone(),
			PlanEntry {
				task,
				execution: Execution::Ready,
				stop_reason: None,
				replaced_by: None,
				retired: None,
				started_at: None,
				last_change_at: None,
			},
		);
		Ok(())
	}
}

/// Decode a Task plan. A plan that does not fit its derived schema names each
/// misplaced field, such as `/tasks/<index>/deliverable` or a field under
/// `/tasks/<index>/topology`: serde alone reports only the first problem, or
/// that an untagged choice did not match.
pub fn decode(input: &str) -> Result<TaskPlan, Vec<Violation>> {
	decode_document(input, &super::form::TASK_PLAN, "tasks", &[""])
}

pub fn decode_change(input: &str) -> Result<Change, Vec<Violation>> {
	decode_change_with_migrations(input).map(|(change, _)| change)
}

/// Decode a `task_plan_apply` document along with its optional per-Task
/// migration plans without dropping invalid fields.
pub fn decode_change_with_migrations(
	input: &str,
) -> Result<(Change, BTreeMap<String, super::migration::Plan>), Vec<Violation>> {
	if input.len() > MAX_DOCUMENT_BYTES {
		return Err(vec![Violation::new(
			Rule::Form,
			"document_size",
			"",
			"Shorten the Task plan to at most 256 KiB of UTF-8 JSON.",
		)]);
	}
	serde_json::from_str::<ChangeEnvelope>(input)
		.map(|envelope| {
			(
				Change {
					revision: envelope.revision,
					operations: envelope.operations,
				},
				envelope.migrations,
			)
		})
		.map_err(|error| {
			let mut violations = Vec::new();
			if error.is_data()
				&& let Ok(value) = serde_json::from_str::<serde_json::Value>(input)
			{
				if let Some(items) = value["operations"].as_array() {
					for (index, item) in items.iter().enumerate() {
						for field in ["/task", "/successor"] {
							let path = format!("{field}/topology");
							if let Some(doc) = item.pointer(&path) {
								let prefix = format!("/operations/{index}{path}");
								super::form::topology_repairs(doc, &prefix, &mut violations);
							}
						}
					}
				}
				let mut explain_value = value;
				let migrations_value = explain_value
					.as_object_mut()
					.and_then(|map| map.remove("migrations"));
				super::form::CHANGE.explain(&explain_value, &mut violations);
				if let Some(migrations_value) = migrations_value
					&& !migrations_value.is_null()
				{
					explain_migrations(&migrations_value, &mut violations);
				}
			}
			if violations.is_empty() {
				violations.push(Violation::new(
					Rule::Form,
					"task_plan_document",
					"",
					error.to_string(),
				));
			}
			violations
		})
}

fn explain_migrations(value: &serde_json::Value, violations: &mut Vec<Violation>) {
	let Some(map) = value.as_object() else {
		violations.push(Violation::new(
			Rule::Form,
			"invalid_task_migrations",
			"/migrations",
			"Supply an object mapping Task IDs to migration plans.",
		));
		return;
	};
	for (task_id, plan_value) in map {
		if task_id.trim().is_empty() {
			violations.push(Violation::new(
				Rule::Form,
				"invalid_task_migrations",
				"/migrations",
				"Migration Task ID keys must be nonempty.",
			));
			continue;
		}
		if let Err(error) = serde_json::from_value::<super::migration::Plan>(plan_value.clone()) {
			violations.push(Violation::new(
				Rule::Form,
				"invalid_task_migrations",
				format!("/migrations/{task_id}"),
				format!("Invalid Task migration plan: {error}"),
			));
		}
	}
}

fn decode_document<T: serde::de::DeserializeOwned>(
	input: &str,
	schema: &super::form::Explainer,
	collection: &str,
	fields: &[&str],
) -> Result<T, Vec<Violation>> {
	if input.len() > MAX_DOCUMENT_BYTES {
		return Err(vec![Violation::new(
			Rule::Form,
			"document_size",
			"",
			"Shorten the Task plan to at most 256 KiB of UTF-8 JSON.",
		)]);
	}
	serde_json::from_str(input).map_err(|error| {
		let mut violations = Vec::new();
		if error.is_data()
			&& let Ok(value) = serde_json::from_str::<serde_json::Value>(input)
		{
			if let Some(items) = value[collection].as_array() {
				for (index, item) in items.iter().enumerate() {
					for field in fields {
						let path = format!("{field}/topology");
						if let Some(doc) = item.pointer(&path) {
							let prefix = format!("/{collection}/{index}{path}");
							super::form::topology_repairs(doc, &prefix, &mut violations);
						}
					}
				}
			}
			schema.explain(&value, &mut violations);
		}
		if violations.is_empty() {
			violations.push(Violation::new(
				Rule::Form,
				"task_plan_document",
				"",
				error.to_string(),
			));
		}
		violations
	})
}

/// The JSON Schema a Task plan is checked against, derived from [`TaskPlan`].
pub fn schema() -> &'static serde_json::Value {
	super::form::TASK_PLAN.schema()
}

/// The JSON Schema of the `{revision, operations}` document `task_plan_apply`
/// takes, derived from [`Change`].
pub fn change_schema() -> &'static serde_json::Value {
	super::form::CHANGE.schema()
}

/// Check containment and dependencies independently. Containment determines
/// when a parent finishes. An output can be confirmed while its producer runs.
pub fn validate(plan: &TaskPlan) -> Vec<Violation> {
	validate_graph(plan, false, &BTreeSet::new())
}

/// The Playbook host must also start a parent before appending its children.
pub(crate) fn validate_playbook(plan: &TaskPlan) -> Vec<Violation> {
	validate_graph(plan, true, &BTreeSet::new())
}

fn validate_with_retired(plan: &TaskPlan, retired: &BTreeSet<&str>) -> Vec<Violation> {
	validate_graph(plan, false, retired)
}

fn validate_graph(
	plan: &TaskPlan,
	parent_before_child: bool,
	retired: &BTreeSet<&str>,
) -> Vec<Violation> {
	let mut violations = Vec::new();
	let mut by_id = BTreeMap::new();
	for (index, task) in plan.tasks.iter().enumerate() {
		let path = format!("/tasks/{index}");
		for (field, value) in [
			("id", &task.id),
			("deliverable", &task.deliverable),
			("completion_criteria", &task.completion_criteria),
		] {
			if value.trim().is_empty() {
				violations.push(Violation::new(
					Rule::Form,
					"task_field_required",
					format!("{path}/{field}"),
					format!("Provide a nonblank {field}."),
				));
			}
		}
		if task
			.duty_observation
			.as_ref()
			.is_some_and(|setup| !DutyObservation::valid(&setup.condition, &setup.matches))
		{
			violations.push(Violation::new(
				Rule::Form,
				"invalid_duty_observation",
				format!("{path}/duty_observation"),
				"Provide a wait condition and a bounded object of exact payload matches.",
			));
		}
		let mut byproducts = BTreeSet::new();
		for byproduct in &task.required_byproducts {
			if crate::registry::rules::validate_path(byproduct).is_err()
				|| !byproducts.insert(byproduct)
			{
				violations.push(Violation::new(
					Rule::Form,
					"invalid_required_byproduct",
					format!("{path}/required_byproducts"),
					"Name each required by-product once, using a relative Node Drive path.",
				));
			}
		}
		if task
			.fold_verification
			.as_ref()
			.is_some_and(|policy| !policy.is_valid())
		{
			violations.push(Violation::new(
				Rule::Form,
				"invalid_fold_verification",
				format!("{path}/fold_verification"),
				"Provide a non-empty command or integration_criteria for fold_verification.",
			));
		}
		if by_id.insert(task.id.as_str(), index).is_some() {
			violations.push(Violation::new(
				Rule::Form,
				"duplicate_task_id",
				format!("{path}/id"),
				"Each Task ID must be unique within the plan.",
			));
		}
	}
	if !violations.is_empty() {
		return violations;
	}

	let mut parents = vec![Vec::new(); plan.tasks.len()];
	let mut waits = vec![Vec::new(); plan.tasks.len()];
	for (index, task) in plan.tasks.iter().enumerate() {
		if let Some(parent) = &task.parent {
			if let Some(&target) = by_id.get(parent.as_str()) {
				parents[index].push(target);
			} else {
				violations.push(Violation::new(
					Rule::Form,
					"unknown_task_parent",
					format!("/tasks/{index}/parent"),
					"The parent must name a Task in this plan.",
				));
			}
		}
		let mut declared = BTreeSet::new();
		for (position, dependency) in task.dependencies.iter().enumerate() {
			let path = format!("/tasks/{index}/dependencies/{position}");
			let result = dependency.result.trim();
			if result.is_empty() {
				violations.push(Violation::new(
					Rule::Form,
					"required_result_missing",
					format!("{path}/result"),
					"Name the result this Task requires from its producer.",
				));
			} else if !declared.insert((&dependency.producer, result)) {
				violations.push(Violation::new(
					Rule::Form,
					"duplicate_task_dependency",
					&path,
					"Declare each result from the same producer once per Task.",
				));
			}
			let Some(&target) = by_id.get(dependency.producer.as_str()) else {
				if dependency.version.is_some() && retired.contains(dependency.producer.as_str()) {
					continue;
				}
				violations.push(Violation::new(
					Rule::Form,
					"unknown_task_producer",
					format!("{path}/producer"),
					if retired.contains(dependency.producer.as_str()) {
						"The producer was retired; resolve this open wait with an active producer."
					} else {
						"The producer must name a Task in this plan."
					},
				));
				continue;
			};
			waits[index].push(target);
			// The host checks exact confirmed versions against historical result
			// records. Only an open wait depends on the producer's current team.
			if let Confirmation::ExitPoint(point) = &dependency.confirmed_by
				&& dependency.version.is_none()
				&& !plan.tasks[target]
					.topology
					.as_ref()
					.is_some_and(|doc| doc.exit_points.contains(point))
			{
				violations.push(Violation::new(
					Rule::EntryExit,
					"unknown_confirmation_exit_point",
					format!("{path}/confirmed_by"),
					"The confirming participant must be an Exit Point of the producer.",
				));
			}
		}
	}

	for (graph, code, relation) in [
		(&parents, "task_parent_cycle", "Task nesting"),
		(&waits, "task_dependency_cycle", "Task dependencies"),
	] {
		if let Some(cycle) = find_cycle(graph) {
			let path = cycle
				.iter()
				.map(|&index| plan.tasks[index].id.as_str())
				.collect::<Vec<_>>()
				.join(" → ");
			violations.push(Violation::new(
				Rule::Cycles,
				code,
				format!("/tasks/{}", cycle[0]),
				format!("{relation} form a cycle: {path}."),
			));
		}
	}
	if parent_before_child && violations.is_empty() {
		for (edges, deps) in parents.iter_mut().zip(waits) {
			edges.extend(deps);
		}
		if let Some(cycle) = find_cycle(&parents) {
			violations.push(Violation::new(
				Rule::Cycles,
				"task_start_cycle",
				format!("/tasks/{}", cycle[0]),
				"A Task cannot start because its parents and required results form a cycle.",
			));
		}
	}
	violations
}

/// Iterative traversal keeps both the search and returned witness bounded by
/// the document even when Tasks are deeply nested.
pub(super) fn find_cycle(graph: &[Vec<usize>]) -> Option<Vec<usize>> {
	#[derive(Clone, Copy)]
	enum Visit {
		Unvisited,
		Active(usize),
		Finished,
	}
	let mut visits = vec![Visit::Unvisited; graph.len()];
	for start in 0..graph.len() {
		if !matches!(visits[start], Visit::Unvisited) {
			continue;
		}
		visits[start] = Visit::Active(0);
		let mut stack = vec![(start, graph[start].iter())];
		while let Some((current, neighbours)) = stack.last_mut() {
			let Some(&next) = neighbours.next() else {
				visits[*current] = Visit::Finished;
				stack.pop();
				continue;
			};
			match visits[next] {
				Visit::Unvisited => {
					visits[next] = Visit::Active(stack.len());
					stack.push((next, graph[next].iter()));
				}
				Visit::Active(offset) => {
					let mut cycle: Vec<_> = stack[offset..].iter().map(|(id, _)| *id).collect();
					cycle.push(next);
					return Some(cycle);
				}
				Visit::Finished => {}
			}
		}
	}
	None
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod migration_tests {
	use super::*;
	use serde_json::json;

	fn worker_topology(agent: &str) -> Topology {
		serde_json::from_value(json!({
			"participants": [{"id": "worker", "agent": agent, "why": "Worker"}],
			"threads": [],
			"entry_points": ["worker"],
			"exit_points": ["worker"],
			"why_entry_exit": "Worker produces the deliverable."
		}))
		.unwrap()
	}

	fn planned(id: &str, agent: &str) -> PlannedTask {
		PlannedTask {
			id: id.into(),
			parent: None,
			deliverable: format!("{id} deliverable"),
			completion_criteria: format!("{id} criteria"),
			required_byproducts: vec![],
			approvals: vec![],
			duty_observation: None,
			topology: Some(worker_topology(agent)),
			dependencies: vec![],
			fold_verification: None,
		}
	}

	#[test]
	fn decode_change_preserves_schema_and_rejects_invalid_migrations() {
		let schema = change_schema();
		assert!(schema["properties"].get("migrations").is_none());

		let valid = json!({
			"revision": 1,
			"operations": [],
			"migrations": {
				"draft": {
					"id": "mig-1",
					"reason": "Rebalance",
					"evidence": "Queue grew",
					"mappings": [{
						"sources": ["piece-1-0"],
						"destinations": [{"holder": "worker", "instruction": "Continue"}]
					}]
				}
			}
		});
		let (change, migrations) = decode_change_with_migrations(&valid.to_string()).unwrap();
		assert_eq!(change.revision, 1);
		assert!(migrations.contains_key("draft"));
		assert!(serde_json::from_value::<Change>(valid).is_ok());

		for bad in [
			json!({"revision": 1, "operations": [], "migrations": "bad"}),
			json!({"revision": 1, "operations": [], "migrations": {"": {"id": "m", "reason": "r", "evidence": "e", "mappings": []}}}),
			json!({"revision": 1, "operations": [], "migrations": {"draft": {"id": "m", "reason": "r", "evidence": "e", "mappings": [], "approve_migration": true}}}),
			json!({"revision": 1, "operations": [], "migrations": {"draft": {"id": "m", "reason": "r", "evidence": "e", "mappings": []}}, "extra": true}),
		] {
			let violations = decode_change_with_migrations(&bad.to_string()).unwrap_err();
			assert!(!violations.is_empty(), "{bad}");
			assert!(serde_json::from_value::<Change>(bad).is_err());
		}
	}

	#[test]
	fn confirmed_historical_dependencies_survive_retirement_while_open_waits_fail() {
		let mut producer = planned("a", "writer@1");
		let mut consumer = planned("b", "reviewer@1");
		let version = Uuid::from_u128(42);
		consumer.dependencies.push(TaskDependency {
			producer: "a".into(),
			result: "draft".into(),
			confirmed_by: Confirmation::Conductor,
			version: Some(version),
			consumed_deliverables: vec![],
		});
		let mut plan = ActivePlan::default()
			.transition(Change {
				revision: 0,
				operations: vec![Operation::Append {
					task: producer.clone(),
				}],
			})
			.ok()
			.unwrap()
			.plan;
		plan.entries.get_mut("a").unwrap().execution = Execution::Finished;
		plan = plan
			.transition(Change {
				revision: 1,
				operations: vec![Operation::Append { task: consumer }],
			})
			.ok()
			.unwrap()
			.plan;
		plan.entries.get_mut("b").unwrap().execution = Execution::Running;

		// Retire "a" into "a1" + "a2"; consumer "b"'s confirmed version of "a" stays intact.
		let mut a1 = planned("a1", "writer@1");
		a1.dependencies.push(TaskDependency {
			producer: "a".into(),
			result: "draft".into(),
			confirmed_by: Confirmation::Conductor,
			version: Some(version),
			consumed_deliverables: vec![],
		});
		let a2 = planned("a2", "writer@1");
		let retired = plan
			.transition(Change {
				revision: 2,
				operations: vec![
					Operation::Replace {
						id: "a".into(),
						reason: "Split into a1 and a2".into(),
						successor: Some(a1),
						invalidate_deliverables: vec![],
					},
					Operation::Append { task: a2 },
				],
			})
			.ok()
			.unwrap();
		assert!(retired.plan.entries["a"].retired.is_some());
		assert!(retired.invalidate_deliverables.is_empty());
		assert_eq!(
			retired.plan.entries["b"].task.dependencies[0].version,
			Some(version)
		);

		// An open wait (version: None) pointing at retired "a" must be rejected.
		let mut open_waiter = planned("open", "reviewer@1");
		open_waiter.dependencies.push(TaskDependency {
			producer: "a".into(),
			result: "draft".into(),
			confirmed_by: Confirmation::Conductor,
			version: None,
			consumed_deliverables: vec![],
		});
		let mut ready_plan = retired.plan.clone();
		ready_plan.entries.insert(
			"open".into(),
			PlanEntry {
				task: open_waiter,
				execution: Execution::Ready,
				stop_reason: None,
				replaced_by: None,
				retired: None,
				started_at: None,
				last_change_at: None,
			},
		);
		producer.id = "x".into();
		let violations = ready_plan
			.transition(Change {
				revision: ready_plan.revision,
				operations: vec![Operation::Append { task: producer }],
			})
			.err()
			.unwrap();
		assert_eq!(violations[0].code, "unknown_task_producer");
	}

	#[test]
	fn running_tasks_require_stopped_fence_before_replace_and_allow_unchanged_topology_migrations()
	{
		let task = planned("draft", "writer@1");
		let mut plan = ActivePlan::default()
			.transition(Change {
				revision: 0,
				operations: vec![Operation::Append { task: task.clone() }],
			})
			.ok()
			.unwrap()
			.plan;
		plan.entries.get_mut("draft").unwrap().execution = Execution::Stopping;
		let stopped_fence = plan
			.transition(Change {
				revision: 1,
				operations: vec![Operation::Replace {
					id: "draft".into(),
					reason: "Replace stalled task".into(),
					successor: Some(planned("draft2", "writer@1")),
					invalidate_deliverables: vec![],
				}],
			})
			.err()
			.unwrap();
		assert_eq!(stopped_fence[0].code, "task_stop_pending");

		plan.entries.get_mut("draft").unwrap().execution = Execution::Running;
		let migrated = BTreeSet::from(["draft".to_owned()]);
		let transition = plan
			.transition_with_migrations(
				Change {
					revision: 1,
					operations: vec![],
				},
				&migrated,
			)
			.ok()
			.unwrap();
		assert_eq!(transition.reconfigure, migrated);
		assert_eq!(transition.plan.revision, 2);

		// Stopping and migrating the same task in one change is refused.
		let conflict = plan
			.transition_with_migrations(
				Change {
					revision: 1,
					operations: vec![Operation::Stop {
						id: "draft".into(),
						reason: "Withdraw".into(),
					}],
				},
				&migrated,
			)
			.err()
			.unwrap();
		assert_eq!(conflict[0].code, "task_reconfigure_and_stop");

		// Immutable contract: Edit with migration cannot rewrite deliverable or dependencies.
		let mut altered = task.clone();
		altered.deliverable = "Different deliverable".into();
		let contract_err = plan
			.transition_with_migrations(
				Change {
					revision: 1,
					operations: vec![Operation::Edit { task: altered }],
				},
				&migrated,
			)
			.err()
			.unwrap();
		assert_eq!(contract_err[0].code, "task_already_started");

		// Combining two stopped tasks into one successor preserves historical dependencies on both.
		let mut pair_plan = ActivePlan::default()
			.transition(Change {
				revision: 0,
				operations: vec![
					Operation::Append {
						task: planned("left", "writer@1"),
					},
					Operation::Append {
						task: planned("right", "writer@1"),
					},
				],
			})
			.ok()
			.unwrap()
			.plan;
		pair_plan.entries.get_mut("left").unwrap().execution = Execution::Stopped;
		pair_plan.entries.get_mut("right").unwrap().execution = Execution::Stopped;
		let mut combined = planned("combined", "writer@1");
		combined.dependencies = vec![
			TaskDependency {
				producer: "left".into(),
				result: "part-a".into(),
				confirmed_by: Confirmation::Conductor,
				version: Some(Uuid::from_u128(10)),
				consumed_deliverables: vec![],
			},
			TaskDependency {
				producer: "right".into(),
				result: "part-b".into(),
				confirmed_by: Confirmation::Conductor,
				version: Some(Uuid::from_u128(11)),
				consumed_deliverables: vec![],
			},
		];
		let merged = pair_plan
			.transition(Change {
				revision: 1,
				operations: vec![
					Operation::Replace {
						id: "left".into(),
						reason: "Combine left and right".into(),
						successor: Some(combined),
						invalidate_deliverables: vec![],
					},
					Operation::Replace {
						id: "right".into(),
						reason: "Combine into combined".into(),
						successor: None,
						invalidate_deliverables: vec![],
					},
				],
			})
			.ok()
			.unwrap();
		assert!(merged.plan.entries["left"].retired.is_some());
		assert!(merged.plan.entries["right"].retired.is_some());
		assert_eq!(merged.admit, BTreeSet::from(["combined".to_owned()]));
	}
}
