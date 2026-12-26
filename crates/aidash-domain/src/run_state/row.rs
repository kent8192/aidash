//! Raw storage rows and the narrow metadata used by inspection and delivery.
use super::*;
use crate::{context::Context, entities::RunControl};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunMetadata {
	pub id: Uuid,
	pub task_id: Uuid,
	pub thread_id: Uuid,
	pub node: crate::nodes::NodeName,
	pub home_node: String,
	pub agent_id: String,
	pub agent_version: String,
	pub phase: RunPhase,
	pub control: RunControl,
	/// Counts control decisions only; worker progress does not change it.
	#[serde(default)]
	pub control_revision: i64,
	/// The kind of actor that last changed `control`.
	#[serde(default)]
	pub control_source: crate::entities::ControlSource,
	pub step: i32,
	pub revision: i64,
	pub observed_input_seq: i64,
	pub ledger_worker_ready: bool,
	/// Why the Run waits, last tried again, and ended (#1848).
	#[serde(default)]
	pub causes: RunCauses,
	/// The worker that holds the Run. Its lease clock is kept apart, so
	/// renewing it does not write the Run (#1847).
	pub lease_owner: Option<Uuid>,
	pub updated_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawRun {
	#[serde(flatten)]
	pub metadata: RunMetadata,
	pub context: Value,
	pub pending: Value,
}
impl RawRun {
	pub fn decode(&self) -> Result<Run> {
		let (state, recovery) = decode(self.metadata.phase, self.pending.clone())?;
		let context = serde_json::from_value::<Context>(self.context.clone())
			.map_err(|_| Error::Invalid("invalid execution context".into()))?;
		let m = &self.metadata;
		Ok(Run {
			id: m.id,
			task_id: m.task_id,
			thread_id: m.thread_id,
			node: m.node.clone(),
			home_node: m.home_node.clone(),
			agent_id: m.agent_id.clone(),
			agent_version: m.agent_version.clone(),
			state_version: StateVersion::default(),
			state,
			recovery,
			control: m.control,
			control_revision: m.control_revision,
			control_source: m.control_source,
			context,
			step: m.step,
			revision: m.revision,
			observed_input_seq: m.observed_input_seq,
			ledger_worker_ready: m.ledger_worker_ready,
			causes: m.causes.clone(),
			lease_owner: m.lease_owner,
			updated_at: m.updated_at,
		})
	}
	/// The call an Authority Pause stopped, if a person may decline it.
	pub fn paused_call(&self) -> Option<super::PausedCall> {
		decode(self.metadata.phase, self.pending.clone())
			.ok()
			.and_then(|(_, recovery)| recovery.paused_call)
	}
	pub fn inspect(self) -> RunInspection {
		let declinable_call = self.paused_call().map(|paused| {
			let mut call = paused.declinable();
			if self.metadata.control != crate::RunControl::Paused
				|| self.metadata.control_source != crate::ControlSource::System
			{
				call.home_list_key = None;
			}
			call
		});
		let mut lease_wait = StateRequirements::from_pending(&self.pending)
			.ok()
			.and_then(|requires| self.metadata.lease_wait(&requires));
		match self.decode() {
			Ok(run) => {
				if run.recovery.placement.is_some() {
					lease_wait = None;
				}
				RunInspection {
					state_version: StateVersion::default(),
					metadata: self.metadata,
					state: Some(run.state),
					recovery: Some(run.recovery.hide_declines()),
					context: Some(run.context),
					state_error: None,
					lease_wait,
					declinable_call,
				}
			}
			Err(error) => {
				// A validated failure disposition is inspectable without making its
				// diagnostic Context executable or inventing a replacement Context.
				let delivery = decode(self.metadata.phase, self.pending)
					.ok()
					.filter(|(state, _)| state.failure_delivery());
				let (state, recovery) = match delivery {
					Some((state, recovery)) => (Some(state), Some(recovery)),
					None => (None, None),
				};
				RunInspection {
					state_version: StateVersion::default(),
					metadata: self.metadata,
					state,
					recovery: recovery.map(RecoveryState::hide_declines),
					context: None,
					state_error: Some(error.to_string()),
					lease_wait,
					declinable_call,
				}
			}
		}
	}
}

impl Run {
	pub fn metadata(&self) -> RunMetadata {
		RunMetadata {
			id: self.id,
			task_id: self.task_id,
			thread_id: self.thread_id,
			node: self.node.clone(),
			home_node: self.home_node.clone(),
			agent_id: self.agent_id.clone(),
			agent_version: self.agent_version.clone(),
			phase: self.phase(),
			control: self.control,
			control_revision: self.control_revision,
			control_source: self.control_source,
			step: self.step,
			revision: self.revision,
			observed_input_seq: self.observed_input_seq,
			ledger_worker_ready: self.ledger_worker_ready,
			causes: self.causes.clone(),
			lease_owner: self.lease_owner,
			updated_at: self.updated_at,
		}
	}
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunInspection {
	pub state_version: StateVersion,
	#[serde(flatten)]
	pub metadata: RunMetadata,
	pub state: Option<RunState>,
	pub recovery: Option<RecoveryState>,
	#[serde(serialize_with = "crate::context::serialize_inspection_context")]
	#[schemars(with = "Option<crate::context::InspectionContext<'static>>")]
	pub context: Option<Context>,
	pub state_error: Option<String>,
	/// Set while only a worker with the listed capabilities may claim the Run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lease_wait: Option<LeaseWait>,
	/// The call a paused Run stopped on (#763). Never serialized: the Run's `recovery` does not
	/// carry it either, and a caller is shown it only after the check of whether they may decline.
	#[serde(skip)]
	#[schemars(skip)]
	pub declinable_call: Option<super::DeclinableCall>,
}
impl std::ops::Deref for RunInspection {
	type Target = RunMetadata;
	fn deref(&self) -> &Self::Target {
		&self.metadata
	}
}
impl From<Run> for RunInspection {
	fn from(run: Run) -> Self {
		Self {
			state_version: StateVersion::default(),
			metadata: run.metadata(),
			state: Some(run.state),
			recovery: Some(run.recovery),
			context: Some(run.context),
			state_error: None,
			lease_wait: None,
			declinable_call: None,
		}
	}
}

impl RunMetadata {
	/// Whether the Run's Home is its own executing Node in `deployment`.
	pub fn is_local(&self, deployment: &str) -> bool {
		crate::nodes::is_home(&self.home_node, deployment, self.node.as_str())
	}

	/// The subject of the Run's agent on its executing Node in `deployment`.
	pub fn executor_subject(&self, deployment: &str) -> String {
		crate::entities::agent_subject(
			&format!("{deployment}/{}", self.node),
			&self.agent_id,
			&self.agent_version,
		)
	}
}

impl From<&Run> for RunMetadata {
	fn from(run: &Run) -> Self {
		run.metadata()
	}
}
impl From<&RunMetadata> for RunMetadata {
	fn from(run: &RunMetadata) -> Self {
		run.clone()
	}
}
impl From<&RunInspection> for RunMetadata {
	fn from(run: &RunInspection) -> Self {
		run.metadata.clone()
	}
}
impl std::ops::Deref for RawRun {
	type Target = RunMetadata;
	fn deref(&self) -> &Self::Target {
		&self.metadata
	}
}

impl RunMetadata {
	pub fn phase(&self) -> RunPhase {
		self.phase
	}
	/// A runnable Run that needs capabilities is waiting for a capable worker
	/// whenever no worker holds it; this is not a stuck or damaged Run. A
	/// cancelled Run is not waiting: any worker finishes its cancellation.
	/// An expired lease still holds the Run until a worker takes it over
	/// (#1847: the lease clock is not part of the Run).
	pub fn lease_wait(&self, requires: &StateRequirements) -> Option<LeaseWait> {
		let held = self.lease_owner.is_some();
		(!requires.is_empty()
			&& !held && !self.phase.is_terminal()
			&& self.control == RunControl::Active)
			.then(|| LeaseWait::CapableWorker {
				capabilities: requires.names().to_vec(),
			})
	}
}

/// The independent changes to persist under the Run lock. A pause may end
/// without changing the continuation, and a rewritten continuation may still wait.
#[derive(Debug, Default)]
pub struct ResumeUpdate {
	pub pending: Option<Value>,
	pub clear_current_wait: bool,
	pub semantic_retry: Option<crate::semantic::Failure>,
}

impl RawRun {
	/// Manual retry of a semantic or context pause clears its typed reason and
	/// retry schedule while retaining the execution state. A pause after a Node
	/// did not answer clears its retry schedule and count the same way.
	pub fn resumed_pending(&self) -> crate::Result<Option<Value>> {
		self.resumed_pending_with_recompaction(None)
	}

	/// The caller holds the individual Run row lock and has authorized Resume.
	pub fn resumed_pending_with_recompaction(
		&self,
		pause_id: Option<Uuid>,
	) -> crate::Result<Option<Value>> {
		Ok(self.resume_update(pause_id)?.pending)
	}

	/// Compute the entire control update before exposing the resumed Run.
	pub fn resume_update(&self, pause_id: Option<Uuid>) -> crate::Result<ResumeUpdate> {
		use crate::context::recovery::{Failure, SummaryScope};
		let (state, mut recovery) = decode(self.phase, self.pending.clone())?;
		if recovery.queue_hold_fenced {
			return Err(crate::Error::Conflict(
				"Run is fenced by a Work Queue Judgment Hold; recover the item via topology_apply and queue_resume or migrate_item"
					.into(),
			));
		}
		if !state.failure_delivery() {
			self.decode()?;
		}
		if let Some(id) = pause_id {
			let grant = recovery
				.summary_exhaustion
				.filter(|pause| {
					self.control == RunControl::Paused
						&& !self.phase.is_terminal()
						&& recovery.context_reason == Some(Failure::SummaryAllowanceExhausted)
						&& pause.pause_id == id
						&& pause.scope == SummaryScope::UntilAccepted
						&& pause.used >= u64::from(pause.limit)
				})
				.ok_or_else(|| {
					crate::Error::Conflict("no matching renewable Summary Allowance pause".into())
				})?;
			recovery.manual_summary = Some(grant);
		}
		if self.control != RunControl::Paused {
			return Ok(ResumeUpdate::default());
		}
		let semantic_retry = recovery.semantic_reason;
		let released = recovery.release_pause(&state, &self.causes);
		Ok(ResumeUpdate {
			pending: released
				.rewrite_pending
				.then(|| encode(&state, &recovery))
				.transpose()?,
			clear_current_wait: released.clear_current_wait,
			semantic_retry,
		})
	}
}

#[derive(Default)]
pub(super) struct ReleasedPause {
	pub rewrite_pending: bool,
	pub clear_current_wait: bool,
}

impl RecoveryState {
	/// Apply the recovery changes shared by the control writer and state machine.
	pub(super) fn release_pause(&mut self, state: &RunState, causes: &RunCauses) -> ReleasedPause {
		// Resuming lifts the refusal, so the call is paused on no longer. Declined calls stay
		// until the worker has answered them.
		let egress = std::mem::take(&mut self.egress_budget_paused);
		let repeated = self.repeated_refusal.take().is_some();
		let had_call = self.paused_call.take().is_some();
		let had_outage = self.outage.take().is_some();
		let had_suspension = self.account_suspension_epoch.take().is_some();
		let rewrite_pending = if self.semantic_reason.is_some() || self.context_reason.is_some() {
			self.retry = None;
			self.semantic_reason = None;
			self.context_reason = None;
			self.context_retry_intervention = None;
			self.summary_exhaustion = None;
			self.decision_cycle = self.decision_cycle.saturating_add(1);
			self.decider_retry = 0;
			self.node_retry = 0;
			true
		} else if self.node_retry > 0 {
			// A pause after a Node did not answer (#751): resuming checks again
			// with a fresh set of retries. It is not a Decider pause, so
			// the decision cycle stays where it was.
			self.retry = None;
			self.node_retry = 0;
			true
		} else {
			egress || repeated || had_call || had_outage || had_suspension
		};
		// A manual pause can overlay an independent wait, including a retry
		// in THINKING. Consult its resolver after applying any retry reset.
		let clear_current_wait = causes
			.current_wait
			.as_ref()
			.is_some_and(|wait| match wait.kind {
				WaitKind::IdentityStatus | WaitKind::AccountSuspended => true,
				WaitKind::Budget if egress => true,
				_ => matches!(
					RunActivity::derive(state, self, RunControlState::Active, None),
					RunActivity::Runnable
				),
			});
		ReleasedPause {
			rewrite_pending,
			clear_current_wait,
		}
	}
}
impl RawRun {
	/// The semantic pause an authorized manual retry of this Run clears, if
	/// any. Clearing one opens the Run's next Retry Cycle (ADR 0057); a context
	/// pause or an ordinary pause does not.
	pub fn manual_semantic_retry(&self) -> crate::Result<Option<crate::semantic::Failure>> {
		let (_, recovery) = decode(self.phase, self.pending.clone())?;
		Ok(recovery
			.semantic_reason
			.filter(|_| self.control == RunControl::Paused))
	}
}
#[cfg(test)]
mod resume_tests;
