//! Tracks unconfirmed `OutsideTx` database disposals until PostgreSQL's
//! `after_release` confirms rollback and session reset (ADR 0234).
use aidash_application::outside_tx::DisposalFence;
use std::{
	collections::HashMap,
	future::Future,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub(in crate::database) struct BackendKey {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) backend_pid: i32,
}

type Slot = Arc<Mutex<Option<DisposalFence>>>;

tokio::task_local! {
	static ACTIVE_OWNER: u64;
	static ACTIVE_SLOT: Slot;
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT: LazyLock<Mutex<HashMap<BackendKey, Entry>>> = LazyLock::new(Default::default);
static HAS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct Entry {
	owner_id: Option<u64>,
	fence: DisposalFence,
}

fn lock_in_flight() -> std::sync::MutexGuard<'static, HashMap<BackendKey, Entry>> {
	IN_FLIGHT
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn update_flag(map: &HashMap<BackendKey, Entry>) {
	HAS_IN_FLIGHT.store(!map.is_empty(), Ordering::Release);
}

pub(super) async fn run_owner<T>(work: impl Future<Output = T>) -> T {
	if ACTIVE_OWNER.try_with(|_| ()).is_ok() {
		return work.await;
	}
	let owner_id = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
	let _guard = OwnerGuard(owner_id);
	ACTIVE_OWNER.scope(owner_id, work).await
}

struct OwnerGuard(u64);

impl Drop for OwnerGuard {
	fn drop(&mut self) {
		// Reclaim entries orphaned if `after_release` was skipped (`pool.is_closed`,
		// `max_lifetime`) or failed before reading backend identity.
		// Drop fences outside `IN_FLIGHT`'s lock to preserve lock ordering.
		let removed: Vec<DisposalFence> = {
			let mut map = lock_in_flight();
			let keys: Vec<BackendKey> = map
				.iter()
				.filter_map(|(key, entry)| (entry.owner_id == Some(self.0)).then_some(*key))
				.collect();
			let mut removed = Vec::with_capacity(keys.len());
			for key in keys {
				if let Some(entry) = map.remove(&key) {
					removed.push(entry.fence);
				}
			}
			update_flag(&map);
			removed
		};
		drop(removed);
	}
}

pub(super) async fn scope<T>(slot: Slot, work: impl AsyncFnOnce() -> T) -> T {
	ACTIVE_SLOT.scope(slot, work()).await
}

pub(super) fn has_slot() -> bool {
	ACTIVE_SLOT.try_with(|_| ()).is_ok()
}

pub(super) fn take_slot(key: BackendKey) -> Option<PendingDisposal> {
	let fence = ACTIVE_SLOT
		.try_with(|slot| {
			slot.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.take()
		})
		.ok()
		.flatten()?;
	let owner_id = ACTIVE_OWNER.try_with(|id| *id).ok();
	Some(PendingDisposal {
		key,
		owner_id,
		state: PendingState::Local(fence),
	})
}

pub(super) fn has_in_flight() -> bool {
	HAS_IN_FLIGHT.load(Ordering::Acquire)
}

/// Confirm definitive physical disposal after `RESET ROLE` and `RESET ALL`.
pub(super) fn confirm(key: BackendKey) {
	let removed = {
		let mut map = lock_in_flight();
		let removed = map.remove(&key);
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		entry.fence.confirm();
	}
}

/// `after_release` failed and SQLx is hard-closing the connection. Remove the
/// pool entry to avoid leaking, and keep the owner fenced while its scope lives.
pub(super) fn transfer_to_owner(key: BackendKey) {
	let removed = {
		let mut map = lock_in_flight();
		let removed = map.remove(&key);
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		entry.fence.transfer_to_owner();
	}
}

#[cfg(test)]
pub(super) fn in_flight_count() -> usize {
	lock_in_flight().len()
}

enum PendingState {
	Local(DisposalFence),
	Registered,
	Confirmed,
}

/// Owns a transaction's `DisposalFence` until `commit`/`rollback` confirms
/// disposal or hands it to `IN_FLIGHT` for `after_release` cleanup.
pub(in crate::database) struct PendingDisposal {
	key: BackendKey,
	owner_id: Option<u64>,
	state: PendingState,
}

impl PendingDisposal {
	/// Register the fence before awaiting a terminal `commit`/`rollback` so a
	/// cancellation racing with `after_release` cannot drop the entry after
	/// `after_release` already ran.
	pub(super) fn register_before_terminal(&mut self) {
		if let PendingState::Local(mut fence) =
			std::mem::replace(&mut self.state, PendingState::Registered)
		{
			fence.activate();
			let mut map = lock_in_flight();
			map.insert(
				self.key,
				Entry {
					owner_id: self.owner_id,
					fence,
				},
			);
			update_flag(&map);
		}
	}

	pub(super) fn confirm(&mut self) {
		match std::mem::replace(&mut self.state, PendingState::Confirmed) {
			PendingState::Local(fence) => fence.confirm(),
			PendingState::Registered => confirm(self.key),
			PendingState::Confirmed => {}
		}
	}
}

impl Drop for PendingDisposal {
	fn drop(&mut self) {
		if let PendingState::Local(mut fence) =
			std::mem::replace(&mut self.state, PendingState::Confirmed)
		{
			fence.activate();
			let mut map = lock_in_flight();
			map.insert(
				self.key,
				Entry {
					owner_id: self.owner_id,
					fence,
				},
			);
			update_flag(&map);
		}
	}
}

/// Ensure a future carrying a `Slot` stays `Send` when awaited inside `Pool`.
#[allow(dead_code)]
fn _assert_scope_send<F: Future + Send>(future: F) -> impl Future<Output = F::Output> + Send {
	future
}
