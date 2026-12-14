//! The rules contract section 6 adds to the document rules before a Playbook
//! may be published.
use super::{Playbook, SeatKind};
use crate::marketplace::definitions::reference_parts;
use crate::registry::EntityRef;
use crate::topology::{Rule, Violation};

/// Every rule a Playbook must pass to be published as a Listing:
///
/// 1. [`Playbook::violations`] is empty, which already covers the document and
///    team checks and the missing dependencies and cycles;
/// 2. every `person` and `node` seat is an Open Seat, because the installing
///    Tenant fills it;
/// 3. every recommended Agent is a Built-in Agent or one of the declared
///    dependencies. An External Agent, a person and a Node are never
///    dependencies, and a seat cannot name a Secret: the closed seat contract
///    refuses every field that is not one of the seat's own, and no seat field
///    holds a definition's configuration.
///
/// The caller supplies `built_in` because the domain does not read the
/// Built-in Agent catalog, and `dependencies` because the publisher's Registry
/// resolved the exact versions at publication.
pub(super) fn violations(
	playbook: &Playbook,
	built_in: &dyn Fn(&str) -> bool,
	dependencies: &[EntityRef],
) -> Vec<Violation> {
	let mut out = playbook.violations();
	for task in &playbook.tasks {
		for seat in task.seats() {
			let path = format!("/tasks/{}/topology/participants/{}", task.id, seat.id);
			if matches!(seat.kind, SeatKind::Person | SeatKind::Node) && seat.r#ref.is_some() {
				out.push(Violation::new(
					Rule::PeopleAndNodes,
					"person_or_node_seat_filled",
					format!("{path}/ref"),
					"Publish a person or Node seat as an Open Seat: the installing Tenant fills it.",
				));
			}
			if seat.kind != SeatKind::Agent {
				continue;
			}
			let Some(reference) = &seat.r#ref else {
				continue;
			};
			let (id, version) = reference_parts(reference);
			let declared = dependencies.iter().any(|dependency| {
				dependency.id == id && version.is_none_or(|v| dependency.version == v)
			});
			if !built_in(id) && !declared {
				out.push(Violation::new(
					Rule::NamedEntities,
					"missing_agent_dependency",
					format!("{path}/ref"),
					format!(
						"Recommend an Agent that is Built-in or a declared dependency; {id:?} is neither."
					),
				));
			}
		}
	}
	out
}
