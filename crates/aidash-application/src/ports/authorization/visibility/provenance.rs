//! Provenance readers retain row scope and the current authority across the whole graph.
use crate::{
	Result,
	ports::{
		authorization::visibility::resources::ResourceVisibilityScope,
		federation::registry_reads::RemoteReads,
	},
};
use aidash_domain::{
	Conversation, Message, RunMetadata, Task, generation::requests::Request, registry::EntityRef,
	semantic::Failure,
};
use async_trait::async_trait;
use std::collections::BTreeSet;
use uuid::Uuid;
pub type RecordedRead = (Uuid, String, Uuid);
/// Why the sources of a Built-in Memory fact a Run recalled stopped a reader. The fact is judged
/// by its sources alone, never by who recalled it (#1449).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryCause {
	/// A source in this Thread is not readable to the reader.
	Thread(Uuid),
	/// The only sources are Drive files the reader may not read.
	File,
	/// The sources could not all be checked within the shared traversal bound.
	Bound,
	/// The fact names no source the reader could check.
	Unsourced,
	/// A recorded source was withdrawn or could no longer be resolved.
	Unavailable,
}
#[async_trait]
pub trait ReadProvenanceScope: ResourceVisibilityScope {
	/// Open the Subnode Threads that `run` created or works in while its reads
	/// are checked. An inherited authority otherwise reaches only its own
	/// Thread, and a Run's reads may lie in those (ADR 0110). Returns whether
	/// anything opened; a caller that got `true` calls [`Self::close_run_reads`]
	/// after that Run.
	async fn open_run_reads(&mut self, _run: Uuid) -> Result<bool> {
		Ok(false)
	}
	fn close_run_reads(&mut self) {}
	/// Mark `run` as the Run whose reads the walk now checks, returning the one it replaces.
	/// Checks that depend on which Run a record reached, such as file delivery, ask about this
	/// Run rather than the reader's own (#1430).
	fn enter_run(&mut self, _run: Uuid) -> Option<Uuid> {
		None
	}
	/// Restore the Run [`Self::enter_run`] replaced.
	fn leave_run(&mut self, _outer: Option<Uuid>) {}
	async fn registry_entries(&mut self, run: Uuid) -> Result<Vec<EntityRef>>;
	/// Whether the reader may read the definition `run` read: `registry.read` alone. A Catalog
	/// Approval decides use, never who may read what a Run produced (#769).
	async fn catalog_read(&mut self, run: Uuid, reference: &EntityRef) -> Result<()>;
	async fn remote_reads(&mut self, run: Uuid) -> Result<RemoteReads>;
	async fn semantic_reads(&mut self, run: Uuid) -> Result<bool>;
	/// Whether App API Aidash data reads recorded under `run` remain readable
	/// to the current reader (#1866 d4, d14).
	async fn app_reads_visible(&mut self, _run: Uuid) -> Result<bool> {
		Ok(true)
	}
	/// Why the [`Self::semantic_reads`] that just refused did, when the refusal came from the
	/// sources of a recalled Built-in Memory fact. Taking it clears it.
	fn take_memory_cause(&mut self) -> Option<MemoryCause> {
		None
	}
	async fn semantic_invalidity(
		&mut self,
		run: Uuid,
		_pending: &mut Vec<Uuid>,
	) -> Result<Option<Failure>> {
		Ok((!self.semantic_reads(run).await?).then_some(Failure::Authority))
	}
	/// The native local reader has no received-semantic journal; its foreign reader owns that check.
	async fn received_semantic(&mut self, _: Uuid) -> Result<bool> {
		Ok(true)
	}
	async fn sources(&mut self, run: Uuid) -> Result<Vec<RecordedRead>>;
	/// The records `run` produced itself. A Run's own writes are not its Read dependencies, so
	/// the walk skips them in `sources` at every depth, whether or not the row was recorded.
	async fn own_outputs(&mut self, _run: Uuid) -> Result<BTreeSet<RecordedRead>> {
		Ok(BTreeSet::new())
	}
	/// Whether this is the first time the walk in progress reaches `run`. A walk
	/// passes only if every Run it reaches passes, so one look at each is enough:
	/// a Run reached again either passed or will fail the walk anyway.
	fn first_visit(&mut self, _run: Uuid) -> bool {
		true
	}
	/// Load what these reads will ask for in advance, so a walk's statement count
	/// does not grow with the reads. A reader that only reads rows one at a time
	/// has nothing to do here, and the checks are the same either way.
	async fn prepare_sources(&mut self, _sources: &[RecordedRead]) -> Result<()> {
		Ok(())
	}
	/// Check remote output grants and return local producers for classified traversal.
	/// `None` means the output's remote provenance is not visible.
	async fn output_producers(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Option<Vec<Uuid>>>;
	/// Check current access to an immutable Drive entry used by a Run.
	async fn drive_source_visible(&mut self, _entry: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn source_task(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Task>>;

	async fn source_message(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Message>>;
	/// Resolve an extant attachment to its parent message for current-authority checks.
	async fn source_attachment_message(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Result<Option<Message>>;
	async fn source_run(&mut self, id: Uuid, thread: Uuid) -> Result<Option<RunMetadata>>;
	async fn source_conversation(&mut self, id: Uuid, thread: Uuid)
	-> Result<Option<Conversation>>;
	async fn source_generation(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Request>>;
	async fn run_base_visible(&mut self, run: &RunMetadata) -> Result<bool>;
	/// A recorded Run dependency may have no private memory reads to protect.
	async fn run_dependency_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.run_base_visible(run).await
	}
	/// Apply dependency resource policies while deferring Task producer journals.
	async fn classified_run_dependency_visible(
		&mut self,
		run: &RunMetadata,
		pending: &mut Vec<Uuid>,
	) -> Result<bool>;
	async fn generation_visible(&mut self, job: &Request) -> Result<bool>;
}

/// Producers retain the repository's ascending UUID order and exact resource scope.
#[async_trait]
pub trait LocalOutputScope: Send + super::RowOutcome {
	/// The Run whose authority reads, when a Run reads. Its own Read Recheck
	/// checks its Read dependencies, so its outputs are not walked again (#1058).
	fn reading_run(&self) -> Option<Uuid>;
	async fn producers(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>>;
	async fn producer_reads_visible(&mut self, run: Uuid) -> Result<bool>;
}
#[async_trait]
pub trait OutputScope: LocalOutputScope {
	async fn remote_grants(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Vec<Uuid>>;
	async fn grant_visible(&mut self, grant: Uuid) -> Result<bool>;
}
