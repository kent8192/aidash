//! Tracks unconfirmed `OutsideTx` database disposals until PostgreSQL's
//! `after_release` confirms rollback and session reset (ADR 0234).
use aidash_application::{outside_tx::DisposalFence, task_group::DisposalHold};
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
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT: LazyLock<Mutex<HashMap<BackendKey, Entry>>> = LazyLock::new(Default::default);
static HAS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct Entry {
	generation: u64,
	owner_id: Option<u64>,
	fence: Option<DisposalFence>,
	hold: Option<DisposalHold>,
}

/// Append the physical backend identity columns to `select` through Reinhardt Query
/// so `stage_events` and `after_release` share the same projection and column names.
pub(super) fn select_backend_identity(select: &mut reinhardt::query::SelectStatement) {
	use reinhardt::query::{Alias, Expr};
	select
		.expr_as(
			Expr::cust("(SELECT system_identifier FROM pg_control_system())"),
			Alias::new("system_id"),
		)
		.expr_as(Expr::cust("pg_backend_pid()"), Alias::new("backend_pid"));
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
		// Reclaim owner-scoped fences orphaned if `after_release` was skipped
		// (`pool.is_closed`, `max_lifetime`) or failed before reading backend
		// identity. Drop fences outside `IN_FLIGHT`'s lock to preserve lock
		// ordering. Keep entries that still hold a `DrainSupervisor`
		// `DisposalHold` until `after_release` confirms physical rollback or
		// hard-closes the connection.
		let mut removed = Vec::new();
		{
			let mut map = lock_in_flight();
			let keys: Vec<BackendKey> = map
				.iter()
				.filter_map(|(key, entry)| (entry.owner_id == Some(self.0)).then_some(*key))
				.collect();
			for key in keys {
				if let Some(entry) = map.get_mut(&key) {
					if let Some(fence) = entry.fence.take() {
						removed.push(fence);
					}
					entry.owner_id = None;
					if entry.hold.is_none() {
						map.remove(&key);
					}
				}
			}
			update_flag(&map);
		}
		drop(removed);
	}
}

pub(super) async fn scope<T>(slot: Slot, work: impl AsyncFnOnce() -> T) -> T {
	ACTIVE_SLOT.scope(slot, work()).await
}

pub(super) fn has_slot() -> bool {
	ACTIVE_SLOT.try_with(|_| ()).is_ok()
}

pub(super) fn should_track() -> bool {
	has_slot() || aidash_application::task_group::has_disposal_hold()
}

pub(super) fn take_slot(key: BackendKey) -> Option<PendingDisposal> {
	let fence = ACTIVE_SLOT
		.try_with(|slot| {
			slot.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.take()
		})
		.ok()
		.flatten();
	let hold = aidash_application::task_group::current_disposal_hold();
	if fence.is_none() && hold.is_none() {
		return None;
	}
	let owner_id = ACTIVE_OWNER.try_with(|id| *id).ok();
	let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
	Some(PendingDisposal {
		key,
		generation,
		owner_id,
		state: PendingState::Local { fence, hold },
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
		if let Some(fence) = entry.fence {
			fence.confirm();
		}
		drop(entry.hold);
	}
}

/// Confirm only the specific checkout generation so a late confirmation from a
/// prior transaction cannot clear a newer fence registered on the same backend.
fn confirm_generation(key: BackendKey, generation: u64) {
	let removed = {
		let mut map = lock_in_flight();
		let matches = map
			.get(&key)
			.is_some_and(|entry| entry.generation == generation);
		let removed = matches.then(|| map.remove(&key)).flatten();
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		if let Some(fence) = entry.fence {
			fence.confirm();
		}
		drop(entry.hold);
	}
}

/// `after_release` failed and SQLx is hard-closing the connection. Remove the
/// pool entry to avoid leaking, keep the owner fenced while its scope lives,
/// and release the child's drain hold once the connection is closed.
pub(super) fn transfer_to_owner(key: BackendKey) {
	let removed = {
		let mut map = lock_in_flight();
		let removed = map.remove(&key);
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		if let Some(fence) = entry.fence {
			fence.transfer_to_owner();
		}
		drop(entry.hold);
	}
}

#[cfg(test)]
pub(crate) fn in_flight_count() -> usize {
	lock_in_flight().len()
}

#[cfg(test)]
fn has_entry(key: BackendKey) -> bool {
	lock_in_flight().contains_key(&key)
}

enum PendingState {
	Local {
		fence: Option<DisposalFence>,
		hold: Option<DisposalHold>,
	},
	Registered,
	Confirmed,
}

/// Owns a transaction's `DisposalFence` and/or `DrainSupervisor` `DisposalHold`
/// until `commit`/`rollback` confirms disposal or hands them to `IN_FLIGHT`
/// for `after_release` cleanup.
pub(in crate::database) struct PendingDisposal {
	key: BackendKey,
	generation: u64,
	owner_id: Option<u64>,
	state: PendingState,
}

impl PendingDisposal {
	fn register(&mut self, next: PendingState) {
		if let PendingState::Local { mut fence, hold } = std::mem::replace(&mut self.state, next) {
			if let Some(fence) = fence.as_mut() {
				fence.activate();
			}
			let mut map = lock_in_flight();
			map.insert(
				self.key,
				Entry {
					generation: self.generation,
					owner_id: self.owner_id,
					fence,
					hold,
				},
			);
			update_flag(&map);
		}
	}

	/// Register the fence/hold before awaiting a terminal `commit`/`rollback`
	/// so a cancellation racing with `after_release` cannot drop the entry
	/// after `after_release` already ran.
	pub(super) fn register_before_terminal(&mut self) {
		self.register(PendingState::Registered);
	}

	pub(super) fn confirm(&mut self) {
		match std::mem::replace(&mut self.state, PendingState::Confirmed) {
			PendingState::Local { fence, hold } => {
				if let Some(fence) = fence {
					fence.confirm();
				}
				drop(hold);
			}
			PendingState::Registered => confirm_generation(self.key, self.generation),
			PendingState::Confirmed => {}
		}
	}
}

impl Drop for PendingDisposal {
	fn drop(&mut self) {
		self.register(PendingState::Confirmed);
	}
}

/// Ensure a future carrying a `Slot` stays `Send` when awaited inside `Pool`.
#[allow(dead_code)]
fn _assert_scope_send<F: Future + Send>(future: F) -> impl Future<Output = F::Output> + Send {
	future
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::{dispatch_provider, run_owner, run_root};
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;

	#[tokio::test]
	async fn late_confirmation_from_prior_generation_keeps_reused_backend_fenced() {
		let backend = BackendKey {
			system_id: 900_001,
			backend_pid: 42,
		};

		// Owner A registers its disposal before terminal await; simulate SQLx's
		// spawned `after_release` clearing A and returning the backend before A
		// resumes `PendingDisposal::confirm`.
		let mut pending_a = run_owner(run_root(async |outside| {
			let fence = outside.disposal_fence("tx A");
			let slot = Arc::new(Mutex::new(Some(fence)));
			let mut pending = scope(slot, async || {
				take_slot(backend).expect("slot must hold A's fence")
			})
			.await;
			pending.register_before_terminal();
			assert!(has_entry(backend));

			confirm(backend);
			assert!(!has_entry(backend));
			let dispatched = dispatch_provider(outside, async || 1_u8).await;
			assert_eq!(dispatched, 1);
			pending
		}))
		.await;

		// Owner B reuses the same physical backend and holds an unconfirmed
		// rollback fence.
		let (b_registered_tx, b_registered_rx) = tokio::sync::oneshot::channel();
		let (a_confirmed_tx, a_confirmed_rx) = tokio::sync::oneshot::channel();
		let b_task = tokio::spawn(run_owner(async move {
			let _pending_b = run_root(async |outside| {
				let fence = outside.disposal_fence("held B rollback");
				let slot = Arc::new(Mutex::new(Some(fence)));
				let mut pending = scope(slot, async || {
					take_slot(backend).expect("slot must hold B's fence")
				})
				.await;
				pending.register_before_terminal();
				pending
			})
			.await;
			assert!(has_entry(backend));
			b_registered_tx.send(()).unwrap();
			a_confirmed_rx.await.unwrap();

			// A's late confirmation must leave B's fence intact.
			assert!(has_entry(backend));
			let started = Arc::new(AtomicBool::new(false));
			let flag = started.clone();
			let attempt = AssertUnwindSafe(run_root(async move |outside| {
				dispatch_provider(outside, async move || {
					flag.store(true, Ordering::SeqCst);
				})
				.await;
			}))
			.catch_unwind()
			.await;
			let panic = attempt.expect_err("B must stay fenced after A's late confirm");
			let message = panic
				.downcast_ref::<String>()
				.map(String::as_str)
				.or_else(|| panic.downcast_ref::<&str>().copied())
				.expect("string panic payload");
			assert!(
				message.contains("unconfirmed disposal of held B rollback"),
				"unexpected panic message: {message}"
			);
			assert!(!started.load(Ordering::SeqCst));

			// Once B's own physical disposal is acknowledged, B can proceed.
			confirm(backend);
			assert!(!has_entry(backend));
			let recovered =
				run_root(async |outside| dispatch_provider(outside, async || 2_u8).await).await;
			assert_eq!(recovered, 2);
		}));

		b_registered_rx.await.unwrap();
		pending_a.confirm();
		a_confirmed_tx.send(()).unwrap();
		b_task.await.unwrap();
		assert!(!has_entry(backend));
	}

	#[test]
	fn backend_identity_query_uses_reinhardt_query() {
		use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};
		let mut select = Query::select();
		select_backend_identity(&mut select);
		let sql = select.to_string(PostgresQueryBuilder);
		assert!(sql.starts_with("SELECT "), "{sql}");
		assert!(sql.contains("pg_control_system()"), "{sql}");
		assert!(sql.contains("system_id"), "{sql}");
		assert!(sql.contains("pg_backend_pid()"), "{sql}");
		assert!(sql.contains("backend_pid"), "{sql}");
	}
}
