use super::{
	AllowedWait, ConductorWaitDenial, ConductorWaitIntent, ConductorWaitPermit, DeniedWait,
};
use crate::{
	conductor_request::ConductorRequestLedger,
	topology::{
		team::deadlock::{ConductorWaitGaps, ProgressGap, UnprovenWait, WaitGraph},
		work_queue::QueueOutlook,
	},
};

/// One consistent read of a Card: its Conductor Request ledger and its
/// Card-wide wait graph, taken in the transaction that will commit the wait.
#[derive(Debug)]
pub struct CardWaitSnapshot<'ledger> {
	ledger: &'ledger ConductorRequestLedger,
	graph: WaitGraph,
	queues: Vec<QueueOutlook>,
}

impl<'ledger> CardWaitSnapshot<'ledger> {
	/// `graph` is the Card-wide work graph with its progress owners. Every
	/// undecided request of `ledger` and every reply the host still owes is
	/// added to it, so the graph and the ledger cannot disagree about who
	/// waits on the Conductor.
	pub fn new(ledger: &'ledger ConductorRequestLedger, mut graph: WaitGraph) -> Self {
		graph.add_conductor_requests(ledger);
		Self {
			ledger,
			graph,
			queues: Vec::new(),
		}
	}

	/// Read the Card's Work Queues beside the awaited Tasks. Those are the seats
	/// of a team, so no item is ever among them.
	pub fn with_queues(mut self, queues: Vec<QueueOutlook>) -> Self {
		self.queues = queues;
		self
	}

	pub fn ledger(&self) -> &'ledger ConductorRequestLedger {
		self.ledger
	}

	pub fn graph(&self) -> &WaitGraph {
		&self.graph
	}

	/// The wait eligibility of `intent` on this snapshot (ADR 0240 §6). A
	/// denial names every reason at once. Nothing here changes the snapshot,
	/// and a hypothetical wait never reaches destructive cycle handling.
	pub fn evaluate(
		&self,
		intent: ConductorWaitIntent,
	) -> Result<ConductorWaitPermit<'_>, Box<ConductorWaitDenial>> {
		let card = self.ledger.card();
		let (denied, allowed, awaits) = match intent {
			ConductorWaitIntent::Resolve(wait) => {
				return Ok(ConductorWaitPermit::grant(
					card,
					AllowedWait::Resolve(wait.resolver()),
				));
			}
			ConductorWaitIntent::Abandon { wait, awaits } => (
				DeniedWait::Abandon(wait),
				AllowedWait::Abandon {
					wait,
					awaits: awaits.clone(),
				},
				Some(awaits),
			),
			ConductorWaitIntent::Complete => (DeniedWait::Complete, AllowedWait::Complete, None),
		};
		let targets = awaits.as_deref().unwrap_or_default();
		let open_requests = self.ledger.conductor_may_wait().err().unwrap_or_default();
		let cycle = self.graph.check_hypothetical_conductor_wait(targets);
		let mut gaps = self.graph.find_unresolvable_for_conductor_wait(targets);
		if awaits.is_some() {
			self.rest_on_queues(&mut gaps);
		}
		let denial = ConductorWaitDenial {
			card,
			denied,
			proposals: self
				.ledger
				.open_requests()
				.filter_map(|request| Some((request.id(), request.proposal()?)))
				.collect(),
			open_requests,
			cycle,
			missing_progress: gaps.missing_progress,
			missing_join_branches: gaps.missing_join_branches,
			awaits_nothing: awaits.is_some() && !gaps.progress_proven,
		};
		if denial.is_empty() {
			Ok(ConductorWaitPermit::grant(card, allowed))
		} else {
			Err(Box::new(denial))
		}
	}

	/// An awaited queue that goes on without the Conductor backs its wait, whatever
	/// other items stand still. Any queue that goes on also keeps the seats going
	/// that only wait for it. When nothing backs the wait, the denial names the
	/// awaited items that stand still.
	fn rest_on_queues(&self, gaps: &mut ConductorWaitGaps) {
		let mut still = Vec::new();
		for queue in &self.queues {
			let items = self
				.graph
				.find_unresolvable_for_conductor_wait(&queue.under_way);
			if queue.starts || items.progress_proven {
				gaps.progress_proven |= queue.awaited;
				gaps.missing_progress
					.retain(|gap| !queue.explains(gap, &self.graph));
				gaps.missing_join_branches
					.retain(|gap| !queue.explains(gap, &self.graph));
			} else if queue.awaited {
				still.extend(items.missing_progress);
				still.extend(queue.held.iter().map(|item| UnprovenWait {
					node: item.clone(),
					terminal_blocker: item.clone(),
					path: Vec::new(),
					gap: ProgressGap::ConductorOnly,
				}));
			}
		}
		if !gaps.progress_proven {
			gaps.missing_progress.extend(still);
		}
	}
}
