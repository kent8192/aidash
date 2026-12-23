//! Execute the production reducer. Fingerprint only facts read by modeled
//! actions, plus invariant failures. Command keys and sequence numbers are
//! fresh on each edge, and duplicates are checked before quotienting.
use super::*;
use stateright::{Checker, Model, Property};
use std::{
	collections::BTreeSet,
	hash::{Hash, Hasher},
	time::{Duration, Instant},
};

fn part_task(item: usize, attempt: u32, slot: u8) -> Uuid {
	Uuid::from_u128(10_000 + 100 * item as u128 + 10 * u128::from(attempt) + u128::from(slot))
}

fn part_run(item: usize, attempt: u32, slot: u8) -> Uuid {
	Uuid::from_u128(20_000 + 100 * item as u128 + 10 * u128::from(attempt) + u128::from(slot))
}

fn digest_of(value: &impl serde::Serialize) -> u64 {
	struct HashWriter(std::collections::hash_map::DefaultHasher);
	impl std::io::Write for HashWriter {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0.write(buf);
			Ok(buf.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	let mut hw = HashWriter(std::collections::hash_map::DefaultHasher::new());
	serde_json::to_writer(&mut hw, value).unwrap();
	hw.0.finish()
}

fn state_body_digest(state: &State) -> u64 {
	struct HashWriter(std::collections::hash_map::DefaultHasher);
	impl std::io::Write for HashWriter {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0.write(buf);
			Ok(buf.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	let mut hw = HashWriter(std::collections::hash_map::DefaultHasher::new());
	serde_json::to_writer(
		&mut hw,
		&(
			state.sequence,
			state.revision,
			&state.playbook_instructions,
			&state.members,
			&state.draining,
			&state.queues,
			&state.work,
			&state.migrations,
			&state.node_migrations,
			&state.stopped,
			&state.orphaned_by,
			&state.inactive_participants,
		),
	)
	.unwrap();
	serde_json::to_writer(
		&mut hw,
		&(
			&state.ends_unconfirmed,
			&state.member_runs,
			&state.pending_nodes,
			&state.node_tasks,
			&state.used_tasks,
			&state.started_at,
			&state.last_change_at,
			&state.seen,
			&state.trace_id,
			&state.send_holds,
			&state.conductor_requests,
		),
	)
	.unwrap();
	hw.0.finish()
}

fn model_step(state: &mut State, change: Change) -> (Event, Vec<Effect>, Option<Refusal>) {
	let (event, effects, reason) = match decide(state, command(state, change)).unwrap() {
		Decision::Accepted {
			state: decided,
			event,
			effects,
			..
		} => {
			state.apply(&event).unwrap();
			assert_eq!(state_body_digest(&decided), state_body_digest(state));
			return (event, effects, None);
		}
		Decision::Refused { event, reason } => (event, Vec::new(), Some(reason)),
		Decision::Duplicate => panic!("fresh command reported duplicate"),
	};
	state.apply(&event).unwrap();
	(event, effects, reason)
}

#[derive(Clone, Debug)]
struct World {
	state: State,
	/// Outstanding ordinary work, alongside the three independent queue items.
	holder: Option<&'static str>,
	/// Two independent cancellation requests can arrive before either delivery.
	/// 0 = unsent, 1 = in flight, 2 = delivered.
	stops: [u8; 2],
	/// Next participant task slot to bind per item (capped at <= 2 per Item Task).
	part_slots: [u8; 3],
	/// Runs for which `Effect::CancelRun` has been emitted by `decide`.
	cancel_requested: BTreeSet<Uuid>,
	revived: bool,
	duplicate_changed: bool,
	settle_missed_run: bool,
	readmit_double_charged: bool,
}

impl World {
	fn signature(&self) -> impl Hash + PartialEq {
		let q = &self.state.queues["q"];
		let items: Vec<_> = q
			.state
			.items
			.iter()
			.map(|(id, i)| {
				let attempt = q.attempts.get(id).and_then(|m| m.get(&i.attempts));
				let runs: Vec<_> = attempt
					.map(|a| {
						a.runs
							.values()
							.filter(|r| !i.status.is_terminal() || r.is_live())
							.map(|r| (r.run, r.ended_phase.is_some()))
							.collect()
					})
					.unwrap_or_default();
				let judge_failures = if i.status.is_terminal() {
					0
				} else {
					attempt.map_or(0, |a| a.judge_failures)
				};
				(
					i.status as u8,
					i.attempts,
					i.child_task_id,
					i.judgment_hold,
					runs,
					judge_failures,
				)
			})
			.collect();
		let slot_1 = if q.state.items["1"].status.is_terminal() || q.state.items["1"].attempts > 1 {
			0
		} else {
			self.part_slots[1]
		};
		(
			items,
			self.state.stopped.is_some(),
			q.state.stopped,
			self.stops,
			slot_1,
			&self.cancel_requested,
			self.holder,
			(
				self.state.finished(),
				self.state.is_stop_settled(),
				self.state.ends_unconfirmed.len(),
				self.state.members.values().all(|m| m.stopped),
			),
			(
				self.revived,
				self.duplicate_changed,
				self.settle_missed_run,
				self.readmit_double_charged,
			),
		)
	}
}
impl PartialEq for World {
	fn eq(&self, other: &Self) -> bool {
		self.signature() == other.signature()
	}
}
impl Hash for World {
	fn hash<H: Hasher>(&self, h: &mut H) {
		self.signature().hash(h)
	}
}
#[derive(Debug, Clone, PartialEq)]
enum Action {
	Ask(&'static str),
	Answer,
	Take,
	BindParticipant(usize),
	DeliverRunEnd(Uuid, Uuid, aidash_domain::RunPhase),
	End(usize),
	Retry(usize),
	Readmit(usize),
	JudgeFail(usize),
	SendStop(usize),
	DeliverStop(usize),
}
struct JournalModel;
impl Model for JournalModel {
	type State = World;
	type Action = Action;
	fn init_states(&self) -> Vec<World> {
		let mut state = setup_members(3, &["a", "c", "d"]).0;
		accept(
			&mut state,
			Change::Routed(Route::HandedOff {
				text: "review".into(),
			}),
		);
		vec![World {
			state,
			holder: Some("a"),
			stops: [0, 0],
			part_slots: [0, 0, 0],
			cancel_requested: BTreeSet::new(),
			revived: false,
			duplicate_changed: false,
			settle_missed_run: false,
			readmit_double_charged: false,
		}]
	}
	fn actions(&self, w: &World, out: &mut Vec<Action>) {
		let q = &w.state.queues["q"];
		if w.holder.is_some() {
			out.push(Action::Answer);
		}
		if w.holder == Some("a") {
			out.push(Action::Ask("c"));
		}
		if q.state.runnable_count() > 0 && !q.state.window_full() {
			out.push(Action::Take);
		}
		let mut run_candidates: std::collections::BTreeMap<(Uuid, Uuid), bool> =
			std::collections::BTreeMap::new();
		for (k, i) in q.state.items.values().enumerate() {
			if i.status == Status::Running {
				// Up to 2 Participant Tasks on item 1 (attempt 1) to exercise <= 2 per Item Task,
				// Settle, Stop::Item, and Stop::Parent without multiplying across all 3 items.
				let cap = if i.attempts == 1 && k == 1 { 2 } else { 0 };
				if w.part_slots[k] < cap {
					out.push(Action::BindParticipant(k));
				}
				if k == 2 && i.attempts == 1 && !i.judgment_hold && w.holder.is_none() {
					out.push(Action::JudgeFail(k));
				}
				out.push(Action::End(k));
				out.push(Action::Retry(k));
			} else if k == 0
				&& i.attempts == 1
				&& i.status == Status::Pending
				&& !i.judgment_hold
				&& !q.state.stopped
				&& !q.state.window_full()
				&& w.state
					.current_attempt("q", &i.item_id)
					.is_some_and(|a| !a.item_task_ended)
			{
				out.push(Action::Readmit(k));
			}
			if let Some(attempts) = q.attempts.get(&i.item_id) {
				for (attempt_num, a) in attempts {
					for r in a.runs.values() {
						if r.is_live() {
							let can_complete = w.state.stopped.is_none()
								&& !q.state.stopped && i.status == Status::Running
								&& !a.item_task_ended && *attempt_num == i.attempts;
							run_candidates
								.entry((r.run, r.task))
								.and_modify(|v| *v |= can_complete)
								.or_insert(can_complete);
						}
					}
				}
			}
		}
		for r in w.state.member_runs.values() {
			if r.is_live() {
				let can_complete = w.state.stopped.is_none()
					&& w.state
						.members
						.values()
						.any(|m| m.run == Some(r.run) && !m.stopped);
				run_candidates
					.entry((r.run, r.task))
					.and_modify(|v| *v |= can_complete)
					.or_insert(can_complete);
			}
		}
		for e in &w.state.ends_unconfirmed {
			if e.kind == EndKind::Run {
				run_candidates.entry((e.id, e.task)).or_insert(false);
			}
		}
		for ((run, task), can_complete) in run_candidates {
			if can_complete {
				out.push(Action::DeliverRunEnd(
					run,
					task,
					aidash_domain::RunPhase::Completed,
				));
			}
			if w.cancel_requested.contains(&run) {
				out.push(Action::DeliverRunEnd(
					run,
					task,
					aidash_domain::RunPhase::Cancelled,
				));
			}
		}
		for (k, stage) in w.stops.iter().enumerate() {
			match stage {
				0 => out.push(Action::SendStop(k)),
				1 => out.push(Action::DeliverStop(k)),
				_ => {}
			}
		}
	}
	fn next_state(&self, old: &World, act: Action) -> Option<World> {
		let mut w = old.clone();
		let change = match act {
			Action::Ask(to) => {
				w.holder = Some(to);
				Change::Routed(Route::Asked {
					request_id: None,
					from: "a".into(),
					to: to.into(),
					thread: format!("a-{to}"),
					text: "review".into(),
				})
			}
			Action::Answer => {
				let from = w.holder.unwrap();
				w.holder = (from != "a").then_some("a");
				Change::Routed(Route::Answered {
					request_id: None,
					from: from.into(),
					node_task: None,
					text: "reviewed".into(),
				})
			}
			Action::Take => {
				let batch = take(&w.state);
				if let Change::Taken { tasks, .. } = &batch {
					for id in tasks.keys() {
						if let Some(old_task) = w.state.queues["q"].state.items[id].child_task_id {
							let mut reused = batch.clone();
							if let Change::Taken { tasks, .. } = &mut reused {
								tasks.insert(id.clone(), old_task);
							}
							w.revived |= !matches!(
								decide(&w.state, command(&w.state, reused)),
								Ok(Decision::Refused {
									reason: Refusal::DuplicateTask,
									..
								})
							);
						}
					}
				}
				batch
			}
			Action::BindParticipant(k) => {
				let item_rec = &w.state.queues["q"].state.items[&k.to_string()];
				let slot = w.part_slots[k];
				w.part_slots[k] += 1;
				Change::ItemParticipantBound {
					queue: "q".into(),
					item: k.to_string(),
					attempt: item_rec.attempts,
					participant: "d".into(),
					task: part_task(k, item_rec.attempts, slot),
					run: Some(part_run(k, item_rec.attempts, slot)),
					external_agent: None,
				}
			}
			Action::DeliverRunEnd(run, task, phase) => Change::RunEnded { run, task, phase },
			Action::End(i) | Action::Retry(i) => {
				let item = &w.state.queues["q"].state.items[&i.to_string()];
				settle(
					i,
					item.child_task_id.unwrap(),
					if matches!(act, Action::Retry(_)) {
						Outcome::Retry("retry".into())
					} else {
						done()
					},
				)
			}
			Action::Readmit(i) => {
				let item = &w.state.queues["q"].state.items[&i.to_string()];
				Change::Readmitted {
					queue: "q".into(),
					item: i.to_string(),
					attempt: item.attempts,
					task: item.child_task_id.unwrap(),
				}
			}
			Action::JudgeFail(i) => {
				let item = &w.state.queues["q"].state.items[&i.to_string()];
				Change::JudgeFailed {
					queue: "q".into(),
					item: i.to_string(),
					attempt: item.attempts,
					error: "judge error".into(),
				}
			}
			Action::SendStop(k) => {
				w.stops[k] = 1;
				return Some(w);
			}
			Action::DeliverStop(k) => {
				w.stops[k] = 2;
				if k == 0 {
					w.holder = None;
				}
				stop(if k == 0 { Stop::Parent } else { item_scope(1) })
			}
		};
		let live_runs_before_settle: Vec<Uuid> = match act {
			Action::End(i) | Action::Retry(i) => w
				.state
				.current_attempt("q", &i.to_string())
				.map(|a| {
					a.runs
						.values()
						.filter(|r| r.is_live())
						.map(|r| r.run)
						.collect()
				})
				.unwrap_or_default(),
			_ => Vec::new(),
		};
		let running_before = w.state.queues["q"].state.running_count();
		let (e, effects, r) = model_step(&mut w.state, change.clone());
		if !matches!(act, Action::DeliverStop(_)) {
			assert_eq!(r, None);
		}
		for eff in &effects {
			if let Effect::CancelRun { run } = eff {
				w.cancel_requested.insert(*run);
			}
		}
		w.cancel_requested.retain(|run| {
			w.state.has_unconfirmed_run_end(*run)
				|| w.state
					.member_runs
					.get(run)
					.is_some_and(aidash_domain::topology::journal::RunRecord::is_live)
				|| w.state.queues.values().any(|q| {
					q.attempts.values().flatten().any(|(_, a)| {
						a.runs
							.get(run)
							.is_some_and(aidash_domain::topology::journal::RunRecord::is_live)
					})
				})
		});
		for run in live_runs_before_settle {
			w.settle_missed_run |= !effects.contains(&Effect::CancelRun { run });
		}
		if matches!(act, Action::Readmit(_)) {
			let running_after = w.state.queues["q"].state.running_count();
			w.readmit_double_charged |= running_after != running_before + 1;
			let (_, _, dup_reason) = model_step(&mut w.state, change.clone());
			w.readmit_double_charged |= dup_reason != Some(Refusal::StaleHolder);
		}
		if matches!(act, Action::DeliverRunEnd(..)) {
			let before_attempts = digest_of(&w.state.queues["q"].attempts);
			let before_ends = w.state.ends_unconfirmed.clone();
			let before_finished = w.state.finished();
			let (_, _, dup_r) = model_step(&mut w.state, change);
			w.duplicate_changed |= dup_r.is_some()
				|| before_attempts != digest_of(&w.state.queues["q"].attempts)
				|| before_ends != w.state.ends_unconfirmed
				|| before_finished != w.state.finished();
		}
		let before = state_body_digest(&w.state);
		w.state.apply(&e).unwrap();
		w.duplicate_changed |= before != state_body_digest(&w.state);
		for (id, prior) in &old.state.queues["q"].state.items {
			let next = &w.state.queues["q"].state.items[id];
			w.revived |= prior.status.is_terminal()
				&& (next.status != prior.status || next.child_task_id != prior.child_task_id);
			w.revived |=
				next.attempts > prior.attempts && next.child_task_id == prior.child_task_id;
		}
		Some(w)
	}
	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always(
				"ended_work_never_returns_and_redo_requires_a_new_task",
				|_, w| !w.revived,
			),
			Property::<Self>::always("one_holder_and_stale_holder_write_refused", |_, w| {
				let mut holders = BTreeSet::new();
				if w.state.stopped.is_none()
					&& ["c"]
						.into_iter()
						.filter(|id| Some(*id) != w.holder)
						.any(|id| {
							let change = Change::Routed(Route::Answered {
								request_id: None,
								from: id.into(),
								node_task: None,
								text: "stale".into(),
							});
							!matches!(
								decide(&w.state, command(&w.state, change)),
								Ok(Decision::Refused {
									reason: Refusal::StaleHolder,
									..
								})
							)
						}) {
					return false;
				}
				w.state.queues["q"]
					.state
					.items
					.values()
					.filter(|i| i.status == Status::Running)
					.all(|i| {
						let idx = i.item_id.parse().unwrap();
						let stale = settle(idx, task(idx, i.attempts - 1), done());
						i.child_task_id == Some(task(idx, i.attempts))
							&& holders.insert(i.child_task_id)
							&& matches!(
								decide(&w.state, command(&w.state, stale)),
								Ok(Decision::Refused {
									reason: Refusal::StaleHolder,
									..
								})
							)
					})
			}),
			Property::<Self>::always("parent_stop_stops_every_descendant", |_, w| {
				w.stops[0] != 2
					|| (w.state.stopped.is_some()
						&& w.state.members.values().all(|m| m.stopped)
						&& w.state.queues.values().all(|q| {
							q.state.stopped
								&& q.state.items.values().all(|i| i.status.is_terminal())
						}))
			}),
			Property::<Self>::always("finished_exactly_when_all_items_ended", |_, w| {
				w.state.finished()
					== (w.holder.is_none()
						&& !w.state.has_live_item_runs()
						&& w.state.ends_unconfirmed.is_empty()
						&& !w.state.has_waiting_for_reply()
						&& w.state.queues["q"].state.items.values().all(|i| {
							matches!(
								i.status,
								Status::Completed | Status::Cancelled | Status::Failed
							)
						}))
			}),
			Property::<Self>::always("duplicate_delivery_is_idempotent", |_, w| {
				!w.duplicate_changed
			}),
			// (a) after a delivered stop every affected live Run has CancelRun requested and settles cleanly
			Property::<Self>::always("after_stop_eventually_no_live_run", |model, w| {
				let mut acts = Vec::new();
				model.actions(w, &mut acts);
				let no_run_end_enabled =
					!acts.iter().any(|a| matches!(a, Action::DeliverRunEnd(..)));
				let parent_ok = w.stops[0] != 2
					|| (w.state.queues["q"]
						.attempts
						.values()
						.flatten()
						.flat_map(|(_, a)| a.runs.values())
						.filter(|r| r.is_live())
						.all(|r| w.cancel_requested.contains(&r.run))
						&& w.state
							.member_runs
							.values()
							.filter(|r| r.is_live())
							.all(|r| w.cancel_requested.contains(&r.run))
						&& w.state
							.ends_unconfirmed
							.iter()
							.filter(|e| e.kind == EndKind::Run)
							.all(|e| w.cancel_requested.contains(&e.id))
						&& (!no_run_end_enabled
							|| (!w.state.has_live_runs() && w.state.ends_unconfirmed.is_empty())));
				let item_ok = w.stops[1] != 2 || {
					let q = &w.state.queues["q"];
					let item_live_runs: Vec<Uuid> = q
						.attempts
						.get("1")
						.into_iter()
						.flat_map(|m| m.values())
						.flat_map(|a| a.runs.values())
						.filter(|r| r.is_live())
						.map(|r| r.run)
						.collect();
					let item_all_cancelled = item_live_runs
						.iter()
						.all(|run| w.cancel_requested.contains(run));
					let item_end_deliverable = acts.iter().any(|a| {
						matches!(
							a,
							Action::DeliverRunEnd(run, _, _)
								if q.attempts
									.get("1")
									.is_some_and(|m| m.values().any(|at| at.runs.contains_key(run)))
						)
					});
					item_all_cancelled && (item_end_deliverable || item_live_runs.is_empty())
				};
				parent_ok && item_ok
			}),
			// (b) Finished => no live Item/Participant Task Run
			Property::<Self>::always("finished_implies_no_live_run", |_, w| {
				!w.state.finished()
					|| (!w.state.has_live_item_runs() && w.state.ends_unconfirmed.is_empty())
			}),
			// (c) Settle ends the item's Runs
			Property::<Self>::always("settle_ends_items_runs", |_, w| !w.settle_missed_run),
			// (d) re-admission never double-charges a slot
			Property::<Self>::always("readmission_never_double_charges_slot", |_, w| {
				!w.readmit_double_charged
			}),
			// (e) judge failure reaches JudgmentHold after 3 retries
			Property::<Self>::always("judge_failure_reaches_judgment_hold_after_3", |_, w| {
				w.state.queues["q"]
					.attempts
					.iter()
					.all(|(item_id, attempts)| {
						let row = &w.state.queues["q"].state.items[item_id];
						attempts.get(&row.attempts).is_none_or(|a| {
							if a.judge_failures >= 4 && !row.status.is_terminal() {
								row.judgment_hold
									&& row.status == Status::Pending
									&& a.judge_retry_at.is_none()
							} else {
								true
							}
						})
					})
			}),
		]
	}
}
#[test]
fn bounded_subnode_model() {
	let start = Instant::now();
	let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
	let checker = JournalModel
		.checker()
		.threads(threads)
		.timeout(Duration::from_secs(600))
		.spawn_bfs()
		.join();
	let elapsed = start.elapsed();
	eprintln!(
		"Subnode Journal: {} distinct states, {elapsed:?}",
		checker.unique_state_count()
	);
	checker.assert_properties();
	assert!(elapsed < Duration::from_secs(600), "model check timed out");
}

/// Conductor Requests (ADR 0240 §7(2)): the production Card ledger and the
/// production Subnode Journal run side by side, joined the way the Card
/// Writer joins them. A model-side oracle keeps every Run's inbox, what each
/// Run has read, and the durable records the effects asked for, so the
/// invariants are checked against delivered inputs rather than against the
/// ledger's own bookkeeping.
mod requests {
	use super::*;
	use aidash_domain::RunPhase;
	use aidash_domain::conductor_request::{
		ConductorRequestEffect as CrEffect, ConductorRequestId, ConductorRequestKind,
		ConductorRequestLedger, ConductorSeat, DeliveryState, ItemScope, JournalLink,
		LedgerCommand, LedgerRefusal, OpenRequest, ProposalTransition, ReaderRun, RecipientSeat,
		Reply, RequestOrigin, RequestRecipient, RequestResolutionOutcome, RequestStage,
		ResumeEligibility, TerminalClosure, WaitCommit,
	};
	use aidash_domain::topology::journal::RunRecord;
	use aidash_domain::topology::work_queue::execution::{ItemParticipantStatus, ItemSource};
	use std::collections::{BTreeMap, HashMap};
	use std::sync::{Arc, Mutex};

	const ACTIVE: AdmissionPolicy = AdmissionPolicy {
		conductor_requests: true,
	};
	const CARD: Uuid = Uuid::from_u128(0xca7d);
	const SUBNODE: Uuid = Uuid::from_u128(0x5b);
	const C1: Uuid = Uuid::from_u128(0xc1);
	const C2: Uuid = Uuid::from_u128(0xc2);
	const A1: Uuid = Uuid::from_u128(0xa1);
	const A2: Uuid = Uuid::from_u128(0xa2);
	const RESTARTED: Uuid = Uuid::from_u128(0xa7);
	const D_TASK: Uuid = Uuid::from_u128(0xd0);
	const D1: Uuid = Uuid::from_u128(0xd1);
	const D2: Uuid = Uuid::from_u128(0xd2);
	/// The item seat's next Task after its Run failed transiently.
	const D_RETRY: Uuid = Uuid::from_u128(0xd7);
	const MESSAGE: Uuid = Uuid::from_u128(0x3e55);
	const PROPOSAL: Uuid = Uuid::from_u128(0x9409);
	/// Any input that is not the reply: another Ask, a person, a notice, the
	/// wait ceiling.
	const UNRELATED: Uuid = Uuid::from_u128(0x0dd);
	const PARTICIPANT_RUNS: [Uuid; 4] = [A1, A2, D1, D2];

	/// The three requests of the model: a member's Conductor Question, an
	/// item Participant's Topology Request, and a person's Proposal.
	#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
	enum Req {
		Member,
		Item,
		Person,
	}

	impl Req {
		const ALL: [Req; 3] = [Req::Member, Req::Item, Req::Person];
		const PARTICIPANTS: [Req; 2] = [Req::Member, Req::Item];

		fn key(self) -> &'static str {
			match self {
				Req::Member => "journal:member-question",
				Req::Item => "journal:item-request",
				Req::Person => "graph-view:edit",
			}
		}

		fn id(self) -> ConductorRequestId {
			ConductorRequestId::mint(CARD, self.key())
		}

		fn scope() -> ItemScope {
			ItemScope {
				queue: "q".into(),
				item: "0".into(),
				attempt: 1,
			}
		}

		fn seat(self) -> RecipientSeat {
			match self {
				Req::Member => RecipientSeat {
					subnode: SUBNODE,
					participant: "a".into(),
					item: None,
				},
				Req::Item => RecipientSeat {
					subnode: SUBNODE,
					participant: "d".into(),
					item: Some(Self::scope()),
				},
				Req::Person => unreachable!("a person has no seat"),
			}
		}
	}

	#[derive(Clone, Debug, PartialEq, Eq, Hash)]
	enum CrAction {
		Intake(Req),
		ConductorStarts,
		ConductorBusy,
		ConductorFree,
		ConductorHandover,
		ConductorArrives,
		ConductorWait,
		Answer,
		Decline,
		/// `resolves` naming these requests, after invalid batches naming the
		/// same requests were refused whole.
		Resolve(Vec<Req>),
		Adopt,
		Reject,
		Migrate,
		Withdraw,
		Cancel(Req),
		StopOrigin(Req),
		DeliverPending(Req),
		Read(Uuid),
		Wait(Req),
		Resume(Req),
		/// The Journal records the seat's Run completing.
		RunEnds(Req),
		/// The Journal records the seat's Run failing; the seat is retried.
		RunFails(Req),
		/// The Card Writer reports that end to the ledger; a reply the Run had
		/// not read is owed again.
		RunEndReported(Req),
		/// The Journal binds the seat's next Run (restart or new item Run).
		Successor(Req),
		/// The Card Writer reports the successor to the ledger, which delivers
		/// what is owed.
		SuccessionReported(Req),
	}

	impl CrAction {
		/// Invariant 7 may not rely on the Conductor either: a Conductor that
		/// committed its own team wait takes no action until something wakes it.
		fn needs_conductor(&self) -> bool {
			matches!(
				self,
				CrAction::ConductorFree
					| CrAction::Answer
					| CrAction::Decline
					| CrAction::Resolve(_)
					| CrAction::Adopt
					| CrAction::Reject
					| CrAction::Migrate
			)
		}

		/// Invariant 6 may not rely on a person's action or a ceiling timer.
		/// Withdrawing a Proposal, cancelling a Task and stopping a
		/// Participant or item are a person's actions.
		fn is_normal(&self) -> bool {
			!matches!(
				self,
				CrAction::Withdraw | CrAction::Cancel(_) | CrAction::StopOrigin(_)
			)
		}
	}

	#[derive(Clone, Debug)]
	struct CrWorld {
		/// Shared between states until a Journal step changes it.
		journal: Arc<State>,
		/// `journal_fingerprint` of `journal`, refreshed by each Journal step.
		journal_print: u64,
		ledger: ConductorRequestLedger,
		/// The admission each request was opened with; derived from the
		/// ledger, so it is left out of the fingerprint.
		opens: BTreeMap<Req, OpenRequest>,
		/// Active inputs inserted into each Run (Participant and Conductor).
		inbox: BTreeMap<Uuid, BTreeSet<Uuid>>,
		/// Inputs each Participant Run has read.
		read: BTreeMap<Uuid, BTreeSet<Uuid>>,
		pending_wakes: BTreeSet<ConductorRequestId>,
		pending_deliveries: BTreeSet<ConductorRequestId>,
		closures: BTreeMap<ConductorRequestId, TerminalClosure>,
		withdrawn: BTreeSet<Uuid>,
		conductor_waiting: bool,
		/// Participant Runs that committed a wait on a request.
		waits: BTreeMap<Req, Uuid>,
		resumed: BTreeMap<Req, Uuid>,
		exited: BTreeSet<Req>,
		migrated: bool,
		faults: BTreeSet<&'static str>,
		fingerprint: u64,
	}

	/// The Journal facts the model reads, without history counters (sequence
	/// numbers, deduplication keys) or the constant Topology document, so
	/// states reached through a different number of host records merge.
	fn journal_fingerprint(state: &State) -> u64 {
		let references: BTreeMap<_, _> = state
			.conductor_requests
			.iter()
			.map(|(id, r)| {
				(
					id,
					(
						&r.kind,
						&r.participant,
						r.task,
						&r.item,
						r.proposal,
						&r.stage,
					),
				)
			})
			.collect();
		digest_of(&(
			(
				&state.members,
				&state.draining,
				&state.queues,
				&state.work,
				&state.stopped,
				&state.orphaned_by,
				&state.inactive_participants,
			),
			(
				&state.ends_unconfirmed,
				&state.member_runs,
				&state.pending_nodes,
				&state.node_tasks,
				&state.used_tasks,
				&state.send_holds,
			),
			references,
		))
	}

	fn ledger_projection(ledger: &ConductorRequestLedger) -> Value {
		let mut value = serde_json::to_value(ledger).unwrap();
		if let Some(Value::Object(requests)) = value.get_mut("requests") {
			for request in requests.values_mut() {
				if let Some(Value::Object(link)) = request.get_mut("journal") {
					link.remove("sequence");
				}
			}
		}
		value
	}

	impl CrWorld {
		fn seal(mut self) -> Self {
			let mut hasher = std::collections::hash_map::DefaultHasher::new();
			self.journal_print.hash(&mut hasher);
			digest_of(&ledger_projection(&self.ledger)).hash(&mut hasher);
			(
				&self.inbox,
				&self.read,
				&self.pending_wakes,
				&self.pending_deliveries,
				&self.closures,
				&self.withdrawn,
				self.conductor_waiting,
				&self.waits,
				&self.resumed,
				&self.exited,
				self.migrated,
				&self.faults,
			)
				.hash(&mut hasher);
			self.fingerprint = hasher.finish();
			self
		}

		fn fault(&mut self, label: &'static str) {
			self.faults.insert(label);
		}

		fn is_open(&self, req: Req) -> bool {
			self.ledger.request(req.id()).is_some_and(|r| r.is_open())
		}

		/// The Conductor Run holding the seat has the request's wake in its inbox.
		fn conductor_aware(&self, req: Req) -> bool {
			let run = match self.ledger.conductor() {
				ConductorSeat::Accepting { run } | ConductorSeat::Busy { run } => *run,
				_ => return false,
			};
			self.is_open(req)
				&& self
					.inbox
					.get(&run)
					.is_some_and(|inputs| inputs.contains(&req.id().conductor_wake_input(run)))
		}

		fn inbox_has(&self, run: Uuid, input: Uuid) -> bool {
			self.inbox
				.get(&run)
				.is_some_and(|inputs| inputs.contains(&input))
		}

		fn has_read(&self, run: Uuid, input: Uuid) -> bool {
			self.read
				.get(&run)
				.is_some_and(|inputs| inputs.contains(&input))
		}
	}

	impl PartialEq for CrWorld {
		fn eq(&self, other: &Self) -> bool {
			self.fingerprint == other.fingerprint
		}
	}

	impl Hash for CrWorld {
		fn hash<H: Hasher>(&self, hasher: &mut H) {
			self.fingerprint.hash(hasher)
		}
	}

	/// The seat's authorized Task and live Run in the Journal.
	fn live_run(journal: &State, req: Req) -> Option<(Uuid, Uuid)> {
		if journal.stopped.is_some() {
			return None;
		}
		match req {
			Req::Member => {
				let member = journal.members.get("a")?;
				let run = member.run?;
				(!member.stopped
					&& journal
						.member_runs
						.get(&run)
						.is_some_and(RunRecord::is_live))
				.then_some((member.task, run))
			}
			Req::Item => {
				let row = journal.queues.get("q")?.state.items.get("0")?;
				if row.status != Status::Running || row.attempts != 1 {
					return None;
				}
				let attempt = journal.current_attempt("q", "0")?;
				let seat = attempt.participants.get("d")?;
				let run = seat.run?;
				(!seat.ended && attempt.runs.get(&run).is_some_and(RunRecord::is_live))
					.then_some((seat.task, run))
			}
			Req::Person => None,
		}
	}

	fn open_command(w: &CrWorld, req: Req) -> Option<OpenRequest> {
		let link = Some(JournalLink {
			subnode: SUBNODE,
			sequence: w.journal.sequence + 1,
		});
		let (kind, origin, proposal, journal) = match req {
			Req::Member => {
				let (task, run) = live_run(&w.journal, req)?;
				(
					ConductorRequestKind::ConductorQuestion,
					RequestOrigin::TeamMember {
						subnode: SUBNODE,
						participant: "a".into(),
						task,
						run,
					},
					None,
					link,
				)
			}
			Req::Item => {
				let (task, run) = live_run(&w.journal, req)?;
				(
					ConductorRequestKind::TopologyRequest,
					RequestOrigin::WorkQueueParticipant {
						subnode: SUBNODE,
						queue: "q".into(),
						item_id: "0".into(),
						attempt: 1,
						source: ItemSource {
							task,
							run,
							attempt: 1,
						},
						participant: "d".into(),
						task,
						run,
					},
					None,
					link,
				)
			}
			Req::Person => (
				ConductorRequestKind::TopologyRequest,
				RequestOrigin::Person { message: MESSAGE },
				Some(PROPOSAL),
				None,
			),
		};
		Some(OpenRequest {
			admission_key: req.key().into(),
			kind,
			origin,
			proposal,
			text: "Add a reviewer".into(),
			journal,
		})
	}

	/// Decide and append one Journal command under the active contract.
	fn journal_step(w: &mut CrWorld, change: Change, sender: Option<Uuid>) -> Result<(), Refusal> {
		let mut command = command(&w.journal, change);
		command.sender_task = sender;
		match decide_with(&w.journal, command, ACTIVE).unwrap() {
			Decision::Accepted {
				state: decided,
				event,
				..
			} => {
				let journal = Arc::make_mut(&mut w.journal);
				journal.apply(&event).unwrap();
				let once = state_body_digest(journal);
				// At-least-once delivery of the stored row changes nothing.
				journal.apply(&event).unwrap();
				let twice = state_body_digest(journal);
				if state_body_digest(&decided) != once {
					w.fault("journal_decide_differs_from_replay");
				}
				if once != twice {
					w.fault("journal_replay_not_idempotent");
				}
				w.journal_print = journal_fingerprint(&w.journal);
				Ok(())
			}
			Decision::Refused { reason, .. } => Err(reason),
			Decision::Duplicate => panic!("fresh command reported duplicate"),
		}
	}

	fn effect_request(effect: &CrEffect) -> ConductorRequestId {
		match effect {
			CrEffect::WakeConductor { request, .. }
			| CrEffect::RecordPendingConductorWake { request }
			| CrEffect::DeliverResolution { request, .. }
			| CrEffect::RecordPendingDelivery { request }
			| CrEffect::CloseTerminally { request, .. }
			| CrEffect::WithdrawProposal { request, .. } => *request,
		}
	}

	/// Decide one ledger command, commit its effects, and check that replaying
	/// it changes nothing (ADR 0240 §7(2) 5).
	fn ledger_step(w: &mut CrWorld, command: LedgerCommand) -> Result<(), LedgerRefusal> {
		let before = w.ledger.clone();
		let effects = w.ledger.apply(command.clone())?;
		let committed = w.ledger.clone();
		if w.ledger.apply(command) != Ok(vec![]) || w.ledger != committed {
			w.fault("ledger_replay_not_idempotent");
			w.ledger = committed;
		}
		let ids: Vec<ConductorRequestId> = w.ledger.requests().map(|r| r.id()).collect();
		for id in ids {
			let count = |wanted: fn(&CrEffect) -> bool| {
				effects
					.iter()
					.filter(|e| effect_request(e) == id && wanted(e))
					.count()
			};
			let now_open = w.ledger.request(id).unwrap().is_open();
			match before.request(id) {
				None => {
					let wakes = count(|e| {
						matches!(
							e,
							CrEffect::WakeConductor { .. }
								| CrEffect::RecordPendingConductorWake { .. }
						)
					});
					if wakes != 1 {
						w.fault("intake_without_conductor_wake");
					}
				}
				Some(prior) if prior.is_open() && !now_open => {
					let commitments = count(|e| {
						matches!(
							e,
							CrEffect::DeliverResolution { .. }
								| CrEffect::RecordPendingDelivery { .. }
								| CrEffect::CloseTerminally { .. }
						)
					});
					if commitments != 1 {
						w.fault("resolution_without_delivery_commitment");
					}
				}
				_ => {}
			}
		}
		for effect in effects {
			match effect {
				CrEffect::WakeConductor {
					request,
					run,
					input,
				} => {
					w.inbox.entry(run).or_default().insert(input);
					w.pending_wakes.remove(&request);
					if *w.ledger.conductor() == (ConductorSeat::Accepting { run }) {
						w.conductor_waiting = false;
					}
				}
				CrEffect::RecordPendingConductorWake { request } => {
					w.pending_wakes.insert(request);
				}
				CrEffect::DeliverResolution {
					request,
					run,
					input,
					..
				} => {
					w.inbox.entry(run).or_default().insert(input);
					w.pending_deliveries.remove(&request);
					w.waits.retain(|_, waiting| *waiting != run);
				}
				CrEffect::RecordPendingDelivery { request } => {
					w.pending_deliveries.insert(request);
				}
				CrEffect::CloseTerminally {
					request,
					closure,
					notify,
				} => {
					w.closures.insert(request, closure);
					w.pending_deliveries.remove(&request);
					if let Some(notify) = notify {
						w.inbox.entry(notify.run).or_default().insert(notify.input);
						w.waits.retain(|_, waiting| *waiting != notify.run);
					}
				}
				CrEffect::WithdrawProposal { proposal, .. } => {
					w.withdrawn.insert(proposal);
				}
			}
		}
		Ok(())
	}

	fn expect_ledger(w: &mut CrWorld, command: LedgerCommand) {
		if ledger_step(w, command).is_err() {
			w.fault("ledger_refused_a_valid_command");
		}
	}

	fn expect_journal(w: &mut CrWorld, change: Change, sender: Option<Uuid>) {
		if journal_step(w, change, sender).is_err() {
			w.fault("journal_refused_a_valid_command");
		}
	}

	/// A refused command must leave the ledger untouched.
	fn expect_refusal(w: &mut CrWorld, command: LedgerCommand, refusal: LedgerRefusal) {
		if w.ledger.decide(command) != Err(refusal) {
			w.fault("invalid_command_admitted");
		}
	}

	/// The Journal ended an origin: the Card Writer records `OriginEnded`.
	fn mirror_origin_ends(w: &mut CrWorld, before: &State) {
		for (id, prior, stage) in w.journal.conductor_request_changes(before) {
			if stage != RequestStage::Closed || prior.is_none() {
				continue;
			}
			let Some(RequestRecipient::Participant { seat, task, .. }) =
				w.ledger.request(id).map(|r| r.recipient().clone())
			else {
				continue;
			};
			expect_ledger(
				w,
				LedgerCommand::OriginEnded {
					seat,
					task,
					reason: "The origin ended".into(),
				},
			);
		}
	}

	/// The Card Writer mirrors each ledger stage into the Journal reference.
	fn mirror_stages(w: &mut CrWorld) {
		for req in Req::PARTICIPANTS {
			let id = req.id();
			let Some(stage) = w.ledger.request(id).map(|r| r.stage()) else {
				continue;
			};
			let Some(current) = w
				.journal
				.conductor_requests
				.get(&id)
				.map(|r| r.stage.clone())
			else {
				continue;
			};
			if current == RequestStage::Closed || current == stage {
				continue;
			}
			expect_journal(
				w,
				Change::ConductorRequestStaged {
					request_id: id,
					stage,
				},
				None,
			);
		}
	}

	/// Drop records the invariants no longer read, so equal futures merge.
	fn normalize(w: &mut CrWorld) {
		let open: BTreeSet<ConductorRequestId> = w.ledger.open_requests().map(|r| r.id()).collect();
		w.pending_wakes.retain(|id| open.contains(id));
		for conductor in [C1, C2] {
			if let Some(inputs) = w.inbox.get_mut(&conductor) {
				inputs.retain(|input| {
					open.iter()
						.any(|id| id.conductor_wake_input(conductor) == *input)
				});
			}
		}
		w.inbox.retain(|_, inputs| !inputs.is_empty());
		w.read.retain(|_, inputs| !inputs.is_empty());
	}

	fn reader(seat: &RecipientSeat, task: Uuid, run: Uuid) -> ReaderRun<'_> {
		ReaderRun { seat, task, run }
	}

	/// The authorized Task and Run the ledger holds for the seat's request.
	fn ledger_holder(w: &CrWorld, req: Req) -> Option<(Uuid, Option<Uuid>)> {
		match w.ledger.request(req.id())?.recipient() {
			RequestRecipient::Participant { task, holder, .. } => Some((*task, holder.live())),
			RequestRecipient::ParentThread { .. } => None,
		}
	}

	/// The generation the ledger holds the seat in.
	fn seat_generation(w: &CrWorld, req: Req) -> u64 {
		w.ledger
			.request(req.id())
			.and_then(|request| request.recipient().holder())
			.unwrap()
			.generation
	}

	/// The Journal still counts `run` of the seat as live.
	fn journal_run_live(journal: &State, req: Req, run: Uuid) -> bool {
		match req {
			Req::Member => journal
				.member_runs
				.get(&run)
				.is_some_and(RunRecord::is_live),
			Req::Item => journal
				.current_attempt("q", "0")
				.and_then(|attempt| attempt.runs.get(&run))
				.is_some_and(RunRecord::is_live),
			Req::Person => false,
		}
	}

	/// The origin seat still exists in the Journal, whether or not its Run is live.
	fn origin_present(journal: &State, req: Req) -> bool {
		match req {
			Req::Member => journal.stopped.is_none() && !journal.members["a"].stopped,
			Req::Item => journal.queues["q"].state.items["0"].status == Status::Running,
			Req::Person => false,
		}
	}

	/// One model configuration: the requests it opens. Requests of different
	/// seats never interact except through the Conductor seat, so the model
	/// checks them in configurations instead of one product: a member's
	/// Conductor Question beside a person's Proposal, and an item
	/// Participant's Topology Request alone.
	struct ConductorRequestModel {
		requests: &'static [Req],
		/// The state graph the checker walks, recorded as it expands each
		/// state once, so invariant 6 is decided without a second search.
		graph: Mutex<StateGraph>,
	}

	#[derive(Default)]
	struct StateGraph {
		/// Every state reached, by fingerprint.
		states: HashMap<u64, Seen>,
		/// Transitions through normal actions, from and to a fingerprint, and
		/// whether only the Conductor could take them. Replaying a discovered
		/// path records its edges again.
		normal_edges: Vec<(u64, u64, bool)>,
	}

	#[derive(Clone, Copy)]
	struct Seen {
		settled: bool,
		/// The Conductor committed its own team wait in this state.
		conductor_waiting: bool,
	}

	/// Who may act on the way from a state to a settled one.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum Progress {
		/// Invariant 6: every state, with the Conductor running.
		Normal,
		/// Invariant 7: every state in which the Conductor waits, without it.
		WithoutConductor,
	}

	impl ConductorRequestModel {
		fn new(requests: &'static [Req]) -> Self {
			Self {
				requests,
				graph: Mutex::new(StateGraph::default()),
			}
		}

		/// `from` names the state left and, for a normal action, whether it
		/// needs the Conductor.
		fn record(&self, from: Option<(&CrWorld, Option<bool>)>, to: &CrWorld) {
			let seen = Seen {
				settled: settled(to),
				conductor_waiting: to.conductor_waiting,
			};
			let mut graph = self.graph.lock().unwrap();
			graph.states.entry(to.fingerprint).or_insert(seen);
			if let Some((from, Some(needs_conductor))) = from
				&& from.fingerprint != to.fingerprint
			{
				graph
					.normal_edges
					.push((from.fingerprint, to.fingerprint, needs_conductor));
			}
		}

		fn has(&self, req: Req) -> bool {
			self.requests.contains(&req)
		}

		fn participants(&self) -> impl Iterator<Item = Req> + '_ {
			Req::PARTICIPANTS.into_iter().filter(|req| self.has(*req))
		}
	}

	impl Model for ConductorRequestModel {
		type State = CrWorld;
		type Action = CrAction;

		fn init_states(&self) -> Vec<CrWorld> {
			let (mut journal, _) = setup_members(1, &["a", "c", "d"]);
			accept(&mut journal, dispatch(0));
			accept(
				&mut journal,
				Change::RunBound {
					participant: "a".into(),
					run: A1,
				},
			);
			accept(&mut journal, bind_seat("d", D_TASK, D1));
			let world = CrWorld {
				journal_print: journal_fingerprint(&journal),
				journal: Arc::new(journal),
				// No Conductor Run is up yet: intake records durable wakes.
				ledger: ConductorRequestLedger::new(CARD, ConductorSeat::Absent),
				opens: BTreeMap::new(),
				inbox: BTreeMap::new(),
				read: BTreeMap::new(),
				pending_wakes: BTreeSet::new(),
				pending_deliveries: BTreeSet::new(),
				closures: BTreeMap::new(),
				withdrawn: BTreeSet::new(),
				conductor_waiting: false,
				waits: BTreeMap::new(),
				resumed: BTreeMap::new(),
				exited: BTreeSet::new(),
				migrated: false,
				faults: BTreeSet::new(),
				fingerprint: 0,
			};
			let world = world.seal();
			self.record(None, &world);
			vec![world]
		}

		fn actions(&self, w: &CrWorld, out: &mut Vec<CrAction>) {
			for req in self.requests.iter().copied() {
				if !w.opens.contains_key(&req)
					&& let Some(open) = open_command(w, req)
					&& w.ledger.decide(LedgerCommand::Open(open)).is_ok()
				{
					out.push(CrAction::Intake(req));
				}
			}
			match w.ledger.conductor() {
				ConductorSeat::Absent => out.push(CrAction::ConductorStarts),
				ConductorSeat::Accepting { run } if *run == C1 => {
					out.push(CrAction::ConductorBusy);
					out.push(CrAction::ConductorHandover);
				}
				ConductorSeat::Busy { .. } => {
					out.push(CrAction::ConductorFree);
					out.push(CrAction::ConductorHandover);
				}
				ConductorSeat::HandingOver { .. } => out.push(CrAction::ConductorArrives),
				_ => {}
			}
			if matches!(w.ledger.conductor(), ConductorSeat::Accepting { .. })
				&& !w.conductor_waiting
			{
				// The Conductor tries to wait; the ledger refuses while any
				// request is undecided, which `next_state` checks.
				out.push(CrAction::ConductorWait);
			}
			if w.conductor_aware(Req::Member) {
				out.push(CrAction::Answer);
			}
			if w.conductor_aware(Req::Item) {
				out.push(CrAction::Decline);
			}
			let aware: Vec<Req> = self
				.participants()
				.filter(|req| w.conductor_aware(*req))
				.collect();
			for mask in 1..(1u32 << aware.len()) {
				out.push(CrAction::Resolve(
					aware
						.iter()
						.enumerate()
						.filter(|(bit, _)| mask & (1 << bit) != 0)
						.map(|(_, req)| *req)
						.collect(),
				));
			}
			if w.conductor_aware(Req::Person) {
				out.push(CrAction::Adopt);
				out.push(CrAction::Reject);
			}
			if w.is_open(Req::Person) {
				out.push(CrAction::Withdraw);
			}
			if !w.migrated
				&& w.opens.contains_key(&Req::Item)
				&& matches!(
					w.ledger.conductor(),
					ConductorSeat::Accepting { .. } | ConductorSeat::Busy { .. }
				) {
				out.push(CrAction::Migrate);
			}
			for req in self.participants() {
				let id = req.id();
				if w.is_open(req) {
					out.push(CrAction::Cancel(req));
				}
				if w.opens.contains_key(&req)
					&& w.journal
						.conductor_requests
						.get(&id)
						.is_some_and(|r| r.stage != RequestStage::Closed)
					&& origin_present(&w.journal, req)
				{
					out.push(CrAction::StopOrigin(req));
				}
				let request = w.ledger.request(id);
				if request.is_some_and(|r| r.stage() == RequestStage::PendingDelivery) {
					// The Card-scoped sweep retries every owed delivery.
					out.push(CrAction::DeliverPending(req));
				}
				if let Some((_, Some(run))) = ledger_holder(w, req)
					&& !journal_run_live(&w.journal, req, run)
				{
					out.push(CrAction::RunEndReported(req));
				}
				// The successor may be reported before the end of the Run it
				// replaces, or after it.
				if let Some((_, held)) = ledger_holder(w, req)
					&& live_run(&w.journal, req).is_some_and(|(_, run)| held != Some(run))
				{
					out.push(CrAction::SuccessionReported(req));
				}
				if let (Some(request), Some((task, run))) = (request, live_run(&w.journal, req))
					&& !w.resumed.contains_key(&req)
					&& !w.exited.contains(&req)
				{
					let seat = req.seat();
					let reader = reader(&seat, task, run);
					if !w.waits.contains_key(&req)
						&& matches!(
							request.participant_wait_commit(&reader),
							WaitCommit::Wait | WaitCommit::ParkOnPendingDelivery
						) {
						out.push(CrAction::Wait(req));
					}
					if matches!(
						request.resume_eligibility(&reader, |input| w.has_read(run, input)),
						ResumeEligibility::Resume | ResumeEligibility::Terminal(_)
					) {
						out.push(CrAction::Resume(req));
					}
				}
			}
			for run in PARTICIPANT_RUNS {
				let live = self
					.participants()
					.any(|req| live_run(&w.journal, req).is_some_and(|(_, r)| r == run));
				let unread = w
					.inbox
					.get(&run)
					.is_some_and(|inputs| inputs.iter().any(|input| !w.has_read(run, *input)));
				if live && unread {
					out.push(CrAction::Read(run));
				}
			}
			if self.has(Req::Member) {
				if live_run(&w.journal, Req::Member).is_some_and(|(_, run)| run == A1) {
					out.push(CrAction::RunEnds(Req::Member));
					out.push(CrAction::RunFails(Req::Member));
				}
				let member = &w.journal.members["a"];
				if w.journal.stopped.is_none()
					&& !member.stopped
					&& member.run == Some(A1)
					&& !w.journal.member_runs[&A1].is_live()
				{
					out.push(CrAction::Successor(Req::Member));
				}
			}
			if self.has(Req::Item) {
				if live_run(&w.journal, Req::Item).is_some_and(|(_, run)| run == D1) {
					out.push(CrAction::RunEnds(Req::Item));
					out.push(CrAction::RunFails(Req::Item));
				}
				let row = &w.journal.queues["q"].state.items["0"];
				if row.status == Status::Running
					&& let Some(attempt) = w.journal.current_attempt("q", "0")
					&& let Some(seat) = attempt.participants.get("d")
					&& seat.run == Some(D1)
					&& !seat.ended && !attempt.runs[&D1].is_live()
				{
					out.push(CrAction::Successor(Req::Item));
				}
			}
		}

		fn next_state(&self, old: &CrWorld, action: CrAction) -> Option<CrWorld> {
			let normal = action.is_normal().then(|| action.needs_conductor());
			let mut w = old.clone();
			match action {
				CrAction::Intake(req) => {
					let open = open_command(&w, req).unwrap();
					let id = req.id();
					match req {
						Req::Member => {
							let (task, _) = live_run(&w.journal, req).unwrap();
							expect_journal(
								&mut w,
								Change::Routed(Route::ConductorAsked {
									from: "a".into(),
									request_id: id,
									text: open.text.clone(),
									item: None,
								}),
								Some(task),
							);
						}
						Req::Item => {
							let (task, _) = live_run(&w.journal, req).unwrap();
							expect_journal(
								&mut w,
								Change::Routed(Route::TopologyRequested {
									from: "d".into(),
									message: Uuid::from_u128(0x77),
									reason: open.text.clone(),
									request_id: Some(id),
									item: Some(Req::scope()),
								}),
								Some(task),
							);
						}
						Req::Person => {}
					}
					expect_ledger(&mut w, LedgerCommand::Open(open.clone()));
					w.opens.insert(req, open);
				}
				CrAction::ConductorStarts => seat(&mut w, ConductorSeat::Accepting { run: C1 }),
				CrAction::ConductorBusy => seat(&mut w, ConductorSeat::Busy { run: C1 }),
				CrAction::ConductorFree => seat(&mut w, ConductorSeat::Accepting { run: C1 }),
				CrAction::ConductorHandover => {
					// The previous Conductor Run ends with its inbox.
					w.inbox.remove(&C1);
					seat(&mut w, ConductorSeat::HandingOver { previous: Some(C1) });
				}
				CrAction::ConductorArrives => seat(&mut w, ConductorSeat::Accepting { run: C2 }),
				CrAction::ConductorWait => match w.ledger.conductor_may_wait() {
					Ok(()) => w.conductor_waiting = true,
					// A racing intake was committed first: the wait is
					// refused and the Conductor keeps running.
					Err(undecided) => {
						let open: Vec<_> = w.ledger.open_requests().map(|r| r.id()).collect();
						if undecided.is_empty() || undecided != open {
							w.fault("conductor_wait_refused_without_open_requests");
						}
					}
				},
				CrAction::Answer => expect_ledger(
					&mut w,
					LedgerCommand::Reply {
						request: Req::Member.id(),
						reply: Reply::Answer("Use the shared fixture".into()),
					},
				),
				CrAction::Decline => expect_ledger(
					&mut w,
					LedgerCommand::Reply {
						request: Req::Item.id(),
						reply: Reply::Decline("Out of scope".into()),
					},
				),
				CrAction::Resolve(reqs) => {
					let ids: Vec<ConductorRequestId> = reqs.iter().map(|req| req.id()).collect();
					let first = ids[0];
					// Invalid batches are refused whole and change nothing.
					let mut invalid = vec![(
						ids.iter().copied().chain([first]).collect::<Vec<_>>(),
						LedgerRefusal::Duplicate(first),
					)];
					if w.opens.contains_key(&Req::Person) {
						invalid.push((
							ids.iter().copied().chain([Req::Person.id()]).collect(),
							LedgerRefusal::ProposalLinked(Req::Person.id()),
						));
					}
					if let Some(unknown) =
						Req::ALL.into_iter().find(|req| !w.opens.contains_key(req))
					{
						invalid.push((
							ids.iter().copied().chain([unknown.id()]).collect(),
							LedgerRefusal::UnknownRequest(unknown.id()),
						));
					}
					for (resolves, refusal) in invalid {
						expect_refusal(
							&mut w,
							LedgerCommand::ResolveByChange {
								operation: "apply".into(),
								resolves,
								change: "topology v2".into(),
							},
							refusal,
						);
					}
					expect_ledger(
						&mut w,
						LedgerCommand::ResolveByChange {
							operation: "apply".into(),
							resolves: ids,
							change: "topology v2".into(),
						},
					);
				}
				CrAction::Adopt | CrAction::Reject | CrAction::Withdraw => {
					let person = Req::Person.id();
					// Only the Proposal's own transitions close it.
					expect_refusal(
						&mut w,
						LedgerCommand::Reply {
							request: person,
							reply: Reply::Decline("No".into()),
						},
						LedgerRefusal::ProposalLinked(person),
					);
					expect_refusal(
						&mut w,
						LedgerCommand::Cancel {
							request: person,
							reason: "No".into(),
						},
						LedgerRefusal::ProposalLinked(person),
					);
					let transition = match action {
						CrAction::Adopt => ProposalTransition::Adopt {
							change: "plan v2".into(),
						},
						CrAction::Reject => ProposalTransition::Reject {
							reason: "Too broad".into(),
						},
						_ => ProposalTransition::Withdraw {
							reason: "Withdrawn by the person".into(),
						},
					};
					expect_ledger(
						&mut w,
						LedgerCommand::Proposal {
							proposal: PROPOSAL,
							transition,
						},
					);
				}
				CrAction::Migrate => {
					w.migrated = true;
					expect_ledger(
						&mut w,
						LedgerCommand::MigrateItem {
							subnode: SUBNODE,
							item: Req::scope(),
							successor_attempt: 2,
							migration: "migration-1".into(),
						},
					);
				}
				CrAction::Cancel(req) => expect_ledger(
					&mut w,
					LedgerCommand::Cancel {
						request: req.id(),
						reason: "Task cancelled".into(),
					},
				),
				CrAction::StopOrigin(req) => {
					let before = w.journal.clone();
					let scope = match req {
						Req::Member => Stop::Participant("a".into()),
						_ => item_scope(0),
					};
					expect_journal(&mut w, stop(scope), None);
					mirror_origin_ends(&mut w, &before);
				}
				CrAction::DeliverPending(req) => {
					let idle = matches!(ledger_holder(&w, req), Some((_, None)));
					let before = w.ledger.clone();
					expect_ledger(&mut w, LedgerCommand::DeliverPending { request: req.id() });
					// Without a live Run the retry keeps the delivery owed.
					if idle && w.ledger != before {
						w.fault("delivery_retried_without_a_run");
					}
				}
				CrAction::Read(run) => {
					let inputs = w.inbox.get(&run).cloned().unwrap_or_default();
					w.read.entry(run).or_default().extend(inputs);
					for req in Req::PARTICIPANTS {
						let delivered =
							w.ledger.request(req.id()).and_then(|r| match r.delivery() {
								Some(DeliveryState::Delivered {
									run: target,
									input,
									observed: false,
									..
								}) if *target == run => Some(*input),
								_ => None,
							});
						if let Some(input) = delivered
							&& w.has_read(run, input)
						{
							expect_ledger(
								&mut w,
								LedgerCommand::ReplyObserved {
									request: req.id(),
									run,
									input,
								},
							);
						}
					}
				}
				CrAction::Wait(req) => {
					let (_, run) = live_run(&w.journal, req).unwrap();
					if w.inbox_has(run, req.id().resolution_input(run)) {
						w.fault("wait_committed_on_a_delivered_reply");
					}
					w.waits.insert(req, run);
				}
				CrAction::Resume(req) => {
					let (task, run) = live_run(&w.journal, req).unwrap();
					let seat = req.seat();
					let reader = reader(&seat, task, run);
					let request = w.ledger.request(req.id()).unwrap();
					match request.resume_eligibility(&reader, |input| w.has_read(run, input)) {
						ResumeEligibility::Resume => {
							let input = req.id().resolution_input(run);
							if !(w.inbox_has(run, input)
								&& w.has_read(run, input)
								&& request.recipient().authorizes(&reader))
							{
								w.fault("resumed_without_an_observed_delivery");
							}
							w.resumed.insert(req, run);
						}
						ResumeEligibility::Terminal(_) => {
							w.exited.insert(req);
						}
						_ => unreachable!("only enabled when resumable"),
					}
					w.waits.remove(&req);
				}
				CrAction::RunEnds(req) | CrAction::RunFails(req) => {
					let (task, run) = live_run(&w.journal, req).unwrap();
					let before = w.journal.clone();
					let failed = matches!(action, CrAction::RunFails(_));
					if failed && req == Req::Item {
						// The host classifies the failure before it records the end.
						expect_journal(
							&mut w,
							Change::ItemParticipantUpdated {
								queue: "q".into(),
								item: "0".into(),
								attempt: 1,
								participant: "d".into(),
								status: ItemParticipantStatus::RetryPending,
								wait_reason: None,
							},
							None,
						);
					}
					expect_journal(
						&mut w,
						Change::RunEnded {
							run,
							task,
							phase: if failed {
								RunPhase::Failed
							} else {
								RunPhase::Completed
							},
						},
						None,
					);
					w.waits.retain(|_, waiting| *waiting != run);
					mirror_origin_ends(&mut w, &before);
				}
				CrAction::RunEndReported(req) => {
					let (task, run) = ledger_holder(&w, req).unwrap();
					let generation = seat_generation(&w, req);
					expect_ledger(
						&mut w,
						LedgerCommand::RecipientRunEnded {
							seat: req.seat(),
							task,
							run: run.unwrap(),
							generation,
						},
					);
				}
				CrAction::SuccessionReported(req) => {
					let (previous_task, _) = ledger_holder(&w, req).unwrap();
					let previous_generation = seat_generation(&w, req);
					let (task, run) = live_run(&w.journal, req).unwrap();
					expect_ledger(
						&mut w,
						LedgerCommand::RecipientSucceeded {
							seat: req.seat(),
							previous_task,
							previous_generation,
							task,
							run,
						},
					);
					// A delayed report naming the replaced Run never takes the
					// seat back.
					let replaced = match req {
						Req::Member => A1,
						_ => D1,
					};
					if run != replaced {
						expect_refusal(
							&mut w,
							LedgerCommand::RecipientSucceeded {
								seat: req.seat(),
								previous_task: task,
								previous_generation: 0,
								task: previous_task,
								run: replaced,
							},
							LedgerRefusal::StaleSuccession {
								participant: req.seat().participant,
							},
						);
					}
				}
				CrAction::Successor(req) => {
					let before = w.journal.clone();
					let change = match req {
						Req::Member => Change::MemberRestarted {
							participant: "a".into(),
							previous: w.journal.members["a"].task,
							task: RESTARTED,
							run: A2,
						},
						_ if w.journal.current_attempt("q", "0").unwrap().participants["d"]
							.status == ItemParticipantStatus::RetryPending =>
						{
							bind_seat("d", D_RETRY, D2)
						}
						_ => Change::ItemRunBound {
							queue: "q".into(),
							item: "0".into(),
							attempt: 1,
							task: D_TASK,
							run: D2,
						},
					};
					expect_journal(&mut w, change, None);
					mirror_origin_ends(&mut w, &before);
				}
			}
			mirror_stages(&mut w);
			normalize(&mut w);
			let next = w.seal();
			self.record(Some((old, normal)), &next);
			Some(next)
		}

		fn properties(&self) -> Vec<Property<Self>> {
			let mut properties = vec![
				Property::<Self>::always(
					"1_every_open_request_has_a_live_owner_and_a_conductor_wake",
					|_, w| open_requests_are_owned(w),
				),
				Property::<Self>::always("2_every_resolution_commits_its_delivery", |_, w| {
					resolutions_are_committed(w)
				}),
				Property::<Self>::always(
					"3_no_participant_resumes_before_an_observed_delivery",
					|_, w| resumes_are_observed(w),
				),
				Property::<Self>::always("4_no_participant_waits_on_a_delivered_reply", |_, w| {
					waits_are_never_on_delivered_replies(w)
				}),
				Property::<Self>::always(
					"5_replayed_intake_and_resolution_change_nothing",
					|_, w| replays_change_nothing(w),
				),
				Property::<Self>::always("journal_and_card_ledger_agree", |_, w| {
					journal_agrees_with_ledger(w)
				}),
				Property::<Self>::sometimes("declined", |_, w| {
					has_outcome(w, |o| {
						matches!(o, RequestResolutionOutcome::Declined { .. })
					})
				}),
				Property::<Self>::sometimes("resolved_by_change", |_, w| {
					has_outcome(w, |o| {
						matches!(o, RequestResolutionOutcome::ResolvedByChange { .. })
					})
				}),
				Property::<Self>::sometimes("cancelled", |_, w| {
					has_outcome(w, |o| {
						matches!(o, RequestResolutionOutcome::Cancelled { .. })
					})
				}),
				Property::<Self>::sometimes("origin_ended", |_, w| {
					has_outcome(w, |o| {
						matches!(o, RequestResolutionOutcome::OriginEnded { .. })
					})
				}),
				Property::<Self>::sometimes("redelivered_to_a_successor_run", |_, w| {
					w.ledger.requests().any(|r| {
						matches!(
							r.delivery(),
							Some(DeliveryState::Delivered { run, observed: true, .. })
								if *run == A2 || *run == D2
						)
					})
				}),
				Property::<Self>::sometimes("a_participant_resumes", |_, w| !w.resumed.is_empty()),
				Property::<Self>::sometimes("a_participant_exits_on_a_terminal_closure", |_, w| {
					!w.exited.is_empty()
				}),
				Property::<Self>::sometimes("delivery_waits_durably", |_, w| {
					!w.pending_deliveries.is_empty()
				}),
				Property::<Self>::sometimes("conductor_wake_waits_durably", |_, w| {
					!w.pending_wakes.is_empty()
				}),
				Property::<Self>::sometimes("conductor_commits_a_wait", |_, w| w.conductor_waiting),
				Property::<Self>::sometimes("participant_commits_a_wait", |_, w| {
					!w.waits.is_empty()
				}),
				// The Card Writer records a successor before it answers it, so a
				// Run the ledger does not know yet never commits a wait.
				Property::<Self>::sometimes(
					"a_successor_is_refused_a_wait_until_it_is_recorded",
					|_, w| {
						Req::PARTICIPANTS.into_iter().any(|req| {
							let (Some(request), Some((task, run))) =
								(w.ledger.request(req.id()), live_run(&w.journal, req))
							else {
								return false;
							};
							matches!(ledger_holder(w, req), Some((held, _)) if held == task)
								&& request.participant_wait_commit(&reader(&req.seat(), task, run))
									== WaitCommit::NotRecipient
						})
					},
				),
				Property::<Self>::sometimes(
					"a_reply_delivered_to_an_ended_run_is_owed_again",
					|_, w| {
						w.ledger.requests().any(|r| {
							r.delivery() == Some(&DeliveryState::PendingDelivery)
								&& PARTICIPANT_RUNS
									.into_iter()
									.any(|run| w.inbox_has(run, r.id().resolution_input(run)))
						})
					},
				),
				Property::<Self>::sometimes(
					"the_conductor_is_refused_a_wait_while_a_request_is_undecided",
					|_, w| {
						matches!(w.ledger.conductor(), ConductorSeat::Accepting { .. })
							&& !w.conductor_waiting
							&& w.ledger.conductor_may_wait().is_err()
					},
				),
			];
			if self.has(Req::Member) {
				properties.push(Property::<Self>::sometimes("answered", |_, w| {
					has_outcome(w, |o| {
						matches!(o, RequestResolutionOutcome::Answered { .. })
					})
				}));
			}
			if self.has(Req::Item) {
				properties.push(Property::<Self>::sometimes(
					"migrated_to_successor",
					|_, w| {
						has_outcome(w, |o| {
							matches!(o, RequestResolutionOutcome::MigratedToSuccessor { .. })
						})
					},
				));
			}
			if self.has(Req::Person) {
				properties.push(Property::<Self>::sometimes(
					"a_person_request_is_published_to_the_parent_thread",
					|_, w| {
						w.closures
							.values()
							.any(|closure| matches!(closure, TerminalClosure::PersonOrigin { .. }))
					},
				));
			}
			properties
		}
	}

	fn seat(w: &mut CrWorld, seat: ConductorSeat) {
		w.conductor_waiting = false;
		expect_ledger(w, LedgerCommand::ConductorSeatChanged(seat));
	}

	fn has_outcome(w: &CrWorld, wanted: fn(&RequestResolutionOutcome) -> bool) -> bool {
		w.ledger.requests().any(|r| r.outcome().is_some_and(wanted))
	}

	fn open_requests_are_owned(w: &CrWorld) -> bool {
		w.ledger.open_requests().all(|request| {
			let id = request.id();
			let owner = match request.origin() {
				RequestOrigin::Person { message } => {
					*request.recipient() == RequestRecipient::ParentThread { message: *message }
				}
				origin => {
					let seat = origin.seat().unwrap();
					Req::PARTICIPANTS
						.into_iter()
						.find(|req| req.id() == id)
						.is_some_and(|req| origin_present(&w.journal, req))
						&& w.journal
							.conductor_requests
							.get(&id)
							.is_some_and(|r| r.stage == RequestStage::Open)
						&& matches!(request.recipient(), RequestRecipient::Participant { seat: s, .. } if *s == seat)
				}
			};
			let woken = match w.ledger.conductor() {
				ConductorSeat::Accepting { run } => {
					w.inbox_has(*run, id.conductor_wake_input(*run))
				}
				ConductorSeat::Busy { run } => {
					w.inbox_has(*run, id.conductor_wake_input(*run)) || w.pending_wakes.contains(&id)
				}
				ConductorSeat::Absent | ConductorSeat::HandingOver { .. } => {
					w.pending_wakes.contains(&id)
				}
			};
			owner && woken
		}) && !w.faults.contains("intake_without_conductor_wake")
			// A Conductor that committed a wait holds no undecided request.
			&& (!w.conductor_waiting || w.ledger.open_requests().next().is_none())
	}

	fn resolutions_are_committed(w: &CrWorld) -> bool {
		!w.faults.contains("resolution_without_delivery_commitment")
			&& w.ledger.requests().all(|request| {
				let id = request.id();
				match request.delivery() {
					None => true,
					Some(DeliveryState::PendingDelivery) => w.pending_deliveries.contains(&id),
					Some(DeliveryState::Delivered { run, input, .. }) => w.inbox_has(*run, *input),
					Some(DeliveryState::TerminalClosure(closure)) => {
						w.closures.get(&id) == Some(closure)
					}
				}
			})
	}

	fn resumes_are_observed(w: &CrWorld) -> bool {
		!w.faults.contains("resumed_without_an_observed_delivery")
			&& Req::PARTICIPANTS.into_iter().all(|req| {
				let (Some(request), Some((task, run))) =
					(w.ledger.request(req.id()), live_run(&w.journal, req))
				else {
					return true;
				};
				let seat = req.seat();
				let reader = reader(&seat, task, run);
				// A wake by anything but the reply never resumes the Run.
				request.resume_eligibility(&reader, |input| input == UNRELATED)
					!= ResumeEligibility::Resume
					|| matches!(
						request.delivery(),
						Some(DeliveryState::Delivered { run: target, observed: true, .. }) if *target == run
					)
			})
	}

	fn waits_are_never_on_delivered_replies(w: &CrWorld) -> bool {
		!w.faults.contains("wait_committed_on_a_delivered_reply")
			&& Req::PARTICIPANTS.into_iter().all(|req| {
				let (Some(request), Some((task, run))) =
					(w.ledger.request(req.id()), live_run(&w.journal, req))
				else {
					return true;
				};
				let seat = req.seat();
				let reader = reader(&seat, task, run);
				!w.inbox_has(run, req.id().resolution_input(run))
					|| !matches!(
						request.participant_wait_commit(&reader),
						WaitCommit::Wait | WaitCommit::ParkOnPendingDelivery
					)
			})
			// A delivery always wakes a Run waiting on it.
			&& w
				.waits
				.iter()
				.all(|(req, run)| !w.inbox_has(*run, req.id().resolution_input(*run)))
	}

	fn replays_change_nothing(w: &CrWorld) -> bool {
		[
			"ledger_replay_not_idempotent",
			"journal_replay_not_idempotent",
			"journal_decide_differs_from_replay",
		]
		.into_iter()
		.all(|label| !w.faults.contains(label))
			&& w.opens.values().all(|open| {
				w.ledger
					.decide(LedgerCommand::Open(open.clone()))
					.is_ok_and(|(next, effects)| next == w.ledger && effects.is_empty())
			})
	}

	fn journal_agrees_with_ledger(w: &CrWorld) -> bool {
		let mirrored = Req::PARTICIPANTS.into_iter().all(|req| {
			let Some(request) = w.ledger.request(req.id()) else {
				return !w.journal.conductor_requests.contains_key(&req.id());
			};
			let Some(reference) = w.journal.conductor_requests.get(&req.id()) else {
				return false;
			};
			if reference.stage == RequestStage::Closed {
				!request.stage().is_outstanding()
			} else {
				reference.stage == request.stage()
			}
		});
		let settles = !w.journal.item_awaits_conductor("q", "0")
			|| w.journal.queues["q"].state.items["0"].status != Status::Running
			|| matches!(
				decide(
					&w.journal,
					command(&w.journal, settle(0, task(0, 1), done()))
				),
				Ok(Decision::Refused {
					reason: Refusal::ConductorRequestsOpen,
					..
				})
			);
		mirrored
			&& settles
			&& (!w.journal.has_outstanding_conductor_requests() || !w.journal.finished())
			&& [
				"ledger_refused_a_valid_command",
				"journal_refused_a_valid_command",
				"invalid_command_admitted",
				"conductor_wait_refused_without_open_requests",
				"delivery_retried_without_a_run",
			]
			.into_iter()
			.all(|label| !w.faults.contains(label))
	}

	/// Good: nothing is undecided, nothing is owed, every reply was read.
	fn settled(w: &CrWorld) -> bool {
		w.ledger.requests().all(|request| match request.delivery() {
			None | Some(DeliveryState::PendingDelivery) => false,
			Some(DeliveryState::Delivered { observed, .. }) => *observed,
			Some(DeliveryState::TerminalClosure(_)) => true,
		})
	}

	/// Invariant 6 (ADR 0240 §7(2)): from every reachable state the requests
	/// settle through normal edges alone; and from every state in which the
	/// Conductor waits for its team, they settle without the Conductor. Walks
	/// the recorded state graph backwards from settled states.
	fn check_progress(model: &ConductorRequestModel, progress: Progress) -> (usize, usize) {
		let graph = model.graph.lock().unwrap();
		let index: HashMap<u64, usize> = graph
			.states
			.keys()
			.enumerate()
			.map(|(at, fingerprint)| (*fingerprint, at))
			.collect();
		let mut reaches = vec![false; index.len()];
		for (fingerprint, seen) in &graph.states {
			reaches[index[fingerprint]] = seen.settled;
		}
		let mut edges: Vec<(u64, u64)> = graph
			.normal_edges
			.iter()
			.filter(|(_, _, needs_conductor)| progress == Progress::Normal || !needs_conductor)
			.map(|(from, to, _)| (*from, *to))
			.collect();
		edges.sort_unstable();
		edges.dedup();
		let mut predecessors = vec![Vec::new(); index.len()];
		for (from, to) in &edges {
			predecessors[index[to]].push(index[from]);
		}
		let mut stack: Vec<usize> = (0..reaches.len()).filter(|at| reaches[*at]).collect();
		while let Some(at) = stack.pop() {
			for from in &predecessors[at] {
				if !reaches[*from] {
					reaches[*from] = true;
					stack.push(*from);
				}
			}
		}
		let stuck: BTreeSet<u64> = index
			.iter()
			.filter(|(fingerprint, at)| {
				!reaches[**at]
					&& (progress == Progress::Normal
						|| graph.states[*fingerprint].conductor_waiting)
			})
			.map(|(fingerprint, _)| *fingerprint)
			.collect();
		let counts = (index.len(), edges.len());
		drop(graph);
		if !stuck.is_empty() {
			report_stuck(model, &stuck, progress);
		}
		counts
	}

	/// Find one stuck state again and print it.
	fn report_stuck(model: &ConductorRequestModel, stuck: &BTreeSet<u64>, progress: Progress) {
		let mut seen = BTreeSet::new();
		let mut pending = model.init_states();
		while let Some(state) = pending.pop() {
			if !seen.insert(state.fingerprint) {
				continue;
			}
			if stuck.contains(&state.fingerprint) {
				panic!(
					"{progress:?}: {} states have no progress path, such as {:#?}\n\
					 journal references: {:#?}",
					stuck.len(),
					state.ledger,
					state.journal.conductor_requests
				);
			}
			let mut actions = Vec::new();
			model.actions(&state, &mut actions);
			pending.extend(
				actions
					.into_iter()
					.filter_map(|action| model.next_state(&state, action)),
			);
		}
		unreachable!("a stuck state is reachable");
	}

	fn check_configuration(name: &str, requests: &'static [Req]) {
		let start = Instant::now();
		let checker = ConductorRequestModel::new(requests)
			.checker()
			.threads(2)
			.timeout(Duration::from_secs(600))
			.spawn_dfs()
			.join();
		let checked = checker.unique_state_count();
		let explored = start.elapsed();
		// A search cut short leaves unexpanded states that look stuck.
		assert!(
			explored < Duration::from_secs(600),
			"model check timed out after {checked} states"
		);
		checker.assert_properties();
		let (states, edges) = check_progress(checker.model(), Progress::Normal);
		check_progress(checker.model(), Progress::WithoutConductor);
		eprintln!(
			"Conductor Requests ({name}): {checked} distinct states checked by stateright \
			 in {explored:?}; invariant 6 holds over {states} states and {edges} distinct \
			 normal transitions"
		);
		assert_eq!(
			states, checked,
			"the recorded graph covers the checked states"
		);
	}

	/// A member's Conductor Question beside a person's Proposal: answer,
	/// resolution by a change, cancellation, origin end, adoption, rejection
	/// and withdrawal, with the member's Run replaced by a restart.
	#[test]
	fn conductor_request_lifecycle_model_member_and_person() {
		check_configuration("member and person", &[Req::Member, Req::Person]);
	}

	/// An item Participant's Topology Request: decline, resolution by a
	/// change, Migration to a successor attempt, cancellation and item stop,
	/// with the item Run replaced inside the same attempt.
	#[test]
	fn conductor_request_lifecycle_model_item() {
		check_configuration("item", &[Req::Item]);
	}
}

/// Send Hold over Conductor Requests (ADR 0197, ADR 0240 §5): the hold
/// restricts later sends only. It is never a request status, and lifting it
/// restores the send right without reopening or creating a request.
mod held_requests {
	use super::*;
	use aidash_domain::conductor_request::{ConductorRequestId, RequestStage};

	const ACTIVE: AdmissionPolicy = AdmissionPolicy {
		conductor_requests: true,
	};
	const CARD: Uuid = Uuid::from_u128(0xca7d);
	const MAX_SENDS: u8 = 5;

	#[derive(Clone, Debug)]
	struct HoldWorld {
		journal: State,
		/// Send attempts so far; each attempt mints a fresh request ID.
		sends: u8,
		/// Sends the Journal admitted, each of which opened one request.
		accepted: u8,
		/// Identical sends admitted since the last lift.
		identical: u8,
		lifted: bool,
		refused_while_held: bool,
		faults: BTreeSet<&'static str>,
		fingerprint: u64,
	}

	impl HoldWorld {
		fn seal(mut self) -> Self {
			let mut value = serde_json::to_value(&self.journal).unwrap();
			let object = value.as_object_mut().unwrap();
			for volatile in ["sequence", "seen", "last_change_at"] {
				object.remove(volatile);
			}
			let mut hasher = std::collections::hash_map::DefaultHasher::new();
			(
				digest_of(&value),
				self.sends,
				self.accepted,
				self.identical,
				self.lifted,
				self.refused_while_held,
				&self.faults,
			)
				.hash(&mut hasher);
			self.fingerprint = hasher.finish();
			self
		}

		fn held(&self) -> bool {
			self.journal.send_holds.contains_key("a")
		}
	}

	impl PartialEq for HoldWorld {
		fn eq(&self, other: &Self) -> bool {
			self.fingerprint == other.fingerprint
		}
	}

	impl Hash for HoldWorld {
		fn hash<H: Hasher>(&self, hasher: &mut H) {
			self.fingerprint.hash(hasher)
		}
	}

	#[derive(Clone, Debug, PartialEq, Eq, Hash)]
	enum HoldAction {
		Send { identical: bool },
		CloseOldest,
		Lift,
	}

	struct HoldModel;

	impl Model for HoldModel {
		type State = HoldWorld;
		type Action = HoldAction;

		fn init_states(&self) -> Vec<HoldWorld> {
			let (journal, _) = setup(0);
			vec![
				HoldWorld {
					journal,
					sends: 0,
					accepted: 0,
					identical: 0,
					lifted: false,
					refused_while_held: false,
					faults: BTreeSet::new(),
					fingerprint: 0,
				}
				.seal(),
			]
		}

		fn actions(&self, w: &HoldWorld, out: &mut Vec<HoldAction>) {
			if w.sends < MAX_SENDS {
				out.push(HoldAction::Send { identical: true });
				out.push(HoldAction::Send { identical: false });
			}
			if w.journal
				.conductor_requests
				.values()
				.any(|r| r.stage == RequestStage::Open)
			{
				out.push(HoldAction::CloseOldest);
			}
			if w.held() && !w.lifted {
				out.push(HoldAction::Lift);
			}
		}

		fn next_state(&self, old: &HoldWorld, action: HoldAction) -> Option<HoldWorld> {
			let mut w = old.clone();
			let before = w.journal.conductor_requests.clone();
			match action {
				HoldAction::Send { identical } => {
					let request_id = ConductorRequestId::mint(CARD, &format!("send-{}", w.sends));
					w.sends += 1;
					// Generated IDs differ on every send; only the content counts.
					let text = if identical {
						"Which fixture?".to_string()
					} else {
						format!("Question {}", w.sends)
					};
					let change = Change::Routed(Route::ConductorAsked {
						from: "a".into(),
						request_id,
						text,
						item: None,
					});
					let held = w.held();
					let members = digest_of(&w.journal.members);
					match decide_with(&w.journal, command(&w.journal, change), ACTIVE).unwrap() {
						Decision::Accepted { event, .. } => {
							w.journal.apply(&event).unwrap();
							if held {
								w.faults.insert("held_send_admitted");
							}
							w.accepted += 1;
							if identical {
								w.identical += 1;
							}
							// The third identical send is admitted and places the hold.
							if event.send_hold.is_some() != (w.identical == 3) {
								w.faults.insert("hold_not_at_the_third_identical_send");
							}
							if w.journal
								.conductor_requests
								.get(&request_id)
								.map(|r| &r.stage) != Some(&RequestStage::Open)
							{
								w.faults.insert("admitted_send_did_not_open_its_request");
							}
						}
						Decision::Refused { event, reason } => {
							w.journal.apply(&event).unwrap();
							if !held || reason != Refusal::SendHeld {
								w.faults.insert("free_send_refused");
							}
							w.refused_while_held = true;
							if w.journal.conductor_requests != before {
								w.faults.insert("held_send_opened_a_request");
							}
							// Nor does it start a wait for a reply.
							if digest_of(&w.journal.members) != members {
								w.faults.insert("held_send_changed_its_member");
							}
						}
						Decision::Duplicate => panic!("fresh command reported duplicate"),
					}
				}
				HoldAction::CloseOldest => {
					let oldest = *w
						.journal
						.conductor_requests
						.iter()
						.filter(|(_, r)| r.stage == RequestStage::Open)
						.min_by_key(|(_, r)| r.sequence)
						.unwrap()
						.0;
					let change = Change::ConductorRequestStaged {
						request_id: oldest,
						stage: RequestStage::Closed,
					};
					match decide_with(&w.journal, command(&w.journal, change), ACTIVE).unwrap() {
						Decision::Accepted { event, .. } => w.journal.apply(&event).unwrap(),
						_ => {
							w.faults.insert("host_closure_refused");
						}
					}
				}
				HoldAction::Lift => {
					let hold = w.journal.send_holds["a"].id;
					// An agent cannot lift its own hold.
					let by_agent = Change::SendHoldLifted {
						hold,
						by: LiftBy::Agent,
					};
					if !matches!(
						decide_with(&w.journal, command(&w.journal, by_agent), ACTIVE),
						Ok(Decision::Refused {
							reason: Refusal::PersonRequired,
							..
						})
					) {
						w.faults.insert("agent_lifted_a_hold");
					}
					let by_person = Change::SendHoldLifted {
						hold,
						by: LiftBy::Person {
							subject: "alice".into(),
						},
					};
					match decide_with(&w.journal, command(&w.journal, by_person), ACTIVE).unwrap() {
						Decision::Accepted { event, .. } => w.journal.apply(&event).unwrap(),
						_ => {
							w.faults.insert("person_lift_refused");
						}
					}
					w.lifted = true;
					w.identical = 0;
					if w.journal.conductor_requests != before {
						w.faults.insert("lift_changed_a_request");
					}
				}
			}
			Some(w.seal())
		}

		fn properties(&self) -> Vec<Property<Self>> {
			vec![
				Property::<Self>::always(
					"the_third_identical_send_succeeds_and_later_sends_are_refused",
					|_, w| w.faults.is_empty(),
				),
				Property::<Self>::always("a_send_hold_is_never_a_request_status", |_, w| {
					w.journal.conductor_requests.len() == usize::from(w.accepted)
						&& w.journal
							.conductor_requests
							.values()
							.all(|r| matches!(r.stage, RequestStage::Open | RequestStage::Closed))
				}),
				Property::<Self>::sometimes("held", |_, w| w.held()),
				Property::<Self>::sometimes("refused_while_held", |_, w| w.refused_while_held),
				Property::<Self>::sometimes("sent_again_after_a_lift", |_, w| {
					w.lifted && w.accepted > 3
				}),
			]
		}
	}

	#[test]
	fn send_hold_conductor_request_model() {
		let checker = HoldModel
			.checker()
			.threads(2)
			.timeout(Duration::from_secs(120))
			.spawn_bfs()
			.join();
		eprintln!(
			"Send Hold over Conductor Requests: {} distinct states",
			checker.unique_state_count()
		);
		checker.assert_properties();
	}
}
