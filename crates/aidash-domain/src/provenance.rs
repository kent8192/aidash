//! What a Run may read, and why (ADR 0221).
//!
//! Every write of content names an [`Audience`]. [`deliver`] turns that write into
//! Run Inputs ([`InputEdge`]), one per Run the content reaches; [`admit`] gives a Run
//! that joins later the earlier content of its Audiences. These are the only two
//! functions that decide who receives content.
//!
//! A Run may then read only what it received or wrote itself ([`shows`]), and
//! [`Recheck`] walks the Run's reads, and the reads of every Run whose output it
//! read, along Run Inputs only. It never consults Thread membership.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The kind of a recorded read. The names match `authorization_run_reads.resource_kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
	Message,
	Task,
	Run,
	Memory,
	Artifact,
	Generation,
	Conversation,
	WorkspaceEvents,
	DriveFile,
	Attachment,
}

impl ContentKind {
	pub const ALL: [Self; 10] = [
		Self::Message,
		Self::Task,
		Self::Run,
		Self::Memory,
		Self::Artifact,
		Self::Generation,
		Self::Conversation,
		Self::WorkspaceEvents,
		Self::DriveFile,
		Self::Attachment,
	];

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Message => "message",
			Self::Task => "task",
			Self::Run => "run",
			Self::Memory => "memory",
			Self::Artifact => "artifact",
			Self::Generation => "generation",
			Self::Conversation => "conversation",
			Self::WorkspaceEvents => "workspace_events",
			Self::DriveFile => "drive_file",
			Self::Attachment => "attachment",
		}
	}

	pub fn parse(value: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|kind| kind.as_str() == value)
	}
}

/// One readable record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Content {
	pub kind: ContentKind,
	pub id: Uuid,
}

impl Content {
	pub fn new(kind: ContentKind, id: Uuid) -> Self {
		Self { kind, id }
	}
}

/// Who a piece of content reaches. Every path that writes content chooses one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "scope", content = "id", rename_all = "snake_case")]
pub enum Audience {
	/// One Run: a Work Queue notice, a wake, a Work Queue Delivery to its recipient, a Run's
	/// own Task, a recalled memory fact, or a Run admitted from another Node.
	Run(Uuid),
	/// The Participants of one Work Queue Item. Nothing written here leaves the Item except
	/// through a Work Queue Delivery, which is a new write to `Run(recipient)`.
	Item(Uuid),
	/// The creator and the members of one Subnode.
	Subnode(Uuid),
	/// The Participants of one Thread.
	Thread(Uuid),
}

/// Whether a reader's recheck follows a Run Input to the reads of the content's producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Walk {
	/// The reader's recheck also checks what the producer read.
	Producer,
	/// A Task a Subnode's creator gives the Subnode reaches its members without a recheck of
	/// what the creator read (ADR 0110). Nothing else is cut.
	Cut,
}

/// One Run Input: `content` reached `run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct InputEdge {
	pub run: Uuid,
	pub content: Content,
	pub walk: Walk,
}

/// One write of content, as [`deliver`] and [`admit`] need it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
	pub content: Content,
	/// The Run that wrote it; `None` for a person or the system.
	pub producer: Option<Uuid>,
	pub audience: Audience,
	/// A Task the Subnode's creator hands to the Subnode (ADR 0110).
	pub subnode_handoff: bool,
}

impl Publication {
	fn walk(&self) -> Walk {
		let handoff = self.subnode_handoff
			&& self.content.kind == ContentKind::Task
			&& self.producer.is_some()
			&& matches!(self.audience, Audience::Subnode(_) | Audience::Item(_));
		if handoff { Walk::Cut } else { Walk::Producer }
	}

	fn edge(&self, run: Uuid) -> Option<InputEdge> {
		// The producer owns its output; it is never its own Run Input.
		(self.producer != Some(run)).then(|| InputEdge {
			run,
			content: self.content,
			walk: self.walk(),
		})
	}
}

/// The Run Inputs one write creates. `members` are the Runs in the Audience at the moment of
/// the write; for [`Audience::Run`] they are ignored and the named Run is the only recipient.
pub fn deliver(publication: &Publication, members: &BTreeSet<Uuid>) -> Vec<InputEdge> {
	match publication.audience {
		Audience::Run(run) => publication.edge(run).into_iter().collect(),
		_ => members
			.iter()
			.filter_map(|run| publication.edge(*run))
			.collect(),
	}
}

/// The Run Inputs a Run receives when it joins `audiences`: every earlier write to one of them.
/// A [`Audience::Run`] write never reaches a Run it did not name.
pub fn admit(run: Uuid, audiences: &BTreeSet<Audience>, history: &[Publication]) -> Vec<InputEdge> {
	history
		.iter()
		.filter(|publication| match publication.audience {
			Audience::Run(named) => named == run && audiences.contains(&publication.audience),
			audience => audiences.contains(&audience),
		})
		.filter_map(|publication| publication.edge(run))
		.collect()
}

/// What one Run received and wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
	pub inputs: BTreeMap<Content, Walk>,
	pub outputs: BTreeSet<Content>,
}

impl Ledger {
	/// Record a Run Input. Two Run Inputs of the same content keep the one that walks the
	/// producer: a cut is an exception and never hides a second, ordinary delivery.
	pub fn receive(&mut self, edge: &InputEdge) {
		let walk = self.inputs.entry(edge.content).or_insert(edge.walk);
		if edge.walk == Walk::Producer {
			*walk = Walk::Producer;
		}
	}
}

/// Whether a Run may see `content` in its snapshot and record it as a read: it received it, or
/// wrote it.
pub fn shows(ledger: &Ledger, content: &Content) -> bool {
	ledger.outputs.contains(content) || ledger.inputs.contains_key(content)
}

/// The current policy answer for one read, decided under the authority of the Run whose
/// recheck this is, never under the producer's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Policy {
	Allowed,
	Revoked {
		check: String,
		subject: String,
	},
	/// A Node that does not answer has not refused (ADR 0117).
	Unconfirmed {
		node: String,
	},
	/// The record no longer exists or was withdrawn; no change of authority brings it back.
	Removed,
}

/// One recorded read, with what the caller looked up for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
	pub content: Content,
	pub policy: Policy,
	/// The Runs that wrote `content`.
	pub producers: Vec<Uuid>,
}

/// Everything a recheck needs about one Run on the walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
	pub run: Uuid,
	/// The answer for the Run's own gates (definitions, remote reads, semantic reads).
	pub gates: Policy,
	pub reads: Vec<Read>,
	pub ledger: Ledger,
}

/// The outcome of a Read Recheck.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
	Allow,
	/// `run` read `content` that was neither delivered to it nor written by it. This is a
	/// writer bug, never a revoked permission.
	NotDelivered {
		run: Uuid,
		content: Content,
	},
	PolicyRevoked {
		run: Uuid,
		check: String,
		subject: String,
	},
	Unconfirmed {
		run: Uuid,
		node: String,
	},
	/// A read source is gone. Reported only when nothing refuses (#1430).
	Removed {
		run: Uuid,
		content: Option<Content>,
	},
}

/// What a [`Recheck`] needs next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
	/// Feed the [`Journal`] of this Run.
	Journal(Uuid),
	Done(Verdict),
}

/// A Read Recheck without IO: ask [`Recheck::step`] which journal it needs and feed it.
#[derive(Clone, Debug)]
pub struct Recheck {
	pending: Vec<Uuid>,
	visited: BTreeSet<Uuid>,
	unconfirmed: Option<Verdict>,
	removed: Option<Verdict>,
	refused: Option<Verdict>,
}

impl Recheck {
	pub fn start(run: Uuid) -> Self {
		Self {
			pending: vec![run],
			visited: BTreeSet::new(),
			unconfirmed: None,
			removed: None,
			refused: None,
		}
	}

	pub fn step(&mut self) -> Step {
		if let Some(refused) = &self.refused {
			return Step::Done(refused.clone());
		}
		while let Some(run) = self.pending.pop() {
			if self.visited.insert(run) {
				return Step::Journal(run);
			}
		}
		Step::Done(
			self.unconfirmed
				.clone()
				.or_else(|| self.removed.clone())
				.unwrap_or(Verdict::Allow),
		)
	}

	pub fn feed(&mut self, journal: Journal) {
		if self.refused.is_some() {
			return;
		}
		let run = journal.run;
		if self.answer(run, &journal.gates, None) {
			return;
		}
		for read in journal.reads {
			if journal.ledger.outputs.contains(&read.content) {
				continue;
			}
			let Some(walk) = journal.ledger.inputs.get(&read.content) else {
				self.refused = Some(Verdict::NotDelivered {
					run,
					content: read.content,
				});
				return;
			};
			if self.answer(run, &read.policy, Some(read.content)) {
				return;
			}
			if *walk == Walk::Producer {
				self.pending.extend(
					read.producers
						.iter()
						.copied()
						.filter(|producer| *producer != run),
				);
			}
		}
	}

	/// Record a policy answer; true when it refuses and the walk ends.
	fn answer(&mut self, run: Uuid, policy: &Policy, content: Option<Content>) -> bool {
		match policy {
			Policy::Allowed => false,
			Policy::Revoked { check, subject } => {
				self.refused = Some(Verdict::PolicyRevoked {
					run,
					check: check.clone(),
					subject: subject.clone(),
				});
				true
			}
			Policy::Unconfirmed { node } => {
				self.unconfirmed.get_or_insert(Verdict::Unconfirmed {
					run,
					node: node.clone(),
				});
				false
			}
			Policy::Removed => {
				self.removed
					.get_or_insert(Verdict::Removed { run, content });
				false
			}
		}
	}
}

/// Run a whole recheck against a synchronous lookup.
pub fn recheck(run: Uuid, mut journal: impl FnMut(Uuid) -> Journal) -> Verdict {
	let mut walk = Recheck::start(run);
	loop {
		match walk.step() {
			Step::Journal(run) => walk.feed(journal(run)),
			Step::Done(verdict) => return verdict,
		}
	}
}

#[cfg(test)]
mod tests;
