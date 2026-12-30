//! The log of what Runs did. Both engines write it (ADR 0291).
use super::*;
use aidash_domain::{
	HarnessKind, RunActivityContent,
	run_activity::{NewActivity, NewContent, first_line, redact_activity},
	run_alert::{CallNews, RunAlertTracker},
};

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
		let is_gone = step.content.file_id.is_some_and(|id| {
			self.files
				.versions
				.values()
				.any(|v| v.file.id == id && v.file.deleted_at.is_some())
		});
		let state = self.task_mut(task)?;
		let ToolStep {
			mut activity,
			mut content,
			news,
			is_shown,
		} = step;
		if is_gone
			|| content
				.artifact
				.is_some_and(|v| state.withdrawn.contains(&v))
		{
			(content.input, content.diff, content.output) = (None, None, None);
		}
		if !is_shown {
			let at = activity.finished_at.unwrap_or(activity.started_at);
			if let Some(news) = news {
				let mut tracker = state.alert_tracker(run)?;
				tracker.hear(news, at);
				state.keep(run, ALERTS, &tracker)?;
			}
			let mut unseen = state.row(run, harness, 0, activity)?;
			unseen.payload.clear();
			state.keep_content(RunActivityContent::of(&unseen, content));
			return Ok(());
		}
		// The row of the step has to tell whether there is anything to open. Only the bounded and
		// redacted texts know.
		activity.payload.remove("has_content");
		let step = state.record(run, harness, activity, news)?;
		let content = RunActivityContent::of(step, content);
		step.payload
			.insert("has_content".into(), content.has_text().into());
		state.keep_content(content);
		Ok(())
	}
}

impl TaskState {
	fn record(
		&mut self,
		run: RunId,
		harness: HarnessKind,
		new: NewActivity,
		news: Option<CallNews>,
	) -> Result<&mut RunActivity> {
		let sequence: u64 = self.kept(run, RECORDED)?.unwrap_or_default();
		let mut tracker = self.alert_tracker(run)?;
		let before = tracker.clone();
		tracker.follow(&new, news);
		let recorded = self.row(run, harness, sequence, new)?;
		self.keep(run, RECORDED, &(sequence + 1))?;
		if tracker != before {
			self.keep(run, ALERTS, &tracker)?;
		}
		self.activities.push(recorded);
		Ok(self.activities.last_mut().expect("the new step"))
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
