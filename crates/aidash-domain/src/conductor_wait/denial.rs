use super::AbandoningWait;
use crate::{
	conductor_request::ConductorRequestId,
	topology::team::deadlock::{HypotheticalCycle, UnprovenWait, format_cycle},
};
use uuid::Uuid;

/// What the Conductor was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeniedWait {
	Abandon(AbandoningWait),
	Complete,
}

impl DeniedWait {
	fn label(self) -> &'static str {
		match self {
			Self::Abandon(wait) => wait.label(),
			Self::Complete => "complete the Card",
		}
	}
}

/// Why the Conductor may not wait or complete yet: every finding of one
/// evaluation (ADR 0240 §6).
///
/// A pure wait call returns it as a refusal; a valid business change commits
/// and continues with [`Self::open_requests`]; a turn end turns
/// [`Self::goal_feedback`] into Goal feedback.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.message())]
pub struct ConductorWaitDenial {
	pub(super) card: Uuid,
	pub(super) denied: DeniedWait,
	pub(super) open_requests: Vec<ConductorRequestId>,
	pub(super) cycle: Option<HypotheticalCycle>,
	pub(super) missing_progress: Vec<UnprovenWait>,
	pub(super) missing_join_branches: Vec<UnprovenWait>,
	pub(super) awaits_nothing: bool,
}

impl ConductorWaitDenial {
	pub(super) fn is_empty(&self) -> bool {
		self.open_requests.is_empty()
			&& self.cycle.is_none()
			&& self.missing_progress.is_empty()
			&& self.missing_join_branches.is_empty()
			&& !self.awaits_nothing
	}

	pub fn card(&self) -> Uuid {
		self.card
	}

	pub fn denied(&self) -> DeniedWait {
		self.denied
	}

	/// Conductor Requests on the Card still waiting for a decision.
	pub fn open_requests(&self) -> &[ConductorRequestId] {
		&self.open_requests
	}

	/// The cycle the wait would close, starting with the Conductor's
	/// hypothetical edge.
	pub fn cycle(&self) -> Option<&HypotheticalCycle> {
		self.cycle.as_ref()
	}

	/// Awaited dependencies that only the Conductor could move.
	pub fn missing_progress(&self) -> &[UnprovenWait] {
		&self.missing_progress
	}

	/// Joins whose mandatory branch only the Conductor could move.
	pub fn missing_join_branches(&self) -> &[UnprovenWait] {
		&self.missing_join_branches
	}

	/// Nothing awaited makes progress on its own, so only the wait ceiling
	/// would wake the Conductor.
	pub fn awaits_nothing(&self) -> bool {
		self.awaits_nothing
	}

	/// Every finding in one message.
	pub fn message(&self) -> String {
		let mut reasons = Vec::new();
		if !self.open_requests.is_empty() {
			let ids: Vec<String> = self.open_requests.iter().map(ToString::to_string).collect();
			reasons.push(format!(
				"Conductor Requests still need a decision: {}. Answer or decline each with request_reply, or name it in resolves of the change that settles it.",
				ids.join(", ")
			));
		}
		if let Some(cycle) = &self.cycle {
			reasons.push(format!(
				"Waiting would close a cycle: {}.",
				format_cycle(cycle.edges())
			));
		}
		if !self.missing_progress.is_empty() {
			reasons.push(format!(
				"Awaited work cannot move without the Conductor: {}.",
				summaries(&self.missing_progress)
			));
		}
		if !self.missing_join_branches.is_empty() {
			reasons.push(format!(
				"A Join is missing a mandatory branch: {}.",
				summaries(&self.missing_join_branches)
			));
		}
		if self.awaits_nothing {
			reasons.push(
				"Nothing awaited makes progress on its own, so only the wait ceiling would wake the Conductor."
					.to_owned(),
			);
		}
		format!(
			"The Conductor may not {} yet. {}",
			self.denied.label(),
			reasons.join(" ")
		)
	}

	/// The instruction for Goal feedback at a refused turn end.
	pub fn goal_feedback(&self) -> String {
		format!("{} Act on these before ending the turn.", self.message())
	}
}

fn summaries(waits: &[UnprovenWait]) -> String {
	waits
		.iter()
		.map(UnprovenWait::summary)
		.collect::<Vec<_>>()
		.join("; ")
}
