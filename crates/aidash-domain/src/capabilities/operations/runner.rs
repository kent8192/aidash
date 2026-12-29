//! What a Runner reports of itself and of the jobs it runs.
use serde_json::Value;

/// The execution limits the Deployment was configured with, which the Runner's own probe must
/// match before anything runs there.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// What the Runner's journal says about an External Agent job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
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

#[cfg(test)]
mod tests;
