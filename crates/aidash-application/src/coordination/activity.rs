//! The log of what Runs did. Both engines write it (ADR 0291).
use super::*;
use aidash_domain::{
	HarnessKind, RunActivityContent,
	run_activity::{NewActivity, NewContent, SharedSource, ToolKind, first_line, redact_activity},
	run_alert::{CallNews, RunAlertTracker},
};

use chrono::Duration;

/// Where a Run's context keeps how many steps were recorded of it.
const RECORDED: &str = "activities";
/// Where it keeps what the steps showed about how the Run is doing.
const ALERTS: &str = "alert_tracker";

/// What a step is called that came without words of its own.
const NEUTRAL_LABEL: &str = "tool_step";

/// A step of a tool, with what went in and came out of it.
pub struct ToolStep {
	pub activity: NewActivity,
	pub content: NewContent,
	pub news: Option<CallNews>,
	/// Whether people see a step of its own. Otherwise it only adds to the call it is news of.
	pub is_shown: bool,
}

/// A tool call that is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountedCall {
	pub harness: HarnessKind,
	pub kind: ToolKind,
	pub failed: bool,
}

/// How long the harness of an External Agent did nothing but wait for its model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountedReply {
	pub harness: HarnessKind,
	pub took: Duration,
}

impl CountedCall {
	fn of(harness: HarnessKind, step: &NewActivity, news: &CallNews) -> Option<Self> {
		let (CallNews::Closed {
			outcome: Some(outcome),
			..
		}
		| CallNews::Answered(outcome)) = news
		else {
			return None;
		};
		let told = step.payload.get("kind").and_then(Value::as_str);
		Some(Self {
			harness,
			kind: ToolKind::of(told, &outcome.tool),
			failed: outcome.failed,
		})
	}
}

impl WorkspaceState {
	/// Record a step of a Run, whether or not the Run has ended.
	///
	/// A step is never lost over its wording. What names credentials or holds a secret is taken out
	/// of it, and the rest is shown.
	pub fn record_activity(&mut self, task: TaskId, run: RunId, new: NewActivity) -> Result<()> {
		let harness = self.harness_kind(self.task(task)?.run(run)?)?;
		self.task_mut(task)?.record(run, harness, new, None)?;
		Ok(())
	}

	/// The same for a call of a tool. Its texts are kept apart from the step.
	pub fn record_tool_step(&mut self, task: TaskId, run: RunId, step: ToolStep) -> Result<()> {
		let harness = self.harness_kind(self.task(task)?.run(run)?)?;
		let ToolStep {
			mut activity,
			mut content,
			news,
			is_shown,
		} = step;
		let state = self.task(task)?;
		let mut is_gone = false;
		// An Agent can write any id into a command.
		content.sources.retain(|source| {
			let taken_back = self.is_taken_back(state, source);
			is_gone |= taken_back == Some(true);
			taken_back.is_some()
		});
		if is_gone {
			(content.input, content.diff, content.output) = (None, None, None);
		}
		let counted = news
			.as_ref()
			.and_then(|news| CountedCall::of(harness, &activity, news));
		// The gateway already measures each request of a harness that goes through it.
		let is_metered = harness.is_external() && self.meters(state, run)?;
		let state = self.task_mut(task)?;
		state.counted_calls.extend(counted);
		let count_reply = |state: &mut TaskState, took: Option<Duration>| {
			let took = took.filter(|_| !is_metered);
			state
				.counted_replies
				.extend(took.map(|took| CountedReply { harness, took }));
		};
		if !is_shown {
			let at = activity.finished_at.unwrap_or(activity.started_at);
			if let Some(news) = news {
				let mut tracker = state.alert_tracker(run)?;
				let took = tracker.hear(news, at);
				state.keep(run, ALERTS, &tracker)?;
				count_reply(state, took);
			}
			let mut unseen = state.row(run, harness, 0, activity)?;
			unseen.payload.clear();
			state.keep_content(RunActivityContent::of(&unseen, content));
			return Ok(());
		}
		// The row of the step has to tell whether there is anything to open. Only the bounded and
		// redacted texts know.
		activity.payload.remove("has_content");
		let (step, took) = state.record(run, harness, activity, news)?;
		let content = RunActivityContent::of(step, content);
		step.payload
			.insert("has_content".into(), content.has_text().into());
		state.keep_content(content);
		count_reply(state, took);
		Ok(())
	}

	/// Whether each request of the model in the open turn of `run` has a reservation of its own.
	fn meters(&self, task: &TaskState, run: RunId) -> Result<bool> {
		let tracker = task.alert_tracker(run)?;
		let Some(since) = tracker.turn_since() else {
			return Ok(false);
		};
		let turn = tracker.open_turn();
		Ok(self.reservations.values().any(|call| {
			call.run_id == run && call.created_at >= since && Some(call.attempt_id.get()) != turn
		}))
	}

	/// Whether a person withdrew or deleted `source`. `None` if `task` never had it.
	pub fn is_taken_back(&self, task: &TaskState, source: &SharedSource) -> Option<bool> {
		match source {
			SharedSource::Artifact(version) => task
				.artifacts
				.iter()
				.any(|artifact| artifact.reference() == *version)
				.then(|| task.withdrawn.contains(version)),
			SharedSource::File(id) => self
				.files
				.versions
				.range((*id, i32::MIN)..=(*id, i32::MAX))
				.next()
				.map(|(_, version)| version.file.deleted_at.is_some()),
		}
	}
}

impl TaskState {
	fn record(
		&mut self,
		run: RunId,
		harness: HarnessKind,
		new: NewActivity,
		news: Option<CallNews>,
	) -> Result<(&mut RunActivity, Option<Duration>)> {
		let sequence: u64 = self.kept(run, RECORDED)?.unwrap_or_default();
		let mut tracker = self.alert_tracker(run)?;
		let before = tracker.clone();
		let took = tracker.follow(&new, news);
		let recorded = self.row(run, harness, sequence, new)?;
		self.keep(run, RECORDED, &(sequence + 1))?;
		if tracker != before {
			self.keep(run, ALERTS, &tracker)?;
		}
		self.activities.push(recorded);
		Ok((self.activities.last_mut().expect("the new step"), took))
	}

	/// Forget the texts that came from `source`.
	pub(crate) fn forget_texts_of(&mut self, source: SharedSource) {
		self.activity_contents
			.retain(|content| !content.sources.contains(&source));
	}

	fn row(
		&self,
		run: RunId,
		harness: HarnessKind,
		sequence: u64,
		mut new: NewActivity,
	) -> Result<RunActivity> {
		// The clock of whoever saw the step is not the one that started it.
		new.finished_at = new.finished_at.map(|end| end.max(new.started_at));
		redact_activity(&mut new, harness);
		if first_line(&new.label).is_none() {
			new.label = NEUTRAL_LABEL.into();
		}
		let id = Uuid::now_v7().into();
		Ok(RunActivity::record(
			id,
			self.run(run)?,
			harness,
			sequence,
			new,
		)?)
	}

	/// News of a call goes to what is kept of the call. The store does the same for a call of an
	/// earlier transaction.
	fn keep_content(&mut self, content: RunActivityContent) {
		let call = self
			.activity_contents
			.iter_mut()
			.rev()
			.find(|call| call.is_continued_by(&content));
		let Some(call) = call else {
			self.activity_contents.push(content);
			return;
		};
		call.absorb(content);
		let (id, has_text) = (call.activity_id, call.has_text());
		if let Some(step) = self.activities.iter_mut().find(|step| step.id == id) {
			step.payload.insert("has_content".into(), has_text.into());
		}
	}

	pub(super) fn alert_tracker(&self, run: RunId) -> Result<RunAlertTracker> {
		Ok(self.kept(run, ALERTS)?.unwrap_or_default())
	}

	pub(super) fn keep_alert_tracker(
		&mut self,
		run: RunId,
		tracker: &RunAlertTracker,
	) -> Result<()> {
		self.keep(run, ALERTS, tracker)
	}
}
