//! The Execution Pod lifecycle (#1731).
//!
//! The generation is the fence. It advances when an incarnation ends, so a
//! late request or report from the old incarnation no longer matches. An
//! incarnation that ended without proof that it stopped stays in `retiring`
//! until such proof arrives: its sandbox may still write to the volume.
//! No other Run inherits that Pod or its volume.
use super::{
	Command, Ignored,
	observation::{Observation, ObservationKind, PodEndReason},
};
use crate::scratch::execution_pod::{ExecutionFence, LEASE_DURATION};
use crate::task::{RunAuthority, TaskRun};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodState {
	/// Requested from the Runner; not reported ready yet.
	Provisioning,
	/// A Warm Pod ready for its first Run.
	Pooled,
	/// Executes a Run. A Pod that stops answering stays `Running`; readiness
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

/// One Kubernetes Pod in an execution slot.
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
	pub authority: Option<RunAuthority>,
	pub uid: Option<String>,
	pub node: Option<String>,
	pub ready: bool,
	pub lease_expires_at: Option<DateTime<Utc>>,
	/// The deadline at which the host needs the Pod to stop.
	pub stop_at: Option<DateTime<Utc>>,
	/// Ended incarnations whose sandboxes have not been proved stopped.
	pub retiring: Vec<Incarnation>,
}

/// What a Pod-level change produced.
#[derive(Debug, Default)]
pub struct PodEffects {
	pub commands: Vec<Command>,
	pub ignored: Option<Ignored>,
	/// The incarnation ended. A replacement needs a fresh execution lease.
	pub ended: bool,
}

impl Pod {
	/// Provision a Warm Pod without access to any Run.
	pub fn new(id: Uuid) -> Self {
		Self {
			id,
			generation: NonZeroU64::MIN,
			state: PodState::Provisioning,
			authority: None,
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
	fn end(&mut self, state: PodState, proved: bool, effects: &mut PodEffects) {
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

	/// Bind a Warm Pod, or start another incarnation for the same Run. Never transfer its volume.
	pub fn place(
		&mut self,
		run: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> crate::Result<ExecutionFence> {
		run.admits(authority, now)?;
		if let Some(previous) = self.authority {
			if previous.workspace_id != run.workspace_id
				|| previous.task_id != run.task_id
				|| previous.run_id != run.id
			{
				return Err(crate::Error::ForbiddenBecause(
					crate::ForbiddenReason::WrongScope,
				));
			}
			if previous.generation >= authority.generation {
				return Err(crate::task::RunRefusal::Superseded.into());
			}
		}
		let warm = self.state == PodState::Pooled
			&& self.ready
			&& self.lease_expires_at.is_some_and(|end| now < end)
			&& self.stop_at.is_none();
		if !(warm || self.quiet()) || self.generation.get() == u64::MAX {
			return Err(crate::Error::Conflict("Execution Pod unavailable".into()));
		}
		self.state = PodState::Provisioning;
		self.ready = false;
		self.authority = Some(*authority);
		self.stop_at = None;
		Ok(ExecutionFence {
			pod_id: self.id,
			pod_generation: self.generation,
			authority: *authority,
		})
	}

	/// Ask a live incarnation to stop.
	fn drain(&mut self, effects: &mut PodEffects) {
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

	/// Record a base-update stop deadline without extending an earlier one.
	/// Returns whether the deadline is due now.
	fn record_stop_deadline(&mut self, stop_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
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
	fn schedule_stop(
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
	fn tick_lease(&mut self, now: DateTime<Utc>, effects: &mut PodEffects) -> bool {
		if self.state.live() && self.lease_expires_at.is_some_and(|at| at <= now) {
			self.end(PodState::Lost, false, effects);
			return false;
		}
		self.state.live() && self.stop_at.is_some_and(|at| at <= now)
	}

	/// Server clock: lease expiry and a planned drain.
	fn tick(&mut self, now: DateTime<Utc>, effects: &mut PodEffects) {
		if self.tick_lease(now, effects) {
			self.drain(effects);
		}
	}

	/// Apply a report about this row. `generation` is the incarnation it is
	/// about.
	fn observe(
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
					self.state = if self.authority.is_some() {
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

	/// A graceful drain lets the host checkpoint private files before stopping the Pod.
	pub fn schedule_drain(&mut self, stop_at: DateTime<Utc>, now: DateTime<Utc>) -> PodEffects {
		let mut effects = PodEffects::default();
		self.schedule_stop(stop_at, now, &mut effects);
		effects
	}

	/// Check the whole fence before applying a report. A Kubernetes node loss applies to
	/// all incarnations on the lost host. A tick without a report still checks deadlines.
	pub fn advance(
		&mut self,
		run: Option<&TaskRun>,
		observation: Option<&Observation>,
		now: DateTime<Utc>,
	) -> PodEffects {
		let mut effects = PodEffects::default();
		// A delayed heartbeat must never extend the lifetime of a superseded writer.
		if self.state.live()
			&& self
				.authority
				.is_some_and(|authority| run.is_none_or(|run| run.admits(&authority, now).is_err()))
		{
			self.end(PodState::Lost, false, &mut effects);
		}
		match observation {
			Some(report) if matches!(report.kind, ObservationKind::NodeGone { .. }) => {
				self.observe(None, &report.kind, now, &mut effects)
			}
			Some(report) if report.pod_id != Some(self.id) => {
				effects.ignored = Some(Ignored::Unrelated)
			}
			Some(report) if report.authority != self.authority => {
				effects.ignored = Some(Ignored::Stale)
			}
			Some(report) => self.observe(report.pod_generation, &report.kind, now, &mut effects),
			None => self.tick(now, &mut effects),
		}
		if self.authority.is_none() && self.quiet() {
			effects.commands.push(Command::ForgetPod);
		}
		effects
	}
}

#[cfg(test)]
mod tests {
	use super::super::tests::running_run;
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
		let mut pod = Pod::new(Uuid::nil());
		let run = running_run(1);
		let report = Observation {
			pod_id: Some(pod.id),
			authority: None,
			pod_generation: Some(pod.generation),
			observed_at: DateTime::UNIX_EPOCH,
			kind: started(true),
		};
		pod.advance(None, Some(&report), report.observed_at);
		assert_eq!(pod.state, PodState::Pooled);
		pod.place(&run, &run.authority(), DateTime::UNIX_EPOCH)
			.unwrap();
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
	fn the_old_pods_heartbeat_cannot_renew_after_a_run_lease_changes() {
		let mut pod = running();
		let mut run = running_run(1);
		let now = DateTime::UNIX_EPOCH + Duration::seconds(1);
		let old = run.authority();
		let report = Observation {
			pod_id: Some(pod.id),
			authority: Some(old),
			pod_generation: Some(pod.generation),
			observed_at: now,
			kind: started(true),
		};
		run.leave(&old, crate::task::Leave::Yield, now).unwrap();
		let next = run.acquire("next", LEASE_DURATION, now).unwrap();
		let effects = pod.advance(Some(&run), Some(&report), now);
		assert_eq!(effects.ignored, Some(Ignored::Stale));
		assert!(matches!(effects.commands[..], [Command::DeletePod { .. }]));
		assert_eq!(pod.lease_expires_at, None);
		assert!(pod.place(&run, &next, now).is_err());

		let proof = Observation {
			kind: ObservationKind::TerminationConfirmed { uid: "u1".into() },
			..report
		};
		pod.advance(Some(&run), Some(&proof), now);
		let fence = pod.place(&run, &next, now).unwrap();
		assert_eq!(fence.authority, next);
		assert!(fence.pod_generation > proof.pod_generation.unwrap());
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
	fn a_lost_kubernetes_node_proves_its_retiring_pod_stopped() {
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
		let mut pod = Pod::new(Uuid::nil());
		pod.state = PodState::Pooled;
		let now = DateTime::UNIX_EPOCH;
		let commands = pod.schedule_drain(now, now).commands;
		assert_eq!(pod.state, PodState::Draining);
		assert!(matches!(commands[..], [Command::StopPod { .. }]));
		let report = Observation {
			pod_id: Some(pod.id),
			pod_generation: Some(pod.generation),
			authority: None,
			observed_at: now,
			kind: ObservationKind::TerminationConfirmed { uid: "u".into() },
		};
		let commands = pod.advance(None, Some(&report), now).commands;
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
		let mut run = running_run(1);
		let authority = run.acquire("next", Duration::minutes(2), deadline).unwrap();
		assert!(pod.place(&run, &authority, deadline).is_err());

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
		let other = running_run(2);
		assert!(
			pod.place(&other, &other.authority(), start)
				.unwrap_err()
				.is_forbidden()
		);
		assert!(pod.place(&run, &authority, deadline).is_ok());
		assert_eq!(pod.state, PodState::Provisioning);
	}

	#[test]
	fn every_state_reads_back_from_its_stored_name() {
		for state in PodState::ALL {
			assert_eq!(PodState::parse(state.as_str()), Some(state));
		}
		assert_eq!(PodState::parse("Running"), None);
	}

	#[test]
	fn a_report_about_another_pod_or_an_unissued_incarnation_changes_nothing() {
		let mut pod = running();
		let run = running_run(1);
		let now = DateTime::UNIX_EPOCH + Duration::seconds(1);
		let report = Observation {
			pod_id: Some(pod.id),
			authority: Some(run.authority()),
			pod_generation: Some(pod.generation),
			observed_at: now,
			kind: started(true),
		};
		let before = pod.clone();
		for (changed, ignored) in [
			(
				Observation {
					pod_id: Some(Uuid::from_u128(9)),
					..report.clone()
				},
				Ignored::Unrelated,
			),
			(
				Observation {
					authority: None,
					..report.clone()
				},
				Ignored::Stale,
			),
			(
				Observation {
					pod_generation: Some(pod.generation.saturating_add(1)),
					..report.clone()
				},
				Ignored::Unexpected,
			),
			(
				Observation {
					kind: ObservationKind::TerminationConfirmed { uid: "u1".into() },
					..report.clone()
				},
				Ignored::Duplicate,
			),
		] {
			let effects = pod.advance(Some(&run), Some(&changed), now);
			assert_eq!(effects.ignored, Some(ignored));
			assert_eq!(pod, before);
		}
	}

	#[test]
	fn a_pod_cannot_be_given_to_another_task_or_an_older_lease() {
		let mut pod = running();
		let run = running_run(1);
		let now = DateTime::UNIX_EPOCH;
		// The same lease cannot start a second incarnation.
		assert!(pod.place(&run, &run.authority(), now).is_err());
		let mut other = run.clone();
		other.task_id = Uuid::from_u128(77).into();
		assert!(pod.place(&other, &other.authority(), now).is_err());
		assert_eq!(pod.state, PodState::Running);
	}

	#[test]
	fn a_crash_is_lost_and_a_requested_end_is_stopped() {
		for (drained, reason, state) in [
			(false, PodEndReason::Stopped, PodState::Stopped),
			(true, PodEndReason::Oom, PodState::Stopped),
			(false, PodEndReason::Oom, PodState::Lost),
		] {
			let mut pod = running();
			let now = DateTime::UNIX_EPOCH;
			if drained {
				pod.schedule_drain(now, now);
			}
			let gone = ObservationKind::PodGone {
				uid: "u1".into(),
				reason,
			};
			let mut effects = PodEffects::default();
			pod.observe(Some(pod.generation), &gone, now, &mut effects);
			assert_eq!(pod.state, state);
			assert!(pod.quiet() && effects.ended);
			// A Pod that ended reports nothing more about its new generation.
			let mut effects = PodEffects::default();
			pod.observe(Some(pod.generation), &gone, now, &mut effects);
			assert_eq!(effects.ignored, Some(Ignored::Duplicate));
			let mut effects = PodEffects::default();
			pod.observe(Some(pod.generation), &started(true), now, &mut effects);
			assert_eq!(effects.ignored, Some(Ignored::Unexpected));
			assert!(!pod.record_stop_deadline(now, now));
		}
	}
}
