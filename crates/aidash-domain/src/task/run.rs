//! One participant's execution, from its first step to its last.
//!
//! A Run keeps its identity when it is paused, moved to another Worker or recovered after a crash.
//! Replacing an Agent starts a new Run. The Worker that executes it holds a lease, and each lease
//! raises the execution generation: whatever still carries an older one can neither commit nor
//! reach the network (ADR 0287).
use super::Task;
use crate::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
use crate::text::{refusals, text_enum};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How long a Run may execute without new progress before it is warned.
pub const STALL_WARNING_AFTER: Duration = Duration::minutes(15);
/// How long after the warning its capacity is reclaimed.
pub const RECLAIM_AFTER_WARNING: Duration = Duration::minutes(10);

text_enum! {
	/// What a Run is for. It grants no access of its own.
	pub enum RunKind {
		/// An equal peer that works on the Goal.
		Participant => "participant",
		/// Examines one submission and cannot repair it.
		GoalJudge => "goal_judge",
		/// Turns a finished Task into Memory notes.
		Dreaming => "dreaming",
	}

	pub enum RunPhase {
		/// Waits for a Slot.
		Ready => "ready",
		Running => "running",
		/// Holds no Slot until a person answers.
		WaitingForHuman => "waiting_for_human",
		/// Holds no Slot until Aidash sees that it can go on. [`WaitReason`] says what is missing.
		WaitingForOperation => "waiting_for_operation",
		/// Left the Task by itself or was reclaimed. What it published stays.
		Retired => "retired",
		/// Did what it was started for, or was wound down with a met Goal.
		Completed => "completed",
		Stopped => "stopped",
		Failed => "failed",
	}

	/// What a waiting Run needs before it can go on.
	pub enum WaitReason {
		/// An answer to the question it asked.
		HumanQuestion => "human_question",
		/// The outcome of an external operation, or an event it subscribed to.
		ExternalOperation => "external_operation",
		/// Somebody's consent to an external operation.
		Consent => "consent",
		Peer => "peer",
	}
}

impl WaitReason {
	/// Only an answer goes to the Run itself. The rest is decided or arrives elsewhere.
	fn phase(self) -> RunPhase {
		match self {
			Self::HumanQuestion => RunPhase::WaitingForHuman,
			Self::ExternalOperation | Self::Consent | Self::Peer => RunPhase::WaitingForOperation,
		}
	}
}

impl RunPhase {
	pub fn has_ended(self) -> bool {
		matches!(
			self,
			Self::Retired | Self::Completed | Self::Stopped | Self::Failed
		)
	}

	/// Whether it has a Slot or wants one.
	pub fn is_executing(self) -> bool {
		matches!(self, Self::Ready | Self::Running)
	}
}

refusals! {
	/// Why a Run did not take a step or a change.
	pub enum RunRefusal {
		Ended => ("run_ended", FailsAgain, "The Run has ended."),
		/// A newer holder exists, or the lease ran out: whoever asks no longer executes this Run.
		Superseded => (
			"run_superseded", FailsAgain,
			"Another execution of this Run has taken over, or its lease has run out."
		),
		Held => ("run_held", MaySucceed, "A Worker executes this Run already."),
		Paused => ("run_paused", MaySucceed, "The Run is paused."),
		NotReady => ("run_not_ready", MaySucceed, "The Run waits and has no step to take."),
		NotWaiting => ("run_not_waiting", FailsAgain, "The Run does not wait."),
		NotAParticipant => (
			"not_a_participant", FailsAgain,
			"This Run does not take part in the work of the Task."
		),
	}
}

/// An Agent definition as one Run uses it. The version never moves under a Run.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct AgentRef {
	pub agent_id: String,
	pub agent_version: String,
}

/// The right of one Worker to act for one Run, as it travels in a credential or a token.
///
/// It proves nothing by itself: [`TaskRun::admits`] compares it with the current row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct RunAuthority {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub generation: ExecutionGeneration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskRun {
	pub id: RunId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub role_kind: RunKind,
	pub agent_id: String,
	pub agent_version: String,
	/// Whether an Agent made this definition for this Task alone.
	pub is_task_local_specialist: bool,
	pub phase: RunPhase,
	/// Set exactly while the Run waits.
	pub wait_reason: Option<WaitReason>,
	/// Raised by each lease. Fences every write and every use of the network.
	pub execution_generation: ExecutionGeneration,
	pub lease_holder_worker_id: Option<String>,
	pub lease_expires_at: Option<DateTime<Utc>>,
	pub last_progress_at: DateTime<Utc>,
	pub stall_warned_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub stall_paused_at: Option<DateTime<Utc>>,
	/// Set when a person explicitly pauses the Run; cleared on resume or terminal phase.
	#[serde(default)]
	pub paused_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub peer_wait: Option<crate::peer_wait::PeerWaitRegistration>,
	#[serde(default)]
	pub peer_wait_history: crate::peer_wait::PeerWaitHistory,
	/// The last verified copy of its Scratch Space.
	pub scratch_checkpoint_id: Option<Uuid>,
	/// Whether it took steps after that copy, whose files are gone.
	pub scratch_gap_detected: bool,
	/// Pinned OCI image digest (`sha256:<64 hex>`) for revocation, retention, and audit (ADR 0295).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_digest: Option<String>,
}

/// What the host does about a Run that makes no progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stall {
	None,
	Warn,
	Reclaim,
	/// A person explicitly paused this Run; the holder should checkpoint, yield, and release its Pod.
	Pause,
	/// A person explicitly stopped this Run or Task; the holder has bounded settling authority
	/// to quiesce the Pod, capture a final release checkpoint, and discard the Pod immediately.
	Stop,
}

impl TaskRun {
	/// A new Run, ready for its first step. It starts with an empty Scratch Space, whoever worked
	/// on the Task before.
	pub fn ready(
		id: RunId,
		task: &Task,
		role_kind: RunKind,
		agent: AgentRef,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			id,
			workspace_id: task.workspace_id,
			task_id: task.id,
			role_kind,
			agent_id: agent.agent_id,
			agent_version: agent.agent_version,
			is_task_local_specialist: false,
			phase: RunPhase::Ready,
			wait_reason: None,
			execution_generation: ExecutionGeneration::FIRST,
			lease_holder_worker_id: None,
			lease_expires_at: None,
			last_progress_at: now,
			stall_warned_at: None,
			stall_paused_at: None,
			paused_at: None,
			peer_wait: None,
			peer_wait_history: Default::default(),
			scratch_checkpoint_id: None,
			scratch_gap_detected: false,
			image_digest: None,
		}
	}

	pub fn agent(&self) -> AgentRef {
		AgentRef {
			agent_id: self.agent_id.clone(),
			agent_version: self.agent_version.clone(),
		}
	}

	/// The authority of whoever executes the Run now.
	pub fn authority(&self) -> RunAuthority {
		RunAuthority {
			workspace_id: self.workspace_id,
			task_id: self.task_id,
			run_id: self.id,
			generation: self.execution_generation,
		}
	}

	pub fn lease_has_expired(&self, now: DateTime<Utc>) -> bool {
		self.phase == RunPhase::Running && self.lease_expires_at.is_none_or(|end| now >= end)
	}

	/// Take the Run for a step, or take it over once its last Worker's lease has run out.
	pub fn acquire(
		&mut self,
		worker: &str,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<RunAuthority> {
		if worker.is_empty() || lease <= Duration::zero() {
			return Err(Error::Invalid(
				"a lease names its Worker and lasts some time".into(),
			));
		}
		match self.phase {
			RunPhase::Retired | RunPhase::Completed | RunPhase::Stopped | RunPhase::Failed => {
				return Err(RunRefusal::Ended.into());
			}
			_ if self.paused_at.is_some() => return Err(RunRefusal::Paused.into()),
			RunPhase::Ready => {}
			RunPhase::Running if self.lease_has_expired(now) => {}
			RunPhase::Running => return Err(RunRefusal::Held.into()),
			RunPhase::WaitingForHuman | RunPhase::WaitingForOperation => {
				return Err(RunRefusal::NotReady.into());
			}
		}
		self.execution_generation = self.execution_generation.next()?;
		self.phase = RunPhase::Running;
		self.wait_reason = None;
		self.lease_holder_worker_id = Some(worker.to_owned());
		self.lease_expires_at = Some(now + lease);
		Ok(self.authority())
	}

	/// Whether `authority` still executes this Run. Check it in the transaction that commits a
	/// result, and before anything leaves for the network.
	pub fn admits(
		&self,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> std::result::Result<(), RunRefusal> {
		if self.phase.has_ended() {
			return Err(RunRefusal::Ended);
		}
		if *authority != self.authority()
			|| self.phase != RunPhase::Running
			|| self.lease_has_expired(now)
		{
			return Err(RunRefusal::Superseded);
		}
		Ok(())
	}

	/// Whether `authority` executes this Run and the Run takes part in the work of `task`. A Goal
	/// judge and a Dreaming Run do not: they publish, claim and submit nothing, ask for no help and
	/// act on nothing outside.
	pub fn admits_work_on(
		&self,
		workspace: WorkspaceId,
		task: TaskId,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> std::result::Result<(), RunRefusal> {
		self.admits(authority, now)?;
		if self.role_kind != RunKind::Participant
			|| self.task_id != task
			|| self.workspace_id != workspace
		{
			return Err(RunRefusal::NotAParticipant);
		}
		Ok(())
	}

	/// Keep executing. An expired lease cannot be extended, only taken again.
	pub fn renew_lease(
		&mut self,
		authority: &RunAuthority,
		lease: Duration,
		now: DateTime<Utc>,
	) -> std::result::Result<(), RunRefusal> {
		self.admits(authority, now)?;
		self.lease_expires_at = Some(now + lease);
		Ok(())
	}

	/// The holder saw new progress: a finished step or an advance of a long command. It answers a
	/// stall warning.
	pub fn progressed(
		&mut self,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> std::result::Result<(), RunRefusal> {
		self.admits(authority, now)?;
		self.last_progress_at = now;
		self.stall_warned_at = None;
		self.peer_wait_history.progressed();
		Ok(())
	}

	/// The holder gives the Slot back and lets go of the Run as `next` says. Work Claims it holds
	/// are released apart ([`crate::work_claims`]), and a pending external operation outlives it.
	pub fn leave(
		&mut self,
		authority: &RunAuthority,
		next: Leave,
		now: DateTime<Utc>,
	) -> std::result::Result<(), RunRefusal> {
		self.admits(authority, now)?;
		if next == Leave::Wait(WaitReason::Peer) {
			if self.peer_wait.is_none() || self.role_kind != RunKind::Participant {
				return Err(RunRefusal::NotWaiting);
			}
			self.stall_paused_at = Some(now);
		} else {
			self.last_progress_at = now;
			self.stall_warned_at = None;
		}
		match next {
			Leave::Yield => self.settle_in(RunPhase::Ready),
			Leave::Wait(reason) => {
				self.settle_in(reason.phase());
				self.wait_reason = Some(reason);
			}
			Leave::Retire => self.settle_in(RunPhase::Retired),
			Leave::Done => self.settle_in(RunPhase::Completed),
			Leave::Failed => self.settle_in(RunPhase::Failed),
		}
		Ok(())
	}

	/// Its wait is over: the same Run, with its own conversation and Scratch Space, wants a Slot.
	pub fn resume(&mut self, now: DateTime<Utc>) -> std::result::Result<(), RunRefusal> {
		match self.phase {
			RunPhase::WaitingForHuman | RunPhase::WaitingForOperation => {
				self.phase = RunPhase::Ready;
				self.wait_reason = None;
				if let Some(start) = self.stall_paused_at.take() {
					let elapsed = (now - start).max(Duration::zero());
					self.last_progress_at += elapsed;
					self.stall_warned_at = self.stall_warned_at.map(|at| at + elapsed);
					self.peer_wait = None;
				} else {
					self.last_progress_at = now;
				}
				Ok(())
			}
			RunPhase::Ready | RunPhase::Running => Err(RunRefusal::NotWaiting),
			RunPhase::Retired | RunPhase::Completed | RunPhase::Stopped | RunPhase::Failed => {
				Err(RunRefusal::Ended)
			}
		}
	}

	/// Explicitly pause this Run: no Worker may acquire it until unpaused.
	/// Returns `true` when newly paused, `false` when already paused.
	pub fn pause(&mut self, now: DateTime<Utc>) -> std::result::Result<bool, RunRefusal> {
		if self.phase.has_ended() {
			return Err(RunRefusal::Ended);
		}
		if self.paused_at.is_some() {
			return Ok(false);
		}
		self.paused_at = Some(now);
		Ok(true)
	}

	/// Clear an explicit pause so the Run may take a Slot again when ready.
	/// Returns `true` when newly unpaused, `false` when not paused.
	pub fn unpause(&mut self, now: DateTime<Utc>) -> std::result::Result<bool, RunRefusal> {
		if self.phase.has_ended() {
			return Err(RunRefusal::Ended);
		}
		if self.paused_at.is_none() {
			return Ok(false);
		}
		self.paused_at = None;
		if self.phase == RunPhase::Ready {
			self.last_progress_at = now;
			self.stall_warned_at = None;
		}
		Ok(true)
	}

	/// End it from outside, whoever executes it: access is gone, or an image was revoked.
	/// Its authority ends in the same write and no checkpoint is retained.
	pub fn stop(&mut self) {
		if !self.phase.has_ended() {
			self.settle_in(RunPhase::Stopped);
		}
	}

	/// Hold a Ready or Running Run without a lease so the system can wait for an external
	/// condition such as image revocation, malware quarantine, or dormant image re-evaluation.
	pub fn hold(&mut self, now: DateTime<Utc>) {
		if matches!(self.phase, RunPhase::Ready | RunPhase::Running) {
			self.settle_in(RunPhase::WaitingForOperation);
			self.wait_reason = Some(WaitReason::ExternalOperation);
			self.last_progress_at = now;
		}
	}

	/// Explicitly stop this Run (person stopped the Run or Task) while preserving its
	/// committed `scratch_checkpoint_id` until the Task's outcome is delivered (ADR 0295 CK15).
	pub fn stop_preserving_checkpoint(&mut self) {
		if !self.phase.has_ended() {
			let kept = self.scratch_checkpoint_id;
			self.settle_in(RunPhase::Stopped);
			self.scratch_checkpoint_id = kept;
		}
	}

	/// The Goal is met: wind down.
	pub fn wind_down(&mut self) {
		if !self.phase.has_ended() {
			self.settle_in(RunPhase::Completed);
		}
	}

	pub fn stall(&self, now: DateTime<Utc>) -> Stall {
		if self.phase != RunPhase::Running {
			return Stall::None;
		}
		match self.stall_warned_at {
			Some(warned) if now >= warned + RECLAIM_AFTER_WARNING => Stall::Reclaim,
			Some(_) => Stall::None,
			None if now >= self.last_progress_at + STALL_WARNING_AFTER => Stall::Warn,
			None => Stall::None,
		}
	}

	/// Act on [`stall`](Self::stall): warn once, then reclaim the Slot. A reclaimed Run has left
	/// the Task, so the Task goes on without it.
	pub fn act_on_stall(&mut self, now: DateTime<Utc>) -> Stall {
		let stall = self.stall(now);
		match stall {
			Stall::None | Stall::Pause | Stall::Stop => {}
			Stall::Warn => self.stall_warned_at = Some(now),
			Stall::Reclaim => self.settle_in(RunPhase::Retired),
		}
		stall
	}

	fn settle_in(&mut self, phase: RunPhase) {
		self.phase = phase;
		self.wait_reason = None;
		if phase.has_ended() {
			self.peer_wait = None;
			self.stall_paused_at = None;
			self.paused_at = None;
			// The host reclaims the private volume and every archive under this Run's key.
			self.scratch_checkpoint_id = None;
		}
		self.lease_holder_worker_id = None;
		self.lease_expires_at = None;
	}
}

/// How the holder of a Run lets go of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
	/// More steps to take; another Run may have the Slot first.
	Yield,
	/// Nothing to do until what the reason names is there.
	Wait(WaitReason),
	/// The Agent has nothing more to add, or its context is full and it has handed over.
	Retire,
	/// A Goal judge or a Dreaming Run finished what it was started for.
	Done,
	Failed,
}
