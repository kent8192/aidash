//! Tenant-owned Duty records (#1011, ADR 0142; from the Schedules of #557).
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "workspaces", table_name = "duties")]
#[derive(Serialize, Deserialize)]
pub struct DutyRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Duty's own Thread (#1008, ADR 0140).
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duties_thread_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	/// The Thread it was registered from; None before #1008.
	#[field(null = true)]
	pub origin_thread_id: Option<Uuid>,
	/// The person every Run of the Duty acts as.
	#[field(field_type = "text")]
	pub requester: String,
	#[field]
	pub credential_id: Uuid,
	#[field(field_type = "text")]
	pub title: String,
	/// What the Duty is for.
	#[field(field_type = "text")]
	pub mission: String,
	/// The checklist its Agent follows on every Task.
	#[field(field_type = "text")]
	pub procedure: String,
	#[field(field_type = "text", null = true)]
	pub goal: Option<String>,
	#[field(field_type = "text", null = true)]
	pub agent_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub agent_version: Option<String>,
	#[field(null = true)]
	pub task_model: Option<Json<aidash_domain::TaskModel>>,
	#[field(null = true)]
	pub playbook: Option<Json<aidash_domain::registry::EntityRef>>,
	/// The named Scratch Space its Tasks work in; None for the Node's default
	/// space (#1274).
	#[field(null = true)]
	pub scratch_space_id: Option<Uuid>,
	#[field(null = true)]
	pub completion_review: Option<bool>,
	/// The time trigger; None for a Duty that wakes only otherwise.
	#[field(null = true)]
	pub trigger: Option<Json<Value>>,
	#[field(field_type = "text", null = true)]
	pub approval_mode: Option<String>,
	#[field]
	pub max_lateness_seconds: i64,
	/// Failed Tasks in a row after which it pauses itself; 0 never does.
	#[field]
	pub pause_after_failures: i32,
	#[field]
	pub anchor: DateTime<Utc>,
	#[field(null = true)]
	pub next_scheduled_at: Option<DateTime<Utc>>,
	/// The next scheduled time plus the Duty's hidden jitter.
	#[field(null = true)]
	pub next_fire_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub halt: Option<String>,
	#[field(null = true)]
	pub halted_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub halt_reason: Option<String>,
	#[field(field_type = "text", null = true)]
	pub successor: Option<String>,
	#[field(default = 0)]
	pub consecutive_failures: i32,
	#[field(null = true)]
	pub created_by_run_id: Option<Uuid>,
	/// The invocation key of the Agent tool call that registered it.
	#[field(field_type = "text", null = true)]
	pub creation_key: Option<String>,
	#[field(default = 0)]
	pub revision: i64,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	/// The Router script, if the Duty has one (#1011 D3).
	#[field(null = true)]
	pub router: Option<Json<Value>>,
	/// The Watcher script and its interval, if the Duty has one.
	#[field(null = true)]
	pub watcher: Option<Json<Value>>,
	/// When the Watcher runs next.
	#[field(null = true)]
	pub watcher_next_at: Option<DateTime<Utc>>,
	/// The Marketplace template version it was installed from, if it was
	/// (#1011 D4).
	#[field(null = true)]
	pub template: Option<Json<Value>>,
	/// The exact Script tool version that is its Router (#1657).
	#[field(field_type = "text", null = true)]
	pub router_tool: Option<String>,
	/// The exact Script tool version its Watcher runs.
	#[field(field_type = "text", null = true)]
	pub watcher_tool: Option<String>,
	/// The exact Script tool versions an inline Router or Watcher may call.
	#[field]
	pub allowed_script_tools: Json<Value>,
	/// The Conductor carries it out, in place of an Agent or a Playbook (#1659).
	#[field(default = false)]
	pub conductor: bool,
	/// The app Placement a person created it from, if they did. It may be gone.
	#[field(null = true)]
	pub app_placement_id: Option<Uuid>,
}

#[model(app_label = "workspaces", table_name = "duty_ticks")]
#[derive(Serialize, Deserialize)]
pub struct DutyTickRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "schedule_ticks_schedule_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub duty: ForeignKeyField<DutyRecord>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_ticks_thread_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[field]
	pub scheduled_at: DateTime<Utc>,
	#[field]
	pub recorded_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	/// The person who clicked "Run now"; None for a scheduled tick.
	#[field(field_type = "text", null = true)]
	pub started_by: Option<String>,
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
	/// Its Task was handed to the Conductor (#1659).
	#[field(default = false)]
	pub conductor: bool,
}

/// A Duty Trigger other than the clock (#1011): a webhook, another Duty's
/// Task ending, or an event from another Node (#1013).
#[model(app_label = "workspaces", table_name = "duty_triggers")]
#[derive(Serialize, Deserialize)]
pub struct DutyTriggerRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_triggers_thread_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_triggers_duty_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub duty: ForeignKeyField<DutyRecord>,
	/// `webhook`, `duty_completed`, `node_event`, `topic` or `data_change`.
	#[field(field_type = "text")]
	pub kind: String,
	/// The Duty whose Tasks ending wakes this one, for `duty_completed`.
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_triggers_source_fkey",
		db_index = false,
		null = true,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub source_duty: ForeignKeyField<DutyRecord>,
	/// The only Node a `node_event` trigger takes events from, if one is
	/// named (#1013).
	#[field(null = true, field_type = "text")]
	pub from_node: Option<String>,
	/// The Tenant Node a `topic` or `data_change` trigger subscribes to (#1656, #1655).
	#[field(null = true, field_type = "text")]
	pub node: Option<String>,
	/// The topic name a `topic` trigger subscribes to (#1656).
	#[field(null = true, field_type = "text")]
	pub topic: Option<String>,
	/// The collection name a `data_change` trigger subscribes to (#1655).
	#[field(null = true, field_type = "text")]
	pub collection_name: Option<String>,
	/// Optional serialized `FilterExpr` evaluated against a changed record on delivery (#1655).
	#[field(null = true)]
	pub filter_json: Option<Json<Value>>,
	/// `skip`, `all` or `latest_per_key` (#1656).
	#[field(field_type = "text")]
	pub while_busy: String,
	/// Whether events caused by this Duty's own Tasks wake this Duty (#1656).
	#[field]
	pub allow_own_events: bool,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub created_by: String,
	/// Numeric Secret Manager version published for a managed webhook.
	#[field(field_type = "text", null = true)]
	pub webhook_secret_version: Option<String>,
}

/// One event a Duty received (#1011). Its payload is data of the Duty's
/// Thread and goes with the Duty.
#[model(app_label = "workspaces", table_name = "duty_events")]
#[derive(Serialize, Deserialize)]
pub struct DutyEventRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_events_thread_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_events_duty_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub duty: ForeignKeyField<DutyRecord>,
	#[field]
	pub trigger_id: Uuid,
	#[field]
	pub received_at: DateTime<Utc>,
	#[field]
	pub seq: i64,
	#[field(field_type = "text")]
	pub source: String,
	#[field(null = true, field_type = "text")]
	pub topic: Option<String>,
	#[field(null = true, field_type = "text")]
	pub event_key: Option<String>,
	#[field]
	pub event_id: Uuid,
	#[field(null = true)]
	pub cause_task_id: Option<Uuid>,
	#[field(null = true)]
	pub cause_duty_id: Option<Uuid>,
	#[field]
	pub chain_depth: i32,
	#[field(null = true)]
	pub redelivered_from: Option<Uuid>,
	#[field]
	pub attempts: i32,
	#[field(null = true)]
	pub next_retry_at: Option<DateTime<Utc>>,
	#[field]
	pub payload: Json<Value>,
	#[field]
	pub payload_bytes: i64,
	#[field]
	pub payload_visible: bool,
	/// `pending`, `superseded`, `filtered`, `started`, `delivered`, `skipped`,
	/// `failed`, or with a Router `routing`, `dropped` or `acted`.
	#[field(field_type = "text")]
	pub outcome: String,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	/// The Run a delivered event woke.
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	/// What the Duty's Router decided about it (#1011 D3).
	#[field(null = true)]
	pub router: Option<Json<Value>>,
	/// When it started its Task or was delivered to it. Events do not reach a Task
	/// in the order of `seq`: results are routed first (#1659).
	#[field(null = true)]
	pub delivered_at: Option<DateTime<Utc>>,
	/// When it was offered to the plans that wait for one of the Duty's events. A wait
	/// that was still being written then takes it later (#1659).
	#[field(null = true)]
	pub observed_at: Option<DateTime<Utc>>,
}

/// A Task's booking of the next event of a trigger (#1011): the event wakes
/// that Task's Run instead of starting a new Task.
#[model(app_label = "workspaces", table_name = "duty_bookings")]
#[derive(Serialize, Deserialize)]
pub struct DutyBookingRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_bookings_thread_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub thread: ForeignKeyField<crate::apps::workspaces::models::Thread>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_bookings_trigger_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub trigger: ForeignKeyField<DutyTriggerRecord>,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// One saved version of a Duty's Router or Watcher, with who saved it and
/// when (#1011 D3). Keyed on the Duty and deleted with it.
#[model(app_label = "workspaces", table_name = "duty_script_versions")]
#[derive(Serialize, Deserialize)]
pub struct DutyScriptVersionRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_script_versions_duty_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub duty: ForeignKeyField<DutyRecord>,
	/// `router` or `watcher`.
	#[field(field_type = "text")]
	pub role: String,
	/// `python`, `shell` or `typescript`. None when it named a Script tool.
	#[field(field_type = "text", null = true)]
	pub language: Option<String>,
	#[field(field_type = "text", null = true)]
	pub source: Option<String>,
	/// A Watcher's interval when this version was saved.
	#[field(null = true)]
	pub every_seconds: Option<i64>,
	#[field(field_type = "text")]
	pub author: String,
	#[field]
	pub created_at: DateTime<Utc>,
	/// The exact Script tool version it named, in place of code (#1657).
	#[field(field_type = "text", null = true)]
	pub tool: Option<String>,
}

/// A Task a Duty started to run its Router or Watcher without a model
/// (#1011 D3): the frozen script, what it reads on stdin, and whether the
/// Duty has applied its outcome. Keyed on the Task.
#[model(app_label = "workspaces", table_name = "duty_script_runs")]
#[derive(Serialize, Deserialize)]
pub struct DutyScriptRunRecord {
	#[field(primary_key = true)]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "duty_script_runs_duty_fkey",
		db_index = false,
		on_delete = Cascade,
		on_update = Restrict
	)]
	pub duty: ForeignKeyField<DutyRecord>,
	/// `router` or `watcher`.
	#[field(field_type = "text")]
	pub role: String,
	/// The event a Router decides about.
	#[field(null = true)]
	pub event_id: Option<Uuid>,
	/// None when the Task runs a Script tool: its invocation holds the input.
	#[field(field_type = "text", null = true)]
	pub language: Option<String>,
	#[field(field_type = "text", null = true)]
	pub source: Option<String>,
	#[field(field_type = "text", null = true)]
	pub stdin: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	/// When the Duty applied what the script decided or reported.
	#[field(null = true)]
	pub settled_at: Option<DateTime<Utc>>,
	/// The exact Script tool version it runs, in place of code (#1657).
	#[field(field_type = "text", null = true)]
	pub tool: Option<String>,
}

/// A scheduled future event keyed per `(tenant, node, topic, event_key)` (#1656).
#[model(app_label = "workspaces", table_name = "duty_delayed_events")]
#[derive(Serialize, Deserialize)]
pub struct DutyDelayedEventRecord {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub topic: String,
	#[field(field_type = "text")]
	pub event_key: String,
	#[field]
	pub event_id: Uuid,
	#[field]
	pub payload: Json<Value>,
	#[field]
	pub payload_bytes: i64,
	#[field]
	pub deliver_at: DateTime<Utc>,
	#[field(null = true)]
	pub cause_task_id: Option<Uuid>,
	#[field(null = true)]
	pub cause_duty_id: Option<Uuid>,
	#[field]
	pub chain_depth: i32,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
