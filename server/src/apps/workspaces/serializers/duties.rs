//! Duty request and response contracts (#1011, from the Schedules of #557).
use aidash_application::duties::Detail;
use aidash_domain::{
	approval_rules::ApprovalMode,
	duties::{
		Duty, Halt, Tick, Trigger,
		scripts::{Script, Version, Watcher},
		templates::Source as TemplateSource,
	},
	registry::EntityRef,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A Duty as its list and page show it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DutyView {
	pub id: Uuid,
	/// The registration Thread for access and history. Each invocation opens a separate Card.
	pub thread_id: Uuid,
	/// Its own Thread was deleted: its Requester's next edit or resume opens
	/// a new one, without the old Thread's memory (#991, ADR 0145).
	pub thread_deleted: bool,
	/// Created by a Topology document (a Duty Seat); ends with its Thread and
	/// cannot be chosen as a standing Duty (#1659, ADR 0266).
	pub document_seat: bool,
	/// The Thread it was registered from; None for a Duty from before #1008.
	pub origin_thread_id: Option<Uuid>,
	/// The person every Run of the Duty acts as.
	pub requester: String,
	/// The viewer is its Requester.
	pub mine: bool,
	pub title: String,
	/// What the Duty is for.
	pub mission: String,
	/// The checklist its Agent follows on every Task.
	pub procedure: String,
	pub goal: Option<String>,
	pub agent: Option<EntityRef>,
	pub playbook: Option<EntityRef>,
	/// The Conductor carries it out, in place of an Agent or a Playbook (#1659).
	pub conductor: bool,
	pub task_model: Option<aidash_domain::TaskModel>,
	/// When it wakes by the clock, if it does.
	pub trigger: Option<Trigger>,
	/// None follows the Requester's own default mode.
	pub approval_mode: Option<ApprovalMode>,
	pub max_lateness_seconds: i64,
	/// Failed Tasks in a row after which it pauses itself; 0 never does.
	pub pause_after_failures: i32,
	/// The script that decides what each event no Task booked does (#1011).
	pub router: Option<Script>,
	/// The script that polls an outside service on its own interval.
	pub watcher: Option<Watcher>,
	/// The exact Script tool version that is its Router (#1657).
	pub router_tool: Option<String>,
	/// The exact Script tool version its Watcher runs.
	pub watcher_tool: Option<String>,
	/// The exact Script tool versions its inline scripts may call.
	pub allowed_script_tools: Vec<String>,
	/// The named Scratch Space its Tasks work in; None for the Node's default
	/// space (#1274).
	pub scratch_space_id: Option<Uuid>,
	/// Optional override for Completion Review on Cards started by this Duty
	/// (ADR 0271). None inherits the Scratch Space setting.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub completion_review: Option<bool>,
	/// When the Watcher runs next.
	pub watcher_next_at: Option<DateTime<Utc>>,
	/// `active`, `paused` or `stopped`.
	pub status: String,
	pub halt: Option<Halt>,
	pub halted_at: Option<DateTime<Utc>>,
	/// Why it stopped, in words, when the halt alone does not say it all.
	pub halt_reason: Option<String>,
	pub successor: Option<String>,
	/// The next scheduled time; the viewer's time zone renders it.
	pub next_scheduled_at: Option<DateTime<Utc>>,
	pub consecutive_failures: i32,
	/// The Run whose Agent registered it, if an Agent did.
	pub created_by_run_id: Option<Uuid>,
	/// The Marketplace template version it was installed from (#1011 D4).
	pub template: Option<TemplateSource>,
	pub revision: i64,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	/// What the viewer may do with it.
	pub may_edit: bool,
	/// Pause and delete: its Requester or a holder of `duty.administer`.
	pub may_manage: bool,
	/// Resume it: its Requester.
	pub may_resume: bool,
	/// Take it over: the successor named for a Duty whose Requester left
	/// (ADR 0145).
	pub may_take_over: bool,
}

impl DutyView {
	pub fn new(duty: Duty, viewer: &str, administers: bool) -> Self {
		use aidash_domain::duties::{Actor, Change, permit};
		let actor = Actor {
			subject: viewer,
			administers,
		};
		let may = |change| permit(actor, duty.standing(), change).is_ok();
		let (may_edit, may_manage) = (may(Change::Edit), may(Change::Pause));
		let (may_resume, may_take_over) = (may(Change::Resume), may(Change::TakeOver));
		let status = duty.status().to_owned();
		let definition = duty.definition;
		Self {
			id: duty.id,
			thread_id: duty.thread_id,
			thread_deleted: false,
			document_seat: false,
			origin_thread_id: duty.origin_thread_id,
			mine: duty.requester == viewer,
			requester: duty.requester,
			title: definition.title,
			mission: definition.mission,
			procedure: definition.procedure,
			goal: definition.goal,
			agent: definition.agent,
			playbook: definition.playbook,
			conductor: definition.conductor,
			task_model: definition.task_model,
			trigger: definition.trigger,
			approval_mode: definition.approval_mode,
			max_lateness_seconds: definition.max_lateness_seconds,
			pause_after_failures: definition.pause_after_failures,
			router: definition.router,
			watcher: definition.watcher,
			router_tool: definition.router_tool,
			watcher_tool: definition.watcher_tool,
			allowed_script_tools: definition.allowed_script_tools,
			scratch_space_id: definition.scratch_space_id,
			completion_review: definition.completion_review,
			watcher_next_at: duty.watcher_next_at,
			status,
			halt: duty.halt,
			halted_at: duty.halted_at,
			halt_reason: duty.halt_reason,
			successor: duty.successor,
			next_scheduled_at: duty.next_scheduled_at,
			consecutive_failures: duty.consecutive_failures,
			created_by_run_id: duty.created_by_run_id,
			template: duty.template.as_ref().map(TemplateSource::shown),
			revision: duty.revision,
			created_at: duty.created_at,
			updated_at: duty.updated_at,
			may_edit,
			may_manage,
			may_resume,
			may_take_over,
		}
	}

	/// Marks whether its own Thread is among the deleted ones.
	pub fn with_deleted(mut self, deleted: &std::collections::HashSet<Uuid>) -> Self {
		self.thread_deleted = deleted.contains(&self.thread_id);
		self
	}

	/// Marks whether a Topology document created this Duty (a Duty Seat).
	pub fn with_document_seats(mut self, seats: &std::collections::HashSet<Uuid>) -> Self {
		self.document_seat = seats.contains(&self.id);
		self
	}
}

/// A Duty with its history and what the viewer may do.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DetailView {
	pub duty: DutyView,
	/// Started, skipped (with the reason) and failed ticks, newest first.
	pub ticks: Vec<Tick>,
	/// A newer version of its Agent the Requester could move it to.
	pub newer_agent_version: Option<String>,
	/// A later version of the template it was installed from that the viewer
	/// may install, which its Requester may move it to (#1011 D4). Never
	/// applied by itself.
	pub template_update: Option<TemplateSource>,
	/// Saved versions of its Router and Watcher with their authors, newest
	/// first (#1011).
	pub script_versions: Vec<Version>,
	/// Pending events currently waiting in this Duty's durable intake (#1656).
	pub waiting_count: u64,
	/// When the oldest currently pending event was received, if any (#1656).
	pub oldest_waiting_at: Option<DateTime<Utc>>,
	pub may_edit: bool,
	pub may_administer: bool,
}

impl DetailView {
	pub fn new(
		detail: Detail,
		viewer: &str,
		script_versions: Vec<Version>,
		template_update: Option<TemplateSource>,
	) -> Self {
		Self {
			duty: DutyView::new(detail.duty, viewer, detail.may_administer),
			ticks: detail.ticks,
			newer_agent_version: detail.newer_agent_version,
			template_update,
			script_versions,
			waiting_count: 0,
			oldest_waiting_at: None,
			may_edit: detail.may_edit,
			may_administer: detail.may_administer,
		}
	}

	pub fn with_waiting(mut self, (count, oldest): (u64, Option<DateTime<Utc>>)) -> Self {
		self.waiting_count = count;
		self.oldest_waiting_at = oldest;
		self
	}
}

/// A Duty that stopped without anyone choosing it (#557 decision 25).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DutyNotice {
	pub id: Uuid,
	pub thread_id: Uuid,
	pub title: String,
	pub requester: String,
	pub halt: Halt,
	pub halted_at: Option<DateTime<Utc>>,
	pub halt_reason: Option<String>,
	pub successor: Option<String>,
}

impl DutyNotice {
	pub fn of(duty: &Duty) -> Self {
		Self {
			id: duty.id,
			thread_id: duty.thread_id,
			title: duty.definition.title.clone(),
			requester: duty.requester.clone(),
			halt: duty.halt.unwrap_or(Halt::Paused),
			halted_at: duty.halted_at,
			halt_reason: duty.halt_reason.clone(),
			successor: duty.successor.clone(),
		}
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct NoticesView {
	pub stopped: Vec<DutyNotice>,
	/// Tasks the viewer's Duties started in the last week. The bell shows
	/// their completion without a toast (#557 decision 26).
	pub scheduled_tasks: Vec<Uuid>,
}

/// Which Duties `GET /api/duties` lists.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ListScope {
	/// The viewer's own Duties.
	#[default]
	Mine,
	/// Every Duty of the Tenant, for holders of `duty.administer`.
	Tenant,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DutyListQuery {
	#[serde(default)]
	pub scope: ListScope,
}

/// Optional sequence cursor for paging older Duty events (#1656).
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DutyEventsQuery {
	#[serde(default)]
	pub before_seq: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuccessorInput {
	/// The person who may take the Duty over as their own.
	pub subject: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct RunNowView {
	/// The Root Task started by this request.
	pub task_id: Uuid,
	/// The new Card's Thread. The Duty retains its registration Thread.
	pub thread_id: Uuid,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DeletedView {
	pub deleted: Uuid,
}

/// An event another Node sends to a `node_event` Duty Trigger (#1013).
/// The sender is the Node its Federation token proves, never a field here.
#[derive(Debug, Clone, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeEventInput {
	pub trigger_id: Uuid,
	/// The event, JSON of at most 256 KiB, which the Duty reads as data.
	#[serde(default)]
	pub payload: serde_json::Value,
	/// The Duty Task chain the sending Run belongs to (#1656 decision 9). Only
	/// a sender of the receiving Tenant names one; another Tenant's is ignored.
	#[serde(default)]
	pub cause: Option<NodeEventCause>,
}

/// Where a `duty_notify` event came from in a chain of Duty Tasks, so the
/// receiver applies the loop guard: no events from a Duty's own Tasks unless
/// its trigger opts in, and none past depth 8 (#1656 decision 9).
#[derive(Debug, Clone, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeEventCause {
	#[serde(default)]
	pub cause_task_id: Option<Uuid>,
	#[serde(default)]
	pub cause_duty_id: Option<Uuid>,
	pub chain_depth: i32,
}

/// What a webhook request did (#1011).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DutyEventReceipt {
	pub event_id: Uuid,
	pub outcome: aidash_domain::duties::events::EventOutcome,
}
