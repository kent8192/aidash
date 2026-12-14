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
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Confirmation {
	Conductor,
	ExitPoint(String),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
	pub revision: u64,
	pub operations: Vec<Operation>,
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

pub struct Transition {
	pub plan: ActivePlan,
	/// Tasks that must pass current host admission before persistence.
	pub admit: BTreeSet<String>,
	/// Running Tasks whose current team can be changed without changing their work contract.
	pub reconfigure: BTreeSet<String>,
	/// Tasks that must have new work fenced and current work asked to stop.
	pub stop: BTreeSet<String>,
}

impl ActivePlan {
	pub fn transition(&self, change: Change) -> Result<Transition, Vec<Violation>> {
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
		if change.operations.is_empty() {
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
						if entry.execution == Execution::Running
							&& serde_json::to_value(&original.topology).ok()
								!= serde_json::to_value(&task.topology).ok()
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
					entry.retired = Some(reason);
					entry.replaced_by = successor.as_ref().map(|task| task.id.clone());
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
		let active = TaskPlan {
			tasks: plan
				.entries
				.values()
				.filter(|entry| entry.retired.is_none())
				.map(|entry| entry.task.clone())
				.collect(),
		};
		let violations = validate(&active);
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
		})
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
	decode_document(
		input,
		&super::form::CHANGE,
		"operations",
		&["/task", "/successor"],
	)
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
	validate_graph(plan, false)
}

/// The Playbook host must also start a parent before appending its children.
pub(crate) fn validate_playbook(plan: &TaskPlan) -> Vec<Violation> {
	validate_graph(plan, true)
}

fn validate_graph(plan: &TaskPlan, parent_before_child: bool) -> Vec<Violation> {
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
				violations.push(Violation::new(
					Rule::Form,
					"unknown_task_producer",
					format!("{path}/producer"),
					"The producer must name a Task in this plan.",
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
