//! One part of an input Aidash delivers: its own notice, or words it passes on.

use super::super::{AgentNotice, Notify};
use super::{ConductorNotice, PodNotice, QueueNotice, TeamNotice};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostNotice {
	Team(TeamNotice),
	Conductor(ConductorNotice),
	Queue(QueueNotice),
	Pod(PodNotice),
}

impl Notify for HostNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Team(notice) => notice.notice(),
			Self::Conductor(notice) => notice.notice(),
			Self::Queue(notice) => notice.notice(),
			Self::Pod(notice) => notice.notice(),
		}
	}
}

/// What a delivery is made of. The input's sender names who wrote its words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeText {
	/// Words of a person or an Agent, as they were written.
	Words(String),
	Aidash(Box<HostNotice>),
	/// Held work: what Aidash says about it, then the words that hand it over.
	Work {
		aidash: Vec<HostNotice>,
		words: String,
	},
}

impl NoticeText {
	pub fn render(&self) -> String {
		match self {
			Self::Words(words) => words.clone(),
			Self::Aidash(notice) => notice.notice().render(),
			Self::Work { aidash, words } => aidash
				.iter()
				.map(|notice| notice.notice().render())
				.chain((!words.is_empty()).then(|| words.clone()))
				.collect::<Vec<_>>()
				.join("\n\n"),
		}
	}
}

/// The content of one input. It is rendered once, where the input is admitted, so that the
/// stored input, its Thread message and a replay hold the same bytes.
pub fn render_texts(texts: &[NoticeText]) -> String {
	texts
		.iter()
		.map(NoticeText::render)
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
		Self::Words(words.into())
	}
}

#[cfg(test)]
impl From<String> for NoticeText {
	fn from(words: String) -> Self {
		Self::Words(words)
	}
}

#[cfg(test)]
impl PartialEq<str> for NoticeText {
	fn eq(&self, words: &str) -> bool {
		self.render() == words
	}
}

#[cfg(test)]
impl PartialEq<&str> for NoticeText {
	fn eq(&self, words: &&str) -> bool {
		self.render() == *words
	}
}

#[cfg(test)]
impl NoticeText {
	/// Delivered work: what Aidash says about it, then its words.
	pub(crate) fn labelled(notice: TeamNotice, words: &str) -> Self {
		Self::Work {
			aidash: vec![HostNotice::Team(notice)],
			words: words.into(),
		}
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
