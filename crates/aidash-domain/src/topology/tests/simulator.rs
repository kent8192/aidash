//! Test oracle for a finite hand-over with per-piece round budgets.
//! Run every permitted ask before forwarding work. A ticket names a return
//! address. Copying a ticket at a fork keeps that address and adds an answer
//! the receiver must supply before the original hand-over can be retired.
use super::super::Topology;

use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Routes {
	asks: BTreeSet<usize>,
	passes: BTreeSet<(usize, Option<u64>, String)>,
	peer_asks: BTreeSet<usize>,
	parents: BTreeSet<usize>,
}

type Call = (usize, usize, usize);

struct Ticket {
	ancestry: BTreeSet<Call>,
	// None denotes a Conductor hand-over. Some names the asking invocation.
	asker: Option<usize>,
	copies: usize,
}

#[derive(Clone)]
struct Piece {
	ticket: usize,
	rounds: BTreeMap<String, u64>,
	forks: BTreeSet<usize>,
}

struct Invocation {
	holder: usize,
	cargo: Vec<Piece>,
	open_asks: usize,
}

#[derive(Debug)]
pub(super) struct Outcome {
	pub(super) all_returned: bool,
	pub(super) passed_to_asker: BTreeSet<(String, String)>,
	pub(super) waiting: BTreeSet<String>,
	pub(super) recursive_asks: BTreeSet<(String, String)>,
	pub(super) wakes: BTreeMap<String, usize>,
}

struct Simulation<'a> {
	doc: &'a Topology,
	peer_budget: usize,
	passed_to_asker: BTreeSet<(String, String)>,
	recursive_asks: BTreeSet<(String, String)>,
	peer_uses: BTreeMap<(usize, usize), usize>,
	// Live descendants of each copy operation. A zero marks the join that
	// collected every descendant, before any of them returned separately.
	forks: Vec<usize>,
	routes: Vec<Routes>,
	exits: BTreeSet<usize>,
	tickets: Vec<Ticket>,
	inbox: Vec<Vec<Piece>>,
	active: Vec<Invocation>,
	wakes: BTreeMap<String, usize>,
}

// Can some live piece still arrive by passing, including one whose holder
// must first get an ask back? Only joins need this test. Inspect live work,
// since an unreachable predecessor will never send anything.
impl Simulation<'_> {
	fn join_waits(&self, holder: usize) -> bool {
		if self.routes[holder].parents.len() < 2 {
			return false;
		}
		let can_arrive = |from: usize| {
			let mut seen = BTreeSet::new();
			let mut todo = vec![from];
			while let Some(id) = todo.pop() {
				if !seen.insert(id) {
					continue;
				}
				for (to, rounds, _) in &self.routes[id].passes {
					if rounds.is_none() {
						if *to == holder {
							return true;
						}
						todo.push(*to);
					}
				}
			}
			false
		};
		self.inbox
			.iter()
			.enumerate()
			.any(|(id, pieces)| !pieces.is_empty() && can_arrive(id))
			|| self
				.active
				.iter()
				.any(|inv| !inv.cargo.is_empty() && can_arrive(inv.holder))
	}

	fn deliver(&mut self, holder: usize, asker: Option<usize>, ancestry: BTreeSet<Call>) {
		self.inbox[holder].push(Piece {
			ticket: self.tickets.len(),
			rounds: BTreeMap::new(),
			forks: BTreeSet::new(),
		});
		self.tickets.push(Ticket {
			asker,
			copies: 1,
			ancestry,
		});
	}

	fn wake(&mut self, holder: usize) {
		let frame = self.active.len();
		let mut cargo = std::mem::take(&mut self.inbox[holder]);
		if self.routes[holder].parents.len() >= 2 {
			let mut counts = BTreeMap::new();
			for p in &cargo {
				for &fork in &p.forks {
					*counts.entry(fork).or_insert(0) += 1;
				}
			}
			for (fork, count) in counts {
				if self.forks[fork] == count {
					self.forks[fork] = 0;
					for p in &mut cargo {
						p.forks.remove(&fork);
					}
				}
			}
		}
		let mut asks = self.routes[holder].asks.clone();
		asks.retain(|target| {
			if !self.routes[holder].peer_asks.contains(target) {
				return true;
			}
			let used = self.peer_uses.entry((holder, *target)).or_default();
			if *used == self.peer_budget {
				return false;
			}
			*used += 1;
			true
		});
		let ancestry: BTreeSet<_> = cargo
			.iter()
			.flat_map(|p| self.tickets[p.ticket].ancestry.iter().copied())
			.collect();
		let epoch: usize = self.peer_uses.values().sum();
		self.active.push(Invocation {
			holder,
			cargo,
			open_asks: asks.len(),
		});
		*self
			.wakes
			.entry(self.doc.participants[holder].id().to_owned())
			.or_default() += 1;
		for target in asks {
			let mut chain = ancestry.clone();
			if chain.insert((holder, target, epoch)) {
				self.deliver(target, Some(frame), chain);
			} else {
				// A fresh asked piece would repeat an outstanding call with the
				// same peer policy and reset round budgets: a repeatable infinite
				// call chain. Leave the ask unpaid and retain its witness.
				self.recursive_asks.insert((
					self.doc.participants[holder].id().to_owned(),
					self.doc.participants[target].id().to_owned(),
				));
			}
		}
	}

	fn finish(&mut self, frame: usize) -> bool {
		let holder = self.active[frame].holder;
		if self.active[frame].open_asks != 0 || self.active[frame].cargo.is_empty() {
			return false;
		}
		let cargo = std::mem::take(&mut self.active[frame].cargo);
		let mut progress = false;
		for mut piece in cargo {
			let moves = &self.routes[holder].passes;
			let mut targets: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
			for (to, rounds, path) in moves {
				match rounds {
					Some(limit) if piece.rounds.get(path).copied().unwrap_or(0) < *limit => {
						targets.entry(*to).or_default().insert(path.clone());
					}
					None => {
						targets.entry(*to).or_default();
					}
					_ => {}
				}
			}
			if !targets.is_empty() {
				progress = true;
				if targets.len() > 1 {
					for &f in &piece.forks {
						self.forks[f] += targets.len() - 1;
					}
					piece.forks.insert(self.forks.len());
					self.forks.push(targets.len());
					self.tickets[piece.ticket].copies += targets.len() - 1;
				}
				for (to, back) in targets {
					if let Some(caller) = self.tickets[piece.ticket].asker
						&& self.active[caller].holder == to
					{
						self.passed_to_asker.insert((
							self.doc.participants[holder].id().to_owned(),
							self.doc.participants[to].id().to_owned(),
						));
					}
					let mut copy = piece.clone();
					for path in back {
						*copy.rounds.entry(path.clone()).or_default() += 1;
					}
					self.inbox[to].push(copy);
				}
				continue;
			}
			let ticket = &mut self.tickets[piece.ticket];
			if ticket.asker.is_none() && !self.exits.contains(&holder) {
				self.active[frame].cargo.push(piece);
				continue;
			}
			progress = true;
			ticket.copies -= 1;
			if ticket.copies == 0
				&& let Some(asker) = ticket.asker
			{
				self.active[asker].open_asks -= 1;
			}
		}
		progress
	}
}

/// Simulate fixed Back Passes without using validation or runtime routes.
pub(super) fn simulate(doc: &Topology) -> Outcome {
	run(doc, u64::MAX, 1)
}

pub(super) fn run(doc: &Topology, max_rounds: u64, peer_budget: usize) -> Outcome {
	let ids: BTreeMap<_, _> = doc
		.participants
		.iter()
		.enumerate()
		.map(|(i, p)| (p.id(), i))
		.collect();
	let mut routes: Vec<_> = doc.participants.iter().map(|_| Routes::default()).collect();
	for t in &doc.threads {
		for [a, b] in &t.ask {
			let from = ids[a.as_str()];
			let to = ids[b.as_str()];
			routes[from].asks.insert(to);
			if t.wake.is_some() || t.ask.contains(&[b.clone(), a.clone()]) {
				routes[from].peer_asks.insert(to);
			}
		}
		for [a, b] in &t.pass {
			let from = ids[a.as_str()];
			let to = ids[b.as_str()];
			let budget = t
				.back
				.iter()
				.find(|back| back.pair == [a.clone(), b.clone()])
				.map(|back| back.rounds.unwrap_or(max_rounds));
			routes[from]
				.passes
				.insert((to, budget, format!("{}/{a}/{b}", t.id)));
			if budget.is_none() {
				routes[to].parents.insert(from);
			}
		}
	}
	let mut s = Simulation {
		peer_budget,
		passed_to_asker: BTreeSet::new(),
		recursive_asks: BTreeSet::new(),
		peer_uses: BTreeMap::new(),
		forks: vec![],
		doc,
		routes,
		exits: doc.exit_points.iter().map(|s| ids[s.as_str()]).collect(),
		tickets: Vec::new(),
		inbox: vec![Vec::new(); ids.len()],
		active: Vec::new(),
		wakes: BTreeMap::new(),
	};
	for entry in doc.entry_points.iter().collect::<BTreeSet<_>>() {
		s.deliver(ids[entry.as_str()], None, BTreeSet::new());
	}
	loop {
		let mut progress = false;
		for holder in 0..ids.len() {
			if !s.inbox[holder].is_empty() && !s.join_waits(holder) {
				s.wake(holder);
				progress = true;
			}
		}
		for frame in 0..s.active.len() {
			progress |= s.finish(frame);
		}
		if !progress {
			break;
		}
	}
	let waiting = (0..ids.len())
		.filter(|&i| {
			!s.inbox[i].is_empty()
				|| s.active
					.iter()
					.any(|f| f.holder == i && !f.cargo.is_empty())
		})
		.map(|i| doc.participants[i].id().to_owned())
		.collect();
	Outcome {
		passed_to_asker: s.passed_to_asker,
		recursive_asks: s.recursive_asks,
		all_returned: s
			.tickets
			.iter()
			.filter(|t| t.asker.is_none())
			.all(|t| t.copies == 0),
		waiting,
		wakes: s.wakes,
	}
}
