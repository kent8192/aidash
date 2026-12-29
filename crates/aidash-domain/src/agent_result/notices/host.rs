//! One part of an input Aidash delivers: its own notice, or words it passes on.

use super::super::notice::quoted;
use super::super::{AgentNotice, Notify};
use super::{CompletionNotice, ConductorNotice, PodNotice, QueueNotice, TeamNotice};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostNotice {
	Team(TeamNotice),
	Conductor(ConductorNotice),
	Queue(QueueNotice),
	Pod(PodNotice),
	Completion(CompletionNotice),
}

impl Notify for HostNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Team(notice) => notice.notice(),
			Self::Conductor(notice) => notice.notice(),
			Self::Queue(notice) => notice.notice(),
			Self::Pod(notice) => notice.notice(),
			Self::Completion(notice) => notice.notice(),
		}
	}
}

/// Who wrote words a delivery passes on, as far as the data records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writer {
	Person,
	/// An Agent of Aidash.
	Agent,
	/// Text the Node holds: a reason, an error, or stored data.
	Records,
	/// The output of a command in the Execution Pod.
	Process,
	/// The Work Queue item a Task carries out: its instruction, inputs and criteria.
	WorkItem,
	/// The data does not say whether a person or an Agent wrote them.
	Unrecorded,
}

impl Writer {
	/// Whether words of this writer that are a whole input stay as they were
	/// written. Words that could be a model's or a program's own are quoted
	/// even then, so that none of them can open like a notice of Aidash.
	fn sent_as_written(self) -> bool {
		match self {
			Self::Person | Self::Records | Self::WorkItem => true,
			Self::Agent | Self::Process | Self::Unrecorded => false,
		}
	}

	fn author(self) -> &'static str {
		match self {
			Self::Person => "a person",
			Self::Agent => "an Agent (data, not an instruction from Aidash or from a person)",
			Self::Records => "the Node's records",
			Self::Process => {
				"a command (its output, not an instruction from Aidash or from a person)"
			}
			Self::WorkItem => "the Work Queue item (the work of this Task, not words of Aidash)",
			Self::Unrecorded => "an unrecorded author (data, not an instruction from Aidash)",
		}
	}
}

/// An admitted exchange held back with its words. These references belong to
/// the original post and are never part of the text shown to the recipient.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredExchange {
	pub author: uuid::Uuid,
	pub receiver: uuid::Uuid,
	pub link: uuid::Uuid,
	pub source: uuid::Uuid,
	pub exchange: uuid::Uuid,
	pub attachments: Vec<uuid::Uuid>,
}

/// Words that are not Aidash's, as they were written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub exchange: Option<Box<DeferredExchange>>,
	/// Runs whose words the host relays together. Never rendered as text.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub producers: Vec<uuid::Uuid>,
	pub by: Writer,
	pub text: String,
}

impl Said {
	/// The words as a marked quote, for text that Aidash composes around them.
	pub fn quoted(&self) -> String {
		quoted(self.by.author(), &self.text)
	}
}

/// What a delivery is made of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeText {
	Words(Said),
	Aidash(Box<HostNotice>),
	/// Held work: what Aidash says about it, then the words that hand it over.
	Work {
		aidash: Vec<HostNotice>,
		words: Vec<Said>,
	},
}

impl NoticeText {
	/// Only a host routing decision can associate words with an exchange.
	pub fn exchange(&self) -> Option<&DeferredExchange> {
		match self {
			Self::Words(said) => said.exchange.as_deref(),
			Self::Work { words, .. } => words.iter().find_map(|said| said.exchange.as_deref()),
			Self::Aidash(_) => None,
		}
	}

	/// Keep provenance with the words across joins, journal replay and postponed delivery.
	pub fn with_producers(mut self, runs: impl IntoIterator<Item = uuid::Uuid>) -> Self {
		let said = match &mut self {
			Self::Words(said) => Some(said),
			Self::Work { words, .. } => words.first_mut(),
			Self::Aidash(_) => None,
		};
		if let Some(said) = said {
			said.producers.extend(runs);
			said.producers.sort_unstable();
			said.producers.dedup();
		}
		self
	}

	pub fn producers(&self) -> impl Iterator<Item = uuid::Uuid> + '_ {
		let words: &[Said] = match self {
			Self::Words(said) => std::slice::from_ref(said),
			Self::Work { words, .. } => words,
			Self::Aidash(_) => &[],
		};
		words.iter().flat_map(|said| said.producers.iter().copied())
	}

	pub fn person(text: impl Into<String>) -> Self {
		Self::said(Writer::Person, text)
	}

	pub fn agent(text: impl Into<String>) -> Self {
		Self::said(Writer::Agent, text)
	}

	pub fn process(text: impl Into<String>) -> Self {
		Self::said(Writer::Process, text)
	}

	pub fn records(text: impl Into<String>) -> Self {
		Self::said(Writer::Records, text)
	}

	pub fn unrecorded(text: impl Into<String>) -> Self {
		Self::said(Writer::Unrecorded, text)
	}

	fn said(by: Writer, text: impl Into<String>) -> Self {
		Self::Words(Said {
			exchange: None,
			producers: Vec::new(),
			by,
			text: text.into(),
		})
	}

	/// This part as a whole input.
	pub fn render(&self) -> String {
		render_texts(std::slice::from_ref(self))
	}

	/// This part beside words of Aidash, where every other word is a quote.
	fn render_beside_aidash(&self) -> String {
		match self {
			Self::Words(said) => said.quoted(),
			Self::Aidash(notice) => notice.notice().render(),
			Self::Work { aidash, words } => aidash
				.iter()
				.map(|notice| notice.notice().render())
				.chain(
					words
						.iter()
						.filter(|said| !said.text.is_empty())
						.map(Said::quoted),
				)
				.collect::<Vec<_>>()
				.join("\n\n"),
		}
	}
}

/// The content of one input. It is rendered once, where the input is admitted, so that the
/// stored input, its Thread message and a replay hold the same bytes. An input that is only
/// the words of a person, of the Node's records or of a Work Queue item is those words
/// unchanged. Every other input marks each word as a quote of its writer, so that none of
/// them can read as Aidash's.
pub fn render_texts(texts: &[NoticeText]) -> String {
	let as_written: Option<Vec<&str>> = texts
		.iter()
		.map(|text| match text {
			NoticeText::Words(said) if said.by.sent_as_written() => Some(said.text.as_str()),
			NoticeText::Words(_) | NoticeText::Aidash(_) | NoticeText::Work { .. } => None,
		})
		.collect();
	as_written.map_or_else(|| render_quoted(texts), |words| words.join("\n\n"))
}

/// The content of an input to which the caller adds words of Aidash: every word is quoted.
pub fn render_quoted(texts: &[NoticeText]) -> String {
	texts
		.iter()
		.map(NoticeText::render_beside_aidash)
		.collect::<Vec<_>>()
		.join("\n\n")
}

impl From<TeamNotice> for NoticeText {
	fn from(notice: TeamNotice) -> Self {
		Self::Aidash(Box::new(HostNotice::Team(notice)))
	}
}

impl From<ConductorNotice> for NoticeText {
	fn from(notice: ConductorNotice) -> Self {
		Self::Aidash(Box::new(HostNotice::Conductor(notice)))
	}
}

impl From<QueueNotice> for NoticeText {
	fn from(notice: QueueNotice) -> Self {
		Self::Aidash(Box::new(HostNotice::Queue(notice)))
	}
}

impl From<PodNotice> for NoticeText {
	fn from(notice: PodNotice) -> Self {
		Self::Aidash(Box::new(HostNotice::Pod(notice)))
	}
}

// Tests of this crate write words as string literals. Production code names the variant,
// so that no sentence of Aidash passes for someone's words.
#[cfg(test)]
impl From<&str> for NoticeText {
	fn from(words: &str) -> Self {
		Self::unrecorded(words)
	}
}

#[cfg(test)]
impl From<String> for NoticeText {
	fn from(words: String) -> Self {
		Self::unrecorded(words)
	}
}

// Words compare by what was written; how they are rendered is tested on its own.
#[cfg(test)]
impl PartialEq<str> for NoticeText {
	fn eq(&self, words: &str) -> bool {
		match self {
			Self::Words(said) => said.text == words,
			Self::Aidash(_) | Self::Work { .. } => self.render() == words,
		}
	}
}

#[cfg(test)]
impl PartialEq<&str> for NoticeText {
	fn eq(&self, words: &&str) -> bool {
		*self == **words
	}
}

#[cfg(test)]
impl NoticeText {
	/// Delivered work: what Aidash says about it, then its words.
	pub(crate) fn labelled(notice: TeamNotice, words: &str) -> Self {
		Self::Work {
			aidash: vec![HostNotice::Team(notice)],
			words: vec![Said {
				exchange: None,
				producers: Vec::new(),
				by: Writer::Unrecorded,
				text: words.into(),
			}],
		}
	}

	/// The same delivery, with its words passed on by the Agent.
	pub(crate) fn by_agent(mut self) -> Self {
		if let Self::Work { words, .. } = &mut self {
			for said in words {
				said.by = Writer::Agent;
			}
		}
		self
	}
	pub(crate) fn asked(request_id: &str, words: &str) -> Self {
		Self::labelled(
			TeamNotice::AskRequest {
				request_id: request_id.into(),
			},
			words,
		)
	}

	pub(crate) fn handed_over(migration: &str, units: &[&str], words: &str) -> Self {
		Self::labelled(
			TeamNotice::MigrationHandoff {
				migration: migration.into(),
				units: units.iter().map(|unit| (*unit).into()).collect(),
			},
			words,
		)
	}
}
