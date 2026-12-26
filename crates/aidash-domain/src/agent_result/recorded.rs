//! Reading a stored result back.

use super::{AgentStatus, REPORTED_WAIT, Statement};
use crate::context::offload::{MAX_MARKER_HEAD_CHARS, headless_marker};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

/// The key a cut quote holds its Journal reference under. Only Aidash writes it: a quote
/// holds an author and a text.
const OFFLOADED: &str = "offloaded";

/// What a reader may ask of a stored result. It cannot be turned back into an
/// [`Explanation`](super::Explanation), so stored text never becomes a
/// [`Statement`](super::Statement) again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Recorded<'a> {
	status: AgentStatus,
	/// The `data` of `done` and `waiting`.
	data: Option<&'a Value>,
	/// The `error.code` of the other three.
	code: Option<&'a str>,
	/// The `error.may_have_run` of the other three.
	may_have_run: Option<bool>,
}

impl<'a> Recorded<'a> {
	/// `None` when `value` is not an Agent result: its `status` is not one of the five, or the
	/// status's `data` or `error.code` is missing.
	pub fn read(value: &'a Value) -> Option<Self> {
		let status = AgentStatus::deserialize(value.get("status")?).ok()?;
		let (data, code, may_have_run) = match status {
			AgentStatus::Done | AgentStatus::Waiting => (Some(value.get("data")?), None, None),
			AgentStatus::Rejected | AgentStatus::Failed | AgentStatus::Uncertain => {
				let error = value.get("error")?;
				(
					None,
					Some(error.get("code")?.as_str()?),
					error.get("may_have_run").and_then(Value::as_bool),
				)
			}
		};
		Some(Self {
			status,
			data,
			code,
			may_have_run,
		})
	}

	pub fn status(self) -> AgentStatus {
		self.status
	}

	pub fn data(self) -> Option<&'a Value> {
		self.data
	}

	pub fn code(self) -> Option<&'a str> {
		self.code
	}

	/// Whether the result itself says that nothing ran.
	pub fn nothing_ran(self) -> bool {
		self.may_have_run == Some(false)
	}

	/// The code the repeat guard compares, as [`AgentResult::repeat_code`] gives it before
	/// the result is stored.
	///
	/// [`AgentResult::repeat_code`]: super::AgentResult::repeat_code
	pub fn repeat_code(self) -> Option<&'a str> {
		match self.status {
			AgentStatus::Rejected => self.code,
			AgentStatus::Done
			| AgentStatus::Waiting
			| AgentStatus::Failed
			| AgentStatus::Uncertain => None,
		}
	}
}

/// The value a reader of a tool's own fields looks at: the `data` of a stored success, and
/// otherwise `value` itself, so that a stored error still shows its `error`.
pub fn payload(value: &Value) -> &Value {
	Recorded::read(value)
		.and_then(Recorded::data)
		.unwrap_or(value)
}

pub fn payload_mut(value: &mut Value) -> &mut Value {
	if Recorded::read(value).and_then(Recorded::data).is_none() {
		return value;
	}
	value
		.get_mut("data")
		.expect("Recorded::read found the data")
}

/// Whether a stored result is an error, which holds no `data`.
pub fn is_error(value: &Value) -> bool {
	Recorded::read(value).is_some_and(|recorded| recorded.data().is_none())
}

/// Stand a shorter form in for the content of a stored result, whose original the Context
/// Journal holds at `seq`, and say whether it did. A success keeps its status and holds
/// `replacement` of its content in `data`. An error keeps everything Aidash says and whom it
/// quotes, so that the model still reads why: only long quoted words are cut.
pub fn replace_content(
	result: &mut Value,
	seq: u64,
	replacement: impl FnOnce(&Value) -> Value,
) -> bool {
	if is_error(result) {
		return shorten_quotes(result, seq);
	}
	let content = payload_mut(result);
	let new = replacement(content);
	if new.to_string().len() >= content.to_string().len() {
		return false;
	}
	*content = new;
	true
}

/// Cut each long quote of an error to a preview of its words, with the Journal reference
/// beside it rather than inside the quoted text. A quote already cut is left as it is.
fn shorten_quotes(result: &mut Value, seq: u64) -> bool {
	let Some(quotes) = result
		.pointer_mut("/error/quotes")
		.and_then(Value::as_array_mut)
	else {
		return false;
	};
	let mut shortened = false;
	for quote in quotes {
		if quote.get(OFFLOADED).is_some() {
			continue;
		}
		let Some(text) = quote.get("text").and_then(Value::as_str) else {
			continue;
		};
		let preview: String = text.chars().take(MAX_MARKER_HEAD_CHARS).collect();
		let mut cut = serde_json::Map::new();
		if let Some(author) = quote.get("author") {
			cut.insert("author".into(), author.clone());
		}
		cut.insert("text".into(), preview.into());
		cut.insert(OFFLOADED.into(), headless_marker(seq));
		let cut = Value::Object(cut);
		if cut.to_string().len() < quote.to_string().len() {
			*quote = cut;
			shortened = true;
		}
	}
	shortened
}

/// Whether an error quotes words the Context Journal holds in full and the result does not.
pub fn has_offloaded_quote(value: &Value) -> bool {
	is_error(value)
		&& value
			.pointer("/error/quotes")
			.and_then(Value::as_array)
			.is_some_and(|quotes| quotes.iter().any(|quote| quote.get(OFFLOADED).is_some()))
}

/// State again how a stored success stands: whether its call still waits, and for how long it
/// did. An error stays what it is, and a value that is not an Agent result is left alone.
pub fn restate(envelope: &mut Value, waiting: bool, waited: Duration) {
	let Some(status) = Recorded::read(envelope).map(Recorded::status) else {
		return;
	};
	let Some(fields) = envelope.as_object_mut() else {
		return;
	};
	match status {
		AgentStatus::Done | AgentStatus::Waiting => {
			let status = if waiting { "waiting" } else { "done" };
			fields.insert("status".into(), status.into());
		}
		AgentStatus::Rejected | AgentStatus::Failed | AgentStatus::Uncertain => {}
	}
	if waited >= REPORTED_WAIT {
		fields.insert("waited_seconds".into(), waited.as_secs().into());
	}
}

/// Put what Aidash says about the Run beside a stored result.
pub fn add_notice(envelope: &mut Value, notice: Statement) {
	if let Some(fields) = envelope.as_object_mut() {
		fields.insert("notice".into(), notice.as_str().into());
	}
}
