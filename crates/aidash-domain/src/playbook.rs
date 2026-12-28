//! The Playbook document: a reusable way of working that the Conductor adapts
//! or the host runs as written (#1497, ADR 0205).
//!
//! The module is pure. It reads no Registry, no database and no clock: the
//! document's own limits and the existing Topology checks are everything it
//! knows. A Playbook is a Registry definition of kind [`KIND`], and this module
//! is the whole contract of its `config`.
mod authoring;
mod departures;
mod form;
mod publication;
mod team;
mod validation;

pub use authoring::*;
pub use departures::*;
pub use team::Team;

use crate::registry::EntityRef;
use crate::topology::{
	DocumentDuty, Rule, Topology, Violation,
	task_plan::{PlannedTask, TaskDependency, TaskPlan},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The Registry kind a Playbook is stored under. `playbook` replaces the
/// former saved-Topology kind `topology` (contract section 2).
pub const KIND: &str = "playbook";

/// The whole document may not exceed 1 MiB of UTF-8 JSON. `decode` measures
/// bytes before it parses, so an oversized document is refused cheaply.
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// A Playbook holds 1 to 32 Tasks (contract section 1).
pub const MAX_TASKS: usize = 32;

/// A Playbook declares at most 16 inputs (contract section 1).
pub const MAX_INPUTS: usize = 16;

/// `description` is 1 to 4,000 characters (contract section 1).
pub const MAX_DESCRIPTION_CHARS: usize = 4000;

/// `goal_example` is optional and at most 4,000 characters (contract section 1).
pub const MAX_GOAL_EXAMPLE_CHARS: usize = 4000;

/// An input `name` is 1 to 64 characters (contract section 1).
pub const MAX_INPUT_NAME_CHARS: usize = 64;

/// An input `description` is 1 to 500 characters (contract section 1).
pub const MAX_INPUT_DESCRIPTION_CHARS: usize = 500;

/// A seat `description` is 1 to 500 characters (contract section 1).
pub const MAX_SEAT_DESCRIPTION_CHARS: usize = 500;

/// A seat `why` is 1 to 500 characters, as on a Participant today.
pub const MAX_SEAT_WHY_CHARS: usize = 500;

/// A seat `instruction` is optional and at most 2,000 characters.
pub const MAX_SEAT_INSTRUCTION_CHARS: usize = 2000;

/// The key of a Task's Duty in the choices of whoever uses the Playbook:
/// `task/duty`, each written as a JSON Pointer token (`~` as `~0`, `/` as `~1`)
/// so that no two pairs share a key.
pub fn duty_key(task: &str, duty: &str) -> String {
	let token = |id: &str| id.replace('~', "~0").replace('/', "~1");
	format!("{}/{}", token(task), token(duty))
}

/// One declared input of the Playbook: what the requester must supply for the
/// work to start. At most 16, each named in 1 to 64 characters and described
/// in 1 to 500 (contract section 1).
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Input {
	/// The name the requester's value is known by, 1 to 64 characters and
	/// unique enough for the Goal to name it.
	#[schemars(length(min = 1, max = 64))]
	pub name: String,
	/// What the requester must supply for this input, in 1 to 500 characters.
	#[schemars(length(min = 1, max = 500))]
	pub description: String,
}

/// What kind of participant may sit on a seat. The Playbook names the kind so
/// that the Conductor can pick a fitting approved definition; `any` means
/// Agent or External Agent and is allowed only on an Open Seat.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeatKind {
	/// An approved Agent, the ordinary kind of seat.
	Agent,
	/// An approved External Agent, such as Claude Code, Codex or Antigravity.
	ExternalAgent,
	/// Either an Agent or an External Agent. Only an Open Seat may say this,
	/// because a recommendation must name which kind it recommends.
	Any,
	/// A person of the requester's Node. A published seat must stay open.
	Person,
	/// Another Node. A published seat must stay open.
	Node,
}

impl SeatKind {
	/// The wire name, used in violation messages.
	pub fn name(self) -> &'static str {
		match self {
			Self::Agent => "agent",
			Self::ExternalAgent => "external_agent",
			Self::Any => "any",
			Self::Person => "person",
			Self::Node => "node",
		}
	}
}

/// The ACP harness an External Agent seat may name (contract section 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
	/// Claude Code.
	ClaudeCode,
	/// Codex.
	Codex,
	/// Antigravity.
	Antigravity,
}

/// One place in a Task's team. A seat is either filled by a recommended
/// definition (`ref`) or an Open Seat that the Conductor fills from the Agents
/// approved in the Tenant. In both cases it states the kind it wants, why it
/// exists, and optionally what whoever sits there must do.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Seat {
	/// Identifies the seat inside its Task's team; the team's Threads
	/// name it exactly as a Participant `id` is named today.
	pub id: String,
	/// What may sit here. `any` is an Open Seat that accepts an Agent or an
	/// External Agent.
	pub kind: SeatKind,
	/// The recommended Agent or External Agent as `id` or `id@version`; for a
	/// person its subject, and for a Node its address. Absent makes the seat
	/// open, and an Open Seat must say what it does in `description`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub r#ref: Option<String>,
	/// The Agent to ask at the recommended Node, as written in the Topology.
	/// Omit this when asking the Node to choose, or when the seat is open.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub agent: Option<String>,
	/// The ACP harness, only on an `external_agent` seat or an `any` Open Seat.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub harness: Option<Harness>,
	/// What the seat does, written so that someone can pick an Agent for it.
	/// Required when `ref` is absent, optional otherwise, 1 to 500 characters.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub description: Option<String>,
	/// Why the seat exists in this team, in 1 to 500 characters.
	#[schemars(length(min = 1, max = 500))]
	pub why: String,
	/// The model to use when the recommended Agent's definition leaves it unset
	/// (ADR 0192). As on a Participant, it is refused on every other kind.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	/// The work instruction for whoever sits there, at most 2,000 characters.
	/// It is not part of the resulting team; see [`Playbook::seat_instructions`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub instruction: Option<String>,
}

impl Seat {
	/// An Open Seat recommends no definition: the Conductor fills it. A
	/// Playbook with an Open Seat cannot be used as written.
	pub fn is_open(&self) -> bool {
		self.r#ref.is_none()
	}
}

/// One Task of the Playbook. It has the fields of a
/// [`PlannedTask`](crate::topology::task_plan::PlannedTask) except the ones a
/// Playbook refuses: `approvals`, and `version` inside a dependency. Its
/// `topology` holds seats instead of Participants.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Task {
	/// The Task's ID. A Task Plan that keeps this Task uses the same ID with
	/// one Playbook, or `<playbook id>.<task id>` (contract section 3).
	pub id: String,
	/// The plan-local parent Task, or absent for a Task under the Root Task.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub parent: Option<String>,
	/// What the Task returns.
	pub deliverable: String,
	/// When the Task is done.
	pub completion_criteria: String,
	/// By-products the Task must leave in its Node Drive folder.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub required_byproducts: Vec<String>,
	/// The Task's team, written as a Topology whose participants are seats.
	pub topology: Team,
	/// Results this Task waits for. A Playbook declares no exact version: the
	/// host fills the confirmed version when it commits the Task.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<Dependency>,
}

impl Task {
	/// The seats of this Task's team, in document order.
	pub fn seats(&self) -> &[Seat] {
		self.topology.seats()
	}
}

/// A result one Task needs from another Task of the same Playbook. The
/// `version` a Task Plan carries is refused here, because the host fills it
/// from the confirmed record when it runs the Playbook.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
	/// The Task of this Playbook that produces the result.
	pub producer: String,
	/// The result this Task waits for.
	pub result: String,
	/// Who confirms the result: the Conductor, or an Exit Point of the producer.
	pub confirmed_by: crate::topology::task_plan::Confirmation,
}

/// The Playbook document. Its `description` is what the Conductor's search
/// matches; its Tasks are the way of working, each with its own team.
///
/// Every limit of contract section 1 that a field alone cannot enforce is
/// checked by [`Playbook::violations`], which a caller must run before the
/// document is stored, published or used.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Playbook {
	/// When the Playbook suits and how the work goes, 1 to 4,000 characters.
	#[schemars(length(min = 1, max = 4000))]
	pub description: String,
	/// What the requester must supply, at most 16.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[schemars(length(max = 16))]
	pub inputs: Vec<Input>,
	/// An example Goal, optional and at most 4,000 characters.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_example: Option<String>,
	/// The Tasks of the way of working, 1 to 32.
	#[schemars(length(min = 1, max = 32))]
	pub tasks: Vec<Task>,
}

impl Playbook {
	/// Enforce the 1 MiB limit before parsing, then decode the closed wire
	/// format. Unknown fields are refused everywhere. The remaining rules are
	/// [`Playbook::violations`], which needs a decoded document.
	pub fn decode(input: &str) -> Result<Playbook, Vec<Violation>> {
		if input.len() > MAX_DOCUMENT_BYTES {
			return Err(vec![Violation::new(
				Rule::Form,
				"document_size",
				"",
				"Shorten the Playbook document to at most 1 MiB of UTF-8 JSON.",
			)]);
		}
		serde_json::from_str(input).map_err(|error| form::errors(input, error))
	}

	/// Every rule of contract section 1 that the decoded document can break:
	/// the document and seat limits, Task IDs, parents and producers, cycles,
	/// the Work Queue declarations a Playbook refuses, and each Task's team
	/// through the existing Topology checks with every seat as a placeholder
	/// Participant. Violation paths are JSON Pointers under the Task's own ID.
	pub fn violations(&self) -> Vec<Violation> {
		let mut out = validation::document(self);
		validation::seats(self, &mut out);
		validation::teams(self, &mut out);
		validation::graph(self, &mut out);
		out
	}

	/// The seats a user of this Playbook must fill, as `(task id, seat id)`, in
	/// document order. A Playbook with any of them cannot be used as written.
	pub fn open_seats(&self) -> Vec<(String, String)> {
		self.tasks
			.iter()
			.flat_map(|task| {
				task.seats()
					.iter()
					.filter(|seat| seat.is_open())
					.map(move |seat| (task.id.clone(), seat.id.clone()))
			})
			.collect()
	}

	/// The standing Duties a user of this Playbook must choose, as `(task id,
	/// duty id)`, in document order. A Playbook with any of them cannot be used
	/// as written until they are chosen.
	pub fn open_duties(&self) -> Vec<(String, String)> {
		self.tasks
			.iter()
			.flat_map(|task| {
				task.topology
					.duties()
					.iter()
					.filter(|duty| duty.is_open())
					.map(move |duty| (task.id.clone(), duty.id().to_owned()))
			})
			.collect()
	}

	/// Fill the open standing Duties with what the user chose, keyed by
	/// [`duty_key`]. A choice for a Duty the Playbook names itself, or does not
	/// have, is refused: a filled one is used as it is.
	pub fn choose_duties(&mut self, chosen: &BTreeMap<String, Uuid>) -> Result<(), Vec<Violation>> {
		let mut left: BTreeMap<&str, Uuid> = chosen
			.iter()
			.map(|(key, duty)| (key.as_str(), *duty))
			.collect();
		for task in &mut self.tasks {
			let id = task.id.clone();
			for written in task.topology.duties_mut() {
				let key = duty_key(&id, written.id());
				if let DocumentDuty::Standing {
					duty: duty @ None, ..
				} = written
				{
					*duty = left.remove(key.as_str());
				}
			}
		}
		if left.is_empty() {
			return Ok(());
		}
		Err(left
			.into_keys()
			.map(|key| {
				Violation::new(
					Rule::NamedEntities,
					"no_open_standing_duty",
					format!("/standing_duties/{key}"),
					"The Playbook leaves no standing Duty open under this key.",
				)
			})
			.collect())
	}

	/// The work instruction of each seat of one Task, keyed by seat id. Only
	/// seats that carry an instruction appear. The host gives an instruction to
	/// whoever sits there with the first work that seat receives.
	pub fn seat_instructions(&self, task: &str) -> BTreeMap<String, String> {
		self.tasks
			.iter()
			.find(|candidate| candidate.id == task)
			.map(|task| {
				task.seats()
					.iter()
					.filter_map(|seat| {
						seat.instruction
							.as_ref()
							.map(|instruction| (seat.id.clone(), instruction.clone()))
					})
					.collect()
			})
			.unwrap_or_default()
	}

	/// The Tasks as a [`TaskPlan`] with real Participants. A seat keeps its
	/// `id`, `why` and `model`; its `description`, `instruction` and `harness`
	/// stay outside the team. A seat `ref` without `@version` is copied as
	/// written and resolved by the apply path. One violation per Open Seat is
	/// returned, because a Playbook with an Open Seat cannot be filled by the
	/// host alone.
	pub fn task_plan(&self) -> Result<TaskPlan, Vec<Violation>> {
		let mut open = Vec::new();
		let mut tasks = Vec::with_capacity(self.tasks.len());
		for task in &self.tasks {
			let mut participants = Vec::with_capacity(task.seats().len());
			for seat in task.seats() {
				match seat.participant() {
					Some(participant) => participants.push(participant),
					None => open.push(Violation::new(
						Rule::Form,
						"open_seat",
						format!("/tasks/{}/topology/participants/{}", task.id, seat.id),
						"Fill this Open Seat with a recommended Agent before using the Playbook as written.",
					)),
				}
			}
			open.extend(
				task.topology
					.duties()
					.iter()
					.filter(|duty| duty.is_open())
					.map(|duty| {
						Violation::new(
							Rule::Form,
							"open_standing_duty",
							format!("/tasks/{}/topology/duties/{}", task.id, duty.id()),
							"Choose the standing Duty before using the Playbook as written.",
						)
					}),
			);
			tasks.push(PlannedTask {
				id: task.id.clone(),
				parent: task.parent.clone(),
				deliverable: task.deliverable.clone(),
				completion_criteria: task.completion_criteria.clone(),
				required_byproducts: task.required_byproducts.clone(),
				approvals: Vec::new(),
				topology: Some(task.topology.topology_with(participants)),
				dependencies: task.dependencies.iter().map(wait).collect(),
				fold_verification: None,
			});
		}
		if open.is_empty() {
			Ok(TaskPlan { tasks })
		} else {
			Err(open)
		}
	}

	/// The team to hand to the saved-Topology path when the Playbook is one
	/// Task, has no parent and no dependencies, and no Open Seat. `None`
	/// otherwise: the caller then commits a Task Plan Task by Task.
	pub fn single_topology(&self) -> Option<Topology> {
		let [task] = self.tasks.as_slice() else {
			return None;
		};
		if task.parent.is_some()
			|| !task.dependencies.is_empty()
			|| !self.open_seats().is_empty()
			|| !self.open_duties().is_empty()
		{
			return None;
		}
		let participants = task.seats().iter().filter_map(Seat::participant).collect();
		Some(task.topology.topology_with(participants))
	}

	/// Carry an existing saved Topology over as a one-Task Playbook, which is
	/// what a saved Topology becomes (contract section 2). The Task is `main`
	/// and its `description` is the argument, or the Topology's own
	/// `why_entry_exit` when the argument is blank. Each Participant becomes a
	/// filled seat. A saved Work Queue source is dropped: a Playbook stores the
	/// queue declaration, and whoever starts the Thread supplies the items.
	pub fn from_topology(topology: &Topology, description: &str) -> Playbook {
		let description = if description.trim().is_empty() {
			topology.why_entry_exit.clone()
		} else {
			description.to_owned()
		};
		Playbook {
			description: description.chars().take(MAX_DESCRIPTION_CHARS).collect(),
			inputs: Vec::new(),
			goal_example: None,
			tasks: vec![Task {
				id: "main".into(),
				parent: None,
				deliverable: description,
				completion_criteria: topology.why_entry_exit.clone(),
				required_byproducts: Vec::new(),
				topology: Team::from_topology(topology),
				dependencies: Vec::new(),
			}],
		}
	}

	/// Everything contract section 6 refuses to publish, each naming its Task
	/// or seat. It starts from [`Playbook::violations`] so that a document that
	/// is not valid at all is refused with every reason. A person or Node seat
	/// must be open, because the installing Tenant fills it. Each `agent` seat's
	/// recommendation must be a Built-in Agent or one of the declared
	/// dependencies; a seat may name no Secret, which the closed seat contract
	/// already guarantees.
	pub fn publication_violations(
		&self,
		built_in: impl Fn(&str) -> bool,
		dependencies: &[EntityRef],
	) -> Vec<Violation> {
		publication::violations(self, &built_in, dependencies)
	}
}

fn wait(dependency: &Dependency) -> TaskDependency {
	TaskDependency {
		producer: dependency.producer.clone(),
		result: dependency.result.clone(),
		confirmed_by: dependency.confirmed_by.clone(),
		version: None,
		consumed_deliverables: vec![],
	}
}

#[cfg(test)]
mod tests;
