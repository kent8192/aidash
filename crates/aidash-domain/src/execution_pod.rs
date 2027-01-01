//! Server-owned Execution Pod lifecycle for a Run (ADR 0295).
//!
//! Each Run owns at most one live Execution Pod incarnation (`pod_generation`),
//! which may be reused across multiple execution generations (`execution_generation`)
//! while staying fenced to the current generation.

use crate::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
use crate::task::{RunAuthority, RunPhase, RunRefusal, TaskRun};
use crate::text::text_enum;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::num::{NonZeroU32, NonZeroU64};

/// Default idle grace period before releasing an Execution Pod (5 minutes, ADR 0295).
pub const DEFAULT_IDLE_GRACE: Duration = Duration::seconds(300);
/// Maximum Deployment-configurable idle grace period (24 hours).
pub const MAX_IDLE_GRACE_SECONDS: u64 = 86_400;

text_enum! {
	/// Sandbox isolation runtime behind the Runner runtime interface.
	#[derive(Default)]
	pub enum RuntimeKind {
		#[default]
		Gvisor => "gvisor",
		MicroVm => "micro_vm",
	}

	/// Lifecycle state of a Run's Execution Pod row (`execution_pods`).
	pub enum RunPodState {
		Starting => "starting",
		Running => "running",
		Idle => "idle",
		Releasing => "releasing",
		Gone => "gone",
	}

	/// Why an Execution Pod was created, reused, or disposed of.
	pub enum PodReason {
		Created => "created",
		Reused => "reused",
		LeaseEnded => "lease_ended",
		IdleExpired => "idle_expired",
		ResourcePressure => "resource_pressure",
		Paused => "paused",
		RunEnded => "run_ended",
		SaveFailed => "save_failed",
		TerminationUnconfirmed => "termination_unconfirmed",
		PodLost => "pod_lost",
		OutOfMemory => "out_of_memory",
		Evicted => "evicted",
		ImageRevoked => "image_revoked",
		HelperIncompatible => "helper_incompatible",
	}
}

impl PodReason {
	/// Whether `self` is a confirmed specific Pod-loss cause that must not be
	/// downgraded back to generic [`Self::PodLost`] by a concurrent caller (M3-3, M4-1).
	pub const fn is_specific_loss(self) -> bool {
		matches!(
			self,
			Self::OutOfMemory | Self::Evicted | Self::TerminationUnconfirmed
		)
	}

	/// Prefer an already-confirmed specific Pod-loss cause over a stale generic
	/// [`Self::PodLost`] or [`Self::TerminationUnconfirmed`] supplied concurrently (M4-1, R4-L1).
	pub const fn resolve_loss(current: Self, incoming: Self) -> Self {
		if (matches!(current, Self::OutOfMemory | Self::Evicted)
			&& matches!(incoming, Self::PodLost | Self::TerminationUnconfirmed))
			|| (matches!(incoming, Self::PodLost) && current.is_specific_loss())
		{
			current
		} else {
			incoming
		}
	}
}

/// A Kubernetes extended resource request for an Execution Pod (e.g. `nvidia.com/gpu`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcceleratorRequest {
	pub resource: String,
	pub count: NonZeroU32,
}

impl AcceleratorRequest {
	pub fn parse(resource: impl Into<String>, count: NonZeroU32) -> Result<Self> {
		let request = Self {
			resource: resource.into(),
			count,
		};
		request.validate()?;
		Ok(request)
	}

	pub fn validate(&self) -> Result<()> {
		let Some((prefix, name)) = self.resource.split_once('/') else {
			return Err(Error::Invalid(format!(
				"accelerator resource {:?} must be a domain-qualified Kubernetes extended resource name (e.g. nvidia.com/gpu)",
				self.resource
			)));
		};
		let valid_segment = |segment: &str, max_len: usize| {
			!segment.is_empty()
				&& segment.len() <= max_len
				&& segment
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
				&& segment
					.bytes()
					.next()
					.is_some_and(|b| b.is_ascii_alphanumeric())
				&& segment
					.bytes()
					.last()
					.is_some_and(|b| b.is_ascii_alphanumeric())
		};
		let valid_prefix = !prefix.is_empty()
			&& prefix.len() <= 253
			&& prefix.split('.').all(|label| {
				!label.is_empty()
					&& label.len() <= 63
					&& !label.starts_with('-')
					&& !label.ends_with('-')
					&& label
						.bytes()
						.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
			});
		if !valid_prefix || !valid_segment(name, 63) {
			return Err(Error::Invalid(format!(
				"invalid Kubernetes extended resource name {:?}",
				self.resource
			)));
		}
		Ok(())
	}
}

/// Runtime and accelerator requirements for an Execution Pod, separate from Copy `PodCapacity`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PodNeeds {
	pub runtime: RuntimeKind,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub accelerators: Vec<AcceleratorRequest>,
}

impl PodNeeds {
	pub fn validate(&self) -> Result<()> {
		for accelerator in &self.accelerators {
			accelerator.validate()?;
		}
		Ok(())
	}
}

/// What [`RunPod::attach`] decided for the caller to do with the Runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attach {
	/// Start a new Pod incarnation (`pod_generation`). If `retire_through` is set,
	/// an earlier incarnation was still live or releasing and should be retired.
	Create { retire_through: Option<NonZeroU64> },
	/// Rebind the existing Pod incarnation to the new execution generation.
	Rebind,
	/// Already attached for this execution generation.
	Same,
}

/// How the Worker leaves a Run's Execution Pod when giving up its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodLeave {
	/// Keep the Pod warm for the Deployment idle grace period after a committed checkpoint.
	Idle,
	/// Release the Pod immediately for `reason`.
	Release(PodReason),
}

/// Authoritative server-side record of a Run's Execution Pod (`execution_pods`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPod {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub pod_generation: NonZeroU64,
	pub execution_generation: ExecutionGeneration,
	/// Last execution generation confirmed bound on the Runner via [`Self::attached`].
	/// Preserved across an unconfirmed [`Attach::Rebind`] so suspend can recover a
	/// mid-rebind crash without hitting `stale_generation` (H3-1).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bound_execution_generation: Option<ExecutionGeneration>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retire_through: Option<NonZeroU64>,
	pub state: RunPodState,
	pub pod_uid: Option<String>,
	pub node: Option<String>,
	pub image: String,
	pub runtime: RuntimeKind,
	pub idle_since: Option<DateTime<Utc>>,
	pub release_at: Option<DateTime<Utc>>,
	pub replacements: u32,
	pub reason: PodReason,
	/// Why the previous Pod incarnation was replaced when `pod_generation > 1`.
	/// Preserved across `attach()` (`Created`) and `attached()` (`Reused`) so recovery
	/// reports record the real loss/disposal reason (e.g. `out_of_memory`, `paused`,
	/// `idle_expired`, `pod_lost`) instead of `created`/`reused` (ADR 0295 R3-L2).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replaced_reason: Option<PodReason>,
	pub updated_at: DateTime<Utc>,
}

impl RunPod {
	/// Open the first incarnation for a Run that has no row yet.
	pub fn start(
		authority: RunAuthority,
		image: String,
		runtime: RuntimeKind,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			workspace_id: authority.workspace_id,
			task_id: authority.task_id,
			run_id: authority.run_id,
			pod_generation: NonZeroU64::MIN,
			execution_generation: authority.generation,
			bound_execution_generation: None,
			retire_through: None,
			state: RunPodState::Starting,
			pod_uid: None,
			node: None,
			image,
			runtime,
			idle_since: None,
			release_at: None,
			replacements: 0,
			reason: PodReason::Created,
			replaced_reason: None,
			updated_at: now,
		}
	}

	fn check_scope(&self, authority: &RunAuthority) -> Result<()> {
		if authority.workspace_id != self.workspace_id
			|| authority.task_id != self.task_id
			|| authority.run_id != self.run_id
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(())
	}

	fn begin_new_incarnation(
		&mut self,
		authority: &RunAuthority,
		image: &str,
		runtime: RuntimeKind,
		reason: PodReason,
		replaced_reason: PodReason,
		now: DateTime<Utc>,
	) -> Result<NonZeroU64> {
		let previous = self.pod_generation;
		let next = previous
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Execution Pod generation exhausted".into()))?;
		if self.state != RunPodState::Gone {
			self.retire_through = Some(previous);
		}
		self.pod_generation = next;
		self.execution_generation = authority.generation;
		self.bound_execution_generation = None;
		self.state = RunPodState::Starting;
		self.pod_uid = None;
		self.node = None;
		self.image = image.to_owned();
		self.runtime = runtime;
		self.idle_since = None;
		self.release_at = None;
		self.replacements = self.replacements.saturating_add(1);
		self.reason = reason;
		self.replaced_reason = Some(replaced_reason);
		self.updated_at = now;
		Ok(previous)
	}

	/// Attach `authority` to this Run's Pod: reuse if live/idle on matching image & runtime,
	/// or advance `pod_generation` and create a replacement if releasing/gone or changed.
	pub fn attach(
		&mut self,
		authority: &RunAuthority,
		image: &str,
		runtime: RuntimeKind,
		now: DateTime<Utc>,
	) -> Result<Attach> {
		self.check_scope(authority)?;
		if authority.generation < self.execution_generation {
			return Err(RunRefusal::Superseded.into());
		}
		let same_spec = self.image == image && self.runtime == runtime;
		match self.state {
			RunPodState::Releasing => {
				let prior = match self.reason {
					PodReason::Created | PodReason::Reused => PodReason::PodLost,
					other => other,
				};
				let previous = self.begin_new_incarnation(
					authority,
					image,
					runtime,
					PodReason::Created,
					prior,
					now,
				)?;
				Ok(Attach::Create {
					retire_through: Some(previous),
				})
			}
			RunPodState::Gone => {
				let prior = match self.reason {
					PodReason::Created | PodReason::Reused => PodReason::PodLost,
					other => other,
				};
				self.begin_new_incarnation(
					authority,
					image,
					runtime,
					PodReason::Created,
					prior,
					now,
				)?;
				Ok(Attach::Create {
					retire_through: None,
				})
			}
			RunPodState::Starting | RunPodState::Running => {
				if !same_spec {
					let previous = self.begin_new_incarnation(
						authority,
						image,
						runtime,
						PodReason::Created,
						PodReason::ImageRevoked,
						now,
					)?;
					return Ok(Attach::Create {
						retire_through: Some(previous),
					});
				}
				if authority.generation == self.execution_generation {
					self.updated_at = now;
					Ok(Attach::Same)
				} else {
					self.execution_generation = authority.generation;
					self.state = RunPodState::Starting;
					self.idle_since = None;
					self.release_at = None;
					self.reason = PodReason::Reused;
					self.updated_at = now;
					Ok(Attach::Rebind)
				}
			}
			RunPodState::Idle => {
				if authority.generation == self.execution_generation {
					return Err(RunRefusal::Superseded.into());
				}
				if !same_spec {
					let previous = self.begin_new_incarnation(
						authority,
						image,
						runtime,
						PodReason::Created,
						PodReason::ImageRevoked,
						now,
					)?;
					return Ok(Attach::Create {
						retire_through: Some(previous),
					});
				}
				self.execution_generation = authority.generation;
				self.state = RunPodState::Starting;
				self.idle_since = None;
				self.release_at = None;
				self.reason = PodReason::Reused;
				self.updated_at = now;
				Ok(Attach::Rebind)
			}
		}
	}

	/// Record the Runner's confirmation that this incarnation is running.
	pub fn attached(
		&mut self,
		authority: &RunAuthority,
		pod_generation: NonZeroU64,
		uid: Option<String>,
		node: Option<String>,
		reused: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.check_scope(authority)?;
		if self.execution_generation != authority.generation
			|| self.pod_generation != pod_generation
		{
			return Err(RunRefusal::Superseded.into());
		}
		if !matches!(self.state, RunPodState::Starting | RunPodState::Running) {
			return Err(Error::Conflict(
				"Execution Pod is no longer active for this generation".into(),
			));
		}
		self.state = RunPodState::Running;
		self.bound_execution_generation = Some(authority.generation);
		if let Some(uid) = uid.filter(|s| !s.is_empty()) {
			self.pod_uid = Some(uid);
		}
		if let Some(node) = node.filter(|s| !s.is_empty()) {
			self.node = Some(node);
		}
		self.idle_since = None;
		self.release_at = None;
		self.reason = if reused {
			PodReason::Reused
		} else {
			PodReason::Created
		};
		self.updated_at = now;
		Ok(())
	}

	/// Clear the pending retirement fence once the Runner confirms `pods/retire`
	/// through at least `self.retire_through` (H2-3).
	pub fn retired(
		&mut self,
		authority: &RunAuthority,
		pod_generation: NonZeroU64,
		through: NonZeroU64,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.check_scope(authority)?;
		if self.execution_generation != authority.generation
			|| self.pod_generation != pod_generation
		{
			return Err(RunRefusal::Superseded.into());
		}
		if self
			.retire_through
			.is_some_and(|pending| pending <= through)
		{
			self.retire_through = None;
			self.updated_at = now;
		}
		Ok(())
	}

	/// Move to the next incarnation after the Runner reports `pod_discarded` or `pod_lost`
	/// while attempting to attach `failed_generation`.
	pub fn replace(
		&mut self,
		authority: &RunAuthority,
		failed_generation: NonZeroU64,
		why: PodReason,
		now: DateTime<Utc>,
	) -> Result<NonZeroU64> {
		self.check_scope(authority)?;
		if self.execution_generation != authority.generation
			|| self.pod_generation != failed_generation
		{
			return Err(RunRefusal::Superseded.into());
		}
		let image = self.image.clone();
		let runtime = self.runtime;
		let effective = if self.state == RunPodState::Releasing {
			PodReason::resolve_loss(self.reason, why)
		} else {
			why
		};
		self.begin_new_incarnation(authority, &image, runtime, effective, effective, now)?;
		Ok(self.pod_generation)
	}

	/// Keep the Pod warm for `grace` after a committed checkpoint at lease end.
	/// When `grace <= 0`, schedules immediate release instead of entering `Idle`.
	/// Also permits a newer execution generation that never rebound an older
	/// generation's Pod to mark it `Idle` after confirming suspension (H2-2),
	/// preserving `self.execution_generation` as the Pod's actual Runner binding.
	pub fn idle(
		&mut self,
		authority: &RunAuthority,
		grace: Duration,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.check_scope(authority)?;
		if authority.generation < self.execution_generation {
			return Err(RunRefusal::Superseded.into());
		}
		if matches!(self.state, RunPodState::Releasing | RunPodState::Gone) {
			return Err(Error::Conflict(
				"Execution Pod is already releasing or gone".into(),
			));
		}
		if self.state == RunPodState::Idle && self.execution_generation < authority.generation {
			return Ok(());
		}
		if grace <= Duration::zero() {
			self.state = RunPodState::Releasing;
			self.idle_since = None;
			self.release_at = Some(now);
			self.reason = PodReason::IdleExpired;
		} else {
			self.state = RunPodState::Idle;
			self.idle_since = Some(now);
			self.release_at = Some(now + grace);
			self.reason = PodReason::LeaseEnded;
		}
		self.updated_at = now;
		Ok(())
	}

	/// Schedule immediate release of the current incarnation.
	pub fn release(&mut self, why: PodReason, now: DateTime<Utc>) {
		if self.state == RunPodState::Gone {
			return;
		}
		let was_releasing = self.state == RunPodState::Releasing;
		self.state = RunPodState::Releasing;
		self.idle_since = None;
		self.release_at = Some(self.release_at.map_or(now, |at| at.min(now)));
		self.reason = if was_releasing {
			PodReason::resolve_loss(self.reason, why)
		} else {
			why
		};
		self.updated_at = now;
	}

	/// Record confirmed disposal or loss of the current incarnation.
	/// Refuses while an older incarnation still has a pending `retire_through`
	/// fence so prior Pods can never leak behind a `Gone` row (H3-2), and
	/// preserves a more specific confirmed loss reason over a stale `PodLost`
	/// when finishing an already-`Releasing` incarnation (M4-1, M5-1).
	pub fn gone(&mut self, why: PodReason, now: DateTime<Utc>) -> Result<()> {
		if self.retire_through.is_some() {
			return Err(Error::Conflict(
				"prior Execution Pod generations are not retired".into(),
			));
		}
		let was_releasing = self.state == RunPodState::Releasing;
		self.state = RunPodState::Gone;
		self.bound_execution_generation = None;
		self.pod_uid = None;
		self.node = None;
		self.idle_since = None;
		self.release_at = None;
		self.reason = if was_releasing {
			PodReason::resolve_loss(self.reason, why)
		} else {
			why
		};
		self.updated_at = now;
		Ok(())
	}

	/// Whether the always-on server release loop should stop this Pod now, and why.
	pub fn is_due(&self, run: &TaskRun, grace: Duration, now: DateTime<Utc>) -> Option<PodReason> {
		if self.state == RunPodState::Gone {
			return None;
		}
		let grace = grace.max(Duration::zero());
		if run.phase.has_ended() {
			return Some(if self.state == RunPodState::Releasing {
				self.reason
			} else {
				PodReason::RunEnded
			});
		}
		match self.state {
			RunPodState::Gone => None,
			RunPodState::Releasing => self
				.release_at
				.is_none_or(|at| now >= at)
				.then_some(self.reason),
			RunPodState::Idle => {
				if run.paused_at.is_some() {
					Some(PodReason::Paused)
				} else {
					self.release_at
						.is_some_and(|at| now >= at)
						.then_some(PodReason::IdleExpired)
				}
			}
			RunPodState::Starting | RunPodState::Running => {
				if run.phase == RunPhase::Running {
					if run.paused_at.is_some() && run.lease_has_expired(now) {
						return Some(PodReason::Paused);
					}
					let expired_at = run.lease_expires_at.unwrap_or(self.updated_at);
					(now >= expired_at + grace).then_some(PodReason::IdleExpired)
				} else if run.paused_at.is_some() {
					Some(PodReason::Paused)
				} else {
					(now >= self.updated_at + grace).then_some(PodReason::IdleExpired)
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;
