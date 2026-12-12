//! Extract a reusable plan and validate the text written for it.
use super::{Dependency, Input, Playbook, Task, Team};
use crate::topology::{Rule, Violation, task_plan::ActivePlan};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DraftStructure {
	pub tasks: Vec<DraftTask>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DraftTask {
	pub id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parent: Option<String>,
	pub topology: Team,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<Dependency>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftTexts {
	pub description: String,
	#[serde(default)]
	pub inputs: Vec<Input>,
	#[serde(default)]
	pub goal_example: Option<String>,
	pub tasks: Vec<TaskText>,
	pub seats: Vec<SeatText>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskText {
	pub id: String,
	pub deliverable: String,
	pub completion_criteria: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SeatText {
	pub task: String,
	pub seat: String,
	pub why: String,
	pub description: Option<String>,
	pub instruction: Option<String>,
}

/// A Thread without a plan saves its team immediately, without asking a model
/// for text or carrying the team's private explanations into the draft.
pub fn draft_team(topology: &crate::topology::Topology, description: &str) -> Playbook {
	let mut team = Team::for_draft(topology);
	for seat in team.draft_seats() {
		seat.why = "Complete the work assigned to this seat.".into();
		if seat.is_open() {
			seat.description = Some(format!("Choose a {} for this role.", seat.kind.name()));
		}
	}
	team.refresh_draft_participants();
	let description = if description.trim().is_empty() {
		"Complete the team's assigned work."
	} else {
		description
	};
	Playbook {
		description: description.into(),
		inputs: Vec::new(),
		goal_example: None,
		tasks: vec![Task {
			id: "main".into(),
			parent: None,
			deliverable: description.into(),
			completion_criteria: "The Exit Points return the completed work.".into(),
			required_byproducts: Vec::new(),
			topology: team,
			dependencies: Vec::new(),
		}],
	}
}

/// Extract the committed graph without the plan's text, evidence or file paths.
pub fn draft_structure(plan: &ActivePlan) -> Result<DraftStructure, Vec<Violation>> {
	let active: Vec<_> = plan
		.entries
		.values()
		.filter(|entry| entry.retired.is_none())
		.collect();
	if active.is_empty() || active.len() > super::MAX_TASKS {
		return Err(vec![violation(
			"task_count",
			"/tasks".into(),
			"A Playbook needs from one to 32 Tasks.",
		)]);
	}
	let mut tasks = Vec::new();
	let mut violations = Vec::new();
	let live = |id: &str| {
		plan.entries
			.get(id)
			.is_some_and(|entry| entry.retired.is_none())
	};
	for entry in active {
		let task = &entry.task;
		if task.parent.as_deref().is_some_and(|parent| !live(parent)) {
			violations.push(violation(
				"unknown_task_parent",
				format!("/tasks/{}/parent", task.id),
				"The parent must name a current Task.",
			));
		}
		for (index, dependency) in task.dependencies.iter().enumerate() {
			if !live(&dependency.producer) {
				violations.push(violation(
					"unknown_task_producer",
					format!("/tasks/{}/dependencies/{index}/producer", task.id),
					"The producer must name a current Task.",
				));
			}
		}
		let Some(topology) = &task.topology else {
			violations.push(violation(
				"draft_task_without_topology",
				format!("/tasks/{}/topology", task.id),
				"Give the Task a team before saving the plan.",
			));
			continue;
		};
		tasks.push(DraftTask {
			id: task.id.clone(),
			parent: task.parent.clone(),
			topology: Team::for_draft(topology),
			dependencies: task
				.dependencies
				.iter()
				.map(|wait| Dependency {
					producer: wait.producer.clone(),
					result: wait.result.clone(),
					confirmed_by: wait.confirmed_by.clone(),
				})
				.collect(),
		});
	}
	if violations.is_empty() {
		Ok(DraftStructure { tasks })
	} else {
		Err(violations)
	}
}

/// Merge text keyed by the host's Task and seat IDs, and validate the document.
pub fn merge_draft(
	structure: DraftStructure,
	texts: DraftTexts,
) -> Result<Playbook, Vec<Violation>> {
	let mut violations = Vec::new();
	let mut task_texts = HashMap::new();
	for text in texts.tasks {
		let id = text.id.clone();
		if task_texts.insert(id.clone(), text).is_some() {
			violations.push(violation(
				"duplicate_draft_text",
				format!("/tasks/{id}"),
				"Write one text per Task.",
			));
		}
	}
	let mut seat_texts = HashMap::new();
	for text in texts.seats {
		let key = (text.task.clone(), text.seat.clone());
		let path = seat_path(&key.0, &key.1);
		if seat_texts.insert(key, text).is_some() {
			violations.push(violation(
				"duplicate_draft_text",
				path,
				"Write one text per seat.",
			));
		}
	}
	let mut tasks = Vec::new();
	for task in structure.tasks {
		let mut topology = task.topology;
		for seat in topology.draft_seats() {
			if let Some(text) = seat_texts.remove(&(task.id.clone(), seat.id.clone())) {
				seat.why = text.why;
				seat.description = text.description;
				seat.instruction = text.instruction;
			}
		}
		let text = task_texts.remove(&task.id);
		let (deliverable, completion_criteria) = text.map_or_else(
			|| (String::new(), String::new()),
			|text| (text.deliverable, text.completion_criteria),
		);
		topology.refresh_draft_participants();
		tasks.push(Task {
			id: task.id,
			parent: task.parent,
			deliverable,
			completion_criteria,
			required_byproducts: Vec::new(),
			topology,
			dependencies: task.dependencies,
		});
	}
	let mut unknown_tasks: Vec<_> = task_texts.into_keys().collect();
	unknown_tasks.sort();
	for id in unknown_tasks {
		violations.push(violation(
			"unknown_draft_task",
			format!("/tasks/{id}"),
			"Use an existing Task ID.",
		));
	}
	let mut unknown_seats: Vec<_> = seat_texts.into_keys().collect();
	unknown_seats.sort();
	for (task, seat) in unknown_seats {
		violations.push(violation(
			"unknown_draft_seat",
			seat_path(&task, &seat),
			"Use an existing Task and seat ID.",
		));
	}
	let playbook = Playbook {
		description: texts.description,
		inputs: texts.inputs,
		goal_example: texts.goal_example,
		tasks,
	};
	violations.extend(playbook.violations());
	if violations.is_empty() {
		Ok(playbook)
	} else {
		Err(violations)
	}
}

fn seat_path(task: &str, seat: &str) -> String {
	format!("/tasks/{task}/topology/participants/{seat}")
}

fn violation(code: &'static str, path: String, message: &'static str) -> Violation {
	Violation::new(Rule::Form, code, path, message)
}

const COPIED_CHARS: usize = 80;

fn windows(text: &str) -> impl Iterator<Item = &str> {
	text.char_indices()
		.map(|(index, _)| index)
		.zip(
			text.char_indices()
				.map(|(index, _)| index)
				.chain([text.len()])
				.skip(COPIED_CHARS),
		)
		.map(|(start, end)| &text[start..end])
}

/// Reject each field that shares 80 consecutive Unicode scalar values with
/// any one person-written message. A match never spans two messages.
pub fn copied_text<S: AsRef<str>>(
	playbook: &Playbook,
	messages: impl IntoIterator<Item = S>,
) -> Vec<Violation> {
	copied_draft_text(playbook, "", messages)
}

pub fn copied_draft_text<S: AsRef<str>>(
	playbook: &Playbook,
	name: &str,
	messages: impl IntoIterator<Item = S>,
) -> Vec<Violation> {
	copied_fields(playbook, name, messages)
}

impl DraftStructure {
	/// The requester and the plan supply these fields. The Conductor cannot
	/// change them by retrying with different draft text.
	pub fn copied_fields<S: AsRef<str>>(
		&self,
		name: &str,
		messages: impl IntoIterator<Item = S>,
	) -> Vec<Violation> {
		copied_fields(self, name, messages)
	}
}

fn copied_fields<S: AsRef<str>>(
	draft: &impl Serialize,
	name: &str,
	messages: impl IntoIterator<Item = S>,
) -> Vec<Violation> {
	let document = serde_json::to_value(draft).expect("draft fields serialize");
	let mut fields = vec![("/name".to_owned(), name)];
	text_fields(&document, "", &mut fields);
	let mut candidates: HashMap<&str, Vec<usize>> = HashMap::new();
	for (index, (_, field)) in fields.iter().enumerate() {
		for window in windows(field).collect::<HashSet<_>>() {
			candidates.entry(window).or_default().push(index);
		}
	}
	let mut matched = vec![false; fields.len()];
	for message in messages {
		for window in windows(message.as_ref()) {
			if let Some(indices) = candidates.remove(window) {
				for index in indices {
					matched[index] = true;
				}
			}
		}
		if candidates.is_empty() {
			break;
		}
	}
	fields
		.into_iter()
		.zip(matched)
		.filter(|(_, matched)| *matched)
		.map(|((path, _), _)| {
			violation(
				"copied_text",
				path,
				"Rewrite this field in general terms without copying a Thread message.",
			)
		})
		.collect()
}

fn text_fields<'a>(value: &'a Value, path: &str, fields: &mut Vec<(String, &'a str)>) {
	match value {
		Value::String(text) => fields.push((path.into(), text)),
		Value::Array(items) => {
			for (index, item) in items.iter().enumerate() {
				let key = if path == "/tasks" || path.ends_with("/topology/participants") {
					item["id"].as_str().map(str::to_owned)
				} else {
					None
				}
				.unwrap_or_else(|| index.to_string());
				text_fields(item, &format!("{path}/{key}"), fields);
			}
		}
		Value::Object(object) => {
			for (key, value) in object {
				text_fields(
					value,
					&format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
					fields,
				);
			}
		}
		_ => {}
	}
}

#[cfg(test)]
mod tests;
