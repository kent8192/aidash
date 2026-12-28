//! What Aidash says about Work Queues and Deliverables.

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use super::NoticeText;
use crate::lost_call::ConfirmedOutcome;
use crate::topology::work_queue::delivery::{DecisionState, Reason};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Why a Pilot Gate needs a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PilotCause {
	RepairBudgetExhausted { samples: u32 },
	Unverifiable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciledCall {
	Happened,
	DidNotHappen,
	/// The person gave the call's result.
	Result,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueNotice {
	/// The Goal criteria follow.
	ItemStarted {
		queue: String,
		item: String,
		output_folder: String,
	},
	/// The wave's manifest follows.
	WaveSettled {
		queue: String,
		wave: String,
	},
	/// The reason the deciding Run chose follows, when it gave one:
	/// [`QueueNotice::with_reason`].
	Decision {
		queue: String,
		wave: String,
		item: String,
		recipient: String,
		state: DecisionState,
		version: u64,
		plan_change_required: bool,
	},
	DeliveryBlocked {
		queue: String,
		item: Option<String>,
		recipient: Option<String>,
		blocker: String,
	},
	PilotStatus {
		queue: String,
		item: String,
		status: String,
		detail: String,
	},
	PilotIntervention {
		queue: String,
		team: Uuid,
		epoch: u64,
		cause: PilotCause,
		last_failure: Option<String>,
	},
	ExpertEnded {
		/// The Card, queue, item, seat, request, asker, Thread and ended Run.
		fields: Value,
		state: String,
	},
	ExpertIntervention {
		fields: Value,
		state: String,
	},
	CollectorIntervention {
		fields: Value,
	},
	ExpertRedeliveryRefused {
		fields: Value,
		why: String,
	},
	ExternalReplyOwed {
		queue: String,
		item: String,
		asker: String,
		thread: String,
		request_id: String,
		seat: String,
	},
	IndependentReading {
		/// The page selectors.
		pages: Value,
	},
	/// A committed page was read in an older version.
	PageReadingWithdrawn,
	/// The judge's finding follows.
	JudgeIntervention {
		/// `queue`, `item_id`, `task_id`, `attempt`, `generation`, `logical_id` and `receipt_key`.
		fields: Value,
	},
	/// The reason follows.
	JudgmentOutcomeUnknown {
		queue: String,
		item: String,
		generation: u64,
		attempt: String,
	},
	TaintHold {
		queue: String,
		item: String,
		taint: Uuid,
	},
	TaintDisputed {
		task_title: String,
		inputs: String,
		dispute: Uuid,
		reason: String,
	},
	MigrationSuccessor {
		revision: i64,
		migration: String,
		attempt: u32,
	},
	/// The Migration is the Conductor's answer to these requests.
	MigrationAnswered {
		requests: Vec<String>,
	},
	LostCallUnrecorded {
		seat: String,
		tool: String,
		key: String,
	},
	LostCallReconciled {
		seat: String,
		tool: String,
		key: String,
		outcome: ReconciledCall,
		/// The person's note or result.
		said: Option<String>,
	},
	/// The request's text follows.
	AskedConductor {
		request: String,
	},
	/// Deliveries whose state a check changed.
	DeliveryUpdates {
		updates: Vec<DeliveryUpdate>,
	},
	/// A person decided a Pilot Gate. The reason follows.
	PilotDecided {
		queue: String,
		by: String,
		exit: String,
	},
	/// The check that rejected the evidence follows.
	ItemEvidenceRejected {
		queue: String,
		item: String,
	},
	/// The reason follows.
	ItemWithoutResult {
		queue: String,
		item: String,
		wave: Option<String>,
		pilot: bool,
	},
	/// The error follows.
	ItemNotSettled {
		queue: String,
		item: String,
	},
	/// The reason follows.
	ProfileHold {
		queue: String,
		item: String,
		profile: String,
	},
	/// The reason follows.
	RecoveryNeeded {
		queue: String,
		item: String,
	},
	/// The hold's reason and the failed items follow.
	BreakerHold {
		queue: String,
		resume: BreakerResume,
	},
	/// What holds for the Task of a queue item, after the Task's own text.
	ItemTaskTerms,
	/// The Run takes over the seat of an ended one.
	ReplacementRun,
	/// Whether this participant's pass chooses a loop.
	LoopChoice {
		closes: bool,
	},
	/// A result is held until this participant's pass chooses a loop.
	LoopChoiceOwed,
	RetryAttempt {
		attempt: u32,
		participant: String,
		queue: String,
		item: String,
		reason: String,
	},
	/// The Task of an External Agent seat names no work; its inputs do.
	WorkArrivesAsInputs,
}

/// Why a check blocked a delivery: Aidash's own finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockCause {
	RecipientEnded,
	RequiredReplyAbsent,
	DeliveryHoldUnresolvable,
	AcceptanceWaitExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
	VerificationAvailable,
}

/// One change a check found. It holds names, ids and Aidash's codes only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeliveryUpdate {
	Verification {
		delivery_ref: Uuid,
		status: UpdateStatus,
		version: u64,
	},
	Blocked {
		queue: String,
		wave: String,
		item_id: String,
		recipient: String,
		plan_change_required: bool,
		reason: BlockCause,
	},
}

/// Who may resume a queue in a Breaker Hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerResume {
	Conductor {
		left: u32,
	},
	/// The Conductor has used its resumes.
	ResumesUsed,
	/// This Conductor was never able to resume a queue.
	NotPermitted,
}

impl QueueNotice {
	/// What tells a reader of a delivery decision: this notice, then the reason
	/// as the words of the Run that decided.
	pub fn with_reason(self, reason: Option<Reason>) -> Vec<NoticeText> {
		let reason = reason.map(|reason| NoticeText::agent(reason.as_str()));
		std::iter::once(NoticeText::from(self))
			.chain(reason)
			.collect()
	}

	pub fn lost_call(seat: &str, tool: &str, key: &str, outcome: &ConfirmedOutcome) -> Self {
		let (outcome, said) = match outcome {
			ConfirmedOutcome::Happened { note } => (ReconciledCall::Happened, note.clone()),
			ConfirmedOutcome::DidNotHappen { note } => (ReconciledCall::DidNotHappen, note.clone()),
			ConfirmedOutcome::Result(result) => (ReconciledCall::Result, Some(result.to_string())),
		};
		Self::LostCallReconciled {
			seat: seat.to_owned(),
			tool: tool.to_owned(),
			key: key.to_owned(),
			outcome,
			said,
		}
	}
}

impl Notify for QueueNotice {
	fn notice(&self) -> AgentNotice {
		let about = |code, message, fields| AgentNotice::new(code, message).quoting(named(fields));
		match self {
			Self::ItemStarted {
				queue,
				item,
				output_folder,
			} => about(
				agent_code!("work_queue_item_started"),
				statement!("This work is a Work Queue item. Its Goal criteria follow this notice."),
				json!({"queue": queue, "item_id": item, "item_output_folder": output_folder}),
			),
			Self::WaveSettled { queue, wave } => about(
				agent_code!("work_queue_wave_settled"),
				statement!("A Work Queue wave settled. Its manifest follows this notice."),
				json!({"queue": queue, "wave": wave}),
			),
			Self::Decision {
				queue,
				wave,
				item,
				recipient,
				state,
				version,
				plan_change_required,
			} => about(
				agent_code!("work_queue_decision"),
				if *plan_change_required {
					statement!(
						"A delivery decision was recorded, and the plan needs a change before the queue goes on."
					)
				} else {
					statement!("A delivery decision was recorded.")
				},
				json!({"queue": queue, "wave": wave, "item_id": item, "recipient": recipient, "state": state, "version": version}),
			),
			Self::DeliveryBlocked {
				queue,
				item,
				recipient,
				blocker,
			} => about(
				agent_code!("work_queue_delivery_blocked"),
				statement!("A Work Queue delivery is blocked."),
				json!({"queue": queue, "item_id": item, "recipient": recipient, "blocker": blocker}),
			),
			Self::PilotStatus {
				queue,
				item,
				status,
				detail,
			} => about(
				agent_code!("pilot_status"),
				statement!("A Pilot item changed its status; the finding is quoted here."),
				json!({"queue": queue, "item_id": item, "status": status}),
			)
			.quoting(Quote::new(QuoteAuthor::Unrecorded, detail)),
			Self::PilotIntervention {
				queue,
				team,
				epoch,
				cause,
				last_failure,
			} => {
				let message = match cause {
					PilotCause::RepairBudgetExhausted { samples } => statement!(
						"The Pilot Gate needs a decision for team {team} at epoch {epoch}: {samples} pilot samples ended without a verified result, and no further item starts. pilot_decide with this team, queue and epoch decides it: retry starts a new round, waive starts the waiting items without proof. Only a person can close the queue.",
						team = *team,
						epoch = *epoch,
						samples = *samples
					),
					PilotCause::Unverifiable => statement!(
						"The Pilot Gate needs a decision for team {team} at epoch {epoch}: the pilot result could not be verified in time, and no further item starts. pilot_decide with this team, queue and epoch decides it: retry starts a new round, waive starts the waiting items without proof. Only a person can close the queue.",
						team = *team,
						epoch = *epoch
					),
				};
				let notice = about(
					agent_code!("pilot_decision_needed"),
					message,
					json!({"queue": queue}),
				);
				match last_failure {
					Some(failure) => notice.quoting(Quote::new(QuoteAuthor::Unrecorded, failure)),
					None => notice,
				}
			}
			Self::ExpertEnded { fields, state } => about(
				agent_code!("work_queue_external_expert_ended"),
				statement!(
					"An external expert seat ended before answering its request. The request waits for the Conductor's recovery or a restart of the seat."
				),
				fields.clone(),
			)
			.quoting(Quote::new(QuoteAuthor::Node, state)),
			Self::ExpertIntervention { fields, state } => about(
				agent_code!("work_queue_expert_intervention"),
				statement!(
					"An external expert seat paused pending Intervention before answering its request. The open Ask stays intact without redelivery while the Intervention is unresolved."
				),
				fields.clone(),
			)
			.quoting(Quote::new(QuoteAuthor::Node, state)),
			Self::CollectorIntervention { fields } => about(
				agent_code!("work_queue_collector_intervention"),
				statement!(
					"A Work Queue Collector recipient paused pending Intervention while input admission remains open."
				),
				fields.clone(),
			),
			Self::ExpertRedeliveryRefused { fields, why } => about(
				agent_code!("work_queue_expert_redelivery_refused"),
				statement!(
					"A request was not redelivered to a restarted external expert seat because a read check refused it; the check is quoted here."
				),
				fields.clone(),
			)
			.quoting(Quote::new(QuoteAuthor::Node, why)),
			Self::ExternalReplyOwed {
				queue,
				item,
				asker,
				thread,
				request_id,
				seat,
			} => about(
				agent_code!("external_reply_owed"),
				statement!(
					"The Run cannot complete cleanly yet: a Work Queue request to this seat has no answer. work_return answers one request by its request_id; one reply does not cover several requests. Ending without an answer is possible when it cannot be answered."
				),
				json!({"seat": seat, "queue": queue, "item_id": item, "asker": asker, "thread": thread, "request_id": request_id}),
			),
			Self::IndependentReading { pages } => AgentNotice::new(
				agent_code!("independent_reading_assigned"),
				statement!(
					"Each original page listed here is owed an independent transcription. file_read in page_image mode shows a page; work_return with independent_reading set to the page's exact selector and content set to the private first transcription records it. Comparing comes after the assigned work. Page selectors are data."
				),
			)
			.quoting(named(pages.clone())),
			Self::PageReadingWithdrawn => AgentNotice::new(
				agent_code!("independent_reading_withdrawn"),
				statement!(
					"An assigned page has changed since its transcription, so that first reading was withdrawn. file_read in page_image mode shows the page as it is now; work_return with independent_reading records a transcription of that version."
				),
			),
			Self::JudgeIntervention { fields } => about(
				agent_code!("judge_intervention_required"),
				statement!(
					"The settlement of a paid Work Queue judge request needs an intervention. It is not dispatched again automatically: an explicit redelivery or intervention settles it. The finding follows this notice."
				),
				fields.clone(),
			),
			Self::JudgmentOutcomeUnknown {
				queue,
				item,
				generation,
				attempt,
			} => about(
				agent_code!("judgment_outcome_unknown"),
				statement!(
					"A Work Queue item is held because the outcome of judging it is unknown. The reason follows this notice."
				),
				json!({"queue": queue, "item_id": item, "generation": generation, "attempt": attempt}),
			),
			Self::TaintHold { queue, item, taint } => about(
				agent_code!("work_queue_taint_hold"),
				statement!(
					"A confirmed Deliverable Taint {taint} holds a Work Queue item: the unstarted item is blocked and running items continue.",
					taint = *taint
				),
				json!({"queue": queue, "item_id": item}),
			),
			Self::TaintDisputed {
				task_title,
				inputs,
				dispute,
				reason,
			} => about(
				agent_code!("input_reported_invalid"),
				statement!(
					"A Task reported one of its inputs invalid, as Dispute {dispute}. Nothing is held until taint_confirm confirms it. The report's reason is quoted here.",
					dispute = *dispute
				),
				json!({"task": task_title, "input": inputs}),
			)
			.quoting(Quote::new(QuoteAuthor::Agent, reason)),
			Self::MigrationSuccessor {
				revision,
				migration,
				attempt,
			} => about(
				agent_code!("item_migrated"),
				statement!(
					"The Conductor moved this item to Topology revision {revision}; this is attempt {attempt}. The previous attempt was stopped. Its confirmed outputs, files and open Asks carry over to this one.",
					revision = *revision,
					attempt = *attempt
				),
				json!({"migration": migration}),
			),
			Self::MigrationAnswered { requests } => about(
				agent_code!("conductor_request_answered_by_migration"),
				statement!("The Migration is the Conductor's answer to the requests named here."),
				json!({"requests": requests}),
			),
			Self::LostCallUnrecorded { seat, tool, key } => about(
				agent_code!("lost_call_unrecorded"),
				statement!(
					"An earlier Run of this seat stopped before Aidash recorded the outcome of a call. The change may have happened, in full or in part, and making it again could repeat it."
				),
				json!({"seat": seat, "tool": tool, "call": key}),
			),
			Self::LostCallReconciled {
				seat,
				tool,
				key,
				outcome,
				said,
			} => {
				let notice = about(
					agent_code!("lost_call_reconciled"),
					match outcome {
						ReconciledCall::Happened => statement!(
							"An earlier Run of this seat lost the answer of a call. A person confirmed that the change happened."
						),
						ReconciledCall::DidNotHappen => statement!(
							"An earlier Run of this seat lost the answer of a call. A person confirmed that the change did not happen."
						),
						ReconciledCall::Result => statement!(
							"An earlier Run of this seat lost the answer of a call. A person gave its result, quoted here."
						),
					},
					json!({"seat": seat, "tool": tool, "call": key}),
				);
				match said {
					Some(said) => notice.quoting(Quote::new(QuoteAuthor::Person, said)),
					None => notice,
				}
			}
			Self::AskedConductor { request } => about(
				agent_code!("asked_conductor_earlier"),
				statement!(
					"An earlier Run of this seat asked the Conductor. What it asked follows this notice."
				),
				json!({"request_id": request}),
			),
			Self::DeliveryUpdates { updates } => about(
				agent_code!("delivery_updates"),
				statement!("A check changed the state of the deliveries named here."),
				json!({"delivery_updates": updates}),
			),
			Self::PilotDecided { queue, by, exit } => about(
				agent_code!("pilot_gate_decided"),
				statement!(
					"A person decided the Pilot Gate of a Work Queue. The decision is named here and its reason follows this notice."
				),
				json!({"queue": queue, "decided_by": by, "exit": exit}),
			),
			Self::ItemEvidenceRejected { queue, item } => about(
				agent_code!("work_queue_item_cancelled"),
				statement!(
					"A Work Queue item was cancelled because the current Topology rejects its evidence. The check follows this notice."
				),
				json!({"queue": queue, "item": item}),
			),
			Self::ItemWithoutResult {
				queue,
				item,
				wave,
				pilot,
			} => about(
				agent_code!("work_queue_item_without_result"),
				if *pilot {
					statement!(
						"A Work Queue pilot item failed without a result. The reason follows this notice."
					)
				} else {
					statement!(
						"A Work Queue item failed without a result. The reason follows this notice."
					)
				},
				json!({"queue": queue, "item": item, "wave": wave}),
			),
			Self::ItemNotSettled { queue, item } => about(
				agent_code!("work_queue_item_not_settled"),
				statement!("A Work Queue item did not settle. The error follows this notice."),
				json!({"queue": queue, "item": item}),
			),
			Self::ProfileHold {
				queue,
				item,
				profile,
			} => about(
				agent_code!("work_queue_profile_hold"),
				statement!(
					"A Work Queue item is held on the profile named here. The reason follows this notice."
				),
				json!({"queue": queue, "item": item, "profile": profile}),
			),
			Self::RecoveryNeeded { queue, item } => about(
				agent_code!("work_queue_recovery_needed"),
				statement!("A Work Queue item needs recovery. The reason follows this notice."),
				json!({"queue": queue, "item": item}),
			),
			Self::BreakerHold { queue, resume } => about(
				agent_code!("work_queue_breaker_hold"),
				match resume {
					BreakerResume::Conductor { left } => statement!(
						"A Work Queue is in a Breaker Hold: no new item starts, running items go on, and a success resumes it. Failed items wrote what they found in their Item Output Folders. queue_resume retries them first, from their saved work. Resumes left: {left}. The reason and the failed items follow this notice.",
						left = *left
					),
					BreakerResume::ResumesUsed => statement!(
						"A Work Queue is in a Breaker Hold: no new item starts, running items go on, and a success resumes it. The Conductor has used its resumes, so a person resumes or closes it from its Card. The reason and the failed items follow this notice."
					),
					BreakerResume::NotPermitted => statement!(
						"A Work Queue is in a Breaker Hold: no new item starts, running items go on, and a success resumes it. This Conductor cannot resume a queue, so a person resumes or closes it from its Card. The reason and the failed items follow this notice."
					),
				},
				json!({"queue": queue}),
			),
			Self::ItemTaskTerms => AgentNotice::new(
				agent_code!("work_queue_item_terms"),
				statement!(
					"Results written in the Item Output Folder named above Fold with the item, so whoever reads the results next finds them there. The item is accepted when every queue and item evidence requirement is met. Only structured command requirements need a shell command."
				),
			),
			Self::ReplacementRun => AgentNotice::new(
				agent_code!("replacement_run"),
				statement!(
					"Replacement Participant: this is a new Run. Feedback may refer to a previous Run, whose private history is unavailable and whose observations do not count as this Run's evidence. Inherited files prove only their presence. A required read counts when this Run makes it within the item limits, also where feedback assumes it was made; where a limit prevents it, that is a conflict for the report. External effects of the previous Run already happened."
				),
			),
			Self::LoopChoice { closes } => AgentNotice::new(
				agent_code!("loop_choice"),
				if *closes {
					statement!(
						"This participant closes a loop. A pass from it has loop set to continue or break, and it finishes after that pass."
					)
				} else {
					statement!(
						"A pass from this participant takes only content; the loop argument does not apply to it."
					)
				},
			),
			Self::LoopChoiceOwed => AgentNotice::new(
				agent_code!("loop_choice_owed"),
				statement!(
					"This participant closes a loop and no pass has chosen it, so the result is held. A pass with loop set to continue starts another round; with break it leaves the loop."
				),
			),
			Self::RetryAttempt {
				attempt,
				participant,
				queue,
				item,
				reason,
			} => about(
				agent_code!("work_queue_retry"),
				statement!(
					"This is retry attempt {attempt} after a transient failure. The Task Layer of the previous attempt is preserved.",
					attempt = *attempt
				),
				json!({"participant": participant, "queue": queue, "item_id": item}),
			)
			.quoting(Quote::new(QuoteAuthor::Unrecorded, reason)),
			Self::WorkArrivesAsInputs => AgentNotice::new(
				agent_code!("work_arrives_as_inputs"),
				statement!("The work for this seat arrives as inputs of its own."),
			),
		}
	}
}
