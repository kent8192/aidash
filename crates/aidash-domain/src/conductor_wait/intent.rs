use crate::{
	ToolContinuation,
	run_state::{HumanWaitKind, PauseOwner, TimerWaitKind, WaitResolver},
	topology::team::deadlock::WaitNode,
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// A wait that leaves the Card's open work to others (ADR 0240 §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandoningWait {
	/// `task_wait`, including Duty waits and the turn-end wait.
	TaskWait,
	/// The Conductor waits on the team it handed work to.
	TeamWait,
	/// The Conductor waits on the single Task it handed work to.
	HandoffWait,
}

impl AbandoningWait {
	pub fn label(self) -> &'static str {
		match self {
			Self::TaskWait => "wait",
			Self::TeamWait => "wait on its team",
			Self::HandoffWait => "wait on its hand-over",
		}
	}
}

/// A wait the Conductor may need to resolve an open request. Its own
/// resolver moves it on, so an open request never blocks it (ADR 0240 §6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolutionWait {
	/// A person approves a call, such as a Topology change or a Migration
	/// (ADR 0213, ADR 0228).
	Approval { approval_id: Uuid },
	/// The Home's person approves a call made for another Home.
	HomeApproval {
		request_id: Uuid,
		expires_at: DateTime<Utc>,
	},
	/// `ask_user`: a person answers a question.
	HumanQuestion {
		request_id: Uuid,
		answer_by: Option<DateTime<Utc>>,
	},
	/// An external Operation runs.
	Operation {
		operation_id: Uuid,
		wake_at: DateTime<Utc>,
	},
	/// A safety, budget, allowance or other owned pause.
	Pause(PauseOwner),
	/// An external agent's allowance resets at the reported time.
	AllowanceReset { resets_at: DateTime<Utc> },
}

impl ResolutionWait {
	/// The resolver that owns the wait.
	pub fn resolver(&self) -> WaitResolver {
		match self {
			Self::Approval { approval_id } => WaitResolver::CapabilityApproval {
				approval_id: *approval_id,
			},
			Self::HomeApproval {
				request_id,
				expires_at,
			} => WaitResolver::HumanRequest {
				request_id: *request_id,
				answer_by: Some(*expires_at),
				human: HumanWaitKind::HomeApproval,
			},
			Self::HumanQuestion {
				request_id,
				answer_by,
			} => WaitResolver::HumanRequest {
				request_id: *request_id,
				answer_by: *answer_by,
				human: HumanWaitKind::Question,
			},
			Self::Operation {
				operation_id,
				wake_at,
			} => WaitResolver::Operation {
				operation_id: *operation_id,
				wake_at: *wake_at,
			},
			Self::Pause(owner) => WaitResolver::from_pause_owner(*owner),
			Self::AllowanceReset { resets_at } => WaitResolver::Timer {
				wake_at: *resets_at,
				timer: TimerWaitKind::ExternalAgentAllowance,
			},
		}
	}
}

/// What the Conductor is about to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConductorWaitIntent {
	/// Wait on `awaits`: the dependencies the wait relies on, as nodes of the
	/// Card-wide wait graph.
	Abandon {
		wait: AbandoningWait,
		awaits: Vec<WaitNode>,
	},
	/// Complete the Card normally, Task-Plan-less Root completion and team
	/// settlement included.
	Complete,
	/// Wait under a resolver that resolves an open request.
	Resolve(ResolutionWait),
}

impl ConductorWaitIntent {
	/// The intent of a Conductor tool result that suspends the Run, or `None`
	/// when the Run goes on. `awaits` names what a team, hand-over or Thread
	/// wait relies on; `now` dates the next Operation poll.
	pub fn for_continuation(
		continuation: &ToolContinuation,
		awaits: Vec<WaitNode>,
		now: DateTime<Utc>,
	) -> Option<Self> {
		let abandon = |wait| Self::Abandon { wait, awaits };
		match continuation {
			ToolContinuation::Continue => None,
			ToolContinuation::AwaitApproval { approval_id } => {
				Some(Self::Resolve(ResolutionWait::Approval {
					approval_id: *approval_id,
				}))
			}
			ToolContinuation::AwaitHuman { request_id } => {
				Some(Self::Resolve(ResolutionWait::HumanQuestion {
					request_id: *request_id,
					answer_by: None,
				}))
			}
			ToolContinuation::AwaitOperation {
				operation_id,
				poll_after,
			} => Some(Self::Resolve(ResolutionWait::Operation {
				operation_id: *operation_id,
				wake_at: now + poll_after.duration(),
			})),
			ToolContinuation::AwaitTaskWait { .. } => Some(abandon(AbandoningWait::TaskWait)),
			ToolContinuation::AwaitSingleHandoff { .. } => {
				Some(abandon(AbandoningWait::HandoffWait))
			}
			// A Participant's wait; were a Conductor to reach it, it would leave
			// the Card's work like a team wait.
			ToolContinuation::AwaitTeam(_) | ToolContinuation::AwaitConductorRequest { .. } => {
				Some(abandon(AbandoningWait::TeamWait))
			}
		}
	}
}
