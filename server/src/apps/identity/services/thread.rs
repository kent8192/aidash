//! Transactional thread access for authenticated subjects. Thread read
//! permission opens the thread; each contained resource and event requires
//! its own read permission. Run contents retain their source read requirements.
use super::{access::Access, identity::SubjectIdentity};
use crate::{
	Result, apps::execution::serializers::state::StateResponse, config::DeploymentIdentity,
	domain::*, store::Store,
};
use aidash_application::OutsideTx;
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamCheck {
	Open,
	Idle,
}

#[derive(Clone)]
pub struct Threads {
	pub store: Store,
	pub identity: SubjectIdentity,
}

impl Access {
	/// Evaluate both stream actions from one locked ownership read. Each call
	/// still uses this transaction's current credential and policy snapshot.
	pub(crate) async fn event_threads(&mut self, selected: Option<Uuid>) -> Result<Vec<Uuid>> {
		aidash_application::authorization::threads::event_threads(
			&mut crate::bootstrap::run_visibility_scope(self),
			selected,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn create_thread(
		&mut self,
		store: &Store,
		title: &str,
		node: Option<&aidash_domain::nodes::NodeName>,
		scratch_space_id: Option<Uuid>,
		completion_review: Option<bool>,
		policy: &crate::config::ScratchOperatorPolicy,
	) -> Result<Thread> {
		let mut scope = crate::bootstrap::thread_mutations(self, store);
		scope.scratch_policy = Some(policy);
		scope.requested_scratch = scratch_space_id;
		scope.requested_completion_review = completion_review;
		aidash_application::threads::mutations::create(&mut scope, Uuid::new_v4(), title, node)
			.await
			.map_err(Into::into)
	}

	pub(crate) async fn allowed(&mut self, id: Uuid, action: &str) -> Result<bool> {
		aidash_application::authorization::threads::allowed(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
			action,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn require_thread(&mut self, id: Uuid, action: &str) -> Result<()> {
		if super::access::subnode_thread_write(action) {
			crate::apps::workspaces::repositories::conducted::hold(&mut self.tx, id).await?;
		}
		aidash_application::authorization::threads::require(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
			action,
		)
		.await?;
		if super::access::subnode_thread_write(action) {
			self.ensure_thread_writable(id, action, None).await?;
		}
		Ok(())
	}

	pub(crate) async fn visible(&mut self, action: &str) -> Result<Vec<Uuid>> {
		aidash_application::authorization::threads::visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			action,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn run_visible(
		&mut self,
		run: impl Into<crate::domain::RunMetadata>,
	) -> crate::Result<bool> {
		let run = run.into();
		aidash_application::authorization::visibility::run_visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			&run,
		)
		.await
		.map_err(Into::into)
	}

	/// What the failed [`Self::run_visible`] found in the Run's reads, in terms
	/// this reader may see. `None` when the reader's own policy hides the Run
	/// (`run.read`, `memory.read` or a human request), or when the Run is another Home's.
	pub(crate) async fn run_reads_block(
		&mut self,
		run: impl Into<crate::domain::RunMetadata>,
	) -> crate::Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		let run = run.into();
		let Some(block) = self.read_block.take() else {
			return Ok(None);
		};
		if !run.is_local(&self.node_id) {
			return Ok(None);
		}
		let thread = self.thread(run.thread_id).await?;
		let resource = self.resource("run", run.id, thread.attributes);
		if !self.decide(&resource, "run.read").await? {
			return Ok(None);
		}
		// The walk may have stopped on a producer Run's reads while checking this Run's Task,
		// before it decided this Run's own memory and human requests. If either hides the Run
		// from this reader, the producer's read is not theirs to hear about, and approving it
		// again would not help.
		let memory = match self.memory_resource(run.clone()).await {
			Ok(memory) => memory,
			Err(crate::Error::ForbiddenBecause(_)) => return Ok(None),
			Err(error) => return Err(error),
		};
		if !self.decide(&memory, "memory.read").await?
			|| !self.human_reads(run.thread_id, run.id).await?
		{
			return Ok(None);
		}
		Ok(Some(read_block_reason(block)))
	}

	/// Why the [`Self::run_visible`] that just refused did, named by its check, for step
	/// admission (#1430). A source that is gone cannot be brought back by any person; every other
	/// refusal lifts when authority changes. A refusal reached while a Node did not answer may be
	/// that Node's silence, so it stays the caller's to classify.
	pub(crate) fn run_refusal(
		&mut self,
	) -> crate::Result<aidash_application::ports::authorization::guard::RunRefusal> {
		use aidash_application::authorization::visibility::provenance::ReadBlock;
		use aidash_application::ports::authorization::guard::RunRefusal;
		if !self.denied && !self.unavailable_peers.is_empty() {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		let authority = |check: &str| RunRefusal::Authority {
			check: check.to_owned(),
		};
		Ok(match self.read_block.take() {
			None => authority("run.read"),
			Some(ReadBlock::Definition(_)) => authority("registry.read"),
			Some(ReadBlock::RemoteRead) => authority("read from another Node"),
			Some(ReadBlock::SemanticRead) => authority("semantic read"),
			Some(ReadBlock::Source { kind, .. }) => authority(&format!("{kind} read")),
			Some(ReadBlock::Removed { kind, .. }) => RunRefusal::Removed {
				check: format!("{kind} read"),
			},
		})
	}

	/// What stops a person from letting the Run go on: the Run's own read walk alone, without
	/// asking whether this reader may read the Run itself (#763). Declining shows the tool and the
	/// kind of refusal, never content, so it does not depend on `run.read` or on the Run's
	/// Working Area; what the Run read still has to be readable. `None` when nothing stops it,
	/// or when the Run is another Home's.
	pub(crate) async fn run_reads_stop(
		&mut self,
		run: impl Into<crate::domain::RunMetadata>,
	) -> crate::Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		let run = run.into();
		if !run.is_local(&self.node_id) {
			return Ok(None);
		}
		self.read_block = None;
		if self.run_reads_visible(run.id).await? {
			return Ok(None);
		}
		let Some(block) = self.read_block.take() else {
			// The walk refused without saying which read; stay closed.
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		};
		Ok(Some(read_block_reason(block)))
	}

	/// Preserve the reason when memory execution rechecks its complete Run graph.
	pub(crate) async fn run_invalidity(
		&mut self,
		run: &crate::domain::RunMetadata,
	) -> crate::Result<Option<aidash_domain::semantic::Failure>> {
		use aidash_domain::semantic::Failure;
		match self.run_visible(run.clone()).await {
			Ok(true) => return Ok(None),
			Ok(false) | Err(crate::Error::Conflict(_)) => {}
			Err(crate::Error::ForbiddenBecause(_)) => {
				return Ok(Some(Failure::Authority));
			}
			Err(crate::Error::RemoteSemantic(reason)) => return Ok(Some(reason)),
			Err(error) => return Err(error),
		}
		let mut pending = Vec::new();
		let base = aidash_application::authorization::visibility::classified_base_visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			run,
			&mut pending,
		)
		.await
		.map_err(crate::Error::from);
		match base {
			Ok(true) => {}
			Ok(false) | Err(crate::Error::ForbiddenBecause(_)) => {
				return Ok(Some(Failure::Authority));
			}
			Err(crate::Error::Conflict(_)) => return Ok(Some(Failure::Configuration)),
			Err(crate::Error::RemoteSemantic(reason)) => return Ok(Some(reason)),
			Err(error) => return Err(error),
		}
		let reason =
			aidash_application::authorization::visibility::provenance::run_reads_invalidity_with_pending(
				&mut crate::bootstrap::run_visibility_scope(self),
				run.id,
				pending,
			)
			.await
			.map_err(crate::Error::from);
		match reason {
			Ok(reason) => Ok(reason.or(Some(Failure::Invalidated))),
			Err(crate::Error::ForbiddenBecause(_)) => Ok(Some(Failure::Authority)),
			Err(crate::Error::RemoteSemantic(reason)) => Ok(Some(reason)),
			Err(error) => Err(error),
		}
	}

	pub(crate) async fn run_base_visible(
		&mut self,
		run: impl Into<crate::domain::RunMetadata>,
	) -> crate::Result<bool> {
		let run = run.into();
		aidash_application::authorization::visibility::base_visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			&run,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn event_visible(&mut self, event: &Event) -> crate::Result<bool> {
		aidash_application::authorization::visibility::event_visible(
			&mut crate::bootstrap::run_visibility_scope(self),
			event,
		)
		.await
		.map_err(Into::into)
	}

	/// Event disclosure within one scan; `runs` holds the scan's Run verdicts.
	pub(crate) async fn event_visible_in(
		&mut self,
		event: &Event,
		runs: &mut aidash_application::ports::authorization::visibility::RunVerdicts,
	) -> crate::Result<bool> {
		aidash_application::authorization::visibility::event_visible_in(
			&mut crate::bootstrap::run_visibility_scope(self),
			event,
			runs,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn thread_snapshot(&mut self, id: Uuid) -> Result<ThreadSnapshot> {
		self.thread_snapshot_before(id, None).await
	}

	async fn thread_snapshot_before(
		&mut self,
		id: Uuid,
		events_before: Option<i64>,
	) -> Result<ThreadSnapshot> {
		aidash_application::authorization::projection::snapshot(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
			events_before,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn workspace_observation(
		&mut self,
		id: Uuid,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		aidash_application::authorization::projection::observation(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
			offset,
			limit,
			exclude_run,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn workspace_observation_fitted<F>(
		&mut self,
		id: Uuid,
		offset: usize,
		limit: usize,
		mut fits: F,
	) -> Result<Option<(usize, Value)>>
	where
		F: FnMut(usize, &Value) -> Result<bool>,
	{
		aidash_application::authorization::projection::observation_fitted(
			&mut crate::bootstrap::run_visibility_scope(self),
			id,
			offset,
			limit,
			|limit, output| fits(limit, output).map_err(Into::into),
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn thread_record(
		&mut self,
		thread_id: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		aidash_application::authorization::records::record(
			&mut crate::bootstrap::run_visibility_scope(self),
			thread_id,
			kind,
			id,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn tool_thread_record(
		&mut self,
		run_thread: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		let mut scope = crate::bootstrap::run_visibility_scope(self);
		scope.tool_thread = Some(run_thread);
		aidash_application::authorization::records::record(&mut scope, thread, kind, id)
			.await
			.map_err(Into::into)
	}

	/// One attachment under the policy of `thread_record`, for a check the host
	/// makes: no read is tracked. `None` when the Thread has no such attachment.
	pub(crate) async fn readable_attachment(
		&mut self,
		thread: Uuid,
		id: Uuid,
	) -> Result<Option<aidash_domain::media::AttachmentRecord>> {
		aidash_application::authorization::records::readable_attachment(
			&mut crate::bootstrap::run_visibility_scope(self),
			thread,
			id,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn thread_children(
		&mut self,
		thread_id: Uuid,
		parent_id: Uuid,
	) -> Result<ChildTaskSummary> {
		aidash_application::authorization::records::children(
			&mut crate::bootstrap::run_visibility_scope(self),
			thread_id,
			parent_id,
		)
		.await
		.map_err(Into::into)
	}
}

impl Threads {
	pub async fn child_task_summary(
		&self,
		outside: &mut OutsideTx,
		thread: Uuid,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.thread_children(thread, parent).await
		})
		.await
	}

	pub async fn task_page(
		&self,
		outside: &mut OutsideTx,
		offset: u64,
	) -> Result<crate::apps::workspaces::serializers::tasks::TaskPage> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			aidash_application::authorization::state::task_page(
				&mut crate::bootstrap::run_visibility_scope(access),
				offset,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}

	pub async fn create(
		&self,
		outside: &mut OutsideTx,
		title: &str,
		node: Option<&aidash_domain::nodes::NodeName>,
		scratch_space_id: Option<Uuid>,
		policy: &crate::config::ScratchOperatorPolicy,
	) -> Result<Thread> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access
				.create_thread(&self.store, title, node, scratch_space_id, None, policy)
				.await
		})
		.await
	}

	pub async fn update(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		revision: i64,
		title: &str,
	) -> Result<Thread> {
		self.update_with_options(outside, id, revision, title, None)
			.await
	}

	pub async fn update_with_options(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		revision: i64,
		title: &str,
		completion_review: Option<Option<bool>>,
	) -> Result<Thread> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			crate::apps::workspaces::repositories::conducted::hold(&mut access.tx, id).await?;
			aidash_application::threads::mutations::update_with_options(
				&mut crate::bootstrap::thread_mutations(access, &self.store),
				id,
				revision,
				title,
				completion_review,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}

	pub async fn create_task(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		input: &NewTask,
		key: Option<&str>,
	) -> Result<Task> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			crate::apps::workspaces::repositories::conducted::hold(&mut access.tx, id).await?;
			aidash_application::threads::mutations::create_task(
				&mut crate::bootstrap::thread_mutations(access, &self.store),
				id,
				input,
				key,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}

	pub async fn snapshot(&self, outside: &mut OutsideTx, id: Uuid) -> Result<ThreadSnapshot> {
		self.snapshot_before(outside, id, None).await
	}

	pub(crate) async fn snapshot_before(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		events_before: Option<i64>,
	) -> Result<ThreadSnapshot> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			access.thread_snapshot_before(id, events_before).await
		})
		.await
	}

	pub async fn state(
		&self,
		outside: &mut OutsideTx,
		deployment: DeploymentIdentity,
		federation: &crate::federation::Federation,
		node: Option<&str>,
		events_before: Option<i64>,
	) -> Result<StateResponse> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			let mut state = aidash_application::authorization::state::state(
				&mut crate::apps::identity::repositories::visibility::state::StateReads {
					access,
					federation,
				},
				node,
				events_before,
			)
			.await?;
			crate::apps::execution::repositories::interventions::listed(
				&mut **access.tx,
				&mut state.runs,
			)
			.await?;
			Ok(StateResponse {
				offering: crate::bootstrap::build::offering().as_str().to_owned(),
				access: crate::api_schema::AccessProfile::Subject {
					tenant: self.identity.tenant.clone(),
					subject: self.identity.subject.clone(),
				},
				deployment,
				registry: state.registry,
				threads: state.threads,
				tasks: state.tasks,
				runs: state.runs,
				human_requests: state.human_requests,
				conversations: state.conversations,
				events: state.events,
				partial: state.partial,
				unconfirmed: state.unconfirmed,
				next_cursors: state.next_cursors,
			})
		})
		.await
	}

	pub async fn events(
		&self,
		outside: &mut OutsideTx,
		after: i64,
		thread: Option<Uuid>,
		limit: i64,
	) -> Result<Vec<Event>> {
		self.read_events(outside, after, thread, limit, true)
			.await
			.map(|page| page.events)
	}

	/// The events, the cursor to continue from, and the rows left out because a
	/// Node did not answer (#770).
	pub(crate) async fn events_with_cursor(
		&self,
		outside: &mut OutsideTx,
		after: i64,
		thread: Option<Uuid>,
		limit: i64,
	) -> Result<aidash_application::authorization::projection::EventRead> {
		self.read_events(outside, after, thread, limit, true).await
	}

	/// Polling itself does not append decision audits. Every delivered frame is
	/// separately checked and audited by can_emit, including buffered frames.
	pub async fn poll_events(
		&self,
		outside: &mut OutsideTx,
		after: i64,
		thread: Option<Uuid>,
		limit: i64,
	) -> Result<(Vec<Event>, i64)> {
		// The stream says nothing about a skipped event (ADR 0133).
		self.read_events(outside, after, thread, limit, false)
			.await
			.map(|page| (page.events, page.cursor))
	}

	/// Idle checks use one unlocked snapshot; each emitted frame still obtains a live lease.
	pub(crate) async fn stream_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Option<Uuid>,
		check: StreamCheck,
	) -> Result<()> {
		aidash_application::authorization::stream::authority(
			outside,
			&crate::bootstrap::stream_authority_store(self, check),
			thread,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn stream_page(
		&self,
		outside: &mut OutsideTx,
		after: i64,
		thread: Option<Uuid>,
		on_query: impl FnOnce(),
	) -> Result<(Vec<Event>, i64, bool)> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			access.audit = false;
			aidash_application::authorization::stream::stream_page(
				&mut crate::bootstrap::run_visibility_scope(access),
				after,
				thread,
				on_query,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}

	async fn read_events(
		&self,
		outside: &mut OutsideTx,
		after: i64,
		thread: Option<Uuid>,
		limit: i64,
		audit: bool,
	) -> Result<aidash_application::authorization::projection::EventRead> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			access.audit = audit;
			aidash_application::authorization::stream::read_events(
				&mut crate::bootstrap::run_visibility_scope(access),
				after,
				thread,
				limit,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}

	/// [`Self::can_emit`] for a caller that answers one person's request: a
	/// refusal reached while a Node did not answer is that Node's silence, so
	/// it is `NodeUnreachable` and not `false` (#751). The event stream keeps
	/// [`Self::can_emit`], which drops the frame.
	pub async fn can_emit_naming_silence(
		&self,
		outside: &mut OutsideTx,
		event: &Event,
	) -> Result<bool> {
		let (decided, silent) =
			Access::scoped(outside, &self.store, &self.identity, async |access| {
				let result = aidash_application::authorization::stream::can_emit(
					&mut crate::bootstrap::run_visibility_scope(access),
					event,
				)
				.await
				.map_err(Into::<crate::Error>::into);
				let silent = match (
					&result,
					access.named(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::PolicyDenied,
					)),
				) {
					(Ok(false), crate::Error::NodeUnreachable { node, .. }) => Some(node),
					_ => None,
				};
				result.map(|decided| (decided, silent))
			})
			.await?;
		match silent {
			Some(node) => Err(crate::Error::NodeUnreachable {
				node,
				after_effect: false,
			}),
			None => Ok(decided),
		}
	}

	/// [`Self::can_emit`] for the event stream, which leaves a Node alone for a
	/// while after it did not answer. The inference stream shares `can_emit`
	/// and always asks (ADR 0133).
	pub async fn can_emit_listing(&self, outside: &mut OutsideTx, event: &Event) -> Result<bool> {
		self.can_emit_in(outside, event, true).await
	}

	pub async fn can_emit(&self, outside: &mut OutsideTx, event: &Event) -> Result<bool> {
		self.can_emit_in(outside, event, false).await
	}

	async fn can_emit_in(
		&self,
		outside: &mut OutsideTx,
		event: &Event,
		lists: bool,
	) -> Result<bool> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = lists;
			aidash_application::authorization::stream::can_emit(
				&mut crate::bootstrap::run_visibility_scope(access),
				event,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}
}

/// The reason a person is given for a Run's read walk stopping, in terms that name no content.
fn read_block_reason(
	block: aidash_application::authorization::visibility::provenance::ReadBlock,
) -> aidash_domain::run_state::RunReadsBlock {
	use aidash_application::authorization::visibility::provenance::ReadBlock;
	use aidash_domain::run_state::RunReadsBlock;
	match block {
		ReadBlock::Definition(_) => RunReadsBlock::DefinitionNotReadable,
		ReadBlock::RemoteRead => RunReadsBlock::RemoteRead,
		ReadBlock::SemanticRead => RunReadsBlock::SemanticRead,
		ReadBlock::Source { kind, .. } | ReadBlock::Removed { kind, .. } => {
			RunReadsBlock::Source { source: kind }
		}
	}
}

impl Threads {
	/// Service admission for the Conductor. The HTTP target contract still
	/// routes all existing callers through direct admission.
	pub async fn open_conducted(
		&self,
		outside: &mut OutsideTx,
		title: &str,
		request: &str,
		node: Option<&aidash_domain::nodes::NodeName>,
		policy: &crate::config::ScratchOperatorPolicy,
	) -> Result<(Thread, Task)> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.require_user()?;
			let mut scope = crate::bootstrap::thread_mutations(access, &self.store);
			scope.scratch_policy = Some(policy);
			aidash_application::threads::mutations::open_conducted(
				&mut scope,
				title,
				request,
				node,
				serde_json::json!({}),
			)
			.await
			.map_err(Into::into)
		})
		.await
	}
}

impl Threads {
	pub async fn decide_reopen(
		&self,
		outside: &mut OutsideTx,
		thread: Uuid,
		message: Uuid,
		decline_reason: Option<&str>,
	) -> Result<()> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			crate::apps::workspaces::repositories::conducted::decide_reopen(
				&self.store,
				access,
				thread,
				message,
				decline_reason,
			)
			.await
		})
		.await
	}
}

impl Threads {
	pub async fn request_references(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<Vec<aidash_domain::threads::references::Reference>> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			crate::apps::workspaces::repositories::conducted::request_context(access, id)
				.await
				.map(|context| context.references)
		})
		.await
	}
}

impl Threads {
	pub(crate) async fn topology(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
	) -> Result<crate::apps::workspaces::repositories::topology::CardTopology> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			crate::apps::workspaces::repositories::topology::read(access, id).await
		})
		.await
	}
	pub(crate) async fn card_detail(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		events_before: Option<i64>,
	) -> Result<crate::apps::workspaces::repositories::topology::ThreadDetail> {
		Access::scoped(outside, &self.store, &self.identity, async |access| {
			access.lists = true;
			access.read_lookups.preload_rows = true;
			let snapshot = access.thread_snapshot_before(id, events_before).await?;
			crate::apps::workspaces::repositories::topology::detail(access, snapshot).await
		})
		.await
	}
}
