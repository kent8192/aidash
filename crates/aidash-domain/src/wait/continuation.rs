//! Typed tool continuations (ADR 0240 §4).
//!
//! A host tool receipt used to carry its continuation as two independent
//! fields, `team_wait: bool` and `wait_seconds: Option<i64>`, that each handler
//! assembled by hand. They could contradict each other (`team_wait: false` with
//! `wait_seconds: 3600`, or `wait_seconds: 0`), and the harness turned such
//! receipts into a 300–3600 second Task Wait for a Participant that still had
//! work. Here a handler names its business outcome ([`ToolOutcome`]), one pure
//! function derives the [`ToolContinuation`], and the receipt fields are only a
//! projection of it. Reading accepts every legacy receipt shape, since receipts
//! are persisted and replayed (ADR 0240 §8).
use super::RecoveryState;
use crate::{
	conductor_request::{ConductorRequestGate, ConductorRequestId},
	media::IndependentReadingReceipt,
	run_state::MAX_WAIT_SECONDS,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Receipt key announcing a team wait (legacy wire shape).
const TEAM_WAIT: &str = "team_wait";
/// Receipt key announcing that the receipt suspends its caller (legacy wire shape).
const WAIT_SECONDS: &str = "wait_seconds";
const TEAM_TASKS: &str = "team_tasks";
const TEAM_WAIT_TASKS: &str = "team_wait_tasks";
const TASK_ID: &str = "task_id";
/// Receipt key naming the Conductor Request a Participant waits on (ADR 0240 §2).
const CONDUCTOR_REQUEST: &str = "conductor_request";

/// A wait length in whole seconds, within `1..=MAX_WAIT_SECONDS`.
///
/// Zero is not a wait: a caller that should go on returns
/// [`ToolContinuation::Continue`] instead. The bound holds at every
/// construction boundary, including deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct BoundedWaitSeconds(u64);

/// Why a number of seconds is not a [`BoundedWaitSeconds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WaitSecondsError {
	#[error("a wait lasts at least one second; zero seconds is not a wait")]
	Zero,
	#[error("a wait lasts at most {max} seconds, not {0}", max = MAX_WAIT_SECONDS)]
	TooLong(u64),
}

impl BoundedWaitSeconds {
	pub const MIN: Self = Self(1);
	pub const MAX: Self = Self(MAX_WAIT_SECONDS);
	/// The ceiling of a team, handoff or peer wait. The wait ends earlier when
	/// its Tasks or team wake it.
	pub const TEAM_CEILING: Self = Self(3600);
	/// The `workspace_wait` length when the call names no `seconds` and no
	/// owned Task is still unfinished.
	pub const TASK_WAIT_DEFAULT: Self = Self(300);

	pub const fn try_new(seconds: u64) -> Result<Self, WaitSecondsError> {
		if seconds == 0 {
			Err(WaitSecondsError::Zero)
		} else if seconds > MAX_WAIT_SECONDS {
			Err(WaitSecondsError::TooLong(seconds))
		} else {
			Ok(Self(seconds))
		}
	}

	/// Clamp a requested length into `1..=MAX_WAIT_SECONDS`. Use this only for a
	/// length a person or model asked for (`workspace_wait`'s `seconds`), never
	/// to turn a host team receipt into a wait.
	pub const fn clamped(seconds: u64) -> Self {
		if seconds == 0 {
			Self::MIN
		} else if seconds > MAX_WAIT_SECONDS {
			Self::MAX
		} else {
			Self(seconds)
		}
	}

	pub const fn get(self) -> u64 {
		self.0
	}

	pub fn duration(self) -> chrono::Duration {
		// At most 30 days, so the conversion cannot overflow.
		chrono::Duration::seconds(self.0 as i64)
	}
}

impl TryFrom<u64> for BoundedWaitSeconds {
	type Error = WaitSecondsError;
	fn try_from(seconds: u64) -> Result<Self, Self::Error> {
		Self::try_new(seconds)
	}
}

impl From<BoundedWaitSeconds> for u64 {
	fn from(seconds: BoundedWaitSeconds) -> Self {
		seconds.0
	}
}

/// What a team wait waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamWaitCause {
	/// A Subnode or Work Queue Participant parks on its team after a team
	/// action. A team notice wakes it.
	Participant,
	/// The Conductor waits on the Tasks it handed to a team. `wait_tasks`, when
	/// present, narrows which of `tasks` wake it (ADR 0195).
	Handoff {
		tasks: Vec<Uuid>,
		wait_tasks: Option<Vec<Uuid>>,
	},
	/// An independent reader waits until its peers commit their readings
	/// (ADR 0211).
	ReadingPeers { duration: BoundedWaitSeconds },
	/// A delivery question waits at most until its original deadline.
	DeliveryFollowUp { duration: BoundedWaitSeconds },
}

impl TeamWaitCause {
	/// The longest this wait lasts before the Run wakes anyway.
	pub fn ceiling(&self) -> BoundedWaitSeconds {
		match self {
			Self::Participant | Self::Handoff { .. } => BoundedWaitSeconds::TEAM_CEILING,
			Self::ReadingPeers { duration } | Self::DeliveryFollowUp { duration } => *duration,
		}
	}
}

/// What a Run does after a tool call returns. Closed: every way a tool result
/// can direct the Run is one variant, and only waits carry a length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolContinuation {
	/// Go on with the next model step. Carries no wait length by construction.
	Continue,
	/// Wait for a person to decide an approval, then make the call again.
	AwaitApproval { approval_id: Uuid },
	/// Wait for a person to answer a Human Request.
	AwaitHuman { request_id: Uuid },
	/// Wait for an external Operation, polling again after `poll_after`.
	AwaitOperation {
		operation_id: Uuid,
		poll_after: BoundedWaitSeconds,
	},
	/// Wait for Thread activity for at most `duration` (`workspace_wait`).
	AwaitTaskWait { duration: BoundedWaitSeconds },
	/// The Conductor waits on the one Task it handed work to.
	AwaitSingleHandoff { task_id: Uuid },
	/// Wait on a team.
	AwaitTeam(TeamWaitCause),
	/// A Participant waits on the Conductor Request it opened until the reply
	/// reaches it (ADR 0240 §2). Only the reply wakes it.
	AwaitConductorRequest { request: ConductorRequestId },
}

impl ToolContinuation {
	/// The longest this continuation suspends the Run, if it suspends it on a
	/// clock at all. Approval and Human waits end only when a person acts.
	pub fn wake_after(&self) -> Option<BoundedWaitSeconds> {
		match self {
			Self::Continue | Self::AwaitApproval { .. } | Self::AwaitHuman { .. } => None,
			Self::AwaitOperation { poll_after, .. } => Some(*poll_after),
			Self::AwaitTaskWait { duration } => Some(*duration),
			Self::AwaitSingleHandoff { .. } | Self::AwaitConductorRequest { .. } => {
				Some(BoundedWaitSeconds::TEAM_CEILING)
			}
			Self::AwaitTeam(cause) => Some(cause.ceiling()),
		}
	}

	/// Record which Tasks or team wake a thread wait. Other continuations keep
	/// no recovery state.
	pub fn install(&self, state: &mut RecoveryState) {
		match self {
			Self::AwaitTeam(
				TeamWaitCause::Participant
				| TeamWaitCause::ReadingPeers { .. }
				| TeamWaitCause::DeliveryFollowUp { .. },
			) => {
				state.team_wait = true;
			}
			Self::AwaitTeam(TeamWaitCause::Handoff { tasks, wait_tasks }) => {
				state.team_wait = true;
				state.team_tasks = wait_tasks.as_ref().unwrap_or(tasks).clone();
			}
			Self::AwaitSingleHandoff { task_id } => state.handoff_task = Some(*task_id),
			Self::AwaitConductorRequest { request } => {
				state.conductor_request = Some(ConductorRequestGate::awaiting_decision(*request));
			}
			Self::Continue
			| Self::AwaitApproval { .. }
			| Self::AwaitHuman { .. }
			| Self::AwaitOperation { .. }
			| Self::AwaitTaskWait { .. } => {}
		}
	}

	/// Read the continuation a `Continuation::Wait` tool receipt announces.
	///
	/// A receipt suspends its caller only with a positive `wait_seconds`, and
	/// the receipt's contract decides which wait: a team receipt never becomes a
	/// Task Wait, so `team_wait: false` or `wait_seconds: 0` always continues.
	/// Legacy receipts are read as they were written.
	pub fn decode_wait_receipt(
		contract: WaitReceipt,
		output: &Value,
	) -> Result<Self, ContinuationError> {
		#[derive(Deserialize)]
		struct LegacyFields {
			#[serde(default)]
			team_wait: Option<bool>,
			#[serde(default)]
			wait_seconds: Option<i64>,
			#[serde(default)]
			conductor_request: Option<ConductorRequestId>,
		}
		let fields: LegacyFields = serde_json::from_value(output.clone())
			.map_err(|error| ContinuationError::Malformed(error.to_string()))?;
		let seconds = match fields.wait_seconds {
			None | Some(0) => return Ok(Self::Continue),
			Some(seconds) => u64::try_from(seconds)
				.map_err(|_| ContinuationError::Malformed(format!("wait_seconds {seconds}")))?,
		};
		match contract {
			WaitReceipt::ConductorHandoff => {
				match serde_json::from_value::<HandoffFields>(output.clone())
					.map_err(|error| ContinuationError::Malformed(error.to_string()))?
				{
					HandoffFields::Team {
						team_wait: true,
						team_tasks,
						team_wait_tasks,
					} => Ok(Self::AwaitTeam(TeamWaitCause::Handoff {
						tasks: team_tasks,
						wait_tasks: team_wait_tasks,
					})),
					HandoffFields::Team { .. } => Ok(Self::Continue),
					HandoffFields::Single { task_id } => Ok(Self::AwaitSingleHandoff { task_id }),
				}
			}
			WaitReceipt::TeamAction => Ok(match (fields.team_wait, fields.conductor_request) {
				(Some(true), Some(request)) => Self::AwaitConductorRequest { request },
				(Some(true), None)
					if output["status"] == "admitted"
						&& output.get("delivery_ref").is_some()
						&& output.get("request_id").is_some() =>
				{
					let duration = BoundedWaitSeconds::try_new(seconds)
						.map_err(|error| ContinuationError::Malformed(error.to_string()))?;
					Self::AwaitTeam(TeamWaitCause::DeliveryFollowUp { duration })
				}
				(Some(true), None) => Self::AwaitTeam(TeamWaitCause::Participant),
				_ => Self::Continue,
			}),
			// The length echoes the model's request; a Stint sleeps through at
			// most 30 days of it (#1009, #1011).
			WaitReceipt::TaskWait => Ok(Self::AwaitTaskWait {
				duration: BoundedWaitSeconds::clamped(seconds),
			}),
		}
	}
}

/// A receipt that cannot be read as a continuation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContinuationError {
	#[error("malformed tool receipt: {0}")]
	Malformed(String),
}

/// The receipt contract a `Continuation::Wait` tool result follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReceipt {
	/// A Conductor's handoff receipt: a team or a single Task.
	ConductorHandoff,
	/// A team tool's receipt (`ask`, `pass`, `work_return`, ...).
	TeamAction,
	/// `workspace_wait` and any other plain Thread wait.
	TaskWait,
}

/// Conductor tools whose receipt hands work off and waits on it.
pub const CONDUCTOR_HANDOFF_TOOLS: [&str; 4] = [
	"work_handoff",
	"goal_propose",
	"task_plan_apply",
	"task_plan_observe",
];

impl WaitReceipt {
	/// The receipt contract of `tool` called by a Run of the Conductor or of
	/// another Agent. Only the Conductor's own calls can attest to a handoff.
	pub fn for_call(conductor: bool, tool: &str) -> Self {
		if conductor && CONDUCTOR_HANDOFF_TOOLS.contains(&tool) {
			Self::ConductorHandoff
		} else if crate::topology::team::TOOLS.contains(&tool) {
			Self::TeamAction
		} else {
			Self::TaskWait
		}
	}
}

/// The handoff receipt shapes, as written since before ADR 0240.
#[derive(Deserialize)]
#[serde(untagged)]
enum HandoffFields {
	Team {
		team_wait: bool,
		team_tasks: Vec<Uuid>,
		#[serde(default)]
		team_wait_tasks: Option<Vec<Uuid>>,
	},
	Single {
		task_id: Uuid,
	},
}

/// The business outcome of a host tool call. Handlers name what happened;
/// [`ToolOutcome::continuation`] alone decides what the caller does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
	WorkReturn(WorkReturnOutcome),
	/// A committed independent reading (ADR 0211, `!2077`).
	IndependentReading(IndependentReadingReceipt),
	TeamAction(TeamActionOutcome),
	Handoff(HandoffOutcome),
	/// `workspace_wait` booked a Thread wait.
	TaskWait {
		duration: BoundedWaitSeconds,
	},
}

/// What a Participant's `work_return` (or a reply to the request it holds) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkReturnOutcome {
	/// `continue_work` confirmed a result while the Participant keeps working.
	Continued,
	/// The return answered one request and the Participant still holds more.
	MoreHeldWork,
	/// The Participant returned and holds no more work, so it parks on its team.
	ReturnedIdle,
}

impl WorkReturnOutcome {
	/// The outcome of a return, given whether the Participant still holds
	/// requests to answer.
	pub fn returned(holds_more: bool) -> Self {
		if holds_more {
			Self::MoreHeldWork
		} else {
			Self::ReturnedIdle
		}
	}
}

/// What another team action did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamActionOutcome {
	/// A newly admitted or replayed Delivery Follow-up. Closed requests have no wait.
	DeliveryFollowUp {
		remaining: Option<BoundedWaitSeconds>,
	},
	/// `ask` sent a request; the answer arrives as a team notice.
	Asked,
	/// `pass` handed the work on. A Participant that still holds requests
	/// goes on with them; one with nothing left parks on its team.
	Passed { holds_more: bool },
	/// `topology_request` reached the Conductor.
	TopologyRequested,
	/// A Participant answered a Node's question; the Node's next message
	/// arrives as a team notice.
	NodeQuestionAnswered,
	/// A Participant's Task Plan proposal is under the Conductor's review.
	PlanProposed,
	/// A Participant's `topology_request`, `conductor_ask` or Task Plan
	/// proposal opened a Conductor Request on a Card under the Conductor
	/// Request contract (ADR 0240): the Participant waits for its reply.
	ConductorRequestOpened { request: ConductorRequestId },
	/// `write_note` posted to a board.
	Noted,
	/// `queue_enqueue` added items. Only a final wave starts a team wait.
	/// Another notice can wake the caller before the manifest arrives.
	Enqueued { final_wave: bool },
	/// The action committed but some dispatches failed, so the caller stays
	/// awake to handle them.
	DispatchFailed,
	/// The action settled the team; nothing is left to wait for.
	TeamSettled,
}

/// What a Conductor's handoff did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffOutcome {
	/// Work went to a team. `wait_tasks`, when present, narrows which of
	/// `tasks` wake the Conductor.
	Team {
		tasks: Vec<Uuid>,
		wait_tasks: Option<Vec<Uuid>>,
	},
	/// Work went to one Task.
	Single { task_id: Uuid },
	/// The plan committed with nothing handed off to wait on.
	Committed,
	/// The handoff committed but some dispatches failed, so the Conductor stays
	/// awake to handle them.
	DispatchFailed,
}

impl ToolOutcome {
	/// The one mapping from a host tool's business outcome to what its caller
	/// does next.
	pub fn continuation(&self) -> ToolContinuation {
		use ToolContinuation::{AwaitSingleHandoff, AwaitTaskWait, AwaitTeam, Continue};
		match self {
			Self::WorkReturn(WorkReturnOutcome::Continued | WorkReturnOutcome::MoreHeldWork) => {
				Continue
			}
			Self::WorkReturn(WorkReturnOutcome::ReturnedIdle) => {
				AwaitTeam(TeamWaitCause::Participant)
			}
			Self::IndependentReading(
				IndependentReadingReceipt::MorePages | IndependentReadingReceipt::AllReleased,
			) => Continue,
			Self::IndependentReading(IndependentReadingReceipt::WaitingForPeers {
				wait_seconds,
			}) => AwaitTeam(TeamWaitCause::ReadingPeers {
				duration: *wait_seconds,
			}),
			Self::TeamAction(TeamActionOutcome::DeliveryFollowUp {
				remaining: Some(duration),
			}) => AwaitTeam(TeamWaitCause::DeliveryFollowUp {
				duration: *duration,
			}),
			Self::TeamAction(TeamActionOutcome::DeliveryFollowUp { remaining: None }) => Continue,
			Self::TeamAction(
				TeamActionOutcome::Asked
				| TeamActionOutcome::Passed { holds_more: false }
				| TeamActionOutcome::TopologyRequested
				| TeamActionOutcome::NodeQuestionAnswered
				| TeamActionOutcome::PlanProposed
				| TeamActionOutcome::Enqueued { final_wave: true },
			) => AwaitTeam(TeamWaitCause::Participant),
			Self::TeamAction(TeamActionOutcome::ConductorRequestOpened { request }) => {
				ToolContinuation::AwaitConductorRequest { request: *request }
			}
			Self::TeamAction(
				TeamActionOutcome::Passed { holds_more: true }
				| TeamActionOutcome::Noted
				| TeamActionOutcome::Enqueued { final_wave: false }
				| TeamActionOutcome::DispatchFailed
				| TeamActionOutcome::TeamSettled,
			) => Continue,
			Self::Handoff(HandoffOutcome::Team { tasks, wait_tasks }) => {
				AwaitTeam(TeamWaitCause::Handoff {
					tasks: tasks.clone(),
					wait_tasks: wait_tasks.clone(),
				})
			}
			Self::Handoff(HandoffOutcome::Single { task_id }) => {
				AwaitSingleHandoff { task_id: *task_id }
			}
			Self::Handoff(HandoffOutcome::Committed | HandoffOutcome::DispatchFailed) => Continue,
			Self::TaskWait { duration } => AwaitTaskWait {
				duration: *duration,
			},
		}
	}

	/// A fresh receipt holding only this outcome's host fields.
	pub fn receipt(&self) -> Value {
		let mut receipt = Value::Object(Map::new());
		self.write_receipt(&mut receipt);
		receipt
	}

	/// Write this outcome's continuation into `receipt` (an object), replacing
	/// any continuation fields it already carries and keeping every other field.
	pub fn write_receipt(&self, receipt: &mut Value) {
		if !receipt.is_object() {
			*receipt = Value::Object(Map::new());
		}
		let fields = receipt.as_object_mut().expect("receipt is an object");
		// A reading receipt keeps its own closed shape (`deny_unknown_fields`).
		if let Self::IndependentReading(reading) = self {
			fields.remove(TEAM_WAIT);
			fields.remove(WAIT_SECONDS);
			if let Value::Object(own) = json!(reading) {
				fields.extend(own);
			}
			return;
		}
		fields.remove(CONDUCTOR_REQUEST);
		match self.continuation() {
			ToolContinuation::Continue => {
				fields.insert(TEAM_WAIT.into(), json!(false));
				fields.remove(WAIT_SECONDS);
			}
			ToolContinuation::AwaitConductorRequest { request } => {
				fields.insert(TEAM_WAIT.into(), json!(true));
				fields.insert(WAIT_SECONDS.into(), json!(BoundedWaitSeconds::TEAM_CEILING));
				fields.insert(CONDUCTOR_REQUEST.into(), json!(request));
			}
			ToolContinuation::AwaitTeam(cause) => {
				fields.insert(TEAM_WAIT.into(), json!(true));
				fields.insert(WAIT_SECONDS.into(), json!(cause.ceiling()));
				if let TeamWaitCause::Handoff { tasks, wait_tasks } = cause {
					fields.insert(TEAM_TASKS.into(), json!(tasks));
					match wait_tasks {
						Some(wait_tasks) => {
							fields.insert(TEAM_WAIT_TASKS.into(), json!(wait_tasks));
						}
						None => {
							fields.remove(TEAM_WAIT_TASKS);
						}
					}
				}
			}
			ToolContinuation::AwaitSingleHandoff { task_id } => {
				fields.remove(TEAM_WAIT);
				fields.insert(TASK_ID.into(), json!(task_id));
				fields.insert(WAIT_SECONDS.into(), json!(BoundedWaitSeconds::TEAM_CEILING));
			}
			ToolContinuation::AwaitTaskWait { duration } => {
				fields.remove(TEAM_WAIT);
				fields.insert(WAIT_SECONDS.into(), json!(duration));
			}
			// Host outcomes never derive these: a person's approval or answer and
			// an Operation poll come from the tool's own status fields.
			ToolContinuation::AwaitApproval { .. }
			| ToolContinuation::AwaitHuman { .. }
			| ToolContinuation::AwaitOperation { .. } => {}
		}
	}
}

#[cfg(test)]
mod tests;
