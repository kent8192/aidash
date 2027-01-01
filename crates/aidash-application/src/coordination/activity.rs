//! The log of what Runs did. Both engines write it (ADR 0291).
use super::*;
use aidash_domain::{
	HarnessKind, RunActivityContent,
	run_activity::{
		NewActivity, NewContent, RunActivityKind, SharedSource, ToolKind, first_line,
		redact_activity,
	},
	run_alert::{CallNews, RunAlertTracker},
	tool::BuiltinTool,
};

use chrono::Duration;

/// Where a Run's context keeps how many steps were recorded of it.
const RECORDED: &str = "activities";
/// Where it keeps what the steps showed about how the Run is doing.
const ALERTS: &str = "alert_tracker";
/// Where it keeps which shared versions the Run has a copy of.
const TAKEN_IN: &str = "taken_in";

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

/// The shared versions that a Run has a copy of from this step on.
///
/// Our own `file_read` hands its text to the model and leaves no copy. The harness of an External
/// Agent puts what it reads into a file as well.
fn copies(step: &NewActivity, harness: HarnessKind) -> BTreeSet<SharedSource> {
	let tool = step.payload.get("tool_name").and_then(Value::as_str);
	let is_copy = match tool.and_then(BuiltinTool::parse) {
		Some(BuiltinTool::FileImport) => true,
		Some(BuiltinTool::FileRead) => harness.is_external(),
		_ => harness.is_external() && step.kind == RunActivityKind::SourceRead,
	};
	let has_failed = matches!(step.status.as_deref(), Some("failed" | "rejected"));
	if is_copy && !has_failed {
		SharedSource::named_in(&step.payload)
	} else {
		BTreeSet::new()
	}
}

/// Whether the texts of a step can come from any copy that the Run has. Those of a call that
/// concerns the others are the words of the Agent.
fn works_on_copies(step: &NewActivity) -> bool {
	match step.kind {
		RunActivityKind::CoordinationCall
		| RunActivityKind::ExecutionPod
		| RunActivityKind::Environment => false,
		RunActivityKind::SourceRead => SharedSource::named_in(&step.payload).is_empty(),
		_ => true,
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
		if works_on_copies(&activity) && !state.taken_in(run)?.is_empty() {
			content.sources.insert(SharedSource::TakenIn);
		}
		let mut is_gone = false;
		for source in std::mem::take(&mut content.sources) {
			let taken_back = self.is_taken_back(state, run, source)?;
			is_gone |= taken_back == Some(true);
			// An Agent can write any id into a command.
			if taken_back.is_some() {
				content.sources.insert(source);
			}
		}
		let mut had_text = false;
		if is_gone {
			for text in [&mut content.input, &mut content.diff, &mut content.output] {
				had_text |= text.take().is_some_and(|text| !text.trim().is_empty());
			}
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
		// People are told that something was here and is withdrawn.
		step.payload.insert(
			"has_content".into(),
			(had_text || content.has_text()).into(),
		);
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

	/// Whether a person withdrew or deleted `source`, or any of what `run` took in. `None` if `task`
	/// never had it.
	pub fn is_taken_back(
		&self,
		task: &TaskState,
		run: RunId,
		source: SharedSource,
	) -> Result<Option<bool>> {
		Ok(match source {
			SharedSource::Artifact(version) => task
				.artifacts
				.iter()
				.any(|artifact| artifact.reference() == version)
				.then(|| task.withdrawn.contains(&version)),
			SharedSource::File(id) => self
				.files
				.versions
				.range((id, i32::MIN)..=(id, i32::MAX))
				.next()
				.map(|(_, version)| version.file.deleted_at.is_some()),
			SharedSource::TakenIn => {
				for source in task.taken_in(run)? {
					if source != SharedSource::TakenIn
						&& self.is_taken_back(task, run, source)? == Some(true)
					{
						return Ok(Some(true));
					}
				}
				Some(false)
			}
		})
	}
}

impl TaskState {
	pub(super) fn record(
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
		let new_sources = copies(&new, harness);
		if !new_sources.is_empty() {
			let mut sources = self.taken_in(run)?;
			if !new_sources.is_subset(&sources) {
				sources.extend(new_sources);
				self.keep(run, TAKEN_IN, &sources)?;
			}
		}
		let recorded = self.row(run, harness, sequence, new)?;
		self.keep(run, RECORDED, &(sequence + 1))?;
		if tracker != before {
			self.keep(run, ALERTS, &tracker)?;
		}
		self.activities.push(recorded);
		Ok((self.activities.last_mut().expect("the new step"), took))
	}

	/// The Files and Artifact versions that `run` has a copy of so far.
	pub fn taken_in(&self, run: RunId) -> Result<BTreeSet<SharedSource>> {
		Ok(self.kept(run, TAKEN_IN)?.unwrap_or_default())
	}

	/// The Runs that took in any of `sources`.
	pub fn who_took_in(&self, sources: &[SharedSource]) -> Result<BTreeSet<RunId>> {
		let mut found = BTreeSet::new();
		for run in self.runs.keys() {
			let taken = self.taken_in(*run)?;
			if sources.iter().any(|source| taken.contains(source)) {
				found.insert(*run);
			}
		}
		Ok(found)
	}

	/// Forget the texts that came from `source`, or may have.
	pub(crate) fn forget_texts_of(&mut self, source: SharedSource) -> Result<()> {
		let runs = self.who_took_in(&[source])?;
		self.activity_contents.retain(|content| {
			let may_hold =
				content.sources.contains(&SharedSource::TakenIn) && runs.contains(&content.run_id);
			!may_hold && !content.sources.contains(&source)
		});
		Ok(())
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
		let id = call.activity_id;
		if call.has_text()
			&& let Some(step) = self.activities.iter_mut().find(|step| step.id == id)
		{
			step.payload.insert("has_content".into(), true.into());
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
