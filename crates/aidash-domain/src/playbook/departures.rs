//! What the Conductor changed against the Playbooks it was given
//! (contract section 4).
//!
//! The host owns this comparison: both documents are with it, so a seat that
//! was dropped cannot go unseen. The Conductor supplies only a reason for each
//! change, and a change without a reason is refused by the apply path. Filling
//! an Open Seat is not a change and is reported apart.
use super::team::reference_id;
use super::{Playbook, Seat, SeatKind, Task};
use crate::registry::EntityRef;
use crate::topology::task_plan::{ActivePlan, Confirmation, PlannedTask};
use crate::topology::{DocumentDuty, Participant, ParticipantKind, Rule, Topology, Violation};
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// One place where the Task Plan departs from a Playbook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Departure {
	/// The stable key of the change, such as `seat_replaced:write/writer`. The
	/// Conductor's reason and the stored record are keyed by it.
	pub key: String,
	/// The Playbook the change belongs to, with the version the Thread uses.
	pub playbook: EntityRef,
	/// What changed, in one short sentence.
	pub description: String,
	/// The Conductor's reason, 1 to 500 characters, when one is stored. A
	/// change without a reason is refused by the apply path.
	#[serde(default)]
	pub reason: Option<String>,
}

/// An Open Seat that the Task Plan filled. Filling one is not a departure, so
/// it needs no reason; it is reported so that the Card can say who was chosen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SeatFilled {
	/// `seat_filled:<task>/<seat>`.
	pub key: String,
	/// The Playbook whose Open Seat this was.
	pub playbook: EntityRef,
	/// What was filled, in one short sentence.
	pub description: String,
	/// The Agent, External Agent, person or Node chosen, as written on the
	/// resulting Participant.
	pub definition: String,
	/// Kept with the definition so the Card need not look up a plan entry.
	#[serde(skip)]
	pub kind: ParticipantKind,
}

/// The host-derived changes and the filled Open Seats, in a deterministic
/// order: the `left_as_written` change first, then the plan's Tasks in ID
/// order, then the Playbook Tasks that were removed in document
/// order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DepartureReport {
	/// Every change, each with the reason stored for its key when there is one.
	pub departures: Vec<Departure>,
	/// The Open Seats the plan filled, which are not departures and need no
	/// reason.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub seat_filled: Vec<SeatFilled>,
}

impl DepartureReport {
	/// The keys this report asks for a reason for: every departure. A filled
	/// Open Seat is not among them.
	pub fn keys(&self) -> impl Iterator<Item = &str> {
		self.departures
			.iter()
			.map(|departure| departure.key.as_str())
	}

	/// Pinned topology_apply@1.0.0 has no departure_reasons field. Its
	/// document already requires a fresh why on every edited unit.
	pub fn use_legacy_whys(&mut self, previous: Option<&Topology>, team: &Topology) {
		let changed = crate::topology::team::changed_whys(previous, team);
		let structure = changed
			.iter()
			.find(|(path, _)| !path.starts_with("participants/"))
			.map(|(_, why)| why);
		for departure in &mut self.departures {
			if departure.reason.is_some() {
				continue;
			}
			// A removed seat has no new participant. Use the rationale for
			// the corresponding change of links or entry points.
			departure.reason = match departure.key.split_once('/') {
				Some((key, seat))
					if key.starts_with("seat_added:") || key.starts_with("seat_replaced:") =>
				{
					changed.get(&format!("participants/{seat}")).cloned()
				}
				_ => structure.cloned(),
			};
		}
	}

	/// Keep reasons only for changes the host found. An invalid change
	/// prevents the whole apply, including all reason updates.
	pub fn checked_reasons(self) -> Result<BTreeMap<String, String>, Vec<Violation>> {
		let mut stored = BTreeMap::new();
		let mut errors = Vec::new();
		for departure in self.departures {
			let key = departure.key;
			if let Some(reason) = departure
				.reason
				.filter(|r| !r.trim().is_empty() && r.chars().count() <= 500)
			{
				stored.insert(key, reason);
			} else {
				errors.push(Violation::new(
					Rule::Form,
					"departure_reason_required",
					format!("/departure_reasons/{key}"),
					format!("Give a reason of 1 to 500 characters for the change {key}."),
				));
			}
		}
		if errors.is_empty() {
			Ok(stored)
		} else {
			Err(errors)
		}
	}
}

/// Compare the Playbooks with the Task Plan as it stands.
///
/// `declared` holds the keys the Conductor itself declared in this apply: the
/// `task_removed:<playbook id>.<task id>` of a Playbook Task that will not run,
/// and `left_as_written` when it takes over a Thread that was running as
/// written. `reasons` is the stored key-to-reason map, and each change picks
/// its reason from it; a missing reason is left for the apply path to refuse.
/// A Task of the plan matches a Task of a Playbook by the rule of contract
/// section 3: the same ID with one Playbook, or `<playbook id>.<task id>` with
/// any number. A retired entry supplies its own removal reason.
pub fn departures(
	playbooks: &[(EntityRef, Playbook)],
	plan: &ActivePlan,
	declared: &BTreeSet<String>,
	reasons: &BTreeMap<String, String>,
) -> DepartureReport {
	let mut report = DepartureReport::default();
	let Some((first, _)) = playbooks.first() else {
		return report;
	};
	if let [(reference, _)] = playbooks
		&& declared.contains("left_as_written")
	{
		record_takeover(&mut report, reference, reasons);
	}

	let mut kept = BTreeSet::new();
	let mut retired = BTreeMap::new();
	for (plan_id, entry) in &plan.entries {
		if let Some(reason) = &entry.retired {
			if let Some(location) = locate(playbooks, plan_id) {
				retired.insert(location, reason.trim());
			}
			continue;
		}
		let Some((index, task_index)) = locate(playbooks, plan_id) else {
			push(
				&mut report,
				first,
				reasons,
				format!("task_added:{plan_id}"),
				format!("The plan adds Task {plan_id}, which no Playbook Task names."),
			);
			continue;
		};
		kept.insert((index, task_index));
		let (reference, playbook) = &playbooks[index];
		let written = &playbook.tasks[task_index];
		if changed(reference, &entry.task, written) {
			push(
				&mut report,
				reference,
				reasons,
				format!("task_changed:{plan_id}"),
				format!(
					"Task {plan_id} changes its deliverable, completion criteria, parent or dependencies."
				),
			);
		}
		team_departures(
			&mut report,
			reference,
			plan_id,
			entry.task.topology.as_ref(),
			written,
			reasons,
		);
	}

	for (index, (reference, playbook)) in playbooks.iter().enumerate() {
		for (task_index, task) in playbook.tasks.iter().enumerate() {
			if kept.contains(&(index, task_index)) {
				continue;
			}
			let key = format!("task_removed:{}.{}", reference.id, task.id);
			let retirement = retired.get(&(index, task_index));
			if retirement.is_some() || declared.contains(&key) {
				report.departures.push(Departure {
					reason: retirement
						.map(|s| s.to_string())
						.or_else(|| reasons.get(&key).cloned()),
					key,
					playbook: reference.clone(),
					description: format!(
						"The Playbook Task {}.{} will not run.",
						reference.id, task.id
					),
				});
			}
		}
	}
	report
}

fn record_takeover(
	report: &mut DepartureReport,
	reference: &EntityRef,
	reasons: &BTreeMap<String, String>,
) {
	report.departures.push(Departure {
		key: "left_as_written".into(),
		playbook: reference.clone(),
		description: "The Conductor took over the Thread that was running as written.".into(),
		reason: reasons.get("left_as_written").cloned(),
	});
}

/// A seat key names its position, not the definition chosen for it.
/// Discard stale reasons before overlaying this apply's explicit reasons.
pub fn retain_team_reasons(
	reasons: &mut BTreeMap<String, String>,
	task: &str,
	previous: Option<&Topology>,
	next: Option<&Topology>,
) {
	fn seats(team: Option<&Topology>) -> &[Participant] {
		team.map_or(&[], |team| &team.participants)
	}
	let before = seats(previous);
	for participant in seats(next) {
		let id = participant.id();
		if !before
			.iter()
			.any(|old| old.id() == id && definition(old) == definition(participant))
		{
			reasons.remove(&format!("seat_replaced:{task}/{id}"));
			reasons.remove(&format!("seat_added:{task}/{id}"));
		}
		reasons.remove(&format!("seat_removed:{task}/{id}"));
	}
	if !matches!((previous,next), (Some(old),Some(new)) if !different_structure(old,new)) {
		reasons.remove(&format!("structure_changed:{task}"));
	}
}

/// A single Task can run directly on the Thread. Compare its actual team
/// without inventing a plan entry or changing the Task's text and waits.
pub fn thread_team_departures(
	reference: &EntityRef,
	written: &Task,
	team: &Topology,
	reasons: &BTreeMap<String, String>,
) -> DepartureReport {
	let mut report = DepartureReport::default();
	if reasons.contains_key("left_as_written") {
		record_takeover(&mut report, reference, reasons);
	}
	team_departures(
		&mut report,
		reference,
		&written.id,
		Some(team),
		written,
		reasons,
	);
	report
}

fn team_departures(
	report: &mut DepartureReport,
	reference: &EntityRef,
	plan_id: &str,
	topology: Option<&Topology>,
	written: &Task,
	reasons: &BTreeMap<String, String>,
) {
	let seats: BTreeMap<&str, &Seat> = written
		.seats()
		.iter()
		.map(|seat| (seat.id.as_str(), seat))
		.collect();
	let participants: BTreeMap<&str, &Participant> = topology
		.into_iter()
		.flat_map(|topology| topology.participants.iter())
		.map(|participant| (participant.id(), participant))
		.collect();
	for participant in participants.values() {
		if !seats.contains_key(participant.id()) {
			push(
				report,
				reference,
				reasons,
				format!("seat_added:{plan_id}/{}", participant.id()),
				format!("Task {plan_id} adds seat {}.", participant.id()),
			);
		}
	}
	for seat in written.seats() {
		let Some(participant) = participants.get(seat.id.as_str()) else {
			push(
				report,
				reference,
				reasons,
				format!("seat_removed:{plan_id}/{}", seat.id),
				format!("Task {plan_id} drops the Playbook's seat {}.", seat.id),
			);
			continue;
		};
		match &seat.r#ref {
			Some(recommended) if replaced(seat, recommended, participant) => push(
				report,
				reference,
				reasons,
				format!("seat_replaced:{plan_id}/{}", seat.id),
				format!(
					"Seat {} in Task {plan_id} names another Agent or kind than the Playbook recommends.",
					seat.id
				),
			),
			Some(_) => {}
			None => {
				let (_, definition, _) = definition(participant);
				report.seat_filled.push(SeatFilled {
					key: format!("seat_filled:{plan_id}/{}", seat.id),
					playbook: reference.clone(),
					description: format!("The Open Seat {} in Task {plan_id} is filled.", seat.id),
					definition: definition.to_owned(),
					kind: participant.kind(),
				});
			}
		}
	}
	if let Some(plan_topology) = topology
		&& structure(written, plan_topology)
	{
		push(
			report,
			reference,
			reasons,
			format!("structure_changed:{plan_id}"),
			format!(
				"Task {plan_id} changes its Threads, Entry Points, Exit Points or Work Queues."
			),
		);
	}
}

fn push(
	report: &mut DepartureReport,
	reference: &EntityRef,
	reasons: &BTreeMap<String, String>,
	key: String,
	description: String,
) {
	report.departures.push(Departure {
		reason: reasons.get(&key).cloned(),
		key,
		playbook: reference.clone(),
		description,
	});
}

/// Match a plan assignment by the same Task and seat keys as the departure
/// report. A Thread-level team has no Task ID.
pub fn fills_open_seat(
	books: &[(EntityRef, Playbook)],
	assignment: &crate::tool::conductor::PersonAssignment,
) -> bool {
	let open = |task: &Task| {
		task.seats()
			.iter()
			.any(|seat| seat.id == assignment.seat && seat.is_open())
	};
	match &assignment.task {
		Some(id) => locate(books, id).is_some_and(|(book, task)| open(&books[book].1.tasks[task])),
		None => books.iter().any(|(_, book)| book.tasks.iter().any(open)),
	}
}

/// The plan Task's own text and waits, compared with the Playbook's, once the
/// plan's prefixed names are read back as Playbook Task IDs. An exact
/// dependency version is the host's record and is not a change.
fn changed(reference: &EntityRef, plan: &PlannedTask, written: &Task) -> bool {
	plan.deliverable != written.deliverable
		|| plan.completion_criteria != written.completion_criteria
		|| plan
			.parent
			.as_deref()
			.map(|parent| unqualified(parent, reference))
			!= written.parent.as_deref()
		|| waits_plan(reference, plan) != waits_written(written)
}

type Wait = (String, String, String);

fn waits_plan(reference: &EntityRef, plan: &PlannedTask) -> BTreeSet<Wait> {
	plan.dependencies
		.iter()
		.map(|dependency| {
			(
				unqualified(&dependency.producer, reference).to_owned(),
				dependency.result.clone(),
				confirmation(&dependency.confirmed_by),
			)
		})
		.collect()
}

fn waits_written(written: &Task) -> BTreeSet<Wait> {
	written
		.dependencies
		.iter()
		.map(|dependency| {
			(
				dependency.producer.clone(),
				dependency.result.clone(),
				confirmation(&dependency.confirmed_by),
			)
		})
		.collect()
}

fn confirmation(confirmation: &Confirmation) -> String {
	serde_json::to_string(confirmation).unwrap_or_default()
}

/// `<playbook id>.<task id>` read as `<task id>`; a plain ID is unchanged.
fn unqualified<'a>(id: &'a str, reference: &EntityRef) -> &'a str {
	id.strip_prefix(&format!("{}.", reference.id)).unwrap_or(id)
}

/// A recommended seat is replaced only when the Participant names another
/// definition or another kind. Another version of the same definition is not a
/// change, because a seat's version is fixed when the Playbook is used.
fn replaced(seat: &Seat, recommended: &str, participant: &Participant) -> bool {
	let (kind, definition, agent) = definition(participant);
	if kind != seat.kind.name() {
		return true;
	}
	match seat.kind {
		SeatKind::Agent | SeatKind::ExternalAgent => {
			reference_id(definition) != reference_id(recommended)
		}
		SeatKind::Person => definition != recommended,
		SeatKind::Node => {
			definition != recommended
				|| agent.map(reference_id) != seat.agent.as_deref().map(reference_id)
		}
		SeatKind::Any => false,
	}
}

/// The kind, definition and optional remote Agent, as a seat spells them.
fn definition(participant: &Participant) -> (&'static str, &str, Option<&str>) {
	match participant {
		Participant::Agent { agent, .. } => ("agent", agent, None),
		Participant::ExternalAgent { external_agent, .. } => {
			("external_agent", external_agent, None)
		}
		Participant::Person { person, .. } => ("person", person, None),
		Participant::Node { node, agent, .. } => ("node", node, agent.as_deref()),
	}
}

/// Threads, Entry Points, Exit Points and Work Queue declarations,
/// compared once seats keep their IDs on both sides.
fn structure(written: &Task, plan: &Topology) -> bool {
	different_structure(written.topology.placeholders(), plan)
}

fn different_structure(team: &Topology, plan: &Topology) -> bool {
	json(&team.threads) != json(&plan.threads)
		|| team.entry_points != plan.entry_points
		|| team.exit_points != plan.exit_points
		|| team.load_balancing != plan.load_balancing
		|| different_duties(&team.duties, &plan.duties)
}

/// Choosing the standing Duty a Playbook left open is not a change; everything
/// else about a Duty is.
fn different_duties(written: &[DocumentDuty], plan: &[DocumentDuty]) -> bool {
	written.len() != plan.len()
		|| written.iter().zip(plan).any(|(written, plan)| {
			let mut chosen = plan.clone();
			if written.is_open()
				&& let DocumentDuty::Standing { duty, .. } = &mut chosen
			{
				*duty = None;
			}
			*written != chosen
		})
}

fn json<T: Serialize>(value: &T) -> serde_json::Value {
	serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

/// The Playbook and Task a plan Task corresponds to. A prefixed name matches
/// when its Playbook prefix is one of the Playbooks given, and the longest
/// prefix wins. With exactly one Playbook, a plain Task ID also matches.
fn locate(playbooks: &[(EntityRef, Playbook)], plan_id: &str) -> Option<(usize, usize)> {
	let prefixed = playbooks
		.iter()
		.enumerate()
		.filter_map(|(index, (reference, playbook))| {
			let rest = plan_id.strip_prefix(&format!("{}.", reference.id))?;
			playbook
				.tasks
				.iter()
				.position(|task| task.id == rest)
				.map(|task| (reference.id.len(), index, task))
		})
		.max_by_key(|(length, _, _)| *length);
	if let Some((_, index, task)) = prefixed {
		return Some((index, task));
	}
	match playbooks {
		[(_, playbook)] => playbook
			.tasks
			.iter()
			.position(|task| task.id == plan_id)
			.map(|task| (0, task)),
		_ => None,
	}
}
