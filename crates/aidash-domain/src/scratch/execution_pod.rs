//! Placement and fencing of Task-affine Execution Pods.
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

pub const RENEW_INTERVAL: Duration = Duration::seconds(10);
pub const LEASE_DURATION: Duration = Duration::seconds(30);
pub const ACTIVE_SPACE_WINDOW: Duration = Duration::minutes(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionFence {
	pub pod_id: Uuid,
	pub pod_generation: NonZeroU64,
	pub task_id: Uuid,
	pub task_generation: NonZeroU64,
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

/// The CPU and memory a Task Pod's requests start at, and the floor it may
/// shrink to while its Runner follows what the Pod actually uses (#1503).
///
/// The Task Pod capacity stays the ceiling: the reservation never exceeds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskPodReservation {
	pub start_cpu_millis: u32,
	pub floor_cpu_millis: u32,
	pub start_memory_bytes: u64,
	pub floor_memory_bytes: u64,
}

impl Default for TaskPodReservation {
	fn default() -> Self {
		Self {
			start_cpu_millis: 250,
			floor_cpu_millis: 100,
			start_memory_bytes: 512 << 20,
			floor_memory_bytes: 256 << 20,
		}
	}
}

impl TaskPodReservation {
	/// Fit the requests within the limits of a retained Task Pod.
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

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PodCapacityOverride {
	pub cpu_millis: Option<u32>,
	pub memory_bytes: Option<u64>,
	pub storage_bytes: Option<u64>,
	pub start_cpu_millis: Option<u32>,
	pub floor_cpu_millis: Option<u32>,
	pub start_memory_bytes: Option<u64>,
	pub floor_memory_bytes: Option<u64>,
}

impl PodCapacityOverride {
	fn resolve(&self, inherited: PodCapacity) -> PodCapacity {
		PodCapacity {
			cpu_millis: self.cpu_millis.unwrap_or(inherited.cpu_millis),
			memory_bytes: self.memory_bytes.unwrap_or(inherited.memory_bytes),
			storage_bytes: self.storage_bytes.unwrap_or(inherited.storage_bytes),
		}
	}

	fn resolve_reservation(&self, inherited: TaskPodReservation) -> TaskPodReservation {
		TaskPodReservation {
			start_cpu_millis: self.start_cpu_millis.unwrap_or(inherited.start_cpu_millis),
			floor_cpu_millis: self.floor_cpu_millis.unwrap_or(inherited.floor_cpu_millis),
			start_memory_bytes: self
				.start_memory_bytes
				.unwrap_or(inherited.start_memory_bytes),
			floor_memory_bytes: self
				.floor_memory_bytes
				.unwrap_or(inherited.floor_memory_bytes),
		}
	}

	fn sets_reservation(&self) -> bool {
		self.start_cpu_millis.is_some()
			|| self.floor_cpu_millis.is_some()
			|| self.start_memory_bytes.is_some()
			|| self.floor_memory_bytes.is_some()
	}
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PodCapacityPolicy {
	pub defaults: PodCapacityOverride,
	pub minimum: PodCapacityOverride,
	pub maximum: PodCapacityOverride,
	/// How long a tool call may wait for room for its Task Pod before it ends
	/// with `TASK_CAPACITY_EXHAUSTED` (#1384 decision 11). Unset is
	/// [`Self::DEFAULT_CAPACITY_WAIT_MINUTES`]; 1 to 60.
	pub capacity_wait_minutes: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PodCapacitySource {
	BuiltIn,
	Deployment,
	Tenant,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EffectivePodCapacity {
	pub capacity: PodCapacity,
	/// What the Pod's requests start at and may shrink to, inside `capacity`.
	pub reservation: TaskPodReservation,
	pub cpu_source: PodCapacitySource,
	pub memory_source: PodCapacitySource,
	pub storage_source: PodCapacitySource,
	/// The highest scope that set any part of the reservation: built-in,
	/// Deployment or Tenant.
	pub reservation_source: PodCapacitySource,
}

impl PodCapacityPolicy {
	pub fn describe(&self, overrides: &PodCapacityOverride) -> EffectivePodCapacity {
		fn source(tenant: bool, deployment: bool) -> PodCapacitySource {
			match (tenant, deployment) {
				(true, _) => PodCapacitySource::Tenant,
				(false, true) => PodCapacitySource::Deployment,
				(false, false) => PodCapacitySource::BuiltIn,
			}
		}
		let capacity = overrides.resolve(self.defaults.resolve(PodCapacity::default()));
		// Existing policies with smaller limits can inherit reservations.
		let built_in = TaskPodReservation::default().within(capacity);
		EffectivePodCapacity {
			capacity,
			reservation: overrides.resolve_reservation(self.defaults.resolve_reservation(built_in)),
			cpu_source: source(
				overrides.cpu_millis.is_some(),
				self.defaults.cpu_millis.is_some(),
			),
			memory_source: source(
				overrides.memory_bytes.is_some(),
				self.defaults.memory_bytes.is_some(),
			),
			storage_source: source(
				overrides.storage_bytes.is_some(),
				self.defaults.storage_bytes.is_some(),
			),
			reservation_source: source(
				overrides.sets_reservation(),
				self.defaults.sets_reservation(),
			),
		}
	}

	pub const DEFAULT_CAPACITY_WAIT_MINUTES: u32 = 10;

	/// How long a tool call waits for Task Pod room before it gives up.
	pub fn capacity_wait(&self) -> std::time::Duration {
		std::time::Duration::from_secs(
			u64::from(
				self.capacity_wait_minutes
					.unwrap_or(Self::DEFAULT_CAPACITY_WAIT_MINUTES),
			) * 60,
		)
	}

	pub fn validate(&self) -> crate::Result<()> {
		if self
			.capacity_wait_minutes
			.is_some_and(|minutes| !(1..=60).contains(&minutes))
		{
			return Err(crate::Error::Invalid(
				"task_pods.capacity_wait_minutes must be 1 to 60".into(),
			));
		}
		let minimum = self.minimum.resolve(Self::MINIMUM);
		let maximum = self.maximum.resolve(Self::MAXIMUM);
		if !minimum.contains(Self::MINIMUM)
			|| !maximum.contains(minimum)
			|| !Self::MAXIMUM.contains(maximum)
		{
			return Err(crate::Error::Invalid(
				"Invalid Deployment Task Pod capacity bounds".into(),
			));
		}
		self.check_override("Deployment defaults", &PodCapacityOverride::default())
	}

	const MINIMUM: PodCapacity = PodCapacity {
		cpu_millis: 1,
		memory_bytes: 64 << 20,
		storage_bytes: 1,
	};
	const MAXIMUM: PodCapacity = PodCapacity {
		cpu_millis: 256_000,
		memory_bytes: 1 << 40,
		storage_bytes: i64::MAX as u64,
	};

	pub fn check_override(
		&self,
		scope: &str,
		overrides: &PodCapacityOverride,
	) -> crate::Result<()> {
		let effective = self.describe(overrides);
		let capacity = effective.capacity;
		let minimum = self.minimum.resolve(Self::MINIMUM);
		let maximum = self.maximum.resolve(Self::MAXIMUM);
		for (name, value, min, max) in [
			(
				"cpu_millis",
				u64::from(capacity.cpu_millis),
				u64::from(minimum.cpu_millis),
				u64::from(maximum.cpu_millis),
			),
			(
				"memory_bytes",
				capacity.memory_bytes,
				minimum.memory_bytes,
				maximum.memory_bytes,
			),
			(
				"storage_bytes",
				capacity.storage_bytes,
				minimum.storage_bytes,
				maximum.storage_bytes,
			),
		] {
			if !(min..=max).contains(&value) {
				return Err(crate::Error::Invalid(format!(
					"Task Pod {name} for {scope} is {value}; expected {min} through {max}"
				)));
			}
		}
		Self::check_reservation(scope, effective.reservation, capacity)?;
		let min = self.minimum.resolve_reservation(TaskPodReservation {
			start_cpu_millis: 1,
			floor_cpu_millis: 1,
			start_memory_bytes: 1,
			floor_memory_bytes: 1,
		});
		let max = self.maximum.resolve_reservation(TaskPodReservation {
			start_cpu_millis: Self::MAXIMUM.cpu_millis,
			floor_cpu_millis: Self::MAXIMUM.cpu_millis,
			start_memory_bytes: Self::MAXIMUM.memory_bytes,
			floor_memory_bytes: Self::MAXIMUM.memory_bytes,
		});
		let actual = effective.reservation;
		for (name, value, min, max) in [
			(
				"start_cpu_millis",
				u64::from(actual.start_cpu_millis),
				u64::from(min.start_cpu_millis),
				u64::from(max.start_cpu_millis),
			),
			(
				"floor_cpu_millis",
				u64::from(actual.floor_cpu_millis),
				u64::from(min.floor_cpu_millis),
				u64::from(max.floor_cpu_millis),
			),
			(
				"start_memory_bytes",
				actual.start_memory_bytes,
				min.start_memory_bytes,
				max.start_memory_bytes,
			),
			(
				"floor_memory_bytes",
				actual.floor_memory_bytes,
				min.floor_memory_bytes,
				max.floor_memory_bytes,
			),
		] {
			if !(min..=max).contains(&value) {
				return Err(crate::Error::Invalid(format!(
					"Task Pod reservation {name} for {scope} is {value}; allowed range is {min} to {max}"
				)));
			}
		}
		Ok(())
	}

	/// The reservation starts small, shrinks to its floor and never exceeds the
	/// capacity that stays the Pod's ceiling (#1503 decision 7).
	fn check_reservation(
		scope: &str,
		reservation: TaskPodReservation,
		capacity: PodCapacity,
	) -> crate::Result<()> {
		for (name, floor, start, ceiling) in [
			(
				"CPU",
				u64::from(reservation.floor_cpu_millis),
				u64::from(reservation.start_cpu_millis),
				u64::from(capacity.cpu_millis),
			),
			(
				"memory",
				reservation.floor_memory_bytes,
				reservation.start_memory_bytes,
				capacity.memory_bytes,
			),
		] {
			if floor == 0 || floor > start || start > ceiling {
				return Err(crate::Error::Invalid(format!(
					"Task Pod reservation {name} for {scope} is floor {floor}, start {start}, capacity {ceiling}; expected 1 <= floor <= start <= capacity"
				)));
			}
		}
		Ok(())
	}
}

impl PodCapacity {
	fn contains(self, requested: Self) -> bool {
		self.cpu_millis >= requested.cpu_millis
			&& self.memory_bytes >= requested.memory_bytes
			&& self.storage_bytes >= requested.storage_bytes
	}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodState {
	Provisioning,
	Pooled,
	Running,
	Draining,
	Stopped,
	Lost,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExecutionPod {
	pub id: Uuid,
	pub scratch_space_id: Uuid,
	pub task_id: Option<Uuid>,
	pub generation: NonZeroU64,
	pub state: PodState,
	pub capacity: PodCapacity,
	pub lease_expires_at: Option<DateTime<Utc>>,
}

impl ExecutionPod {
	/// A late renewal cannot revive a lost Pod, even before the loss sweep.
	pub fn renew(&mut self, generation: NonZeroU64, now: DateTime<Utc>) -> bool {
		if generation != self.generation
			|| self.lease_expires_at.is_none_or(|deadline| deadline <= now)
		{
			return false;
		}
		self.lease_expires_at = Some(now + LEASE_DURATION);
		true
	}

	pub fn accepts(
		&self,
		fence: ExecutionFence,
		task_generation: NonZeroU64,
		now: DateTime<Utc>,
	) -> bool {
		self.state == PodState::Running
			&& self.task_id == Some(fence.task_id)
			&& self.id == fence.pod_id
			&& self.generation == fence.pod_generation
			&& fence.task_generation == task_generation
			&& self.lease_expires_at.is_some_and(|d| now < d)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn task_pod_settings_report_each_source_and_fit_an_eight_gib_space() {
		let mut policy = PodCapacityPolicy::default();
		let defaults = policy.describe(&PodCapacityOverride::default());
		assert_eq!(defaults.capacity, PodCapacity::default());
		assert_eq!(defaults.storage_source, PodCapacitySource::BuiltIn);

		policy.defaults.storage_bytes = Some(8 << 30);
		let tenant = PodCapacityOverride {
			cpu_millis: Some(750),
			..Default::default()
		};
		let size = policy.describe(&tenant);
		assert_eq!(size.cpu_source, PodCapacitySource::Tenant);
		assert_eq!(size.memory_source, PodCapacitySource::BuiltIn);
		assert_eq!(size.storage_source, PodCapacitySource::Deployment);
		let empty = PodCapacity {
			cpu_millis: 0,
			memory_bytes: 0,
			storage_bytes: 0,
		};
		assert!(size.capacity.can_place(empty, size.capacity));

		policy.maximum.cpu_millis = Some(1200);
		let invalid = PodCapacityOverride {
			cpu_millis: Some(1500),
			..Default::default()
		};
		assert!(policy.check_override("tenant", &tenant).is_ok());
		let error = policy.check_override("tenant", &invalid).unwrap_err();
		assert!(error.to_string().contains("cpu_millis for tenant is 1500"));
	}

	#[test]
	fn existing_small_ceiling_can_inherit_reservations_and_respects_configured_bounds() {
		let mut policy = PodCapacityPolicy::default();
		let tenant = PodCapacityOverride {
			cpu_millis: Some(50),
			memory_bytes: Some(128 << 20),
			..Default::default()
		};
		policy.check_override("tenant", &tenant).unwrap();
		assert_eq!(
			policy.describe(&tenant).reservation,
			TaskPodReservation {
				start_cpu_millis: 50,
				floor_cpu_millis: 50,
				start_memory_bytes: 128 << 20,
				floor_memory_bytes: 128 << 20,
			}
		);
		policy.minimum.start_cpu_millis = Some(100);
		policy.validate().unwrap();
		assert!(
			policy
				.check_override("tenant", &tenant)
				.unwrap_err()
				.to_string()
				.contains("start_cpu_millis")
		);
	}

	#[test]
	fn task_pod_reservation_resolves_built_in_then_deployment_then_tenant() {
		let policy = PodCapacityPolicy::default();
		let built_in = policy.describe(&PodCapacityOverride::default());
		assert_eq!(built_in.reservation, TaskPodReservation::default());
		assert_eq!(built_in.reservation_source, PodCapacitySource::BuiltIn);
		assert_eq!(
			serde_json::to_value(built_in.reservation).unwrap(),
			serde_json::json!({
				"start_cpu_millis": 250,
				"floor_cpu_millis": 100,
				"start_memory_bytes": 512 << 20,
				"floor_memory_bytes": 256 << 20,
			})
		);

		let mut deployment = PodCapacityPolicy::default();
		deployment.defaults.start_memory_bytes = Some(768 << 20);
		deployment.defaults.floor_memory_bytes = Some(384 << 20);
		let from_deployment = deployment.describe(&PodCapacityOverride::default());
		assert_eq!(from_deployment.reservation.start_memory_bytes, 768 << 20);
		assert_eq!(from_deployment.reservation.floor_memory_bytes, 384 << 20);
		assert_eq!(
			from_deployment.reservation_source,
			PodCapacitySource::Deployment
		);

		let tenant = PodCapacityOverride {
			start_cpu_millis: Some(500),
			floor_cpu_millis: Some(200),
			..Default::default()
		};
		let from_tenant = deployment.describe(&tenant);
		assert_eq!(from_tenant.reservation.start_cpu_millis, 500);
		assert_eq!(from_tenant.reservation.floor_cpu_millis, 200);
		// The Tenant set no memory value, so the Deployment's survives.
		assert_eq!(from_tenant.reservation.start_memory_bytes, 768 << 20);
		assert_eq!(from_tenant.reservation_source, PodCapacitySource::Tenant);
	}

	#[test]
	fn task_pod_reservation_must_fit_between_its_floor_and_the_capacity() {
		let policy = PodCapacityPolicy::default();
		let inverted = PodCapacityOverride {
			start_cpu_millis: Some(100),
			floor_cpu_millis: Some(200),
			..Default::default()
		};
		let error = policy.check_override("tenant", &inverted).unwrap_err();
		assert!(error.to_string().contains("reservation CPU for tenant"));
		assert!(
			error
				.to_string()
				.contains("1 <= floor <= start <= capacity")
		);

		let above_capacity = PodCapacityOverride {
			start_memory_bytes: Some(3 << 30),
			..Default::default()
		};
		let error = policy
			.check_override("tenant", &above_capacity)
			.unwrap_err();
		assert!(error.to_string().contains("reservation memory for tenant"));

		let zero_floor = PodCapacityOverride {
			floor_cpu_millis: Some(0),
			..Default::default()
		};
		assert!(policy.check_override("tenant", &zero_floor).is_err());

		let fits = PodCapacityOverride {
			start_cpu_millis: Some(400),
			floor_cpu_millis: Some(150),
			start_memory_bytes: Some(1 << 30),
			floor_memory_bytes: Some(256 << 20),
			..Default::default()
		};
		assert!(policy.check_override("tenant", &fits).is_ok());
	}

	#[test]
	fn lease_boundary_refuses_late_renewals_and_commands() {
		let now = Utc::now();
		let generation = NonZeroU64::MIN;
		let fence = ExecutionFence {
			pod_id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			pod_generation: generation,
			task_generation: generation,
		};
		let mut pod = ExecutionPod {
			id: fence.pod_id,
			scratch_space_id: Uuid::new_v4(),
			task_id: Some(fence.task_id),
			generation,
			state: PodState::Running,
			capacity: PodCapacity::default(),
			lease_expires_at: Some(now + LEASE_DURATION),
		};
		assert!(pod.accepts(fence, generation, now));
		assert!(!pod.accepts(fence, generation, now + LEASE_DURATION));
		assert!(!pod.renew(generation, now + LEASE_DURATION));
		let next = NonZeroU64::new(2).unwrap();
		assert!(!pod.accepts(fence, next, now));
		assert!(!pod.renew(next, now));
		assert!(pod.renew(generation, now + RENEW_INTERVAL));
		assert_eq!(
			pod.lease_expires_at,
			Some(now + RENEW_INTERVAL + LEASE_DURATION)
		);
	}
}
