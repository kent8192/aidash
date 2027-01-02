//! What a person should look at in a Run that is not going well (ADR 0293).
//!
//! An alert is never stored. It follows from the state of the Run whenever somebody looks, so it
//! shows without a Worker and is gone once the Run goes on. Only what no other row tells is kept:
//! the [`RunAlertTracker`] of each Run.
use crate::digest::raw_hex_sha256;
use crate::ids::{RunId, TaskId};
use crate::run_activity::{NewActivity, RunActivityKind};
use crate::task::{RunKind, RunPhase};
use crate::text::text_enum;
use crate::{Error, HarnessKind};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// How long a Run may wait for its model, or for anything that is not a person.
pub const OVERDUE_AFTER: Duration = Duration::minutes(5);
/// How many calls in a row make a streak.
pub const STREAK: u32 = 3;

/// Where the ids of alerts come from.
const ALERTS: Uuid = Uuid::from_u128(0x6f1d_3c52_9a0e_4b77_8c41_25d0_a9e6_13b8);

text_enum! {
	pub enum RunAlertKind {
		/// The model has not answered for [`OVERDUE_AFTER`].
		ModelReplyOverdue => "model_reply_overdue",
		/// The Run has waited for [`OVERDUE_AFTER`], and for no person.
		WaitingOverdue => "waiting_overdue",
		NoticeDeliveryBlocked => "notice_delivery_blocked",
		/// The Run executes and makes no progress.
		RunStalled => "run_stalled",
		/// The same call gave the same result [`STREAK`] times in a row.
		RepeatedCall => "repeated_call",
		/// [`STREAK`] calls in a row failed.
		ConsecutiveToolFailures => "consecutive_tool_failures",
		/// Changes to the files of the Run are in no checkpoint, and waiting does not cure it.
		ScratchUnsaved => "scratch_unsaved",
		/// The Run's base image digest was revoked or flagged for malware (ADR 0295).
		ImageRevoked => "image_revoked",
	}

	/// What a Run waits for right now, where its phase does not tell.
	pub enum RunWaitDetail {
		ModelReply => "model_reply",
		/// The provider refused the call for now.
		RetryBackoff => "retry_backoff",
		/// Nobody has connected its Model.
		ModelUnbound => "model_unbound",
		/// The person's subscription account needs a new sign-in (ADR 0295 OA).
		AccountSignIn => "account_sign_in",
		/// The Task has room for it, and no Worker has.
		WorkerSlot => "worker_slot",
		PeerWait => "peer_wait",
		/// The Run's base image was revoked and awaits an approved successor.
		ImageRevoked => "image_revoked",
		/// Malware was detected in the Run's base image; automatic recovery is forbidden.
		ImageMalware => "image_malware",
		/// The Run's dormant or stale base image is being re-evaluated before execution.
		ImageCheck => "image_check",
	}

	/// How a Run that goes on is doing.
	pub enum RunCondition {
		Ready => "ready",
		Running => "running",
		Waiting => "waiting",
		/// It executes and makes no progress.
		Stalled => "stalled",
	}
}

impl RunCondition {
	/// `None` once the Run has ended.
	pub fn of(phase: RunPhase, is_stalled: bool) -> Option<Self> {
		match phase {
			RunPhase::Ready => Some(Self::Ready),
			RunPhase::Running if is_stalled => Some(Self::Stalled),
			RunPhase::Running => Some(Self::Running),
			RunPhase::WaitingForHuman | RunPhase::WaitingForOperation => Some(Self::Waiting),
			RunPhase::Retired | RunPhase::Completed | RunPhase::Stopped | RunPhase::Failed => None,
		}
	}
}

impl RunAlertKind {
	/// The same for one Run and kind wherever and whenever it is asked for.
	pub fn id(self, run: RunId) -> Uuid {
		Uuid::new_v5(&ALERTS, format!("{run}:{self}").as_bytes())
	}
}

/// Why a Run needs a look, before anybody is asked who may see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTrouble {
	pub kind: RunAlertKind,
	/// When the wait, the stall or the streak began.
	pub started_at: DateTime<Utc>,
	/// When it became worth an alert.
	pub detected_at: DateTime<Utc>,
	/// The tool or the wait that it is about.
	pub subject: Option<String>,
	pub streak_count: Option<u32>,
}

impl RunTrouble {
	/// A wait since `started_at`, once it is overdue.
	pub fn overdue(
		kind: RunAlertKind,
		subject: Option<&str>,
		started_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Option<Self> {
		let detected_at = started_at + OVERDUE_AFTER;
		(now >= detected_at).then(|| Self {
			kind,
			started_at,
			detected_at,
			subject: subject.map(Into::into),
			streak_count: None,
		})
	}

	/// One English sentence. Clients that know the kind write their own.
	pub fn summary(&self) -> String {
		let subject = self.subject.as_deref();
		let count = self.streak_count.unwrap_or_default();
		match self.kind {
			RunAlertKind::ModelReplyOverdue => "The model has not replied for 5 minutes.".into(),
			RunAlertKind::NoticeDeliveryBlocked => "An overdue Notice is blocking progress.".into(),
			RunAlertKind::WaitingOverdue => match subject {
				Some("peer_wait") => "The Peer Wait has missed its deadline.".into(),
				Some("worker_slot") => {
					"The Run has waited 5 minutes for a free Worker slot.".into()
				}
				Some("model_unbound") => {
					"The Run has waited 5 minutes for its Model to be connected.".into()
				}
				Some("image_check") => {
					"The Run is waiting for its base image inspection to complete.".into()
				}
				_ => "The Run has waited 5 minutes for an external operation.".into(),
			},
			RunAlertKind::RunStalled => "The Run has made no progress for 15 minutes.".into(),
			RunAlertKind::RepeatedCall => format!(
				"The same {} call gave the same result {count} times in a row.",
				subject.unwrap_or("tool")
			),
			RunAlertKind::ConsecutiveToolFailures => {
				let last =
					subject.map_or_else(String::new, |tool| format!(" The last was {tool}."));
				format!("{count} tool calls in a row failed.{last}")
			}
			RunAlertKind::ScratchUnsaved => match subject {
				Some("invalid_rules") => {
					"Changed files are not saved: /.archiveignore is invalid.".into()
				}
				Some("quota_exceeded" | "too_many_files") => {
					"Changed files are not saved: they exceed the checkpoint limit.".into()
				}
				Some("unsupported_file") => {
					"Changed files are not saved: one of them cannot be saved.".into()
				}
				_ => "Changed files could not be saved in time and may be lost.".into(),
			},
			RunAlertKind::ImageRevoked => match subject {
				Some("malware") => {
					"Malware was detected in this Run's base image. Execution stopped; its Scratch Space may be affected and will not be restored automatically.".into()
				}
				_ => "This Run's base image was revoked and awaits an approved successor.".into(),
			},
		}
	}

	/// Summary for [`RunAlertKind::ScratchUnsaved`] including when files were last saved.
	pub fn unsaved_summary(&self, last_saved_at: Option<DateTime<Utc>>) -> String {
		let mut words = self.summary();
		match last_saved_at {
			Some(at) => {
				words.push_str(" Last saved at ");
				words.push_str(&at.to_rfc3339_opts(SecondsFormat::Secs, true));
				words.push('.');
			}
			None => words.push_str(" No checkpoint has been saved yet."),
		}
		words
	}
}

/// A [`RunTrouble`] as one person sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunAlert {
	pub id: Uuid,
	pub kind: RunAlertKind,
	pub task_id: TaskId,
	pub task_title: String,
	pub run_id: RunId,
	pub role_kind: RunKind,
	pub agent_id: String,
	pub agent_version: String,
	pub engine_kind: HarnessKind,
	pub started_at: DateTime<Utc>,
	pub detected_at: DateTime<Utc>,
	pub subject: Option<String>,
	pub streak_count: Option<u32>,
	pub summary: String,
	/// Somebody has seen it since it began.
	pub acknowledged: bool,
	/// Whether the viewer may stop, redo and acknowledge.
	pub may_act: bool,
}

/// A tool call that is over, reduced to what tells it apart from the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOutcome {
	pub tool: String,
	pub arguments_sha256: String,
	pub outcome_sha256: String,
	pub failed: bool,
}

impl CallOutcome {
	pub fn new(tool: &str, arguments: &Value, outcome: &Value, failed: bool) -> Self {
		Self {
			tool: tool.into(),
			arguments_sha256: digest(arguments),
			outcome_sha256: digest(outcome),
			failed,
		}
	}
}

pub fn digest(value: &Value) -> String {
	raw_hex_sha256(value.to_string().as_bytes())
}

/// What a step tells about the calls of its Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallNews {
	/// The harness of an External Agent runs a tool. Its model waits for the tool, not the other
	/// way round.
	Opened { id: String },
	/// Such a tool is done. There is no outcome for a call that is counted where Aidash carried it
	/// out.
	Closed {
		id: String,
		outcome: Option<CallOutcome>,
	},
	/// Aidash carried out a call.
	Answered(CallOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Turn {
	operation_id: Option<Uuid>,
	since: DateTime<Utc>,
}

/// Calls in a row with something in common.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Streak {
	count: u32,
	since: DateTime<Utc>,
	/// When it became long enough for an alert.
	reached_at: Option<DateTime<Utc>>,
	/// The tool of the last call.
	tool: String,
}

impl Streak {
	fn grow(former: Option<Self>, tool: &str, at: DateTime<Utc>) -> Self {
		let mut streak = former.unwrap_or(Self {
			count: 0,
			since: at,
			reached_at: None,
			tool: String::new(),
		});
		streak.count = streak.count.saturating_add(1);
		if streak.count >= STREAK && streak.reached_at.is_none() {
			streak.reached_at = Some(at);
		}
		streak.tool = tool.into();
		streak
	}

	fn trouble(&self, kind: RunAlertKind) -> Option<RunTrouble> {
		Some(RunTrouble {
			kind,
			started_at: self.since,
			detected_at: self.reached_at?,
			subject: Some(self.tool.clone()),
			streak_count: Some(self.count),
		})
	}
}

/// What the last steps of a Run have shown about how it is doing. It is kept in the Run's private
/// context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunAlertTracker {
	open_acp_turn_since: Option<Turn>,
	/// Tools that the harness of an External Agent runs now.
	open_tool_calls: BTreeSet<String>,
	/// Since when the harness has waited for its model, while no tool is open.
	idle_since: Option<DateTime<Utc>>,
	consecutive_failures: Option<Streak>,
	repeat_streak: Option<Streak>,
	/// The arguments and the outcome of the last call.
	last_call_signature: Option<(String, String)>,
	acknowledged: BTreeMap<RunAlertKind, DateTime<Utc>>,
}

impl RunAlertTracker {
	/// Take in a step at the time it was over. Returns what [`hear`](Self::hear) does.
	pub fn follow(&mut self, step: &NewActivity, news: Option<CallNews>) -> Option<Duration> {
		let at = step.finished_at.unwrap_or(step.started_at);
		match step.kind {
			RunActivityKind::AcpTurnStarted => {
				self.open_acp_turn_since = Some(Turn {
					operation_id: step
						.payload
						.get("operation_id")
						.and_then(Value::as_str)
						.and_then(|id| id.parse().ok()),
					since: at,
				});
				self.open_tool_calls.clear();
				self.idle_since = Some(at);
			}
			RunActivityKind::AcpTurnFinished => {
				self.open_acp_turn_since = None;
				self.open_tool_calls.clear();
				self.idle_since = None;
			}
			_ => {}
		}
		self.hear(news?, at)
	}

	/// Take in news of a call. If it ends a time in which the harness did nothing but wait for its
	/// model, returns how long that was. The first wait of a turn holds the start of the harness as
	/// well, so it does not count.
	pub fn hear(&mut self, news: CallNews, at: DateTime<Utc>) -> Option<Duration> {
		let is_of_harness = !matches!(news, CallNews::Answered(_));
		let turn = self.open_acp_turn_since.as_ref().map(|turn| turn.since);
		let replied = self
			.idle_since
			.filter(|since| is_of_harness && Some(*since) != turn)
			.map(|since| (at - since).max(Duration::zero()));
		match news {
			CallNews::Opened { id } => {
				self.open_tool_calls.insert(id);
				self.idle_since = None;
			}
			CallNews::Closed { id, outcome } => {
				self.open_tool_calls.remove(&id);
				if self.open_tool_calls.is_empty() && self.open_acp_turn_since.is_some() {
					self.idle_since = Some(at);
				}
				if let Some(outcome) = outcome {
					self.count(outcome, at);
				}
			}
			CallNews::Answered(outcome) => self.count(outcome, at),
		}
		replied
	}

	fn count(&mut self, call: CallOutcome, at: DateTime<Utc>) {
		self.consecutive_failures = call
			.failed
			.then(|| Streak::grow(self.consecutive_failures.take(), &call.tool, at));
		let signature = (call.arguments_sha256, call.outcome_sha256);
		let is_same = self.last_call_signature.as_ref() == Some(&signature)
			&& self
				.repeat_streak
				.as_ref()
				.is_some_and(|streak| streak.tool == call.tool);
		let former = self.repeat_streak.take().filter(|_| is_same);
		self.repeat_streak = Some(Streak::grow(former, &call.tool, at));
		self.last_call_signature = Some(signature);
	}

	/// The operation of the open ACP turn. Its reservation stands for the whole turn, whatever the
	/// harness does in it.
	pub fn open_turn(&self) -> Option<Uuid> {
		self.open_acp_turn_since.as_ref()?.operation_id
	}

	pub fn turn_since(&self) -> Option<DateTime<Utc>> {
		Some(self.open_acp_turn_since.as_ref()?.since)
	}

	/// Since when the harness has done nothing but wait for its model.
	pub fn idle_since(&self) -> Option<DateTime<Utc>> {
		self.idle_since
	}

	/// What the calls of the Run show.
	pub fn streaks(&self) -> impl Iterator<Item = RunTrouble> {
		let trouble = |streak: &Option<Streak>, kind| streak.as_ref()?.trouble(kind);
		[
			trouble(&self.repeat_streak, RunAlertKind::RepeatedCall),
			trouble(
				&self.consecutive_failures,
				RunAlertKind::ConsecutiveToolFailures,
			),
		]
		.into_iter()
		.flatten()
	}

	/// Somebody has seen what goes on. Trouble of the same kind that begins later is news again.
	pub fn acknowledge(&mut self, kind: RunAlertKind, now: DateTime<Utc>) {
		self.acknowledged.insert(kind, now);
	}

	pub fn is_acknowledged(&self, trouble: &RunTrouble) -> bool {
		self.acknowledged
			.get(&trouble.kind)
			.is_some_and(|&at| at >= trouble.started_at)
	}
}

/// Refuse to redo what is not the work of a participant.
pub fn require_redoable(run: &crate::TaskRun) -> crate::Result<()> {
	if run.role_kind != RunKind::Participant {
		return Err(Error::Invalid(
			"Only a Participant Run can be redone".into(),
		));
	}
	if run.phase.has_ended() {
		return Err(Error::Conflict("The Run has already ended".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests;
