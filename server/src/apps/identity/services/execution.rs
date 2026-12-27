#[path = "execution/conductor.rs"]
pub(crate) mod conductor;
#[path = "execution/lease.rs"]
pub(crate) mod lease;
#[doc(hidden)]
#[path = "execution/testing.rs"]
pub mod testing;
pub(crate) use lease::{AuthorityMeta, CallLease, Phase, ToolBatchLease, WorkerAuthority};

use super::{
	access::{Access, Within},
	catalog,
	identity::SubjectIdentity,
};
use crate::apps::execution::repositories::{
	capability_objects::NewObject, operations::pods::OutsideDone,
};
use crate::apps::identity::repositories::execution::Grant;
use crate::apps::workspaces::repositories::{
	attachment_bytes::{self, AttachmentBytes},
	media::stored::CheckedMedia,
};
use crate::{
	Error, Result,
	apps::execution::serializers::runs::RunDetails,
	database::{native::Open, visibility::VisibilityEpoch},
	domain::*,
	federation::{Delegation, Discovery, Federation, Home},
	provider::ToolCall,
	registry::{AgentConfig, EntityRef, Search},
	store::Store,
};
use aidash_application::capabilities::files::{scratch_access_denied, scratch_policy_changed};
use aidash_domain::coordination::request::RequestRefusal;
use aidash_domain::tool::outside::{Ended, OutsideRefusal, external_agent::Admission};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// The Run's own authority was gone when its tool call had already had its effect. The harness
/// fills in the tool and leaves the invocation `STARTED`. A Node that did not answer is not
/// retried either ([`after_effect`]).
fn authority_gone_after_effect(error: Error) -> Error {
	match error {
		Error::ForbiddenBecause(_)
		| Error::Unauthorized
		| Error::CredentialForbidden(_)
		| Error::CredentialUnauthorized(_) => {
			Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
				tool: String::new(),
				check: aidash_domain::tool::RefusalCheck::RunAuthority,
				action: None,
				subject: None,
				call: None,
			}))
		}
		error => after_effect(error),
	}
}

/// The most rounds of outside work one tool call runs with its authority
/// released (ADR 0255 §4): placing its Task Pod, then drawing a page or
/// reading a saved tree.
const OUTSIDE_ROUNDS: usize = 3;

/// Attempts that fork a Run's lease, for [`WorkerAuthority::settle_outside`].
/// The caller writes the loop, making each attempt an `async` block: a
/// future an `AsyncFnMut` closure returns cannot be shown `Send` for every
/// borrow of the closure, and tool calls run on `Send` futures.
#[derive(Default)]
pub(crate) struct OutsideRounds {
	drawn: Option<OutsideDone>,
	rounds: usize,
}

impl OutsideRounds {
	/// What the work the last attempt handed back drew, for the next one.
	pub(crate) fn take(&mut self) -> Option<OutsideDone> {
		self.drawn.take()
	}
}

/// What a core tool that the Run's own authority or the Run's state refuses answers: the
/// operation, blocked, with the error as an Agent reads it. Anything else is the call's failure.
/// For a check made before the tool's own work; see [`blocked_in_work`] for the rest.
fn blocked(key: &str, error: Error) -> Result<Value> {
	use aidash_domain::coordination::{BlockedCause, Refusal};
	// A refusal that already names its case keeps it.
	if let Error::ToolRefused(refusal) = error {
		let message = refusal.message();
		return Ok(json!({
			"status": "blocked",
			"refusal": *refusal,
			"operation_id": key,
			"error": crate::capabilities::errors::CapabilityError::message(400, &message),
		}));
	}
	let (status, cause) = match &error {
		Error::Invalid(_) => (400, BlockedCause::Invalid),
		Error::Conflict(_) => (409, BlockedCause::Conflict),
		Error::NotFound(_) => (404, BlockedCause::NotFound),
		Error::ForbiddenBecause(reason) => (403, BlockedCause::Forbidden { reason: *reason }),
		Error::ScratchAccessDenied(_) => (403, BlockedCause::ScratchAccessDenied),
		_ => return Err(error),
	};
	let words = error.to_string();
	let mut receipt = Refusal::Blocked {
		cause,
		words: words.clone(),
	}
	.receipt("blocked");
	receipt["operation_id"] = json!(key);
	receipt["error"] = json!(crate::capabilities::errors::CapabilityError::message(
		status, &words
	));
	Ok(receipt)
}

/// [`blocked`] for an error that may follow part of the work of `tool`, under
/// [`aidash_domain::coordination::status_after_work`].
fn blocked_in_work(tool: &str, key: &str, error: Error) -> Result<Value> {
	// A `ToolRefused` ran nothing, wherever it was raised.
	if matches!(error, Error::ToolRefused(_)) {
		return blocked(key, error);
	}
	let mut receipt = blocked(key, error)?;
	receipt["status"] = json!(aidash_domain::coordination::status_after_work(tool));
	Ok(receipt)
}

pub(crate) async fn memory_run_check(
	access: &mut Access,
	run: &crate::domain::RunMetadata,
) -> Result<()> {
	let mark = access.call_mark();
	match access.run_invalidity(run).await? {
		None => Ok(()),
		Some(reason) => Err(access.memory_failure_since(mark, reason)),
	}
}

/// A Node that did not answer a recheck run after a tool took effect (#751):
/// running the tool again could repeat the effect, so the Run is not retried.
fn after_effect(error: Error) -> Error {
	match error {
		Error::NodeUnreachable { node, .. } => Error::NodeUnreachable {
			node,
			after_effect: true,
		},
		error => error,
	}
}

/// The Run's current grant, read before the transaction that acts under it.
pub(crate) async fn grant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
) -> Result<Option<Grant>> {
	aidash_application::authorization::execution::grant(
		outside,
		&crate::bootstrap::execution_grants(store),
		run,
	)
	.await
	.map(|grant| grant.map(Into::into))
	.map_err(Into::into)
}

pub(crate) async fn with_run_access<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
	durable_audit: bool,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<Option<T>> {
	let Some(grant) = grant(outside, store, run).await? else {
		return Ok(None);
	};
	Access::scoped_with_setup(
		outside,
		async || {
			access_under_grant(store, run, grant, durable_audit)
				.await
				.map(Some)
		},
		work,
	)
	.await
}

/// [`with_run_access`] for a caller whose own future must be `Send`, and which
/// uses what `work` decides only after this returned. The audit waits for the
/// end of the transaction, so this never holds a second connection.
pub(crate) fn with_run_access_boxed<'o, T: Send + 'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &'o Store,
	run: &'o crate::domain::RunMetadata,
	work: impl for<'a> FnOnce(
		&'a mut Access,
		Within<'a, 'o>,
	) -> futures_util::future::BoxFuture<'a, Result<T>>
	+ Send
	+ 'o,
) -> futures_util::future::BoxFuture<'o, Result<Option<T>>> {
	Box::pin(async move {
		let Some(grant) = grant(outside, store, run).await? else {
			return Ok(None);
		};
		let setup = Box::pin(async move {
			open_under_grant(store, run, grant, RunAudit::AtEnd, None)
				.await
				.map(Some)
		});
		Access::scoped_boxed(outside, setup, work).await
	})
}

pub(crate) async fn access_for_run<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
	durable_audit: bool,
) -> Result<Option<Open<'o, Access>>> {
	access_for_run_with_mode(outside, store, run, RunAudit::of(durable_audit)).await
}

/// [`access_for_run`] for the setup of a scope, which holds the token already
/// and read `grant` before it.
pub(super) async fn access_under_grant(
	store: &Store,
	run: &crate::domain::RunMetadata,
	grant: Grant,
	durable_audit: bool,
) -> Result<Access> {
	open_under_grant(store, run, grant, RunAudit::of(durable_audit), None).await
}

/// Refuse unless `run` may still call its tool `operation`, in the transaction
/// `owner` holds for the person the Run acts for. A tool that works in a
/// transaction of its own gave up the step's lease, and the person's authority
/// alone would let an effect through after the Run's was withdrawn (#2269). What
/// this reads stays locked until `owner` commits.
pub(crate) fn recheck_run_tool<'a>(
	owner: &'a mut Access,
	store: &'a Store,
	run: &'a Run,
	operation: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(async move {
		let mut retire = std::collections::BTreeSet::new();
		let mut reader = conductor::work_queues::borrow_run(owner, &mut retire, store, run)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let checked = invoke_run_tool(&mut reader, run, operation).await;
		reader.finish_borrow().await?;
		checked
	})
}

/// Refuse unless the policy lets the Run behind `reader` call its tool
/// `operation`. A Run is offered its pinned Bindings and the coordination tools
/// built into a Subnode. The latter have no Registry entry to ask. A saved Agent
/// may pin a tool under its former name.
async fn invoke_run_tool(reader: &mut Access, run: &Run, operation: &str) -> Result<()> {
	let Some(snapshot) = &run.context.binding_snapshot else {
		return Ok(());
	};
	for binding in &snapshot.bindings {
		let pinned = binding.excluded_reason.is_none()
			&& binding.definition.config["operation"]
				.as_str()
				.is_some_and(|bound| aidash_domain::tool::thread_tools::is(bound, operation));
		if pinned {
			let reference = binding.identity.local();
			catalog::tool_entry(
				reader,
				&reference,
				"tool.invoke",
				binding.alias.as_deref().unwrap_or(&reference.id),
			)
			.await?;
		}
	}
	Ok(())
}

/// Records what `deliverable_note` names, in a transaction that holds the Run's
/// own authority: the step gave up its lease for this (#2269).
pub async fn note_outside_version(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	key: &str,
	input: &aidash_domain::deliverable::OutsideVersion,
) -> Result<()> {
	let metadata = run.metadata();
	with_run_access_boxed(outside, store, &metadata, move |access, _| {
		Box::pin(record_version(store, access, run, key, input))
	})
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))
}

async fn record_version(
	store: &Store,
	access: &mut Access,
	run: &Run,
	key: &str,
	input: &aidash_domain::deliverable::OutsideVersion,
) -> Result<()> {
	invoke_run_tool(access, run, "deliverable_note").await?;
	crate::apps::execution::repositories::deliverables::record(
		store,
		&mut **access.tx,
		run,
		key,
		input,
	)
	.await
}

/// Reacquire the Run's authority, including pinned and intrinsic `tool.invoke`
/// permission, before preparing or dispatching a Journal Query cell outside the
/// step (#2289).
pub(crate) async fn journal_query_access<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
) -> Result<Open<'o, Access>> {
	let mut access = required_access_for_run(outside, store, &run.metadata(), true).await?;
	if let Err(error) = invoke_journal_query(&mut access, run).await {
		return access.finish(Err(error)).await;
	}
	Ok(access)
}

async fn invoke_journal_query(access: &mut Access, run: &Run) -> Result<()> {
	invoke_run_tool(access, run, "journal_query").await?;
	// `agent.rs` offers Journal Query intrinsically under `builtin:journal_query`
	// even when `binding_snapshot` has no descriptor binding for it, so enforce
	// `tool.invoke` on the builtin identity alongside any pinned catalog binding.
	let resource = access.resource("tool", "builtin:journal_query", serde_json::json!({}));
	match access.require(&resource, "tool.invoke").await {
		Ok(()) => Ok(()),
		Err(Error::ForbiddenBecause(_) | Error::Unauthorized) => {
			Err(aidash_application::authorization::catalog::policy_refusal(
				"journal_query",
				"tool.invoke",
			)
			.into())
		}
		Err(error) => Err(error),
	}
}

/// [`access_for_run`] for a caller that has nothing to do without the authority.
pub(crate) async fn required_access_for_run<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
	durable_audit: bool,
) -> Result<Open<'o, Access>> {
	access_for_run(outside, store, run, durable_audit)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))
}

/// [`access_under_grant`] for a pass that writes the Card `root` next. The Card's
/// head (1550) and Thread (1560) precede the Thread ownership row (1570) that
/// checking the worker's authority locks, so the pass waits for the Card
/// first. It must still find the Card open once it holds the authority.
pub(super) async fn access_for_card_pass(
	store: &Store,
	run: &crate::domain::RunMetadata,
	grant: Grant,
	root: Uuid,
	deadline: Option<tokio::time::Instant>,
) -> Result<Access> {
	open_under_grant(
		store,
		run,
		grant,
		RunAudit::of(true),
		Some((root, deadline)),
	)
	.await
}

/// A recovery proof must be read-only before binding the worker, whose initial
/// thread check would otherwise persist an authorization decision.
pub(crate) async fn proof_for_run<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
) -> Result<Option<Open<'o, Access>>> {
	access_for_run_with_mode(outside, store, run, RunAudit::Proof).await
}

/// When a Run's authority writes its audit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunAudit {
	/// Each check at once, before the effect that follows it.
	Durable,
	/// Decisions with the transaction; registry reads at once.
	Queued,
	/// Everything when the transaction ends; see [`Access::defer_audit`].
	AtEnd,
	/// Nothing: a recovery proof only reads.
	Proof,
}

impl RunAudit {
	fn of(durable: bool) -> Self {
		if durable { Self::Durable } else { Self::Queued }
	}
}

async fn access_for_run_with_mode<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
	audit: RunAudit,
) -> Result<Option<Open<'o, Access>>> {
	let Some(grant) = grant(outside, store, run).await? else {
		return Ok(None);
	};
	Open::with(outside, async || {
		open_under_grant(store, run, grant, audit, None).await
	})
	.await
	.map(Some)
}

async fn open_under_grant(
	store: &Store,
	run: &crate::domain::RunMetadata,
	grant: Grant,
	audit: RunAudit,
	card: Option<(Uuid, Option<tokio::time::Instant>)>,
) -> Result<Access> {
	let identity = grant.identity();
	let mut access = if audit == RunAudit::Proof {
		Access::begin_proof(store, &identity).await?
	} else {
		Access::begin(store, &identity).await?
	};
	access.conductor_requests = store.conductor_requests.clone();
	if audit == RunAudit::AtEnd {
		access.defer_audit();
	}
	// Binding the worker locks its Thread's owner, and the Catalog that every
	// use of the Run reads ranks before it (ADR 0256).
	if let Err(error) = crate::marketplace::lock_catalog(&mut access.tx, false).await {
		return Err(access.abandon(error).await);
	}
	if let Some((root, deadline)) = card
		&& let Err(error) = conductor::teams::prelock_root(&mut access, root, deadline).await
	{
		return Err(access.abandon(error).await);
	}
	let initial = grant.into();
	let bound = aidash_application::authorization::execution::bind_worker(
		&mut crate::bootstrap::execution_grant_scope(&mut access),
		run,
		&initial,
		audit == RunAudit::Durable,
	)
	.await;
	if let Err(error) = bound {
		return Err(access.abandon(error.into()).await);
	}
	Ok(access)
}

/// Open the Thread of an attachment that was delivered to `run` from another
/// team, for the reads that follow in this access. `None` when it was not.
pub(crate) async fn open_delivered_attachment(
	access: &mut Access,
	run: Uuid,
	attachment: Uuid,
) -> Result<Option<Uuid>> {
	let source = crate::apps::execution::models::RunInput::delivered_input_thread(
		&mut **access.tx,
		run,
		"attachment",
		attachment,
	)
	.await?;
	if let Some(source) = source {
		access.context["subnode_read_threads"] =
			json!(conductor::teams::delivery_proof_threads(access, source).await?);
	}
	Ok(source)
}

/// The attachment `run` names, as it may read it now: the Thread it was delivered from, when
/// another team sent it, and its record. `shared` is the record a Home Node confirmed for a
/// remote Run.
async fn attachment_source(
	access: &mut Access,
	run: &Run,
	shared: Option<&Value>,
	attachment: Uuid,
) -> Result<(Option<Uuid>, Value)> {
	let delivered = open_delivered_attachment(access, run.id, attachment).await?;
	let record = match shared {
		Some(record) => {
			if conductor::teams::node_input_admission(access, &run.metadata())
				.await?
				.is_none()
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			record.clone()
		}
		None => {
			access
				.tool_thread_record(
					run.thread_id,
					delivered.unwrap_or(run.thread_id),
					"attachment",
					attachment,
				)
				.await?
		}
	};
	Ok((delivered, record))
}

/// What checking an `attachment_copy` under the Run's lease came to.
enum AttachmentCopy {
	/// The call is answered without writing.
	Answer(Value),
	/// An Authority Change is already raised; yield the lease and retry before writing.
	YieldForAuthorityChange,
	/// The file to write once the lease is released.
	Write(Box<AttachmentWrite>),
}

/// An admitted `attachment_copy`, whose bytes go to the Runner with no transaction open.
struct AttachmentWrite {
	pod: aidash_application::ports::capabilities::pod_operations::PodContext,
	path: String,
	content: Vec<u8>,
	digest: String,
	call: crate::apps::execution::capabilities::sessions::CopyCall,
	/// The result to keep, without the size the Runner reports.
	receipt: Value,
}

/// Fresh authority of `run` for a call that released its lease, which must still act as
/// `identity`.
async fn same_run_access<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	identity: &SubjectIdentity,
) -> Result<Open<'o, Access>> {
	let fresh = required_access_for_run(outside, store, &run.metadata(), false).await?;
	if fresh.identity.subject != identity.subject || fresh.identity.tenant != identity.tenant {
		return fresh
			.finish(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			)))
			.await;
	}
	Ok(fresh)
}

/// What a completed `attachment_copy` answers when the Run can no longer read the attachment.
/// A missing one and a hidden one read alike.
fn withheld_attachment_copy(operation: &str) -> Value {
	aidash_domain::capabilities::faults::PodEnd::ResultWithheld {
		words: "The attachment this call names cannot be read by this Run.".into(),
	}
	.receipt(operation)
}

/// Whether every enabled reader of the destination Scratch Space may still read
/// `attachment_id`. Shared between admission and post-write settlement so a
/// concurrent revocation cannot expose copied bytes to another reader.
async fn attachment_audience_allows(
	access: &mut Access,
	run: &Run,
	pod: &aidash_application::ports::capabilities::pod_operations::PodContext,
	attachment_id: Uuid,
) -> Result<bool> {
	let space_id = Uuid::parse_str(pod.scratch_space_id()).map_err(|_| {
		Error::Internal("a Pod names a Scratch Space that is not an identifier".into())
	})?;
	let tenant = access.identity.tenant.clone();
	let space = scratch::read(&mut **access.tx, &tenant, space_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let Some(readers) = scratch::copy_audience(access, &space).await? else {
		return Ok(false);
	};
	for subject in readers {
		if !access
			.snapshot
			.bundle
			.subjects
			.get(&subject)
			.is_some_and(|value| value.enabled)
		{
			continue;
		}
		let audit = access.audit;
		let mut reader = access.scratch_reader_view(subject).await?;
		reader.audit = false;
		let readable = reader
			.tool_thread_record(run.thread_id, run.thread_id, "attachment", attachment_id)
			.await;
		drop(reader);
		access.audit = audit;
		match readable {
			Ok(_) => {}
			Err(error) if hides_record(&error) => {
				return Ok(false);
			}
			Err(error) => return Err(error),
		}
	}
	Ok(true)
}

pub(crate) async fn inherit_run_authority(access: &mut Access, run: &Run) -> Result<()> {
	aidash_application::authorization::execution::inherit_run(
		&mut crate::bootstrap::execution_grant_scope(access),
		&run.metadata(),
	)
	.await
	.map_err(Into::into)
}

pub(in crate::apps::identity) async fn refresh_access_for_run(
	access: &mut Access,
	store: &Store,
	run: &crate::domain::RunMetadata,
) -> Result<()> {
	let mark = access.call_mark();
	let result = aidash_application::authorization::execution::refresh_worker(
		&mut crate::bootstrap::execution_grant_scope(access),
		store.deployment.as_str(),
		run,
	)
	.await
	.map_err(Into::into);
	result.map_err(|error| access.named_since(mark, error))
}

pub(crate) async fn inherit_task_origin(access: &mut Access, task: Uuid) -> Result<bool> {
	aidash_application::authorization::execution::inherit_task(
		&mut crate::bootstrap::execution_grant_scope(access),
		task,
	)
	.await
	.map_err(Into::into)
}

async fn admit(
	f: &Federation,
	access: &mut Access,
	task: Uuid,
	revision: Option<i64>,
	agent: &EntityRef,
	delegation: bool,
) -> Result<Task> {
	aidash_application::authorization::execution::admission::admit(
		&mut crate::bootstrap::execution_admission_scope(f, access),
		task,
		revision,
		agent,
		delegation,
	)
	.await
	.map_err(Into::into)
}

/// Whether an operation that acts for `run` may go on, as the operation sweep decides it: an
/// authority for the saved identity, with the subjects the operation saved (the Run's chain).
/// Tests drive the sweep's check through this seam; production uses `run_for_action` directly.
#[doc(hidden)]
pub async fn operation_may_act(
	store: &Store,
	identity: &SubjectIdentity,
	subjects: Vec<String>,
	run: Uuid,
) -> Result<()> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, store, identity, async |access| {
			access.subjects = subjects;
			access.run_for_action(run).await.map(|_| ())
		})
		.await
	}))
	.await
}

/// Whether Task Pod work done for `run`, which another Home owns, may be recorded, for tests: its
/// authority is taken as its admission binds it, `meanwhile` stands for the external I/O, and the
/// transaction that would record the work holds the authority again (ADR 0255 Section 4).
#[doc(hidden)]
pub async fn pod_work_may_commit(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &crate::domain::RunMetadata,
	meanwhile: impl AsyncFnOnce(),
) -> Result<()> {
	use crate::apps::{
		execution::repositories::operations::pods::RunAuthority,
		identity::repositories::peer_admission::record_in,
	};
	let scope = store.run_tenancy(outside, run.id).await?;
	let record = record_in(store.pool.in_scope_with(outside, &scope), run.id)
		.await?
		.ok_or_else(|| Error::NotFound("admission".into()))?;
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: record.credential_id,
		tenant: record.tenant,
		subject: record.subject_chain.first().cloned().unwrap_or_default(),
	};
	let mut access = crate::database::native::Open::with(outside, async || {
		Access::begin(store, &identity).await
	})
	.await?;
	access.subjects = record.subject_chain;
	let authority = RunAuthority::of(&access, run);
	access.finish(Ok(())).await?;
	meanwhile().await;
	let mut recording = store.pool.begin_with(outside, &scope).await?;
	authority.hold(&mut recording).await?;
	recording.commit().await?;
	Ok(())
}

/// The Use Recheck alone, for tests: the first definition of `run`'s Binding (or its Agent) that
/// these subjects may no longer use. `local_only` is the resume's rule, which leaves out a Run of
/// another Home executing here.
#[doc(hidden)]
pub async fn use_recheck_blocks(
	store: &Store,
	identity: &SubjectIdentity,
	subjects: Vec<String>,
	run: &crate::domain::RunMetadata,
	local_only: bool,
) -> Result<Option<EntityRef>> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, store, identity, async |access| {
			access.subjects = subjects;
			crate::apps::identity::repositories::execution::guard::use_block(
				access, run, local_only,
			)
			.await
			.map_err(Into::into)
		})
		.await
	}))
	.await
}

/// The definitions a read of `run` leaves in the set a retained lease may admit from, for tests:
/// read under the Run's own authority, or under a lease inherited from it.
#[doc(hidden)]
pub async fn retained_after_read(
	store: &Store,
	identity: &SubjectIdentity,
	subjects: Vec<String>,
	run: Uuid,
	inherited: bool,
) -> Result<std::collections::BTreeSet<(String, String)>> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, store, identity, async |outer| {
			outer.subjects = subjects;
			if inherited {
				let mut access = Access::under_lease(outer).await?;
				let _ = access.run_for_action(run).await;
				let retained = access.approved_catalog.clone();
				access.finish(Ok(())).await?;
				Ok(retained)
			} else {
				let _ = outer.run_for_action(run).await;
				Ok(outer.approved_catalog.clone())
			}
		})
		.await
	}))
	.await
}

pub async fn claim(
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	revision: i64,
	agent: &EntityRef,
) -> Result<Task> {
	let result = crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &f.store, identity, async |access| {
			hold_before_admission(access, task, agent).await?;
			admit(f, access, task, Some(revision), agent, false).await
		})
		.await
	}))
	.await?;
	f.notify.notify_waiters();
	Ok(result)
}

pub async fn delegate(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
) -> Result<Delegation> {
	delegate_with_model(outside, f, identity, task, node, agent, None).await
}
pub async fn delegate_with_model(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<Delegation> {
	let target = (node != f.config.deployment)
		.then(|| aidash_domain::nodes::NodeAddress::parse(node))
		.transpose()?;
	if target
		.as_ref()
		.is_some_and(|target| target.deployment != f.config.deployment)
	{
		return super::remote::execution::delegate(
			outside, f, identity, task, node, agent, selection,
		)
		.await;
	}
	let result = Access::scoped(outside, &f.store, identity, async |access| {
		hold_before_admission(access, task, agent).await?;
		let current = access.task_read(task).await?;
		let home = access.thread_node(current.thread_id).await?;
		if target.as_ref().is_none_or(|target| target.node == home) {
			let selection = selection.cloned().map(
				aidash_application::ports::authorization::commands::effects::TaskModelSelection::Explicit,
			);
			set_task_model(access, task, selection.as_ref()).await?;
			delegate_in(f, access, task, agent).await.map(Some)
		} else {
			Ok(None)
		}
	})
	.await?;
	match result {
		Some(result) => {
			f.notify.notify_waiters();
			Ok(result)
		}
		None => {
			super::remote::execution::delegate(outside, f, identity, task, node, agent, selection)
				.await
		}
	}
}

/// Called under the assignment Task lock. The receiver may already be
/// queued even when its activation acknowledgement never reached Home.
pub(crate) async fn select_generation_model(
	access: &mut Access,
	task: &aidash_domain::Task,
	model: &aidash_domain::TaskModel,
) -> Result<()> {
	use aidash_application::ports::authorization::commands::effects::TaskModelSelection;
	if crate::apps::identity::repositories::remote_grants::has_execution_for_revision(
		&mut **access.tx,
		task.id,
		task.revision,
	)
	.await?
	{
		return Err(Error::Conflict(
			"Remote execution pins the Task Model".into(),
		));
	}
	set_task_model(
		access,
		task.id,
		Some(&TaskModelSelection::Inherited(model.clone())),
	)
	.await
}

pub(crate) async fn set_task_model(
	access: &mut Access,
	task: Uuid,
	selection: Option<
		&aidash_application::ports::authorization::commands::effects::TaskModelSelection,
	>,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	let Some(selection) = selection else {
		return Ok(());
	};
	let keys = vec![LockKey::Uuid(task)];
	// A scoped delegate establishes the parent's execution binding before
	// it can authorize the child. Take that late row NOWAIT before the
	// model write, propagating contention to the command owner (ADR 0256).
	let locked = if lock_order::late(&mut access.tx, LockResource::Tasks, &keys).is_some() {
		Some(
			crate::apps::workspaces::repositories::goals::locked_task(&mut **access.tx, task)
				.await?,
		)
	} else {
		None
	};
	if selection.is_inherited()
		&& locked
			.as_ref()
			.is_some_and(|current| current.task_model.is_some())
	{
		return Ok(());
	}
	let value = serde_json::to_value(selection.model())?;
	lock_order::execute_update_for_mode(
		&mut **access.tx,
		LockResource::Tasks,
		keys,
		LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("task_model"), Expr::value(value))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.and_where(Expr::col("status").eq(Expr::value("OPEN")));
			if selection.is_inherited() {
				update.and_where(Expr::col("task_model").is_null());
			}
		},
	)
	.await?;
	Ok(())
}

/// Takes what [`delegate_in`] waits for that ranks before the Task, for a caller
/// that locks the Task before it knows the Agent (ADR 0256).
pub(crate) async fn hold_for_delegation(access: &mut Access, task: Uuid) -> Result<()> {
	crate::marketplace::lock_catalog(&mut access.tx, false).await?;
	if let Some(thread) = access.task_thread(task).await? {
		hold_thread(access, thread).await?;
	}
	Ok(())
}

/// Waits for the Thread of an admission before its owner is locked. A caller
/// that created the Task in this transaction holds the Thread already, which is
/// all the admission needs. Asking for the stronger mode of
/// [`Thread::lock_for_authorization`] would raise a lock that others share.
///
/// [`Thread::lock_for_authorization`]: crate::apps::workspaces::models::Thread::lock_for_authorization
async fn hold_thread(access: &mut Access, thread: Uuid) -> Result<()> {
	use crate::database::lock_order::{LockKey, LockMode, LockResource, is_held};
	if is_held(
		&mut access.tx,
		LockResource::Threads,
		&LockKey::Uuid(thread),
		LockMode::KeyShare,
	) {
		return Ok(());
	}
	crate::apps::workspaces::models::Thread::lock_for_authorization(&mut **access.tx, thread).await
}

/// The Task's Thread, and whether handing the Task to `agent` closes that Card
/// to new requests: it is a Root Task and the Conductor has no `request_reply`.
async fn admission_thread(
	access: &mut Access,
	task: Uuid,
	agent: &EntityRef,
) -> Result<Option<(Uuid, bool)>> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let row: Option<(Uuid, Option<Uuid>)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("thread_id"), Alias::new("parent_id")])
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["thread_id", "parent_id"])
	.fetch_optional(&mut **access.tx)
	.await?;
	let legacy = agent.id == aidash_domain::tool::conductor::ID
		&& !aidash_domain::tool::conductor::supports_conductor_requests(&agent.version);
	Ok(row.map(|(thread, parent)| (thread, legacy && parent.is_none())))
}

/// Takes what an admission waits for before its first check locks the owner of
/// the Task's Thread: the Catalog, the Card of a legacy handover, then the
/// Thread (ADR 0256). It answers nothing, so it may run before the caller is
/// authorized. An admission that starts later in its transaction takes only
/// what is free and is refused otherwise.
async fn hold_before_admission(access: &mut Access, task: Uuid, agent: &EntityRef) -> Result<()> {
	crate::marketplace::lock_catalog(&mut access.tx, false).await?;
	let Some((thread, card)) = admission_thread(access, task, agent).await? else {
		return Ok(());
	};
	if card {
		crate::apps::execution::models::CardHead::lock_ordered(&mut **access.tx, thread).await?;
	}
	hold_thread(access, thread).await
}

pub(crate) async fn delegate_in(
	f: &Federation,
	access: &mut Access,
	task: Uuid,
	agent: &EntityRef,
) -> Result<Delegation> {
	hold_before_admission(access, task, agent).await?;
	refuse_legacy_conductor_handover(access, task, agent).await?;
	aidash_application::authorization::execution::admission::delegate(
		&mut crate::bootstrap::execution_admission_scope(f, access),
		task,
		agent,
	)
	.await
	.map_err(Into::into)
}

/// A Card with an open Conductor Request keeps a Conductor that can answer
/// it: handing its Root Task to a Conductor binding without `request_reply`
/// is refused until the requests are resolved (ADR 0240 §8). The Card's head
/// is held to the commit, so no request opens behind the check.
async fn refuse_legacy_conductor_handover(
	access: &mut Access,
	task: Uuid,
	agent: &EntityRef,
) -> Result<()> {
	let Some((card, true)) = admission_thread(access, task, agent).await? else {
		return Ok(());
	};
	let Some(ledger) =
		crate::authorization::execution::conductor::requests::lock(&mut **access.tx, card).await?
	else {
		return Ok(());
	};
	let open = ledger.open_ids();
	if open.is_empty() {
		return Ok(());
	}
	Err(Error::ToolRefused(
		RequestRefusal::CardHasOpenRequests {
			words: format!(
				"open requests {}; this Conductor version {}, the other {}",
				open.iter()
					.map(ToString::to_string)
					.collect::<Vec<_>>()
					.join(", "),
				agent.version,
				aidash_domain::tool::conductor::VERSION
			),
		}
		.refused(),
	))
}

pub(crate) async fn delegate_external_in(
	f: &Federation,
	access: &mut Access,
	task: Uuid,
	seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
) -> Result<Delegation> {
	hold_before_admission(access, task, &seat.entry).await?;
	aidash_application::authorization::execution::admission::delegate_external_seat(
		&mut crate::bootstrap::execution_admission_scope(f, access),
		task,
		seat,
	)
	.await
	.map_err(Into::into)
}

/// A Run's worker authority as its step holds it, for integration tests outside
/// this crate (#759). A test begins it while the Run's Subnode is active, ends
/// the Subnode, and then calls a path that stands in for a call that passed the
/// tool's entrance before the end. Production code gets the same authority from
/// `Guard`.
///
/// A phase keeps the task's token until it ends, so nothing on the task reaches
/// a provider or opens another transaction meanwhile (ADR 0234):
///
/// ```compile_fail,E0499
/// use aidash_application::OutsideTx;
/// use aidash_server::authorization::services::execution::StepAuthority;
/// async fn dispatch(_: &mut OutsideTx) {}
/// async fn bad(authority: &StepAuthority, outside: &mut OutsideTx) {
///     let phase = authority.phase(outside).await;
///     dispatch(outside).await;
///     drop(phase);
/// }
/// ```
#[doc(hidden)]
pub struct StepAuthority(WorkerAuthority);

impl StepAuthority {
	/// The authority of `run`. It keeps no lease, as while a step waits on a tool,
	/// so that an end is never held up by it.
	pub async fn begin(
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
	) -> Result<Self> {
		let access = required_access_for_run(outside, &f.store, &run.metadata(), true).await?;
		let meta = AuthorityMeta::from_access(&access);
		access.finish(Ok(())).await?;
		Ok(Self(WorkerAuthority::new(
			f.store.clone(),
			run.metadata(),
			None,
			ToolBatchLease::none(meta),
		)))
	}

	/// The phase production code works in, for the example above.
	pub async fn phase<'o>(
		&self,
		outside: &'o mut aidash_application::OutsideTx,
	) -> Result<impl Sized + use<'o>> {
		self.0.phase(outside).await
	}

	pub async fn sampling_approval(
		&self,
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| self.0.sampling_approval(outside, store, run, request).await,
		))
		.await
	}

	/// A Live preview start that passed the tool's admission.
	pub async fn live_preview_start(
		&self,
		store: &Store,
		run: &Run,
		command: &str,
		port: u16,
	) -> Result<Value> {
		let input = aidash_application::preview::live::Start {
			command: command.to_owned(),
			port,
		};
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| self.0.live_preview_start(outside, store, run, input).await,
		))
		.await
	}
}

/// A Subnode tool names several Agents, so a lookup that found nothing repeats
/// the one that was named. A refusal of the Catalog stays one: an exact version
/// without a Catalog Approval pauses the Run, as for any other tool.
fn member_unavailable(named: &EntityRef, error: Error) -> Error {
	match error {
		Error::NotFound(_) => Error::ToolRefused(
			aidash_domain::coordination::Refusal::Subnode(
				aidash_domain::subnodes::Refusal::MemberUnavailable(format!(
					"{}@{}",
					named.id, named.version
				)),
			)
			.refused(),
		),
		error => error,
	}
}

/// The exact Agent version a Subnode tool names. An Agent without a usable
/// stable version is reported like an unregistered one, so the Run can correct
/// the call instead of pausing.
async fn subnode_agent(lease: &mut Access, reference: &EntityRef) -> Result<EntityRef> {
	if !reference.is_latest() {
		return Ok(reference.clone());
	}
	match catalog::resolve(lease, reference, "agent", "agent.execute").await {
		Ok(entry) => Ok(EntityRef::from(&entry)),
		Err(Error::ForbiddenBecause(_)) => Err(Error::NotFound(format!(
			"no approved stable version of Agent {} is usable on this Node",
			reference.id
		))),
		Err(error) => Err(error),
	}
}

fn unavailable_thread_search(thread: Uuid, disabled: bool) -> Value {
	let mut result = json!({"thread_id":thread, "matches":[], "estimated_tokens":0,
		"truncated":false, "thread":{"status":"unavailable", "cause":if disabled {"disabled"} else {"missing"}}});
	result["estimated_tokens"] =
		json!(aidash_domain::context::estimated_tokens(&result.to_string()) + 16);
	result
}

/// Name the Thread image a reference search asks for, if this Run may read it
/// now.
async fn reference_query_image(
	store: &Store,
	lease: &mut crate::semantic::service::Lease<'_>,
	run: &Run,
	attachment: Option<&aidash_domain::semantic::retrieval::AttachmentImageQuery>,
	max_bytes: usize,
) -> Result<Option<aidash_application::ports::semantic::PlannedImage>> {
	use aidash_application::ports::semantic::retrieval::SemanticRetrievalSession as _;

	let Some(attachment) = attachment else {
		return Ok(None);
	};
	let mut scope = crate::bootstrap::semantic_retrieval_scope(store, lease);
	if !scope.attachment_seen(attachment).await? {
		return Err(aidash_application::semantic::retrieval::attachment_not_seen().into());
	}
	Ok(Some(
		scope
			.query_attachment(run.thread_id, attachment, max_bytes)
			.await?,
	))
}

/// The image whose bytes were read must still be the one this Run may read.
async fn require_same_query_image(
	store: &Store,
	lease: &mut crate::semantic::service::Lease<'_>,
	run: &Run,
	attachment: Option<&aidash_domain::semantic::retrieval::AttachmentImageQuery>,
	max_bytes: usize,
	planned: Option<&aidash_application::ports::semantic::PlannedImage>,
) -> Result<()> {
	let current = reference_query_image(store, lease, run, attachment, max_bytes).await?;
	if current.as_ref() != planned {
		return Err(Error::Conflict(
			"image query changed during retrieval".into(),
		));
	}
	Ok(())
}

fn append_reference_matches(result: &mut Value, reference: Value, max_tokens: usize) -> Result<()> {
	let reference = reference
		.as_array()
		.cloned()
		.ok_or_else(|| Error::Invalid("invalid reference matches".into()))?;
	let thread_tokens = result["estimated_tokens"].as_u64().unwrap_or(0) as usize;
	let (reference, truncated) = aidash_domain::registry::knowledge::fit_reference_matches(
		reference,
		thread_tokens,
		max_tokens,
	);
	result["reference_matches"] = json!(reference);
	result["reference_truncated"] = json!(truncated);
	Ok(())
}

#[cfg(test)]
mod image_search_tests {
	use super::*;
	#[test]
	fn missing_or_disabled_thread_keeps_the_separate_reference_results() {
		for disabled in [false, true] {
			let mut result = unavailable_thread_search(Uuid::nil(), disabled);
			append_reference_matches(
				&mut result,
				json!([{"document":{"name":"diagram.png"}}]),
				1000,
			)
			.unwrap();
			assert_eq!(result["matches"], json!([]));
			assert_eq!(result["thread"]["status"], "unavailable");
			assert_eq!(
				result["thread"]["cause"],
				if disabled { "disabled" } else { "missing" }
			);
			assert_eq!(
				result["reference_matches"][0]["document"]["name"],
				"diagram.png"
			);
		}
	}
}

/// What a Live preview start answers when it is refused after it stopped the running
/// preview. Part of the call is done, so it cannot say that nothing ran.
fn refused_after_replacement(error: Error) -> Result<Value> {
	use aidash_domain::agent_result::PART_COMMITTED;
	use aidash_domain::capabilities::faults::PodFault;
	let refusal = match error {
		Error::ToolRefused(refusal) => refusal,
		Error::Invalid(words) => Box::new(PodFault::InvalidElsewhere { words }.refusal()),
		error => return Err(error),
	};
	Ok(json!({"status": "refused", PART_COMMITTED: true, "refusal": refusal}))
}

/// The Agent's answer to a start: one whose preview is not serving failed.
fn answered_start(started: Value) -> Value {
	use aidash_domain::capabilities::faults::PodEnd;
	if started["status"]["state"] != "stopped" {
		return started;
	}
	let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
	PodEnd::PreviewNotServing {
		stop_reason: text(&started["status"]["stop_reason"]),
		startup_log: text(&started["startup_log"]),
	}
	.receipt(&text(&started["status"]["id"]))
}

#[cfg(test)]
mod live_preview_answers {
	use super::*;
	use aidash_domain::agent_result::AgentStatus;
	use aidash_domain::tool::ReceiptRefusal;

	fn status(receipt: &Value) -> AgentStatus {
		aidash_domain::agent_result::Recorded::read(&json!(
			ReceiptRefusal::result(receipt).expect("a typed receipt")
		))
		.expect("a result")
		.status()
	}

	#[test]
	fn a_start_that_is_not_serving_is_failed() {
		let answer = answered_start(json!({
			"status": {"id": Uuid::nil(), "state": "stopped", "stop_reason": "start_failed"},
			"startup_log": "address already in use",
		}));
		assert_eq!(status(&answer), AgentStatus::Failed);
		let running = json!({"status": {"state": "running"}, "startup_log": ""});
		assert_eq!(answered_start(running.clone()), running);
	}

	#[test]
	fn a_refusal_after_the_replacement_is_not_answered_as_nothing_ran() {
		let answer = refused_after_replacement(Error::Invalid("words".into())).unwrap();
		assert_eq!(status(&answer), AgentStatus::Failed);
		assert_eq!(answered_start(answer.clone()), answer);
	}
}

fn attachment_copy_ids(input: &Value) -> Result<(Uuid, Uuid)> {
	use aidash_domain::capabilities::faults::PodFault;
	let attachment_id: Uuid = serde_json::from_value(input["id"].clone())
		.map_err(|_| Error::from(PodFault::AttachmentIdInvalid))?;
	let key: Uuid = serde_json::from_value(input["idempotency_key"].clone())
		.map_err(|_| Error::from(PodFault::AttachmentCopyKeyNotUuid))?;
	Ok((attachment_id, key))
}

#[cfg(test)]
mod attachment_copy_arguments {
	use super::*;

	#[test]
	fn invalid_copy_keys_explain_how_to_retry_the_same_copy() {
		// Both legacy revisions occurred in the 34 rejected calls.
		for revision in [1, 5] {
			let input = json!({"id":Uuid::from_u128(1),"path":"sample.txt",
                               "idempotency_key":"copy-sample","expected_revision":revision});
			let error = attachment_copy_ids(&input).unwrap_err().to_string();
			assert!(error.contains("idempotency_key") && error.contains("UUID"));
			assert!(error.contains("across its retries"));
			assert!(
				error
					.split_whitespace()
					.any(|word| Uuid::parse_str(word.trim_end_matches(',')).is_ok())
			);
		}
	}
}

impl WorkerAuthority {
	pub(crate) async fn judgment_target(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
	) -> Result<(Option<String>, aidash_domain::goal::scope::GoalRevision)> {
		let mut phase = self.phase(outside).await?;
		let target =
			crate::apps::workspaces::repositories::goals::judgment_target(&mut **phase.tx, task)
				.await;
		phase.finish(target).await
	}

	pub(crate) async fn conductor_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<crate::apps::workspaces::repositories::conducted::RequestContext> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			let mut context =
				crate::apps::workspaces::repositories::conducted::request_context(access, thread)
					.await?;
			// The Conductor reads a chosen Playbook as reference material in its
			// first input, without a tool call (contract section 3). A Recall does
			// not hide the document from a Thread that already runs.
			if let Some(choice) = context.playbooks.clone()
				&& let Ok(record) = serde_json::from_value::<
					aidash_domain::threads::playbooks::ThreadPlaybooks,
				>(choice)
			{
				let mut envelopes = Vec::new();
				for reference in &record.items {
					let (entry, playbook) =
						crate::apps::identity::services::execution::conductor::playbook_document(
							access, reference,
						)
						.await?;
					envelopes.push(
						crate::apps::identity::services::execution::conductor::playbook_envelope(
							reference, &entry, &playbook,
						),
					);
				}
				context.playbook_envelopes = Some(json!({"use": record.r#use, "items": envelopes}));
			}
			Ok(context)
		}
		.await;
		phase.finish(result).await
	}
	pub(crate) async fn filter_exposure_specifications(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		specs: &mut std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec>,
	) -> Result<()> {
		use aidash_application::authorization::tools::filter_subnode;
		use aidash_domain::tool::providers::ToolDescriptor;
		let snapshot = run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		// capability_search/describe/load reconstruct specifications from the pin.
		// Apply current Tenant switches even when the alias was already loaded.
		let disabled = {
			let mut phase = self.phase(outside).await?;
			let tenant = phase.identity.tenant.clone();
			let settings = crate::apps::identity::repositories::execution_settings::get(
				&mut **phase.tx,
				&tenant,
			)
			.await;
			phase.finish(settings).await?.disabled_preinstalled_tools
		};
		let mut contracts = std::collections::BTreeMap::new();
		for binding in &snapshot.bindings {
			if let Some(alias) = &binding.alias
				&& binding.excluded_reason.is_none()
				&& specs.contains_key(alias)
			{
				if aidash_domain::tool::preinstalled::disabled(&binding.identity.id, &disabled) {
					specs.remove(alias);
					continue;
				}
				let descriptor: ToolDescriptor =
					serde_json::from_value(binding.definition.config.clone())?;
				contracts.insert(
					alias.clone(),
					descriptor.declared_contract(binding.identity.clone())?,
				);
			}
		}
		let repository = crate::bootstrap::agent_tool_repository(self, run);
		if filter_subnode(outside, &repository, &mut contracts, Clone::clone)
			.await?
			.is_some()
		{
			specs.retain(|alias, _| contracts.contains_key(alias));
		}
		Ok(())
	}

	pub(crate) async fn subnode_coordination(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Option<aidash_application::ports::authorization::tools::SubnodeCoordination>> {
		let mut none = std::collections::BTreeMap::<String, ()>::new();
		aidash_application::authorization::tools::filter_subnode(
			outside,
			&crate::bootstrap::agent_tool_repository(self, run),
			&mut none,
			|_| unreachable!("empty map"),
		)
		.await
		.map_err(Into::into)
	}
	/// Tool authorization refreshed the Home request and checked both tool
	/// lists, the mapped principal and task.complete under this receiver lease.
	/// Commit the note in that transaction before returning its receipt. No
	/// second transaction or Home call may overlap it (#2269).
	pub(crate) async fn note_receiver_version(
		&self,
		store: &Store,
		run: &Run,
		key: &str,
		input: &aidash_domain::deliverable::OutsideVersion,
	) -> Result<()> {
		let mut call = self.call().await?;
		let mut access = call.take().await.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let result = record_version(store, &mut access, run, key, input).await;
		let result = access.finish(result).await;
		self.retake(&mut call)
			.await
			.map_err(authority_gone_after_effect)?;
		// Remember the Agent through the already-held `call` instead of
		// calling `self.lend_own_agent()`, which would deadlock on the same
		// `OwnedRwLockWriteGuard`.
		let lent = match Self::remember_agent(call.access_mut()?, &run.metadata()).await {
			Err(Error::ForbiddenBecause(_)) => Ok(()),
			remembered => remembered,
		};
		if let Err(error) = lent {
			return call.end(Err(authority_gone_after_effect(error))).await;
		}
		call.end(result).await
	}

	pub(crate) async fn thread_search(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		input: Value,
	) -> Result<Value> {
		let held = self.release().await?;
		let result = async {
			let mut access = required_access_for_run(outside, store, &run.metadata(), true).await?;
			// A search leaves a Node that did not answer alone for a while, like the
			// lists a person reads; the Run's other reads still ask it (#770, Q16).
			access.lists = true;
			let saved = crate::semantic::native_memory::SavedLease::from_access(access).await?;
			let mut result =
				Self::thread_search_in(outside, &saved, store, run, input.clone()).await?;
			let input = &input;
			let card_matches = saved
				.scoped_boxed(outside, store, run.thread_id, move |lease, _| {
					Box::pin(async move {
						crate::apps::workspaces::repositories::team_search::search(
							lease.access().ok_or_else(|| {
								Error::Internal("the saved lease holds no authority".into())
							})?,
							run,
							input,
						)
						.await
					})
				})
				.await?;
			if let Some(matches) = card_matches {
				result["card_matches"] = json!(matches);
			}
			Ok(result)
		}
		.await;
		self.restored(outside, held, result).await
	}
	async fn thread_search_in(
		outside: &mut aidash_application::OutsideTx,
		saved: &crate::semantic::native_memory::SavedLease,
		store: &Store,
		run: &Run,
		input: Value,
	) -> Result<Value> {
		let attachment = if let Some(selection) = input.get("image").filter(|v| !v.is_null()) {
			let selection: aidash_domain::media::ThreadAttachmentSelection =
				serde_json::from_value(selection.clone())?;
			Some(aidash_domain::semantic::retrieval::AttachmentImageQuery {
				run_id: run.id,
				message_id: selection.message_id,
				attachment_id: selection.attachment_id,
				expected_digest: selection.expected_digest,
			})
		} else {
			None
		};
		let attachment = attachment.as_ref();
		let query = &input;
		let (reference, spec, search) = saved
			.scoped_boxed(outside, store, run.thread_id, move |lease, _| {
				Box::pin(async move {
					let input = query;
					lease.durable();
					lease.thread(run.thread_id, "semantic.search").await?;
					let reference = run
						.context
						.binding_snapshot
						.as_deref()
						.and_then(|snapshot| {
							snapshot
								.definitions
								.iter()
								.find(|entry| entry.identity == snapshot.agent)
						})
						.and_then(|entry| entry.definition.config.get("reference_embedding"))
						.filter(|value| !value.is_null())
						.map(|value| {
							serde_json::from_value::<aidash_domain::registry::EntityRef>(
								value.clone(),
							)
						})
						.transpose()?;
					if let Some(reference) = &reference {
						aidash_application::generation::embedding::require_reference_policy(
							&mut crate::bootstrap::generation_embedding_authority_scope(
								lease.access().ok_or_else(|| {
									Error::Internal("the saved lease holds no authority".into())
								})?,
							),
							store.deployment.as_str(),
							reference,
						)
						.await?;
					}
					let index = crate::apps::knowledge::models::SemanticIndexe::locked_late(
						lease.tx(),
						run.thread_id,
						false,
					)
					.await?;
					let spec: Option<aidash_domain::semantic::indexing::IndexingSpec> = index
						.map(|index| serde_json::from_value(index.spec))
						.transpose()?;
					let limit = input["limit"].as_u64().map_or(5, |value| value as usize);
					let max_tokens = input["max_tokens"]
						.as_u64()
						.map_or(4096, |value| value as usize);
					if limit == 0 || limit > 20 || max_tokens == 0 || max_tokens > 32768 {
						return Err(Error::Invalid("invalid semantic search limits".into()));
					}
					let search = crate::apps::knowledge::serializers::contracts::Search {
						query: input["query"].as_str().unwrap_or_default().to_owned(),
						attachment: attachment.cloned(),
						agent: None,
						metadata: json!({}),
						limit: input["limit"].as_u64().map_or_else(
							|| spec.as_ref().map_or(5, |spec| spec.max_results.min(5)),
							|value| {
								spec.as_ref().map_or(value as usize, |spec| {
									(value as usize).min(spec.max_results)
								})
							},
						),
						max_tokens: input["max_tokens"].as_u64().map_or_else(
							|| spec.as_ref().map_or(4096, |spec| spec.max_result_tokens),
							|value| {
								spec.as_ref().map_or(value as usize, |spec| {
									(value as usize).min(spec.max_result_tokens)
								})
							},
						),
					};
					Ok((reference, spec, search))
				})
			})
			.await?;
		let limit = input["limit"].as_u64().map_or(5, |value| value as usize);
		let max_tokens = input["max_tokens"]
			.as_u64()
			.map_or(4096, |value| value as usize);
		let mut result = if spec.as_ref().is_some_and(|spec| spec.enabled) {
			serde_json::to_value(
				crate::semantic::service::search_in(
					store,
					outside,
					saved,
					run.thread_id,
					search,
					Some(run.id),
					None,
				)
				.await?,
			)?
		} else {
			unavailable_thread_search(run.thread_id, spec.is_some())
		};
		if reference.is_some() {
			let limit = limit.min(8);
			// The same image query, read under the same rules as the Thread
			// search, against this agent version's private Reference Documents.
			let max_bytes = aidash_domain::semantic::indexing::default_max_image_bytes();
			let planned = saved
				.scoped_boxed(outside, store, run.thread_id, move |lease, _| {
					Box::pin(reference_query_image(
						store, lease, run, attachment, max_bytes,
					))
				})
				.await?;
			let content = match &planned {
				Some(planned) => Some(
					planned
						.with_bytes(attachment_bytes::read_image(store, outside, planned).await?),
				),
				None => None,
			};
			let (planned, content) = (planned.as_ref(), content.as_ref());
			// The image is checked again in the transaction that reserves its
			// embedding, so an image the person may no longer see is never sent.
			let prepared = saved
				.scoped_boxed(outside, store, run.thread_id, move |lease, _| {
					Box::pin(async move {
						require_same_query_image(store, lease, run, attachment, max_bytes, planned)
							.await?;
						let embedded = match content {
							Some(content) => aidash_domain::semantic::EmbeddingInput::Image {
								media_type: &content.media_type,
								bytes: &content.bytes,
							},
							None => aidash_domain::semantic::EmbeddingInput::Text(
								query["query"].as_str().unwrap_or_default(),
							),
						};
						let prepared =
							crate::apps::registry::services::knowledge::prepare_reference_image_context(
								lease.access().ok_or_else(|| Error::Internal("the saved lease holds no authority".into()))?,
								store,
								run,
								embedded,
							)
							.await?;
						Ok(prepared)
					})
				})
				.await?;
			let reference = if let Some(prepared) = prepared {
				let (config, collections, vector) =
					crate::apps::registry::services::knowledge::embed_reference_image_context(
						outside, prepared,
					)
					.await?;
				let config = &config;
				saved
					.scoped_boxed(outside, store, run.thread_id, move |lease, _| {
						Box::pin(async move {
							let finished =
								crate::apps::registry::services::knowledge::finish_reference_image_context(
									lease.access().ok_or_else(|| Error::Internal("the saved lease holds no authority".into()))?,
									store,
									run,
									config,
									collections,
									vector,
									limit,
								)
								.await?;
							require_same_query_image(
								store, lease, run, attachment, max_bytes, planned,
							)
							.await?;
							Ok(finished)
						})
					})
					.await?
			} else {
				None
			};
			append_reference_matches(
				&mut result,
				reference.unwrap_or_else(|| json!([])),
				max_tokens,
			)?;
		}
		aidash_domain::unconfirmed::for_tool(&mut result);
		Ok(result)
	}
	/// The Envelope an Agent reads for a call whose effect needed no transaction of its own.
	async fn shaped(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		area: &aidash_domain::capabilities::sessions::Area,
		key: &str,
		result: Value,
	) -> Result<Value> {
		let mut access = self.under_lease(outside).await?;
		let shaped = aidash_application::capabilities::files::envelope(
			&mut crate::bootstrap::file_scope(Some(store), &mut access, Some(run)),
			area,
			key,
			result,
		)
		.map_err(Error::from);
		access.finish(shaped).await.map(|envelope| {
			// The wire Envelope flattens the result beside its own fields.
			let mut wire = match envelope.result {
				Value::Object(fields) => fields,
				_ => Default::default(),
			};
			wire.insert("operation_id".into(), json!(envelope.operation_id));
			wire.insert("status".into(), json!(envelope.status));
			wire.insert("policy_revision".into(), json!(envelope.policy_revision));
			wire.insert("area_id".into(), json!(envelope.area_id));
			wire.insert("generation".into(), json!(envelope.generation));
			wire.insert("revision".into(), json!(envelope.revision));
			Value::Object(wire)
		})
	}

	/// `outbound_get` by a Run executing here for another Home (ADR 0139, decision 22). The
	/// Home's person at the root of the chain is asked first; only an explicit approval makes
	/// the read `approved` here, where the existing worker fetches it under this Node's own
	/// origins and authority. A repeat of the call (the same key) reads the Home's answer.
	pub(crate) async fn outbound_to_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		home: &Home,
		input: Value,
		key: &str,
	) -> Result<Value> {
		use aidash_application::capabilities::approvals::{
			HomeAnswer, HomeOutbound, home_begin, home_settle,
		};
		use aidash_application::ports::capabilities::files::FileScopePort as _;
		let metadata = run.metadata();
		let begun = {
			let mut access = self.under_lease(outside).await?;
			let result: Result<_> = async {
				crate::apps::execution::repositories::subnodes::require_writable(
					access.tx.native_mut(),
					run.thread_id,
				)
				.await?;
				let (input, area) = {
					let mut scope =
						crate::bootstrap::file_scope(Some(store), &mut access, Some(run));
					let input = aidash_application::capabilities::files::admit_tool(
						&mut scope,
						&metadata,
						"outbound_get",
						input,
					)
					.await?;
					let area = scope.for_run(&metadata).await?;
					(input, area)
				};
				let outbound: aidash_domain::capabilities::approvals::Outbound =
					serde_json::from_value(input)
						.map_err(|error| aidash_application::Error::Invalid(error.to_string()))?;
				let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
				scope.run = Some(Box::new(run.clone()));
				let read = run
					.context
					.binding_snapshot
					.as_deref()
					.map(aidash_domain::exposure::ExposurePolicy::of_snapshot)
					.transpose()?
					.is_some_and(|policy| policy.is_deferred());
				let begun = if read {
					HomeOutbound::Settled(
						aidash_application::capabilities::approvals::prepare_read(
							&mut scope, &metadata, area.id, outbound,
						)
						.await?,
					)
				} else {
					home_begin(&mut scope, &metadata, area.id, outbound).await?
				};
				Ok((area, begun))
			}
			.await;
			access.finish(result).await
		};
		let (area, begun) = match begun {
			Ok(begun) => begun,
			Err(error) => return blocked(key, error),
		};
		let ask = match begun {
			HomeOutbound::Settled(view) => {
				return self.shaped(outside, store, run, &area, key, view).await;
			}
			HomeOutbound::Ask(ask) => ask,
		};
		// The Home's person is asked outside any transaction of this Node.
		let answer = match ask.home_request {
			None => match home
				.forward_outbound_request(outside, &ask.prompt, &ask.key)
				.await
			{
				Ok(request) => HomeAnswer::Asked(request.id),
				Err(error) => return blocked(key, error),
			},
			Some(id) => match home.forward_outbound_read(outside, id).await {
				Ok(request) => HomeAnswer::Read {
					request: id,
					verdict: aidash_domain::capabilities::approvals::home_verdict(
						request.response.as_ref(),
						request.answered_by.as_deref(),
					),
				},
				Err(error) => return blocked(key, error),
			},
		};
		let settled = {
			let mut access = self.under_lease(outside).await?;
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			scope.run = Some(Box::new(run.clone()));
			let result = home_settle(&mut scope, &metadata, ask.record, answer)
				.await
				.map_err(Error::from);
			access.finish(result).await
		};
		match settled {
			Ok(view) => self.shaped(outside, store, run, &area, key, view).await,
			Err(error) => blocked(key, error),
		}
	}

	/// `thread_message` with files by a Run executing here for another Home (ADR 0139,
	/// decision 20): the Run's files are snapshotted here as a local message's are, and the
	/// Home stores them as Thread Attachments of the message it posts for the Agent. No
	/// transaction is held while the Home takes them; the receipt is cached under the call's key
	/// after, so a repeat sends nothing twice.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn message_files_to_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		home: &Home,
		key: &str,
		content: &str,
		paths: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<Option<u64>> {
		// The step's lease is a transaction, so the call gives it up while the files
		// move; each phase proves the Run's authority in one of its own.
		let (bytes, auth_hold) = self
			.outside_transaction(outside, async |outside| {
				self.send_files_to_home(
					outside,
					store,
					run,
					home,
					key,
					content,
					paths,
					descriptions,
				)
				.await
			})
			.await??;
		if let Some(hold) = auth_hold {
			hold.release().await;
		}
		Ok(bytes)
	}
	#[allow(clippy::too_many_arguments)]
	async fn send_files_to_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		home: &Home,
		key: &str,
		content: &str,
		paths: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<(
		Option<u64>,
		Option<crate::database::authority_change::InFlightHoldGuard>,
	)> {
		use sha2::{Digest, Sha256};
		let receipt_key = {
			let mut hash = Sha256::new();
			hash.update(run.id.as_bytes());
			hash.update(key.as_bytes());
			hash.update(9_u64.to_be_bytes());
			let digest = hash.finalize();
			Uuid::from_bytes(digest[..16].try_into().expect("digest has 16 bytes"))
		};
		let receipt_digest = crate::registry::digest(&json!([
			"thread_message_files",
			run.id,
			content,
			paths,
			descriptions
		]));
		let mut rounds = OutsideRounds::default();
		let attempted = loop {
			let placed = rounds.take();
			let attempt = async {
				let mut access = self.under_lease(outside).await?;
				let result: Result<_> = async {
					crate::apps::execution::repositories::subnodes::require_writable(
						access.tx.native_mut(),
						run.thread_id,
					)
					.await?;
					let mut scope =
						crate::bootstrap::file_scope(Some(store), &mut access, Some(run));
					scope.outside = placed;
					aidash_application::capabilities::files::prepare_message_files_once(
						&mut scope,
						&run.metadata(),
						receipt_key,
						&receipt_digest,
						false,
					)
					.await
					.map_err(Into::into)
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.settle_outside(outside, &mut rounds, store, run, None, attempt)
				.await
			{
				break attempted;
			}
		};
		let pod = attempted?;
		// A cached receipt means the message was already sent.
		let Some(pod) = pod else {
			return Ok((None, None));
		};
		let snapshots =
			aidash_application::capabilities::files::snapshot_message_files(outside, pod, paths)
				.await?;
		if let Some((file, _)) = snapshots.files.iter().find(|(file, _)| {
			file.media_type.starts_with("image/") && !descriptions.contains_key(&file.path)
		}) {
			return Err(Error::Invalid(format!(
				"{} is an image: give it an Image Description in image_descriptions",
				file.path
			)));
		}
		let attached = descriptions
			.iter()
			.filter(|(path, _)| paths.contains(*path))
			.map(|(path, text)| (path.clone(), text.clone()))
			.collect();
		let tenant = self.meta().await.identity.tenant;
		let auth_hold = loop {
			if let Some(hold) = store
				.pool
				.in_flight()
				.try_acquire_authority(&tenant)
				.await?
			{
				break hold;
			}
			crate::database::authority_change::enter(&store.pool, &tenant).await;
			let mut access = self.under_lease(outside).await?;
			let writable = crate::apps::execution::repositories::subnodes::require_writable(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await;
			access.finish(writable).await?;
		};
		let delivered = async {
			let receipt = home
				.deliver(
					outside,
					&format!("message:{key}"),
					&aidash_domain::federation::delivery::Purpose::Message {
						content: content.to_owned(),
						descriptions: attached,
					},
					&snapshots,
				)
				.await
				.map_err(after_effect)?;
			let mut access = self.under_lease(outside).await?;
			let cached = crate::apps::execution::capabilities::sessions::cache(
				&mut access,
				receipt_key,
				&receipt_digest,
				&json!({"sent":true}),
			)
			.await;
			access.finish(cached).await?;
			Ok(Home::free_bytes(&receipt))
		}
		.await;
		match delivered {
			Ok(bytes) => Ok((bytes, Some(auth_hold))),
			Err(error) => {
				auth_hold.release().await;
				Err(error)
			}
		}
	}
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn message_with_files(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		key: &str,
		content: &str,
		paths: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<()> {
		let receipt_key = message_files::operation_id(run.id, key, 9);
		let receipt_digest = if descriptions.is_empty() {
			crate::registry::digest(&json!(["thread_message_files", run.id, content, paths]))
		} else {
			crate::registry::digest(&json!([
				"thread_message_files",
				run.id,
				content,
				paths,
				descriptions
			]))
		};
		// Admitted, streamed with no transaction open, then admitted again on
		// the Run as it is now (#1168).
		// The step's lease is a transaction, so the call gives it up for all of
		// that, and each phase proves the Run's authority in one of its own.
		self.outside_transaction(outside, async |outside| {
			message_files::three_phases(
				outside,
				&mut message_files::Local {
					worker: self,
					store,
					run,
					key,
					content,
					paths,
					descriptions,
					receipt_key,
					receipt_digest,
					agent: run.executor_subject(store.deployment.as_str()),
				},
			)
			.await
		})
		.await?
	}
	pub(crate) async fn copy_thread_attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		home: &Home,
		input: Value,
	) -> Result<Value> {
		use crate::apps::{
			execution::{
				capabilities::sessions,
				repositories::{operations::pods, subnodes},
			},
			workspaces::repositories::scratch,
		};
		use aidash_application::{capabilities::pod::files, scratch::copy_would_disclose};
		use aidash_domain::capabilities::faults::{PodFault, RuntimeGap};
		use aidash_domain::registry::rules::validate_path;

		use crate::apps::identity::repositories::visibility::records::hides_record;

		let (attachment_id, key) = attachment_copy_ids(&input)?;
		let remote_attachment = {
			// It reads the confirmed input in transactions of its own.
			let home = home.clone();
			crate::apps::execution::repositories::agent::output_beside_step(move |outside| {
				Box::pin(async move {
					home.download_confirmed_attachment(outside, attachment_id)
						.await
				})
			})
			.await??
		};
		let mut call = self.call(outside).await?;
		let mut auth_hold: Option<crate::database::authority_change::InFlightHoldGuard> = None;
		let mut subnode_hold: Option<crate::database::authority_change::InFlightHoldGuard> = None;
		let result = async {
			let mut visibility = VisibilityEpoch::begin_beside(store, "tool").await?;
			// Placing the Task Pod runs with the lease released; the copy is
			// then checked again under a new fork. So does reading the attachment.
			// The file is written with the lease released too, and recorded under
			// a last fork. Whenever a Subnode in-flight lock is held across a
			// lease release, the Tenant's in-flight authority lock is held beside
			// it so an Authority Change cannot queue on `authorization_bundles`
			// behind a waiting Subnode end.
			let mut placed = None;
			let mut fetched: Option<(String, bytes::Bytes)> = None;
			let mut rounds = 0;
			let copy = loop {
				let access = Access::under_lease(call.access()?).await?;
				let mut lease = crate::collaboration::access::Lease::from_access(access);
				let result = async {
					let metadata = run.metadata();
					let access = lease.access_mut();
					let shared = remote_attachment.as_ref().map(|(record, _)| record);
					// A repeat of a completed copy returns its first result before any check can
					// refuse. The result describes the attachment, so a Run that can no longer
					// read it learns only that a copy ran (ADR 0258).
					let call = sessions::CopyCall {
						run: run.id,
						arguments: crate::registry::digest(&input),
					};
					if let Some(first) = sessions::completed_copy(access, key, &call).await? {
						return match attachment_source(access, run, shared, attachment_id).await {
							Ok(_) => Ok(AttachmentCopy::Answer(first)),
							Err(error) if hides_record(&error) => Ok(AttachmentCopy::Answer(
								withheld_attachment_copy(&key.to_string()),
							)),
							Err(error) => Err(error),
						};
					}
					if subnode_hold.is_none()
						&& let Some(subnode) = subnodes::require_writable_subnode(
							access.tx.native_mut(),
							run.thread_id,
						)
						.await?
					{
						if auth_hold.is_none() {
							match store
								.pool
								.in_flight()
								.try_acquire_authority(&access.identity.tenant)
								.await?
							{
								Some(hold) => auth_hold = Some(hold),
								None => return Ok(AttachmentCopy::YieldForAuthorityChange),
							}
						}
						subnode_hold = Some(store.pool.in_flight().acquire_subnode(subnode).await?);
					}
					if metadata.phase.is_terminal()
						|| run.control != aidash_domain::RunControl::Active
					{
						return Err(PodFault::RunNotActive.into());
					}
					let (local_input, record) =
						attachment_source(access, run, shared, attachment_id).await?;
					let source_thread = local_input.unwrap_or(run.thread_id);
					// The recipient may require the exact bytes the sender named (#1341).
					aidash_application::tools::attachment_copy_digest(
						&input,
						record["sha256"].as_str().unwrap_or_default(),
					)?;
					// A copy can be the Task's first Pod use, so it places the Task Pod.
					let pod = pods::context_under_lease(
						store,
						access,
						&metadata,
						placed.as_ref(),
						pods::space_refused,
					)
					.await?
					.ok_or_else(|| {
						Error::from(PodFault::RuntimeUnavailable {
							gap: RuntimeGap::NoExecutionPod,
						})
					})?;
					use reinhardt::query::{
						Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
					};
					let message: Uuid = serde_json::from_value(record["message_id"].clone())?;
					let exchange = remote_attachment.is_some()
						|| local_input.is_some()
						|| crate::database::native::query(
							&Query::select()
								.column(Alias::new("id"))
								.from(Alias::new("messages"))
								.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
								.and_where(Expr::col("id").eq(Expr::value(message)))
								.and_where(Expr::col("run_id").is_not_null())
								.and_where(Expr::col("idempotency_key").like(format!(
									"{}%:exchange-files",
									aidash_domain::run_input::TEAM_NOTICE_PREFIX
								)))
								.to_string(PostgresQueryBuilder),
						)
						.fetch_optional(&mut **access.tx)
						.await?
						.is_some();
					if exchange {
						if pod
							.runtime
							.execution_fence()
							.is_none_or(|fence| fence.task_id != run.task_id)
						{
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							));
						}
					} else if !attachment_audience_allows(access, run, &pod, attachment_id).await? {
						return Ok(AttachmentCopy::Answer(copy_would_disclose()));
					}
					let path = match input["path"].as_str() {
						Some(path) => path.to_owned(),
						None => {
							let filename = record["attachment"]["filename"]
								.as_str()
								.ok_or_else(|| Error::from(PodFault::AttachmentFilenameMissing))?;
							validate_path(filename)?;
							format!("threads/{}/{filename}", run.thread_id)
						}
					};
					if exchange && !path.starts_with(&format!("threads/{}/", run.thread_id)) {
						return Err(PodFault::CopyOutsideTaskLayer {
							directory: format!("threads/{}/", run.thread_id),
						}
						.into());
					}
					validate_path(&path)?;
					let digest = crate::registry::digest(&json!([
						"attachment_copy",
						run.id,
						attachment_id,
						path,
						record["sha256"]
					]));
					if let Some(cached) = sessions::cached_copy(access, key, &digest).await? {
						return Ok(AttachmentCopy::Answer(cached));
					}
					let tenant = access.identity.tenant.clone();
					let (media_type, content) = match &remote_attachment {
						Some((_, content)) => (
							serde_json::from_value::<String>(
								record["attachment"]["media_type"].clone(),
							)?,
							content.clone(),
						),
						None => {
							let (attachment, _) =
								aidash_application::threads::channels::authorize_download(
									&mut crate::bootstrap::channel_scope(store, &mut lease),
									source_thread,
									attachment_id,
								)
								.await?;
							match &fetched {
								Some((digest, content)) if *digest == attachment.sha256 => {
									(attachment.media_type, content.to_vec())
								}
								_ => {
									return Err(Error::OutsideTransaction(
										crate::error::HandedBack::new(
											pods::OutsideWork::Attachment(Box::new(
												AttachmentBytes::of(&tenant, &attachment)?,
											)),
										),
									));
								}
							}
						}
					};
					let receipt = json!({
						"status":"completed", "location":if exchange {"task_layer"} else {"scratch"}, "path":path,
						"digest":record["sha256"], "media_type":media_type,
						"source":{"message_id":record["message_id"],"attachment_id":attachment_id},
					});
					Ok(AttachmentCopy::Write(Box::new(AttachmentWrite {
						pod,
						path,
						content,
						digest,
						call,
						receipt,
					})))
				}
				.await;
				match lease.finish(result).await {
					Err(Error::OutsideTransaction(work)) if rounds < OUTSIDE_ROUNDS => {
						rounds += 1;
						drop(visibility);
						let (done, epoch) = self
							.outside_lease(outside, &mut call, store, run, None, work)
							.await?;
						visibility = epoch;
						match done {
							OutsideDone::Attachment { digest, bytes } => {
								fetched = Some((digest, bytes))
							}
							done => placed = Some(done),
						}
					}
					Err(error) => return Err(error),
					Ok(AttachmentCopy::Answer(value)) => return Ok(value),
					Ok(AttachmentCopy::YieldForAuthorityChange) => {
						drop(visibility);
						visibility = self
							.yield_for_authority_change(outside, &mut call, store)
							.await?;
						continue;
					}
					Ok(AttachmentCopy::Write(copy)) => {
						if auth_hold.is_none() {
							let tenant = call.identity().tenant.clone();
							match store
								.pool
								.in_flight()
								.try_acquire_authority(&tenant)
								.await?
							{
								Some(hold) => auth_hold = Some(hold),
								None => {
									drop(visibility);
									visibility = self
										.yield_for_authority_change(outside, &mut call, store)
										.await?;
									continue;
								}
							}
						}
						break copy;
					}
				}
			};
			let AttachmentWrite {
				pod,
				path,
				content,
				digest,
				call: copied,
				mut receipt,
			} = *copy;
			drop(visibility);
			let tenant = call.identity().tenant.clone();
			// The settlement below decides what a changed policy means for the answer.
			let (wrote, _visibility, _) = self
				.run_without_pod_file_authority(outside, &mut call, store, async |outside| {
					// While storage is held nothing is written, and the call is deferred.
					pods::require_app_writable_storage(outside, store, &tenant, run.task_id)
						.await?;
					files::write(outside, &pod, &run.id.to_string(), &path, &content, None).await
				})
				.await?;
			let size = match wrote? {
				files::Written::Whole(size) => size,
				// Not cached under the key, so a repeat of the call writes again.
				files::Written::Unfinished(end) => return Ok(end.receipt(&key.to_string())),
			};
			receipt["size"] = json!(size);
			// The file is whole under its name from here on, so no answer may say that
			// nothing ran.
			let shared = remote_attachment.as_ref().map(|(record, _)| record);
			enum Settlement {
				Completed(Value),
				Refused(Value),
			}
			let settled = async {
				Self::remember_file_catalog(call.access_mut()?, run, None).await?;
				let mut access = Access::under_lease(call.access()?).await?;
				let result = async {
					if subnode_hold.is_none() {
						subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
					}
					// Recheck both the copying Run's source access and every
					// eligible reader of the destination before caching or
					// leaving the written bytes readable.
					match attachment_source(&mut access, run, shared, attachment_id).await {
						Ok(_) => {}
						Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
							return Ok(Settlement::Refused(withheld_attachment_copy(
								&key.to_string(),
							)));
						}
						Err(error) => return Err(error),
					}
					if !exchange && !attachment_audience_allows(&mut access, run, &pod, attachment_id).await? {
						return Ok(Settlement::Refused(copy_would_disclose()));
					}
					let receipt = match sessions::cached_copy(&mut access, key, &digest).await? {
						Some(first) => first,
						None => {
							sessions::cache_copy(&mut access, key, &digest, &copied, &receipt)
								.await?;
							receipt
						}
					};
					Ok(Settlement::Completed(receipt))
				}
				.await;
				access.finish(result).await
			}
			.await;
			match settled {
				Ok(Settlement::Completed(receipt)) => Ok(receipt),
				Ok(Settlement::Refused(answer)) => {
					// Release the lease before calling the Runner to empty the
					// destination so bytes written during a concurrent revocation
					// do not remain readable.
					call.release().await?;
					if let Err(error) = files::write_stream(
						outside,
						&pod,
						&run.id.to_string(),
						&path,
						tokio::io::empty(),
						0,
						None,
					)
					.await
					{
						tracing::warn!(%error, run = %run.id, path = %path, "a refused attachment copy could not be emptied");
					}
					if !call.opened() {
						self.retake(&mut call)
							.await
							.map_err(authority_gone_after_effect)?;
					}
					Ok(answer)
				}
				Err(error) => files::after_write(error.into(), &key.to_string()).map_err(Into::into),
			}
		}
		.await;
		if let Some(hold) = subnode_hold.take() {
			hold.release().await;
		}
		if let Some(hold) = auth_hold.take() {
			if result.is_ok() && !call.opened() && call.is_held() {
				call.park_in_flight(hold).await;
			} else {
				hold.release().await;
			}
		}
		call.end(result).await
	}
	/// Concurrent core tool calls of one Run share the outer authority lease.
	/// Each call runs in its own inner transaction while the outer transaction
	/// keeps the authorization locks, so revocation waits until every concurrent
	/// call ends. Exclusive users take the write lock. A `shared_read` call
	/// loads its Working Area with a shared row lock so batched reads overlap.
	#[allow(clippy::too_many_arguments)]
	pub async fn core_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
		shared_read: bool,
	) -> Result<Value> {
		if matches!(name, "skill_list" | "skill_load" | "skill_read") {
			let mut access = self.under_lease(outside).await?;
			let result =
				Self::release_skill_tool(store, &mut access, run, name, input.clone()).await;
			match access.finish(result).await {
				Ok(Some(mut result)) => {
					result["status"] = json!("completed");
					result["operation_id"] = json!(key);
					return Ok(result);
				}
				Ok(None) => {}
				Err(error) => return blocked(key, error),
			}
		}

		if matches!(name, "live_preview_start" | "live_preview_stop") {
			return self
				.live_preview_tool(outside, store, run, name, input)
				.await;
		}
		use crate::capabilities::service::Invocation;
		if aidash_domain::tool::concurrency::pod_file_call(name, &input) {
			return match self
				.pod_file_tool(outside, store, run, name, input, key)
				.await
			{
				Ok(result) => Ok(result),
				Err(Error::ForbiddenBecause(_)) => blocked_in_work(
					name,
					key,
					scratch_access_denied(run.id, "the Run lacks authority for this Scratch tool")
						.into(),
				),
				Err(error) => blocked_in_work(name, key, error),
			};
		}
		let mut access = self.under_lease(outside).await?;
		let revision = access.snapshot.revision;
		let prepared = Self::prepare_core_tool(
			&mut access,
			store,
			run,
			name,
			input.clone(),
			key,
			shared_read,
			None,
		)
		.await;
		match access.finish(prepared).await {
			Ok(Invocation::Outside(work)) => {
				let mut call = self.call(outside).await?;
				if call.access()?.snapshot.revision != revision {
					return call
						.end(Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::ReadRecheckFailed,
						)))
						.await;
				}
				let result = async {
					let mut work = work;
					for _ in 0..OUTSIDE_ROUNDS {
						let (drawn, _visibility) = self
							.without_pod_file_authority(
								outside,
								&mut call,
								store,
								|| {
									Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::PolicyDenied,
									)
								},
								async |outside| {
									work.execute(store, outside).await.map_err(Into::into)
								},
							)
							.await?;
						Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
						let mut access = Access::under_lease(call.access()?).await?;
						let prepared = Self::prepare_core_tool(
							&mut access,
							store,
							run,
							name,
							input.clone(),
							key,
							shared_read,
							Some(drawn),
						)
						.await;
						match access.finish(prepared).await? {
							Invocation::Complete(output) => return Ok(json!(output)),
							Invocation::Outside(next) => work = next,
							Invocation::Pod(_) => {
								return Err(Error::Conflict(
									"Scratch Space file boundary required".into(),
								));
							}
						}
					}
					Err(Error::Conflict("FILE_CHANGED".into()))
				}
				.await;
				call.end(result)
					.await
					.or_else(|error| blocked_in_work(name, key, error))
			}
			Ok(Invocation::Complete(result)) => Ok(json!(result)),
			Ok(Invocation::Pod(_)) => Err(Error::Conflict(
				"Scratch Space file boundary required".into(),
			)),
			Err(error) => blocked(key, error),
		}
	}

	fn release_skill_tool<'a>(
		store: &'a Store,
		access: &'a mut Access,
		run: &'a Run,
		name: &'a str,
		input: Value,
	) -> futures_util::future::BoxFuture<'a, Result<Option<Value>>> {
		Box::pin(async move {
			if name == "skill_load" {
				// The Run comes before its Subnode (ADR 0256).
				crate::apps::execution::models::RunInput::hold_run(access.tx.native_mut(), run.id)
					.await?;
			}
			crate::apps::execution::repositories::subnodes::require_writable(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await?;
			crate::capabilities::skills::release_tool(store, access, run, name, input).await
		})
	}

	async fn admit_web_request(
		store: &Store,
		access: &mut Access,
		run: &Run,
		input: Value,
	) -> Result<aidash_domain::capabilities::sessions::Area> {
		use aidash_application::ports::capabilities::files::FileScopePort as _;
		use aidash_domain::tool::preinstalled::WEB_REQUEST_OPERATION;

		let metadata = run.metadata();
		let mut scope = crate::bootstrap::file_scope(Some(store), access, Some(run));
		aidash_application::capabilities::files::admit_tool(
			&mut scope,
			&metadata,
			WEB_REQUEST_OPERATION,
			input,
		)
		.await?;
		Ok(scope.for_run(&metadata).await?)
	}

	pub(crate) async fn web_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		input: Value,
	) -> Result<Value> {
		outside
			.require_disposed("WorkerAuthority::web_request")
			.map_err(crate::database::limits::refused_after_unconfirmed)?;
		outside.assert_current_task("WorkerAuthority::web_request");
		use crate::apps::execution::repositories::scope_egress::post_web_traffic;
		use crate::apps::identity::repositories::{budgets, catalog_approvals};
		use aidash_application::egress::Direction;
		use aidash_domain::tool::preinstalled::{WEB_REQUEST_OPERATION, web_request_effect};
		use futures_util::TryFutureExt as _;
		use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
		if !run.is_local(store.deployment.as_str()) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		let arguments: aidash_application::web_request::Input =
			serde_json::from_value(input.clone()).map_err(|error| {
				Error::from(
					OutsideRefusal::Arguments {
						words: error.to_string(),
					}
					.error(),
				)
			})?;
		let tenant = self.meta().await.identity.tenant;
		let held = self.release().await?;
		let budget_scope = aidash_domain::egress::ScopeId {
			tenant: tenant.clone(),
			node: run.node.as_str().into(),
			scratch_space: run.id,
		};
		let memory = store
			.capabilities
			.0
			.egress
			.as_ref()
			.and_then(|settings| settings.memory_limit_bytes);
		let slot = aidash_integrations::egress::web_request_slot(&budget_scope, memory).await?;
		let (area, free_bytes, auth_hold) = loop {
			let mut call = self.call(outside).await?;
			let admitted = async {
				let access = call.access_mut()?;
				Self::remember_file_catalog(access, run, Some(WEB_REQUEST_OPERATION)).await?;
				let area = Self::admit_web_request(store, access, run, input.clone()).await?;
				let snapshot =
					run.context
						.binding_snapshot
						.as_ref()
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?;
				if web_request_effect(&arguments.method)
					!= aidash_domain::tool::ToolEffect::ReadOnly
				{
					let binding = snapshot.operation(WEB_REQUEST_OPERATION)?;
					let node = access.catalog_node().await?;
					catalog_approvals::require_current(
						&mut access.tx,
						&access.identity.tenant,
						&node,
						&binding.identity.local(),
					)
					.await?;
				}
				let (gate, _) =
					budgets::gate(access.tx.as_mut(), run.id, chrono::Utc::now()).await?;
				budgets::admit(gate)?;
				let free_bytes = store.capabilities.free_bytes(access).await?;
				let hold = store
					.pool
					.in_flight()
					.try_acquire_authority(&tenant)
					.await?;
				Ok((area, free_bytes, hold))
			}
			.await;
			let (area, free_bytes, hold) = call.end(admitted).await?;
			match hold {
				Some(hold) => break (area, free_bytes, hold),
				None => {
					crate::database::authority_change::enter(&store.pool, &tenant).await;
				}
			}
		};
		let tenant_name = tenant.as_str();
		let run_id = run.id;
		let sent = Ended::sent(
			web_request_effect(&arguments.method) == aidash_domain::tool::ToolEffect::ReadOnly,
		);
		enum WebStage {
			Receipt(Result<Value>),
			Stored {
				status: u16,
				final_origin: String,
				media_type: Option<String>,
				bytes: u64,
				preview_bytes: usize,
				text: Option<String>,
				stored: crate::apps::execution::repositories::capability_objects::SealedObject,
			},
		}
		let staged: Result<WebStage> = async {
			let response = aidash_integrations::web_request::send(
				outside,
				&arguments.method,
				&arguments.url,
				arguments.body,
				|previous, total| {
					post_web_traffic(store, tenant_name, run_id, Direction::Sent, previous, total)
						.err_into()
				},
			)
			.await;
			let mut response = match response {
				Ok(response) => response,
				Err(aidash_application::Error::ToolRefused(refusal))
					if matches!(
						OutsideRefusal::named(&refusal),
						Some(
							OutsideRefusal::WebRedirectLoop
								| OutsideRefusal::WebTooManyRedirects
								| OutsideRefusal::WebRedirectInvalid
						)
					) =>
				{
					return Ok(WebStage::Receipt(web_request_receipt(
						Error::ToolRefused(refusal),
						sent,
					)));
				}
				Err(error) => return Err(error.into()),
			};
			let status = response.status().as_u16();
			let final_origin = response.url().origin().ascii_serialization();
			let media_type = response
				.headers()
				.get(reqwest::header::CONTENT_TYPE)
				.and_then(|value| value.to_str().ok())
				.map(str::to_owned);
			tokio::fs::create_dir_all(&store.capabilities.0.storage).await?;
			let path = store.capabilities.0.storage.clone();
			let temp = tokio::task::spawn_blocking(move || tempfile::tempfile_in(path))
				.await
				.map_err(|error| Error::Internal(error.to_string()))??;
			let mut body = tokio::fs::File::from_std(temp);
			let mut bytes = 0u64;
			let mut charged = 0u64;
			let download: Result<()> = async {
				while let Some(chunk) = response
					.chunk()
					.await
					.map_err(aidash_integrations::http_error)?
				{
					bytes = bytes.checked_add(chunk.len() as u64).ok_or_else(|| {
						Error::Internal("the received byte count overflowed".into())
					})?;
					if bytes - charged >= aidash_integrations::egress::BATCH_BYTES {
						let previous = std::mem::replace(&mut charged, bytes);
						post_web_traffic(
							store,
							&tenant,
							run.id,
							Direction::Received,
							previous,
							bytes,
						)
						.await?;
					}
					if let Some(free) = free_bytes
						&& bytes > free
					{
						return Err(OutsideRefusal::WebStorageExceeded.error().into());
					}
					body.write_all(&chunk).await?;
				}
				Ok(())
			}
			.await;
			drop(response);
			if bytes > charged {
				post_web_traffic(store, &tenant, run.id, Direction::Received, charged, bytes)
					.await?;
			}
			if let Err(error) = download {
				return Ok(WebStage::Receipt(web_request_receipt(error, sent)));
			}
			drop(slot);
			body.rewind().await?;
			let preview_bytes =
				crate::apps::execution::repositories::files::run_read_bytes(Some(run));
			let mut preview = Vec::new();
			(&mut body)
				.take(preview_bytes as u64)
				.read_to_end(&mut preview)
				.await?;
			let text = preview_utf8_prefix(preview, bytes > preview_bytes as u64);
			body.rewind().await?;
			let mut pending = store
				.capabilities
				.stage_object(
					outside,
					&store.pool,
					&tenant,
					NewObject {
						area: Some(area.id),
						kind: "network_output",
						size: bytes,
						grandfather_existing: false,
					},
				)
				.await?;
			let mut buffer = vec![0; 64 * 1024];
			loop {
				let read = body.read(&mut buffer).await?;
				if read == 0 {
					break;
				}
				pending.write_block(&buffer[..read]).await?;
			}
			let stored = pending.seal(outside, None).await?;
			Ok(WebStage::Stored {
				status,
				final_origin,
				media_type,
				bytes,
				preview_bytes,
				text,
				stored,
			})
		}
		.await;
		let (status, final_origin, media_type, bytes, preview_bytes, text, stored) = match staged {
			Ok(WebStage::Stored {
				status,
				final_origin,
				media_type,
				bytes,
				preview_bytes,
				text,
				stored,
			}) => (
				status,
				final_origin,
				media_type,
				bytes,
				preview_bytes,
				text,
				stored,
			),
			Ok(WebStage::Receipt(receipt)) => {
				auth_hold.release().await;
				return receipt;
			}
			Err(error) => {
				auth_hold.release().await;
				return Err(error);
			}
		};
		let mut call = match self.call_in_flight(outside).await {
			Ok(call) => call,
			Err(error) => {
				auth_hold.release().await;
				return Err(error);
			}
		};
		let remembered =
			Self::remember_file_catalog(call.access_mut()?, run, Some(WEB_REQUEST_OPERATION)).await;
		if let Err(error) = remembered {
			auth_hold.release().await;
			return call.end(Err(error)).await;
		}
		if held {
			// The step held its lease before the request and goes on with this one.
			call.keep();
		}
		let mut access = match Access::under_lease(call.access()?).await {
			Ok(access) => access,
			Err(error) => {
				auth_hold.release().await;
				return call.end(Err(error)).await;
			}
		};
		let published = async {
			let current = Self::admit_web_request(store, &mut access, run, input).await?;
			if current.id != area.id {
				return Err(Error::from(OutsideRefusal::WebOutputAreaChanged.error()));
			}
			let (file_id, digest) = stored.publish(&mut access).await?;
			Ok(
				json!({"http_status":status,"origin":final_origin,"content_type":media_type,
				"text":text,"body_in_file":bytes > preview_bytes as u64 || text.is_none(),
				"body":{"area_id":area.id,"file_id":file_id,"digest":digest,"bytes":bytes}}),
			)
		}
		.await;
		let published = match access.finish(published).await {
			Err(error) => web_request_receipt(error, sent),
			published => published,
		};
		if published.is_ok() && held && call.is_held() {
			call.park_in_flight(auth_hold).await;
		} else {
			auth_hold.release().await;
		}
		call.end(published).await
	}

	pub(crate) async fn external_agent_findings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		target: aidash_domain::deliverable::ExternalAgentFindingsRequest,
		findings: Option<aidash_application::external_agent::findings::Findings>,
	) -> Result<aidash_application::ports::execution::ExternalAgentFindingsInput> {
		use crate::apps::{
			execution::{
				models::HumanRequest, repositories::external_agent_history,
				services::external_agent_history::findings_source,
			},
			workspaces::repositories::goals,
		};
		use aidash_domain::deliverable::ExternalAgentFindingsRequest;

		let mut access = self.under_lease(outside).await?;
		let result = async {
			let access: &mut Access = &mut access;
			let task = goals::task(access.tx.as_mut(), run.task_id, false).await?;
			if task.thread_id != run.thread_id
				|| ExternalAgentFindingsRequest::from_requirements(&task.requirements)?
					!= Some(target)
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let mut report = findings_source(access, run.thread_id, target).await?;
			if let Some(findings) = findings {
				HumanRequest::require_active_run(access.tx.as_mut(), run.id).await?;
				report.findings = Some(
					external_agent_history::save_findings(
						&mut access.tx,
						&access.identity.tenant,
						target.run_id,
						target.exchange_id,
						findings,
					)
					.await?,
				);
			} else {
				crate::apps::identity::services::run_inputs::record_run_read(
					access.tx.as_mut(),
					run.id,
					run.thread_id,
					target.run_id,
				)
				.await?;
			}
			Ok(external_agent_history::findings_input(report))
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn deliverable_correction(
		&self,
		outside: &mut aidash_application::OutsideTx,
		federation: &crate::federation::Federation,
		run: &Run,
		request: &aidash_domain::deliverable::Correction,
	) -> Result<Value> {
		use crate::apps::{
			drives::repository::correction_files_for_versions,
			execution::repositories::external_agent_history,
			identity::repositories::execution::details,
			workspaces::repositories::corrections::corrected,
		};
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let corrected = corrected(&mut access, run.thread_id, request).await?;
			let files =
				correction_files_for_versions(&mut access, request.drive_versions(), Some(run))
					.await?;
			let tenant = access.identity.tenant.clone();
			let mut producers = std::collections::BTreeMap::<Uuid, Vec<&str>>::new();
			for file in &files {
				if let Some(producer) = file.producer_run.filter(|id| *id != run.id) {
					producers.entry(producer).or_default().push(&file.digest);
				}
			}
			let mut findings = Vec::new();
			for (producer, digests) in producers {
				if findings.len() >= 8 {
					break;
				}
				let original =
					match details::visible_within(federation, &mut access, producer).await {
						Ok(original) => original,
						Err(
							aidash_application::Error::ForbiddenBecause(_)
							| aidash_application::Error::NotFound(_),
						) => continue,
						Err(error) => return Err(error.into()),
					};
				if original.thread_id != corrected.thread || original.task_id != corrected.task {
					continue;
				}
				let matching = external_agent_history::correction_findings(
					&mut access.tx,
					&tenant,
					producer,
					&digests,
				)
				.await?;
				if !matching.is_empty() {
					crate::apps::identity::services::run_inputs::record_run_read(
						access.tx.as_mut(),
						run.id,
						run.thread_id,
						producer,
					)
					.await?;
					findings.extend(matching.into_iter().take(8 - findings.len()));
				}
			}
			Ok(
				json!({"corrects_task_id":corrected.task,"completion_message_id":corrected.message,
				"files":files,"findings":findings}),
			)
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn recheck_deliverable_correction(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		request: &aidash_domain::deliverable::Correction,
		observed: &Value,
	) -> Result<()> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			crate::apps::workspaces::repositories::corrections::corrected(
				&mut access,
				run.thread_id,
				request,
			)
			.await?;
			let files = crate::apps::drives::repository::correction_files_for_versions(
				&mut access,
				request.drive_versions(),
				None,
			)
			.await?;
			if serde_json::to_value(files)? != observed["files"]
				|| !access.run_reads_visible(run.id).await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
			Ok(())
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn external_agent(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		outside
			.require_disposed("WorkerAuthority::external_agent")
			.map_err(crate::database::limits::refused_after_unconfirmed)?;
		outside.assert_current_task("WorkerAuthority::external_agent");
		use aidash_domain::external_agent::{POLL, TOOL};
		if !run.is_local(store.deployment.as_str()) || !matches!(name, TOOL | POLL) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		// A Scratch material is snapshotted from the Task Pod, placed with this
		// lease released (ADR 0255 §4).
		let mut rounds = OutsideRounds::default();
		loop {
			let placed = rounds.take();
			let attempt = async {
				let (prepared_plans, early) = {
					let mut access = self.under_lease(outside).await?;
					let result = async {
						crate::apps::execution::repositories::subnodes::require_writable(
							access.tx.native_mut(),
							run.thread_id,
						)
						.await?;
						let mut area =
							crate::capabilities::sessions::for_run(&mut access, run).await?;
						use crate::apps::execution::repositories::operations;
						if name == POLL {
							let id = serde_json::from_value(input["operation_id"].clone())?;
							let operation = operations::get(&mut access, id).await?;
							if operation.run_id != run.id
								|| operation.area_id != area.id
								|| operation.kind != TOOL
								|| operation.principal != access.identity.subject
							{
								return Err(Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::WrongScope,
								));
							}
							return Ok((
								Vec::new(),
								Some(aidash_application::external_agent::view(
									id,
									&operation.state,
									&operation.result,
								)),
							));
						}
						if !store
							.capabilities
							.0
							.runner
							.as_ref()
							.is_some_and(|runner| runner.external_agent_jobs)
						{
							return Err(Error::from(
								OutsideRefusal::ExternalAgent(Admission::RunnerUnavailable).error(),
							));
						}
						let mut plans = Vec::new();
						if let Ok(delegation) = serde_json::from_value::<
							aidash_domain::external_agent::Delegation,
						>(input.clone())
						{
							let profile = aidash_domain::registry::rules::digest(&json!([
								"external-agent-profile",
								store.deployment.as_str(),
								access.identity.tenant,
								access.identity.subject,
							]));
							let profile = profile.strip_prefix("sha256:").expect("sha256 digest");
							let mut admission = crate::bootstrap::operation_admission_scope(
								store,
								&mut access,
								run,
								&mut area,
								placed.clone(),
							);
							use aidash_application::ports::capabilities::OperationAdmissionScope as _;
							if admission.previous(key).await?.is_none() {
								let mut sources = delegation.materials;
								if let Some(exchange) = delegation.continue_from_exchange
									&& let Ok(prior) = admission
										.external_agent_continuation(
											exchange,
											profile,
											&delegation.harness,
										)
										.await
								{
									sources.extend(prior.materials.into_iter().map(|m| m.source));
								}
								let mut scope = crate::bootstrap::file_scope(
									Some(store),
									&mut access,
									Some(run),
								);
								scope.outside = placed.clone();
								for source in sources {
									if matches!(
										source,
										aidash_domain::external_agent::Material::Scratch { .. }
									) {
										let plan =
											aidash_application::external_agent::prepare_material(
												&mut scope,
												&run.metadata(),
												source,
											)
											.await?;
										plans.push(plan);
									}
								}
							}
						}
						Ok((plans, None))
					}
					.await;
					access.finish(result).await?
				};
				if let Some(value) = early {
					return Ok(value);
				}
				let mut external_scratch = std::collections::BTreeMap::new();
				for plan in prepared_plans {
					if let aidash_application::external_agent::MaterialPlan::Scratch {
						path,
						expected_digest,
						..
					} = &plan
					{
						let key = (path.clone(), expected_digest.clone());
						if external_scratch.contains_key(&key) {
							continue;
						}
						let resolved =
							aidash_application::external_agent::finish_material(outside, plan)
								.await?;
						external_scratch.insert(key, resolved);
					}
				}
				let mut access = self.under_lease(outside).await?;
				let result = async {
					crate::apps::execution::repositories::subnodes::require_writable(
						access.tx.native_mut(),
						run.thread_id,
					)
					.await?;
					let mut area = crate::capabilities::sessions::for_run(&mut access, run).await?;
					if !store
						.capabilities
						.0
						.runner
						.as_ref()
						.is_some_and(|runner| runner.external_agent_jobs)
					{
						return Err(Error::from(
							OutsideRefusal::ExternalAgent(Admission::RunnerUnavailable).error(),
						));
					}
					let profile = aidash_domain::registry::rules::digest(&json!([
						"external-agent-profile",
						store.deployment.as_str(),
						access.identity.tenant,
						access.identity.subject,
					]));
					let mut admission = crate::bootstrap::operation_admission_scope(
						store,
						&mut access,
						run,
						&mut area,
						placed.clone(),
					);
					admission.external_scratch = external_scratch;
					Ok(aidash_application::external_agent::admit(
						&mut admission,
						&run.metadata(),
						profile.strip_prefix("sha256:").expect("sha256 digest"),
						key,
						store.capabilities.0.operation_seconds,
						input.clone(),
					)
					.await?)
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.settle_outside(outside, &mut rounds, store, run, Some(name), attempt)
				.await
			{
				break attempted;
			}
		}
	}

	pub(crate) async fn external_agent_seat_attempt_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		task: &Task,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatAttemptContext> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			let has_correction_request =
				aidash_domain::deliverable::CorrectionRequest::from_requirements(
					&task.requirements,
				)?
				.is_some();
			let item_task: Option<Uuid> = crate::database::native::query_scalar::<Option<Uuid>>(
				&reinhardt::query::Query::select()
					.column(reinhardt::query::Alias::new("work_queue_item_task_id"))
					.from(reinhardt::query::Alias::new("tasks"))
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(task.id)),
					)
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?
			.flatten();
			let is_work_queue_item = item_task.is_some();
			let session_continuation_supported = {
				use crate::apps::execution::capabilities::models::CoreOperations;
				use reinhardt::db::orm::Model as _;
				CoreOperations::objects()
					.filter(CoreOperations::field_run_id().eq(run.id))
					.filter(CoreOperations::field_kind().eq(aidash_domain::external_agent::TOOL))
					.filter(CoreOperations::field_state().eq("completed"))
					.order_by(&["-created_at"])
					.limit(1)
					.all_with_executor(&mut **access.tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?
					.pop()
					.is_some_and(|latest| {
						let result = &latest.result.0;
						result["session"].as_str().is_some_and(|id| !id.is_empty())
							&& serde_json::from_value::<
								Option<aidash_domain::external_agent::AcpProfileMode>,
							>(result["effective_profile_mode"].clone())
							.is_ok_and(|mode| mode.is_none_or(|mode| mode.keeps_sessions()))
					})
			};
			let continuation_scope = item_task
				.map(|id| format!("item:{id}"))
				.or_else(|| Some(format!("task:{}", run.task_id)));
			// The Item Task's Thread assigns the Item Output Folder (ADR 0244).
			let item_thread = match item_task {
				Some(id) => {
					crate::database::native::query_scalar::<Uuid>(
						&reinhardt::query::Query::select()
							.column(reinhardt::query::Alias::new("thread_id"))
							.from(reinhardt::query::Alias::new("tasks"))
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(id)),
							)
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.scalar_optional(&mut **access.tx)
					.await?
				}
				None => None,
			};
			let output_prefix = item_thread.and_then(|thread| {
				let rest = task.title.split('/').collect::<Vec<_>>();
				(rest.len() >= 2
					&& aidash_domain::topology::work_queue::valid_queue_name(rest[0])
					&& aidash_domain::topology::work_queue::valid_item_id(rest[1]))
				.then(|| {
					aidash_domain::scratch::fold::FoldScope::item_output_folder(
						thread, rest[0], rest[1],
					)
				})
			});
			Ok(
				aidash_application::ports::execution::ExternalAgentSeatAttemptContext {
					has_correction_request,
					is_work_queue_item,
					output_prefix,
					continuation_scope,
					session_continuation_supported,
				},
			)
		}
		.await;
		phase.finish(result).await
	}

	pub(crate) async fn external_agent_seat_work(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatWork> {
		let mut access = self.under_lease(outside).await?;
		let result = conductor::teams::seat_work(&mut access, run).await;
		access.finish(result).await
	}

	/// Deliver a seat's answer through the same path as a Participant's `work_return`.
	pub(crate) async fn external_agent_seat_return(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		answer: aidash_application::ports::execution::ExternalAgentSeatReturn,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatReturned> {
		use aidash_application::ports::execution::ExternalAgentSeatReturned as Returned;
		if !run.context.is_external_agent_seat() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		let mut access = self.under_lease(outside).await?;
		let in_team = conductor::teams::in_team(&mut access, run).await;
		if !access.finish(in_team).await? {
			return Ok(Returned::Refused);
		}
		let mut input = json!({"content": answer.text});
		if let Some(request) = &answer.request_id {
			input["request_id"] = json!(request);
		}
		let mut delivered = None;
		if !answer.files.is_empty() {
			let mut with_files = input.clone();
			with_files["files"] = json!(answer.files);
			match self
				.conduct(
					outside,
					f,
					run,
					"work_return",
					with_files,
					&answer.idempotency_key,
				)
				.await
			{
				// This receiver takes no files. The answer still has to arrive.
				Err(Error::Refused(_) | Error::ToolRefused(_) | Error::Invalid(_)) => {}
				other => delivered = Some(other?),
			}
		}
		let output = match delivered {
			Some(output) => output,
			None => {
				let key = format!("{}:text", answer.idempotency_key);
				match self
					.conduct(outside, f, run, "work_return", input, &key)
					.await
				{
					Err(Error::Refused(_) | Error::ToolRefused(_)) => return Ok(Returned::Refused),
					other => other?,
				}
			}
		};
		Ok(match (output["status"].as_str(), output["code"].as_str()) {
			(Some("refused"), Some("send_held")) => Returned::Held,
			(Some("refused"), _) => Returned::Refused,
			_ if output["team_wait"] == true => Returned::Waiting,
			_ => Returned::Delivered,
		})
	}

	pub(crate) async fn submit_external_agent_seat_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		request: aidash_application::ports::execution::ExternalAgentSeatJobRequest,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatJobStatus> {
		// A worker that stopped after the admission finds the same job. Its files are
		// not read again: they may have changed since, and the job has its own copy.
		let mut access = self.under_lease(outside).await?;
		let admitted: Result<_> = async {
			use crate::apps::execution::capabilities::models::CoreOperations;
			use reinhardt::db::orm::Model as _;
			Ok(CoreOperations::objects()
				.filter(CoreOperations::field_run_id().eq(run.id))
				.filter(CoreOperations::field_kind().eq(aidash_domain::external_agent::TOOL))
				.filter(CoreOperations::field_request_key().eq(request.idempotency_key.clone()))
				.limit(1)
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.map(|operation| operation.id))
		}
		.await;
		if let Some(operation) = access.finish(admitted).await? {
			return self
				.poll_external_agent_seat_job(outside, run, operation)
				.await;
		}
		let mut access = self.under_lease(outside).await?;
		let planned: Result<_> = async {
			conductor::teams::require_current_seat(&mut access, run).await?;
			let plan =
				external_agent_materials::plan(store, &mut access, run, &request.input_messages)
					.await?;
			Ok(plan.roots)
		}
		.await;
		let roots = access.finish(planned).await?;
		let listed = if roots.is_empty() {
			Vec::new()
		} else {
			// Placing the Task Pod and asking its Runner may be slow. No transaction is
			// open meanwhile (ADR 0255 §4), and the admission below checks the authority
			// and the database's part again.
			let mut call = self.call(outside).await?;
			let listed = async {
				let pod = self
					.task_pod(outside, store, &mut call, run)
					.await?
					.ok_or_else(|| Error::Conflict("Scratch Space is unavailable".into()))?;
				let (listed, _visibility) = self
					.without_pod_file_authority(
						outside,
						&mut call,
						store,
						|| {
							Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::AuthorityChanged,
							)
						},
						async |outside| {
							external_agent_materials::scratch_files(outside, &pod, &roots).await
						},
					)
					.await?;
				crate::apps::execution::repositories::operations::pods::recheck_attachment_space(
					store,
					call.access_mut()?,
					&run.metadata(),
					&pod,
				)
				.await?;
				Self::remember_file_catalog(call.access_mut()?, run, None).await?;
				Ok(listed)
			}
			.await;
			call.end(listed).await?
		};
		let mut access = self.under_lease(outside).await?;
		let result: Result<_> = async {
			conductor::teams::require_current_seat(&mut access, run).await?;
			let metadata = run.metadata();
			let tenant = access.identity.tenant.clone();
			let subject = access.identity.subject.clone();
			let profile_key = aidash_domain::external_agent::AcpProfileKey::new(
				tenant.clone(),
				subject.clone(),
				request.seat.harness,
			)?;
			let credential_generation =
				crate::apps::execution::repositories::external_agent_profiles::current_credential_generation(
					&mut **access.tx,
					&tenant,
					&profile_key,
				)
				.await?;
			if !store
				.capabilities
				.0
				.runner
				.as_ref()
				.is_some_and(|runner| runner.external_agent_jobs)
			{
				return Err(Error::Conflict(
					"External Agent Runner jobs are unavailable".into(),
				));
			}
			let mut area = crate::capabilities::sessions::for_run(&mut access, run).await?;
			let plan =
				external_agent_materials::plan(store, &mut access, run, &request.input_messages)
					.await?;
			if plan.roots != roots {
				return Err(Error::Conflict(
					"The inputs of this item changed while its files were listed".into(),
				));
			}
			let mut materials = plan.materials;
			materials.extend(listed);
			let profile_digest = aidash_domain::registry::rules::digest(&json!([
				"external-agent-profile",
				store.deployment.as_str(),
				tenant,
				subject,
			]));
			let profile_id = profile_digest
				.strip_prefix("sha256:")
				.expect("sha256 digest");
			let output = aidash_application::external_agent::admit_direct_seat(
				&mut crate::bootstrap::operation_admission_scope(
					store,
					&mut access,
					run,
					&mut area,
					// The prior exchange's Scratch files are not resolved again, and the
					// listed ones already are: this admission reads no Task Pod.
					None,
				),
				&metadata,
				aidash_application::external_agent::DirectSeatAdmission {
					profile_id: profile_id.to_owned(),
					profile_key: profile_key.clone(),
					credential_generation,
					seat: request.seat,
					key: request.idempotency_key,
					seconds: store.capabilities.0.operation_seconds,
					prompt: request.prompt,
					continue_from_exchange: request.continue_from_exchange,
					materials,
					output_prefix: request.output_prefix,
				},
			)
			.await?;
			let operation_id: Uuid = serde_json::from_value(output["operation_id"].clone())?;
			let state = output["status"].as_str().unwrap_or("prepared").to_owned();
			Ok(
				aidash_application::ports::execution::ExternalAgentSeatJobStatus {
					operation_id,
					state,
					result: output,
					profile: profile_key,
					credential_generation,
					// The key is chosen when the job is sent.
					secret_scope: None,
				},
			)
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn poll_external_agent_seat_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		operation_id: Uuid,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatJobStatus> {
		let mut access = self.under_lease(outside).await?;
		let result: Result<_> = async {
			use crate::apps::execution::repositories::operations;
			let area = crate::capabilities::sessions::for_run(&mut access, run).await?;
			let operation = operations::get(&mut access, operation_id).await?;
			if operation.run_id != run.id
				|| operation.area_id != area.id
				|| operation.kind != aidash_domain::external_agent::TOOL
				|| operation.principal != access.identity.subject
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let seat = run
				.context
				.external_agent_seat()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			let profile = match operation.input.get("profile_key") {
				Some(value) if !value.is_null() => serde_json::from_value(value.clone())?,
				_ => aidash_domain::external_agent::AcpProfileKey::new(
					access.identity.tenant.clone(),
					access.identity.subject.clone(),
					seat.harness,
				)?,
			};
			// Compare what the job started with against what the profile has now. A
			// Runner without the capability reports no generation of its own.
			let credential_generation =
				crate::apps::execution::repositories::external_agent_profiles::credential_generation_for(
					&mut access,
					seat.harness,
				)
				.await?;
			let secret_scope =
				aidash_application::external_agent::gateway_key_owner(&operation.result);
			let mut view = aidash_application::external_agent::view(
				operation.id,
				&operation.state,
				&operation.result,
			);
			if view["credential_generation"].is_null() {
				view["credential_generation"] = operation.input["credential_generation"].clone();
			}
			Ok(
				aidash_application::ports::execution::ExternalAgentSeatJobStatus {
					operation_id: operation.id,
					state: operation.state,
					result: view,
					profile,
					credential_generation,
					secret_scope,
				},
			)
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn handle_external_agent_seat_signal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		operation_id: Uuid,
		signal: &aidash_domain::external_agent::ExternalAgentSignal,
		needs_reconciliation: bool,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldOutcome> {
		use crate::apps::execution::repositories::external_agent_profiles as profiles;
		use aidash_application::ports::execution::ExternalAgentSeatHoldOutcome;
		use aidash_domain::external_agent::ExternalAgentSignal;

		let mut access = self.under_lease(outside).await?;
		let result: Result<_> = async {
			let item_task: Option<Uuid> = crate::database::native::query_scalar::<Option<Uuid>>(
				&reinhardt::query::Query::select()
					.column(reinhardt::query::Alias::new("work_queue_item_task_id"))
					.from(reinhardt::query::Alias::new("tasks"))
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(run.task_id)),
					)
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?
			.flatten();
			if needs_reconciliation {
				let exchange_id = match signal {
					ExternalAgentSignal::UnknownDisconnect { exchange_id, .. } => *exchange_id,
					_ => operation_id,
				};
				let detail = match signal {
					ExternalAgentSignal::UnknownDisconnect { detail, .. } => detail.as_str(),
					ExternalAgentSignal::AllowanceExhausted { reason, .. } => reason.as_str(),
					ExternalAgentSignal::RateLimited { reason, .. } => reason.as_str(),
					ExternalAgentSignal::SignInRequired { .. } => {
						"Sign in required after prompt queued"
					}
					ExternalAgentSignal::ApiKeyRequired { reason, .. }
					| ExternalAgentSignal::ApiKeyRejected { reason, .. }
					| ExternalAgentSignal::SignInDeclined { reason, .. } => reason.as_str(),
				};
				// The Card comes before the Run and its request in the lock order.
				let item = if item_task.is_some() {
					conductor::work_queues::SeatItem::lock(&mut access, run).await?
				} else {
					None
				};
				let req = profiles::open_reconciliation_request(
					store,
					&mut **access.tx,
					run,
					operation_id,
					exchange_id,
					signal.profile(),
					detail,
				)
				.await?;
				if let Some(item) = item {
					item.wait_for_reconciliation(store, &mut access, req.id, detail)
						.await?;
				}
				return Ok(ExternalAgentSeatHoldOutcome::NeedsReconciliation {
					request_id: req.id,
				});
			}
			if item_task.is_some() {
				// The Card Writer subscribes a Work Queue item, so its healthy
				// siblings go on. Its prompt never left this host.
				return Ok(ExternalAgentSeatHoldOutcome::CompleteWithSignal);
			}
			// A worker that stopped before it saved the Run's wait finds the same
			// subscription, with any answer a person gave meanwhile.
			let tenant = access.identity.tenant.clone();
			if let Some((hold_id, hold_generation, hold)) =
				profiles::seat_operation_hold(&mut **access.tx, &tenant, run.id, operation_id)
					.await?
			{
				return Ok(ExternalAgentSeatHoldOutcome::ProfileHold {
					hold_id,
					hold_generation,
					hold,
				});
			}
			let target = profiles::WaitSubscriptionTarget::seat(run.id, operation_id);
			let held = |joined: profiles::HoldJoin| ExternalAgentSeatHoldOutcome::ProfileHold {
				hold_id: joined.hold.hold_id,
				hold_generation: joined.hold.hold_generation,
				hold: joined.hold.kind,
			};
			match signal {
				ExternalAgentSignal::SignInRequired {
					profile,
					credential_generation,
					..
				} => match profiles::open_or_join_sign_in(
					&mut **access.tx,
					profile,
					*credential_generation,
					target,
				)
				.await?
				{
					profiles::SignInHoldJoin::StaleGeneration { .. } => {
						Ok(ExternalAgentSeatHoldOutcome::StaleGeneration)
					}
					profiles::SignInHoldJoin::Opened(joined) => Ok(held(joined)),
				},
				ExternalAgentSignal::ApiKeyRequired {
					profile, reason, ..
				} => Ok(held(
					profiles::open_or_join_api_key_hold(&mut **access.tx, profile, reason, target)
						.await?,
				)),
				ExternalAgentSignal::AllowanceExhausted {
					profile,
					resets_at,
					reason,
					..
				} => Ok(held(
					profiles::open_or_join_allowance_outage(
						&mut **access.tx,
						profile,
						*resets_at,
						reason,
						Some(run.id),
						target,
					)
					.await?,
				)),
				ExternalAgentSignal::ApiKeyRejected { .. }
				| ExternalAgentSignal::SignInDeclined { .. }
				| ExternalAgentSignal::RateLimited { .. }
				| ExternalAgentSignal::UnknownDisconnect { .. } => {
					Ok(ExternalAgentSeatHoldOutcome::CompleteWithSignal)
				}
			}
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn external_agent_seat_reconciled(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		request_id: Uuid,
	) -> Result<bool> {
		let mut access = self.under_lease(outside).await?;
		let result: Result<_> = async {
			match conductor::work_queues::SeatItem::lock(&mut access, run).await? {
				Some(item) => item.reconciled(store, &mut access, request_id).await,
				None => Ok(true),
			}
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn external_agent_seat_hold(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldState> {
		let mut access = self.under_lease(outside).await?;
		let tenant = access.identity.tenant.clone();
		let result = crate::apps::execution::repositories::external_agent_profiles::run_hold(
			&mut **access.tx,
			&tenant,
			run.id,
			hold_id,
			hold_generation,
			chrono::Utc::now(),
		)
		.await;
		access.finish(result).await
	}

	pub(crate) fn drive_tool<'a>(
		&'a self,
		outside: &'a mut aidash_application::OutsideTx,
		store: &'a Store,
		run: &'a Run,
		name: &'a str,
		input: Value,
		key: &'a str,
	) -> futures_util::future::BoxFuture<'a, Result<Value>> {
		self.drive_tool_before_restore(
			outside,
			store,
			run,
			(name, key),
			input,
			std::future::ready(()),
		)
	}

	fn drive_tool_before_restore<'a>(
		&'a self,
		outside: &'a mut aidash_application::OutsideTx,
		store: &'a Store,
		run: &'a Run,
		(name, key): (&'a str, &'a str),
		input: Value,
		before_restore: impl std::future::Future<Output = ()> + Send + 'a,
	) -> futures_util::future::BoxFuture<'a, Result<Value>> {
		Box::pin(async move {
			if !run.is_local(store.deployment.as_str()) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				));
			}
			let mut call = self.call(outside).await?;
			let result = if name == "drive_search" {
				use crate::apps::drives::index::{SearchPlan, finish_search, prepare_search};
				async {
					let input = serde_json::from_value(input)?;
					let mut access = Access::under_lease(call.access()?).await?;
					let prepared = prepare_search(store, &mut access, run, input).await;
					let (query, node, limit, key_name, embedding, embed) =
						match access.finish(prepared).await? {
							SearchPlan::Ready(value) => return Ok(value),
							SearchPlan::Embed {
								query,
								node,
								limit,
								key,
								embedding,
								call,
							} => (query, node, limit, key, embedding, call),
						};
					let (vector, _visibility) = self
						.without_pod_file_authority(
							outside,
							&mut call,
							store,
							|| {
								Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::AuthorityChanged,
								)
							},
							async |outside| Ok(embed.embed(outside).await.map_err(Error::from)),
						)
						.await?;
					let mut access = Access::under_lease(call.access()?).await?;
					let finished = finish_search(
						store,
						&mut access,
						run,
						node.as_deref(),
						&query,
						limit,
						&key_name,
						&embedding,
						vector,
					)
					.await;
					access.finish(finished).await
				}
				.await
			} else if name == "file_read" || name == "file_search" {
				use crate::apps::drives::tools::{Step, step};
				// An absent file, a rejected request or metadata uses the
				// uninterrupted step lease. Only reading bytes needs a gap.
				async {
					if call.opened() {
						Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
					}
					let mut fetched = None;
					let mut rounds = 0;
					loop {
						let access = Access::under_lease(call.access()?).await?;
						let fetch =
							match step(store, access, run, name, input.clone(), fetched.take())
								.await?
							{
								Step::Ready(value) => return Ok(value),
								Step::Outside(fetch) if rounds < OUTSIDE_ROUNDS => fetch,
								Step::Outside(_) => {
									return Err(Error::Conflict("FILE_CHANGED".into()));
								}
							};
						rounds += 1;
						let (bytes, _visibility) = self
							.without_pod_file_authority(
								outside,
								&mut call,
								store,
								|| {
									Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::PolicyDenied,
									)
								},
								async |outside| {
									fetch.execute(store, outside).await.map_err(Into::into)
								},
							)
							.await?;
						fetched = Some(bytes);
						Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
					}
				}
				.await
			} else if name == "drive_publish" {
				let identity = call.identity().clone();
				call.release().await?;
				async {
					let fresh = same_run_access(outside, store, run, &identity).await?;
					crate::apps::drives::tools::publish(store, fresh, run, input, key).await
				}
				.await
			} else if name == "drive_copy" {
				// The copy admits itself in short transactions of its own and streams
				// between them, so the lease is released first. It places the Task
				// Pod with none open and copies into what that placed (ADR 0255 §4).
				let identity = call.identity().clone();
				let auth_hold = loop {
					match store
						.pool
						.in_flight()
						.try_acquire_authority(&identity.tenant)
						.await?
					{
						Some(hold) => break hold,
						None => {
							call.release().await?;
							crate::database::authority_change::enter(&store.pool, &identity.tenant)
								.await;
							self.retake(outside, &mut call).await?;
						}
					}
				};
				if let Err(error) = call.release().await {
					auth_hold.release().await;
					return call.end(Err(error)).await;
				}
				let mut placed = None;
				let mut rounds = 0;
				let copied = async {
					loop {
						let access = same_run_access(outside, store, run, &identity).await?;
						match crate::apps::drives::tools::copy(
							store,
							access,
							run,
							input.clone(),
							placed.take(),
						)
						.await
						{
							Err(Error::OutsideTransaction(work)) if rounds < OUTSIDE_ROUNDS => {
								rounds += 1;
								placed = Some(work.into_work().run(outside, store).await?);
							}
							result => break result,
						}
					}
				}
				.await;
				let retaken = if !call.opened() && !call.is_held() {
					self.retake(outside, &mut call).await
				} else {
					Ok(())
				};
				match retaken {
					Ok(()) => {
						if copied.is_ok() && !call.opened() && call.is_held() {
							call.park_in_flight(auth_hold).await;
						} else {
							auth_hold.release().await;
						}
						copied
					}
					Err(error) => {
						auth_hold.release().await;
						Err(error)
					}
				}
			} else {
				match Access::under_lease(call.access()?).await {
					Ok(access) => {
						crate::apps::drives::tools::invoke(store, access, run, name, input).await
					}
					Err(error) => Err(error),
				}
			};
			if !call.opened() && !call.is_held() {
				// A Drive copy or publication may already have committed. Loss
				// of the step's authority must leave the invocation STARTED
				// and withhold its receipt, never report a rejected call.
				self.retake(outside, &mut call)
					.await
					.map_err(authority_gone_after_effect)?;
			}
			call.end(result)
				.await
				.or_else(|error| crate::apps::drives::tools::refused(key, &error).ok_or(error))
		})
	}

	fn core_tool_wire(result: aidash_domain::capabilities::files::Envelope) -> Result<Value> {
		Ok(serde_json::to_value(
			crate::capabilities::service::envelope(result)?,
		)?)
	}

	#[allow(clippy::too_many_arguments)]
	/// The part of a core tool's call that works in the transaction of `access`,
	/// which the caller ends with the result.
	async fn prepare_core_tool(
		access: &mut Access,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
		shared_read: bool,
		drawn: Option<crate::capabilities::service::Drawn>,
	) -> Result<crate::capabilities::service::Invocation> {
		Self::prepare_core_tool_subnode(
			access,
			store,
			run,
			name,
			input,
			key,
			shared_read,
			drawn,
			false,
		)
		.await
		.map(|(invocation, _)| invocation)
	}

	#[allow(clippy::too_many_arguments)]
	async fn prepare_core_tool_subnode(
		access: &mut Access,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
		shared_read: bool,
		drawn: Option<crate::capabilities::service::Drawn>,
		subnode_fenced: bool,
	) -> Result<(crate::capabilities::service::Invocation, Option<Uuid>)> {
		access.shared_area = shared_read;
		let subnode = if subnode_fenced {
			None
		} else {
			crate::apps::execution::repositories::subnodes::require_writable_subnode(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await?
		};
		let invocation =
			crate::capabilities::service::invoke(store, access, run, name, input, key, drawn)
				.await?;
		Ok((invocation, subnode))
	}

	/// The host's own look at an operation a call of this Run started. The Run
	/// need not hold a tool for it, so no call has read its definition under the
	/// lease, and work under a lease may use only what the lease itself read.
	pub(crate) async fn host_poll(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
	) -> Result<Value> {
		let remembered = {
			let mut call = self.call(outside).await?;
			let remembered = Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await;
			call.end(remembered).await
		};
		if let Err(error) = remembered {
			return blocked("", error);
		}
		self.core_tool(outside, store, run, name, input, "", false)
			.await
	}

	/// A refreshed outer lease must remember the current Catalog entries before
	/// its inner tool transaction may use them.
	async fn remember_file_catalog(
		outer: &mut Access,
		run: &Run,
		tool: Option<&str>,
	) -> Result<()> {
		Self::remember_agent(outer, &run.metadata()).await?;
		if let Some(tool) = tool {
			let binding = run
				.context
				.binding_snapshot
				.as_deref()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?
				.operation(tool)?;
			catalog::entry(outer, &binding.identity.local(), "registry.read").await?;
		}
		Ok(())
	}

	/// The Task Pod of `run`, reached through the lease `outer` of its call: placed with the lease released (ADR 0255 §4) and checked again
	/// under the lease refreshed as a Pod file call's return refreshes it,
	/// which must keep its identity and policy revision.
	pub(crate) async fn task_pod(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		outer: &mut ToolBatchLease,
		run: &Run,
	) -> Result<Option<aidash_application::ports::capabilities::pod_operations::PodContext>> {
		use crate::apps::execution::repositories::operations::pods;
		let metadata = run.metadata();
		let mut placed = None;
		let mut rounds = 0;
		loop {
			let attempt = pods::context_under_lease(
				store,
				outer.access_mut()?,
				&metadata,
				placed.as_ref(),
				pods::space_refused,
			)
			.await
			.map_err(Error::from);
			match attempt {
				Err(Error::OutsideTransaction(work)) if rounds < OUTSIDE_ROUNDS => {
					rounds += 1;
					let (done, _visibility) = self
						.outside_lease(outside, outer, store, run, None, work)
						.await?;
					placed = Some(done);
				}
				attempt => return attempt,
			}
		}
	}

	/// Render the WAV of an attachment with the lease released and keep it
	/// under the refreshed one.
	pub(crate) async fn render_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		outer: &mut ToolBatchLease,
		store: &Store,
		render: crate::apps::workspaces::repositories::media::stored::Render,
	) -> Result<()> {
		let tenant = outer.access()?.identity.tenant.clone();
		let (rendered, _visibility) = self
			.without_pod_file_authority(
				outside,
				outer,
				store,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async |outside| {
					render
						.run(store, outside, &tenant)
						.await
						.map_err(Into::into)
				},
			)
			.await?;
		let mut access = Access::under_lease(outer.access()?).await?;
		let published = rendered.publish(&mut access).await;
		access.finish(published).await
	}

	/// Run work a forked authority handed back (ADR 0255 §4) with this Run's
	/// lease released, as a Pod file call runs the Runner: the lease is then
	/// refreshed, must keep its identity and policy revision, and remembers
	/// the Catalog entries of `tool`'s Agent and operation again.
	async fn outside_lease(
		&self,
		outside: &mut aidash_application::OutsideTx,
		outer: &mut ToolBatchLease,
		store: &Store,
		run: &Run,
		tool: Option<&str>,
		work: crate::error::HandedBack,
	) -> Result<(OutsideDone, VisibilityEpoch)> {
		let drawn = self
			.without_pod_file_authority(
				outside,
				outer,
				store,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async |outside| {
					work.into_work()
						.run(outside, store)
						.await
						.map_err(Into::into)
				},
			)
			.await?;
		Self::remember_file_catalog(outer.access_mut()?, run, tool).await?;
		Ok(drawn)
	}

	/// Take the result of an attempt that forked this Run's lease to reach
	/// its Task Pod or saved trees. Work it handed back to run outside every
	/// transaction (ADR 0255 §4) runs with the lease released, and the caller
	/// makes the attempt again with what that drew; any other result ends
	/// the attempts.
	pub(crate) async fn settle_outside<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		rounds: &mut OutsideRounds,
		store: &Store,
		run: &Run,
		tool: Option<&str>,
		attempt: Result<T>,
	) -> std::ops::ControlFlow<Result<T>> {
		use std::ops::ControlFlow;
		match attempt {
			Err(Error::OutsideTransaction(work)) if rounds.rounds < OUTSIDE_ROUNDS => {
				rounds.rounds += 1;
				let mut call = match self.call(outside).await {
					Ok(call) => call,
					Err(error) => return ControlFlow::Break(Err(error)),
				};
				let done = self
					.outside_lease(outside, &mut call, store, run, tool, work)
					.await;
				match call.end(done).await {
					Ok((done, _visibility)) => {
						rounds.drawn = Some(done);
						ControlFlow::Continue(())
					}
					Err(error) => ControlFlow::Break(Err(error)),
				}
			}
			attempt => ControlFlow::Break(attempt),
		}
	}

	/// Release the lease while an Authority Change is raised, wait behind it,
	/// retake the lease, and begin a fresh visibility epoch beside it.
	async fn yield_for_authority_change(
		&self,
		outside: &mut aidash_application::OutsideTx,
		outer: &mut ToolBatchLease,
		store: &Store,
	) -> Result<VisibilityEpoch> {
		let tenant = outer.identity().tenant.clone();
		outer.release().await?;
		crate::database::authority_change::enter(&store.pool, &tenant).await;
		self.retake(outside, outer).await?;
		VisibilityEpoch::begin_beside(store, "tool").await
	}

	/// Restore current execution authority on both Runner outcomes.
	pub(crate) async fn without_pod_file_authority<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		outer: &mut ToolBatchLease,
		store: &Store,
		policy_changed: impl FnOnce() -> Error,
		wait: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> aidash_application::Result<T>,
	) -> Result<(T, VisibilityEpoch)> {
		let (result, visibility, policy_moved) = self
			.run_without_pod_file_authority(outside, outer, store, wait)
			.await?;
		if policy_moved {
			return Err(policy_changed());
		}
		Ok((result?, visibility))
	}

	/// [`Self::without_pod_file_authority`] for work whose settlement rechecks the Tenant
	/// policy itself. Returns the work's own result, and whether the policy changed while
	/// it ran: a call that may have changed files must not be refused for that here, which
	/// would say that nothing ran (#2199).
	async fn run_without_pod_file_authority<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		outer: &mut ToolBatchLease,
		store: &Store,
		wait: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> aidash_application::Result<T>,
	) -> Result<(aidash_application::Result<T>, VisibilityEpoch, bool)> {
		let (identity, subjects, policy_revision) = {
			let access = outer.access()?;
			(
				access.identity.clone(),
				access.subjects.clone(),
				access.snapshot.revision,
			)
		};
		outer.release().await?;
		let result = wait(&mut *outside).await;
		// Settlement rechecks already-admitted work (ADR 0121).
		let visibility = VisibilityEpoch::begin_for(outside, store, "tool")
			.await
			.map_err(after_effect)?;
		self.retake(outside, outer)
			.await
			.map_err(authority_gone_after_effect)?;
		let refreshed = outer.access().map_err(authority_gone_after_effect)?;
		if refreshed.identity.tenant != identity.tenant
			|| refreshed.identity.credential_id != identity.credential_id
			|| refreshed.identity.subject != identity.subject
			|| refreshed.subjects != subjects
		{
			return Err(authority_gone_after_effect(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			)));
		}
		let policy_moved = refreshed.snapshot.revision != policy_revision;
		Ok((result, visibility, policy_moved))
	}

	async fn pod_file_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		use crate::apps::execution::repositories::{
			files::RequestPatchClaims, operations::remote_tools, subnodes,
		};
		use crate::capabilities::service::Invocation;
		// The step usually carries its lease into preparation. Settlement
		// restores the authority after the Runner call.
		let mut call = self.call(outside).await?;
		let mut auth_hold: Option<crate::database::authority_change::InFlightHoldGuard> = None;
		let mut subnode_hold: Option<crate::database::authority_change::InFlightHoldGuard> = None;
		let result = async {
			let mut visibility = VisibilityEpoch::begin_beside(store, "tool").await?;
			if call.opened() {
				Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
			}
			// Placing the Task Pod, or reading a saved tree, runs with the
			// authority released; the call is then prepared again with it.
			let mut drawn = None;
			let mut rounds = 0;
			let request = loop {
				let mut access = Access::under_lease(call.access()?).await?;
				let prepared = Self::prepare_core_tool_subnode(
					&mut access,
					store,
					run,
					name,
					input.clone(),
					key,
					false,
					drawn.take(),
					subnode_hold.is_some(),
				)
				.await;
				let mut yielded = false;
				let prepared = match prepared {
					Ok((Invocation::Pod(request), subnode)) => {
						if auth_hold.is_none() {
							match store
								.pool
								.in_flight()
								.try_acquire_authority(&access.identity.tenant)
								.await?
							{
								Some(hold) => auth_hold = Some(hold),
								None => yielded = true,
							}
						}
						if !yielded
							&& subnode_hold.is_none()
							&& let Some(subnode) = subnode
						{
							subnode_hold =
								Some(store.pool.in_flight().acquire_subnode(subnode).await?);
						}
						Ok(Invocation::Pod(request))
					}
					Ok((other, _)) => Ok(other),
					Err(error) => Err(error),
				};
				match access.finish(prepared).await? {
					_ if yielded => {
						drop(visibility);
						visibility = self
							.yield_for_authority_change(outside, &mut call, store)
							.await?;
						Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
					}
					Invocation::Complete(result) => return Ok(json!(result)),
					Invocation::Pod(request) => break request,
					Invocation::Outside(work) if rounds < OUTSIDE_ROUNDS => {
						rounds += 1;
						drop(visibility);
						let (done, epoch) = self
							.without_pod_file_authority(
								outside,
								&mut call,
								store,
								|| scratch_policy_changed(run.id, name).into(),
								async |outside| {
									work.execute(store, outside).await.map_err(Into::into)
								},
							)
							.await?;
						visibility = epoch;
						Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
						drawn = Some(done);
					}
					Invocation::Outside(_) => return Err(Error::Conflict("FILE_CHANGED".into())),
				}
			};
			let metadata = run.metadata();
			drop(visibility);
			// The principal whose request rows hold this call's patch claim.
			let (tenant, principal) = (
				call.identity().tenant.clone(),
				call.identity().subject.clone(),
			);
			let claims = RequestPatchClaims {
				store,
				tenant: &tenant,
				principal: &principal,
			};
			// `settle` rechecks the Tenant policy, and answers `uncertain` for a call that
			// may have changed files.
			let (completed, _visibility, _) = self
				.run_without_pod_file_authority(outside, &mut call, store, async |outside| {
					request.execute(outside, &metadata, &claims).await
				})
				.await?;
			let completed = completed?;
			Self::remember_file_catalog(call.access_mut()?, run, Some(name)).await?;
			let mut access = Access::under_lease(call.access()?).await?;
			let result = async {
				if subnode_hold.is_none() {
					subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
				}
				if remote_tools::withdrawn(access.tx.as_mut(), run.id, name).await? {
					return Err(
						scratch_access_denied(run.id, "the remote tool was withdrawn").into(),
					);
				}
				let mut scope = crate::bootstrap::file_scope(Some(store), &mut access, Some(run));
				let envelope = completed
					.settle(&mut scope, &run.metadata(), name, key)
					.await?;
				Self::core_tool_wire(envelope)
			}
			.await;
			access.finish(result).await
		}
		.await;
		if let Some(hold) = subnode_hold.take() {
			hold.release().await;
		}
		if let Some(hold) = auth_hold.take() {
			if result.is_ok() && !call.opened() && call.is_held() {
				call.park_in_flight(hold).await;
			} else {
				hold.release().await;
			}
		}
		call.end(result).await
	}

	/// Start or stop the Run's Live preview. A start waits up to 120 seconds for
	/// the Pod's port, so it never holds an authority transaction across that
	/// wait: the row is committed, the Runner is dispatched, and a second
	/// transaction records the answer (ADR 0070).
	async fn live_preview_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
	) -> Result<Value> {
		use crate::apps::execution::repositories::live_previews as previews;
		use aidash_domain::preview::live::StopReason;
		let domain = store.preview_domain.clone();
		if name == "live_preview_stop" {
			let previous = {
				let mut access = self.under_lease(outside).await?;
				let result = previews::status(store, &mut access, run, domain.clone()).await;
				access.finish(result).await?
			};
			let Some(previous) = previous else {
				return Ok(json!({"stopped": true, "live_preview": null}));
			};
			if previous.state.is_stopped() {
				return Ok(json!({"stopped": true, "live_preview": previous}));
			}
			let stopped = {
				let mut access = self.under_lease(outside).await?;
				let result = previews::request_stop(
					store,
					&mut access,
					run,
					domain.clone(),
					previous.id,
					StopReason::Stopped,
				)
				.await;
				access.finish(result).await?
			};
			if previews::terminate(outside, store, &stopped)
				.await
				.unwrap_or(false)
			{
				let mut access = self.under_lease(outside).await?;
				let result = previews::settle(store, &mut access, run, domain, previous.id).await;
				access.finish(result).await?;
			}
			return Ok(json!({"stopped": true, "live_preview": previous}));
		}
		let input = {
			let mut access = self.under_lease(outside).await?;
			let result = aidash_application::capabilities::files::admit_tool(
				&mut crate::bootstrap::file_scope(Some(store), &mut access, Some(run)),
				&run.metadata(),
				name,
				input,
			)
			.await;
			access.finish(result.map_err(Into::into)).await?
		};
		let input: aidash_application::preview::live::Start = serde_json::from_value(input)?;
		let started = self.live_preview_start(outside, store, run, input).await?;
		Ok(answered_start(started))
	}

	/// Start the Run's Live preview from a request that passed admission. Once
	/// the Run's Subnode has ended neither the row nor the dispatch is written.
	async fn live_preview_start(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		input: aidash_application::preview::live::Start,
	) -> Result<Value> {
		use crate::apps::execution::repositories::live_previews as previews;
		use aidash_domain::capabilities::faults::{PodFault, RuntimeGap};
		use aidash_domain::preview::live::{StopReason, admit_start};
		let domain = store.preview_domain.clone();
		if let Some(port) = store.preview_pod_port
			&& input.port != port
		{
			return Err(PodFault::PreviewPortNotAllowed { port }.into());
		}
		// Refused before the running preview is replaced, so nothing has run.
		if domain.is_none() {
			return Err(PodFault::PreviewUnavailable.into());
		}
		admit_start(&input.command, input.port)?;
		let preview_tenant = self.meta().await.identity.tenant;
		crate::apps::execution::repositories::operations::pods::require_app_writable_storage(
			outside,
			store,
			&preview_tenant,
			run.task_id,
		)
		.await?;
		// Starting another replaces the Run's Live preview before a new row exists.
		let previous = {
			let mut access = self.under_lease(outside).await?;
			let result = previews::status(store, &mut access, run, domain.clone()).await;
			access.finish(result).await?
		};
		let replaces = previous
			.as_ref()
			.is_some_and(|previous| !previous.state.is_stopped());
		if let Some(previous) = previous
			&& replaces
		{
			let replaced = {
				let mut access = self.under_lease(outside).await?;
				let result = previews::request_stop(
					store,
					&mut access,
					run,
					domain.clone(),
					previous.id,
					StopReason::Replaced,
				)
				.await;
				access.finish(result).await?
			};
			if previews::terminate(outside, store, &replaced)
				.await
				.unwrap_or(false)
			{
				let mut access = self.under_lease(outside).await?;
				let result =
					previews::settle(store, &mut access, run, domain.clone(), replaced.id).await;
				access.finish(result).await?;
			}
		}
		let recorded = {
			let mut access = self.under_lease(outside).await?;
			let result = async {
				// Only a start is fenced: stopping, replacing and settling stay open
				// so that a Pod can still be stopped.
				crate::apps::execution::repositories::subnodes::require_writable(
					access.tx.native_mut(),
					run.thread_id,
				)
				.await?;
				previews::prepare(store, &mut access, run, domain.clone(), input.clone()).await
			}
			.await;
			access.finish(result).await
		};
		let pending = match recorded {
			Err(error) if replaces => return refused_after_replacement(error),
			recorded => recorded?,
		};
		let mut refused = false;
		let mut rounds = OutsideRounds::default();
		let attempted = loop {
			let placed = rounds.take();
			let attempt = async {
				let mut access = self.under_lease(outside).await?;
				let result = async {
					if let Err(error) =
						crate::apps::execution::repositories::subnodes::require_writable(
							access.tx.native_mut(),
							run.thread_id,
						)
						.await
					{
						refused = true;
						return Err(error);
					}
					// The preview runs in the Execution Pod as a Background process
					// of the Run, outside this transaction (#745).
					use crate::apps::execution::repositories::operations::pods;
					let metadata = run.metadata();
					let pod = pods::context_under_lease(
						store,
						&mut access,
						&metadata,
						placed.as_ref(),
						pods::space_refused,
					)
					.await?
					.ok_or_else(|| {
						Error::from(PodFault::RuntimeUnavailable {
							gap: RuntimeGap::NoIsolatedRunner,
						})
					})?;
					let directory = pods::working_directory(&mut access, &metadata).await?;
					Ok((pod, directory))
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.settle_outside(
					outside,
					&mut rounds,
					store,
					run,
					Some("live_preview_start"),
					attempt,
				)
				.await
			{
				break attempted;
			}
		};
		let accepted = attempted;
		if refused {
			// The Subnode ended after the row was recorded, which marked it stopped.
			// Nothing reached the Runner, so no Pod proof will ever settle it: end it
			// as a start that never served, which releases its hold.
			let mut access = self.under_lease(outside).await?;
			let result = previews::finish_start(
				store,
				&mut access,
				run,
				domain.clone(),
				pending.id,
				previews::Dispatch::NotDispatched,
			)
			.await;
			let started = access.finish(result).await?;
			if started.status.state.is_stopped() {
				// Admission was refused before any dispatch, so no Pod can exist.
				let mut access = self.under_lease(outside).await?;
				let result =
					previews::settle(store, &mut access, run, domain.clone(), pending.id).await;
				access.finish(result).await?;
			}
		}
		let (pod, working_directory) = match accepted {
			Err(error) if replaces => return refused_after_replacement(error),
			accepted => accepted?,
		};
		let dispatched = match aidash_application::capabilities::pod::previews::start(
			outside,
			&pod,
			pending.id,
			run.id,
			&input.command,
			pending.port,
			working_directory,
		)
		.await
		{
			Ok(host) => previews::Dispatch::Serving {
				pod_host: host,
				started_at: chrono::Utc::now(),
			},
			Err(_) => previews::Dispatch::Failed,
		};
		let mut access = self.under_lease(outside).await?;
		let result = previews::finish_start(
			store,
			&mut access,
			run,
			domain.clone(),
			pending.id,
			dispatched,
		)
		.await;
		let started = access.finish(result).await?;
		if started.status.state.is_stopped() {
			let confirmed = match previews::terminate(outside, store, &pending).await {
				Ok(true) => true,
				Ok(false) => {
					tracing::warn!(preview_id = %pending.id, "live preview termination is not confirmed; the sweep will retry");
					false
				}
				Err(error) => {
					tracing::warn!(preview_id = %pending.id, %error, "could not terminate stopped live preview; the sweep will retry");
					false
				}
			};
			if confirmed {
				let mut access = self.under_lease(outside).await?;
				let result = previews::settle(store, &mut access, run, domain, pending.id).await;
				access.finish(result).await?;
			}
		}
		Ok(json!(started))
	}

	/// Admit one exact call of a Tenant's HTTP or MCP tool or of page reading, or open the Tool call
	/// approval the Run waits for, under the worker's current authority lease. It
	/// shares the capability approval records, decision API and Run waiting.
	pub async fn tool_call_approval(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::ToolCallRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			if crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
				access.tx.as_mut(),
				run.id,
			)
			.await?
			{
				// The Home's person answers only the creating Run's own requests (ADR 0110).
				return Err(Error::ToolRefused(
					aidash_domain::coordination::Refusal::Subnode(
						aidash_domain::subnodes::Refusal::RemoteMemberCannotAskPerson,
					)
					.refused(),
				));
			}
			crate::apps::execution::repositories::subnodes::require_writable(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await?;
			// A core Run's approval belongs to its Working Area, so its Thread
			// lists it; other Runs have none.
			let area =
				crate::apps::execution::repositories::sessions::run_area(&mut access, run.id)
					.await?
					.flatten()
					.map(|area| area.id);
			let request =
				aidash_application::capabilities::approvals::ToolCallRequest { area, ..request };
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			scope.run = Some(Box::new(run.clone()));
			if let aidash_application::capabilities::approvals::ToolCallTarget::Registry(reference) =
				&request.tool
				&& let Some(binding) = run.context.binding_snapshot.as_ref().and_then(|snapshot| {
					snapshot.operation(aidash_domain::external_agent::TOOL).ok()
				}) {
				scope.external_agent_approval = binding.identity.id == reference.id
					&& binding.identity.version == reference.version;
			}
			aidash_application::capabilities::approvals::tool_call(
				&mut scope,
				&run.metadata(),
				request,
			)
			.await
			.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	pub async fn sampling_approval(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			if crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
				access.tx.as_mut(),
				run.id,
			)
			.await?
			{
				// The Home's person answers only the creating Run's own requests (ADR 0110).
				return Err(Error::ToolRefused(
					aidash_domain::coordination::Refusal::Subnode(
						aidash_domain::subnodes::Refusal::RemoteMemberCannotAskPerson,
					)
					.refused(),
				));
			}
			crate::apps::execution::repositories::subnodes::require_writable(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await?;
			// A core Run's approval belongs to its Working Area, so its Thread
			// lists it; other Runs have none.
			let area =
				crate::apps::execution::repositories::sessions::run_area(&mut access, run.id)
					.await?
					.flatten()
					.map(|area| area.id);
			let request = aidash_application::capabilities::approvals::SamplingApprovalRequest {
				area,
				..request
			};
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			aidash_application::capabilities::approvals::sampling::request(
				&mut scope,
				&run.metadata(),
				request,
			)
			.await
			.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	/// The Approval Mode that covers `run` now, under the worker's current
	/// authority lease: the one of the person its delegation chain starts at,
	/// for the Run's Thread. `None` when no person's mode covers the Run
	/// (ADR 0076).
	pub async fn approval_mode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let access: &mut Access = &mut access;
			crate::apps::identity::repositories::approval_preferences::covering(
				&mut *access.tx,
				&access.snapshot.bundle,
				store.deployment.as_str(),
				access.subjects.first().map(String::as_str),
				&run.metadata(),
			)
			.await
			.map(|covering| covering.map(|covering| covering.mode))
		}
		.await;
		access.finish(result).await
	}

	pub async fn connection_mode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			use aidash_application::ports::capabilities::approvals::ApprovalScope;
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			let target = scope.resource(
				"run",
				&run.id.to_string(),
				serde_json::json!({"run_id":run.id}),
			);
			aidash_application::capabilities::approvals::connection_mode(
				&mut scope,
				&run.metadata(),
				&target,
			)
			.await
			.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	/// Whether Auto is this Run's effective Approval Mode now, under the
	/// worker's current authority lease.
	pub async fn auto_judging(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<bool> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			aidash_application::capabilities::approvals::auto_judging(&mut scope, &run.metadata())
				.await
				.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	/// The Answer Deadline, in seconds, of the person whose delegation chain
	/// `run` starts at, under the worker's current authority lease. `None` when
	/// they set none or no person's settings cover the Run (ADR 0076).
	pub async fn answer_deadline(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<Option<i64>> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let access: &mut Access = &mut access;
			crate::apps::identity::repositories::approval_preferences::covering(
				&mut *access.tx,
				&access.snapshot.bundle,
				store.deployment.as_str(),
				access.subjects.first().map(String::as_str),
				&run.metadata(),
			)
			.await
			.map(|covering| covering.and_then(|covering| covering.answer_deadline_seconds))
		}
		.await;
		access.finish(result).await
	}

	/// The pending approval of `run` that the approval Decider is to judge, read
	/// under the worker's current authority lease (ADR 0077).
	pub async fn approval_judgement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		approval: Uuid,
	) -> Result<Option<aidash_application::capabilities::approvals::JudgeRequest>> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			aidash_application::capabilities::approvals::judgement(
				&mut scope,
				&run.metadata(),
				approval,
			)
			.await
			.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	/// Record how the approval Decider settled `approval`, in the name of the
	/// person the Run's chain starts at.
	pub async fn settle_judgement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		approval: Uuid,
		settlement: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		let mut access = self.under_lease(outside).await?;
		let result = async {
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			aidash_application::capabilities::approvals::settle(
				&mut scope,
				&run.metadata(),
				approval,
				settlement,
			)
			.await
			.map_err(Error::from)
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn memory_amend(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		let mut access = required_access_for_run(outside, store, &run.metadata(), true).await?;
		let result = async {
			memory_run_check(&mut access, &run.metadata()).await?;
			access
				.ensure_thread_writable(run.thread_id, "memory.write", None)
				.await?;
			crate::apps::knowledge::services::memory_edit::local(store, &mut access, run, edit)
				.await
		}
		.await;
		access.finish(result).await
	}

	pub async fn memory_start_l0(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		task: &aidash_domain::Task,
	) -> Result<Option<aidash_application::ports::execution::StartMemory>> {
		let held = self.release().await?;
		let result = crate::apps::knowledge::services::memory_lookup::l0::start_l0(
			outside, store, run, task,
		)
		.await;
		self.restored(outside, held, result).await
	}

	pub async fn memory_hydrate_l0(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<serde_json::Value> {
		let held = self.release().await?;
		let result = crate::apps::knowledge::services::memory_lookup::l0::hydrate_l0(
			outside, store, run, documents,
		)
		.await;
		self.restored(outside, held, result).await
	}

	pub async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		task: Uuid,
		policy: &str,
		reason: &str,
		draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<crate::generation::Assignment> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let lease: &mut Access = &mut phase;
			// Read potential references under the outer lease before opening the mutation transaction.
			catalog::pin_for_delegation(lease).await?;
			let mut access = Access::under_lease(lease).await?;
			let target = lease.delegation_task_read(task, &run.metadata()).await?;
			if target.thread_id == run.thread_id && target.task_model.is_none() {
				let model = run
					.context
					.binding_snapshot
					.as_deref()
					.map(|s| s.inherited_model())
					.transpose()?
					.map(
						aidash_application::ports::authorization::commands::effects::TaskModelSelection::Inherited,
					);
				set_task_model(&mut access, task, model.as_ref()).await?;
			}
			let result = aidash_application::authorization::worker_tasks::assign(
				&mut crate::bootstrap::worker_task_scope(f, &mut access),
				&run.metadata(),
				task,
				policy,
				reason,
				draft,
			)
			.await
			.map_err(Into::into);
			access.finish(result).await
		}
		.await;
		phase.finish(result).await
	}

	pub(crate) async fn create_subnode(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		key: &str,
		input: &aidash_application::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode> {
		use crate::apps::identity::repositories::subnodes::{
			Creation, binding_authority, check_member_bindings, check_member_lists,
			creator_can_use_binding,
		};
		let mut phase = self.phase(outside).await?;
		let result = async {
			let lease: &mut Access = &mut phase;
			let node_address = format!("{}/{}", lease.node_id, run.node);
			let creator =
				aidash_domain::agent_subject(&node_address, &run.agent_id, &run.agent_version);
			if lease.subjects.last() != Some(&creator) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let resource = lease.node_resource(&run.node).await?;
			let evaluation = lease.evaluation(
				&creator,
				&resource,
				aidash_domain::identity::tenant_administration::SUBNODE_CREATE,
			);
			let mut decision = lease.snapshot.bundle.evaluate(&evaluation);
			decision.revision = lease.snapshot.revision;
			let allowed = decision.allowed;
			lease.record(&[(evaluation, decision)]).await?;
			if !allowed {
				// This check evaluates the policy itself rather than through `Access::require`.
				aidash_application::authorization::refusal_note::set(
					aidash_application::authorization::refusal_note::Note::new(
						aidash_domain::tool::RefusalCheck::Policy,
						Some(aidash_domain::identity::tenant_administration::SUBNODE_CREATE),
					),
				);
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
			lease.set_node(run.node.clone());
			let snapshot = run
				.context
				.binding_snapshot
				.as_ref()
				.ok_or_else(|| Error::Invalid("Run has no Binding snapshot".into()))?;
			let mut usable = (**snapshot).clone();
			usable.bindings.clear();
			let config = aidash_domain::registry::AgentConfig::from_snapshot(snapshot)?;
			for binding in &snapshot.bindings {
				if binding.excluded_reason.is_some()
					|| binding.definition.kind != "tool"
					|| !creator_can_use_binding(&config, binding)?
				{
					continue;
				}
				let reference = binding.identity.local();
				match catalog::tool_entry(
					lease,
					&reference,
					"tool.invoke",
					binding.alias.as_deref().unwrap_or(&reference.id),
				)
				.await
				{
					Ok(entry) => {
						if aidash_domain::registry::rules::digest(&serde_json::to_value(&entry)?)
							!= binding.digest
						{
							continue;
						}
						match crate::marketplace::check_pinned(lease, &entry).await {
							Ok(()) => usable.bindings.push(binding.clone()),
							Err(
								Error::ForbiddenBecause(_)
								| Error::NotFound(_)
								| Error::AuthorityRefused(_),
							) => {}
							Err(error) => return Err(error),
						}
					}
					Err(Error::ForbiddenBecause(_))
					| Err(Error::NotFound(_))
					| Err(Error::AuthorityRefused(_)) => {}
					Err(error) => return Err(error),
				}
			}
			let creator_authority = binding_authority(&usable, &config)?;
			let mut members = std::collections::BTreeMap::new();
			// Only exact versions are recorded (ADR 0199).
			let mut resolved = input.clone();
			if let Some(leader) = &mut resolved.leader {
				*leader = subnode_agent(lease, leader)
					.await
					.map_err(|error| member_unavailable(leader, error))?;
			}
			for agent in &mut resolved.members {
				let named = agent.clone();
				*agent = subnode_agent(lease, &named)
					.await
					.map_err(|error| member_unavailable(&named, error))?;
				let agent = &*agent;
				let looked_up = async {
					let entry =
						catalog::tool_entry(lease, agent, "agent.execute", "subnode_create")
							.await?;
					crate::marketplace::check_pinned(lease, &entry).await?;
					crate::apps::registry::repositories::bindings::authorized_child(
						None,
						lease,
						&entry,
						f.store.provider_credentials.is_some(),
					)
					.await
				}
				.await;
				let snapshot = looked_up.map_err(|error| member_unavailable(&named, error))?;
				if !snapshot.agent_plugins.is_empty() {
					return Err(Error::ToolRefused(
						aidash_domain::coordination::Refusal::Subnode(
							aidash_domain::subnodes::Refusal::PluginToolsNotConstrainable,
						)
						.refused(),
					));
				}
				let config = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
				check_member_bindings(&usable, &snapshot, &config)?;
				// A creator that a Remote Grant started passes on only what both Nodes' lists give it.
				check_member_lists(lease, run.id, &snapshot, &config).await?;
				members.insert(
					format!("{}@{}", agent.id, agent.version),
					binding_authority(&snapshot, &config)?,
				);
			}
			let mut access = Access::under_lease(lease).await?;
			let result = aidash_application::subnodes::create(
				&mut Creation {
					access: &mut access,
					federation: f,
					node_address,
					card_thread_id: None,
					creator_authority,
					members,
					requested: Some(input),
				},
				&run.metadata(),
				key,
				&resolved,
			)
			.await
			.map_err(Into::into);
			access.finish(result).await
		}
		.await;
		phase.finish(result).await
	}

	pub(crate) async fn subnode_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		key: &str,
		command: &aidash_application::subnodes::Command,
	) -> Result<Value> {
		use crate::apps::execution::models::subnodes::{SubnodeOperationReceipt, SubnodeRecord};
		use crate::apps::identity::repositories::subnodes::{
			Management, binding_authority, check_member_bindings, check_member_lists,
			creator_binding_authority,
		};
		use aidash_application::ports::subnodes::ManageScope as _;
		use aidash_application::subnodes::{self, Command};
		use reinhardt::db::orm::Model;
		let mut phase = self.phase(outside).await?;
		let result = async {
			let lease: &mut Access = &mut phase;
			let tenant = lease.identity.tenant.clone();
			let mut query =
				SubnodeRecord::objects().filter(SubnodeRecord::field_tenant().eq(tenant.clone()));
			query = match command {
				Command::Task { id, .. }
				| Command::Add { id, .. }
				| Command::Remove { id, .. }
				| Command::Dissolve { id } => query.filter(SubnodeRecord::field_id().eq(id.0)),
				Command::Message { .. } => {
					query.filter(SubnodeRecord::field_thread_id().eq(run.thread_id))
				}
			};
			let record = query
				.all_with_executor(lease.tx.native_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			let subnode = record.domain(lease.tx.native_mut()).await?;
			let is_creator = subnode.creator_run_id == run.id;
			let is_member = subnode.thread_id == run.thread_id
				&& subnode.members.iter().any(|member| {
					member.agent_id == run.agent_id && member.agent_version == run.agent_version
				});
			if !is_creator && !is_member {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			if matches!(command, Command::Task { .. } | Command::Dissolve { .. }) && !is_creator {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			if matches!(command, Command::Message { .. }) && !is_member {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let creator = crate::apps::execution::models::RunInput::read_run(
				&mut **lease.tx,
				subnode.creator_run_id,
			)
			.await?;
			let mut creator_authority = aidash_domain::subnodes::Allowance::default();
			let mut candidate_authority = None;
			let mut creator_bindings = None;
			if matches!(command, Command::Add { .. } | Command::Task { .. }) {
				lease.set_node(run.node.clone());
				let (authority, bindings) =
					creator_binding_authority(lease, &creator, &subnode).await?;
				creator_authority = authority;
				creator_bindings = Some(bindings);
			}
			let added = match command {
				Command::Add { agent, .. } => Some(
					subnode_agent(lease, agent)
						.await
						.map_err(|error| member_unavailable(agent, error))?,
				),
				_ => None,
			};
			let candidate = match command {
				Command::Add { .. } => added
					.as_ref()
					.map(|agent| (agent, Some("subnode_add_member"))),
				Command::Task { .. } => Some((
					subnode.leader.as_ref().ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?,
					None,
				)),
				_ => None,
			};
			if let Some((candidate, tool)) = candidate {
				lease.set_node(run.node.clone());
				let looked_up = async {
					let entry = match tool {
						Some(tool) => {
							catalog::tool_entry(lease, candidate, "agent.execute", tool).await?
						}
						None => catalog::entry(lease, candidate, "agent.execute").await?,
					};
					crate::marketplace::check_pinned(lease, &entry).await?;
					crate::apps::registry::repositories::bindings::authorized_child(
						match command {
							Command::Task { task_model, .. } => task_model.as_ref(),
							_ => None,
						},
						lease,
						&entry,
						f.store.provider_credentials.is_some(),
					)
					.await
				}
				.await;
				// Only `subnode_add_member` names this Agent; a Task's leader is stored.
				let snapshot = match command {
					Command::Add { agent, .. } => {
						looked_up.map_err(|error| member_unavailable(agent, error))?
					}
					_ => looked_up?,
				};
				if !snapshot.agent_plugins.is_empty() {
					return Err(Error::ToolRefused(
						aidash_domain::coordination::Refusal::Subnode(
							aidash_domain::subnodes::Refusal::PluginToolsNotConstrainable,
						)
						.refused(),
					));
				}
				let config = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
				check_member_bindings(
					creator_bindings
						.as_ref()
						.expect("candidate has creator bindings"),
					&snapshot,
					&config,
				)?;
				// The creating Run's lists bound a member added or tasked later too, as they may
				// have narrowed since the Subnode was created.
				check_member_lists(lease, creator.id, &snapshot, &config).await?;
				let required = binding_authority(&snapshot, &config)?;
				aidash_domain::subnodes::member_fits(&required, &subnode.allowance).map_err(
					|error| {
						Error::ToolRefused(
							aidash_domain::coordination::Refusal::Subnode(error).refused(),
						)
					},
				)?;
				candidate_authority = Some(required);
			}
			let message_limit = if matches!(command, Command::Message { .. }) {
				f.message_limit_in(&mut **lease.tx, &creator).await?
			} else {
				0
			};
			let mut access = Access::under_lease(lease).await?;
			let mut scope = Management {
				access: &mut access,
				federation: f,
				creator_authority,
				candidate_authority,
				message_limit,
			};
			let locked = scope
				.lock(subnode.id)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			let creator = locked.creator_run_id == run.id;
			let member = locked.thread_id == run.thread_id
				&& locked.members.iter().any(|member| {
					member.agent_id == run.agent_id && member.agent_version == run.agent_version
				});
			if (!member || matches!(command, Command::Task { .. } | Command::Dissolve { .. }))
				&& !creator || (matches!(command, Command::Message { .. }) && !member)
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let fingerprint = crate::registry::digest(&serde_json::to_value(command)?);
			if let Some(previous) = SubnodeOperationReceipt::replay(
				scope.access.tx.native_mut(),
				&tenant,
				run.id,
				key,
				&fingerprint,
			)
			.await?
			{
				return access.finish(Ok(previous)).await;
			}
			let result: Result<Value> = match command {
				Command::Task {
					task_model,
					id,
					title,
					request,
					goal,
					journal_range,
				} => {
					async {
						aidash_domain::goal::validate_goal(goal.as_deref())?;
						let task = subnodes::task(
							&mut scope,
							&run.metadata(),
							*id,
							key,
							title,
							request,
							*journal_range,
							task_model.clone(),
						)
						.await?;
						if let Some(goal) = goal {
							let child = crate::apps::workspaces::repositories::goals::locked_task(
								&mut **scope.access.tx,
								task,
							)
							.await?;
							let creator = child.created_by.clone();
							crate::apps::workspaces::repositories::goals::change(
								&mut **scope.access.tx,
								&child,
								&creator,
								crate::apps::workspaces::repositories::goals::Change {
									goal: Some(goal.clone()),
									expected_revision: child.revision,
									resume: false,
									operation_id: None,
								},
							)
							.await?;
						}
						Ok(json!({"task_id":task}))
					}
					.await
				}
				Command::Add { id, agent } => {
					let agent = added.as_ref().unwrap_or(agent);
					subnodes::add_member(&mut scope, &run.metadata(), *id, agent)
						.await
						.map(|()| json!({"added":true}))
						.map_err(Into::into)
				}
				Command::Remove { id, agent } => {
					let agent = locked.member_reference(agent);
					subnodes::remove_member(&mut scope, &run.metadata(), *id, &agent)
						.await
						.map(|()| json!({"removed":true}))
						.map_err(Into::into)
				}
				Command::Dissolve { id } => subnodes::dissolve(&mut scope, &run.metadata(), *id)
					.await
					.map(|()| json!({"dissolved":true}))
					.map_err(Into::into),
				Command::Message { content } => {
					subnodes::message(&mut scope, &run.metadata(), subnode.id, key, content)
						.await
						.map(|()| json!({"sent":true}))
						.map_err(Into::into)
				}
			};
			let result = match result {
				Ok(value) => {
					SubnodeOperationReceipt::save(
						scope.access.tx.native_mut(),
						&tenant,
						run.id,
						key,
						&fingerprint,
						value.clone(),
					)
					.await?;
					Ok(value)
				}
				Err(error) => Err(error),
			};
			let result = access.finish(result).await;
			if result.is_ok() {
				f.notify.notify_waiters();
			}
			result
		}
		.await;
		phase.finish(result).await
	}

	pub async fn create_task(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		key: &str,
		input: &NewTask,
	) -> Result<Task> {
		let mut access = self.under_lease(outside).await?;
		let result = aidash_application::authorization::worker_tasks::create_task(
			&mut crate::bootstrap::worker_task_scope(f, &mut access),
			&run.metadata(),
			key,
			input,
		)
		.await
		.map_err(Into::into);
		access.finish(result).await
	}

	pub async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<ThreadSnapshot> {
		let mut phase = self.phase(outside).await?;
		let snapshot = phase.thread_snapshot(thread).await;
		phase.finish(snapshot).await
	}

	/// `exclude_run` leaves that Run's own events out (#942).
	pub async fn workspace_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			// An observation lists the Thread, so it leaves a Node that did not
			// answer alone for a while (#770, Q16).
			let lists = std::mem::replace(&mut access.lists, true);
			let result = access
				.workspace_observation(thread, offset, limit, exclude_run)
				.await;
			access.lists = lists;
			result
		}
		.await;
		phase.finish(result).await
	}

	pub async fn workspace_observation_fitted<F>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		offset: usize,
		limit: usize,
		fits: F,
	) -> Result<Option<(usize, Value)>>
	where
		F: FnMut(usize, &Value) -> Result<bool>,
	{
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			// See `workspace_observation` (#770, Q16).
			let lists = std::mem::replace(&mut access.lists, true);
			let result = access
				.workspace_observation_fitted(thread, offset, limit, fits)
				.await;
			access.lists = lists;
			result
		}
		.await;
		phase.finish(result).await
	}

	pub(crate) async fn release_skill_loaded(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> Result<bool> {
		let mut access = self.under_lease(outside).await?;
		access.shared_area = true;
		let result = crate::capabilities::skills::release_loaded(&mut access, run, binding).await;
		access.finish(result).await
	}

	pub async fn skill_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<String> {
		crate::capabilities::skills::context(outside, store, self, run).await
	}
	pub async fn skill_context_items(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<Vec<aidash_application::capabilities::skills::ContextItem>> {
		crate::capabilities::skills::context_items(outside, store, self, run).await
	}
	pub async fn direct_skills(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		crate::capabilities::skills::direct(outside, store, self, run).await
	}
	pub async fn direct_skill_body(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		crate::capabilities::skills::direct_body(outside, store, self, run, skill_id, digest).await
	}
	pub async fn direct_skill_file(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
		path: &str,
	) -> Result<Option<Vec<u8>>> {
		crate::capabilities::skills::direct_file(outside, store, self, run, skill_id, digest, path)
			.await
	}
	pub(crate) async fn node_input_admission(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<Option<Uuid>> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			if access.read_run != Some(run.id) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			conductor::teams::node_input_admission(access, run).await
		}
		.await;
		phase.finish(result).await
	}

	pub(crate) async fn subnode_thread_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		use crate::apps::execution::models::subnodes::SubnodeRecord;
		let mut phase = self.phase(outside).await?;
		let result = async {
			let lease: &mut Access = &mut phase;
			let tenant = lease.identity.tenant.clone();
			let creator =
				SubnodeRecord::creator_of_thread(&mut **lease.tx, &tenant, thread).await?;
			let mut scope = vec![thread];
			if creator.is_some()
				&& run.agent_id == aidash_domain::tool::conductor::ID
				&& let Some(card) = conductor::teams::parent_thread(lease, thread).await?
				&& conductor::plan::subnode_threads(&mut **lease.tx, run.thread_id)
					.await?
					.contains(&card)
				&& lease.thread(run.thread_id).await?.attributes["owner"] == lease.identity.subject
			{
				scope.push(card);
			} else if creator != Some(run.id)
				&& !crate::apps::workspaces::repositories::team_search::scope(lease, run)
					.await?
					.contains(&thread)
			{
				use crate::apps::identity::repositories::visibility::records;
				if records::in_creator_thread(lease, run.thread_id, kind, id).await? {
					return Err(records::creator_thread_boundary());
				}
				return Err(records::wrong_thread(kind, id));
			}
			let mut access = Access::under_lease(lease).await?;
			access.context = json!({"thread_id":run.thread_id,"subnode_read_threads":scope});
			let result = access
				.tool_thread_record(run.thread_id, thread, kind, id)
				.await;

			access.finish(result).await
		}
		.await;
		phase.finish(result).await
	}
	pub(crate) async fn tool_thread_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		self.worker_thread_record(outside, thread, kind, id, true)
			.await
			.map(|(record, _)| record)
	}

	/// Keep the delivery decision from the same authorized read. A file
	/// exchange can be delivered in the receiver's own Thread.
	pub(crate) async fn tool_attachment_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		id: Uuid,
	) -> Result<(Value, bool)> {
		self.worker_thread_record(outside, thread, "attachment", id, true)
			.await
	}

	pub async fn thread_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		self.worker_thread_record(outside, thread, kind, id, false)
			.await
			.map(|(record, _)| record)
	}

	async fn worker_thread_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: Uuid,
		tool: bool,
	) -> Result<(Value, bool)> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			let source = if let Some(run) = access.read_run {
				crate::apps::execution::models::RunInput::delivered_input_thread(
					&mut **access.tx,
					run,
					kind,
					id,
				)
				.await?
			} else {
				None
			};
			let context = access.context.clone();
			if let Some(source) = source {
				access.context["subnode_read_threads"] =
					json!(conductor::teams::delivery_proof_threads(access, source).await?);
			}
			let delivered = source.is_some();
			let source = source.unwrap_or(thread);
			let result = if tool {
				access.tool_thread_record(thread, source, kind, id).await
			} else {
				access.thread_record(source, kind, id).await
			};
			access.context = context;
			result.map(|record| (record, delivered))
		}
		.await;
		phase.finish(result).await
	}

	pub async fn thread_child_summary(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		let mut phase = self.phase(outside).await?;
		let children = phase.thread_children(thread, parent).await;
		phase.finish(children).await
	}

	pub(crate) async fn authorize_delegation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> aidash_application::Result<()> {
		let snapshot = run.context.binding_snapshot.as_deref().ok_or(
			aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
		)?;
		let agent = AgentConfig::from_snapshot(snapshot)?;
		aidash_application::authorization::tools::authorize(
			outside,
			&crate::bootstrap::agent_tool_repository(self, run),
			&run.metadata(),
			&agent,
			call,
			contract,
		)
		.await
	}
	pub async fn delegate_selected(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		task: Uuid,
		node: &str,
		agent: &EntityRef,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Delegation> {
		if !run.is_local(f.config.deployment.as_str()) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		// A missing task and one the Run may not see read the same, as for a local delegation.
		let not_visible =
			|| Error::from(aidash_application::authorization::worker_tasks::task_not_visible());
		let mut phase = self.phase(outside).await?;
		let record = phase.delegation_task_read(task, &run.metadata()).await;
		let record = phase.finish(record).await.map_err(|error| match error {
			Error::ForbiddenBecause(_) => not_visible(),
			error => error,
		})?;
		if record.thread_id != run.thread_id {
			return Err(not_visible());
		}
		let model_selection = if let Some(explicit) = selection {
			Some(
				aidash_application::ports::authorization::commands::effects::TaskModelSelection::Explicit(
					explicit.clone(),
				),
			)
		} else {
			run.context
				.binding_snapshot
				.as_deref()
				.map(|s| s.inherited_model())
				.transpose()?
				.map(
					aidash_application::ports::authorization::commands::effects::TaskModelSelection::Inherited,
				)
		};
		if !aidash_domain::nodes::names_home(node, &run.home_node) {
			let identity = self.meta().await.identity;
			let auth_hold = loop {
				match f
					.store
					.pool
					.in_flight()
					.try_acquire_authority(&identity.tenant)
					.await?
				{
					Some(hold) => break hold,
					None => {
						let held = self.release().await?;
						crate::database::authority_change::enter(&f.store.pool, &identity.tenant)
							.await;
						if held {
							self.take_back(outside).await?;
						}
					}
				}
			};
			let held = match self.release().await {
				Ok(held) => held,
				Err(error) => {
					auth_hold.release().await;
					return Err(error);
				}
			};
			let repository = crate::apps::identity::repositories::home_execution::Repository {
				runtime: f.clone(),
				actor: Some(super::identity::Actor::Subject(identity)),
				worker: Some(run.metadata()),
				chain: None,
			};
			let result = aidash_application::authorization::home::delegate_with_selection(
				outside,
				&repository,
				task,
				node,
				agent,
				true,
				model_selection.as_ref(),
			)
			.await
			.map_err(Into::into);
			// The delegation has reached the other Node, so a Run whose authority is gone
			// pauses; the model is not told the call was refused.
			let rejoined = if held {
				self.rejoin(outside).await
			} else {
				Ok(())
			};
			auth_hold.release().await;
			rejoined?;
			return result;
		}
		let mut phase = self.phase(outside).await?;
		let result = async {
			let lease: &mut Access = &mut phase;
			// Prepare the child's closure on the outer transaction: an inner shared
			// lock could queue behind a writer waiting for this same parent lease.
			// Admission below still checks the complete subject chain including the child.
			let entry = catalog::entry(lease, agent, "agent.execute").await?;
			crate::marketplace::check_pinned(lease, &entry).await?;
			let preview = model_selection
				.as_ref()
				.map(|selected| selected.resolve(record.task_model.as_ref()))
				.or(record.task_model.as_ref());
			crate::apps::registry::repositories::bindings::authorized_child(
				preview,
				lease,
				&entry,
				f.store.provider_credentials.is_some(),
			)
			.await?;
			let mut access = Access::under_lease(lease).await?;
			let result = async {
				set_task_model(&mut access, task, model_selection.as_ref()).await?;
				aidash_application::authorization::worker_tasks::delegate(
					&mut crate::bootstrap::worker_task_scope(f, &mut access),
					&run.metadata(),
					task,
					node,
					agent,
				)
				.await
				.map_err(Error::from)
			}
			.await;
			access.finish(result).await
		}
		.await;
		phase.finish(result).await
	}
	pub async fn discover(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		search: &Search,
	) -> Result<Discovery> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			let node = access.node.clone();
			super::peer::discovery::discover_in(f, access, node, search).await
		}
		.await;
		phase.finish(result).await
	}
	pub(crate) async fn discover_for_conductor(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		search: &Search,
		target: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<Discovery> {
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
			let node = access.node.clone();
			super::peer::discovery::discover_conductor(f, access, node, search, target).await
		}
		.await;
		phase.finish(result).await
	}
}

pub(crate) use aidash_application::ports::execution::HumanMediaBatch;

pub(crate) struct Guard {
	pub(crate) scratch_space_id: Uuid,
	authority: WorkerAuthority,
	run: Run,
	target: aidash_application::authorization::execution::guard::AuthorizedRunTarget,
	/// The Run's Tenant, learned from its authority when the step began.
	tenancy: aidash_application::tenancy::TenancyScope,
}

/// A Run's step as a worker begins it, for integration tests outside this
/// crate that call tools as the Run (#557). Production code holds the same
/// `Guard` inside the worker.
#[doc(hidden)]
pub struct Step(Guard);

impl Step {
	pub async fn begin(
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
	) -> Result<Self> {
		Guard::begin(outside, f, run).await.map(Self)
	}

	/// The Run's Home carrying the step's authority, as the worker's tools see it.
	pub fn home(&self, f: Federation) -> crate::federation::Home {
		crate::federation::Home::new(f, self.0.run.clone())
			.with_authority(self.0.local_authority())
			.with_receiver_authority(self.0.receiver_authority())
	}

	/// Reads a Scratch Space image for a model request, as the step does.
	pub async fn scratch_image(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		path: &str,
	) -> Result<(String, Vec<u8>)> {
		use aidash_application::ports::execution::media::SelectedMediaScope as _;
		let mut scope =
			crate::bootstrap::selected_media(store, &self.0.run, self.0.authority(), None);
		let image = scope.scratch_snapshot(outside, path, u64::MAX).await;
		scope.end(image).await.map_err(Into::into)
	}

	/// Commits what the step wrote, as the worker does when it waits.
	pub async fn commit(&self) -> Result<()> {
		self.0.release().await.map(drop)
	}
}

pub(in crate::apps::identity) async fn authorize_guard(
	f: &Federation,
	run: &RunMetadata,
	access: &mut Access,
	read_context: bool,
) -> Result<aidash_application::authorization::execution::guard::AuthorizedRunTarget> {
	let mark = access.call_mark();
	let result = aidash_application::authorization::execution::guard::authorize_target(
		&mut crate::bootstrap::run_guard_scope(f, access),
		run,
		read_context,
	)
	.await
	.map_err(Into::into);
	result.map_err(|error| access.named_since(mark, error))
}

struct SnapshotAuthority {
	authority: WorkerAuthority,
	run: Run,
}
#[async_trait::async_trait]
impl aidash_application::ports::bindings::BindingAuthority for SnapshotAuthority {
	async fn refresh(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}

		aidash_application::authorization::tools::refresh(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, run),
		)
		.await?;
		Ok(())
	}

	async fn check(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mut phase = self.authority.phase(outside).await?;
		let result: Result<()> = async {
			let access: &mut Access = &mut phase;
			if binding.identity.registry_deployment != access.node_id {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let current =
				catalog::entry(access, &binding.identity.local(), "registry.read").await?;
			let current = aidash_domain::registry::bindings::memory_defaults::as_pinned(
				current,
				&binding.definition,
			);
			if aidash_domain::registry::rules::digest(&serde_json::to_value(&current)?)
				!= binding.digest
			{
				return Err(Error::Conflict(
					"admitted Binding definition changed".into(),
				));
			}
			crate::marketplace::check_pinned(access, &current).await?;

			Ok(())
		}
		.await;
		phase.finish(result).await.map_err(Into::into)
	}
	async fn check_metadata(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mut phase = self.authority.phase(outside).await?;
		let result: Result<()> = async {
			let access: &mut Access = &mut phase;
			if binding.identity.registry_deployment != access.node_id {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let current = aidash_domain::registry::bindings::memory_defaults::as_pinned(
				catalog::metadata(access, &binding.identity.local()).await?,
				&binding.definition,
			);
			if aidash_domain::registry::rules::digest(&serde_json::to_value(current)?)
				!= binding.digest
			{
				return Err(Error::Conflict(
					"admitted Binding definition changed".into(),
				));
			}
			Ok(())
		}
		.await;
		phase.finish(result).await.map_err(Into::into)
	}
}

/// Whether the next step of `run` calls tools: it starts from an answer that
/// asked for them, or takes up a call that waited for its operation. An answer
/// that asked for none is the Run's last one, and its step works in phases.
fn calls_tools(run: &Run) -> bool {
	use aidash_domain::run_state::{RunState, WaitingState};
	match &run.state {
		RunState::ToolCall(answer) => !answer.response.tool_calls.is_empty(),
		RunState::Waiting(waiting) => matches!(**waiting, WaitingState::Operation { .. }),
		_ => false,
	}
}

impl Guard {
	fn internal_agent(&self) -> Result<&AgentConfig> {
		match &self.target {
			aidash_application::authorization::execution::guard::AuthorizedRunTarget::Internal(
				agent,
			) => Ok(agent),
			aidash_application::authorization::execution::guard::AuthorizedRunTarget::External(
				_,
			) => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
		}
	}

	/// Never share the step's lease with a cancellable recheck.
	pub(crate) async fn for_inference_recheck(&self) -> Self {
		Self {
			scratch_space_id: self.scratch_space_id,
			authority: self.authority.apart(true).await,
			run: self.run.clone(),
			target: self.target.clone(),
			tenancy: self.tenancy.clone(),
		}
	}

	#[cfg(test)]
	pub(crate) async fn transaction_active(&self) -> bool {
		self.authority.is_held().await
	}

	pub(crate) fn binding_authority(
		&self,
	) -> Arc<dyn aidash_application::ports::bindings::BindingAuthority> {
		Arc::new(SnapshotAuthority {
			authority: self.authority.clone(),
			run: self.run.clone(),
		})
	}

	/// Admit the step. One that calls tools keeps the transaction that admitted
	/// it as the lease of its calls (ADR 0010); any other step ends it here and
	/// works in phases (ADR 0234).

	pub async fn begin(
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
	) -> Result<Self> {
		let parent = Box::pin(super::peer::parent::prepare(outside, f, run)).await?;
		let entry = aidash_application::authorization::worker_entry::execution(
			outside,
			&crate::bootstrap::worker_entry_repository(f),
			run,
		)
		.await?;
		let scope = if !entry.remote {
			Self::require_node_inputs(f, entry.scope, &run.metadata(), parent).await?
		} else {
			entry.scope
		};
		let Some(scratch_space_id) = entry.scratch_space_id else {
			return Err(scope
				.abandon(Error::from(
					aidash_application::authorization::worker_entry::unliftable_refusal(
						"scratch_space",
						"the Run's Scratch Space was not resolved",
					),
				))
				.await);
		};
		let tenancy = scope.tenancy()?;
		let lease = if calls_tools(run) {
			ToolBatchLease::of_calls(scope)
		} else {
			let meta = AuthorityMeta::from_access(&scope);
			scope.finish(Ok(())).await?;
			ToolBatchLease::none(meta)
		};
		Ok(Self {
			scratch_space_id,
			tenancy,
			authority: WorkerAuthority::new(
				f.store.clone(),
				run.metadata(),
				entry.remote.then(|| f.clone()),
				lease,
			),
			run: run.clone(),
			target: entry.agent,
		})
	}
	/// Mount the Run's Task Layer for a Stint. Whether a mount is needed is
	/// read with the Run's lease released. When it is, phase 1 of reaching
	/// the Pod is checked under the lease, which is then released while the
	/// Pod is placed, the Runner stages the Layer and the mount is recorded,
	/// none of which holds it (ADR 0255 §4). The lease comes back checked as
	/// a Pod file call's return checks it, then phase 1 and the placement
	/// are checked again. The lease ends held exactly when it was found held.
	pub(crate) async fn mount_task_layer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		tenant: &str,
		first: bool,
		claim: &crate::apps::execution::repositories::task_pods::stint::Claim,
	) -> Result<()> {
		use crate::apps::execution::repositories::{operations::pods, task_pods::stint};
		let store = &f.store;
		let authority = &self.authority;
		let metadata = self.run.metadata();
		let held = authority.release().await?;
		let needed = stint::needs_mount(
			outside,
			store,
			tenant,
			self.scratch_space_id,
			self.run.task_id,
			first,
		)
		.await;
		if !matches!(needed, Ok(true)) {
			// Nothing ran while the lease was released, so taking it back
			// is an ordinary refresh rather than a return after an effect.
			if held {
				authority.take_back(outside).await?;
			}
			return needed.map(drop);
		}
		let mut call = authority.call(outside).await?;
		let admitted = match pods::admit_tool(store, call.access_mut()?, &metadata).await {
			// The Pod is placed for the Stint being started.
			Ok(Some(admitted)) => Ok(admitted.held_by(claim.authority().clone())),
			refused => Err(refused.map_or_else(Error::from, |_| {
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted)
			})),
		};
		let admitted = match call.end(admitted).await {
			Ok(admitted) => admitted,
			Err(error) => {
				if held {
					authority.take_back(outside).await?;
				}
				return Err(error);
			}
		};
		let mounted = async {
			let placed = admitted.place(outside, store).await?;
			let pod = placed.context();
			aidash_application::capabilities::pod::try_ensure_staged(
				outside,
				&*pod.runtime,
				&pod.settings,
			)
			.await?;
			stint::mounted(outside, store, tenant, placed.placement(), Some(claim)).await?;
			Ok::<_, Error>(placed)
		}
		.await;
		let mut call = authority
			.call(outside)
			.await
			.map_err(authority_gone_after_effect)?;
		if held {
			call.keep();
		}
		let rechecked = match mounted {
			Ok(placed) => pods::recheck_placed(store, call.access_mut()?, &metadata, &placed)
				.await
				.map(drop)
				.map_err(|error| authority_gone_after_effect(error.into())),
			Err(error) => Err(error),
		};
		call.end(rechecked).await
	}
	/// Lend the step's lease to children that work under it.
	pub(crate) async fn share_lease(&self) -> aidash_application::task_group::LentLease {
		self.authority.lend().await
	}
	/// Who the Run acts for, to hold again where work done with its lease
	/// released is recorded (ADR 0255 §4).
	pub(crate) async fn run_authority(
		&self,
	) -> crate::apps::execution::repositories::operations::pods::RunAuthority {
		let meta = self.authority.meta().await;
		crate::apps::execution::repositories::operations::pods::RunAuthority::acting(
			&meta.identity,
			&meta.subjects,
			&meta.node_id,
			&self.run.metadata(),
		)
	}
	/// The Run's open Stint.
	pub(crate) async fn open_stint(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<Uuid>> {
		let mut phase = self.authority.phase(outside).await?;
		let access: &mut Access = &mut phase;
		let open = crate::apps::execution::repositories::operations::pods::open_stint(
			&mut **access.tx,
			self.run.id,
		)
		.await;
		phase.finish(open).await
	}
	/// Acquire the Tenant's shared in-flight advisory lock for an admitted
	/// external call or Runner write before releasing the transaction lease.
	/// Returns `Ok(None)` when an Authority Change is already raised (ADR 0121).
	pub(crate) async fn begin_in_flight_call(
		&self,
	) -> Result<Option<crate::database::authority_change::InFlightHoldGuard>> {
		self.authority.begin_in_flight_call().await
	}
	/// Release the Run's lease for work that holds no transaction of it;
	/// whether it was held, for [`Self::rejoin`].
	pub(crate) async fn release(&self) -> Result<bool> {
		self.authority.release().await
	}
	/// Take back the lease [`Self::release`] released, checked as a Pod file
	/// call's return checks it.
	pub(crate) async fn rejoin(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.authority.rejoin(outside).await
	}
	/// Take the step's authority again after work that held no transaction, and
	/// check everything its admission checked. A step that calls tools goes on
	/// holding it as its lease; any other step ends it here.
	pub async fn resume(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
	) -> Result<()> {
		let parent = if !self.is_remote() {
			match Box::pin(super::peer::parent::prepare(outside, f, &self.run)).await {
				Ok(parent) => parent,
				Err(error) => {
					self.authority.exclusive().await.release_in_flight().await;
					return Err(error);
				}
			}
		} else {
			None
		};
		let resumed = aidash_application::authorization::resume::resume(
			outside,
			&crate::bootstrap::worker_resume_repository(
				f,
				&self.authority,
				&self.run,
				&self.target,
				self.scratch_space_id,
			),
		)
		.await;
		let mut lease = self.authority.exclusive().await;
		if let Err(error) = resumed {
			let result = lease.finish(Err(error.into())).await;
			lease.release_in_flight().await;
			return result;
		}
		if !self.is_remote() {
			let access = match lease.take().await {
				Some(access) => access,
				None => {
					lease.release_in_flight().await;
					return Err(Error::Internal(
						"the worker authority slot is already empty".into(),
					));
				}
			};
			let access =
				match Self::require_node_inputs(f, access, &self.run.metadata(), parent).await {
					Ok(access) => access,
					Err(error) => {
						lease.release_in_flight().await;
						return Err(error);
					}
				};
			lease.install(access);
		}
		let result = lease.resumed().await;
		lease.release_in_flight().await;
		result
	}

	fn require_node_inputs<'a>(
		f: &'a Federation,
		mut access: Access,
		run: &'a RunMetadata,
		prepared: Option<Box<super::peer::parent::Prepared>>,
	) -> futures_util::future::BoxFuture<'a, Result<Access>> {
		Box::pin(async move {
			match conductor::teams::node_input_admission(&mut access, run).await {
				Ok(Some(admission)) => {
					super::peer::parent::require(f, access, admission, prepared).await
				}
				Ok(None) => Ok(access),
				Err(error) => {
					Err(access
						.reject_worker(error)
						.await
						.err()
						.unwrap_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::AuthorityChanged,
						)))
				}
			}
		})
	}

	pub fn local_authority(&self) -> Option<WorkerAuthority> {
		(!self.is_remote()).then(|| self.authority())
	}
	/// The authority of a Run executing for another Home, on this Node: the Peer Mapping's
	/// mapped subject within the Remote Grant (ADR 0139). `None` for a local Run, whose authority
	/// [`Self::local_authority`] already gives. Only core tools and Subnode operations take it;
	/// whatever acts on the Home's own Thread stays a Home command.
	pub fn receiver_authority(&self) -> Option<WorkerAuthority> {
		self.is_remote().then(|| self.authority())
	}
	pub fn is_remote(&self) -> bool {
		self.authority.remote().is_some()
	}
	/// The scope of every transaction this Run's step opens.
	pub(crate) fn tenancy(&self) -> &aidash_application::tenancy::TenancyScope {
		&self.tenancy
	}
	/// The executing node's local Tenant of this worker: for a remote Run, the
	/// receiver's mapped Tenant, never the Home node's.
	pub(crate) async fn tenant(&self) -> String {
		self.authority.meta().await.identity.tenant
	}
	async fn refresh_remote(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		aidash_application::authorization::tools::refresh(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
		)
		.await
		.map_err(Into::into)
	}

	pub fn authority(&self) -> WorkerAuthority {
		self.authority.clone()
	}
	/// Retrieval Key scope: a local Run's subject and policy revision; a remote
	/// Run's admission values, without the Home's policy revision.
	pub(crate) async fn retrieval_scope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<aidash_domain::context::sources::RetrievalScope> {
		if let Some(federation) = self.authority.remote() {
			let meta = self.authority.meta().await;
			let tenancy = meta.tenancy()?;
			let description =
				super::peer::semantic::admission(outside, federation, &self.run, &tenancy).await?;
			let (index_revision, participant_revision) = match &description.semantic {
				aidash_domain::semantic::remote::Binding::Disabled { .. } => (None, None),
				aidash_domain::semantic::remote::Binding::RequiredHome {
					index_revision,
					native,
					..
				} => (
					Some(*index_revision),
					native
						.as_ref()
						.map(|native| native.participant.participant_revision),
				),
			};
			// The Home's corpus is not observable here: its digest arrives with the
			// describe reply that refreshed this worker's authority, and is absent
			// from a Home that grants no semantic access.
			let corpus_digest = meta.home_corpus_digest;
			return Ok(aidash_domain::context::sources::RetrievalScope {
				tenant: description.source_tenant,
				subject: description.source_subject,
				authorization_revision: None,
				index_revision,
				participant_revision,
				corpus_digest,
			});
		}
		let (tenant, subject, authorization_revision) = {
			let phase = self.authority.phase(outside).await?;
			let current = (
				phase.identity.tenant.clone(),
				phase.identity.subject.clone(),
				phase.snapshot.revision,
			);
			phase.finish(Ok(current)).await?
		};
		let revisions =
			crate::semantic::services::memory_context::source_revisions(outside, store, &self.run)
				.await?;
		Ok(aidash_domain::context::sources::RetrievalScope {
			tenant,
			subject,
			authorization_revision: Some(authorization_revision),
			index_revision: revisions.index,
			participant_revision: revisions.participant,
			corpus_digest: Some(revisions.corpus),
		})
	}
	#[allow(clippy::too_many_arguments)]
	pub async fn semantic_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		task: &Task,
		inputs: &[(crate::semantic::remote::InputRead, String)],
		budget: usize,
		degrade_on_outage: bool,
	) -> aidash_application::ports::execution::SemanticContextRead {
		let mut thread_retrieved = false;
		let result: Result<Option<Value>> = async {
			let automatic = self
				.run
				.context
				.binding_snapshot
				.as_ref()
				.map(|snapshot| AgentConfig::automatic_context(snapshot))
				.transpose()?;
			let agent = automatic.as_ref().unwrap_or(self.internal_agent()?);
			let thread_budget = if self.is_remote() {
				budget
			} else {
				crate::semantic::services::memory_context::thread_budget(budget)?
			};
			let semantic = aidash_application::execution::semantic_context::retrieve(
				outside,
				&crate::bootstrap::run_semantic_repository(
					store,
					&self.authority,
					&self.run,
					agent,
				),
				task,
				inputs,
				thread_budget,
				// Required-Home semantic context never degrades (ADR 0059).
				degrade_on_outage && !self.is_remote() && agent.thread_degrades,
			)
			.await
			.map_err(Error::from)?;
			thread_retrieved = semantic
				.as_ref()
				.is_some_and(|value| aidash_domain::semantic::degraded::degraded(value).is_none());
			if self.is_remote() {
				return Ok(semantic);
			}
			crate::semantic::services::memory_context::envelope(semantic, budget)
		}
		.await;
		aidash_application::ports::execution::SemanticContextRead {
			selections: vec![],
			contributions: vec![],
			thread_retrieved,
			result: result.map_err(Into::into),
		}
	}
	pub(crate) async fn reference_image_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		query: &str,
	) -> Result<Option<Value>> {
		if self.is_remote() {
			return Err(Error::Invalid(
				"reference images are private to their owning node".into(),
			));
		}
		let authority = &self.authority;
		let prepared = {
			let mut access = authority.under_lease(outside).await?;
			let p = crate::apps::registry::services::knowledge::prepare_reference_image_context(
				&mut access,
				store,
				&self.run,
				aidash_domain::semantic::EmbeddingInput::Text(query),
			)
			.await;
			access.finish(p).await?
		};
		let Some(prepared) = prepared else {
			return Ok(None);
		};
		let held = authority.release().await?;
		let embedded = crate::apps::registry::services::knowledge::embed_reference_image_context(
			outside, prepared,
		)
		.await;
		let (config, collections, vector) = authority.restored(outside, held, embedded).await?;
		let mut access = authority.under_lease(outside).await?;
		let finished = crate::apps::registry::services::knowledge::finish_reference_image_context(
			&mut access,
			store,
			&self.run,
			&config,
			collections,
			vector,
			8,
		)
		.await;
		access.finish(finished).await
	}
	pub(crate) async fn recheck_source_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		content: &Value,
	) -> Result<()> {
		self.inference(outside).await?;
		let internal_agent = self.internal_agent()?;
		if internal_agent.core_capabilities.skills {
			let deferred = internal_agent.exposure_policy().is_deferred();
			let binding = self
				.run
				.context
				.binding_snapshot
				.as_ref()
				.ok_or_else(|| Error::Invalid("Run has no Binding snapshot".into()))?
				.operation(if deferred {
					aidash_domain::registry::bindings::SKILL_ASSET_READ
				} else {
					"skill_list"
				})?;
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(binding.definition.config.clone())?;
			let contract = descriptor.declared_contract(binding.identity.clone())?;
			self.tool_contract(
				outside,
				&ToolCall {
					id: "source-observation".into(),
					name: binding.alias.clone().ok_or_else(|| {
						Error::Invalid("Skill support binding has no alias".into())
					})?,
					// Under deferred@1 an alias naming no Registry Skill takes the
					// direct-Skill authority path that pinned Skill context needs.
					arguments: if deferred {
						json!({"alias": ""})
					} else {
						json!({})
					},
				},
				&contract,
			)
			.await?;
		}
		if let Some(semantic) = content.get("semantic_memory").filter(|v| !v.is_null()) {
			if self.is_remote() {
				// Remote refresh verifies the retained source-disclosure journal on Home.
				self.refresh_remote(outside).await?;
			} else {
				// Keep the source and authority locks held until response
				// adoption (`progress.flush` and `ModelCompleted` save) releases
				// the step guard so a concurrent withdrawal cannot slip between
				// the recheck and adoption.
				let mut call = self.authority.hold_for_adoption(outside).await?;
				let current = {
					let access = call.access_mut()?;
					let mut lease = crate::semantic::service::Lease::Inherited(access);
					crate::semantic::services::memory_context::recheck(store, &mut lease, semantic)
						.await
				};
				match current {
					Ok(()) => call.keep(),
					Err(error) => return call.end(Err(error)).await,
				}
			}
		}
		Ok(())
	}

	pub async fn human_read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<()> {
		if let Some(remote) = self.authority.remote() {
			let home = crate::federation::Home::new(remote.clone(), self.run.clone());
			let request = home.human_request_by_id(outside, id).await?;
			if request.run_id != self.run.id || request.thread_id != self.run.thread_id {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			return Ok(());
		}

		aidash_application::authorization::tools::human_read(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
			&self.run.metadata(),
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn action(
		&self,
		outside: &mut aidash_application::OutsideTx,
		action: &str,
		kind: &str,
		id: impl ToString,
	) -> Result<()> {
		aidash_application::authorization::tools::action(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
			&self.run.metadata(),
			action,
			kind,
			&id.to_string(),
		)
		.await
		.map_err(Into::into)
	}

	pub async fn admit_inference(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		attempt: Uuid,
		request: &crate::provider::ModelRequest,
	) -> Result<Option<crate::generation::budget::InferenceReservation>> {
		aidash_application::execution::admission::admit(
			outside,
			&crate::bootstrap::inference_admission_repository(store, &self.authority, &self.run),
			attempt,
			request,
		)
		.await
		.map_err(Into::into)
	}

	/// Whether every message is still readable by this Run under current
	/// authority. The recheck records no new read. Remote visibility belongs
	/// to the Home, so remote message dependencies fail closed.
	pub async fn messages_readable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ids: &std::collections::BTreeSet<Uuid>,
	) -> Result<bool> {
		if ids.is_empty() {
			return Ok(true);
		}
		if self.is_remote() {
			return Ok(false);
		}
		let mut phase = self.authority.phase(outside).await?;
		let readable = aidash_application::authorization::records::messages_readable(
			&mut crate::bootstrap::run_visibility_scope(&mut phase),
			self.run.thread_id,
			ids.iter().copied(),
		)
		.await
		.map_err(Into::into);
		phase.finish(readable).await
	}

	pub async fn inference(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.refresh_remote(outside).await?;
		self.inference_after_resume(outside).await
	}

	pub(crate) async fn inference_after_resume(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		let mut phase = self.authority.phase(outside).await?;
		let authorized = self.authorize_inference_with(&mut phase).await;
		phase.finish(authorized).await
	}

	/// Resolve new and historical media under the provider request's execution authority.
	/// The Run stores immutable references.
	pub async fn model_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		request: aidash_application::ports::execution::MediaRequest<'_>,
	) -> Result<Vec<crate::provider::ContentPart>> {
		use aidash_application::ports::execution::MediaRequest;
		let mut checked = CheckedMedia::selected();
		loop {
			let mut scope = crate::bootstrap::selected_media(
				store,
				&self.run,
				self.authority(),
				self.authority
					.remote()
					.map(|f| crate::federation::Home::new(f.clone(), self.run.clone())),
			);
			scope.lost = checked.lost();
			let parts =
				aidash_application::execution::media::selected(outside, &mut scope, request).await;
			// Its lease guard would keep the check below waiting.
			let parts = scope.end(parts).await?;
			// Only a new selection has its first bytes checked: a replayed one
			// names the same digest (ADR 0246).
			let unchecked = match request {
				MediaRequest::Selected(_) => checked.unchecked(&parts),
				MediaRequest::Replay(_) => Vec::new(),
			};
			if unchecked.is_empty() {
				return Ok(parts);
			}
			self.check_media(outside, store, &mut checked, unchecked)
				.await?;
		}
	}

	pub async fn human_message_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		messages: &[(i64, Uuid)],
		model: &crate::registry::ModelConfig,
	) -> Result<HumanMediaBatch> {
		let mut checked = CheckedMedia::default();
		loop {
			let mut call = self.authority.call(outside).await?;
			let mut render = None;
			let batch = aidash_application::execution::media::authorized(
				&mut crate::bootstrap::scoped_media(call.access_mut()?, store, &mut render),
				self.run.thread_id,
				messages,
				model,
			)
			.await;
			if let Some(render) = render {
				let rendered = self
					.authority
					.render_media(outside, &mut call, store, render)
					.await;
				call.end(rendered).await?;
				continue;
			}
			let batch = call.end(batch.map_err(Error::from)).await?;
			let unchecked = checked.unchecked_batch(&batch);
			if unchecked.is_empty() {
				return Ok(batch);
			}
			self.check_media(outside, store, &mut checked, unchecked)
				.await?;
		}
	}

	/// Check the first bytes of stored media with the lease released. The
	/// caller then resolves them again under the refreshed lease.
	async fn check_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		checked: &mut CheckedMedia,
		handles: Vec<aidash_domain::media::MediaHandle>,
	) -> Result<()> {
		let mut call = self.authority.call(outside).await?;
		let tenant = call.identity().tenant.clone();
		let checked = self
			.authority
			.without_pod_file_authority(
				outside,
				&mut call,
				store,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async |outside| {
					checked
						.check(store, outside, &tenant, handles)
						.await
						.map_err(Into::into)
				},
			)
			.await
			.map(|_| ());
		call.end(checked).await
	}

	async fn authorize_inference_with(&self, access: &mut Access) -> Result<()> {
		aidash_application::authorization::inference::authorize(
			&mut crate::bootstrap::inference_approval_scope(access, &self.run, self.is_remote()),
			&self.run.metadata(),
			self.internal_agent()?,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn subnode_tool_filter(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tools: &mut aidash_application::ports::execution::Tools,
	) -> Result<Option<aidash_application::ports::authorization::tools::SubnodeCoordination>> {
		aidash_application::authorization::tools::filter_subnode(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
			tools,
			|tool| tool.contract(),
		)
		.await
		.map_err(Into::into)
	}

	/// Drop the tools a remote Run may never see (ADR 0139); a Run of this Tenant keeps its tools.
	pub(crate) async fn remote_tool_filter(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tools: &mut aidash_application::ports::execution::Tools,
	) -> Result<()> {
		aidash_application::authorization::tools::filter_remote(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
			tools,
			|tool| tool.contract(),
		)
		.await
		.map_err(Into::into)
	}

	pub async fn tool_contract(
		&self,
		outside: &mut aidash_application::OutsideTx,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		aidash_application::authorization::tools::authorize(
			outside,
			&crate::bootstrap::agent_tool_repository(&self.authority, &self.run),
			&self.run.metadata(),
			self.internal_agent()?,
			call,
			contract,
		)
		.await
		.map_err(Error::from)?;
		// The call works under this lease, which lends only the definitions it read
		// itself. One that was taken again after a wait has not read the Run's own
		// Agent.
		self.authority.lend_own_agent().await
	}

	pub async fn finish(self, result: Result<()>) -> Result<()> {
		self.authority.finish(result).await
	}
}

pub async fn resume(f: &Federation, identity: &SubjectIdentity, id: Uuid) -> Result<RunInspection> {
	let f = f.clone();
	let identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			aidash_application::authorization::runs::resume(
				&crate::bootstrap::run_control_repository(&f, &identity),
				outside,
				id,
			)
			.await
		})
	})
	.await
	.map_err(|_| Error::Conflict("node is draining".into()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}

pub async fn recompact(
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	pause_id: Uuid,
) -> Result<RunInspection> {
	let f = f.clone();
	let identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			aidash_application::authorization::runs::recompact(
				&crate::bootstrap::run_control_repository(&f, &identity),
				outside,
				id,
				pause_id,
			)
			.await
		})
	})
	.await
	.map_err(|_| Error::Conflict("node is draining".into()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}

/// The Runs `identity` started that an Account suspension paused, in Run
/// order, for its owner to resume them together (#876 decision 17).
pub async fn suspension_paused(f: &Federation, identity: &SubjectIdentity) -> Result<Vec<Uuid>> {
	use crate::apps::execution::models::Run;
	use crate::apps::execution::services::states::RunControl;
	use crate::apps::identity::models::AuthorizationExecution;
	use reinhardt::db::orm::{Model, QuerySet};
	let scope = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
	let (grants, suspended) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let grants = AuthorizationExecution::objects()
						.filter(AuthorizationExecution::field_tenant().eq(identity.tenant.clone()))
						.filter(
							AuthorizationExecution::field_root_subject()
								.eq(identity.subject.clone()),
						)
						.filter_in_subquery("run_id", |runs: QuerySet<Run>| {
							runs.filter(Run::field_control().eq(RunControl::Paused))
								.values(&["id"])
						})?
						.order_by(&["run_id"])
						.all_with_executor(tx.as_mut())
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					// The ORM cannot filter inside `causes`; tell the paused Runs apart here (#1848).
					let ids: Vec<Uuid> = grants.iter().map(|grant| grant.run_id).collect();
					let suspended: std::collections::HashSet<Uuid> = if ids.is_empty() {
						Default::default()
					} else {
						Run::objects()
							.filter(Run::field_id().is_in(ids))
							.all_with_executor(tx.as_mut())
							.await
							.map_err(reinhardt::core::exception::Error::from)?
							.into_iter()
							.filter(|run| {
								run.pending.0["recovery"]["account_suspension_epoch"].is_u64()
							})
							.map(|run| run.id)
							.collect()
					};
					Ok((grants, suspended))
				})
				.await
		}))
		.await?;
	Ok(grants
		.into_iter()
		.map(|grant| grant.run_id)
		.filter(|run| suspended.contains(run))
		.collect())
}

pub async fn decline_call(
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	call: &str,
	rest_of_run: bool,
) -> Result<RunInspection> {
	let f = f.clone();
	let identity = identity.clone();
	let call = call.to_owned();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			aidash_application::authorization::runs::decline_call(
				&crate::bootstrap::run_control_repository(&f, &identity),
				outside,
				id,
				&call,
				rest_of_run,
			)
			.await
		})
	})
	.await
	.map_err(|_| Error::Conflict("node is draining".into()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}

pub async fn details(f: &Federation, identity: &SubjectIdentity, id: Uuid) -> Result<RunDetails> {
	details_page(f, identity, id, Default::default()).await
}
pub async fn details_page(
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	page: aidash_application::ports::authorization::run_details::InspectionPage,
) -> Result<RunDetails> {
	let f = f.clone();
	let identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			aidash_application::authorization::run_details::inspect(
				&crate::bootstrap::run_details_repository(&f, &identity),
				outside,
				id,
				page,
			)
			.await
		})
	})
	.await
	.map_err(|_| Error::Conflict("node is draining".into()))?;
	output.apply_refusal_note();
	let details = output.value?;
	Ok(RunDetails {
		intervention: details.intervention,
		intervention_detail: details.intervention_detail,
		memory_notice_received: details.memory_notice_received.then_some(true),
		journal_state: details.journal_state,
		provider_tool_activity: details.provider_tool_activity,
		egress_requests: details.egress_requests,
		egress_waits: details.egress_waits,
		stints: details.stints.items,
		next_stints_after: details
			.stints
			.next_stints_after
			.map(crate::apps::execution::serializers::runs::format_cursor),
		next_model_calls_after: details
			.stints
			.next_model_calls_after
			.map(crate::apps::execution::serializers::runs::format_cursor),
		run: details.run,
		declinable_call: details.declinable_call,
		invocations: details.invocations.into_iter().map(Into::into).collect(),
		memory: details.memory,
		media_input_routes: details.media_input_routes,
	})
}

pub async fn discover(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	node: Option<aidash_domain::nodes::NodeName>,
	search: &Search,
) -> Result<Discovery> {
	super::peer::discovery::discover(outside, f, identity, node, search).await
}

pub(crate) async fn cancel_if_scoped(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	token: Uuid,
) -> Result<bool> {
	aidash_application::execution::cancellation::cancel_if_scoped(
		outside,
		&crate::bootstrap::scoped_cancellation(store),
		run,
		token,
	)
	.await
	.map_err(Into::into)
}

/// The authority of a delivery. It is admitted once here and proven again in
/// every phase that writes, so no transaction waits for the delivery itself.

pub(crate) struct DeliveryGuard {
	authority: WorkerAuthority,
}

impl DeliveryGuard {
	pub async fn begin(
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &RunMetadata,
	) -> Result<Self> {
		let entry = aidash_application::authorization::worker_entry::delivery(
			outside,
			&crate::bootstrap::worker_entry_repository(f),
			run,
		)
		.await?;
		let meta = AuthorityMeta::from_access(&entry.scope);
		entry.scope.finish(Ok(())).await?;
		Ok(Self {
			authority: WorkerAuthority::new(
				f.store.clone(),
				run.clone(),
				entry.remote.then(|| f.clone()),
				ToolBatchLease::none(meta),
			),
		})
	}
}

impl DeliveryGuard {
	pub fn local_authority(&self) -> Option<WorkerAuthority> {
		self.authority
			.remote()
			.is_none()
			.then(|| self.authority.clone())
	}
}

impl DeliveryGuard {
	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		self.authority.finish(result).await
	}
}
#[path = "execution/external_agent_materials.rs"]
mod external_agent_materials;
#[path = "execution/management.rs"]
pub(crate) mod management;
#[path = "execution/message_files.rs"]
mod message_files;
#[path = "execution/safety_stop.rs"]
pub(crate) mod safety_stop;

#[path = "execution/browser.rs"]
mod browser;
#[path = "execution/plugin_stdio.rs"]
mod plugin_stdio;
#[path = "execution/script_command.rs"]
pub(crate) mod script_command;
#[path = "execution/session_host.rs"]
mod session_host;
#[path = "execution/subnodes.rs"]
pub(crate) mod subnodes;

impl WorkerAuthority {
	pub(crate) async fn goal_attachments(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		paths: &[String],
	) -> Result<(
		Vec<aidash_domain::goal::evidence::Attachment>,
		Vec<aidash_domain::goal::evidence::AttachmentDigest>,
	)> {
		use crate::apps::execution::repositories::{deliverables, operations::pods};
		use aidash_domain::goal::evidence::{Attachment, AttachmentDigest};

		let mut call = self.call(outside).await?;
		let metadata = run.metadata();
		let result = async {
			let pod = self
				.task_pod(outside, store, &mut call, run)
				.await?
				.ok_or_else(|| {
					Error::Conflict("Scratch Space Execution Pod is unavailable".into())
				})?;
			let ((attachments, digests), _visibility) = self
				.without_pod_file_authority(
					outside,
					&mut call,
					store,
					|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
					async |outside| {
						let mut attachments = Vec::with_capacity(paths.len());
						let mut digests = Vec::with_capacity(paths.len());
						for path in paths.iter().rev() {
							let file = deliverables::attachment_file(outside, &pod, path).await?;
							let name = path.rsplit('/').next().unwrap_or(path).to_owned();
							attachments.push(Attachment {
								name: name.clone(),
								bytes: file.size,
							});
							digests.push(AttachmentDigest {
								name,
								bytes: file.size,
								content_digest: file.sha256,
							});
						}
						Ok((attachments, digests))
					},
				)
				.await?;
			pods::recheck_attachment_space(store, call.access_mut()?, &metadata, &pod).await?;
			Ok((attachments, digests))
		}
		.await;
		call.end(result).await
	}

	pub(crate) async fn completion_attachments(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		run: &Run,
		home: &Home,
		message: Uuid,
		paths: &[String],
	) -> Result<Vec<Uuid>> {
		use crate::apps::execution::repositories::operations::pods;

		/// Files published here, or staged for the Home of a remote Run.
		enum Attached {
			Published(Vec<Uuid>),
			ForHome {
				tenant: String,
				staged: StagedAttachments,
			},
		}
		let mut call = self.call(outside).await?;
		let result = async {
			if home.local() {
				let access = call.access_mut()?;
				let thread = access.thread(run.thread_id).await?;
				access.require(&thread, "message.create").await?;
			}
			let staged = self
				.stage_attachments_for(outside, store, &mut call, run, message, paths)
				.await?;
			if !home.local() {
				// The Home checks its Grant, but only the receiver can verify the
				// Pod that supplied these files after the Runner wait.
				pods::recheck_attachment_space(
					store,
					call.access_mut()?,
					&run.metadata(),
					&staged.pod,
				)
				.await?;
				let tenant = call.identity().tenant.clone();
				return Ok(Attached::ForHome { tenant, staged });
			}
			let mut access = Access::under_lease(call.access()?).await?;
			let result = async {
				let thread = access.thread(run.thread_id).await?;
				access.require(&thread, "message.create").await?;
				staged.publish(&mut access, store, run, message).await?;
				Ok(staged.files.iter().map(|file| file.id).collect())
			}
			.await;
			access.finish(result).await.map(Attached::Published)
		}
		.await;
		match call.end(result).await? {
			Attached::ForHome { tenant, staged } => {
				home.deliver_completion_attachments(outside, &tenant, message, &staged.files)
					.await
			}
			Attached::Published(ids) => Ok(ids),
		}
	}

	/// Read the Pod and seal the bytes without holding the worker lease. The
	/// caller chooses the transaction in which to publish the attachments.
	async fn stage_attachments_for(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		call: &mut CallLease,
		run: &Run,
		message: Uuid,
		paths: &[String],
	) -> Result<StagedAttachments> {
		use crate::apps::execution::repositories::deliverables;

		let tenant = call.identity().tenant.clone();
		let pod = self
			.task_pod(outside, store, call, run)
			.await?
			.ok_or_else(|| Error::Conflict("Scratch Space Execution Pod is unavailable".into()))?;
		let (files, visibility) = self
			.without_pod_file_authority(
				outside,
				call,
				store,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async |outside| {
					deliverables::stage_attachments(
						store,
						outside,
						&tenant,
						&pod,
						run.task_id,
						message,
						paths,
					)
					.await
					.map_err(Into::into)
				},
			)
			.await?;
		Ok(StagedAttachments {
			pod,
			files,
			_visibility: visibility,
		})
	}
}

struct StagedAttachments {
	pod: aidash_application::ports::capabilities::pod_operations::PodContext,
	files: Vec<crate::apps::execution::repositories::deliverables::Attachment>,
	_visibility: VisibilityEpoch,
}

impl StagedAttachments {
	/// The caller has rechecked message creation in this transaction. A
	/// refused exchange drops the reservations without creating an object,
	/// an attachment or a Thread binding in the lineage log.
	async fn publish(
		&self,
		access: &mut Access,
		store: &Store,
		run: &Run,
		message: Uuid,
	) -> Result<()> {
		use crate::apps::{
			execution::repositories::operations::pods, workspaces::repositories::lineage,
		};
		use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

		pods::recheck_attachment_space(store, access, &run.metadata(), &self.pod).await?;
		let tenant = access.identity.tenant.clone();
		let sender = run.executor_subject(store.deployment.as_str());
		for attachment in &self.files {
			// orm-query-exception: check the deterministic ID through the transaction
			// executor without decoding the attachment's optional inline bytes.
			let exists: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("channel_attachments"))
					.and_where(Expr::col("id").eq(Expr::value(attachment.id)))
					.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("uploaded_by").eq(sender.clone()))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			if exists.is_none() {
				let digest = attachment.object.digest();
				if digest != attachment.digest {
					return Err(Error::Conflict("Attachment digest changed".into()));
				}
				let object = attachment
					.object
					.publish_reserved(access.tx.as_mut(), &tenant)
					.await?;
				crate::apps::workspaces::models::ChannelAttachment::stage_completion(
					&mut **access.tx,
					crate::apps::workspaces::models::channel_attachments::CompletionAttachment {
						id: attachment.id,
						thread: run.thread_id,
						sender: &sender,
						message,
						filename: &attachment.filename,
						media_type: &attachment.media_type,
						digest,
						size: attachment.size,
						object,
					},
				)
				.await?;
				lineage::outputs::record_attached_in(
					&mut **access.tx,
					&tenant,
					&lineage::outputs::AttachedFile {
						task: run.task_id,
						run: Some(run.id),
						path: &attachment.path,
						digest,
						bytes: attachment.size,
						unchanged_in: attachment.unchanged_in,
						thread: run.thread_id,
						attachment: attachment.id,
					},
				)
				.await?;
			}
		}
		Ok(())
	}
}

/// What a Web request answers for a failure met after it was sent. An `Invalid`, `Json` or
/// `ToolRefused` error says that nothing ran, so the cause leaves as a receipt instead.
/// Egress and admission codes keep their error (#2199).
fn web_request_receipt(error: Error, ended: Ended) -> Result<Value> {
	let refusal = match &error {
		Error::ToolRefused(refusal) => OutsideRefusal::named(refusal).cloned(),
		Error::Invalid(words) | Error::Conflict(words) => {
			Some(OutsideRefusal::WebResponseNotKept {
				words: words.clone(),
			})
		}
		Error::Json(cause) => Some(OutsideRefusal::WebResponseNotKept {
			words: cause.to_string(),
		}),
		_ => None,
	};
	match refusal {
		Some(refusal) => Ok(refusal.receipt(ended)),
		None => Err(error),
	}
}

fn preview_utf8_prefix(preview: Vec<u8>, truncated: bool) -> Option<String> {
	match String::from_utf8(preview) {
		Ok(text) => Some(text),
		Err(error) if truncated && error.utf8_error().error_len().is_none() => {
			let valid = error.utf8_error().valid_up_to();
			let mut bytes = error.into_bytes();
			bytes.truncate(valid);
			String::from_utf8(bytes).ok()
		}
		Err(_) => None,
	}
}

#[cfg(test)]
mod preview_tests {
	use super::preview_utf8_prefix;

	#[test]
	fn truncates_multibyte_utf8_at_valid_character_boundary() {
		let text = "aあいうえお";
		let bytes = text.as_bytes();
		// Cut inside the 3-byte Japanese character 'う' (1 + 3 + 3 + 2 = 9 bytes).
		let preview = bytes[..9].to_vec();
		assert_eq!(preview_utf8_prefix(preview, true).as_deref(), Some("aあい"));
		// An untruncated response with trailing incomplete bytes stays binary (`None`).
		assert_eq!(preview_utf8_prefix(bytes[..9].to_vec(), false), None);
		// Invalid UTF-8 in the middle of the body stays binary (`None`).
		assert_eq!(preview_utf8_prefix(vec![0xff, 0xfe, b'a'], true), None);
	}

	#[test]
	fn a_failure_after_the_send_leaves_as_a_receipt() {
		use super::{Ended, Error, web_request_receipt};
		let receipt = web_request_receipt(
			Error::Conflict("the area was closed".into()),
			Ended::Uncertain,
		)
		.unwrap();
		assert_eq!(receipt["status"], "uncertain");
		assert!(web_request_receipt(Error::Internal("lost".into()), Ended::Uncertain).is_err());
	}
}
