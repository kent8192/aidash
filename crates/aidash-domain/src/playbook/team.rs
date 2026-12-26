//! A Task's team: a Topology whose `participants` are seats.
//!
//! The rest of the document is read by the existing [`Topology`] type, so a
//! field added there reaches a Playbook without being copied here. The seats
//! are replaced by placeholder Participants only inside this module, for the
//! existing checks and for the [`TaskPlan`](crate::topology::task_plan::TaskPlan)
//! a caller builds; a placeholder never leaves [`crate::playbook`].
use super::Seat;
use crate::topology::{
	ALL_PARTICIPANTS, DocumentDuty, MAX_ROUNDS_LIMIT, Participant, Rule, Support, Topology,
	Violation,
};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::borrow::Cow;

/// Every kind of Participant and the widest rounds ceiling a
/// person may set. A Playbook is written once and used by other Tenants, so
/// its own checks must not depend on the Tenant that happens to check it: the
/// apply path rechecks the rounds ceiling against the current Tenant.
const SUPPORT: Support<'static> = Support {
	participants: ALL_PARTICIPANTS.participants,
	max_rounds: MAX_ROUNDS_LIMIT,
	open_duties: true,
};

/// A declaration a Playbook refuses while it decodes, remembered so that
/// [`crate::playbook::Playbook::violations`] can report it under the Task that
/// carries it. It is dropped from the stored document so that the rest can be
/// read by the existing Topology type.
#[derive(Clone, Debug)]
struct Refusal {
	path: String,
	code: &'static str,
	message: String,
}

/// One Task's team. It deserializes as a Topology, with `participants` read as
/// [`Seat`]s, and serializes back with the seats in place of the Participants.
/// The Placeholder Participants the Topology checks need never leave this
/// module.
#[derive(Clone, Debug)]
pub struct Team {
	seats: Vec<Seat>,
	placeholders: Topology,
	refused: Vec<Refusal>,
}

impl Team {
	/// The seats as written, in document order.
	pub fn seats(&self) -> &[Seat] {
		&self.seats
	}

	/// The Duties the team works with, as written.
	pub fn duties(&self) -> &[DocumentDuty] {
		&self.placeholders.duties
	}

	pub(super) fn duties_mut(&mut self) -> &mut [DocumentDuty] {
		&mut self.placeholders.duties
	}

	/// The rest of the document with a placeholder Participant for each seat.
	/// Only this module and the Task Plan builder read it.
	pub(super) fn placeholders(&self) -> &Topology {
		&self.placeholders
	}

	/// The same document with the given real Participants, which is what the
	/// Task Plan and the saved-Topology path hand to the host.
	pub(super) fn topology_with(&self, participants: Vec<Participant>) -> Topology {
		let mut topology = self.placeholders.clone();
		topology.participants = participants;
		topology
	}

	/// Read a saved Topology as a team. Every Participant becomes a filled
	/// seat. A Work Queue `source` is dropped and page selectors are parameterized
	/// because a Playbook stores reusable declarations only.
	pub(super) fn from_topology(topology: &Topology) -> Team {
		let seats = topology.participants.iter().map(seat).collect();
		let mut placeholders = topology.clone();
		for entry in &mut placeholders.load_balancing {
			entry.source = None;
			for req in &mut entry.evidence_requirements {
				use crate::topology::EvidenceRequirement::{IndependentReading, PageImage};
				if let PageImage { source, .. } | IndependentReading { source, .. } = req {
					*source = crate::topology::EvidenceSource::Input;
				}
			}
		}
		Team {
			seats,
			placeholders,
			refused: Vec::new(),
		}
	}

	pub(super) fn for_draft(topology: &Topology) -> Team {
		let mut team = Self::from_topology(topology);
		for seat in &mut team.seats {
			seat.r#ref = match seat.kind {
				super::SeatKind::Agent | super::SeatKind::ExternalAgent => {
					seat.r#ref.as_deref().map(reference_id).map(str::to_owned)
				}
				_ => None,
			};
			seat.agent = None;
			seat.why.clear();
			seat.model = None;
		}
		let clean = &mut team.placeholders;
		for thread in &mut clean.threads {
			thread.why = "These seats exchange work or notes.".into();
		}
		clean.why_entry_exit = "The Entry Points start work and the Exit Points return it.".into();
		for queue in &mut clean.load_balancing {
			queue.why = "Process the supplied work items.".into();
			queue.completion_criteria = "Each item meets the Task's completion criteria.".into();
		}
		// A standing Duty belongs to the person whose work this was; whoever uses
		// the Playbook chooses their own.
		for written in &mut clean.duties {
			if let DocumentDuty::Standing {
				why,
				duty,
				description,
				..
			} = written
			{
				*duty = None;
				description.get_or_insert_with(|| why.clone());
			}
		}
		team.refresh_draft_participants();
		team
	}

	pub(super) fn draft_seats(&mut self) -> &mut [Seat] {
		&mut self.seats
	}

	pub(super) fn refresh_draft_participants(&mut self) {
		self.placeholders.participants = self.seats.iter().map(placeholder).collect();
	}

	/// The existing Topology checks, run on the placeholder team. A violation
	/// path is relative to the team; the Playbook prefixes it with its Task.
	pub(super) fn violations(&self) -> Vec<Violation> {
		crate::topology::validate(&self.placeholders, &SUPPORT)
	}

	/// The Work Queue declarations a Playbook refuses, under the Task that
	/// carries them: no `source` (the requester supplies items at start) and no
	/// person-owned concurrency ceiling.
	pub(super) fn refusals(&self, task: &str) -> Vec<Violation> {
		self.refused
			.iter()
			.map(|refusal| {
				Violation::new(
					Rule::WorkQueues,
					refusal.code,
					format!("/tasks/{task}/topology{}", refusal.path),
					refusal.message.clone(),
				)
			})
			.collect()
	}
}

impl<'de> Deserialize<'de> for Team {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		use serde::de::Error as _;
		let value = Value::deserialize(deserializer)?;
		let mut object = value
			.as_object()
			.cloned()
			.ok_or_else(|| D::Error::custom("a Task's topology is a JSON object"))?;
		let seats: Vec<Seat> = object
			.remove("participants")
			.ok_or_else(|| D::Error::missing_field("participants"))
			.and_then(|participants| {
				serde_json::from_value(participants)
					.map_err(|error| D::Error::custom(format!("participants are seats: {error}")))
			})?;
		let refused = refusals(&object);
		let document = without_refused(object, &seats);
		let placeholders: Topology = serde_json::from_value(document).map_err(|error| {
			D::Error::custom(format!(
				"the rest of a Task's topology is a Topology: {error}"
			))
		})?;
		Ok(Team {
			seats,
			placeholders,
			refused,
		})
	}
}

impl Serialize for Team {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		let mut value = serde_json::to_value(&self.placeholders).map_err(|error| {
			serde::ser::Error::custom(format!("serialize a Task's team: {error}"))
		})?;
		let seats = serde_json::to_value(&self.seats)
			.map_err(|error| serde::ser::Error::custom(format!("serialize the seats: {error}")))?;
		if let Some(object) = value.as_object_mut() {
			object.insert("participants".into(), seats);
		}
		value.serialize(serializer)
	}
}

impl JsonSchema for Team {
	fn schema_name() -> Cow<'static, str> {
		"PlaybookTeam".into()
	}

	fn json_schema(generator: &mut SchemaGenerator) -> Schema {
		// Start from the Topology's own schema so that a field added there
		// reaches a Playbook's schema without a second list of fields.
		let mut root = Topology::json_schema(generator);
		let participants = serde_json::to_value(generator.subschema_for::<Vec<Seat>>())
			.expect("a Vec<Seat> schema serializes");
		let object = root
			.as_object_mut()
			.expect("a root schema is a JSON object");
		object.insert("title".into(), "PlaybookTeam".into());
		if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
			properties.insert("participants".into(), participants);
		}
		root
	}
}

/// The declarations contract section 6 refuses inside a team, in document
/// order, with their paths under the team.
fn refusals(object: &Map<String, Value>) -> Vec<Refusal> {
	let mut refused = Vec::new();
	let entries = object
		.get("load_balancing")
		.and_then(Value::as_array)
		.into_iter()
		.flatten();
	for (index, entry) in entries.enumerate() {
		let Some(fields) = entry.as_object() else {
			continue;
		};
		if fields.contains_key("source") {
			refused.push(Refusal {
				path: format!("/load_balancing/{index}/source"),
				code: "playbook_queue_source",
				message: "A Playbook declares no Work Queue source: whoever starts the Thread supplies the items.".into(),
			});
		}
		let scaling = fields.get("scaling").and_then(Value::as_object);
		for field in ["max_concurrency", "why_limit"] {
			if scaling.is_some_and(|scaling| scaling.contains_key(field)) {
				refused.push(Refusal {
					path: format!("/load_balancing/{index}/scaling/{field}"),
					code: "person_sets_max_concurrency",
					message: "A person sets max_concurrency through the queue limit control; omit it from the Playbook document.".into(),
				});
			}
		}
	}
	refused
}

/// The team without the refused declarations and with each seat written as a
/// placeholder Participant, so that the existing Topology type can read it.
fn without_refused(mut object: Map<String, Value>, seats: &[Seat]) -> Value {
	if let Some(entries) = object
		.get_mut("load_balancing")
		.and_then(Value::as_array_mut)
	{
		for entry in entries {
			let Some(fields) = entry.as_object_mut() else {
				continue;
			};
			fields.remove("source");
			if let Some(scaling) = fields.get_mut("scaling").and_then(Value::as_object_mut) {
				scaling.remove("max_concurrency");
				scaling.remove("why_limit");
			}
		}
	}
	let placeholders = seats
		.iter()
		.map(|seat| {
			serde_json::to_value(placeholder(seat))
				.expect("a placeholder Participant serializes as JSON")
		})
		.collect();
	object.insert("participants".into(), Value::Array(placeholders));
	Value::Object(object)
}

/// The Participant a seat stands for while the existing checks run. An `any`
/// seat is checked as an Agent. A seat without a recommendation borrows its
/// own ID, which the checks only use to reference the seat.
fn placeholder(seat: &Seat) -> Participant {
	let reference = seat.r#ref.clone().unwrap_or_else(|| seat.id.clone());
	let model = seat.model.clone();
	let id = seat.id.clone();
	let why = seat.why.clone();
	match seat.kind {
		super::SeatKind::Agent | super::SeatKind::Any => Participant::Agent {
			agent: reference,
			id,
			why,
			model,
		},
		super::SeatKind::ExternalAgent => Participant::ExternalAgent {
			external_agent: reference,
			id,
			why,
			model,
		},
		super::SeatKind::Person => Participant::Person {
			person: reference,
			id,
			why,
			model,
		},
		super::SeatKind::Node => Participant::Node {
			node: reference,
			agent: seat.agent.clone(),
			id,
			why,
			model,
		},
	}
}

impl Seat {
	/// The real Participant this seat stands for, or `None` when the seat is
	/// open. The `@version` of a recommendation is copied as written: the apply
	/// path resolves it.
	pub(super) fn participant(&self) -> Option<Participant> {
		let reference = self.r#ref.clone()?;
		let id = self.id.clone();
		let why = self.why.clone();
		let model = self.model.clone();
		Some(match self.kind {
			super::SeatKind::Agent | super::SeatKind::Any => Participant::Agent {
				agent: reference,
				id,
				why,
				model,
			},
			super::SeatKind::ExternalAgent => Participant::ExternalAgent {
				external_agent: reference,
				id,
				why,
				model,
			},
			super::SeatKind::Person => Participant::Person {
				person: reference,
				id,
				why,
				model,
			},
			super::SeatKind::Node => Participant::Node {
				node: reference,
				agent: self.agent.clone(),
				id,
				why,
				model,
			},
		})
	}
}

/// A saved Topology's Participant as a filled seat.
fn seat(participant: &Participant) -> Seat {
	let (kind, reference) = match participant {
		Participant::Agent { agent, .. } => (super::SeatKind::Agent, agent),
		Participant::ExternalAgent { external_agent, .. } => {
			(super::SeatKind::ExternalAgent, external_agent)
		}
		Participant::Person { person, .. } => (super::SeatKind::Person, person),
		Participant::Node { node, .. } => (super::SeatKind::Node, node),
	};
	Seat {
		id: participant.id().into(),
		kind,
		r#ref: Some(reference.clone()),
		agent: match participant {
			Participant::Node { agent, .. } => agent.clone(),
			_ => None,
		},
		harness: None,
		description: None,
		why: participant.why().into(),
		model: participant.model().map(str::to_owned),
		instruction: None,
	}
}

/// The ID part of a recommendation written as `id` or `id@version`. A saved
/// Topology's Agent reference uses the same form.
pub(super) fn reference_id(reference: &str) -> &str {
	reference.split('@').next().unwrap_or(reference)
}
