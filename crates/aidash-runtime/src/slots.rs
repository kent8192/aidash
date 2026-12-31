//! How the free Slots of one Worker process find Runs.
//!
//! A look at the database covers all Workspaces, and each try to take a Run locks a whole Tenant.
//! So the free Slots wait in one line. The first of them looks, at most once per interval, and as
//! many Slots go on as there are Runs to take.
use crate::background::Passes;
use aidash_application::{OutsideTx, Result};
use aidash_domain::WorkspaceId;
use async_trait::async_trait;
use std::{
	collections::{HashMap, VecDeque},
	sync::{Arc, Mutex, PoisonError},
	time::Duration,
};
use tokio::{
	sync::{Mutex as Line, MutexGuard, watch},
	time::Instant,
};

#[async_trait]
pub trait Slots: Send + Sync {
	/// The Workspaces with Runs that a Slot could take now, and how many each has. Nothing is
	/// taken by it.
	async fn acquirable(&self, outside: &mut OutsideTx) -> Result<Vec<(WorkspaceId, u64)>>;
	/// Take a Run of the Workspace, if there still is one, and work on it. Drop `turn` as soon as
	/// that is decided, because the next look does not count its Run for others until then.
	async fn serve(&self, outside: &mut OutsideTx, turn: Turn) -> Result<()>;
}

/// What the Slots of one process share.
pub struct Feed {
	interval: Duration,
	slots: usize,
	found: Line<Found>,
	/// How many Slots are about to take a Run of each Workspace.
	taking: Mutex<HashMap<WorkspaceId, u64>>,
}

struct Found {
	/// One entry for each Run that a Slot may go for until the next look.
	turns: VecDeque<WorkspaceId>,
	next_look: Instant,
	looks: usize,
}

/// The right of one Slot to try to take one Run.
pub struct Turn {
	workspace: WorkspaceId,
	feed: Arc<Feed>,
}

impl Turn {
	pub fn workspace(&self) -> WorkspaceId {
		self.workspace
	}
}

impl Drop for Turn {
	fn drop(&mut self) {
		let mut taking = self.feed.taking();
		if let Some(count) = taking.get_mut(&self.workspace) {
			*count -= 1;
			if *count == 0 {
				taking.remove(&self.workspace);
			}
		}
	}
}

/// The duty of the first Slot in line to look for all of them, who wait until it is dropped.
struct Look<'a> {
	feed: &'a Feed,
	found: MutexGuard<'a, Found>,
	/// Who was about to take a Run when the look began. It may see these Runs as still free.
	taking: HashMap<WorkspaceId, u64>,
}

impl Look<'_> {
	/// Each Workspace gets a turn before any gets the next, and another one begins each time.
	fn share_out(mut self, mut work: Vec<(WorkspaceId, u64)>) {
		for (workspace, count) in &mut work {
			*count = count.saturating_sub(self.taking.get(workspace).copied().unwrap_or_default());
		}
		work.retain(|(_, count)| *count > 0);
		if !work.is_empty() {
			let first = self.found.looks % work.len();
			work.rotate_left(first);
		}
		self.found.looks = self.found.looks.wrapping_add(1);
		while !work.is_empty() && self.found.turns.len() < self.feed.slots {
			for (workspace, count) in &mut work {
				self.found.turns.push_back(*workspace);
				*count -= 1;
			}
			work.retain(|(_, count)| *count > 0);
		}
		self.found.turns.truncate(self.feed.slots);
	}
}

/// Also after a failed look, so that a database in trouble is not asked by one Slot after another.
impl Drop for Look<'_> {
	fn drop(&mut self) {
		self.found.next_look = Instant::now() + self.feed.interval;
	}
}

enum Next<'a> {
	Look(Look<'a>),
	Serve(Turn),
}

impl Feed {
	/// `slots` is how many call [`run`] with it.
	pub fn new(interval: Duration, slots: usize) -> Arc<Self> {
		Arc::new(Self {
			interval,
			slots,
			found: Line::new(Found {
				turns: VecDeque::new(),
				next_look: Instant::now(),
				looks: 0,
			}),
			taking: Mutex::default(),
		})
	}

	fn taking(&self) -> std::sync::MutexGuard<'_, HashMap<WorkspaceId, u64>> {
		self.taking.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Wait in line for something to do, or for the stop, which gives `None`. A turn that nobody
	/// took by the next look is void.
	async fn next(self: &Arc<Self>, stopping: &mut watch::Receiver<bool>) -> Option<Next<'_>> {
		let mut found = self.found.lock().await;
		if *stopping.borrow() {
			return None;
		}
		if Instant::now() < found.next_look {
			if let Some(workspace) = found.turns.pop_front() {
				*self.taking().entry(workspace).or_default() += 1;
				let feed = Arc::clone(self);
				return Some(Next::Serve(Turn { workspace, feed }));
			}
			let stop = stopping.wait_for(|stop| *stop);
			if tokio::time::timeout_at(found.next_look, stop).await.is_ok() {
				return None;
			}
		}
		found.turns.clear();
		Some(Next::Look(Look {
			taking: self.taking().clone(),
			feed: self,
			found,
		}))
	}
}

/// One Slot. Spawn it as a Supervisor worker with its stop receiver. Stop takes no more Runs, and
/// one that was taken goes on to its next durable boundary.
pub async fn run(
	outside: &mut OutsideTx,
	feed: Arc<Feed>,
	job: Arc<dyn Slots>,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	let mut passes = Passes::new("execution", feed.interval);
	outside.settle().await?;
	// A free Slot can wait here for long. That is no pass, which would be reported as slow.
	while let Some(next) = feed.next(&mut stopping).await {
		let mut has_failed = true;
		passes
			.run(async {
				match next {
					Next::Look(look) => look.share_out(job.acquirable(outside).await?),
					Next::Serve(turn) => job.serve(outside, turn).await?,
				}
				has_failed = false;
				Ok(())
			})
			.await;
		outside.settle().await?;
		outside.require_disposed("the next pass")?;
		if has_failed {
			passes.pause(&mut stopping).await;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
