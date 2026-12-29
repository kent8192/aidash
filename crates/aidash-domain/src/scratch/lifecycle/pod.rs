//! The Execution Pod lifecycle (#1731).
//!
//! The generation is the fence. It advances when an incarnation ends, so a
//! late request or report from the old incarnation no longer matches. An
//! incarnation that ended without proof that it stopped stays in `retiring`
//! until such proof arrives: its sandbox may still write to the volume.
//! Several may retire at once, such as a handed-over incarnation and the
//! next one whose lease lapsed before the first was deleted.
use super::{
	Command, Ignored,
	observation::{ObservationKind, PodEndReason},
};
use crate::scratch::execution_pod::LEASE_DURATION;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodState {
	/// Requested from the Runner; not reported ready yet.
	Provisioning,
	/// A Warm Pod ready for the next Task.
	Pooled,
	/// Runs its Task. A Pod that stops answering stays `Running`; readiness
	/// is data (`Pod::ready`).
	Running,
	/// Asked to stop; waiting for proof that it stopped.
	Draining,
	/// Ended on request.
	Stopped,
	/// Ended for another reason, or its lease lapsed.
	Lost,
}

impl PodState {
	pub const ALL: [Self; 6] = [
		Self::Provisioning,
		Self::Pooled,
		Self::Running,
		Self::Draining,
		Self::Stopped,
		Self::Lost,
	];

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Provisioning => "provisioning",
			Self::Pooled => "pooled",
			Self::Running => "running",
			Self::Draining => "draining",
			Self::Stopped => "stopped",
			Self::Lost => "lost",
		}
	}

	pub fn parse(value: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|state| state.as_str() == value)
	}

	/// An incarnation of this generation may be running.
	pub fn live(self) -> bool {
		matches!(
			self,
			Self::Provisioning | Self::Pooled | Self::Running | Self::Draining
		)
	}
}

/// One Kubernetes Pod of a Task Pod row.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Incarnation {
	pub generation: NonZeroU64,
	pub uid: Option<String>,
	pub node: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Pod {
	pub id: Uuid,
	/// The fence. Requests and reports must carry it.
	pub generation: NonZeroU64,
	pub state: PodState,
	pub task_id: Option<Uuid>,
	pub uid: Option<String>,
	pub node: Option<String>,
	pub ready: bool,
	pub lease_expires_at: Option<DateTime<Utc>>,
	/// When a Task that ended stops its Pod: the latest remaining Live
	/// preview or time-limited Background process limit (ADR 0181).
	pub stop_at: Option<DateTime<Utc>>,
	/// Ended incarnations whose sandboxes have not been proved stopped.
	pub retiring: Vec<Incarnation>,
}

/// What a Pod-level change produced.
#[derive(Debug, Default)]
pub(super) struct PodEffects {
	pub commands: Vec<Command>,
	pub ignored: Option<Ignored>,
	/// The incarnation ended, so the Task generation advances too.
	pub ended: bool,
}

impl Pod {
	/// A new Task Pod row. Its first incarnation is requested by `place`.
	pub fn new(id: Uuid, task_id: Option<Uuid>) -> Self {
		Self {
			id,
			generation: NonZeroU64::MIN,
			state: PodState::Stopped,
			task_id,
			uid: None,
			node: None,
			ready: false,
			lease_expires_at: None,
			stop_at: None,
			retiring: Vec::new(),
		}
	}

	/// No sandbox of this row can write: nothing live, nothing retiring.
	pub fn quiet(&self) -> bool {
		!self.state.live() && self.retiring.is_empty()
	}

	fn incarnation(&self) -> Incarnation {
		Incarnation {
			generation: self.generation,
			uid: self.uid.clone(),
			node: self.node.clone(),
		}
	}

	/// End the current incarnation. Without proof that it stopped it moves to
	/// `retiring`, and the Runner is told to delete it.
	pub(super) fn end(&mut self, state: PodState, proved: bool, effects: &mut PodEffects) {
		debug_assert!(matches!(state, PodState::Stopped | PodState::Lost));
		if !proved {
			effects.commands.push(Command::DeletePod {
				pod_generation: self.generation,
			});
			self.retiring.push(self.incarnation());
		}
		self.generation = self.generation.saturating_add(1);
		self.state = state;
		self.uid = None;
		self.node = None;
		self.ready = false;
		self.lease_expires_at = None;
		self.stop_at = None;
		effects.ended = true;
	}

	/// Request a new incarnation for `task_id`.
	pub(super) fn place(&mut self, task_id: Uuid) -> Result<(), PodState> {
		match self.state {
			PodState::Pooled | PodState::Stopped | PodState::Lost => {
				self.state = PodState::Provisioning;
				self.task_id = Some(task_id);
				self.stop_at = None;
				Ok(())
			}
			state => Err(state),
		}
	}

	/// Hold a live incarnation in `Draining` so no new commands or Stints start
	/// while the server captures its pre-stop checkpoint (ADR 0278). Does not
	/// delete the Pod yet, because deleting the Pod deletes its ephemeral volume.
	pub(super) fn quiesce(&mut self) {
		if matches!(
			self.state,
			PodState::Provisioning | PodState::Pooled | PodState::Running
		) {
			self.state = PodState::Draining;
		}
	}

	/// Ask a live incarnation to stop.
	pub(super) fn drain(&mut self, effects: &mut PodEffects) {
		if matches!(
			self.state,
			PodState::Provisioning | PodState::Pooled | PodState::Running
		) {
			self.state = PodState::Draining;
			effects.commands.push(Command::StopPod {
				pod_generation: self.generation,
			});
		}
	}

	/// Delete any live incarnation, including one already held in `Draining`
	/// for pre-stop checkpoint capture (ADR 0278).
	pub(super) fn force_drain(&mut self, effects: &mut PodEffects) {
		if self.state.live() {
			self.state = PodState::Draining;
			effects.commands.push(Command::StopPod {
				pod_generation: self.generation,
			});
		}
	}

	/// Record a base-update stop deadline without extending an earlier one.
	/// Returns whether the deadline is due now.
	pub(super) fn record_stop_deadline(
		&mut self,
		stop_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> bool {
		if !self.state.live() {
			return false;
		}
		self.stop_at = Some(match self.stop_at {
			Some(existing) => existing.min(stop_at),
			None => stop_at,
		});
		self.stop_at.is_some_and(|at| at <= now)
	}

	/// Bind a base-update stop deadline to the live incarnation without ever
	/// extending an earlier deadline, and drain immediately when due.
	pub(super) fn schedule_stop(
		&mut self,
		stop_at: DateTime<Utc>,
		now: DateTime<Utc>,
		effects: &mut PodEffects,
	) {
		if self.record_stop_deadline(stop_at, now) {
			self.drain(effects);
		}
	}

	/// Server clock: expire lapsed leases and report whether a stop deadline is due.
	pub(super) fn tick_lease(&mut self, now: DateTime<Utc>, effects: &mut PodEffects) -> bool {
		if self.state.live() && self.lease_expires_at.is_some_and(|at| at <= now) {
			self.end(PodState::Lost, false, effects);
			return false;
		}
		self.state.live() && self.stop_at.is_some_and(|at| at <= now)
	}

	/// Server clock: lease expiry and the stop time of an ended Task.
	pub(super) fn tick(&mut self, now: DateTime<Utc>, effects: &mut PodEffects) {
		if self.tick_lease(now, effects) {
			self.drain(effects);
		}
	}

	/// Apply a report about this row. `generation` is the incarnation it is
	/// about.
	pub(super) fn observe(
		&mut self,
		generation: Option<NonZeroU64>,
		kind: &ObservationKind,
		now: DateTime<Utc>,
		effects: &mut PodEffects,
	) {
		// A node loss is about whichever incarnation ran there.
		if let ObservationKind::NodeGone { node, .. } = kind {
			let before = self.retiring.len();
			self.retiring.retain(|old| old.node.as_ref() != Some(node));
			let mut touched = self.retiring.len() != before;
			if self.state.live() && self.node.as_ref() == Some(node) {
				self.end(PodState::Lost, true, effects);
				touched = true;
			}
			if !touched {
				effects.ignored = Some(Ignored::Unrelated);
			}
			return;
		}
		let Some(generation) = generation else {
			effects.ignored = Some(Ignored::Unrelated);
			return;
		};
		if let Some(index) = self
			.retiring
			.iter()
			.position(|old| old.generation == generation)
		{
			match kind {
				// Proof that a retiring incarnation stopped.
				ObservationKind::PodGone { .. } | ObservationKind::TerminationConfirmed { .. } => {
					self.retiring.remove(index);
				}
				// Where it runs, so that losing that node proves it stopped.
				ObservationKind::PodStarted { uid, node, .. } => {
					let old = &mut self.retiring[index];
					old.uid = Some(uid.clone());
					if old.node.as_ref().is_none_or(String::is_empty) {
						old.node = Some(node.clone());
					}
					effects.ignored = Some(Ignored::Stale);
				}
				_ => effects.ignored = Some(Ignored::Stale),
			}
			return;
		}
		if generation < self.generation {
			effects.ignored = Some(Ignored::Stale);
			return;
		}
		if generation > self.generation {
			// The server never issued it; a Runner that runs ahead is wrong.
			effects.ignored = Some(Ignored::Unexpected);
			return;
		}
		match kind {
			ObservationKind::PodStarted {
				uid, node, ready, ..
			} => {
				if !self.state.live() {
					effects.ignored = Some(Ignored::Unexpected);
					return;
				}
				if let Some(deadline) = self.lease_expires_at {
					// A delayed Tick must not give an expired writer another lease.
					if now >= deadline {
						self.end(PodState::Lost, false, effects);
						effects.ignored = Some(Ignored::Stale);
						return;
					}
					if now + LEASE_DURATION < deadline {
						effects.ignored = Some(Ignored::Stale);
						return;
					}
				}
				self.uid = Some(uid.clone());
				// A sandbox cannot migrate to a new boot. Keep the identity
				// it first ran on until termination has been established.
				if self.node.as_ref().is_none_or(String::is_empty) {
					self.node = Some(node.clone());
				}
				self.ready = *ready;
				self.lease_expires_at = Some(now + LEASE_DURATION);
				if self.state == PodState::Provisioning && *ready {
					self.state = if self.task_id.is_some() {
						PodState::Running
					} else {
						PodState::Pooled
					};
				}
			}
			ObservationKind::PodGone { reason, .. } => {
				if !self.state.live() {
					effects.ignored = Some(Ignored::Duplicate);
					return;
				}
				let state = match (self.state, reason) {
					(PodState::Draining, _) | (_, PodEndReason::Stopped) => PodState::Stopped,
					_ => PodState::Lost,
				};
				self.end(state, true, effects);
			}
			ObservationKind::TerminationConfirmed { .. } => {
				if self.state == PodState::Draining {
					self.end(PodState::Stopped, true, effects);
				} else {
					effects.ignored = Some(Ignored::Duplicate);
				}
			}
			_ => effects.ignored = Some(Ignored::Unrelated),
		}
	}

	/// Retire a Warm Pod that has no Task.
	pub fn retire(&self) -> (Self, Vec<Command>) {
		let mut pod = self.clone();
		let mut effects = PodEffects::default();
		if pod.task_id.is_none() {
			pod.drain(&mut effects);
		}
		(pod, effects.commands)
	}

	/// Schedule or immediately start a base-update drain for a Warm Pod.
	pub fn schedule_warm_stop(
		&self,
		stop_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> (Self, Vec<Command>) {
		let mut pod = self.clone();
		let mut effects = PodEffects::default();
		if pod.task_id.is_none() {
			pod.schedule_stop(stop_at, now, &mut effects);
		}
		(pod, effects.commands)
	}

	/// The lifecycle of a Warm Pod, which has no Task Layer: a report or a
	/// clock tick. A Warm Pod row is forgotten once it is quiet.
	pub fn next_warm(
		&self,
		observation: Option<(Option<NonZeroU64>, &ObservationKind)>,
		now: DateTime<Utc>,
	) -> (Self, Vec<Command>, Option<Ignored>) {
		let mut pod = self.clone();
		let mut effects = PodEffects::default();
		match observation {
			Some((generation, kind)) => pod.observe(generation, kind, now, &mut effects),
			None => pod.tick(now, &mut effects),
		}
		if pod.task_id.is_none() && pod.quiet() {
			effects.commands.push(Command::ForgetPod);
		}
		(pod, effects.commands, effects.ignored)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use chrono::Duration;

	fn started(ready: bool) -> ObservationKind {
		ObservationKind::PodStarted {
			uid: "u1".into(),
			node: "n1".into(),
			ready,
			claim_uid: "c1".into(),
		}
	}

	fn running() -> Pod {
		let mut pod = Pod::new(Uuid::nil(), Some(Uuid::nil()));
		pod.place(Uuid::nil()).unwrap();
		let mut effects = PodEffects::default();
		pod.observe(
			Some(pod.generation),
			&started(true),
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		assert_eq!(pod.state, PodState::Running);
		pod
	}

	#[test]
	fn a_pod_that_stops_answering_stays_running() {
		let mut pod = running();
		let mut effects = PodEffects::default();
		pod.observe(
			Some(pod.generation),
			&started(false),
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		assert_eq!(pod.state, PodState::Running);
		assert!(!pod.ready);
	}

	#[test]
	fn a_lapsed_lease_retires_the_incarnation_until_proof_arrives() {
		let mut pod = running();
		let old = pod.generation;
		let mut effects = PodEffects::default();
		pod.tick(DateTime::UNIX_EPOCH + Duration::seconds(31), &mut effects);
		assert_eq!(pod.state, PodState::Lost);
		assert!(pod.generation > old);
		assert!(!pod.quiet());
		assert!(effects.ended);
		let mut effects = PodEffects::default();
		pod.observe(
			Some(old),
			&ObservationKind::TerminationConfirmed { uid: "u1".into() },
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		assert!(pod.quiet());
	}

	#[test]
	fn a_lost_node_proves_both_incarnations_stopped() {
		let mut pod = running();
		let mut effects = PodEffects::default();
		pod.tick(DateTime::UNIX_EPOCH + Duration::seconds(31), &mut effects);
		pod.observe(
			None,
			&ObservationKind::NodeGone {
				node: "n1".into(),
				uid: None,
				boot_id: None,
			},
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		assert!(pod.quiet());
	}

	#[test]
	fn reports_about_older_generations_are_stale() {
		let mut pod = running();
		let old = pod.generation;
		let mut effects = PodEffects::default();
		pod.observe(
			Some(old),
			&ObservationKind::PodGone {
				uid: "u1".into(),
				reason: PodEndReason::Stopped,
			},
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		let mut effects = PodEffects::default();
		pod.observe(
			Some(old),
			&started(true),
			DateTime::UNIX_EPOCH,
			&mut effects,
		);
		assert_eq!(effects.ignored, Some(Ignored::Stale));
		assert_eq!(pod.state, PodState::Stopped);
	}

	#[test]
	fn a_retired_warm_pod_is_forgotten_after_it_stops() {
		let mut pod = Pod::new(Uuid::nil(), None);
		pod.state = PodState::Pooled;
		let (pod, commands) = pod.retire();
		assert_eq!(pod.state, PodState::Draining);
		assert!(matches!(commands[..], [Command::StopPod { .. }]));
		let (pod, commands, _) = pod.next_warm(
			Some((
				Some(pod.generation),
				&ObservationKind::TerminationConfirmed { uid: "u".into() },
			)),
			DateTime::UNIX_EPOCH,
		);
		assert_eq!(pod.state, PodState::Stopped);
		assert!(matches!(commands[..], [Command::ForgetPod]));
	}

	#[test]
	fn base_update_deadline_cannot_extend_and_requires_confirmed_stop_before_replacement() {
		let mut pod = running();
		let start = DateTime::UNIX_EPOCH;
		let deadline = start + Duration::seconds(86400);
		let mut effects = PodEffects::default();
		pod.schedule_stop(deadline, start, &mut effects);
		assert_eq!(pod.state, PodState::Running);
		assert_eq!(pod.stop_at, Some(deadline));
		assert!(effects.commands.is_empty());

		// A later publish cannot push the scheduled stop past the original deadline.
		let mut effects = PodEffects::default();
		pod.schedule_stop(
			deadline + Duration::seconds(3600),
			start + Duration::seconds(60),
			&mut effects,
		);
		assert_eq!(pod.stop_at, Some(deadline));
		assert!(effects.commands.is_empty());

		// Reaching the original deadline drains a Pod whose lease still runs and
		// emits StopPod.
		pod.lease_expires_at = Some(deadline + Duration::seconds(60));
		let mut effects = PodEffects::default();
		pod.tick(deadline, &mut effects);
		assert_eq!(pod.state, PodState::Draining);
		assert!(matches!(
			effects.commands[..],
			[Command::StopPod { pod_generation }] if pod_generation == NonZeroU64::MIN
		));
		assert!(!pod.quiet());
		assert!(pod.place(Uuid::nil()).is_err());

		// Only confirmed termination completes the stop and allows replacement.
		let mut effects = PodEffects::default();
		pod.observe(
			Some(pod.generation),
			&ObservationKind::TerminationConfirmed { uid: "u1".into() },
			deadline,
			&mut effects,
		);
		assert_eq!(pod.state, PodState::Stopped);
		assert_eq!(pod.stop_at, None);
		assert!(pod.quiet());
		assert_eq!(pod.generation.get(), 2);
		assert!(pod.place(Uuid::nil()).is_ok());
		assert_eq!(pod.state, PodState::Provisioning);
	}
}
