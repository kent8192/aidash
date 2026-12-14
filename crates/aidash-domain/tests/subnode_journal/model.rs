//! Execute the production reducer. Fingerprint only facts read by modeled
//! actions, plus invariant failures. Command keys and sequence numbers are
//! fresh on each edge, and duplicates are checked before quotienting.
use super::*;
use stateright::{Checker, Model, Property};
use std::{
	hash::{Hash, Hasher},
	time::{Duration, Instant},
};

#[derive(Clone, Debug)]
struct World {
	state: State,
	/// Outstanding ordinary work, alongside the three independent queue items.
	holder: Option<&'static str>,
	/// Two independent cancellation requests can arrive before either delivery.
	/// 0 = unsent, 1 = in flight, 2 = delivered.
	stops: [u8; 2],
	revived: bool,
	duplicate_changed: bool,
}

impl World {
	fn signature(&self) -> impl Hash + PartialEq {
		let q = &self.state.queues["q"].state;
		let items: Vec<_> = q
			.items
			.values()
			.map(|i| (i.status as u8, i.attempts, i.child_task_id))
			.collect();
		(
			items,
			self.state.stopped.is_some(),
			q.stopped,
			self.stops,
			self.holder,
			self.state.finished(),
			self.state.members.values().all(|m| m.stopped),
			self.revived,
			self.duplicate_changed,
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
	End(usize),
	Retry(usize),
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
			revived: false,
			duplicate_changed: false,
		}]
	}
	fn actions(&self, w: &World, out: &mut Vec<Action>) {
		let q = &w.state.queues["q"].state;
		if w.holder.is_some() {
			out.push(Action::Answer);
		}
		if w.holder == Some("a") {
			out.extend([Action::Ask("b"), Action::Ask("c")]);
		}
		if q.runnable_count() > 0 {
			out.push(Action::Take);
		}
		for (k, i) in q.items.values().enumerate() {
			if i.status == Status::Running {
				out.push(Action::End(k));
				out.push(Action::Retry(k));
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
		let (e, r) = step(&mut w.state, change);
		if !matches!(act, Action::DeliverStop(_)) {
			assert_eq!(r, None);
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
				let mut holders = std::collections::BTreeSet::new();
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
