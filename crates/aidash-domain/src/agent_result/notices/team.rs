//! What Aidash says to the Participants of a team.

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::conductor_request::ItemScope;
use crate::topology::journal::SendHold;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

/// Words a variant does not hold follow it as [`NoticeText::Words`](super::NoticeText).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamNotice {
	SeatAssigned {
		participant: String,
		document: String,
	},
	TopologyRevised {
		revision: u64,
		document: String,
	},
	/// The seat's Playbook instruction follows.
	PlaybookInstruction {
		seat: String,
	},
	ConfirmedInput {
		message: Uuid,
		/// Each attachment's ID and SHA-256.
		attachments: Vec<(Uuid, String)>,
	},
	ResultConfirmed {
		participant: String,
		name: String,
		thread: Uuid,
		message: Uuid,
	},
	NodeResultVersion {
		message: Uuid,
	},
	/// The post follows.
	BoardNote {
		from: String,
		/// The Thread written to, when it is not the reader's board.
		thread: Option<String>,
	},
	/// An answer relayed to a Thread. The answer follows.
	AnswerRelayed {
		from: String,
		run: Uuid,
	},
	WaitCycle {
		cycle: Vec<String>,
	},
	AskDeadlock {
		from: String,
		to: String,
		thread: String,
		cycle: Option<String>,
	},
	RoundCeiling {
		thread: String,
		from: String,
		to: String,
		ceiling: u64,
	},
	/// The reason follows.
	PlanProposed {
		proposal: String,
		from: String,
	},
	/// The reason follows.
	TopologyRequested {
		message: String,
		from: String,
		item: Option<ItemScope>,
	},
	/// The question follows.
	ConductorAsked {
		request_id: String,
		from: String,
		item: Option<ItemScope>,
	},
	JudgmentHold {
		queue: String,
		item: String,
		error: String,
	},
	SendHold(SendHold),
	/// Labels the Ask that held work belongs to.
	AskRequest {
		request_id: String,
	},
	/// Labels a result, for `queue_delivery_decide`.
	ResultReference {
		delivery: Uuid,
	},
	/// The instruction or reason of the Migration follows, with the work it held before.
	MigrationHandoff {
		migration: String,
		units: Vec<String>,
	},
	/// The reason follows.
	WorkRetired {
		piece: String,
	},
	TaskOrphaned {
		task: Uuid,
		holder: String,
	},
	/// Work of an earlier Topology whose text was already delivered.
	DeliveredEarlier,
	HostReturned {
		message: Uuid,
	},
	DriveArchiveNeedsAttention {
		job: Uuid,
	},
	/// The open interventions follow.
	InterventionsOpen,
	/// The question's prompt follows.
	NodeQuestion {
		task: Uuid,
		grant: Uuid,
		request: Uuid,
		reply_tool: ReplyTool,
	},
	/// A Task Plan Replace tainted delivered work.
	PlanReplaceTainted {
		count: usize,
	},
	/// A person asked for a correction, so delivered work is tainted.
	CorrectionTaint {
		/// The Task of this Root, where its Conductor may read it.
		task: Option<Uuid>,
		deliverables: Vec<String>,
	},
	PlaybookSaveRequested,
	/// The files exchanged with a message, which it ends with.
	ThreadAttachments {
		files: Vec<ExchangedFile>,
	},
	PlanTaskFinished {
		name: String,
	},
	/// The team placed directly on the Card settled.
	RootTeamFinished,
	/// A wait for a Task Pod that cannot end by itself. The reason is quoted.
	PodCapacityStuck {
		task: Uuid,
		reason: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangedFile {
	pub filename: String,
	pub attachment: Uuid,
	pub sha256: String,
	pub bytes: i64,
}

/// The tool that answers a question from another Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyTool {
	WorkHandoff,
	WorkReturn,
}

impl Notify for TeamNotice {
	fn notice(&self) -> AgentNotice {
		let about = |code, message, fields| AgentNotice::new(code, message).quoting(named(fields));
		match self {
			Self::SeatAssigned {
				participant,
				document,
			} => about(
				agent_code!("seat_assigned"),
				statement!(
					"This Run holds the Participant seat named here. The tool ask sends a declared question, pass hands work on, and work_return answers. The Topology of the team is quoted here."
				),
				json!({"participant_id": participant}),
			)
			.quoting(Quote::new(QuoteAuthor::Unrecorded, document)),
			Self::TopologyRevised { revision, document } => AgentNotice::new(
				agent_code!("topology_revised"),
				statement!(
					"The team changed to revision {revision}. The current Topology is quoted here.",
					revision = *revision
				),
			)
			.quoting(Quote::new(QuoteAuthor::Unrecorded, document)),
			Self::PlaybookInstruction { seat } => about(
				agent_code!("playbook_instruction"),
				statement!("The Playbook instruction of this seat follows this notice."),
				json!({"seat": seat}),
			),
			Self::ConfirmedInput {
				message,
				attachments,
			} => about(
				agent_code!("confirmed_input"),
				statement!(
					"Message {message} is a confirmed input of this work. Its attachments are listed here.",
					message = *message
				),
				json!({"attachments": attachments
					.iter()
					.map(|(id, sha256)| json!({"attachment": id, "sha256": sha256}))
					.collect::<Vec<_>>()}),
			),
			Self::ResultConfirmed {
				participant,
				name,
				thread,
				message,
			} => about(
				agent_code!("result_confirmed"),
				statement!(
					"An Exit Point confirmed a result as Message {message} of Thread {thread}.",
					message = *message,
					thread = *thread
				),
				json!({"participant": participant, "result": name}),
			),
			Self::NodeResultVersion { message } => AgentNotice::new(
				agent_code!("node_result_version"),
				statement!(
					"The result from the other Node is Message {message}.",
					message = *message
				),
			),
			Self::BoardNote { from, thread } => about(
				agent_code!("board_note"),
				statement!("A post on a board this seat reads follows this notice."),
				json!({"from": from, "thread": thread}),
			),
			Self::AnswerRelayed { from, run } => about(
				agent_code!("answer_relayed"),
				statement!(
					"Aidash relays the answer of the Run {run}, which follows this notice.",
					run = *run
				),
				json!({"from": from}),
			),
			Self::WaitCycle { cycle } => about(
				agent_code!("wait_cycle"),
				statement!("The current work waits in a cycle, named here in order."),
				json!({"cycle": cycle}),
			),
			Self::AskDeadlock {
				from,
				to,
				thread,
				cycle,
			} => about(
				agent_code!("ask_would_deadlock"),
				statement!("An ask would deadlock with outstanding work, so it was not sent."),
				json!({"from": from, "to": to, "thread": thread, "cycle": cycle}),
			),
			Self::RoundCeiling {
				thread,
				from,
				to,
				ceiling,
			} => about(
				agent_code!("round_limit_reached"),
				statement!(
					"A loop stopped at the Tenant round limit of {ceiling}. Its break path is still open.",
					ceiling = *ceiling
				),
				json!({"thread": thread, "from": from, "to": to}),
			),
			Self::PlanProposed { proposal, from } => about(
				agent_code!("task_plan_proposed"),
				statement!(
					"A legacy Task Plan proposal has no Conductor Request ID. Adopt it with task_plan_apply or reject it with task_plan_reject. Use the proposal field and follow the tool schema. Do not use request_reply or resolves."
				),
				json!({"proposal": proposal, "from": from}),
			),
			Self::TopologyRequested {
				message,
				from,
				item,
			} => about(
				agent_code!("topology_requested"),
				if item.is_some() {
					statement!(
						"This legacy Work Queue notice opened no Conductor Request. Do not use request_reply or resolves. A topology_apply change affects later items. This item keeps its pinned Topology. There is no direct reply to its Participant."
					)
				} else {
					statement!(
						"This legacy notice opened no Conductor Request. Do not use request_reply or resolves. For a warranted change, use topology_apply with the message ID as request. Otherwise there is no direct reply. A new work_handoff reaches only Entry Points."
					)
				},
				json!({"message": message, "from": from, "item": item}),
			),
			Self::ConductorAsked {
				request_id,
				from,
				item,
			} => about(
				agent_code!("conductor_asked"),
				statement!("A Participant asked the Conductor. The question follows this notice."),
				json!({"request_id": request_id, "from": from, "item": item}),
			),
			Self::JudgmentHold { queue, item, error } => about(
				agent_code!("judgment_hold"),
				statement!(
					"A Work Queue item is held because judging it failed. The failure is quoted here."
				),
				json!({"queue": queue, "item": item}),
			)
			.quoting(Quote::new(QuoteAuthor::Service, error)),
			Self::SendHold(hold) => about(
				agent_code!("send_hold"),
				statement!(
					"Send Hold {hold} stops the sends of a Participant. Replacing the Participant or stopping the Task ends it.",
					hold = hold.id
				),
				json!({"participant": hold.participant, "item": hold.item}),
			)
			.quoting(Quote::new(QuoteAuthor::Node, hold.reason.to_string())),
			Self::AskRequest { request_id } => about(
				agent_code!("ask_request"),
				statement!(
					"The work that follows is an Ask. work_return takes its identifier as request_id."
				),
				json!({"request_id": request_id}),
			),
			Self::ResultReference { delivery } => AgentNotice::new(
				agent_code!("result_reference"),
				statement!(
					"The result that follows has delivery_ref {delivery}.",
					delivery = *delivery
				),
			),
			Self::MigrationHandoff { migration, units } => about(
				agent_code!("work_migrated"),
				statement!(
					"This work was handed over by a Migration. What the Migration says, and the earlier work, follow this notice."
				),
				json!({"migration": migration, "assigned_units": units}),
			),
			Self::WorkRetired { piece } => about(
				agent_code!("work_retired"),
				statement!("A Migration retired a piece of work. Its reason follows this notice."),
				json!({"piece": piece}),
			),
			Self::TaskOrphaned { task, holder } => about(
				agent_code!("task_orphaned"),
				statement!(
					"Task {task} was stopped because its holder ended while holding work.",
					task = *task
				),
				json!({"holder": holder}),
			),
			Self::DeliveredEarlier => AgentNotice::new(
				agent_code!("delivered_earlier"),
				statement!("This work was delivered earlier and has no text to repeat."),
			),
			// The pinned Conductor guide quotes this sentence and `returned_by`.
			Self::HostReturned { message } => about(
				agent_code!("host_returned"),
				statement!(
					"Ended without work_return; the host returned its last message. It is Message {message}.",
					message = *message
				),
				json!({"returned_by": "host", "completion_message_id": message}),
			),
			Self::DriveArchiveNeedsAttention { job } => AgentNotice::new(
				agent_code!("drive_archive_needs_attention"),
				statement!(
					"Node Drive archive {job} needs attention. The original Thread Attachments remain available.",
					job = *job
				),
			),
			Self::InterventionsOpen => AgentNotice::new(
				agent_code!("interventions_open"),
				statement!(
					"Interventions are open and listed after this notice. task_plan_read shows the affected Participants."
				),
			),
			Self::NodeQuestion {
				task,
				grant,
				request,
				reply_tool,
			} => about(
				agent_code!("node_question"),
				match reply_tool {
					ReplyTool::WorkHandoff => statement!(
						"Another Node asked about Task {task}. work_handoff answers it, taking the question object named here as its question argument. The question follows this notice.",
						task = *task
					),
					ReplyTool::WorkReturn => statement!(
						"Another Node asked about Task {task}. work_return answers it, taking the question object named here as its question argument. The question follows this notice.",
						task = *task
					),
				},
				json!({"question": {"task": task, "grant": grant, "request": request}}),
			),
			Self::PlanReplaceTainted { count } => AgentNotice::new(
				agent_code!("plan_replace_tainted"),
				statement!(
					"A Task Plan Replace raised {count} confirmed Deliverable Taints. Unstarted consumers are held; running Tasks continue.",
					count = *count
				),
			),
			Self::CorrectionTaint { task, deliverables } => about(
				agent_code!("correction_taint"),
				statement!(
					"A person asked for a correction, so the Deliverables named here are tainted. Unstarted consumers, their reuse and the Conductor's completion are held until each is replaced or the taint is waived; running Tasks continue."
				),
				json!({"task": task, "deliverables": deliverables}),
			),
			Self::PlanTaskFinished { name } => about(
				agent_code!("plan_task_finished"),
				statement!("The planned Task named here finished."),
				json!({"task": name}),
			),
			Self::RootTeamFinished => AgentNotice::new(
				agent_code!("root_team_finished"),
				statement!("The team of this Thread finished its work."),
			),
			Self::ThreadAttachments { files } => about(
				agent_code!("thread_attachments"),
				statement!("The Thread Attachments exchanged with this message are listed here."),
				json!({"attachments": files}),
			),
			Self::PlaybookSaveRequested => AgentNotice::new(
				agent_code!("playbook_save_requested"),
				statement!(
					"A person asked to save this Task Plan as a reusable Playbook. One playbook_draft call with generalized text answers the request."
				),
			),
			Self::PodCapacityStuck { task, reason } => AgentNotice::new(
				agent_code!("pod_capacity_stuck"),
				statement!(
					"The wait of Task {task} for a Task Pod cannot resolve by itself, for the reason quoted here.",
					task = *task
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, reason)),
		}
	}
}
