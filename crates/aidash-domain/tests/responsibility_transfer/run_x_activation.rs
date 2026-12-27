//! Cross-boundary Stateright model: `Run × Activation` (ADR 0226 §4, ADR 0228 §1.1).
use aidash_domain::{
	ReadyState, RunState, TerminalState,
	activation::{
		ClaimSource, DeferReason, Envelope, ObligationEvent, ObligationSlot, ObligationState,
		SchedulingDecision, SettleReason, StreamView, evaluate_scheduling, next as activation_next,
	},
	run_state::{RunEvent, RunEventKind, RunSlot, machine::next as run_next},
	topology::team::deadlock::{ProgressOwner, WaitGraph, WaitKind, WaitNode},
};
use chrono::{DateTime, Duration, Utc};
use stateright::{Checker, Model, Property};
use std::collections::BTreeSet;
use uuid::Uuid;

fn base_time() -> DateTime<Utc> {
	"2026-12-20T00:00:00Z".parse().unwrap()
}

fn at(tick: i64) -> DateTime<Utc> {
	base_time() + Duration::seconds(tick * 10)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WorkerView {
	token: Option<u64>,
	lease_until_tick: i64,
	capable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct World {
	run_phase: u8, // 0=Ready, 1=Thinking, 2=Completed
	run_revision: i64,
	run_lease_token: Option<u64>,
	run_lease_until: i64,
	tick: i64,
	stream_first_seq: u64,
	next_seq: u64,
	next_token: u64,
	/// Compact projection of ObligationSlots kept in lockstep with `activation::machine::next`.
	obligations: Vec<ObSnap>,
	broker: Vec<(u64, i64, u64)>, // (ob_id, generation, seq)
	workers: [WorkerView; 2],
	dual_authority: bool,
	stale_claim_won: bool,
	dropped_wake: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ObSnap {
	id: u64,
	generation: i64,
	run_revision: i64,
	state: u8, // 0=Pending, 1=Claimed, 2=Deferred, 3=Settled
	due_tick: Option<i64>,
	lease_token: Option<u64>,
	epoch: i64,
	published_seq: Option<u64>,
	published_at_present: bool,
}

impl ObSnap {
	fn to_slot(&self, run_id: Uuid) -> ObligationSlot {
		let state = match self.state {
			0 => ObligationState::Pending,
			1 => ObligationState::Claimed,
			2 => ObligationState::Deferred,
			_ => ObligationState::Settled,
		};
		let mut pub_state = aidash_domain::activation::PublicationState::initial(self.epoch);
		if self.published_at_present {
			pub_state.published_at = Some(base_time());
			pub_state.published_seq = self.published_seq;
			pub_state.published_stream = Some(base_time());
		}
		ObligationSlot {
			id: Uuid::from_u128(u128::from(self.id)),
			generation: self.generation,
			run_id,
			run_revision: self.run_revision,
			state,
			due_at: self.due_tick.map(at),
			lease_token: self.lease_token.map(|t| Uuid::from_u128(u128::from(t))),
			claim_source: None,
			disposition: None,
			publication: pub_state,
		}
	}

	fn from_slot(id: u64, slot: &ObligationSlot) -> Self {
		let state = match slot.state {
			ObligationState::Pending => 0,
			ObligationState::Claimed => 1,
			ObligationState::Deferred => 2,
			ObligationState::Settled => 3,
		};
		Self {
			id,
			generation: slot.generation,
			run_revision: slot.run_revision,
			state,
			due_tick: slot.due_at.map(|d| (d - base_time()).num_seconds() / 10),
			lease_token: slot.lease_token.map(|t| t.as_u128() as u64),
			epoch: slot.publication.epoch,
			published_seq: slot.publication.published_seq,
			published_at_present: slot.publication.published_at.is_some(),
		}
	}
}

impl World {
	fn run_id() -> Uuid {
		Uuid::from_u128(0xAA01)
	}

	fn to_run_slot(&self) -> RunSlot {
		let state = match self.run_phase {
			0 => RunState::Ready(ReadyState {}),
			1 => RunState::Thinking(Default::default()),
			_ => RunState::Completed(TerminalState {}),
		};
		RunSlot {
			state,
			recovery: Default::default(),
			control: aidash_domain::RunControl::Active,
			control_revision: 0,
			control_source: aidash_domain::ControlSource::Tenant,
			causes: Default::default(),
			tenant_deletion: None,
			active_intervention: None,
			step: 0,
			observed_input_seq: 0,
			lease_owner: self.run_lease_token.map(|t| Uuid::from_u128(u128::from(t))),
		}
	}

	fn check_invariants(&mut self) {
		let active_workers: BTreeSet<u64> = self
			.workers
			.iter()
			.filter_map(|w| w.token.filter(|_| w.lease_until_tick > self.tick))
			.collect();
		let live_claimed: Vec<&ObSnap> = self
			.obligations
			.iter()
			.filter(|o| o.state == 1 && o.due_tick.is_some_and(|d| d > self.tick))
			.collect();
		if active_workers.len() > 1 || live_claimed.len() > 1 {
			self.dual_authority = true;
		}
		if let Some(tok) = self.run_lease_token
			&& self.run_lease_until > self.tick
			&& active_workers.iter().any(|w| *w != tok)
		{
			self.dual_authority = true;
		}
		// No dropped wake: a non-terminal, unleased Run must always retain an
		// unsettled obligation (pending, claimed, or deferred).
		let run_runnable = self.run_phase != 2
			&& (self.run_lease_token.is_none() || self.run_lease_until <= self.tick);
		if run_runnable && self.obligations.iter().all(|o| o.state == 3) {
			self.dropped_wake = true;
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
	Publish(usize),
	BrokerPurge,
	Deliver(usize, usize), // (broker_idx, worker_idx)
	DuplicateInBroker(usize),
	Tick,
	ReconcileClaim(usize),
	WorkerStep(usize, bool), // (worker_idx, complete)
	WorkerCrash(usize),
}

struct RunActivationModel;

impl Model for RunActivationModel {
	type State = World;
	type Action = Action;

	fn init_states(&self) -> Vec<World> {
		let slot = ObligationSlot::new_pending(Uuid::from_u128(1), 1, World::run_id(), 1, at(0));
		vec![World {
			run_phase: 0,
			run_revision: 1,
			run_lease_token: None,
			run_lease_until: 0,
			tick: 0,
			stream_first_seq: 1,
			next_seq: 1,
			next_token: 1,
			obligations: vec![ObSnap::from_slot(1, &slot)],
			broker: vec![],
			workers: [
				WorkerView {
					token: None,
					lease_until_tick: 0,
					capable: true,
				},
				WorkerView {
					token: None,
					lease_until_tick: 0,
					capable: false,
				},
			],
			dual_authority: false,
			stale_claim_won: false,
			dropped_wake: false,
		}]
	}

	fn actions(&self, s: &World, out: &mut Vec<Action>) {
		if s.dual_authority || s.stale_claim_won || s.dropped_wake {
			return;
		}
		for (i, ob) in s.obligations.iter().enumerate() {
			if matches!(ob.state, 0 | 2) && s.broker.len() < 3 && s.next_seq <= 4 {
				out.push(Action::Publish(i));
			}
			if ob.state == 1 && ob.due_tick.is_some_and(|d| d <= s.tick) {
				out.push(Action::ReconcileClaim(i));
			}
		}
		if s.stream_first_seq < s.next_seq {
			out.push(Action::BrokerPurge);
		}
		for bi in 0..s.broker.len() {
			if s.broker.len() < 3 {
				out.push(Action::DuplicateInBroker(bi));
			}
			for wi in 0..2 {
				out.push(Action::Deliver(bi, wi));
			}
		}
		for wi in 0..2 {
			if let Some(tok) = s.workers[wi].token
				&& s.run_lease_token == Some(tok)
				&& s.run_lease_until > s.tick
			{
				if s.obligations.len() < 2 {
					out.push(Action::WorkerStep(wi, false));
				}
				out.push(Action::WorkerStep(wi, true));
				out.push(Action::WorkerCrash(wi));
			}
		}
		if s.tick < 3 {
			out.push(Action::Tick);
		}
	}

	fn next_state(&self, s: &World, action: Action) -> Option<World> {
		let mut w = s.clone();
		let now = at(w.tick);
		match action {
			Action::Publish(idx) => {
				let ob = w.obligations.get(idx)?.clone();
				let slot = ob.to_slot(World::run_id());
				let pub_tok = Uuid::from_u128(900 + u128::from(w.next_seq));
				let prep = activation_next(
					slot,
					ObligationEvent::PreparePublication {
						token: pub_tok,
						publish_until: now + Duration::seconds(5),
						stream: Some(StreamView {
							created: base_time(),
							first_sequence: w.stream_first_seq,
						}),
					},
					now,
				)
				.ok()?;
				if !prep.effects.publish_to_broker {
					return None;
				}
				let seq = w.next_seq;
				w.next_seq += 1;
				let epoch = prep.slot.publication.epoch;
				let acked = activation_next(
					prep.slot,
					ObligationEvent::RecordPublished {
						token: pub_tok,
						epoch,
						sequence: seq,
						stream_created: Some(base_time()),
					},
					now,
				)
				.ok()?;
				w.obligations[idx] = ObSnap::from_slot(ob.id, &acked.slot);
				w.broker.push((ob.id, ob.generation, seq));
			}
			Action::BrokerPurge => {
				w.stream_first_seq = w.next_seq;
				w.broker.clear();
			}
			Action::DuplicateInBroker(bi) => {
				let msg = *w.broker.get(bi)?;
				w.broker.push(msg);
			}
			Action::Deliver(bi, wi) => {
				let (ob_id, generation, _seq) = w.broker.remove(bi);
				let idx = w.obligations.iter().position(|o| o.id == ob_id)?;
				let ob = w.obligations[idx].clone();
				let envelope = Envelope {
					version: 1,
					node_id: "n".into(),
					run_id: World::run_id(),
					activation_id: Uuid::from_u128(u128::from(ob_id)),
					generation,
				};
				let slot = ob.to_slot(World::run_id());
				if !ObligationSlot::holds_authority(&slot, Uuid::nil())
					&& slot.state.is_recorded()
					&& (ob.generation == generation)
				{
					// Already judged delivery (claimed/settled/deferred) is a no-op.
					return Some(w);
				}
				if ob.generation != generation || ob.run_id_mismatch() {
					w.stale_claim_won = true;
					return Some(w);
				}
				let has_newer = w
					.obligations
					.iter()
					.any(|o| o.generation > ob.generation && o.run_revision >= w.run_revision);
				let eval = activation_next(
					slot,
					ObligationEvent::EvaluateRun {
						run_exists: true,
						run_terminal: w.run_phase == 2,
						run_revision: w.run_revision,
						has_newer_transition: has_newer,
					},
					now,
				)
				.ok()?;
				if eval.effects.settled.is_some() {
					w.obligations[idx] = ObSnap::from_slot(ob.id, &eval.slot);
					w.check_invariants();
					return Some(w);
				}
				let _ = envelope;
				let lease_live = w.run_lease_token.is_some() && w.run_lease_until > w.tick;
				if !w.workers[wi].capable {
					let deferred = activation_next(
						eval.slot,
						ObligationEvent::Defer {
							reason: DeferReason::CapabilityMismatch,
							due_at: Some(at(w.tick + 1)),
						},
						now,
					)
					.ok()?;
					w.obligations[idx] = ObSnap::from_slot(ob.id, &deferred.slot);
					w.check_invariants();
					return Some(w);
				}
				let run_slot = w.to_run_slot();
				match evaluate_scheduling(&run_slot.scheduling(), now) {
					SchedulingDecision::ClaimableNow { due_at } if !lease_live => {
						assert!(due_at <= now);
						let tok = w.next_token;
						w.next_token += 1;
						let lease_until_tick = w.tick + 2;
						let claimed = activation_next(
							eval.slot,
							ObligationEvent::Claim {
								token: Uuid::from_u128(u128::from(tok)),
								run_revision: w.run_revision,
								lease_until: at(lease_until_tick),
								source: ClaimSource::Notification,
							},
							now,
						)
						.ok()?;
						if has_newer && w.run_revision > ob.run_revision {
							w.stale_claim_won = true;
						}
						w.obligations[idx] = ObSnap::from_slot(ob.id, &claimed.slot);
						w.run_lease_token = Some(tok);
						w.run_lease_until = lease_until_tick;
						w.workers[wi].token = Some(tok);
						w.workers[wi].lease_until_tick = lease_until_tick;
					}
					_ => {
						let deferred = activation_next(
							eval.slot,
							ObligationEvent::Defer {
								reason: DeferReason::SchedulingWait,
								due_at: Some(at(w.tick + 1)),
							},
							now,
						)
						.ok()?;
						w.obligations[idx] = ObSnap::from_slot(ob.id, &deferred.slot);
					}
				}
			}
			Action::ReconcileClaim(idx) => {
				let ob = w.obligations[idx].clone();
				let slot = ob.to_slot(World::run_id());
				let owner_matches = ob.lease_token == w.run_lease_token;
				let lease_live = owner_matches && w.run_lease_until > w.tick;
				let reconciled = activation_next(
					slot,
					ObligationEvent::ReconcileClaim {
						owner_still_matches: owner_matches,
						lease_live,
						lease_until: owner_matches.then_some(at(w.run_lease_until)),
					},
					now,
				)
				.ok()?;
				if reconciled.slot.state == ObligationState::Pending && !lease_live {
					w.run_lease_token = None;
					w.run_lease_until = 0;
					for worker in &mut w.workers {
						if worker.token == ob.lease_token {
							worker.token = None;
						}
					}
				}
				w.obligations[idx] = ObSnap::from_slot(ob.id, &reconciled.slot);
			}
			Action::WorkerStep(wi, complete) => {
				let tok = w.workers[wi].token?;
				if w.run_lease_token != Some(tok) || w.run_lease_until <= w.tick {
					return None;
				}
				let mut run_slot = w.to_run_slot();
				let event = if complete {
					run_slot.state = RunState::Completed(TerminalState {});
					RunEvent::StepSaved {
						kind: RunEventKind::Completed,
					}
				} else {
					run_slot.state = RunState::Thinking(Default::default());
					RunEvent::StepSaved {
						kind: RunEventKind::Thinking,
					}
				};
				let trans = run_next(run_slot, event, now).ok()?;
				run_slot = trans.slot;
				w.run_phase = match run_slot.state {
					RunState::Ready(_) => 0,
					RunState::Thinking(_) => 1,
					RunState::Completed(_) => 2,
					_ => 1,
				};
				w.run_revision += 1;
				if complete {
					w.run_lease_token = None;
					w.run_lease_until = 0;
					w.workers[wi].token = None;
					// Settle all active obligations when the Run completes.
					for ob in &mut w.obligations {
						if ob.state != 3 {
							let s = activation_next(
								ob.to_slot(World::run_id()),
								ObligationEvent::Settle {
									reason: SettleReason::Terminal,
								},
								now,
							)
							.ok()?;
							*ob = ObSnap::from_slot(ob.id, &s.slot);
						}
					}
				} else {
					// Supersede prior obligation with a newer generation and release lease.
					let new_id = (w.obligations.len() as u64) + 1;
					let new_gen = new_id as i64;
					let new_slot = ObligationSlot::new_pending(
						Uuid::from_u128(u128::from(new_id)),
						new_gen,
						World::run_id(),
						w.run_revision,
						now,
					);
					for ob in &mut w.obligations {
						if ob.lease_token == Some(tok) && ob.state != 3 {
							let s = activation_next(
								ob.to_slot(World::run_id()),
								ObligationEvent::Settle {
									reason: SettleReason::NewerTransition,
								},
								now,
							)
							.ok()?;
							*ob = ObSnap::from_slot(ob.id, &s.slot);
						}
					}
					w.obligations.push(ObSnap::from_slot(new_id, &new_slot));
					w.run_lease_token = None;
					w.run_lease_until = 0;
					w.workers[wi].token = None;
				}
			}
			Action::WorkerCrash(wi) => {
				w.workers[wi].token = None;
			}
			Action::Tick => {
				w.tick += 1;
			}
		}
		w.check_invariants();
		Some(w)
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always("at most one worker holds active authority", |_, s| {
				!s.dual_authority
			}),
			Property::<Self>::always("stale or superseded obligation never claims", |_, s| {
				!s.stale_claim_won
			}),
			Property::<Self>::always("no runnable run drops its wake", |_, s| !s.dropped_wake),
			Property::<Self>::sometimes("run reaches completion after recovery", |_, s| {
				s.run_phase == 2
			}),
		]
	}
}

trait ObIdExt {
	fn run_id_mismatch(&self) -> bool {
		false
	}
}
impl ObIdExt for ObSnap {}

#[test]
fn run_x_activation_model_holds_authority_and_no_dropped_wakes() {
	RunActivationModel
		.checker()
		.threads(1)
		.spawn_bfs()
		.join()
		.assert_properties();
}

#[test]
fn wait_graph_detects_non_cyclic_unowned_wait() {
	let mut graph = WaitGraph::default();
	let a = WaitNode::team("a");
	let b = WaitNode::team("b");
	graph.add_edge(a.clone(), b.clone(), WaitKind::Ask, "a waits on b");
	graph.register_node(a.clone(), ProgressOwner::Runnable);
	graph.register_node(b.clone(), ProgressOwner::Missing);
	let unowned = graph.find_unresolvable_waits();
	assert_eq!(unowned.len(), 2);
	assert!(
		unowned
			.iter()
			.any(|wait| wait.node == a && wait.terminal_blocker == b)
	);
	assert!(
		unowned
			.iter()
			.any(|wait| wait.node == b && wait.terminal_blocker == b)
	);
}
