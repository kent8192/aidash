//! The rules contract section 6 adds to the document rules before a Playbook
//! may be published.
use super::{Playbook, SeatKind};
use crate::duties::templates::Template;
use crate::marketplace::definitions::reference_parts;
use crate::registry::EntityRef;
use crate::topology::{DocumentDuty, Rule, Violation};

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
///    holds a definition's configuration;
/// 4. every standing Duty is left for the user to choose, because a Duty
///    belongs to one Tenant, and every Agent, model and Script tool a Duty Seat
///    names follows rule 3.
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
	let available = |reference: &str| {
		let (id, version) = reference_parts(reference);
		built_in(id)
			|| dependencies.iter().any(|dependency| {
				dependency.id == id && version.is_none_or(|v| dependency.version == v)
			})
	};
	for task in &playbook.tasks {
		for written in task.topology.duties() {
			let path = format!("/tasks/{}/topology/duties/{}", task.id, written.id());
			match written {
				DocumentDuty::Standing { duty, .. } => {
					if duty.is_some() {
						out.push(Violation::new(
							Rule::NamedEntities,
							"standing_duty_filled",
							format!("{path}/duty"),
							"Leave out the standing Duty: whoever uses the Playbook chooses one of their own.",
						));
					}
				}
				DocumentDuty::Seat { duty, model, .. } => {
					for (field, reference) in seat_references(duty, model.as_deref()) {
						if !available(&reference) {
							out.push(Violation::new(
								Rule::NamedEntities,
								"missing_duty_dependency",
								format!("{path}/{field}"),
								format!(
									"A Duty Seat names only what is Built-in or a declared dependency; {reference:?} is neither."
								),
							));
						}
					}
				}
			}
		}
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
			let id = reference_parts(reference).0;
			if !available(reference) {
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

/// What a Duty Seat names in the Registry, with the field that names it.
fn seat_references(duty: &Template, model: Option<&str>) -> Vec<(&'static str, String)> {
	let mut references = Vec::new();
	references.extend(
		duty.agent
			.as_ref()
			.map(|agent| ("duty/agent", format!("{}@{}", agent.id, agent.version))),
	);
	references.extend(model.map(|model| ("model", model.to_owned())));
	references.extend(
		duty.router_tool
			.iter()
			.map(|tool| ("duty/router_tool", tool.clone())),
	);
	references.extend(
		duty.watcher_tool
			.iter()
			.map(|tool| ("duty/watcher_tool", tool.clone())),
	);
	references.extend(
		duty.allowed_script_tools
			.iter()
			.map(|tool| ("duty/allowed_script_tools", tool.clone())),
	);
	references
}
