//! Wait policy shared by activation, delivery and recovery.
use crate::{run_input::InputWakeFilter, run_state::RecoveryState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum WaitFilter {
	TeamTasks { tasks: Vec<Uuid> },
	HandoffTask { task: Uuid },
	ThreadActivity,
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
		} else if state.team_wait {
			Self::TeamTasks {
				tasks: state.team_tasks.clone(),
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
			_ => InputWakeFilter::TeamOrHandoff,
		}
	}
	pub fn tasks(&self) -> Option<&[Uuid]> {
		match self {
			Self::ThreadActivity => None,
			Self::TeamTasks { tasks } => Some(tasks),
			Self::HandoffTask { task } => Some(std::slice::from_ref(task)),
		}
	}
}

/// Host fields only. Other fields stay private to the tool.
#[derive(Debug, Serialize, Deserialize)]
pub struct TeamWaitReceipt {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_seconds: Option<i64>,
	#[serde(default)]
	pub team_wait: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub status: Option<String>,
}
impl TeamWaitReceipt {
	pub fn action(status: Option<&str>, team_wait: bool) -> Self {
		Self {
			status: status.map(str::to_owned),
			team_wait,
			wait_seconds: team_wait.then_some(3600),
		}
	}
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HandoffReceipt {
	Team {
		team_wait: bool,
		team_tasks: Vec<Uuid>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		team_wait_tasks: Option<Vec<Uuid>>,
	},
	Single {
		task_id: Uuid,
	},
}
impl HandoffReceipt {
	pub fn team(tasks: impl IntoIterator<Item = Uuid>) -> Self {
		Self::Team {
			team_wait: true,
			team_tasks: tasks.into_iter().collect(),
			team_wait_tasks: None,
		}
	}
	pub fn team_with_wait_tasks(
		tasks: impl IntoIterator<Item = Uuid>,
		wait_tasks: impl IntoIterator<Item = Uuid>,
	) -> Self {
		Self::Team {
			team_wait: true,
			team_tasks: tasks.into_iter().collect(),
			team_wait_tasks: Some(wait_tasks.into_iter().collect()),
		}
	}
	pub fn output(&self) -> serde_json::Value {
		let mut result = serde_json::json!(self);
		result["wait_seconds"] = serde_json::json!(3600);
		result
	}

	pub fn install(self, state: &mut RecoveryState) -> Result<(), serde_json::Error> {
		match self {
			Self::Team {
				team_wait: true,
				team_tasks,
				team_wait_tasks,
			} => {
				state.team_wait = true;
				state.team_tasks = team_wait_tasks.unwrap_or(team_tasks);
			}
			Self::Team { .. } => return Err(serde::de::Error::custom("expected a team wait")),
			Self::Single { task_id } => state.handoff_task = Some(task_id),
		}
		Ok(())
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
			HandoffReceipt::Single { task_id: task },
			HandoffReceipt::Team {
				team_wait: true,
				team_tasks: vec![task],
				team_wait_tasks: None,
			},
		] {
			let receipt: HandoffReceipt =
				serde_json::from_value(serde_json::to_value(source).unwrap()).unwrap();
			receipt.install(&mut recovery).unwrap();
			assert_eq!(
				WaitFilter::from_recovery(&recovery).inputs(),
				InputWakeFilter::TeamOrHandoff
			);
		}
		assert_eq!(
			WaitFilter::from_recovery(&recovery),
			WaitFilter::TeamTasks { tasks: vec![task] }
		);
		let wait_task = Uuid::new_v4();
		let receipt_value =
			HandoffReceipt::team_with_wait_tasks([task, wait_task], [wait_task]).output();
		assert_eq!(
			receipt_value["team_tasks"],
			serde_json::json!([task, wait_task])
		);
		assert_eq!(
			receipt_value["team_wait_tasks"],
			serde_json::json!([wait_task])
		);
		serde_json::from_value::<HandoffReceipt>(receipt_value)
			.unwrap()
			.install(&mut recovery)
			.unwrap();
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
