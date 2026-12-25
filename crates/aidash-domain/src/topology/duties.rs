//! Duties written in a Topology document (#1659, ADR 0266).
//!
//! A Task Plan entry and a Playbook Task each hold a Topology, so a Duty
//! written here reaches all three documents.
use super::{
	Topology,
	validation::{Check, Rule},
};
use crate::duties::templates::{Slot, Template};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The longest condition a wait may state, in bytes.
const MAX_CONDITION_BYTES: usize = 4000;
/// The largest pattern a wait may match an event with, as JSON.
const MAX_MATCHES_BYTES: usize = 8000;
/// The longest note on what an open standing Duty must be, in characters.
const MAX_DESCRIPTION_CHARS: usize = 500;

/// A Duty a team works with.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "TopologyDuty")]
pub enum DocumentDuty {
	/// A Duty Seat: Aidash creates this Duty when the team starts, acting as the
	/// person the Thread works for, and ends it with the Thread.
	Seat {
		/// Unique among the document's Participants, Threads and Duties.
		id: String,
		/// Why the team needs it, in 1 to 500 characters.
		#[schemars(length(min = 1, max = 500))]
		why: String,
		/// The Duty, as a Duty template writes one. Only a time trigger may be
		/// listed: a trigger a person sets up belongs to a standing Duty.
		duty: Box<Template>,
		/// The model its Agent uses, only when that Agent names none.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		model: Option<String>,
		/// What the Conductor waits for from its Watcher.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		wait: Option<DutyWait>,
	},
	/// A Duty that already exists and outlives the Thread.
	Standing {
		/// Unique among the document's Participants, Threads and Duties.
		id: String,
		/// Why the team needs it, in 1 to 500 characters.
		#[schemars(length(min = 1, max = 500))]
		why: String,
		/// The Duty's id. Only a Playbook may leave it out: whoever uses the
		/// Playbook then chooses one.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		duty: Option<Uuid>,
		/// What the Duty must do, for whoever chooses it.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		description: Option<String>,
		/// What the Conductor waits for from its events.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		wait: Option<DutyWait>,
		/// Send the Duty this team's result as an event when its Task ends.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		send_result: bool,
	},
}

/// The event of a Duty that makes another decision possible.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyDutyWait")]
pub struct DutyWait {
	/// The condition in words, as the Graph View shows it.
	pub condition: String,
	/// Exact values of the event's payload fields. An empty object takes any event.
	#[serde(default = "crate::empty_object")]
	#[schemars(with = "std::collections::BTreeMap<String, serde_json::Value>")]
	pub matches: serde_json::Value,
}

impl DutyWait {
	pub fn valid(condition: &str, matches: &serde_json::Value) -> bool {
		!condition.trim().is_empty()
			&& condition.len() <= MAX_CONDITION_BYTES
			&& matches.is_object()
			&& matches.to_string().len() <= MAX_MATCHES_BYTES
	}
}

impl DocumentDuty {
	pub fn id(&self) -> &str {
		match self {
			Self::Seat { id, .. } | Self::Standing { id, .. } => id,
		}
	}

	pub fn why(&self) -> &str {
		match self {
			Self::Seat { why, .. } | Self::Standing { why, .. } => why,
		}
	}

	pub fn wait(&self) -> Option<&DutyWait> {
		match self {
			Self::Seat { wait, .. } | Self::Standing { wait, .. } => wait.as_ref(),
		}
	}

	/// A standing Duty the document leaves for someone to choose.
	pub fn is_open(&self) -> bool {
		matches!(self, Self::Standing { duty: None, .. })
	}

	/// Whether `next` keeps the Duty this one stands for. What the team waits
	/// for and why it needs the Duty may change without replacing it.
	pub fn same_duty(&self, next: &Self) -> bool {
		match (self, next) {
			(
				Self::Seat {
					id: a,
					duty: x,
					model: m,
					..
				},
				Self::Seat {
					id: b,
					duty: y,
					model: n,
					..
				},
			) => a == b && x == y && m == n,
			(Self::Standing { id: a, duty: x, .. }, Self::Standing { id: b, duty: y, .. }) => {
				a == b && x == y
			}
			_ => false,
		}
	}

	/// The free texts, for erasing what they quote.
	pub(super) fn texts_mut(&mut self) -> Vec<&mut String> {
		let mut texts = Vec::new();
		let wait = match self {
			Self::Seat {
				why, duty, wait, ..
			} => {
				texts.push(why);
				texts.extend(duty.texts_mut());
				wait
			}
			Self::Standing {
				why,
				description,
				wait,
				..
			} => {
				texts.push(why);
				texts.extend(description.as_mut());
				wait
			}
		};
		texts.extend(wait.as_mut().map(|wait| &mut wait.condition));
		texts
	}
}

/// The document's Duties, once its Participants and Threads are in `ids`.
/// `open` accepts a standing Duty nobody has chosen, as a Playbook may have.
pub(super) fn form<'a>(
	doc: &'a Topology,
	open: bool,
	ids: &mut BTreeSet<&'a str>,
	c: &mut Check<'a>,
) {
	for (i, written) in doc.duties.iter().enumerate() {
		let path = format!("/duties/{i}");
		if written.id().trim().is_empty() || !ids.insert(written.id()) {
			c.error(
				Rule::Form,
				"duplicate_id",
				format!("{path}/id"),
				"Give each Participant, Thread and Duty a unique ID.",
			);
		}
		c.why(written.why(), format!("{path}/why"));
		if let Some(wait) = written.wait()
			&& !DutyWait::valid(&wait.condition, &wait.matches)
		{
			c.error(
				Rule::Form,
				"invalid_duty_wait",
				format!("{path}/wait"),
				"Provide a wait condition and a bounded object of exact payload matches.",
			);
		}
		match written {
			DocumentDuty::Seat {
				duty, model, wait, ..
			} => seat(duty, model.as_deref(), wait.is_some(), &path, c),
			DocumentDuty::Standing {
				duty,
				description,
				wait,
				send_result,
				..
			} => {
				let described = description.as_deref().is_some_and(|text| {
					!text.trim().is_empty() && text.chars().count() <= MAX_DESCRIPTION_CHARS
				});
				if duty.is_none() && !open {
					c.error(
						Rule::NamedEntities,
						"standing_duty_open",
						format!("{path}/duty"),
						"Name the standing Duty by its ID. Ask the person which one to use when you do not know.",
					);
				}
				if (description.is_some() || duty.is_none()) && !described {
					c.error(
						Rule::Form,
						"standing_duty_description",
						format!("{path}/description"),
						"Say in 1 to 500 characters what the Duty must do, so that someone can choose it.",
					);
				}
				if wait.is_none() && !send_result {
					c.error(
						Rule::Form,
						"standing_duty_unused",
						&path,
						"Wait for the Duty's events with wait, or send it this team's result with send_result.",
					);
				}
			}
		}
	}
}

fn seat(duty: &Template, model: Option<&str>, waits: bool, path: &str, c: &mut Check<'_>) {
	for (i, trigger) in duty.triggers.iter().enumerate() {
		if trigger.slot() != Slot::Time {
			c.error(
				Rule::Authority,
				"duty_seat_trigger",
				format!("{path}/duty/triggers/{i}"),
				"A Duty Seat has only a time trigger and a Watcher. A person sets up a webhook or a trigger that names another Duty or Node, so name a standing Duty that has it.",
			);
		}
	}
	// Whether a schedule ever fires does not depend on the day it is asked.
	if let Err(error) = duty.validate(chrono::DateTime::UNIX_EPOCH) {
		c.error(
			Rule::Form,
			"invalid_duty_seat",
			format!("{path}/duty"),
			error.to_string(),
		);
	}
	if duty.agent.is_none() && !duty.conductor {
		c.error(
			Rule::Form,
			"duty_seat_unstaffed",
			format!("{path}/duty/agent"),
			"Name the Agent that carries the Duty out, or set conductor to true.",
		);
	}
	if model.is_some() && duty.agent.is_none() {
		c.error(
			Rule::Models,
			"model_not_applicable",
			format!("{path}/model"),
			"Only a Duty whose Agent names no model may choose one.",
		);
	}
	if waits && duty.watcher.is_none() {
		c.error(
			Rule::Form,
			"duty_seat_without_events",
			format!("{path}/wait"),
			"A Duty Seat sends events only from its Watcher. Give it one, or wait for a standing Duty.",
		);
	}
}

#[cfg(test)]
mod tests;
