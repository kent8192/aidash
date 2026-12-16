//! The storage the cluster can still provision for one Task Layer volume
//! (#1384 decision 12). A Scratch Space's capacity is a budget the server
//! keeps; the cluster's storage can be smaller, and a Layer it cannot hold
//! stays Pending without a reason. The Runner reads CSIStorageCapacity, which
//! drivers such as TopoLVM publish per node.
use crate::store::Store;
use std::{
	sync::Mutex,
	time::{Duration, Instant},
};

/// How long one reading is reused: a scratch read places a Task Pod on every
/// call, and the cluster publishes new figures far less often.
const FRESH: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct Reading {
	at: Instant,
	free: Option<u64>,
	profile: super::storage::Profile,
}

static LAST: Mutex<Option<(String, Reading)>> = Mutex::new(None);

fn cached(store: &Store) -> Option<Reading> {
	let endpoint = &store.capabilities.0.runner.as_ref()?.endpoint;
	let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
	last.as_ref()
		.filter(|(id, reading)| id == endpoint && reading.at.elapsed() < FRESH)
		.map(|(_, reading)| *reading)
}

/// A confirmed release can change both the available bytes and the profile.
/// Never evict a reading for another Runner.
pub(super) fn invalidate(store: &Store) {
	let Some(runner) = &store.capabilities.0.runner else {
		return;
	};
	let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
	if last.as_ref().is_some_and(|(id, _)| id == &runner.endpoint) {
		*last = None;
	}
}

/// Tool preparation may borrow an outer Access. Use the capacity poller's
/// latest observation, with the same unknown-capacity policy as a failed GET.
pub(crate) fn observed_free_bytes(store: &Store) -> Option<u64> {
	cached(store).and_then(|reading| reading.free)
}

pub(super) fn profile(store: &Store) -> Option<super::storage::Profile> {
	cached(store).map(|reading| reading.profile)
}

pub(super) fn observe(store: &Store, reply: &serde_json::Value) -> Option<u64> {
	let endpoint = &store.capabilities.0.runner.as_ref()?.endpoint;
	let free = reply["largest_free_bytes"].as_u64();
	let profile = serde_json::from_value(reply.clone()).unwrap_or_default();
	*LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((
		endpoint.clone(),
		Reading {
			at: Instant::now(),
			free,
			profile,
		},
	));
	free
}

/// The largest volume the cluster can still provision for a Task Layer, or
/// None when it is unknown: no Runner, no storage class, a driver that
/// publishes nothing, or a Runner that cannot be reached. Unknown admits as
/// before.
pub(crate) async fn largest_free_bytes(store: &Store) -> Option<u64> {
	if let Some(reading) = cached(store) {
		return reading.free;
	}
	refresh(store).await
}

/// A confirmed purge invalidates the pre-placement capacity reading.
pub(crate) async fn refresh(store: &Store) -> Option<u64> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	store.capabilities.0.runner.as_ref()?;
	let runner = crate::bootstrap::operation_runner(store).ok()?;
	let value = runner
		.request("GET", "/v2/storage-capacity", None)
		.await
		.unwrap_or_default();
	observe(store, &value)
}

/// Why a new Task Layer cannot be provisioned, when the cluster says so.
pub(crate) fn refusal(free: Option<u64>, needed: u64) -> Option<String> {
	let free = free?;
	(free < needed).then(|| {
		format!(
			"The cluster can provision at most {} for one volume, and a Task Layer needs {}. Free room by ending or clearing Tasks, or ask a Deployment administrator to add storage.",
			super::waits::gib(free),
			super::waits::gib(needed)
		)
	})
}

#[cfg(test)]
mod tests {
	#[test]
	fn refuses_only_what_the_cluster_cannot_hold() {
		assert!(super::refusal(None, 20 << 30).is_none());
		assert!(super::refusal(Some(30 << 30), 20 << 30).is_none());
		assert!(
			super::refusal(Some(14 << 30), 20 << 30)
				.unwrap()
				.contains("14.0 GiB")
		);
	}
}
