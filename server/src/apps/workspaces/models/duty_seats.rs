//! The Duties the Topology document of a Thread holds (#1659, ADR 0266).
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One entry of a document's `duties` and the Duty that stands for it.
#[model(app_label = "workspaces", table_name = "duty_seats")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DutySeat {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Thread whose document holds it: a Task Card or a planned Task's Thread.
	#[field]
	pub thread_id: Uuid,
	/// That Thread's Task, whose end sends the team's result.
	#[field]
	pub task_id: Uuid,
	/// The Card's Root Task, whose end ends a Duty Seat.
	#[field]
	pub root_task_id: Uuid,
	/// Its id in the document.
	#[field(field_type = "text")]
	pub name: String,
	#[field]
	pub duty_id: Uuid,
	/// It outlives the Thread: only what the Thread waits for ends.
	#[field]
	pub standing: bool,
	/// The standing Duty gets what `task_id` reaches. Once the seat ended, only a Task
	/// that was done by then still owes it.
	#[field]
	pub send_result: bool,
	/// The row of `duty_plan_waits` it registered, if the document waits for it.
	#[field(null = true)]
	pub wait_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	/// The document no longer holds it, or its team was stopped.
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
	/// The scheduler carried out what its end asks for.
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
}
