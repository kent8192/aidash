//! The document rules of contract section 1 that a field alone cannot hold.
use super::{
	MAX_DESCRIPTION_CHARS, MAX_GOAL_EXAMPLE_CHARS, MAX_INPUT_DESCRIPTION_CHARS,
	MAX_INPUT_NAME_CHARS, MAX_INPUTS, MAX_SEAT_DESCRIPTION_CHARS, MAX_SEAT_INSTRUCTION_CHARS,
	MAX_TASKS, Playbook, Seat, SeatKind, Task,
};
use crate::topology::{Rule, Violation, task_plan};

/// The Playbook's own fields: its description, its inputs, its example Goal
/// and the number of Tasks. Lengths count characters, never bytes.
pub(super) fn document(playbook: &Playbook) -> Vec<Violation> {
	let mut out = Vec::new();
	if !bounded(&playbook.description, MAX_DESCRIPTION_CHARS) {
		out.push(Violation::new(
			Rule::Form,
			"description_length",
			"/description",
			"Describe when the Playbook suits and how the work goes in 1 to 4,000 characters, including some non-whitespace text.",
		));
	}
	if let Some(goal) = &playbook.goal_example
		&& goal.chars().count() > MAX_GOAL_EXAMPLE_CHARS
	{
		out.push(Violation::new(
			Rule::Form,
			"goal_example_length",
			"/goal_example",
			"Keep the example Goal to at most 4,000 characters.",
		));
	}
	if playbook.inputs.len() > MAX_INPUTS {
		out.push(Violation::new(
			Rule::Form,
			"input_count",
			"/inputs",
			"Declare at most 16 inputs.",
		));
	}
	for (index, input) in playbook.inputs.iter().enumerate() {
		let path = format!("/inputs/{index}");
		if !bounded(&input.name, MAX_INPUT_NAME_CHARS) {
			out.push(Violation::new(
				Rule::Form,
				"input_name_length",
				format!("{path}/name"),
				"Name the input in 1 to 64 characters, including some non-whitespace text.",
			));
		}
		if !bounded(&input.description, MAX_INPUT_DESCRIPTION_CHARS) {
			out.push(Violation::new(
				Rule::Form,
				"input_description_length",
				format!("{path}/description"),
				"Describe the input in 1 to 500 characters, including some non-whitespace text.",
			));
		}
	}
	if playbook.tasks.is_empty() || playbook.tasks.len() > MAX_TASKS {
		out.push(Violation::new(
			Rule::Form,
			"task_count",
			"/tasks",
			"Give the Playbook 1 to 32 Tasks.",
		));
	}
	out
}

/// The seat rules: what a seat must say, what it may not say, and which kinds
/// may carry a harness, a description or a recommendation.
pub(super) fn seats(playbook: &Playbook, out: &mut Vec<Violation>) {
	for task in &playbook.tasks {
		for seat in task.seats() {
			let path = format!("/tasks/{}/topology/participants/{}", task.id, seat.id);
			if seat.id.trim().is_empty() {
				out.push(Violation::new(
					Rule::Form,
					"seat_id_required",
					format!("{path}/id"),
					"Give the seat a nonblank ID that its Task's Threads can name.",
				));
			}
			if seat.kind == SeatKind::Any && seat.r#ref.is_some() {
				out.push(Violation::new(
					Rule::Form,
					"any_seat_filled",
					format!("{path}/ref"),
					"An either-kind seat is an Open Seat: remove ref, or choose agent or external_agent.",
				));
			}
			if seat.harness.is_some()
				&& !matches!(seat.kind, SeatKind::ExternalAgent | SeatKind::Any)
			{
				out.push(Violation::new(
					Rule::Form,
					"harness_not_applicable",
					format!("{path}/harness"),
					"Name a harness only on an external_agent seat or an either-kind Open Seat.",
				));
			}
			if let Some(agent) = &seat.agent {
				if seat.kind != SeatKind::Node || seat.is_open() {
					out.push(Violation::new(
						Rule::Form,
						"node_agent_not_applicable",
						format!("{path}/agent"),
						"Name a remote Agent only on a Node seat with a Node address.",
					));
				} else if agent.trim().is_empty()
					|| crate::registry::EntityRef::parse_short(agent).is_none()
				{
					out.push(Violation::new(
						Rule::Form,
						"invalid_agent_reference",
						format!("{path}/agent"),
						"Name an Agent, optionally with @version.",
					));
				}
			}
			description(seat, &path, out);
			if seat
				.instruction
				.as_ref()
				.is_some_and(|text| text.chars().count() > MAX_SEAT_INSTRUCTION_CHARS)
			{
				out.push(Violation::new(
					Rule::Form,
					"seat_instruction_length",
					format!("{path}/instruction"),
					"Keep each seat instruction to at most 2,000 characters.",
				));
			}
			if let Some(reference) = &seat.r#ref {
				recommendation(seat, reference, &path, out);
			}
		}
	}
}

/// A seat with no recommendation must say what it does; a seat with one may.
/// The text itself is 1 to 500 characters either way.
fn description(seat: &Seat, path: &str, out: &mut Vec<Violation>) {
	match (&seat.description, seat.is_open()) {
		(None, true) => out.push(Violation::new(
			Rule::Form,
			"seat_description_required",
			format!("{path}/description"),
			"Describe what this Open Seat does so that someone can pick an Agent for it.",
		)),
		(Some(text), _) if !bounded(text, MAX_SEAT_DESCRIPTION_CHARS) => {
			out.push(Violation::new(
				Rule::Form,
				"seat_description_length",
				format!("{path}/description"),
				"Describe the seat in 1 to 500 characters, including some non-whitespace text.",
			));
		}
		_ => {}
	}
}

/// A recommendation is `id` or `id@version` for an Agent or an External Agent,
/// and a nonblank subject or Node address otherwise.
fn recommendation(seat: &Seat, reference: &str, path: &str, out: &mut Vec<Violation>) {
	if reference.trim().is_empty() {
		out.push(Violation::new(
			Rule::Form,
			"seat_ref_required",
			format!("{path}/ref"),
			"Remove ref for an Open Seat, or name the recommended definition.",
		));
		return;
	}
	if !matches!(seat.kind, SeatKind::Agent | SeatKind::ExternalAgent) {
		return;
	}
	let (id, version, extra) = match reference.split_once('@') {
		Some((id, rest)) => match rest.split_once('@') {
			Some((version, extra)) => (id, Some(version), Some(extra)),
			None => (id, Some(rest), None),
		},
		None => (reference, None, None),
	};
	if id.trim().is_empty() || extra.is_some() || version.is_some_and(|v| v.trim().is_empty()) {
		out.push(Violation::new(
			Rule::Form,
			"seat_ref_form",
			format!("{path}/ref"),
			"Write the recommended definition as id or id@version.",
		));
	}
}

/// Each Task's team, checked by the existing Topology validation with every
/// seat as a placeholder Participant, and the Work Queue declarations a
/// Playbook refuses.
pub(super) fn teams(playbook: &Playbook, out: &mut Vec<Violation>) {
	for task in &playbook.tasks {
		out.extend(task.topology.refusals(&task.id));
		for (lb_idx, lb) in task
			.topology
			.placeholders()
			.load_balancing
			.iter()
			.enumerate()
		{
			for (ev_idx, req) in lb.evidence_requirements.iter().enumerate() {
				if matches!(
					req,
					crate::topology::EvidenceRequirement::PageImage { source,.. }
						| crate::topology::EvidenceRequirement::IndependentReading { source,.. } if source!=&crate::topology::EvidenceSource::Input
				) {
					out.push(Violation::new(
						Rule::WorkQueues,
						"playbook_concrete_evidence_input",
						format!(
							"/tasks/{}/topology/load_balancing/{lb_idx}/evidence_requirements/{ev_idx}",
							task.id
						),
						"Use $input as the source of a Playbook page check. Supply one input when enqueuing the item.",
					));
				}
			}
		}
		for violation in task.topology.violations() {
			out.push(under_task(violation, task));
		}
	}
}

/// Task IDs, parents, producers and start order, checked by the existing
/// Task Plan validation. It reads the placeholder team, which is the same team
/// the apply path will see; only the exact dependency version differs, and a
/// Playbook never states one.
pub(super) fn graph(playbook: &Playbook, out: &mut Vec<Violation>) {
	let plan = task_plan::TaskPlan {
		tasks: playbook.tasks.iter().map(planned).collect(),
	};
	for violation in task_plan::validate_playbook(&plan) {
		out.push(under_index(violation, &playbook.tasks));
	}
}

fn planned(task: &Task) -> task_plan::PlannedTask {
	task_plan::PlannedTask {
		id: task.id.clone(),
		parent: task.parent.clone(),
		deliverable: task.deliverable.clone(),
		completion_criteria: task.completion_criteria.clone(),
		required_byproducts: task.required_byproducts.clone(),
		approvals: Vec::new(),
		duty_observation: None,
		topology: Some(task.topology.placeholders().clone()),
		dependencies: task
			.dependencies
			.iter()
			.map(|dependency| task_plan::TaskDependency {
				producer: dependency.producer.clone(),
				result: dependency.result.clone(),
				confirmed_by: dependency.confirmed_by.clone(),
				version: None,
				consumed_deliverables: vec![],
			})
			.collect(),
		fold_verification: None,
	}
}

/// A team violation names a Participant by index; the Playbook names it by the
/// seat ID, because that is what its author wrote and what the Graph View
/// shows.
fn under_task(violation: Violation, task: &Task) -> Violation {
	let Violation {
		rule,
		code,
		path,
		message,
	} = violation;
	let prefix = format!("/tasks/{}/topology", task.id);
	let path = match path.strip_prefix("/participants/") {
		Some(rest) => {
			let (index, tail) = rest.split_once('/').unwrap_or((rest, ""));
			match index
				.parse::<usize>()
				.ok()
				.and_then(|index| task.seats().get(index))
			{
				Some(seat) if tail.is_empty() => {
					format!("{prefix}/participants/{}", seat.id)
				}
				Some(seat) => format!("{prefix}/participants/{}/{tail}", seat.id),
				None => format!("{prefix}{path}"),
			}
		}
		None => format!("{prefix}{path}"),
	};
	Violation {
		rule,
		code,
		path,
		message,
	}
}

/// A Task Plan violation names a Task by its index in the document; the
/// Playbook names it by the Task ID.
fn under_index(violation: Violation, tasks: &[Task]) -> Violation {
	let Violation {
		rule,
		code,
		path,
		message,
	} = violation;
	let Some(rest) = path.strip_prefix("/tasks/") else {
		return Violation {
			rule,
			code,
			path,
			message,
		};
	};
	let (index, tail) = rest.split_once('/').unwrap_or((rest, ""));
	let Some(task) = index
		.parse::<usize>()
		.ok()
		.and_then(|index| tasks.get(index))
	else {
		return Violation {
			rule,
			code,
			path,
			message,
		};
	};
	let path = if tail.is_empty() {
		format!("/tasks/{}", task.id)
	} else {
		format!("/tasks/{}/{tail}", task.id)
	};
	Violation {
		rule,
		code,
		path,
		message,
	}
}

/// A required text is 1 to `max` characters and carries some non-whitespace
/// text, as every reason and description in this crate does.
fn bounded(text: &str, max: usize) -> bool {
	!text.trim().is_empty() && text.chars().count() <= max
}
