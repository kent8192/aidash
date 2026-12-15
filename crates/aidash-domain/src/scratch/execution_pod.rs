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
	pub start_storage_bytes: Option<u64>,
	pub floor_storage_bytes: Option<u64>,
	pub adaptive_storage: Option<bool>,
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

	fn resolve_storage(&self, start: u64, floor: u64) -> (u64, u64) {
		(
			self.start_storage_bytes.unwrap_or(start),
			self.floor_storage_bytes.unwrap_or(floor),
		)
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EffectivePodCapacity {
	pub capacity: PodCapacity,
	/// What the Pod's requests start at and may shrink to, inside `capacity`.
	pub reservation: TaskPodReservation,
	/// Initial Task Layer storage allocation in adaptive mode, inside `capacity.storage_bytes`.
	pub start_storage_bytes: u64,
	/// Minimum Task Layer storage allocation in adaptive mode, at most `start_storage_bytes`.
	pub floor_storage_bytes: u64,
	/// Whether fresh Task Layer volumes start small and grow with use (ADR 0210).
	pub adaptive_storage: bool,
	pub cpu_source: PodCapacitySource,
	pub memory_source: PodCapacitySource,
	pub storage_source: PodCapacitySource,
	/// The highest scope that set any part of the reservation: built-in,
	/// Deployment or Tenant.
	pub reservation_source: PodCapacitySource,
	pub start_storage_source: PodCapacitySource,
	pub floor_storage_source: PodCapacitySource,
	pub adaptive_storage_source: PodCapacitySource,
}

impl PodCapacityPolicy {
	/// Default initial storage allocation for a fresh Task Layer volume in
	/// adaptive mode (2 GiB, ADR 0210).
	pub const DEFAULT_START_STORAGE_BYTES: u64 = 2 << 30;
	/// Default minimum storage allocation for a fresh Task Layer volume in
	/// adaptive mode (1 GiB, ADR 0210).
	pub const DEFAULT_FLOOR_STORAGE_BYTES: u64 = 1 << 30;
	/// Whether adaptive Task Layer storage is enabled by default (ADR 0210).
	pub const DEFAULT_ADAPTIVE_STORAGE: bool = true;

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
		let built_in_start_storage = Self::DEFAULT_START_STORAGE_BYTES.min(capacity.storage_bytes);
		let built_in_floor_storage = Self::DEFAULT_FLOOR_STORAGE_BYTES.min(built_in_start_storage);
		let (deployment_start_storage, deployment_floor_storage) = self
			.defaults
			.resolve_storage(built_in_start_storage, built_in_floor_storage);
		let (start_storage_bytes, floor_storage_bytes) =
			overrides.resolve_storage(deployment_start_storage, deployment_floor_storage);
		let (adaptive_storage, adaptive_storage_source) = match (
			overrides.adaptive_storage,
			self.defaults.adaptive_storage,
			self.maximum.adaptive_storage,
		) {
			(Some(value), _, _) => (value, PodCapacitySource::Tenant),
			(None, Some(value), _) => (value, PodCapacitySource::Deployment),
			(None, None, Some(false)) => (false, PodCapacitySource::Deployment),
			(None, None, _) => (Self::DEFAULT_ADAPTIVE_STORAGE, PodCapacitySource::BuiltIn),
		};
		EffectivePodCapacity {
			capacity,
			reservation: overrides.resolve_reservation(self.defaults.resolve_reservation(built_in)),
			start_storage_bytes,
			floor_storage_bytes,
			adaptive_storage,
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
			start_storage_source: source(
				overrides.start_storage_bytes.is_some(),
				self.defaults.start_storage_bytes.is_some(),
			),
			floor_storage_source: source(
				overrides.floor_storage_bytes.is_some(),
				self.defaults.floor_storage_bytes.is_some(),
			),
			adaptive_storage_source,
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
		let min_res = self.minimum.resolve_reservation(TaskPodReservation {
			start_cpu_millis: 1,
			floor_cpu_millis: 1,
			start_memory_bytes: 1,
			floor_memory_bytes: 1,
		});
		let max_res = self.maximum.resolve_reservation(TaskPodReservation {
			start_cpu_millis: Self::MAXIMUM.cpu_millis,
			floor_cpu_millis: Self::MAXIMUM.cpu_millis,
			start_memory_bytes: Self::MAXIMUM.memory_bytes,
			floor_memory_bytes: Self::MAXIMUM.memory_bytes,
		});
		let (min_start_storage, min_floor_storage) = self.minimum.resolve_storage(1, 1);
		let (max_start_storage, max_floor_storage) = self
			.maximum
			.resolve_storage(Self::MAXIMUM.storage_bytes, Self::MAXIMUM.storage_bytes);
		let valid_bounds = [
			(
				u64::from(min_res.floor_cpu_millis),
				u64::from(max_res.floor_cpu_millis),
				u64::from(min_res.start_cpu_millis),
				u64::from(max_res.start_cpu_millis),
				u64::from(maximum.cpu_millis),
			),
			(
				min_res.floor_memory_bytes,
				max_res.floor_memory_bytes,
				min_res.start_memory_bytes,
				max_res.start_memory_bytes,
				maximum.memory_bytes,
			),
			(
				min_floor_storage,
				max_floor_storage,
				min_start_storage,
				max_start_storage,
				maximum.storage_bytes,
			),
		]
		.into_iter()
		.all(|(min_floor, max_floor, min_start, max_start, max_cap)| {
			min_floor >= 1
				&& min_floor <= max_floor
				&& min_start >= 1
				&& min_start <= max_start
				&& min_floor <= max_start
				&& min_start <= max_cap
		});
		let min_adaptive = self.minimum.adaptive_storage.unwrap_or(false);
		let max_adaptive = self.maximum.adaptive_storage.unwrap_or(true);
		if !valid_bounds || (min_adaptive && !max_adaptive) {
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
		if effective.floor_storage_bytes == 0
			|| effective.floor_storage_bytes > effective.start_storage_bytes
			|| effective.start_storage_bytes > capacity.storage_bytes
		{
			return Err(crate::Error::Invalid(format!(
				"Task Pod storage reservation for {scope} is floor {}, start {}, capacity {}; expected 1 <= floor <= start <= capacity",
				effective.floor_storage_bytes,
				effective.start_storage_bytes,
				capacity.storage_bytes
			)));
		}
		let (min_start_storage, min_floor_storage) = self.minimum.resolve_storage(1, 1);
		let (max_start_storage, max_floor_storage) = self
			.maximum
			.resolve_storage(Self::MAXIMUM.storage_bytes, Self::MAXIMUM.storage_bytes);
		for (name, value, min, max) in [
			(
				"start_storage_bytes",
				effective.start_storage_bytes,
				min_start_storage,
				max_start_storage,
			),
			(
				"floor_storage_bytes",
				effective.floor_storage_bytes,
				min_floor_storage,
				max_floor_storage,
			),
		] {
			if !(min..=max).contains(&value) {
				return Err(crate::Error::Invalid(format!(
					"Task Pod {name} for {scope} is {value}; expected {min} through {max}"
				)));
			}
		}
		let min_adaptive = self.minimum.adaptive_storage.unwrap_or(false);
		let max_adaptive = self.maximum.adaptive_storage.unwrap_or(true);
		if effective.adaptive_storage && !max_adaptive {
			return Err(crate::Error::Invalid(format!(
				"Task Pod adaptive_storage for {scope} cannot be enabled when Deployment disables it"
			)));
		}
		if !effective.adaptive_storage && min_adaptive {
			return Err(crate::Error::Invalid(format!(
				"Task Pod adaptive_storage for {scope} cannot be disabled when Deployment requires it"
			)));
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
	fn adaptive_storage_resolves_built_in_then_deployment_then_tenant() {
		let policy = PodCapacityPolicy::default();
		let built_in = policy.describe(&PodCapacityOverride::default());
		assert_eq!(built_in.capacity.storage_bytes, 20 << 30);
		assert_eq!(built_in.start_storage_bytes, 2 << 30);
		assert_eq!(built_in.floor_storage_bytes, 1 << 30);
		assert!(built_in.adaptive_storage);
		assert_eq!(built_in.start_storage_source, PodCapacitySource::BuiltIn);
		assert_eq!(built_in.floor_storage_source, PodCapacitySource::BuiltIn);
		assert_eq!(built_in.adaptive_storage_source, PodCapacitySource::BuiltIn);

		let legacy: PodCapacityOverride =
			serde_json::from_value(serde_json::json!({"storage_bytes": 8_u64 << 30})).unwrap();
		assert_eq!(legacy.start_storage_bytes, None);
		assert_eq!(legacy.floor_storage_bytes, None);
		assert_eq!(legacy.adaptive_storage, None);

		let mut deployment = PodCapacityPolicy::default();
		deployment.defaults.start_storage_bytes = Some(4 << 30);
		deployment.defaults.floor_storage_bytes = Some(2 << 30);
		deployment.defaults.adaptive_storage = Some(false);
		deployment.validate().unwrap();
		let from_deployment = deployment.describe(&PodCapacityOverride::default());
		assert_eq!(from_deployment.start_storage_bytes, 4 << 30);
		assert_eq!(from_deployment.floor_storage_bytes, 2 << 30);
		assert!(!from_deployment.adaptive_storage);
		assert_eq!(
			from_deployment.start_storage_source,
			PodCapacitySource::Deployment
		);
		assert_eq!(
			from_deployment.floor_storage_source,
			PodCapacitySource::Deployment
		);
		assert_eq!(
			from_deployment.adaptive_storage_source,
			PodCapacitySource::Deployment
		);

		let tenant = PodCapacityOverride {
			start_storage_bytes: Some(3 << 30),
			adaptive_storage: Some(true),
			..Default::default()
		};
		deployment.check_override("tenant", &tenant).unwrap();
		let from_tenant = deployment.describe(&tenant);
		assert_eq!(from_tenant.start_storage_bytes, 3 << 30);
		assert_eq!(from_tenant.floor_storage_bytes, 2 << 30);
		assert!(from_tenant.adaptive_storage);
		assert_eq!(from_tenant.start_storage_source, PodCapacitySource::Tenant);
		assert_eq!(
			from_tenant.floor_storage_source,
			PodCapacitySource::Deployment
		);
		assert_eq!(
			from_tenant.adaptive_storage_source,
			PodCapacitySource::Tenant
		);
	}

	#[test]
	fn adaptive_storage_enforces_small_ceilings_hierarchy_and_deployment_bounds() {
		let mut policy = PodCapacityPolicy::default();
		let small_ceiling = PodCapacityOverride {
			storage_bytes: Some(512 << 20),
			..Default::default()
		};
		policy.check_override("tenant", &small_ceiling).unwrap();
		let effective_small = policy.describe(&small_ceiling);
		assert_eq!(effective_small.capacity.storage_bytes, 512 << 20);
		assert_eq!(effective_small.start_storage_bytes, 512 << 20);
		assert_eq!(effective_small.floor_storage_bytes, 512 << 20);
		assert_eq!(
			effective_small.start_storage_source,
			PodCapacitySource::BuiltIn
		);
		assert_eq!(
			effective_small.floor_storage_source,
			PodCapacitySource::BuiltIn
		);

		let inverted = PodCapacityOverride {
			start_storage_bytes: Some(1 << 30),
			floor_storage_bytes: Some(2 << 30),
			..Default::default()
		};
		assert!(
			policy
				.check_override("tenant", &inverted)
				.unwrap_err()
				.to_string()
				.contains("storage reservation for tenant")
		);

		let above_ceiling = PodCapacityOverride {
			storage_bytes: Some(4 << 30),
			start_storage_bytes: Some(5 << 30),
			..Default::default()
		};
		assert!(policy.check_override("tenant", &above_ceiling).is_err());

		let zero_floor = PodCapacityOverride {
			floor_storage_bytes: Some(0),
			..Default::default()
		};
		assert!(policy.check_override("tenant", &zero_floor).is_err());

		// Deployment disabling adaptive storage disallows Tenant enable.
		policy.maximum.adaptive_storage = Some(false);
		policy.validate().unwrap();
		let defaults = policy.describe(&PodCapacityOverride::default());
		assert!(!defaults.adaptive_storage);
		assert_eq!(
			defaults.adaptive_storage_source,
			PodCapacitySource::Deployment
		);
		let enable_tenant = PodCapacityOverride {
			adaptive_storage: Some(true),
			..Default::default()
		};
		assert!(
			policy
				.check_override("tenant", &enable_tenant)
				.unwrap_err()
				.to_string()
				.contains("adaptive_storage")
		);
		let disable_tenant = PodCapacityOverride {
			adaptive_storage: Some(false),
			..Default::default()
		};
		policy.check_override("tenant", &disable_tenant).unwrap();

		// Deployment bounds reject contradictory defaults or bounds.
		let mut contradicting_default = PodCapacityPolicy::default();
		contradicting_default.defaults.adaptive_storage = Some(true);
		contradicting_default.maximum.adaptive_storage = Some(false);
		assert!(contradicting_default.validate().is_err());

		let mut contradicting_bounds = PodCapacityPolicy::default();
		contradicting_bounds.minimum.adaptive_storage = Some(true);
		contradicting_bounds.maximum.adaptive_storage = Some(false);
		assert!(contradicting_bounds.validate().is_err());

		let mut required_adaptive = PodCapacityPolicy::default();
		required_adaptive.minimum.adaptive_storage = Some(true);
		required_adaptive.validate().unwrap();
		assert!(
			required_adaptive
				.check_override("tenant", &disable_tenant)
				.unwrap_err()
				.to_string()
				.contains("cannot be disabled")
		);

		let mut min_floor = PodCapacityPolicy::default();
		min_floor.minimum.start_storage_bytes = Some(1 << 30);
		min_floor.validate().unwrap();
		assert!(
			min_floor
				.check_override("tenant", &small_ceiling)
				.unwrap_err()
				.to_string()
				.contains("start_storage_bytes")
		);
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
