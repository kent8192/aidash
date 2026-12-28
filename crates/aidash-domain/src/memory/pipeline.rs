//! Durable memory attempts, engine settlement and erasure fences.

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum CleanupState {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "purged")]
	Purged,
	#[serde(rename = "failed")]
	Failed,
}
impl CleanupState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Purged => "purged",
			Self::Failed => "failed",
		}
	}
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum ModelAttempt {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "complete")]
	Complete,
	#[serde(rename = "purged")]
	Purged,
}
impl ModelAttempt {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Complete => "complete",
			Self::Purged => "purged",
		}
	}
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum EngineState {
	#[serde(rename = "pending")]
	Pending,
	#[serde(rename = "running")]
	Running,
	#[serde(rename = "complete")]
	Complete,
	#[serde(rename = "blocked")]
	Blocked,
	#[serde(rename = "failed")]
	Failed,
}
impl EngineState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Running => "running",
			Self::Complete => "complete",
			Self::Blocked => "blocked",
			Self::Failed => "failed",
		}
	}
}

impl CleanupState {
	pub fn retry(attempt: usize, limit: Option<usize>) -> Self {
		if limit.is_some_and(|n| attempt >= n) {
			Self::Failed
		} else {
			Self::Pending
		}
	}
}
impl ModelAttempt {
	pub fn accepts_receipt(self) -> bool {
		self == Self::Pending
	}
}
#[derive(Debug, Clone, Copy)]
pub enum EngineOutcome {
	Completed,
	Waiting,
	Blocked,
	PermanentFailure,
	Unavailable,
}
impl EngineOutcome {
	pub fn settle(self, last: bool) -> EngineState {
		match self {
			Self::Completed => EngineState::Complete,
			Self::Waiting => EngineState::Pending,
			Self::Blocked => EngineState::Blocked,
			Self::PermanentFailure => EngineState::Failed,
			Self::Unavailable if last => EngineState::Failed,
			Self::Unavailable => EngineState::Pending,
		}
	}
}
#[test]
fn waits_are_free_but_exhaustion_is_terminal() {
	assert_eq!(EngineOutcome::Waiting.settle(true), EngineState::Pending);
	assert_eq!(EngineOutcome::Unavailable.settle(true), EngineState::Failed);
	assert_eq!(CleanupState::retry(3, Some(3)), CleanupState::Failed);
	assert!(!ModelAttempt::Purged.accepts_receipt());
}

impl EngineState {
	pub fn in_progress(self) -> bool {
		matches!(self, Self::Pending | Self::Running)
	}
}
