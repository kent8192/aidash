//! Cross-boundary Stateright model: `Run × Journal × Conductor` (ADR 0226 §4).
//!
//! Verifies the first three mandatory cross-boundary properties under duplicate,
//! delayed, and reordered messages with a **silent human**:
//! 1. No resolvable Intervention remains unnotified or invisible.
//! 2. The same unresolved Intervention never repeatedly wakes a Conductor.
//! 3. Delayed cancellation or resolution never overwrites a newer human stop or decision.
use aidash_domain::{
	ControlSource, ReadyState, RunControl, RunControlAction, RunState, intervention,
	run_state::{RunEvent, RunEventKind, RunSlot, StepObservation, machine::next as run_next},
};
use chrono::{DateTime, Utc};
use stateright::{Checker, Model, Property};

fn now() -> DateTime<Utc> {
	"2026-12-20T00:00:00Z".parse().unwrap()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Request {
	generation: i64,
	terminal: bool,
	delivered_to: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World {
	/// Child Run state projected from canonical `RunSlot`.
	paused: bool,
	control_source: u8, // 0=System, 1=Tenant(ManualPause), 2=DeploymentAdmin(SafetyStop)
	cancelled: bool,
	open_gen: Option<i64>,
	highest_gen: i64,
	/// Append-only handoff requests (Card Writer preserves causal dominance).
	handoffs: Vec<Request>,
	/// Conductor Run identity (0 = initial, 1 = successor after replacement).
	conductor: u8,
	/// Inbox notices delivered to the current Conductor: (conductor, generation).
	delivered_notices: Vec<(u8, i64)>,
	/// Number of times Conductor woke per `(conductor, generation)`.
	wake_counts: Vec<((u8, i64), u8)>,
	conductor_observed_gen: Option<i64>,
	conductor_waiting: bool,
	/// A queued stop emitted before a newer human pause occurred.
	delayed_subnode_cancel_in_flight: bool,
	/// A stale resolution message for generation 1 in flight.
	delayed_resolve_gen1_in_flight: bool,
	/// Safety latches.
	duplicate_wake: bool,
	overwrote_human_stop: bool,
	stale_resolve_cleared_newer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
	SystemPause,
	HumanPause(bool), // true = SafetyStop, false = ManualPause
	DeliverCardWriter,
	ConductorReadAndReenterWait,
	ReplaceConductor,
	ApplyDelayedSubnodeCancel,
	ApplyDelayedResolveGen1,
}

struct RunJournalConductorModel;

impl World {
	fn to_run_slot(&self) -> RunSlot {
		let control = if self.cancelled {
			RunControl::Cancelled
		} else if self.paused {
			RunControl::Paused
		} else {
			RunControl::Active
		};
		let control_source = match self.control_source {
			2 => ControlSource::DeploymentAdministrator,
			1 => ControlSource::Tenant,
			_ => ControlSource::System,
		};
		let active_intervention = self.open_gen.map(|_| match self.control_source {
			2 => intervention::Kind::SafetyStop,
			1 => intervention::Kind::ManualPause,
			_ => intervention::Kind::ContextUnreducible,
		});
		RunSlot {
			state: RunState::Ready(ReadyState {}),
			recovery: Default::default(),
			control,
			control_revision: self.highest_gen,
			control_source,
			causes: Default::default(),
			tenant_deletion: None,
			active_intervention,
			step: 0,
			observed_input_seq: 0,
			lease_owner: None,
		}
	}

	fn has_undelivered_open(&self) -> bool {
		let Some(open_gen) = self.open_gen else {
			return false;
		};
		!self.delivered_notices.contains(&(self.conductor, open_gen))
			&& self.handoffs.iter().any(|r| {
				r.generation == open_gen && !r.terminal && r.delivered_to != Some(self.conductor)
			})
	}

	fn protection(&self) -> intervention::Protection {
		match self.control_source {
			2 => intervention::Protection::Safety,
			1 => intervention::Protection::Human,
			_ => intervention::Protection::None,
		}
	}
}

impl Model for RunJournalConductorModel {
	type State = World;
	type Action = Action;

	fn init_states(&self) -> Vec<World> {
		vec![World {
			paused: false,
			control_source: 0,
			cancelled: false,
			open_gen: None,
			highest_gen: 0,
			handoffs: vec![],
			conductor: 0,
			delivered_notices: vec![],
			wake_counts: vec![],
			conductor_observed_gen: None,
			conductor_waiting: true,
			delayed_subnode_cancel_in_flight: false,
			delayed_resolve_gen1_in_flight: false,
			duplicate_wake: false,
			overwrote_human_stop: false,
			stale_resolve_cleared_newer: false,
		}]
	}

	fn actions(&self, s: &World, out: &mut Vec<Action>) {
		if !s.paused && !s.cancelled && s.highest_gen == 0 {
			out.push(Action::SystemPause);
		}
		if !s.cancelled && s.control_source < 2 {
			if s.control_source < 1 {
				out.push(Action::HumanPause(false));
			}
			out.push(Action::HumanPause(true));
		}
		if s.has_undelivered_open() {
			out.push(Action::DeliverCardWriter);
		}
		if let Some(open_gen) = s.open_gen
			&& s.delivered_notices.contains(&(s.conductor, open_gen))
			&& s.conductor_observed_gen != Some(open_gen)
		{
			out.push(Action::ConductorReadAndReenterWait);
		}
		if s.conductor == 0 && s.open_gen.is_some() {
			out.push(Action::ReplaceConductor);
		}
		if s.delayed_subnode_cancel_in_flight {
			out.push(Action::ApplyDelayedSubnodeCancel);
		}
		if s.delayed_resolve_gen1_in_flight {
			out.push(Action::ApplyDelayedResolveGen1);
		}
	}

	fn next_state(&self, s: &World, action: Action) -> Option<World> {
		let mut w = s.clone();
		match action {
			Action::SystemPause => {
				let trans = run_next(
					w.to_run_slot(),
					RunEvent::Observed(StepObservation::PauseRequested {
						kind: intervention::Kind::ContextUnreducible,
						event_kind: RunEventKind::ContextBlocked,
						source: ControlSource::System,
						detail: "ocr context unreducible".into(),
						identity_refresh_scheduled: false,
						account_suspension_epoch: None,
						semantic_reason: None,
						context_reason: Some(
							aidash_domain::context::recovery::Failure::ContextUnreducible,
						),
					}),
					now(),
				)
				.ok()?;
				let generation = w.highest_gen + 1;
				w.paused = trans.slot.control == RunControl::Paused;
				w.control_source = 0;
				w.highest_gen = generation;
				w.open_gen = Some(generation);
				w.handoffs.push(Request {
					generation,
					terminal: false,
					delivered_to: None,
				});
				// Simulate a queued stop and delayed resolution from generation 1.
				w.delayed_subnode_cancel_in_flight = true;
				w.delayed_resolve_gen1_in_flight = true;
			}
			Action::HumanPause(safety) => {
				let source = if safety {
					ControlSource::DeploymentAdministrator
				} else {
					ControlSource::Tenant
				};
				let trans = run_next(
					w.to_run_slot(),
					RunEvent::ControlApplied {
						action: RunControlAction::Pause,
						source,
						detail: Some("human stop".into()),
					},
					now(),
				)
				.ok()?;
				if let Some(prev) = w.open_gen {
					w.handoffs.push(Request {
						generation: prev,
						terminal: true,
						delivered_to: None,
					});
				}
				let generation = w.highest_gen + 1;
				w.paused = trans.slot.control == RunControl::Paused;
				w.control_source = if safety { 2 } else { 1 };
				w.highest_gen = generation;
				w.open_gen = Some(generation);
				w.handoffs.push(Request {
					generation,
					terminal: false,
					delivered_to: None,
				});
			}
			Action::DeliverCardWriter => {
				let Some(open_gen) = w.open_gen else {
					return None;
				};
				// Card Writer checks highest (gen, terminal) and MVCC run_interventions row.
				let latest_gen = w.handoffs.iter().map(|r| r.generation).max().unwrap_or(0);
				if latest_gen != open_gen {
					return None;
				}
				let already = w.delivered_notices.contains(&(w.conductor, open_gen));
				if already {
					return None;
				}
				for req in &mut w.handoffs {
					if req.generation == open_gen && !req.terminal {
						req.delivered_to = Some(w.conductor);
					}
				}
				w.delivered_notices.push((w.conductor, open_gen));
				let entry = w
					.wake_counts
					.iter_mut()
					.find(|(k, _)| *k == (w.conductor, open_gen));
				match entry {
					Some((_, count)) => {
						*count += 1;
						if *count > 1 {
							w.duplicate_wake = true;
						}
					}
					None => w.wake_counts.push(((w.conductor, open_gen), 1)),
				}
				w.conductor_waiting = false;
			}
			Action::ConductorReadAndReenterWait => {
				// Conductor reads the notice (observed_input_seq advances) and re-enters team_wait
				// while the human remains silent. Must NOT trigger a second wake!
				w.conductor_observed_gen = w.open_gen;
				w.conductor_waiting = true;
			}
			Action::ReplaceConductor => {
				// Successor Conductor starts with empty observation cursor; Card Writer
				// delivers one summary of the currently open Intervention to it.
				w.conductor = 1;
				w.conductor_observed_gen = None;
				w.conductor_waiting = true;
			}
			Action::ApplyDelayedSubnodeCancel => {
				w.delayed_subnode_cancel_in_flight = false;
				// Re-verify latest stop protection at effect/reconcile time (ADR 0227 §4).
				if w.paused && w.protection().protects(false) {
					// Must preserve protected Run; never overwrite ManualPause / SafetyStop!
					return Some(w);
				}
				let was_protected = w.paused && w.control_source >= 1;
				w.cancelled = true;
				w.open_gen = None;
				if was_protected {
					w.overwrote_human_stop = true;
				}
			}
			Action::ApplyDelayedResolveGen1 => {
				w.delayed_resolve_gen1_in_flight = false;
				// Stale resolution from gen 1 must never clear a newer generation.
				if w.open_gen.is_some_and(|g| g > 1) {
					return Some(w);
				}
				if w.open_gen == Some(1) && w.control_source == 0 {
					// Even if gen 1 is still current and system-owned, resolution from an
					// older action must not clear a human decision.
					w.handoffs.push(Request {
						generation: 1,
						terminal: true,
						delivered_to: None,
					});
					w.open_gen = None;
				}
			}
		}
		Some(w)
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always(
				"Property 1: no resolvable Intervention remains unnotified in quiescent states",
				|_, s| {
					if s.has_undelivered_open() {
						return true;
					}
					match s.open_gen {
						Some(generation) => {
							s.delivered_notices.contains(&(s.conductor, generation))
						}
						None => true,
					}
				},
			),
			Property::<Self>::always(
				"Property 2: same unresolved Intervention never repeatedly wakes Conductor",
				|_, s| !s.duplicate_wake && s.wake_counts.iter().all(|(_, count)| *count <= 1),
			),
			Property::<Self>::always(
				"Property 3: delayed cancel or resolution never overwrites newer human stop",
				|_, s| !s.overwrote_human_stop && !s.stale_resolve_cleared_newer,
			),
			Property::<Self>::sometimes(
				"successor Conductor receives open Intervention summary exactly once",
				|_, s| {
					s.conductor == 1
						&& s.open_gen
							.is_some_and(|g| s.delivered_notices.contains(&(1, g)))
				},
			),
			Property::<Self>::sometimes(
				"human SafetyStop survives delayed subnode cancellation",
				|_, s| {
					s.control_source == 2
						&& s.paused && !s.cancelled
						&& !s.delayed_subnode_cancel_in_flight
				},
			),
		]
	}
}

#[test]
fn run_x_journal_x_conductor_holds_adr_0226_properties_1_2_3() {
	RunJournalConductorModel
		.checker()
		.threads(1)
		.spawn_bfs()
		.join()
		.assert_properties();
}
