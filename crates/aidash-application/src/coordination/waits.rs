//! What a Run waits for without a Slot, and what lets it go on.
//!
//! An answer, a consent and a receipt come from outside and resolve the wait they belong to. A
//! provider that recovers and a Model that somebody connects report to nobody, so every look at
//! the Workspace asks whether they are there ([`WorkspaceState::wait_is_over`]).
mod peer;
use super::*;
use aidash_domain::{RunPhase, WaitReason, task::Leave};
use chrono::Duration;

/// How long a Run stays away from a provider that refused it for now.
const SHORTEST_RETRY: Duration = Duration::seconds(1);
const LONGEST_RETRY: Duration = Duration::seconds(60);
/// How long at most it trusts an account's word on when its allowance is back. Somebody may buy more.
const LONGEST_ALLOWANCE_WAIT: Duration = Duration::hours(1);

fn unbound(run: RunId) -> String {
	format!("model_unbound:{run}")
}

impl WorkspaceState {
	pub fn wait_operation(
		&mut self,
		auth: RunAuthority,
		key: String,
		now: DateTime<Utc>,
	) -> Result<()> {
		if key.trim().is_empty() {
			return Err(Error::Invalid("Missing wait key".into()));
		}
		self.leave(auth, Leave::Wait(WaitReason::ExternalOperation), now)?;
		self.task_mut(auth.task_id)?
			.wait_keys
			.insert(auth.run_id, key);
		Ok(())
	}

	/// The provider refused the call for now. The Run asks again after `delay`, which is a second
	/// at least and a minute at most.
	pub fn wait_model_retry(
		&mut self,
		auth: RunAuthority,
		delay: Duration,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.wait_model(auth, delay.clamp(SHORTEST_RETRY, LONGEST_RETRY), now)
	}

	/// The account of an External Agent has nothing left until `resets_at`. The Run looks again
	/// then, and once an hour until then.
	pub fn wait_allowance(
		&mut self,
		auth: RunAuthority,
		resets_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Result<()> {
		let delay = (resets_at - now).clamp(SHORTEST_RETRY, LONGEST_ALLOWANCE_WAIT);
		self.wait_model(auth, delay, now)
	}

	fn wait_model(
		&mut self,
		auth: RunAuthority,
		delay: Duration,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.wait_operation(auth, format!("model:{}", auth.run_id), now)?;
		self.task_mut(auth.task_id)?
			.retry_waits
			.insert(auth.run_id, now + delay);
		Ok(())
	}

	/// Pure read-only check matching [`Self::wait_model_unbound`]: whether the Run's model cannot
	/// be called right now and would enter an unbound wait or fail because the Agent is gone.
	/// Used by two-phase ACP turn opening so the Execution Pod is suspended and checkpointed
	/// before releasing the lease (ADR 0295 H5).
	pub fn is_model_unbound(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<bool> {
		let run = self.admit(auth, now)?;
		if self.agent_is_gone(run) {
			return Ok(true);
		}
		match self.payer(run) {
			Ok(_) => Ok(false),
			Err(Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)) => Ok(false),
			Err(_) => Ok(true),
		}
	}

	/// The Run's model could not be called. If that is because of how the Tenant is set up, let go
	/// of the Run: asking again helps nobody until an Administrator has changed something, and a
	/// Run whose Agent is gone has nothing left to work by. Returns whether it did.
	pub fn wait_model_unbound(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<bool> {
		let run = self.admit(auth, now)?;
		if self.agent_is_gone(run) {
			self.leave(auth, Leave::Failed, now)?;
		} else {
			match self.payer(run) {
				Ok(_) => return Ok(false),
				Err(Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)) => {
					return Ok(false);
				}
				Err(_) => self.wait_operation(auth, unbound(auth.run_id), now)?,
			}
		}
		Ok(true)
	}

	pub fn answer_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		input: Value,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let state = self.task_mut(task)?;
		by.require_requester_or_administrator(state.task.requester_identity_id)?;
		if state.run(run)?.phase != RunPhase::WaitingForHuman {
			return Err(Error::Conflict("No human wait".into()));
		}
		state.resolve_wait(run, input, now)
	}

	/// Since when `run` could go on, if nothing holds it any more that reports to nobody.
	pub(super) fn wait_is_over(
		&self,
		state: &TaskState,
		run: &TaskRun,
		now: DateTime<Utc>,
	) -> Option<DateTime<Utc>> {
		if run.phase != RunPhase::WaitingForOperation {
			return None;
		}
		if run.wait_reason == Some(WaitReason::Peer) {
			return state.peer_ready_at(run, now);
		}
		if let Some(&due) = state.retry_waits.get(&run.id) {
			return (due <= now).then_some(due);
		}
		if let Some(at) = self.image_wait_is_over(state, run, now) {
			return Some(at);
		}
		let is_over =
			state.is_unbound(run.id) && (self.agent_is_gone(run) || self.payer(run).is_ok());
		is_over.then_some(run.last_progress_at)
	}

	/// Wake Runs parked on `model_unbound:{run}` whose Model or OAuth profile just became usable
	/// in the Tenant Registry so `Store::settle_tenant` transitions them to `Ready` and publishes
	/// `WorkReady` / `DemandChanged` immediately (ADR 0295 H-R4-01, M-R5-04).
	pub(crate) fn wake_newly_bound(&mut self, now: DateTime<Utc>) -> Result<()> {
		let mut newly_bound = Vec::new();
		for (&task_id, state) in &self.tasks {
			if !state.task.status.is_open() {
				continue;
			}
			for (&run_id, run) in &state.runs {
				if run.phase == RunPhase::WaitingForOperation
					&& state.is_unbound(run_id)
					&& !self.agent_is_gone(run)
					&& self.payer(run).is_ok()
				{
					newly_bound.push((task_id, run_id));
				}
			}
		}
		for (task_id, run_id) in newly_bound {
			self.task_mut(task_id)?.wake(run_id, now)?;
		}
		Ok(())
	}
}

impl TaskState {
	/// Whether `run` waits until somebody connects its Model.
	pub(super) fn is_unbound(&self, run: RunId) -> bool {
		self.wait_keys.get(&run) == Some(&unbound(run))
	}

	/// What `id` waited for is there, and `input` is what came of it.
	pub fn resolve_wait(&mut self, id: RunId, input: Value, now: DateTime<Utc>) -> Result<()> {
		self.wake(id, now)?;
		self.wait_inputs.insert(id, input);
		Ok(())
	}

	/// End a wait that [`wait_is_over`](WorkspaceState::wait_is_over) found to be over. That its
	/// model answers again shows the Agent by itself.
	pub(super) fn wake(&mut self, id: RunId, now: DateTime<Utc>) -> Result<()> {
		let run = self.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
		run.resume(now).map_err(aidash_domain::Error::from)?;
		self.forget_wait(id);
		self.released_waits.insert(id);
		Ok(())
	}

	pub(super) fn forget_wait(&mut self, id: RunId) {
		self.wait_keys.remove(&id);
		self.retry_waits.remove(&id);
		self.operation_waits.remove(&id);
	}
}
