//! Deployment probes must match the Node's immutable execution ceilings.
use serde_json::Value;
pub struct HealthProfile {
	pub image: String,
	pub runtime_class: String,
	pub cpu: u32,
	pub memory_bytes: u64,
	pub processes: u32,
	pub working_bytes: u64,
	pub temporary_bytes: u64,
}
pub fn rounded_working_bytes(working_bytes: u64, page_size: u64) -> Option<u64> {
	if page_size == 0 {
		return None;
	}
	let pages = working_bytes
		.checked_add(page_size - 1)?
		.checked_div(page_size)?;
	Some(pages.checked_mul(page_size)?.max(page_size))
}
impl HealthProfile {
	pub fn matches(&self, health: &Value, python: bool) -> bool {
		let limits = &health["probe"]["resources"];
		let working_bytes_valid = health["probe"]["physical_page_size"]
			.as_u64()
			.and_then(|page| rounded_working_bytes(self.working_bytes, page))
			.map_or(limits["working_bytes"] == self.working_bytes, |expected| {
				limits["working_bytes"].as_u64() == Some(expected)
			});
		!(health["protocol"] != "aidash-runner/1"
			|| health["verified"] != true
			|| health["image"] != self.image
			|| health["runtime_class"] != self.runtime_class
			|| (python && health["python_verified"] != true)
			|| limits["cpu"].as_f64() != Some(self.cpu as f64)
			|| limits["memory_bytes"] != self.memory_bytes
			|| limits["swap_bytes"] != 0
			|| limits["processes"] != self.processes
			|| !working_bytes_valid
			|| limits["temporary_bytes"] != self.temporary_bytes)
	}
}
#[cfg(test)]
mod tests;

/// Physical progress in the per-command journal. Only a confirmed stop
/// proves finality. A freeze claim alone does not release the Area writer.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerFact {
	AwaitingFiles,
	Absent,
	Accepted,
	Starting,
	Running,
	Finishing,
	Cancelling,
	Completed,
	Cancelled,
	Failed,
	Uncertain,
}
pub enum RunnerEffect {
	Files,
	Lost,
	NeverRan,
	LegacyOutput,
	Uncertain { writer_held: bool },
	Preview { stop_unconfirmed: bool },
}
impl RunnerFact {
	pub fn reconcile(
		self,
		current: super::OperationState,
		cancelling: bool,
		stopped: bool,
		executed: Option<bool>,
	) -> crate::Result<(super::OperationState, RunnerEffect)> {
		use super::OperationEvent as E;
		use RunnerEffect as F;
		let (event, effect) = match self {
			Self::AwaitingFiles => (E::Accepted, F::Files),
			Self::Absent => (E::JournalLost, F::Lost),
			Self::Uncertain => (
				E::JournalLost,
				F::Uncertain {
					writer_held: !stopped,
				},
			),
			Self::Completed | Self::Cancelled | Self::Failed => {
				if !stopped {
					return Err(crate::Error::Conflict("unconfirmed runner stop".into()));
				}
				if executed == Some(false) {
					(
						match self {
							Self::Completed => E::Completed,
							Self::Cancelled => E::Stopped,
							_ => E::Failed,
						},
						F::NeverRan,
					)
				} else {
					// The retired per-command path no longer publishes files.
					(E::Failed, F::LegacyOutput)
				}
			}
			Self::Accepted
			| Self::Starting
			| Self::Running
			| Self::Finishing
			| Self::Cancelling => {
				let event = match self {
					Self::Accepted | Self::Starting => E::Accepted,
					Self::Cancelling => E::Stopping,
					_ => E::Started,
				};
				(
					event,
					F::Preview {
						stop_unconfirmed: matches!(self, Self::Cancelling) && !stopped,
					},
				)
			}
		};
		let prior = if cancelling {
			current.next(E::Cancel)?.state
		} else {
			current
		};
		Ok((prior.next(event)?.state, effect))
	}
}

/// External Agent journal facts, including old status-only receipts.
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobFact {
	AwaitingFiles,
	Accepted,
	Starting,
	Dispatching,
	Retiring,
	Completed,
	Cancelled,
	Failed,
	Uncertain,
	Absent,
}
impl JobFact {
	pub fn settled(self) -> bool {
		matches!(
			self,
			Self::Completed | Self::Cancelled | Self::Failed | Self::Uncertain
		)
	}
	pub fn stop_receipt(self, lost: bool) -> (super::OperationState, bool, bool) {
		use super::OperationState as S;
		if lost {
			return (S::Uncertain, false, true);
		}
		match self {
			Self::Cancelled => (S::Cancelled, self.settled(), false),
			Self::Failed => (S::Failed, self.settled(), false),
			_ => (S::Uncertain, self.settled(), true),
		}
	}
}
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchFact {
	FencedBeforeSend,
	InterruptedBeforeSend,
	LostReply,
	ReceivedReply,
}
impl DispatchFact {
	pub fn observation(self) -> JobFact {
		match self {
			Self::FencedBeforeSend => JobFact::Cancelled,
			Self::InterruptedBeforeSend => JobFact::Failed,
			Self::LostReply => JobFact::Uncertain,
			Self::ReceivedReply => JobFact::Completed,
		}
	}
}

/// A queued prompt may have produced effects even if the adapter reported failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExchangeOutcome {
	Cancelled,
	Completed,
	AuthenticationRequired,
	AllowanceExhausted,
	RateLimited,
	ApiKeyRejected,
	Uncertain,
	Failed,
}

impl ExchangeOutcome {
	pub fn from_reply(status: &str, reason: Option<&str>, queued: bool) -> Self {
		match (status, reason, queued) {
			("stopped", Some("cancelled"), _)
			| ("failed", Some("cancelled_before_prompt"), false) => Self::Cancelled,
			("stopped", _, _) => Self::Completed,
			("failed", Some("authentication_required"), _) => Self::AuthenticationRequired,
			("failed", Some("allowance_exhausted"), _) => Self::AllowanceExhausted,
			("failed", Some("rate_limited"), _) => Self::RateLimited,
			("failed", Some("api_key_rejected"), _) => Self::ApiKeyRejected,
			("failed", _, true) => Self::Uncertain,
			_ => Self::Failed,
		}
	}

	pub fn possible_effects(self, queued: bool) -> bool {
		self == Self::Uncertain
			|| matches!(
				self,
				Self::AuthenticationRequired
					| Self::AllowanceExhausted
					| Self::RateLimited
					| Self::ApiKeyRejected
			) && queued
	}

	/// Only history retrieval and sign-in can keep this operation active.
	/// Neither authorizes a new prompt.
	pub fn report(
		self,
		signing_in: bool,
		fetching_history: bool,
		queued: bool,
	) -> super::OperationState {
		use super::OperationState as S;
		let unresolved = if queued { S::Uncertain } else { S::Failed };
		match self {
			Self::Cancelled => S::Cancelled,
			Self::Completed => S::Completed,
			Self::Uncertain if fetching_history => S::Running,
			Self::Uncertain => S::Uncertain,
			Self::AuthenticationRequired if signing_in => S::Running,
			Self::AuthenticationRequired
			| Self::AllowanceExhausted
			| Self::RateLimited
			| Self::ApiKeyRejected => unresolved,
			Self::Failed => S::Failed,
		}
	}
}
