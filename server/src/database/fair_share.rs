//! Admission for one process's Work pool.
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind, Error};
use std::{
	collections::{HashMap, VecDeque},
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::sync::{Notify, OnceCell};
use uuid::Uuid;

// Wait at most as long as a PostgreSQL pool acquire before reporting pressure.
pub(super) const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const FAIR_SHARE_CODE: &str = "database_fair_share";
pub(crate) const POOL_BUSY_CODE: &str = "database_pool_busy";

tokio::task_local! {
	static OPERATION: Arc<Operation>;
}

pub(super) fn pool_busy(name: &str, size: usize) -> Error {
	// Step Admission should make this impossible; a count above zero is a bug
	// in admission, not a shortage to tune away (ADR 0153).
	metrics::counter!("aidash_database_acquire_timeouts_total", "pool" => name.to_owned())
		.increment(1);
	DatabaseError::new(
		DatabaseErrorKind::Timeout,
		format!("The {name} database pool is busy ({size} connections). Retry."),
	)
	.with_code(POOL_BUSY_CODE)
	.into()
}

pub(super) struct FairShare {
	size: usize,
	state: Mutex<State>,
	changed: Notify,
}

#[derive(Default)]
struct State {
	used: usize,
	pressured: bool,
	holders: HashMap<Uuid, usize>,
	lanes: VecDeque<Lane>,
	last: Option<Option<Uuid>>,
	next_ticket: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Owner {
	pub tenant: Uuid,
	pub workspace: Option<Uuid>,
}

struct Operation {
	pool: Arc<FairShare>,
	owner: Option<Owner>,
	admitted: OnceCell<()>,
	// Updated under the pool state lock so Tenant counts and usage move together.
	borrows: AtomicUsize,
}

struct Lane {
	tenant: Option<Uuid>,
	workspaces: VecDeque<Queue>,
	last: Option<Option<Uuid>>,
}

struct Queue {
	workspace: Option<Uuid>,
	tickets: VecDeque<u64>,
}

impl Lane {
	fn push(&mut self, workspace: Option<Uuid>, ticket: u64) {
		if let Some(queue) = self
			.workspaces
			.iter_mut()
			.find(|q| q.workspace == workspace)
		{
			queue.tickets.push_back(ticket);
		} else {
			let index = self.workspaces.len()
				- usize::from(
					self.workspaces
						.back()
						.is_some_and(|q| self.last == Some(q.workspace)),
				);
			self.workspaces.insert(
				index,
				Queue {
					workspace,
					tickets: VecDeque::from([ticket]),
				},
			);
		}
	}
}

impl State {
	fn share(&self, size: usize) -> usize {
		(size / self.holders.len().max(1)).max(1)
	}

	fn over_share(&self, tenant: Option<Uuid>, size: usize) -> bool {
		self.pressured
			&& tenant.is_some_and(|tenant| {
				// Include the incoming operation when checking whether it would exceed its share.
				self.holders.get(&tenant).copied().unwrap_or(0) >= self.share(size)
			})
	}

	fn update_pressure(&mut self, size: usize) {
		// Hysteresis keeps admission from switching modes around one threshold.
		if self.used * 100 > size * 80 {
			self.pressured = true;
		} else if self.used * 100 < size * 70 {
			self.pressured = false;
		}
	}

	fn next(&self, size: usize) -> Option<u64> {
		if self.used >= size {
			return None;
		}
		self.lanes
			.iter()
			.find(|lane| !self.over_share(lane.tenant, size))
			.and_then(|lane| lane.workspaces.front()?.tickets.front().copied())
	}

	fn borrowed(&mut self, owner: Option<Owner>, operation: Option<&Operation>, size: usize) {
		self.used += 1;
		if operation.is_none_or(|op| op.borrows.fetch_add(1, Ordering::Relaxed) == 0)
			&& let Some(owner) = owner
		{
			*self.holders.entry(owner.tenant).or_default() += 1;
		}
		self.update_pressure(size);
	}

	fn enqueue(&mut self, owner: Option<Owner>, ticket: u64) {
		let tenant = owner.map(|o| o.tenant);
		let workspace = owner.and_then(|o| o.workspace);
		if let Some(lane) = self.lanes.iter_mut().find(|l| l.tenant == tenant) {
			lane.push(workspace, ticket);
			return;
		}
		let mut lane = Lane {
			tenant,
			workspaces: VecDeque::new(),
			last: None,
		};
		lane.push(workspace, ticket);
		let index = self.lanes.len()
			- usize::from(
				self.lanes
					.back()
					.is_some_and(|l| self.last == Some(l.tenant)),
			);
		self.lanes.insert(index, lane);
	}

	fn admit(&mut self, owner: Option<Owner>) {
		let tenant = owner.map(|o| o.tenant);
		let index = self
			.lanes
			.iter()
			.position(|l| l.tenant == tenant)
			.expect("queued Tenant");
		let mut lane = self.lanes.remove(index).expect("admitted Tenant");
		let mut queue = lane.workspaces.pop_front().expect("admitted Workspace");
		queue.tickets.pop_front();
		lane.last = Some(queue.workspace);
		if !queue.tickets.is_empty() {
			lane.workspaces.push_back(queue);
		}
		if !lane.workspaces.is_empty() {
			self.lanes.push_back(lane);
		}
		self.last = Some(tenant);
	}

	fn remove(&mut self, ticket: u64, owner: Option<Owner>) {
		if let Some(lane) = self
			.lanes
			.iter_mut()
			.find(|l| l.tenant == owner.map(|o| o.tenant))
		{
			lane.workspaces.retain_mut(|q| {
				if q.workspace == owner.and_then(|o| o.workspace) {
					q.tickets.retain(|t| *t != ticket);
				}
				!q.tickets.is_empty()
			});
			self.lanes.retain(|l| !l.workspaces.is_empty());
		}
	}
}

#[derive(Clone)]
pub(crate) struct OperationScope(Option<Arc<Operation>>);

impl OperationScope {
	pub(crate) async fn scope<T>(self, work: impl Future<Output = T>) -> T {
		match self.0 {
			Some(operation) => OPERATION.scope(operation, work).await,
			None => work.await,
		}
	}
}

pub(crate) fn capture_operation() -> OperationScope {
	OperationScope(OPERATION.try_with(Arc::clone).ok())
}

impl FairShare {
	pub(super) fn new(size: usize) -> Self {
		Self {
			size,
			state: Mutex::new(State::default()),
			changed: Notify::new(),
		}
	}

	pub(super) async fn operation<T>(
		self: &Arc<Self>,
		owner: Option<Owner>,
		work: impl Future<Output = T>,
	) -> T {
		if self.current_operation(owner).is_some() {
			return work.await;
		}
		OPERATION
			.scope(
				Arc::new(Operation {
					pool: self.clone(),
					owner,
					admitted: OnceCell::new(),
					borrows: AtomicUsize::new(0),
				}),
				work,
			)
			.await
	}

	fn current_operation(self: &Arc<Self>, owner: Option<Owner>) -> Option<Arc<Operation>> {
		OPERATION
			.try_with(|op| {
				(Arc::ptr_eq(self, &op.pool) && (owner.is_none() || op.owner == owner))
					.then(|| op.clone())
			})
			.ok()
			.flatten()
	}

	pub(super) async fn borrow(self: &Arc<Self>) -> Result<Permit, Error> {
		let Some(op) = self.current_operation(None) else {
			return self.acquire(None, None).await;
		};
		let mut first = None;
		op.admitted
			.get_or_try_init(|| async {
				first = Some(self.acquire(op.owner, Some(op.clone())).await?);
				Ok::<_, Error>(())
			})
			.await?;
		if let Some(permit) = first {
			return Ok(permit);
		}
		if op.borrows.load(Ordering::Relaxed) == 0 {
			return self.acquire(op.owner, Some(op)).await;
		}
		self.continuation()
	}

	/// A child of a live owner cannot wait for its parent's connection.
	/// It consumes a real slot even when it shares the parent's Tenant share.
	pub(super) fn continuation(self: &Arc<Self>) -> Result<Permit, Error> {
		let operation = self.current_operation(None);
		let owner = operation.as_ref().and_then(|op| op.owner);
		let mut state = self.state.lock().expect("database admission state");
		if state.used >= self.size {
			return Err(pool_busy("work", self.size));
		}
		state.borrowed(owner, operation.as_deref(), self.size);
		Ok(Permit {
			pool: self.clone(),
			owner,
			operation,
		})
	}

	async fn wait(
		self: &Arc<Self>,
		waiter: &Waiter<'_>,
		operation: Option<Arc<Operation>>,
	) -> Permit {
		loop {
			let changed = self.changed.notified();
			tokio::pin!(changed);
			changed.as_mut().enable();
			{
				let mut state = self.state.lock().expect("database admission state");
				if state.next(self.size) == Some(waiter.ticket) {
					state.admit(waiter.owner);
					state.borrowed(waiter.owner, operation.as_deref(), self.size);
					self.changed.notify_waiters();
					return Permit {
						pool: self.clone(),
						owner: waiter.owner,
						operation,
					};
				}
			}
			changed.await;
		}
	}

	async fn acquire(
		self: &Arc<Self>,
		owner: Option<Owner>,
		operation: Option<Arc<Operation>>,
	) -> Result<Permit, Error> {
		let ticket = {
			let mut state = self.state.lock().expect("database admission state");
			let ticket = state.next_ticket;
			state.next_ticket += 1;
			state.enqueue(owner, ticket);
			ticket
		};
		let waiter = Waiter {
			pool: self,
			owner,
			ticket,
		};
		match tokio::time::timeout(ACQUIRE_TIMEOUT, self.wait(&waiter, operation)).await {
			Ok(permit) => Ok(permit),
			Err(_) => {
				let state = self.state.lock().expect("database admission state");
				if state.over_share(waiter.owner.map(|o| o.tenant), self.size) {
					let share = state.share(self.size);
					Err(DatabaseError::new(
						DatabaseErrorKind::Timeout,
						format!(
							"Database fair share wait expired. The Work pool has {} connections and this Tenant's share is {share} operations.",
							self.size
						),
					)
					.with_code(FAIR_SHARE_CODE)
					.into())
				} else {
					Err(pool_busy("work", self.size))
				}
			}
		}
	}
}

struct Waiter<'a> {
	pool: &'a FairShare,
	owner: Option<Owner>,
	ticket: u64,
}

impl Drop for Waiter<'_> {
	fn drop(&mut self) {
		self.pool
			.state
			.lock()
			.expect("database admission state")
			.remove(self.ticket, self.owner);
		self.pool.changed.notify_waiters();
	}
}

pub(super) struct Permit {
	pool: Arc<FairShare>,
	owner: Option<Owner>,
	operation: Option<Arc<Operation>>,
}

impl Drop for Permit {
	fn drop(&mut self) {
		let mut state = self.pool.state.lock().expect("database admission state");
		state.used -= 1;
		if self
			.operation
			.as_ref()
			.is_none_or(|op| op.borrows.fetch_sub(1, Ordering::Relaxed) == 1)
			&& let Some(owner) = self.owner
		{
			let count = state
				.holders
				.get_mut(&owner.tenant)
				.expect("admitted Tenant");
			*count -= 1;
			if *count == 0 {
				state.holders.remove(&owner.tenant);
			}
		}
		state.update_pressure(self.pool.size);
		self.pool.changed.notify_waiters();
	}
}

#[cfg(test)]
mod tests;
