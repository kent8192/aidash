//! A Message delivered to one Run. Delivery references the shared record and
//! keeps the original author. A peer's words never become a human instruction.
use crate::ids::RunId;
use crate::message::Message;
use crate::task::TaskRun;
use crate::{Error, ForbiddenReason, Result};
use serde::Serialize;

/// An input page for the model. Rebuild it from the authorized Messages on
/// every read, including recovery. Only the host supplies the input sequence.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RunInput<'a> {
	seq: i64,
	run_id: RunId,
	#[serde(flatten)]
	message: &'a Message,
}

impl<'a> RunInput<'a> {
	pub fn for_run(run: &TaskRun, seq: i64, message: &'a Message) -> Result<Self> {
		if message.workspace_id != run.workspace_id || message.task_id != run.task_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if seq < 1 {
			return Err(Error::Invalid("Run input sequences start at one".into()));
		}
		Ok(Self {
			seq,
			run_id: run.id,
			message,
		})
	}
}

#[cfg(test)]
mod tests;
