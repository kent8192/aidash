//! What an Agent reads about a tool call (#2199).
//!
//! Every result has one of five statuses. Aidash's own words are [`Statement`]s, which only
//! compile-time text and typed details can build. Words from outside are [`Quote`]s.
//!
//! This is what the model reads. What the Run does next is
//! [`ToolContinuation`](crate::ToolContinuation)'s alone.
// A new variant must be given its own text or meaning, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

mod explanation;
mod notice;
mod notices;
mod person;
mod recorded;
mod statement;
mod transport;

pub use explanation::{AgentCode, Explain, Explanation, Means, Quote, QuoteAuthor, SameCall};
pub use notice::{AgentNotice, Notify, named};
pub use notices::{
	BlockCause, BreakerResume, CapabilityNotice, CompletionNotice, ConductorNotice, ConductorReply,
	DeferredExchange, DeliveryUpdate, ExchangedFile, GoalNotice, HostNotice, NoticeText,
	PilotCause, PodNotice, QueueNotice, ReconciledCall, ReplyTool, RequestAuthor, RetryBase, Said,
	SavedTree, TeamNotice, UpdateStatus, Writer, render_quoted, render_texts,
};
pub use recorded::{
	Recorded, add_notice, has_offloaded_quote, is_error, payload, payload_mut, replace_content,
	restate,
};
pub use statement::{
	ActionName, Detail, FieldName, PathDetail, Statement, StaticText, ToolName, check_template,
};
pub use transport::{CHANGE_MAY_HAVE_STARTED, OUTSIDE_BODY, outside_body};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Set by the few Aidash tools that refuse a call after part of it is already kept, such as
/// a saved proposal or a delivered notice. Such a refusal is not `rejected`.
pub const PART_COMMITTED: &str = "part_committed";

/// A call that waited this long or longer says how long it waited.
pub const REPORTED_WAIT: Duration = Duration::from_secs(300);

/// The outcome of a tool call.
///
/// The three error variants are built by [`rejected`](Self::rejected),
/// [`failed`](Self::failed) and [`uncertain`](Self::uncertain), which take only an error that
/// explains itself:
///
/// ```
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::{AgentResult, Explain, Explanation, SameCall};
/// struct Lost;
/// impl Explain for Lost {
///     fn explain(&self) -> Explanation {
///         let message = statement!("The file is not there.");
///         Explanation::new(agent_code!("LOST"), message, SameCall::FailsAgain)
///     }
/// }
/// let _ = AgentResult::rejected(&Lost);
/// ```
///
/// ```compile_fail
/// use aidash_domain::agent_result::AgentResult;
/// struct Lost;
/// let _ = AgentResult::rejected(&Lost);
/// ```
///
/// Nor can a variant be written out, which would leave `may_have_run` unsaid:
///
/// ```compile_fail
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::{AgentResult, Explanation, SameCall};
/// let message = statement!("The file is not there.");
/// let error = Explanation::new(agent_code!("LOST"), message, SameCall::FailsAgain);
/// let _ = AgentResult::Rejected { error };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AgentResult {
	Done {
		data: Value,
	},
	/// `data` keeps the receipt fields the Run's continuation is decoded from.
	Waiting {
		data: Value,
	},
	/// Nothing ran. A refusal after which part of the call may have happened is
	/// [`Failed`](Self::Failed) or [`Uncertain`](Self::Uncertain), never this.
	#[non_exhaustive]
	Rejected {
		error: Explanation,
	},
	/// The call ran or was attempted, and is known not to have succeeded.
	#[non_exhaustive]
	Failed {
		error: Explanation,
	},
	/// Whether the call took effect is unknown.
	#[non_exhaustive]
	Uncertain {
		error: Explanation,
	},
}

impl AgentResult {
	pub fn rejected(error: &(impl Explain + ?Sized)) -> Self {
		Self::Rejected {
			error: error.explain().having_run(false),
		}
	}

	/// Only the caller knows whether a failed call may have had an effect.
	pub fn failed(error: &(impl Explain + ?Sized), may_have_run: bool) -> Self {
		Self::Failed {
			error: error.explain().having_run(may_have_run),
		}
	}

	pub fn uncertain(error: &(impl Explain + ?Sized)) -> Self {
		Self::Uncertain {
			error: error.explain().having_run(true),
		}
	}

	/// This result for a call whose earlier attempt was dispatched: what stops the call
	/// now cannot say that nothing ran (ADR 0258).
	pub fn after_earlier_attempt(self) -> Self {
		match self {
			Self::Failed { error } if error.may_have_run() != Some(false) => Self::Failed { error },
			Self::Rejected { error } | Self::Failed { error } => Self::Uncertain {
				error: error.having_run(true),
			},
			result @ (Self::Done { .. } | Self::Waiting { .. } | Self::Uncertain { .. }) => result,
		}
	}

	/// A success whose call is still waiting. An error stays what it is.
	pub fn waiting(self) -> Self {
		match self {
			Self::Done { data } => Self::Waiting { data },
			result @ (Self::Waiting { .. }
			| Self::Rejected { .. }
			| Self::Failed { .. }
			| Self::Uncertain { .. }) => result,
		}
	}

	pub fn status(&self) -> AgentStatus {
		match self {
			Self::Done { .. } => AgentStatus::Done,
			Self::Waiting { .. } => AgentStatus::Waiting,
			Self::Rejected { .. } => AgentStatus::Rejected,
			Self::Failed { .. } => AgentStatus::Failed,
			Self::Uncertain { .. } => AgentStatus::Uncertain,
		}
	}

	/// The code the repeat guard compares, when this result counts toward a Repeat Pause:
	/// a `rejected` one. Failures and waits do not count.
	pub fn repeat_code(&self) -> Option<AgentCode> {
		match self {
			Self::Rejected { error } => Some(error.code()),
			Self::Done { .. }
			| Self::Waiting { .. }
			| Self::Failed { .. }
			| Self::Uncertain { .. } => None,
		}
	}

	/// Add ways forward this Run has to an error. A success takes none.
	pub fn offering(self, means: impl IntoIterator<Item = Means>) -> Self {
		match self {
			Self::Rejected { error } => Self::Rejected {
				error: error.offering(means),
			},
			Self::Failed { error } => Self::Failed {
				error: error.offering(means),
			},
			Self::Uncertain { error } => Self::Uncertain {
				error: error.offering(means),
			},
			result @ (Self::Done { .. } | Self::Waiting { .. }) => result,
		}
	}

	pub fn explanation(&self) -> Option<&Explanation> {
		match self {
			Self::Done { .. } | Self::Waiting { .. } => None,
			Self::Rejected { error } | Self::Failed { error } | Self::Uncertain { error } => {
				Some(error)
			}
		}
	}
}

/// The `status` of an [`AgentResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
	Done,
	Waiting,
	Rejected,
	Failed,
	Uncertain,
}

/// A result as it is stored and handed to the model, with what Aidash says beside it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentReply {
	#[serde(flatten)]
	result: AgentResult,
	#[serde(skip_serializing_if = "Option::is_none")]
	waited_seconds: Option<u64>,
	/// A fact about the Run that the call's own outcome does not carry, such as how close
	/// the repeat guard is to pausing it.
	#[serde(skip_serializing_if = "Option::is_none")]
	notice: Option<Statement>,
}

impl AgentReply {
	pub fn new(result: AgentResult, waited: Duration) -> Self {
		Self {
			result,
			waited_seconds: (waited >= REPORTED_WAIT).then_some(waited.as_secs()),
			notice: None,
		}
	}

	pub fn noting(mut self, notice: Statement) -> Self {
		self.notice = Some(notice);
		self
	}

	/// The form the journal row, the event and the model message hold. A NUL cannot be kept
	/// in `jsonb` (#1373).
	pub fn stored(&self) -> Result<Value, serde_json::Error> {
		let mut envelope = serde_json::to_value(self)?;
		crate::provider::strip_nul(&mut envelope);
		Ok(envelope)
	}

	pub fn result(&self) -> &AgentResult {
		&self.result
	}

	pub fn waited_seconds(&self) -> Option<u64> {
		self.waited_seconds
	}
}

#[cfg(test)]
mod tests;
