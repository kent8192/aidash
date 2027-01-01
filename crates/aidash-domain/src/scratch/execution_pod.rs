//! Placement and fencing of Run-private Execution Pods.
use crate::task::RunAuthority;
use chrono::Duration;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

pub const RENEW_INTERVAL: Duration = Duration::seconds(10);
pub const LEASE_DURATION: Duration = Duration::seconds(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionFence {
	pub pod_id: Uuid,
	pub pod_generation: NonZeroU64,
	pub authority: RunAuthority,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PodCapacity {
	pub cpu_millis: u32,
	pub memory_bytes: u64,
	pub storage_bytes: u64,
}

impl Default for PodCapacity {
	fn default() -> Self {
		Self {
			cpu_millis: 1000,
			memory_bytes: 2 << 30,
			storage_bytes: 20 << 30,
		}
	}
}

impl PodCapacity {
	/// Occupied storage includes PVCs retained by stopped Pods.
	pub fn can_place(self, occupied: Self, next: Self) -> bool {
		occupied
			.cpu_millis
			.checked_add(next.cpu_millis)
			.is_some_and(|n| n <= self.cpu_millis)
			&& occupied
				.memory_bytes
				.checked_add(next.memory_bytes)
				.is_some_and(|n| n <= self.memory_bytes)
			&& occupied
				.storage_bytes
				.checked_add(next.storage_bytes)
				.is_some_and(|n| n <= self.storage_bytes)
	}
}

/// The CPU and memory an Execution Pod's requests start at, and the floor it may
/// shrink to while its Runner follows what the Pod actually uses (#1503).
///
/// The Execution Pod capacity stays the ceiling: the reservation never exceeds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PodReservation {
	pub start_cpu_millis: u32,
	pub floor_cpu_millis: u32,
	pub start_memory_bytes: u64,
	pub floor_memory_bytes: u64,
}

impl Default for PodReservation {
	fn default() -> Self {
		Self {
			start_cpu_millis: 250,
			floor_cpu_millis: 100,
			start_memory_bytes: 512 << 20,
			floor_memory_bytes: 256 << 20,
		}
	}
}

impl PodReservation {
	/// Fit the requests within the limits of a retained Execution Pod.
	pub fn within(self, capacity: PodCapacity) -> Self {
		let start_cpu_millis = self.start_cpu_millis.min(capacity.cpu_millis);
		let start_memory_bytes = self.start_memory_bytes.min(capacity.memory_bytes);
		Self {
			start_cpu_millis,
			start_memory_bytes,
			floor_cpu_millis: self.floor_cpu_millis.min(start_cpu_millis),
			floor_memory_bytes: self.floor_memory_bytes.min(start_memory_bytes),
		}
	}
}
