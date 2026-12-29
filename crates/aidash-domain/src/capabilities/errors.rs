use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
/// Code of a command or Python cell stopped at its Time Limit.
pub const COMMAND_TIMED_OUT: &str = "COMMAND_TIMED_OUT";
/// Code of an error stored as plain text that names no code of its own. Such
/// text says what could not be verified, never that a revision conflicted.
pub const EXECUTION_UNVERIFIED: &str = "EXECUTION_UNVERIFIED";
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityError {
	pub code: String,
	pub message: String,
	pub retryable: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub details: Option<Value>,
}
fn bounded(value: &str) -> String {
	value.chars().take(2048).collect()
}
pub const BACKGROUND_LIMIT_PREFIX: &str =
	"BACKGROUND_TIME_LIMIT_EXCEEDED: the Background time limit ceiling is ";

/// The code a message opens with, as in `STORAGE_QUOTA: the volume is full`.
fn leading_code(message: &str) -> Option<&str> {
	let prefix = message.split([':', ' ']).next().unwrap_or_default();
	(!prefix.is_empty()
		&& prefix
			.bytes()
			.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
	.then_some(prefix)
}
/// A command or Python cell that Aidash stopped at its Time Limit.
pub struct TimedOut {
	pub limit_seconds: u64,
	pub maximum_seconds: u64,
	pub python: bool,
}

impl CapabilityError {
	/// `retryable: false` alone did not stop an Agent repeating a stopped command, so the
	/// message says that it will stop the same way. The Scratch Space stays on disk for later calls.
	pub fn command_timed_out(stop: &TimedOut) -> Self {
		let longer = if stop.limit_seconds < stop.maximum_seconds {
			format!("raise timeout_seconds (at most {}), ", stop.maximum_seconds)
		} else {
			String::new()
		};
		let pieces = if stop.python {
			"shorter cells"
		} else {
			"shorter commands"
		};
		Self {
			code: COMMAND_TIMED_OUT.into(),
			message: format!(
				"Stopped at its {} s time limit. The Scratch Space keeps what the command wrote. Running it again unchanged will stop the same way: {longer}split it into {pieces} or print progress.",
				stop.limit_seconds,
			),
			retryable: false,
			details: Some(json!({"limit_seconds": stop.limit_seconds})),
		}
	}
	pub fn message(status: u16, message: &str) -> Self {
		let code = leading_code(message).unwrap_or(match status {
			400 | 413 | 415 | 422 => "INVALID_INPUT",
			401 => "UNAUTHORIZED",
			403 => "FORBIDDEN",
			404 => "NOT_FOUND",
			409 => "CONFLICT",
			429 => "RATE_LIMITED",
			_ => "CAPABILITY_UNAVAILABLE",
		});
		Self {
			code: code.into(),
			message: bounded(message),
			retryable: matches!(status, 429 | 503),
			details: message
				.strip_prefix(BACKGROUND_LIMIT_PREFIX)
				.and_then(|ceiling| ceiling.parse::<u64>().ok())
				.map(|ceiling| json!({"maximum_seconds": ceiling})),
		}
	}
	pub fn stored(value: &Value) -> Option<Self> {
		// An empty diagnostic says nothing, so the exit code stands alone.
		if value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty()) {
			return None;
		}
		if let Ok(mut error) = serde_json::from_value::<Self>(value.clone()) {
			error.message = bounded(&error.message);
			return Some(error);
		}
		if let Some(kind) = value["type"].as_str() {
			return Some(Self {
				code: "PYTHON_ERROR".into(),
				message: bounded(value["message"].as_str().unwrap_or("Python failed")),
				retryable: false,
				details: Some(json!({"type":bounded(kind)})),
			});
		}
		if let Some(code) = value["code"].as_str() {
			return Some(Self {
				code: bounded(code),
				message: bounded(value["message"].as_str().unwrap_or("Execution stopped")),
				retryable: false,
				details: None,
			});
		}
		let message = value
			.as_str()
			.unwrap_or("Execution could not be verified; inspect the operation before retrying.");
		let mut error = Self::message(409, message);
		if leading_code(message).is_none() {
			error.code = EXECUTION_UNVERIFIED.into();
		}
		Some(error)
	}
}
#[cfg(test)]
mod tests;
