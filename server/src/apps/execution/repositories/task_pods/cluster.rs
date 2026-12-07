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

static LAST: Mutex<Option<(Instant, Option<u64>)>> = Mutex::new(None);

/// The largest volume the cluster can still provision for a Task Layer, or
/// None when it is unknown: no Runner, no storage class, a driver that
/// publishes nothing, or a Runner that cannot be reached. Unknown admits as
/// before.
pub(crate) async fn largest_free_bytes(store: &Store) -> Option<u64> {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	if let Some((at, value)) = *LAST.lock().unwrap_or_else(|e| e.into_inner())
		&& at.elapsed() < FRESH
	{
		return value;
	}
	store.capabilities.0.runner.as_ref()?;
	let runner = crate::bootstrap::operation_runner(store).ok()?;
	let value = runner
		.request("GET", "/v2/storage-capacity", None)
		.await
		.ok()
		.and_then(|reply| reply["largest_free_bytes"].as_u64());
	*LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), value));
	value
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
