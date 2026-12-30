//! What a step took in and gave out. It is long, so it is kept apart from the step and for a
//! limited time only.
use super::*;
use chrono::Duration;
use std::collections::BTreeSet;

/// How many bytes of one text are kept.
const MAX_BYTES: usize = 65_536;
/// How many bytes of a longer text are kept at either end. The rest is room for the note between.
const END_BYTES: usize = MAX_BYTES / 2 - 32;

/// One text of a step, without secrets and bounded in size.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Excerpt {
	text: Option<String>,
	is_truncated: bool,
}

impl Excerpt {
	fn new(text: Option<String>, harness: HarnessKind) -> Self {
		let Some(text) = text else {
			return Self::default();
		};
		let text = redact_text(&text, harness);
		if text.trim().is_empty() {
			return Self::default();
		}
		if text.len() <= MAX_BYTES {
			return Self {
				text: Some(text),
				is_truncated: false,
			};
		}
		let mut head = END_BYTES;
		while !text.is_char_boundary(head) {
			head -= 1;
		}
		let mut tail = text.len() - END_BYTES;
		while !text.is_char_boundary(tail) {
			tail += 1;
		}
		let left_out = tail - head;
		Self {
			text: Some(format!(
				"{}\n… [truncated {left_out} bytes] …\n{}",
				&text[..head],
				&text[tail..]
			)),
			is_truncated: true,
		}
	}
}

/// What an adapter saw of a step, as it came.
#[derive(Debug, Clone, Default)]
pub struct NewContent {
	pub input: Option<String>,
	pub diff: Option<String>,
	pub output: Option<String>,
	/// The Artifact versions and Files whose bytes can be in it.
	pub sources: BTreeSet<SharedSource>,
	/// Whether the call reached for credentials. Nothing tells which part of what it gave back is
	/// one, so none of it is kept.
	pub is_confidential: bool,
	/// The id under which the harness of an External Agent will tell more about the same call.
	pub tool_call_id: Option<String>,
	/// Whether this is such news of an earlier call.
	pub is_update: bool,
}

/// The input, the diff and the output of one step.
///
/// Like a [`RunActivity`] it has no deserializer: texts get in only without their secrets and at
/// their bounded size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunActivityContent {
	/// The step that shows it. News of a call goes to the step of the call itself.
	pub activity_id: ActivityId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub tool_call_id: Option<String>,
	pub is_update: bool,
	/// What the call gave back is not kept, whenever that becomes known.
	pub is_confidential: bool,
	/// It goes as soon as one of them is withdrawn or deleted.
	pub sources: BTreeSet<SharedSource>,
	pub input_text: Option<String>,
	pub diff_text: Option<String>,
	pub output_text: Option<String>,
	pub input_truncated: bool,
	pub diff_truncated: bool,
	pub output_truncated: bool,
	pub created_at: DateTime<Utc>,
}

impl RunActivityContent {
	pub fn of(step: &RunActivity, new: NewContent) -> Self {
		let is_confidential = new.is_confidential
			|| new
				.input
				.as_deref()
				.is_some_and(|input| text_names_credentials(input, step.harness_kind));
		let excerpt = |text| Excerpt::new(text, step.harness_kind);
		let result = |text: Option<String>| {
			let text = text.filter(|text| !text.trim().is_empty());
			excerpt(if is_confidential {
				text.map(|_| REDACTED.into())
			} else {
				text
			})
		};
		let (input, diff, output) = (excerpt(new.input), result(new.diff), result(new.output));
		Self {
			activity_id: step.id,
			workspace_id: step.workspace_id,
			task_id: step.task_id,
			run_id: step.run_id,
			tool_call_id: new
				.tool_call_id
				.map(|id| redact_text(&id, step.harness_kind)),
			is_update: new.is_update,
			is_confidential,
			sources: new.sources,
			input_text: input.text,
			diff_text: diff.text,
			output_text: output.text,
			input_truncated: input.is_truncated,
			diff_truncated: diff.is_truncated,
			output_truncated: output.is_truncated,
			created_at: step.started_at,
		}
	}

	pub fn has_text(&self) -> bool {
		self.input_text.is_some() || self.diff_text.is_some() || self.output_text.is_some()
	}

	/// Whether `later` is news of the call that this is about.
	pub fn is_continued_by(&self, later: &Self) -> bool {
		later.is_update
			&& later.run_id == self.run_id
			&& later.tool_call_id.is_some()
			&& later.tool_call_id == self.tool_call_id
	}

	/// Take in news of the same call. Each text that it brings replaces the former one, because a
	/// harness repeats what still holds. It can also bring the first word of credentials, which
	/// counts for what the call gave back before.
	pub fn absorb(&mut self, mut later: Self) {
		self.is_confidential |= later.is_confidential;
		let take = |text: &mut Option<String>, is_truncated: &mut bool, new, new_truncated| {
			if let Some(new) = new {
				*text = Some(new);
				*is_truncated = new_truncated;
			}
		};
		take(
			&mut self.input_text,
			&mut self.input_truncated,
			later.input_text,
			later.input_truncated,
		);
		take(
			&mut self.diff_text,
			&mut self.diff_truncated,
			later.diff_text,
			later.diff_truncated,
		);
		take(
			&mut self.output_text,
			&mut self.output_truncated,
			later.output_text,
			later.output_truncated,
		);
		self.sources.append(&mut later.sources);
		if self.is_confidential {
			for (text, is_truncated) in [
				(&mut self.diff_text, &mut self.diff_truncated),
				(&mut self.output_text, &mut self.output_truncated),
			] {
				if let Some(text) = text {
					*text = REDACTED.into();
					*is_truncated = false;
				}
			}
		}
	}
}

text_enum! {
	/// Why the texts of a step can or cannot be read.
	pub enum ContentState {
		Available => "available",
		/// The step has none, or was recorded before they were kept.
		Empty => "empty",
		/// The Task ended too long ago.
		Expired => "expired",
		/// What they show was withdrawn or deleted.
		Withdrawn => "withdrawn",
	}
}

/// What a person reads who opens a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunActivityDetail {
	pub activity_id: ActivityId,
	pub run_id: RunId,
	pub state: ContentState,
	pub input_text: Option<String>,
	pub diff_text: Option<String>,
	pub output_text: Option<String>,
	pub input_truncated: bool,
	pub diff_truncated: bool,
	pub output_truncated: bool,
}

impl RunActivityDetail {
	/// How long after the end of its Task the texts of a step are kept.
	pub fn retention() -> Duration {
		Duration::days(30)
	}

	/// `had_text` is what the step itself tells. If there is none any more, somebody took back
	/// what it came from.
	pub fn read(
		(activity_id, run_id): (ActivityId, RunId),
		content: Option<RunActivityContent>,
		had_text: bool,
		is_withdrawn: bool,
		task_ended_at: Option<DateTime<Utc>>,
		now: DateTime<Utc>,
	) -> Self {
		let content = content.filter(RunActivityContent::has_text);
		let state = if is_withdrawn {
			ContentState::Withdrawn
		} else if task_ended_at.is_some_and(|end| end <= now - Self::retention()) {
			ContentState::Expired
		} else if content.is_some() {
			ContentState::Available
		} else if had_text {
			ContentState::Withdrawn
		} else {
			ContentState::Empty
		};
		let mut detail = Self {
			activity_id,
			run_id,
			state,
			input_text: None,
			diff_text: None,
			output_text: None,
			input_truncated: false,
			diff_truncated: false,
			output_truncated: false,
		};
		if let (ContentState::Available, Some(content)) = (state, content) {
			detail.input_text = content.input_text;
			detail.diff_text = content.diff_text;
			detail.output_text = content.output_text;
			detail.input_truncated = content.input_truncated;
			detail.diff_truncated = content.diff_truncated;
			detail.output_truncated = content.output_truncated;
		}
		detail
	}
}

#[cfg(test)]
mod tests;
