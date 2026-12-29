//! Isolate the Workspace refusal raised by a child until its result is adopted.
use aidash_domain::ForbiddenReason;
use std::{cell::RefCell, future::Future};

/// Why the last check refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
	pub check: ForbiddenReason,
	/// The Workspace action that was refused.
	pub action: Option<String>,
	/// The denied subject, when it lies outside the Run's own subject chain.
	pub subject: Option<String>,
}

impl Note {
	pub fn new(check: ForbiddenReason, action: Option<&str>) -> Self {
		Self {
			check,
			action: action.map(str::to_owned),
			subject: None,
		}
	}
	pub fn subject(mut self, subject: Option<String>) -> Self {
		self.subject = subject;
		self
	}
}

tokio::task_local! {
	// Task-local values are immutable per scope, hence the cell.
	static NOTE: RefCell<Option<Note>>;
}

/// Record a refusal; the last one wins.
pub fn set(note: Note) {
	let _ = NOTE.try_with(|cell| *cell.borrow_mut() = Some(note));
}

/// Remove and return the note of the current scope, if there is a scope.
pub fn take() -> Option<Note> {
	NOTE.try_with(|cell| cell.borrow_mut().take())
		.ok()
		.flatten()
}

/// Run `work` in a scope of its own that inherits nothing, and return its output with the note
/// it left. Concurrent calls cannot see each other's notes.
pub async fn scoped<F: Future>(work: F) -> (F::Output, Option<Note>) {
	NOTE.scope(RefCell::new(None), async {
		let output = work.await;
		(output, take())
	})
	.await
}

/// Run `work` in a scope of its own and leave the note in it for [`take`] calls made by `work`.
pub async fn within<F: Future>(work: F) -> F::Output {
	NOTE.scope(RefCell::new(None), work).await
}
