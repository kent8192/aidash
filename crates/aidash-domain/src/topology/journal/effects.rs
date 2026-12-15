use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Side effect emitted by [`super::decide`] for the server effect applier to
/// execute in the same database transaction or track for confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
	/// Transition a non-terminal Item Task to `CANCELLED` via `store.transition_item_task_in`.
	CancelItemTask { task: Uuid },
	/// Transition a non-terminal Item Task to `FAILED` via `store.transition_item_task_in`.
	FailItemTask { task: Uuid },
	/// Transition a non-terminal Participant Task (team member or item participant) to `CANCELLED`
	/// via `store.transition_item_task_in`.
	CancelParticipantTask { task: Uuid },
	/// Request cancellation of a live Run (`RunControlAction::Cancel`) via `store.control_in`.
	CancelRun { run: Uuid },
	/// Request cancellation/stop of a remote Node Task (also recorded in `State::ends_unconfirmed`).
	RequestNodeStop { task: Uuid },
}
