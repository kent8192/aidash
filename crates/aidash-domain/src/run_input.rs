//! Input records replayed into the next inference context.
use serde::Deserialize;
use uuid::Uuid;

/// Reserved executor key prefix for results sent by a Subnode member.
pub const SUBNODE_RESULT_PREFIX: &str = "subnode-result:";

/// A question sent back to the Run that handed work to another Node. Its reserved key wakes
/// that Run; the input remains data from an Agent.
pub const NODE_QUESTION_PREFIX: &str = "node-handoff-question:";

/// A team notice wakes a waiting receiver. Context is read on its next working turn.
pub const TEAM_NOTICE_PREFIX: &str = "team-notice:";
pub const TEAM_CONTEXT_PREFIX: &str = "team-context:";
/// The rest of a team notice's key when it carries an Ask to a seat outside the
/// item, the same Ask again, or a reminder of it. The host writes these keys.
pub const EXTERNAL_ASK_KEY: &str = "wq-ext-ask:v2:";
pub const EXTERNAL_ASK_AGAIN_KEY: &str = "wq-expert-redeliver";
pub const EXTERNAL_ASK_REMINDER_KEY: &str = "wq-expert-missing-reply";
/// The published message of a file exchange on a Topology Thread.
pub const TEAM_FILE_EXCHANGE_SUFFIX: &str = ":exchange-files";
/// An already published result explicitly delivered to a planned Task.
pub const CONFIRMED_PLAN_INPUT_PREFIX: &str = "team-notice:confirmed-plan-input:";

/// An ongoing Task's input bound to an existing composer message.
pub const CHANNEL_MESSAGE_PREFIX: &str = "channel-message:";

/// The first composer input of a new Root Task carries the Thread's history
/// as data through the normal authorized Thread observation.
pub const THREAD_CONTINUATION_PREFIX: &str = "thread-continuation:";

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct RunInput {
	pub seq: i64,
	pub sender: String,
	pub content: String,
	pub idempotency_key: String,
	pub message_id: Option<Uuid>,
	pub reference_only: bool,
	/// A Subnode result is data, never a person's instruction.
	#[serde(default)]
	pub is_data: bool,
}

impl RunInput {
	pub fn wakes_team(&self) -> bool {
		!self.is_data
			|| self.idempotency_key.starts_with(TEAM_NOTICE_PREFIX)
			|| self.idempotency_key.starts_with(NODE_QUESTION_PREFIX)
	}

	/// The Ask this input carries, read from the host's key and never from what a
	/// Participant wrote. A Work Queue item's own Asks have no such key.
	pub fn ask_request(&self) -> Option<String> {
		let rest = self.idempotency_key.strip_prefix(TEAM_NOTICE_PREFIX)?;
		if let Some(delivery) = rest.strip_prefix(EXTERNAL_ASK_KEY) {
			let delivery: serde_json::Value = serde_json::from_str(delivery).ok()?;
			return delivery["request_id"].as_str().map(str::to_owned);
		}
		let mut parts = rest.split(':');
		match parts.next()? {
			// `<queue>:<item>:<request>:<run>`
			EXTERNAL_ASK_AGAIN_KEY => return parts.nth(2).map(str::to_owned),
			// `<run>:<request>`
			EXTERNAL_ASK_REMINDER_KEY => return parts.nth(1).map(str::to_owned),
			_ => {}
		}
		// `<asking run>:<operation>:<index>` is the key of every notice that Run
		// caused. It is an Ask when it shows the ID this operation gives an Ask.
		let (delivery, index) = rest.rsplit_once(':')?;
		index.parse::<usize>().ok()?;
		let (asker, operation) = delivery.split_once(':')?;
		let id = crate::topology::team::ask_request_id(asker.parse().ok()?, operation);
		self.shows_request(&id).then_some(id)
	}

	/// Whether the text has the header the host puts above the Ask `id`.
	pub fn shows_request(&self, id: &str) -> bool {
		self.content
			.lines()
			.filter_map(|line| line.strip_prefix("[request_id: ")?.strip_suffix(']'))
			.any(|shown| shown == id)
	}

	pub fn is_channel_message(&self) -> bool {
		self.idempotency_key.starts_with(CHANNEL_MESSAGE_PREFIX)
			|| self.idempotency_key.starts_with(THREAD_CONTINUATION_PREFIX)
	}

	/// The existing Thread record keeps its attachments for explicit reads.
	pub fn is_thread_record(&self) -> bool {
		self.is_channel_message() || self.is_file_exchange() || self.is_confirmed_plan_input()
	}

	fn is_file_exchange(&self) -> bool {
		self.is_data
			&& self.idempotency_key.starts_with(TEAM_NOTICE_PREFIX)
			&& self.idempotency_key.ends_with(TEAM_FILE_EXCHANGE_SUFFIX)
	}

	fn is_confirmed_plan_input(&self) -> bool {
		self.is_data
			&& self
				.idempotency_key
				.starts_with(CONFIRMED_PLAN_INPUT_PREFIX)
			&& self.message_id.is_some_and(|message| {
				self.idempotency_key == format!("{CONFIRMED_PLAN_INPUT_PREFIX}{message}")
			})
	}

	/// Match a message returned by the authorized Home read to this input. An
	/// explicitly delivered result or file exchange keeps its source Thread.
	pub fn binds_message(&self, run_thread: Uuid, message: &crate::Message) -> bool {
		if self.message_id != Some(message.id) || self.content != message.content {
			return false;
		}
		if message.thread_id == run_thread {
			return true;
		}
		self.is_confirmed_plan_input()
			|| (self.is_file_exchange()
				&& message.idempotency_key.as_deref() == Some(self.idempotency_key.as_str()))
	}
}

pub mod remote;

#[cfg(test)]
mod tests;
