//! The Playbooks a Thread uses (contract section 3, #1497).
//!
//! The record lives in `threads.playbooks`. A Thread with no Playbook keeps
//! `NULL`; the Tenant Configurator keeps its fixed bare string
//! (`"tenant_configurator"`) instead of this object.
use crate::{playbook::Playbook, registry::EntityRef, topology::Violation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A Thread uses at most three Playbooks.
pub const MAX_ITEMS: usize = 3;

/// How a Thread uses the Playbooks recorded on it. Adapted is the default:
/// the Conductor designs the Task Plan and the Playbooks are reference
/// material. As written keeps the structure and the host runs it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlaybookUse {
	/// The Conductor designs the Task Plan; the Playbooks are reference material.
	#[default]
	Adapted,
	/// The host keeps the Playbook's structure and runs it.
	AsWritten,
}

impl PlaybookUse {
	/// The wire name, as stored in `threads.playbooks.use`.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Adapted => "adapted",
			Self::AsWritten => "as_written",
		}
	}
}

/// The Playbooks one Thread uses: the way (`use`), one to three exact
/// references, and the reasons the host recorded for each departure. A
/// Playbook a person chose at start cannot be replaced later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadPlaybooks {
	/// `adapted` or `as_written` (contract section 3).
	pub r#use: PlaybookUse,
	/// One to three exact Playbook versions.
	pub items: Vec<EntityRef>,
	/// Departure key to the Conductor's reason, recorded from part 2 on.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub reasons: BTreeMap<String, String>,
	/// The standing Duties the person chose where a Playbook leaves one open:
	/// Playbook id, then the [`duty_key`](crate::playbook::duty_key) (#1659).
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub standing_duties: StandingDuties,
}

/// Standing Duties by Playbook id and [`duty_key`](crate::playbook::duty_key).
pub type StandingDuties = BTreeMap<String, BTreeMap<String, Uuid>>;

impl ThreadPlaybooks {
	/// The record of a Thread that runs one Playbook as written.
	pub fn as_written(reference: EntityRef) -> Self {
		Self {
			r#use: PlaybookUse::AsWritten,
			items: vec![reference],
			reasons: BTreeMap::new(),
			standing_duties: BTreeMap::new(),
		}
	}

	/// The record of a Thread whose Conductor adapts the given Playbooks.
	pub fn adapted(items: Vec<EntityRef>) -> Self {
		Self {
			r#use: PlaybookUse::Adapted,
			items,
			reasons: BTreeMap::new(),
			standing_duties: BTreeMap::new(),
		}
	}

	/// The same record with the standing Duties the person chose.
	pub fn choosing(mut self, standing_duties: StandingDuties) -> Self {
		self.standing_duties = standing_duties;
		self
	}

	/// Fill `playbook`, the document of `reference`, with the standing Duties
	/// chosen for it.
	pub fn fill(
		&self,
		reference: &EntityRef,
		playbook: &mut Playbook,
	) -> Result<(), Vec<Violation>> {
		match self.standing_duties.get(&reference.id) {
			Some(chosen) => playbook.choose_duties(chosen),
			None => Ok(()),
		}
	}

	/// The one reference an as-written Thread runs, when the record is
	/// exactly that. An adapted record, or one with several items, is `None`.
	pub fn as_written_item(&self) -> Option<&EntityRef> {
		match (self.r#use, self.items.as_slice()) {
			(PlaybookUse::AsWritten, [item]) => Some(item),
			_ => None,
		}
	}
}

/// The Playbook projection shared by the Task Plan and the Kanban card.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct PlaybookView {
	pub r#use: PlaybookUse,
	pub items: Vec<PlaybookItem>,
	pub departures: Vec<crate::playbook::Departure>,
	pub seat_filled: Vec<FilledSeat>,
	pub tasks: Vec<PendingTask>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct PlaybookItem {
	#[serde(flatten)]
	pub reference: EntityRef,
	pub name: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FilledSeat {
	pub key: String,
	pub playbook: EntityRef,
	pub description: String,
	pub seat: SeatAssignment,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SeatAssignment {
	pub kind: crate::topology::ParticipantKind,
	pub r#ref: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct PendingTask {
	pub playbook: EntityRef,
	pub task: String,
	pub status: PendingTaskStatus,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PendingTaskStatus {
	NotStarted,
	LeftOut,
}
