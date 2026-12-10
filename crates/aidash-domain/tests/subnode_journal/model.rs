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
		vec![World {
			state: setup(3).0,
			stops: [0, 0],
			revived: false,
			duplicate_changed: false,
		}]
	}
	fn actions(&self, w: &World, out: &mut Vec<Action>) {
		let q = &w.state.queues["q"].state;
		if q.runnable_count() > 0 {
			out.push(Action::Take);
		}
		for (k, i) in q.items.values().enumerate() {
			if i.status == Status::Running {
				out.push(Action::End(k));
				if i.attempts == 1 {
					out.push(Action::Retry(k));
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
			Action::Take => take(&w.state),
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
					== w.state.queues["q"]
						.state
						.items
						.values()
						.all(|i| matches!(i.status, Status::Completed | Status::Cancelled))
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
