//! Wait policy shared by activation, delivery and recovery.
use crate::{run_input::InputWakeFilter, run_state::RecoveryState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod continuation;
pub use continuation::{
	BoundedWaitSeconds, CONDUCTOR_HANDOFF_TOOLS, ContinuationError, HandoffOutcome,
	TeamActionOutcome, TeamWaitCause, ToolContinuation, ToolOutcome, WaitReceipt, WaitSecondsError,
	WorkReturnOutcome,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum WaitFilter {
	/// The team's Tasks and any single hand-over still out beside them: they
	/// share one event cursor, so neither may be skipped (#2008).
	TeamTasks {
		tasks: Vec<Uuid>,
	},
	HandoffTask {
		task: Uuid,
	},
	ThreadActivity,
	/// A Participant gated on its Conductor Request wakes only for the reply
	/// (ADR 0240 §2); no Thread event wakes it.
	ConductorReply {
		request: crate::conductor_request::ConductorRequestId,
	},
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WaitContinuation {
	pub filter: WaitFilter,
	pub next_cursor: i64,
	pub upper_bound_gen: i64,
}

impl WaitFilter {
	pub const ENDING: [&'static str; 5] =
		["COMPLETED", "FAILED", "CANCELLED", "ABANDONED", "BLOCKED"];
	pub fn from_recovery(state: &RecoveryState) -> Self {
		if let Some(page) = &state.wait_continuation {
			page.filter.clone()
		} else if let Some(gate) = &state.conductor_request {
			Self::ConductorReply {
				request: gate.request,
			}
		} else if state.team_wait {
			Self::TeamTasks {
				tasks: state.watched_tasks().unwrap_or_default().into_owned(),
			}
		} else if let Some(task) = state.handoff_task {
			Self::HandoffTask { task }
		} else {
			Self::ThreadActivity
		}
	}
	pub fn inputs(&self) -> InputWakeFilter {
		match self {
			Self::ThreadActivity => InputWakeFilter::Any,
			Self::ConductorReply { .. } => InputWakeFilter::ConductorReply,
			_ => InputWakeFilter::TeamOrHandoff,
		}
	}
	/// Whether Thread events can wake this wait at all.
	pub fn wakes_on_events(&self) -> bool {
		!matches!(self, Self::ConductorReply { .. })
	}
	pub fn tasks(&self) -> Option<&[Uuid]> {
		match self {
			Self::ThreadActivity | Self::ConductorReply { .. } => None,
			Self::TeamTasks { tasks } => Some(tasks),
			Self::HandoffTask { task } => Some(std::slice::from_ref(task)),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn wait_filter_recovery_priority_and_legacy_decode() {
		let mut recovery: RecoveryState = serde_json::from_str("{}").unwrap();
		assert!(
			serde_json::to_value(&recovery)
				.unwrap()
				.get("wait_continuation")
				.is_none()
		);
		assert_eq!(
			WaitFilter::from_recovery(&recovery),
			WaitFilter::ThreadActivity
		);
		let task = Uuid::new_v4();
		for source in [
			ToolOutcome::Handoff(HandoffOutcome::Single { task_id: task }),
			ToolOutcome::Handoff(HandoffOutcome::Team {
				tasks: vec![task],
				wait_tasks: None,
			}),
		] {
			ToolContinuation::decode_wait_receipt(WaitReceipt::ConductorHandoff, &source.receipt())
				.unwrap()
				.install(&mut recovery);
			assert_eq!(
				WaitFilter::from_recovery(&recovery).inputs(),
				InputWakeFilter::TeamOrHandoff
			);
		}
		assert_eq!(
			WaitFilter::from_recovery(&recovery),
			WaitFilter::TeamTasks { tasks: vec![task] }
		);
		// A single hand-over still out beside the team is watched as well.
		let child = Uuid::new_v4();
		recovery.handoff_task = Some(child);
		assert_eq!(
			WaitFilter::from_recovery(&recovery),
			WaitFilter::TeamTasks {
				tasks: vec![task, child]
			}
		);
		let wait_task = Uuid::new_v4();
		let receipt_value = ToolOutcome::Handoff(HandoffOutcome::Team {
			tasks: vec![task, wait_task],
			wait_tasks: Some(vec![wait_task]),
		})
		.receipt();
		assert_eq!(
			receipt_value["team_tasks"],
			serde_json::json!([task, wait_task])
		);
		assert_eq!(
			receipt_value["team_wait_tasks"],
			serde_json::json!([wait_task])
		);
		ToolContinuation::decode_wait_receipt(WaitReceipt::ConductorHandoff, &receipt_value)
			.unwrap()
			.install(&mut recovery);
		assert_eq!(recovery.team_tasks, vec![wait_task]);
		recovery.wait_continuation = Some(WaitContinuation {
			filter: WaitFilter::HandoffTask { task },
			next_cursor: 32,
			upper_bound_gen: 65,
		});
		assert_eq!(
			WaitFilter::from_recovery(&recovery),
			WaitFilter::HandoffTask { task }
		);
	}
}
