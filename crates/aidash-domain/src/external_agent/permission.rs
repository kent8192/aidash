//! What an External Agent harness asks permission for, and which Aidash action
//! decides it (decision 32 of #1468).
//!
//! A harness names the kind of tool call it wants to make (an ACP tool kind).
//! Aidash decides it by the person's Approval Mode and Approval Rules for the
//! action its own tools use for the same thing. A kind with no such action is
//! asked of the person, never allowed silently.

use serde::{Deserialize, Serialize};

/// The Aidash action whose Approval Mode and Approval Rules decide a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionAction {
	FileRead,
	FileWrite,
	Command,
	NetworkFetch,
	/// No Aidash action stands for it: the person is asked.
	AskPerson,
}

impl PermissionAction {
	/// The name an approval rule and an approval record use for the action.
	pub const fn name(self) -> &'static str {
		match self {
			Self::FileRead => "file_read",
			Self::FileWrite => "file_write",
			Self::Command => "command",
			Self::NetworkFetch => "network_fetch",
			Self::AskPerson => "ask_person",
		}
	}

	/// Whether an approval rule or mode may decide it. `AskPerson` is always
	/// asked, whatever the person's mode says.
	pub const fn decidable_in_advance(self) -> bool {
		!matches!(self, Self::AskPerson)
	}
}

/// Map an ACP tool kind (`read`, `edit`, ...). The kind is optional on the wire
/// and a harness may send one this build does not know: both are asked.
pub fn action_of(kind: Option<&str>) -> PermissionAction {
	match kind {
		Some("read" | "search") => PermissionAction::FileRead,
		Some("edit" | "delete" | "move") => PermissionAction::FileWrite,
		Some("execute") => PermissionAction::Command,
		Some("fetch") => PermissionAction::NetworkFetch,
		// think, switch_mode, other, anything unknown, and no kind at all.
		_ => PermissionAction::AskPerson,
	}
}

/// How a request ends. Only an allow decision gives `AllowOnce`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
	AllowOnce,
	RejectOnce,
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
}
