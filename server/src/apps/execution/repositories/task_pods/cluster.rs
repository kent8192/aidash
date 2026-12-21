//! The storage the cluster can still provision for one Task Layer volume
//! (#1384 decision 12). A Scratch Space's capacity is a budget the server
//! keeps; the cluster's storage can be smaller, and a Layer it cannot hold
//! stays Pending without a reason. The Runner reads CSIStorageCapacity, which
//! drivers such as TopoLVM publish per node.
use crate::store::Store;
use std::{
	collections::BTreeMap,
	sync::Mutex,
	time::{Duration, Instant},
};

/// Age the sample from request start. A slow reply is not a fresh sample.
const FRESH: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(super) struct Reading {
	pub(super) free: Option<u64>,
	pub(super) profile: super::storage::Profile,
}

// Preserve a release boundary even when no reading is cached. An outstanding
// poll from before the release must not put the old shortage back. Each
// configured Runner has its own boundary and expired entries can be dropped
// because outstanding reads of that age are also rejected.
struct Observation {
	started: Instant,
	reading: Option<Reading>,
}

static LAST: Mutex<BTreeMap<String, Observation>> = Mutex::new(BTreeMap::new());

pub(super) fn cached(store: &Store) -> Option<Reading> {
	let endpoint = &store.capabilities.0.runner.as_ref()?.endpoint;
	let last = LAST.lock().unwrap_or_else(|e| e.into_inner());
	let sample = last.get(endpoint)?;
	sample.reading.filter(|_| sample.started.elapsed() < FRESH)
}

fn record(store: &Store, sample: Observation) -> Option<Reading> {
	let endpoint = &store.capabilities.0.runner.as_ref()?.endpoint;
	let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
	let now = Instant::now();
	last.retain(|_, previous| now.duration_since(previous.started) < FRESH);
	if now.duration_since(sample.started) >= FRESH
		|| last.get(endpoint).is_some_and(|previous| {
			previous.started > sample.started
				|| (previous.started == sample.started && sample.reading.is_some())
		}) {
		return None;
	}
	let reading = sample.reading;
	last.insert(endpoint.clone(), sample);
	reading
}

pub(super) fn invalidate(store: &Store) {
	record(
		store,
		Observation {
			started: Instant::now(),
			reading: None,
		},
	);
}

pub(super) fn observed_free_bytes(store: &Store) -> Option<u64> {
	cached(store).and_then(|reading| reading.free)
}

pub(super) fn profile(store: &Store) -> Option<super::storage::Profile> {
	cached(store).map(|reading| reading.profile)
}

pub(super) fn observe(
	store: &Store,
	started: Instant,
	reply: &serde_json::Value,
) -> Option<Reading> {
	let reading = Reading {
		free: reply["largest_free_bytes"].as_u64(),
		profile: serde_json::from_value(reply.clone()).unwrap_or_default(),
	};
	record(
		store,
		Observation {
			started,
			reading: Some(reading),
		},
	)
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

/// Poll without holding Access or the placement transaction. A superseded
/// answer cannot justify reclaiming another Task's Pod.
pub(crate) async fn refresh(store: &Store) -> Option<u64> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	store.capabilities.0.runner.as_ref()?;
	let runner = crate::bootstrap::operation_runner(store).ok()?;
	let started = Instant::now();
	let value = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			runner
				.request(outside, "GET", "/v2/storage-capacity", None)
				.await
		},
	))
	.await
	.unwrap_or_default();
	observe(store, started, &value).and_then(|reading| reading.free)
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
