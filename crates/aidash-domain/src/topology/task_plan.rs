//! The proposed Tasks under one Root Task (ADR 0177).
use super::{MAX_DOCUMENT_BYTES, Rule, Topology, Violation};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPlan {
	pub tasks: Vec<PlannedTask>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedTask {
	pub id: String,
	/// A plan-local Task ID. An omitted parent places the Task under the Root Task.
	#[serde(default)]
	pub parent: Option<String>,
	pub deliverable: String,
	pub completion_criteria: String,
	#[serde(default)]
	pub topology: Option<Topology>,
	#[serde(default)]
	pub dependencies: Vec<TaskDependency>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDependency {
	pub producer: String,
	pub result: String,
	pub confirmed_by: Confirmation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confirmation {
	Conductor,
	ExitPoint(String),
}

pub fn decode(input: &str) -> Result<TaskPlan, Violation> {
	if input.len() > MAX_DOCUMENT_BYTES {
		return Err(Violation::new(
			Rule::Form,
			"document_size",
			"",
			"Shorten the Task plan to at most 256 KiB of UTF-8 JSON.",
		));
	}
	serde_json::from_str(input)
		.map_err(|error| Violation::new(Rule::Form, "task_plan_document", "", error.to_string()))
}

/// Check containment and dependencies independently. Containment determines
/// when a parent finishes. An output can be confirmed while its producer runs.
pub fn validate(plan: &TaskPlan) -> Vec<Violation> {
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
			if let Confirmation::ExitPoint(point) = &dependency.confirmed_by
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
	violations
}

/// Iterative traversal keeps both the search and returned witness bounded by
/// the document even when Tasks are deeply nested.
fn find_cycle(graph: &[Vec<usize>]) -> Option<Vec<usize>> {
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
