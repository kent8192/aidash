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
							.map(|r| (r.run, r.ended_phase.is_some()))
							.collect()
					})
					.unwrap_or_default();
				let judge_failures = attempt.map_or(0, |a| a.judge_failures);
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
		(
			items,
			self.state.stopped.is_some(),
			q.state.stopped,
			self.stops,
			self.part_slots,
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
	DeliverRunEnd(usize, Uuid, Uuid, aidash_domain::RunPhase),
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
		let mut state = setup(3).0;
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
			out.extend([Action::Ask("b"), Action::Ask("c")]);
		}
		if !q.state.stopped
			&& !q.state.window_full()
			&& q.state
				.items
				.values()
				.any(|i| i.status == Status::Pending && i.child_task_id.is_none())
		{
			out.push(Action::Take);
		}
		for (k, i) in q.state.items.values().enumerate() {
			if i.status == Status::Running {
				// Up to 2 Participant Tasks on item 0, 1 on item 1 (exercises Stop::Item + Settle)
				let cap = if k == 0 {
					2
				} else if k == 1 {
					1
				} else {
					0
				};
				if w.part_slots[k] < cap {
					out.push(Action::BindParticipant(k));
				}
				if k == 2 && i.attempts == 1 && !i.judgment_hold && w.holder.is_none() {
					out.push(Action::JudgeFail(k));
				}
				out.push(Action::End(k));
				if k == 0 && i.attempts < 2 {
					out.push(Action::Retry(k));
				}
			} else if i.status == Status::Pending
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
				for a in attempts.values() {
					for r in a.runs.values() {
						if r.is_live() {
							let phase = if w.state.stopped.is_some()
								|| q.state.stopped || i.status == Status::Cancelled
								|| i.status == Status::Pending
							{
								aidash_domain::RunPhase::Cancelled
							} else {
								aidash_domain::RunPhase::Completed
							};
							out.push(Action::DeliverRunEnd(k, r.run, r.task, phase));
						}
					}
				}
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
				}
			}
			Action::DeliverRunEnd(_, run, task, phase) => Change::RunEnded { run, task, phase },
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
		let (e, effects, r) = step_with_effects(&mut w.state, change.clone());
		if !matches!(act, Action::DeliverStop(_)) {
			assert_eq!(r, None);
		}
		for run in live_runs_before_settle {
			w.settle_missed_run |= !effects.contains(&Effect::CancelRun { run });
		}
		if matches!(act, Action::Readmit(_)) {
			let running_after = w.state.queues["q"].state.running_count();
			w.readmit_double_charged |= running_after != running_before + 1;
			let (_, _, dup_reason) = step_with_effects(&mut w.state, change.clone());
			w.readmit_double_charged |= dup_reason != Some(Refusal::StaleHolder);
		}
		if matches!(act, Action::DeliverRunEnd(..)) {
			let before_attempts = serde_json::to_value(&w.state.queues["q"].attempts).unwrap();
			let before_ends = w.state.ends_unconfirmed.clone();
			let before_finished = w.state.finished();
			let (_, _, dup_r) = step_with_effects(&mut w.state, change);
			w.duplicate_changed |= dup_r.is_some()
				|| before_attempts != serde_json::to_value(&w.state.queues["q"].attempts).unwrap()
				|| before_ends != w.state.ends_unconfirmed
				|| before_finished != w.state.finished();
		}
		let before = value(&w.state);
		w.state.apply(&e).unwrap();
		w.duplicate_changed |= before != value(&w.state);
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
					&& ["b", "c"]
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
			// (a) after a delivered stop eventually no live Run
			Property::<Self>::eventually("after_stop_eventually_no_live_run", |_, w| {
				w.stops[0] != 2 || (!w.state.has_live_runs() && w.state.ends_unconfirmed.is_empty())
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
	let checker = JournalModel
		.checker()
		.threads(1)
		.timeout(Duration::from_secs(600))
		.spawn_bfs()
		.join();
	checker.assert_properties();
	let elapsed = start.elapsed();
	assert!(elapsed < Duration::from_secs(600), "model check timed out");
	eprintln!(
		"Subnode Journal: {} distinct states, {elapsed:?}",
		checker.unique_state_count()
	);
}
