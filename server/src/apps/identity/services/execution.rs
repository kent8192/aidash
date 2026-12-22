#[path = "execution/conductor.rs"]
pub(crate) mod conductor;
#[doc(hidden)]
#[path = "execution/testing.rs"]
pub mod testing;

use super::{access::Access, catalog, identity::SubjectIdentity};
use crate::apps::execution::repositories::operations::pods::OutsideDone;
use crate::apps::identity::repositories::execution::Grant;
use crate::{
	Error, Result,
	apps::execution::serializers::runs::RunDetails,
	database::visibility::VisibilityEpoch,
	domain::*,
	federation::{Delegation, Discovery, Federation, Home},
	provider::ToolCall,
	registry::{AgentConfig, EntityRef, Search},
	store::Store,
};
use aidash_application::capabilities::files::{scratch_access_denied, scratch_policy_changed};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

/// The Run's own authority was gone when its tool call had already had its effect. The harness
/// fills in the tool and leaves the invocation `STARTED`. A Node that did not answer is not
/// retried either ([`after_effect`]).
fn authority_gone_after_effect(error: Error) -> Error {
	match error {
		Error::Forbidden
		| Error::ForbiddenBecause(_)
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
fn blocked(key: &str, error: Error) -> Result<Value> {
	match error {
		error @ (Error::Invalid(_)
		| Error::Conflict(_)
		| Error::NotFound(_)
		| Error::Forbidden
		| Error::ForbiddenBecause(_)
		| Error::ScratchAccessDenied(_)) => {
			let status = match &error {
				Error::Invalid(_) => 400,
				Error::Conflict(_) => 409,
				Error::NotFound(_) => 404,
				_ => 403,
			};
			Ok(
				json!({"operation_id":key,"status":"blocked","error":crate::capabilities::errors::CapabilityError::message(status,&error.to_string())}),
			)
		}
		error => Err(error),
	}
}

/// Give the Run's own lease back after a tool suspended it, on every path: an early refusal of
/// the tool's own authority can now reach the model as a Rejected Call, and the Run then goes on
/// with this lease. If the lease cannot be restored, the Run's authority is gone and it pauses,
/// whatever `result` says.
async fn restore_outer<T>(
	outer: &mut Access,
	store: &Store,
	run: &Run,
	result: Result<T>,
) -> Result<T> {
	refresh_access_for_run(outer, store, run)
		.await
		.map_err(authority_gone_after_effect)?;
	memory_run_check(outer, &run.metadata())
		.await
		.map_err(authority_gone_after_effect)?;
	result
}

/// Bring a Run's worker authority back to the database after it left for a
/// provider call (ADR 0224): the same refresh and Run check
/// [`restore_outer`] gives the Run's own lease after a tool.
pub(crate) async fn rejoin_run(access: &mut Access, store: &Store) -> Result<()> {
	let id = access.read_run.ok_or(Error::Forbidden)?;
	// A new transaction with the policy snapshot locked again; the Run is read
	// on it, not on another connection.
	access.refresh_execution(id).await?;
	let run = crate::apps::execution::models::Run::read_in(&mut **access.tx, id, None)
		.await?
		.ok_or(Error::Forbidden)?;
	refresh_access_for_run(access, store, &run).await?;
	memory_run_check(access, &run.metadata()).await
}

/// The Run check of [`rejoin_run`] for an authority inherited under the
/// Run's lease: the lease keeps its worker authority, so only the Run is read
/// again on the new transaction.
pub(crate) async fn recheck_run(access: &mut Access) -> Result<()> {
	let id = access.read_run.ok_or(Error::Forbidden)?;
	let run = crate::apps::execution::models::Run::read_in(&mut **access.tx, id, None)
		.await?
		.ok_or(Error::Forbidden)?;
	memory_run_check(access, &run.metadata()).await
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

async fn grant(store: &Store, run: &crate::domain::RunMetadata) -> Result<Option<Grant>> {
	aidash_application::authorization::execution::grant(
		&crate::bootstrap::execution_grants(store),
		run,
	)
	.await
	.map(|grant| grant.map(Into::into))
	.map_err(Into::into)
}

pub(crate) async fn access_for_run(
	store: &Store,
	run: &crate::domain::RunMetadata,
	durable_audit: bool,
) -> Result<Option<Access>> {
	access_for_run_with_mode(store, run, durable_audit, false, None).await
}

/// [`access_for_run`] for a pass that writes the Card `root` next. The Card's
/// head (1550) and Thread (1560) precede the Thread ownership row (1570) that
/// checking the worker's authority locks, so the pass waits for the Card
/// first. It must still find the Card open once it holds the authority.
pub(super) async fn access_for_card_pass(
	store: &Store,
	run: &crate::domain::RunMetadata,
	root: Uuid,
	deadline: Option<tokio::time::Instant>,
) -> Result<Option<Access>> {
	access_for_run_with_mode(store, run, true, false, Some((root, deadline))).await
}

/// A recovery proof must be read-only before binding the worker, whose initial
/// thread check would otherwise persist an authorization decision.
pub(crate) async fn proof_for_run(
	store: &Store,
	run: &crate::domain::RunMetadata,
) -> Result<Option<Access>> {
	access_for_run_with_mode(store, run, false, true, None).await
}
async fn access_for_run_with_mode(
	store: &Store,
	run: &crate::domain::RunMetadata,
	durable_audit: bool,
	proof: bool,
	card: Option<(Uuid, Option<tokio::time::Instant>)>,
) -> Result<Option<Access>> {
	let Some(grant) = grant(store, run).await? else {
		return Ok(None);
	};
	let mut access = if proof {
		Access::begin_proof(store, &grant.identity()).await?
	} else {
		Access::begin(store, &grant.identity()).await?
	};
	access.conductor_requests = store.conductor_requests.clone();
	if let Some((root, deadline)) = card {
		conductor::teams::prelock_root(&mut access, root, deadline).await?;
	}
	aidash_application::authorization::execution::bind_worker(
		&mut crate::bootstrap::execution_grant_scope(&mut access),
		run,
		&grant.into(),
		durable_audit,
	)
	.await?;
	Ok(Some(access))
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
	run: &Run,
) -> Result<()> {
	let mark = access.call_mark();
	let result = aidash_application::authorization::execution::refresh_worker(
		&mut crate::bootstrap::execution_grant_scope(access),
		store.deployment.as_str(),
		&run.metadata(),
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
	let mut access = Access::begin(store, identity).await?;
	access.subjects = subjects;
	let result = access.run_for_action(run).await.map(|_| ());
	access.finish(result).await
}

/// Whether Task Pod work done for `run`, which another Home owns, may be recorded, for tests: its
/// authority is taken as its admission binds it, `meanwhile` stands for the external I/O, and the
/// transaction that would record the work holds the authority again (ADR 0255 Section 4).
#[doc(hidden)]
pub async fn pod_work_may_commit(
	store: &Store,
	run: &crate::domain::RunMetadata,
	meanwhile: impl AsyncFnOnce(),
) -> Result<()> {
	use crate::apps::{
		execution::repositories::operations::pods::RunAuthority,
		identity::repositories::peer_admission::record_in,
	};
	let scope = store.run_tenancy(run.id).await?;
	let record = record_in(store.pool.in_scope(&scope), run.id)
		.await?
		.ok_or_else(|| Error::NotFound("admission".into()))?;
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: record.credential_id,
		tenant: record.tenant,
		subject: record.subject_chain.first().cloned().unwrap_or_default(),
	};
	let mut access = Access::begin(store, &identity).await?;
	access.subjects = record.subject_chain;
	let authority = RunAuthority::of(&access, run);
	access.finish(Ok(())).await?;
	meanwhile().await;
	let mut recording = store.pool.begin(&scope).await?;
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
	let mut access = Access::begin(store, identity).await?;
	access.subjects = subjects;
	let result = crate::apps::identity::repositories::execution::guard::use_block(
		&mut access,
		run,
		local_only,
	)
	.await
	.map_err(Into::into);
	access.finish(result).await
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
	let mut outer = Access::begin(store, identity).await?;
	outer.subjects = subjects;
	let mut access = if inherited {
		Access::under_lease(&outer).await?
	} else {
		outer
	};
	let _ = access.run_for_action(run).await;
	let retained = access.approved_catalog.clone();
	access.finish(Ok(())).await?;
	Ok(retained)
}

pub async fn claim(
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	revision: i64,
	agent: &EntityRef,
) -> Result<Task> {
	let mut access = Access::begin(&f.store, identity).await?;
	let result = admit(f, &mut access, task, Some(revision), agent, false).await;
	let result = access.finish(result).await?;
	f.notify.notify_waiters();
	Ok(result)
}

pub async fn delegate(
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
) -> Result<Delegation> {
	delegate_with_model(f, identity, task, node, agent, None).await
}
pub async fn delegate_with_model(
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
		return super::remote::execution::delegate(f, identity, task, node, agent, selection).await;
	}
	let mut access = Access::begin(&f.store, identity).await?;
	let result = async {
		let current = access.task_read(task).await?;
		let home = access.thread_node(current.thread_id).await?;
		if target.as_ref().is_none_or(|target| target.node == home) {
			set_task_model(&mut access, task, selection).await?;
			delegate_in(f, &mut access, task, agent).await.map(Some)
		} else {
			Ok(None)
		}
	}
	.await;
	let result = access.finish(result).await?;
	match result {
		Some(result) => {
			f.notify.notify_waiters();
			Ok(result)
		}
		None => super::remote::execution::delegate(f, identity, task, node, agent, selection).await,
	}
}

pub(crate) async fn set_task_model(
	access: &mut Access,
	task: Uuid,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<()> {
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	if let Some(selection) = selection {
		let value = serde_json::to_value(selection)?;
		crate::database::lock_order::execute_update_for_mode(
			&mut **access.tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("task_model"), Expr::value(value))
					.and_where(Expr::col("id").eq(Expr::value(task)))
					.and_where(Expr::col("status").eq(Expr::value("OPEN")));
			},
		)
		.await?;
	}
	Ok(())
}

pub(crate) async fn delegate_in(
	f: &Federation,
	access: &mut Access,
	task: Uuid,
	agent: &EntityRef,
) -> Result<Delegation> {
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
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	if agent.id != aidash_domain::tool::conductor::ID
		|| aidash_domain::tool::conductor::supports_conductor_requests(&agent.version)
	{
		return Ok(());
	}
	let root: Option<(Uuid, Option<Uuid>)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("thread_id"), Alias::new("parent_id")])
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["thread_id", "parent_id"])
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some((card, None)) = root else {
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
	Err(Error::Refused(format!(
		"This Card has open Conductor Requests ({}); Conductor {} cannot answer them. Resolve them first, or hand the Card to Conductor {}.",
		open.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(", "),
		agent.version,
		aidash_domain::tool::conductor::VERSION
	)))
}

pub(crate) async fn delegate_external_in(
	f: &Federation,
	access: &mut Access,
	task: Uuid,
	seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
) -> Result<Delegation> {
	aidash_application::authorization::execution::admission::delegate_external_seat(
		&mut crate::bootstrap::execution_admission_scope(f, access),
		task,
		seat,
	)
	.await
	.map_err(Into::into)
}

#[derive(Clone)]
pub(crate) struct WorkerAuthority {
	access: Arc<RwLock<Access>>,
	remote: Option<Federation>,
}

impl WorkerAuthority {
	/// The lease this authority refreshes.
	pub(crate) fn lease(&self) -> Arc<RwLock<Access>> {
		self.access.clone()
	}
}

/// A Run's worker authority as its step holds it, for integration tests outside
/// this crate (#759). A test begins it while the Run's Subnode is active, ends
/// the Subnode, and then calls a path that stands in for a call that passed the
/// tool's entrance before the end. Production code gets the same authority from
/// `Guard`.
#[doc(hidden)]
pub struct StepAuthority(WorkerAuthority);

impl StepAuthority {
	/// The authority of `run`. Its outer transaction is released at once, as it is
	/// while a step waits on a tool, so that an end is never held up by it.
	pub async fn begin(f: &Federation, run: &Run) -> Result<Self> {
		let mut access = access_for_run(&f.store, &run.metadata(), true)
			.await?
			.ok_or(Error::Forbidden)?;
		access.suspend().await?;
		Ok(Self(WorkerAuthority {
			access: Arc::new(RwLock::new(access)),
			remote: None,
		}))
	}

	pub async fn sampling_approval(
		&self,
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		self.0.sampling_approval(store, run, request).await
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
		self.0.live_preview_start(store, run, input).await
	}
}

fn unavailable_thread_search(thread: Uuid, disabled: bool) -> Value {
	let mut result = json!({"thread_id":thread, "matches":[], "estimated_tokens":0,
		"truncated":false, "thread":{"status":"unavailable", "cause":if disabled {"disabled"} else {"missing"}}});
	result["estimated_tokens"] =
		json!(aidash_domain::context::estimated_tokens(&result.to_string()) + 16);
	result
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

fn attachment_copy_ids(input: &Value) -> Result<(Uuid, Uuid)> {
	let attachment_id: Uuid = serde_json::from_value(input["id"].clone())
		.map_err(|_| Error::Invalid("invalid attachment id".into()))?;
	let key: Uuid = serde_json::from_value(input["idempotency_key"].clone())
			.map_err(|_| Error::Invalid("Invalid idempotency_key: use a UUID and keep it for retries of this copy. Example format: 2f402ea2-6d6f-487b-a135-6b1fec5398b0.".into()))?;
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
			assert!(error.contains("keep it for retries"));
			assert!(
				error
					.split_whitespace()
					.any(|word| Uuid::parse_str(word.trim_end_matches('.')).is_ok())
			);
		}
	}
}

impl WorkerAuthority {
	#[cfg(test)]
	pub(crate) fn with_local_lease(access: Arc<RwLock<Access>>) -> Self {
		Self {
			access,
			remote: None,
		}
	}

	pub(crate) async fn conductor_context(
		&self,
		thread: Uuid,
	) -> Result<crate::apps::workspaces::repositories::conducted::RequestContext> {
		let mut access = self.access.write().await;
		let mut context =
			crate::apps::workspaces::repositories::conducted::request_context(&mut access, thread)
				.await?;
		// The Conductor reads a chosen Playbook as reference material in its
		// first input, without a tool call (contract section 3). A Recall does
		// not hide the document from a Thread that already runs.
		if let Some(choice) = context.playbooks.clone()
			&& let Ok(record) =
				serde_json::from_value::<aidash_domain::threads::playbooks::ThreadPlaybooks>(choice)
		{
			let mut envelopes = Vec::new();
			for reference in &record.items {
				let (entry, playbook) =
					crate::apps::identity::services::execution::conductor::playbook_document(
						&mut access,
						reference,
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
	pub(crate) async fn filter_exposure_specifications(
		&self,
		run: &Run,
		specs: &mut std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec>,
	) -> Result<()> {
		use aidash_application::authorization::tools::filter_subnode;
		use aidash_domain::tool::providers::ToolDescriptor;
		let snapshot = run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or(Error::Forbidden)?;
		// capability_search/describe/load reconstruct specifications from the pin.
		// Apply current Tenant switches even when the alias was already loaded.
		let disabled = {
			let mut access = self.access.write().await;
			let tenant = access.identity.tenant.clone();
			crate::apps::identity::repositories::execution_settings::get(&mut **access.tx, &tenant)
				.await?
				.disabled_preinstalled_tools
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
		let repository = crate::bootstrap::agent_tool_repository(None, &self.access, run);
		if filter_subnode(&repository, &mut contracts, Clone::clone)
			.await?
			.is_some()
		{
			specs.retain(|alias, _| contracts.contains_key(alias));
		}
		Ok(())
	}

	pub(crate) async fn subnode_coordination(
		&self,
		run: &Run,
	) -> Result<Option<Vec<&'static str>>> {
		let mut none = std::collections::BTreeMap::<String, ()>::new();
		aidash_application::authorization::tools::filter_subnode(
			&crate::bootstrap::agent_tool_repository(None, &self.access, run),
			&mut none,
			|_| unreachable!("empty map"),
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn thread_search(
		&self,
		store: &Store,
		run: &Run,
		input: Value,
	) -> Result<Value> {
		let mut access = self.access.write().await;
		// A search leaves a Node that did not answer alone for a while, like the
		// lists a person reads; the Run's other reads still ask it (#770, Q16).
		let lists = std::mem::replace(&mut access.lists, true);
		let result = async {
			let mut result = Self::thread_search_in(&mut access, store, run, input.clone()).await?;
			if let Some(matches) =
				crate::apps::workspaces::repositories::team_search::search(&mut access, run, &input)
					.await?
			{
				result["card_matches"] = json!(matches);
			}
			Ok(result)
		}
		.await;
		access.lists = lists;
		result
	}
	async fn thread_search_in(
		access: &mut Access,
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
		let mut lease = crate::semantic::service::Lease::Inherited(access);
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
				serde_json::from_value::<aidash_domain::registry::EntityRef>(value.clone())
			})
			.transpose()?;
		if let Some(reference) = &reference {
			aidash_application::generation::embedding::require_reference_policy(
				&mut crate::bootstrap::generation_embedding_authority_scope(
					lease.access().ok_or(Error::Forbidden)?,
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

			attachment: attachment.clone(),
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
		let mut result = if spec.as_ref().is_some_and(|spec| spec.enabled) {
			serde_json::to_value(
				crate::semantic::service::search_in(
					store,
					&mut lease,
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
			use aidash_application::ports::semantic::retrieval::SemanticRetrievalSession;
			let limit = limit.min(8);
			// The same image query, read under the same rules as the Thread
			// search, against this agent version's private Reference Documents.
			let max_bytes = aidash_domain::semantic::indexing::default_max_image_bytes();
			let read = async |lease: &mut crate::semantic::service::Lease<'_>| -> Result<
				Option<aidash_application::ports::semantic::IndexImage>,
			> {
				let mut scope = crate::bootstrap::semantic_retrieval_scope(store, lease);
				Ok(if let Some(attachment) = &attachment {
					if !scope.attachment_seen(attachment).await? {
						return Err(
							aidash_application::semantic::retrieval::attachment_not_seen().into(),
						);
					}
					Some(
						scope
							.query_attachment(run.thread_id, attachment, max_bytes)
							.await?,
					)
				} else {
					None
				})
			};
			let reference = if let Some(content) = read(&mut lease).await? {
				let found = crate::apps::registry::services::knowledge::reference_image_context(
					lease.access().ok_or(Error::Forbidden)?,
					store,
					run,
					aidash_domain::semantic::EmbeddingInput::Image {
						media_type: &content.media_type,
						bytes: &content.bytes,
					},
					limit,
				)
				.await?;
				let current = read(&mut lease).await?.ok_or(Error::Forbidden)?;
				if current.media_type != content.media_type || current.bytes != content.bytes {
					return Err(Error::Conflict(
						"image query changed during retrieval".into(),
					));
				}
				found
			} else {
				crate::apps::registry::services::knowledge::reference_image_context(
					lease.access().ok_or(Error::Forbidden)?,
					store,
					run,
					aidash_domain::semantic::EmbeddingInput::Text(
						input["query"].as_str().unwrap_or_default(),
					),
					limit,
				)
				.await?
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
		store: &Store,
		run: &Run,
		area: &aidash_domain::capabilities::sessions::Area,
		key: &str,
		result: Value,
	) -> Result<Value> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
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
			HomeOutbound::Settled(view) => return self.shaped(store, run, &area, key, view).await,
			HomeOutbound::Ask(ask) => ask,
		};
		// The Home's person is asked outside any transaction of this Node.
		let answer = match ask.home_request {
			None => match home.forward_outbound_request(&ask.prompt, &ask.key).await {
				Ok(request) => HomeAnswer::Asked(request.id),
				Err(error) => return blocked(key, error),
			},
			Some(id) => match home.forward_outbound_read(id).await {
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
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
			let mut scope = crate::bootstrap::approval_scope(Some(store), &mut access);
			scope.run = Some(Box::new(run.clone()));
			let result = home_settle(&mut scope, &metadata, ask.record, answer)
				.await
				.map_err(Error::from);
			access.finish(result).await
		};
		match settled {
			Ok(view) => self.shaped(store, run, &area, key, view).await,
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
		store: &Store,
		run: &Run,
		home: &Home,
		key: &str,
		content: &str,
		paths: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<Option<u64>> {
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
			let outside = rounds.take();
			let attempt = async {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
				let result: Result<_> = async {
					crate::apps::execution::repositories::subnodes::require_writable(
						access.tx.native_mut(),
						run.thread_id,
					)
					.await?;
					let mut scope =
						crate::bootstrap::file_scope(Some(store), &mut access, Some(run));
					scope.outside = outside;
					aidash_application::capabilities::files::snapshot_message_files_once(
						&mut scope,
						&run.metadata(),
						receipt_key,
						&receipt_digest,
						false,
						paths,
					)
					.await
					.map_err(Into::into)
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.settle_outside(&mut rounds, store, run, None, attempt)
				.await
			{
				break attempted;
			}
		};
		let snapshots = attempted?;
		// A cached receipt means the message was already sent.
		let Some(snapshots) = snapshots else {
			return Ok(None);
		};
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
		let receipt = home
			.deliver(
				&format!("message:{key}"),
				&aidash_domain::federation::delivery::Purpose::Message {
					content: content.to_owned(),
					descriptions: attached,
				},
				&snapshots,
			)
			.await
			.map_err(after_effect)?;
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
	pub(crate) async fn message_with_files(
		&self,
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
		message_files::three_phases(&mut message_files::Local {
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
		})
		.await
	}
	pub(crate) async fn copy_thread_attachment(
		&self,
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
		use aidash_domain::registry::rules::validate_path;

		let (attachment_id, key) = attachment_copy_ids(&input)?;
		let remote_attachment = home.download_confirmed_attachment(attachment_id).await?;
		let mut outer = self.access.write().await;
		let was_active = outer.tx.is_active();
		let result = async {
			if !was_active {
				crate::database::authority_change::enter(&store.pool, &outer.identity.tenant).await;
				self.refresh_pod_file_authority(&mut outer, store, run)
					.await?;
			}
			let mut visibility = VisibilityEpoch::begin_for(store, "tool").await?;
			// Placing the Task Pod runs with the lease released; the copy is
			// then checked again under a new fork.
			let mut outside = None;
			let mut rounds = 0;
			loop {
			let access = Access::under_lease(&outer).await?;
			let mut lease = crate::collaboration::access::Lease::from_access(access);
			let result = async {
				let metadata = run.metadata();
				let access = lease.access_mut();
				subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
				if metadata.phase.is_terminal() || run.control != aidash_domain::RunControl::Active
				{
					return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
				}
				let local_input = open_delivered_attachment(access, run.id, attachment_id).await?;
				let source_thread = local_input.unwrap_or(run.thread_id);
				let record = match &remote_attachment {
					Some((record, _)) => {
						if conductor::teams::node_input_admission(access, &metadata).await?.is_none() {
							return Err(Error::Forbidden);
						}
						record.clone()
					}
					None => access
						.tool_thread_record(run.thread_id, source_thread, "attachment", attachment_id)
						.await?,
				};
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
					outside.as_ref(),
					pods::space_refused,
				)
				.await?
				.ok_or_else(|| Error::Conflict("RUNTIME_UNAVAILABLE: no Execution Pod".into()))?;
				use reinhardt::query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
				let message: Uuid = serde_json::from_value(record["message_id"].clone())?;
				let exchange = remote_attachment.is_some() || local_input.is_some() || crate::database::native::query(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("messages"))
						.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
						.and_where(Expr::col("id").eq(Expr::value(message)))
						.and_where(Expr::col("run_id").is_not_null())
						.and_where(Expr::col("idempotency_key").like(format!("{}%:exchange-files",
							aidash_domain::run_input::TEAM_NOTICE_PREFIX)))
						.to_string(PostgresQueryBuilder),
				).fetch_optional(&mut **access.tx).await?.is_some();
				if exchange {
					if pod.runtime.execution_fence().is_none_or(|fence| fence.task_id != run.task_id) {
						return Err(Error::Forbidden);
					}
				} else {
					let space_id =
						Uuid::parse_str(pod.scratch_space_id()).map_err(|_| Error::Forbidden)?;
					let tenant = access.identity.tenant.clone();
					let space = scratch::read(&mut **access.tx, &tenant, space_id)
						.await?
						.ok_or(Error::Forbidden)?;
					let Some(readers) = scratch::copy_audience(access, &space).await? else {
						return Ok(copy_would_disclose());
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
							.tool_thread_record(
								run.thread_id,
								run.thread_id,
								"attachment",
								attachment_id,
							)
							.await;
						drop(reader);
						access.audit = audit;
						match readable {
							Ok(_) => {}
							Err(Error::NotFound(_) | Error::Forbidden | Error::ForbiddenBecause(_)) => {
								return Ok(copy_would_disclose());
							}
							Err(error) => return Err(error),
						}
					}
				}
				let path = match input["path"].as_str() {
					Some(path) => path.to_owned(),
					None => {
						let filename =
							record["attachment"]["filename"].as_str().ok_or_else(|| {
								Error::Invalid("attachment filename is required".into())
							})?;
						validate_path(filename)?;
						format!("threads/{}/{filename}", run.thread_id)
					}
				};
				if exchange && !path.starts_with(&format!("threads/{}/", run.thread_id)) {
					return Err(Error::Invalid("Import team files below the receiving Task Layer's Thread directory.".into()));
				}
				validate_path(&path)?;
				let digest = crate::registry::digest(&json!([
					"attachment_copy",
					run.id,
					attachment_id,
					path,
					record["sha256"]
				]));
				if let Some(cached) = sessions::cached(access, key, &digest).await? {
					return Ok(cached);
				}
				let tenant = access.identity.tenant.clone();
				crate::apps::execution::repositories::operations::pods::require_app_writable_storage(
					store,
					&tenant,
					run.task_id,
				)
				.await?;
				let (media_type, content) = match &remote_attachment {
					Some((_, content)) => (
						serde_json::from_value::<String>(record["attachment"]["media_type"].clone())?,
						content.clone(),
					),
					None => {
						let (attachment, content) = aidash_application::threads::channels::download(
							&mut crate::bootstrap::channel_scope(store, &mut lease),
							source_thread,
							attachment_id,
						)
						.await?;
						(attachment.media_type, content)
					}
				};
				let size = files::write(&pod, &run.id.to_string(), &path, &content, None).await?;
				let value = json!({
					"status":"completed", "location":if exchange {"task_layer"} else {"scratch"}, "path":path, "size":size,
					"digest":record["sha256"], "media_type":media_type,
					"source":{"message_id":record["message_id"],"attachment_id":attachment_id},
				});
				sessions::cache(lease.access_mut(), key, &digest, &value).await?;
				Ok(value)
			}
			.await;
			match lease.finish(result).await {
				Err(Error::OutsideTransaction(work)) if rounds < OUTSIDE_ROUNDS => {
					rounds += 1;
					drop(visibility);
					let (done, epoch) = self
						.outside_lease(&mut outer, store, run, None, work)
						.await?;
					visibility = epoch;
					outside = Some(done);
				}
				result => break result,
			}
			}
		}
		.await;
		if !was_active && outer.tx.is_active() {
			outer.suspend().await?;
		}
		result
	}

	/// The scope of every transaction this authority's Run opens.
	pub(crate) async fn tenancy(&self) -> Result<aidash_application::tenancy::TenancyScope> {
		self.access.read().await.tenancy()
	}
	/// Concurrent core tool calls of one Run share the outer authority lease.
	/// Each call runs in its own inner transaction while the outer transaction
	/// keeps the authorization locks, so revocation waits until every concurrent
	/// call ends. Exclusive users take the write lock. A `shared_read` call
	/// loads its Working Area with a shared row lock so batched reads overlap.
	pub async fn core_tool(
		&self,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
		shared_read: bool,
	) -> Result<Value> {
		if matches!(name, "skill_list" | "skill_load" | "skill_read") {
			let outer = self.access.write().await;
			let mut access = Access::under_lease(&outer).await?;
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
			return self.live_preview_tool(store, run, name, input).await;
		}
		use crate::capabilities::service::Invocation;
		if aidash_domain::tool::concurrency::pod_file_call(name, &input) {
			return match self.pod_file_tool(store, run, name, input, key).await {
				Ok(result) => Ok(result),
				Err(Error::Forbidden | Error::ForbiddenBecause(_)) => blocked(
					key,
					scratch_access_denied(run.id, "the Run lacks authority for this Scratch tool")
						.into(),
				),
				Err(error) => blocked(key, error),
			};
		}
		let outer = self.access.read().await;
		let prepared = Self::prepare_core_tool(
			&outer,
			store,
			run,
			name,
			input.clone(),
			key,
			shared_read,
			None,
		)
		.await;
		match prepared {
			Ok(Invocation::Outside(work)) => {
				let revision = outer.snapshot.revision;
				drop(outer);
				let mut outer = self.access.write().await;
				if outer.snapshot.revision != revision {
					return Err(Error::Forbidden);
				}
				let result = async {
					let mut work = work;
					for _ in 0..OUTSIDE_ROUNDS {
						let (drawn, _visibility) = self
							.without_pod_file_authority(
								&mut outer,
								store,
								run,
								|| {
									Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::PolicyDenied,
									)
								},
								async { work.execute(store).await.map_err(Into::into) },
							)
							.await?;
						Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
						match Self::prepare_core_tool(
							&outer,
							store,
							run,
							name,
							input.clone(),
							key,
							shared_read,
							Some(drawn),
						)
						.await?
						{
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
				result.or_else(|error| blocked(key, error))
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
		store: &Store,
		run: &Run,
		input: Value,
	) -> Result<Value> {
		use crate::apps::execution::repositories::scope_egress::post_web_traffic;
		use crate::apps::identity::repositories::{budgets, catalog_approvals};
		use aidash_application::egress::Direction;
		use aidash_domain::tool::preinstalled::{WEB_REQUEST_OPERATION, web_request_effect};
		use futures_util::TryFutureExt as _;
		use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
		if !run.is_local(store.deployment.as_str()) {
			return Err(Error::Forbidden);
		}
		let arguments: aidash_application::web_request::Input =
			serde_json::from_value(input.clone())?;
		let mut outer = self.access.write().await;
		let tenant = outer.identity.tenant.clone();
		outer.suspend().await?;
		drop(outer);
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
		let mut outer = self.access.write().await;
		self.refresh_pod_file_authority(&mut outer, store, run)
			.await?;
		Self::remember_file_catalog(&mut outer, run, Some(WEB_REQUEST_OPERATION)).await?;
		let mut access = Access::under_lease(&outer).await?;
		let admitted = async {
			let area = Self::admit_web_request(store, &mut access, run, input.clone()).await?;
			let snapshot = run
				.context
				.binding_snapshot
				.as_ref()
				.ok_or(Error::Forbidden)?;
			if web_request_effect(&arguments.method) != aidash_domain::tool::ToolEffect::ReadOnly {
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
			let (gate, _) = budgets::gate(access.tx.as_mut(), run.id, chrono::Utc::now()).await?;
			budgets::admit(gate)?;
			let free_bytes = store.capabilities.free_bytes(&mut access).await?;
			Ok((area, free_bytes))
		}
		.await;
		let (area, free_bytes) = access.finish(admitted).await?;
		outer.suspend().await?;
		drop(outer);
		let tenant_name = tenant.as_str();
		let run_id = run.id;
		let mut response = aidash_integrations::web_request::send(
			&arguments.method,
			&arguments.url,
			arguments.body,
			|previous, total| {
				post_web_traffic(store, tenant_name, run_id, Direction::Sent, previous, total)
					.err_into()
			},
		)
		.await?;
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
				bytes = bytes
					.checked_add(chunk.len() as u64)
					.ok_or(Error::Forbidden)?;
				if bytes - charged >= aidash_integrations::egress::BATCH_BYTES {
					let previous = std::mem::replace(&mut charged, bytes);
					post_web_traffic(store, &tenant, run.id, Direction::Received, previous, bytes)
						.await?;
				}
				if let Some(free) = free_bytes
					&& bytes > free
				{
					return Err(Error::Conflict(
						"Web request response exceeds the Tenant's remaining storage".into(),
					));
				}
				body.write_all(&chunk).await?;
			}
			Ok(())
		}
		.await;
		if bytes > charged {
			post_web_traffic(store, &tenant, run.id, Direction::Received, charged, bytes).await?;
		}
		download?;
		drop(slot);
		body.rewind().await?;
		let preview_bytes = crate::apps::execution::repositories::files::run_read_bytes(Some(run));
		let mut preview = Vec::new();
		(&mut body)
			.take(preview_bytes as u64)
			.read_to_end(&mut preview)
			.await?;
		let text = preview_utf8_prefix(preview, bytes > preview_bytes as u64);
		body.rewind().await?;
		let mut outer = self.access.write().await;
		self.refresh_pod_file_authority(&mut outer, store, run)
			.await?;
		Self::remember_file_catalog(&mut outer, run, Some(WEB_REQUEST_OPERATION)).await?;
		let mut access = Access::under_lease(&outer).await?;
		let published = async {
			let current = Self::admit_web_request(store, &mut access, run, input).await?;
			if current.id != area.id {
				return Err(Error::Conflict("Web request output area changed".into()));
			}
			let mut pending = store
				.capabilities
				.begin_object(&mut access, Some(area.id), "network_output", bytes)
				.await?;
			let mut buffer = vec![0; 64 * 1024];
			loop {
				let read = body.read(&mut buffer).await?;
				if read == 0 {
					break;
				}
				pending.write_block(&buffer[..read]).await?;
			}
			let (file_id, digest) = pending.finish(&mut access, None).await?;
			Ok(
				json!({"http_status":status,"origin":final_origin,"content_type":media_type,
				"text":text,"body_in_file":bytes > preview_bytes as u64 || text.is_none(),
				"body":{"area_id":area.id,"file_id":file_id,"digest":digest,"bytes":bytes}}),
			)
		}
		.await;
		access.finish(published).await
	}

	pub(crate) async fn external_agent_findings(
		&self,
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

		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			let task = goals::task(access.tx.as_mut(), run.task_id, false).await?;
			if task.thread_id != run.thread_id
				|| ExternalAgentFindingsRequest::from_requirements(&task.requirements)?
					!= Some(target)
			{
				return Err(Error::Forbidden);
			}
			let mut report = findings_source(&mut access, run.thread_id, target).await?;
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
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
							aidash_application::Error::Forbidden
							| aidash_application::Error::ForbiddenBecause(_)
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
		run: &Run,
		request: &aidash_domain::deliverable::Correction,
		observed: &Value,
	) -> Result<()> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
				return Err(Error::Forbidden);
			}
			Ok(())
		}
		.await;
		access.finish(result).await
	}

	pub(crate) async fn external_agent(
		&self,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		use aidash_domain::external_agent::{POLL, TOOL};
		if !run.is_local(store.deployment.as_str()) || !matches!(name, TOOL | POLL) {
			return Err(Error::Forbidden);
		}
		// A Scratch material is snapshotted from the Task Pod, placed with this
		// lease released (ADR 0255 §4).
		let mut rounds = OutsideRounds::default();
		let attempted = loop {
			let outside = rounds.take();
			let attempt = async {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
				let result = async {
					crate::apps::execution::repositories::subnodes::require_writable(
						access.tx.native_mut(),
						run.thread_id,
					)
					.await?;
					let mut area = crate::capabilities::sessions::for_run(&mut access, run).await?;
					use crate::apps::execution::repositories::operations;
					if name == POLL {
						let id = serde_json::from_value(input["operation_id"].clone())?;
						let operation = operations::get(&mut access, id).await?;
						if operation.run_id != run.id
							|| operation.area_id != area.id
							|| operation.kind != TOOL
							|| operation.principal != access.identity.subject
						{
							return Err(Error::Forbidden);
						}
						return Ok(aidash_application::external_agent::view(
							id,
							&operation.state,
							&operation.result,
						));
					}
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
					let profile = aidash_domain::registry::rules::digest(&json!([
						"external-agent-profile",
						store.deployment.as_str(),
						access.identity.tenant,
						access.identity.subject,
					]));
					Ok(aidash_application::external_agent::admit(
						&mut crate::bootstrap::operation_admission_scope(
							store,
							&mut access,
							run,
							&mut area,
							outside.clone(),
						),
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
				.settle_outside(&mut rounds, store, run, Some(name), attempt)
				.await
			{
				break attempted;
			}
		};
		attempted
	}

	pub(crate) async fn external_agent_seat_attempt_context(
		&self,
		run: &Run,
		task: &Task,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatAttemptContext> {
		let mut access = self.access.write().await;
		let has_correction_request =
			aidash_domain::deliverable::CorrectionRequest::from_requirements(&task.requirements)?
				.is_some();
		let item_task: Option<Uuid> = crate::database::native::query_scalar::<Option<Uuid>>(
			&reinhardt::query::Query::select()
				.column(reinhardt::query::Alias::new("work_queue_item_task_id"))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(task.id)),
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
							reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(id)),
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

	pub(crate) async fn external_agent_seat_work(
		&self,
		run: &Run,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatWork> {
		let mut access = Access::under_lease(&*self.access.read().await).await?;
		let result = conductor::teams::seat_work(&mut access, run).await;
		access.finish(result).await
	}

	/// Deliver a seat's answer through the same path as a Participant's `work_return`.
	pub(crate) async fn external_agent_seat_return(
		&self,
		f: &Federation,
		run: &Run,
		answer: aidash_application::ports::execution::ExternalAgentSeatReturn,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatReturned> {
		use aidash_application::ports::execution::ExternalAgentSeatReturned as Returned;
		if !run.context.is_external_agent_seat() {
			return Err(Error::Forbidden);
		}
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
				.conduct(f, run, "work_return", with_files, &answer.idempotency_key)
				.await
			{
				// This receiver takes no files. The answer still has to arrive.
				Err(Error::Refused(_) | Error::Invalid(_)) => {}
				other => delivered = Some(other?),
			}
		}
		let output = match delivered {
			Some(output) => output,
			None => {
				let key = format!("{}:text", answer.idempotency_key);
				match self.conduct(f, run, "work_return", input, &key).await {
					Err(Error::Refused(_)) => return Ok(Returned::Refused),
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
		store: &Store,
		run: &Run,
		request: aidash_application::ports::execution::ExternalAgentSeatJobRequest,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatJobStatus> {
		// A worker that stopped after the admission finds the same job. Its files are
		// not read again: they may have changed since, and the job has its own copy.
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
			return self.poll_external_agent_seat_job(run, operation).await;
		}
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
			let mut outer = self.access.write().await;
			let pod = self
				.task_pod(store, &mut outer, run)
				.await?
				.ok_or_else(|| Error::Conflict("Scratch Space is unavailable".into()))?;
			let (listed, _visibility) = self
				.without_pod_file_authority(
					&mut outer,
					store,
					run,
					|| Error::Forbidden,
					external_agent_materials::scratch_files(&pod, &roots),
				)
				.await?;
			crate::apps::execution::repositories::operations::pods::recheck_attachment_space(
				store,
				&mut outer,
				&run.metadata(),
				&pod,
			)
			.await?;
			Self::remember_file_catalog(&mut outer, run, None).await?;
			listed
		};
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
		run: &Run,
		operation_id: Uuid,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatJobStatus> {
		let mut access = Access::under_lease(&*self.access.read().await).await?;
		let result: Result<_> = async {
			use crate::apps::execution::repositories::operations;
			let area = crate::capabilities::sessions::for_run(&mut access, run).await?;
			let operation = operations::get(&mut access, operation_id).await?;
			if operation.run_id != run.id
				|| operation.area_id != area.id
				|| operation.kind != aidash_domain::external_agent::TOOL
				|| operation.principal != access.identity.subject
			{
				return Err(Error::Forbidden);
			}
			let seat = run.context.external_agent_seat().ok_or(Error::Forbidden)?;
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
		store: &Store,
		run: &Run,
		operation_id: Uuid,
		signal: &aidash_domain::external_agent::ExternalAgentSignal,
		needs_reconciliation: bool,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldOutcome> {
		use crate::apps::execution::repositories::external_agent_profiles as profiles;
		use aidash_application::ports::execution::ExternalAgentSeatHoldOutcome;
		use aidash_domain::external_agent::ExternalAgentSignal;

		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
		store: &Store,
		run: &Run,
		request_id: Uuid,
	) -> Result<bool> {
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
		run: &Run,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldState> {
		let mut access = Access::under_lease(&*self.access.read().await).await?;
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
		store: &'a Store,
		run: &'a Run,
		name: &'a str,
		input: Value,
		key: &'a str,
	) -> futures_util::future::BoxFuture<'a, Result<Value>> {
		Box::pin(async move {
			if !run.is_local(store.deployment.as_str()) {
				return Err(Error::Forbidden);
			}
			let mut outer = self.access.write().await;
			let was_active = outer.tx.is_active();
			if !was_active {
				self.refresh_pod_file_authority(&mut outer, store, run)
					.await?;
			}
			let result = if name == "file_read" && input["representation"] == "page_image" {
				use crate::apps::drives::tools::{Read, read};
				// An absent file, a rejected request or a cache hit uses the
				// uninterrupted step lease. Only the private draw needs a gap.
				async {
					if !was_active {
						Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
					}
					let mut access = Access::under_lease(&outer).await?;
					let prepared = read(store, &mut access, run, input.clone(), None).await;
					let (entry, plan) = match access.finish(prepared).await? {
						Read::Ready(value) => return Ok(value),
						Read::Draw { entry, plan } => (entry, plan),
					};
					let (drawn, _visibility) = self
						.without_pod_file_authority(
							&mut outer,
							store,
							run,
							|| {
								Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::PolicyDenied,
								)
							},
							async { plan.execute(store).await.map_err(Into::into) },
						)
						.await?;
					Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
					let mut access = Access::under_lease(&outer).await?;
					let settled = read(store, &mut access, run, input, Some((entry, drawn)))
						.await
						.and_then(Read::ready);
					access.finish(settled).await
				}
				.await
			} else if name == "drive_publish" {
				let identity = outer.identity.clone();
				outer.suspend().await?;
				let fresh = access_for_run(store, &run.metadata(), false)
					.await?
					.ok_or(Error::Forbidden)?;
				if fresh.identity.subject != identity.subject
					|| fresh.identity.tenant != identity.tenant
				{
					return Err(Error::Forbidden);
				}
				crate::apps::drives::tools::invoke(store, fresh, run, name, input, key).await
			} else if name == "drive_copy" {
				// The copy places the Task Pod with this lease released and
				// copies into what that placed (ADR 0255 §4).
				let mut placed = None;
				let mut rounds = 0;
				loop {
					let access = Access::under_lease(&outer).await?;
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
							let (done, _visibility) = self
								.outside_lease(&mut outer, store, run, Some(name), work)
								.await?;
							placed = Some(done);
						}
						result => break result,
					}
				}
			} else {
				let access = Access::under_lease(&outer).await?;
				crate::apps::drives::tools::invoke(store, access, run, name, input, key).await
			};
			if was_active && !outer.tx.is_active() {
				self.refresh_pod_file_authority(&mut outer, store, run)
					.await?;
			} else if !was_active && outer.tx.is_active() {
				outer.suspend().await?;
			}
			result.or_else(|error| match error {
				Error::Forbidden | Error::ForbiddenBecause(_) => {
					Ok(crate::apps::drives::tools::refused(key, name))
				}
				error => blocked(key, error),
			})
		})
	}

	fn core_tool_wire(result: aidash_domain::capabilities::files::Envelope) -> Result<Value> {
		Ok(serde_json::to_value(
			crate::capabilities::service::envelope(result)?,
		)?)
	}

	#[allow(clippy::too_many_arguments)]
	async fn prepare_core_tool(
		outer: &Access,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
		shared_read: bool,
		drawn: Option<crate::capabilities::service::Drawn>,
	) -> Result<crate::capabilities::service::Invocation> {
		let mut access = Access::under_lease(outer).await?;
		access.shared_area = shared_read;
		let result = async {
			crate::apps::execution::repositories::subnodes::require_writable(
				access.tx.native_mut(),
				run.thread_id,
			)
			.await?;
			crate::capabilities::service::invoke(store, &mut access, run, name, input, key, drawn)
				.await
		}
		.await;
		access.finish(result).await
	}

	async fn refresh_pod_file_authority(
		&self,
		outer: &mut Access,
		store: &Store,
		run: &Run,
	) -> Result<()> {
		if let Some(remote) = &self.remote {
			let (fresh, _) = super::peer::admission::worker_lease(remote, &run.metadata())
				.await?
				.ok_or(Error::Forbidden)?;
			*outer = fresh;
			return Ok(());
		}
		let result = refresh_access_for_run(outer, store, run).await;
		if result.is_err() {
			outer.discard_failed_execution_refresh().await;
		}
		result
	}

	/// A refreshed outer lease must remember the current Catalog entries before
	/// its inner tool transaction may use them.
	async fn remember_file_catalog(
		outer: &mut Access,
		run: &Run,
		tool: Option<&str>,
	) -> Result<()> {
		catalog::entry(
			outer,
			&EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			"agent.execute",
		)
		.await?;
		if let Some(tool) = tool {
			let binding = run
				.context
				.binding_snapshot
				.as_deref()
				.ok_or(Error::Forbidden)?
				.operation(tool)?;
			catalog::entry(outer, &binding.identity.local(), "registry.read").await?;
		}
		Ok(())
	}

	/// The Task Pod of `run`, reached through the lease `outer` this authority
	/// holds: placed with the lease released (ADR 0255 §4) and checked again
	/// under the lease refreshed as a Pod file call's return refreshes it,
	/// which must keep its identity and policy revision.
	pub(crate) async fn task_pod(
		&self,
		store: &Store,
		outer: &mut Access,
		run: &Run,
	) -> Result<Option<aidash_application::ports::capabilities::pod_operations::PodContext>> {
		use crate::apps::execution::repositories::operations::pods;
		let identity = outer.identity.clone();
		let subjects = outer.subjects.clone();
		let policy_revision = outer.snapshot.revision;
		let placer = pods::Placer::Worker;
		let metadata = run.metadata();
		pods::tool_context_rejoining(
			store,
			outer,
			&metadata,
			placer,
			async |outer: &mut Access| {
				self.refresh_pod_file_authority(outer, store, run)
					.await
					.map_err(authority_gone_after_effect)?;
				if outer.identity.tenant != identity.tenant
					|| outer.identity.credential_id != identity.credential_id
					|| outer.identity.subject != identity.subject
					|| outer.subjects != subjects
					|| outer.snapshot.revision != policy_revision
				{
					return Err(authority_gone_after_effect(Error::Forbidden).into());
				}
				Self::remember_file_catalog(outer, run, None)
					.await
					.map_err(Into::into)
			},
		)
		.await
		.map_err(Into::into)
	}

	/// Run work a forked authority handed back (ADR 0255 §4) with this Run's
	/// lease released, as a Pod file call runs the Runner: the lease is then
	/// refreshed, must keep its identity and policy revision, and remembers
	/// the Catalog entries of `tool`'s Agent and operation again.
	async fn outside_lease(
		&self,
		outer: &mut Access,
		store: &Store,
		run: &Run,
		tool: Option<&str>,
		work: crate::error::HandedBack,
	) -> Result<(OutsideDone, VisibilityEpoch)> {
		let drawn = self
			.without_pod_file_authority(
				outer,
				store,
				run,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async move { work.into_work().run(store).await.map_err(Into::into) },
			)
			.await?;
		Self::remember_file_catalog(outer, run, tool).await?;
		Ok(drawn)
	}

	/// Take the result of an attempt that forked this Run's lease to reach
	/// its Task Pod or saved trees. Work it handed back to run outside every
	/// transaction (ADR 0255 §4) runs with the lease released, and the caller
	/// makes the attempt again with what that drew; any other result ends
	/// the attempts.
	pub(crate) async fn settle_outside<T>(
		&self,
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
				let mut outer = self.access.write().await;
				match self.outside_lease(&mut outer, store, run, tool, work).await {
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

	/// Restore current execution authority on both Runner outcomes.
	pub(crate) async fn without_pod_file_authority<T>(
		&self,
		outer: &mut Access,
		store: &Store,
		run: &Run,
		policy_changed: impl FnOnce() -> Error,
		wait: impl std::future::Future<Output = aidash_application::Result<T>>,
	) -> Result<(T, VisibilityEpoch)> {
		let identity = outer.identity.clone();
		let subjects = outer.subjects.clone();
		let policy_revision = outer.snapshot.revision;
		outer.suspend().await?;
		let result = wait.await;
		// Settlement rechecks already-admitted work (ADR 0121).
		let visibility = VisibilityEpoch::begin_for(store, "tool")
			.await
			.map_err(after_effect)?;
		self.refresh_pod_file_authority(outer, store, run)
			.await
			.map_err(authority_gone_after_effect)?;
		if outer.identity.tenant != identity.tenant
			|| outer.identity.credential_id != identity.credential_id
			|| outer.identity.subject != identity.subject
			|| outer.subjects != subjects
		{
			return Err(authority_gone_after_effect(Error::Forbidden));
		}
		if outer.snapshot.revision != policy_revision {
			return Err(policy_changed());
		}
		Ok((result?, visibility))
	}

	async fn pod_file_tool(
		&self,
		store: &Store,
		run: &Run,
		name: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		use crate::apps::execution::repositories::{operations::remote_tools, subnodes};
		use crate::capabilities::service::Invocation;
		let mut outer = self.access.write().await;
		// The harness can carry an active authority lease into preparation.
		// Settlement restores authority after the Runner call.
		let was_active = outer.tx.is_active();
		let result = async {
			if !was_active {
				crate::database::authority_change::enter(&store.pool, &outer.identity.tenant).await;
			}
			let mut visibility = VisibilityEpoch::begin_for(store, "tool").await?;
			if !was_active {
				self.refresh_pod_file_authority(&mut outer, store, run)
					.await?;
				Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
			}
			// Placing the Task Pod, or reading a saved tree, runs with the
			// authority released; the call is then prepared again with it.
			let mut drawn = None;
			let mut rounds = 0;
			let request = loop {
				match Self::prepare_core_tool(
					&outer,
					store,
					run,
					name,
					input.clone(),
					key,
					false,
					drawn.take(),
				)
				.await?
				{
					Invocation::Complete(result) => return Ok(json!(result)),
					Invocation::Pod(request) => break request,
					Invocation::Outside(work) if rounds < OUTSIDE_ROUNDS => {
						rounds += 1;
						drop(visibility);
						let (done, epoch) = self
							.without_pod_file_authority(
								&mut outer,
								store,
								run,
								|| scratch_policy_changed(run.id, name).into(),
								async { work.execute(store).await.map_err(Into::into) },
							)
							.await?;
						visibility = epoch;
						Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
						drawn = Some(done);
					}
					Invocation::Outside(_) => return Err(Error::Conflict("FILE_CHANGED".into())),
				}
			};
			let metadata = run.metadata();
			drop(visibility);
			let (completed, _visibility) = self
				.without_pod_file_authority(
					&mut outer,
					store,
					run,
					|| scratch_policy_changed(run.id, name).into(),
					request.execute(&metadata),
				)
				.await?;
			Self::remember_file_catalog(&mut outer, run, Some(name)).await?;
			let mut access = Access::under_lease(&outer).await?;
			let result = async {
				subnodes::require_writable(access.tx.native_mut(), run.thread_id).await?;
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
		if !was_active && outer.tx.is_active() {
			outer.suspend().await?;
		}
		result
	}

	/// Start or stop the Run's Live preview. A start waits up to 120 seconds for
	/// the Pod's port, so it never holds an authority transaction across that
	/// wait: the row is committed, the Runner is dispatched, and a second
	/// transaction records the answer (ADR 0070).
	async fn live_preview_tool(
		&self,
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
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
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
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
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
			if previews::terminate(store, &stopped).await.unwrap_or(false) {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
				let result = previews::settle(store, &mut access, run, domain, previous.id).await;
				access.finish(result).await?;
			}
			return Ok(json!({"stopped": true, "live_preview": previous}));
		}
		let input = {
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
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
		self.live_preview_start(store, run, input).await
	}

	/// Start the Run's Live preview from a request that passed admission. Once
	/// the Run's Subnode has ended neither the row nor the dispatch is written.
	async fn live_preview_start(
		&self,
		store: &Store,
		run: &Run,
		input: aidash_application::preview::live::Start,
	) -> Result<Value> {
		use crate::apps::execution::repositories::live_previews as previews;
		use aidash_domain::preview::live::StopReason;
		let domain = store.preview_domain.clone();
		if let Some(port) = store.preview_pod_port
			&& input.port != port
		{
			return Err(Error::Conflict(format!(
				"PREVIEW_PORT_NOT_ALLOWED: this Deployment admits Live previews on port {port}"
			)));
		}
		// Starting another replaces the Run's Live preview before a new row exists.
		let previous = {
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
			let result = previews::status(store, &mut access, run, domain.clone()).await;
			access.finish(result).await?
		};
		if let Some(previous) = previous
			&& !previous.state.is_stopped()
		{
			let replaced = {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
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
			if previews::terminate(store, &replaced).await.unwrap_or(false) {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
				let result =
					previews::settle(store, &mut access, run, domain.clone(), replaced.id).await;
				access.finish(result).await?;
			}
		}
		let preview_tenant = self.access.read().await.identity.tenant.clone();
		crate::apps::execution::repositories::operations::pods::require_app_writable_storage(
			store,
			&preview_tenant,
			run.task_id,
		)
		.await?;
		let pending = {
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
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
			access.finish(result).await?
		};
		let mut refused = false;
		let mut rounds = OutsideRounds::default();
		let attempted = loop {
			let outside = rounds.take();
			let attempt = async {
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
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
						outside.as_ref(),
						pods::space_refused,
					)
					.await?
					.ok_or_else(|| {
						Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into())
					})?;
					let directory = pods::working_directory(&mut access, &metadata).await?;
					Ok((pod, directory))
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = self
				.settle_outside(&mut rounds, store, run, Some("live_preview_start"), attempt)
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
			let outer = self.access.read().await;
			let mut access = Access::under_lease(&outer).await?;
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
			drop(outer);
			if started.status.state.is_stopped() {
				// Admission was refused before any dispatch, so no Pod can exist.
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
				let result =
					previews::settle(store, &mut access, run, domain.clone(), pending.id).await;
				access.finish(result).await?;
			}
		}
		let (pod, working_directory) = accepted?;
		let dispatched = match aidash_application::capabilities::pod::previews::start(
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
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
		drop(outer);
		if started.status.state.is_stopped() {
			let confirmed = match previews::terminate(store, &pending).await {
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
				let outer = self.access.read().await;
				let mut access = Access::under_lease(&outer).await?;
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
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::ToolCallRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		let outer = self.access.write().await;
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			if crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
				access.tx.as_mut(),
				run.id,
			)
			.await?
			{
				// The Home's person answers only the creating Run's own requests (ADR 0110).
				return Err(Error::Refused(
					"a Subnode member of a Run started by a Remote Grant cannot ask a person"
						.into(),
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
		store: &Store,
		run: &Run,
		request: aidash_application::capabilities::approvals::SamplingApprovalRequest,
	) -> Result<aidash_application::capabilities::approvals::ToolCallApproval> {
		let outer = self.access.write().await;
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			if crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
				access.tx.as_mut(),
				run.id,
			)
			.await?
			{
				// The Home's person answers only the creating Run's own requests (ADR 0110).
				return Err(Error::Refused(
					"a Subnode member of a Run started by a Remote Grant cannot ask a person"
						.into(),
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
		store: &Store,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			let access = &mut access;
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
		store: &Store,
		run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
	pub async fn auto_judging(&self, store: &Store, run: &Run) -> Result<bool> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
	pub async fn answer_deadline(&self, store: &Store, run: &Run) -> Result<Option<i64>> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			let access = &mut access;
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
		store: &Store,
		run: &Run,
		approval: Uuid,
	) -> Result<Option<aidash_application::capabilities::approvals::JudgeRequest>> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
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
		store: &Store,
		run: &Run,
		approval: Uuid,
		settlement: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		let outer = self.access.write().await;
		let mut access = Access::under_lease(&outer).await?;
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
		store: &Store,
		run: &Run,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		let mut access = access_for_run(store, &run.metadata(), true)
			.await?
			.ok_or(Error::Forbidden)?;
		let result = async {
			memory_run_check(&mut access, &run.metadata()).await?;
			access
				.ensure_thread_writable(run.thread_id, "memory.write")
				.await?;
			crate::apps::knowledge::services::memory_edit::local(store, &mut access, run, edit)
				.await
		}
		.await;
		access.finish(result).await
	}
	pub async fn memory_mutate(
		&self,
		store: &Store,
		run: &Run,
		key: &str,
		changes: &[aidash_domain::memory::Change],
	) -> Result<Vec<aidash_domain::memory::Unit>> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let mut access = access_for_run(store, &run.metadata(), true)
				.await?
				.ok_or(Error::Forbidden)?;
			memory_run_check(&mut access, &run.metadata()).await?;
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			let result =
				crate::semantic::native_memory::run_mutate(store, &mut lease, run, key, changes)
					.await;
			lease.finish(result).await
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}
	pub async fn memory_recall(
		&self,
		store: &Store,
		run: &Run,
		key: &str,
		query: aidash_domain::memory::RecallQuery,
		reflect: bool,
	) -> Result<(
		crate::semantic::native_memory::Outcome,
		Vec<aidash_domain::unconfirmed::Unconfirmed>,
	)> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let mut access = access_for_run(store, &run.metadata(), true)
				.await?
				.ok_or(Error::Forbidden)?;
			memory_run_check(&mut access, &run.metadata()).await?;
			if crate::apps::knowledge::services::memory_lookup::lookup_disabled(
				&mut **access.tx,
				&access.identity.tenant,
				run.context.binding_snapshot.as_deref(),
			)
			.await?
			{
				return Err(Error::Forbidden);
			}
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			lease.lists();
			let result = crate::semantic::native_memory::run_recall(
				store, &mut lease, run, key, query, reflect,
			)
			.await;
			let left_out = lease.take_unconfirmed().into_entries();
			lease
				.finish(result)
				.await
				.map(|outcome| (outcome, left_out))
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn memory_query(
		&self,
		store: &Store,
		run: &Run,
		key: &str,
		query: aidash_domain::memory::SourceQuery,
		mode: aidash_application::memory::SourceQueryMode,
	) -> Result<(
		serde_json::Value,
		Vec<aidash_domain::unconfirmed::Unconfirmed>,
	)> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let mut access = access_for_run(store, &run.metadata(), true)
				.await?
				.ok_or(Error::Forbidden)?;
			memory_run_check(&mut access, &run.metadata()).await?;
			let tenant = access.identity.tenant.clone();
			if crate::apps::knowledge::services::memory_lookup::lookup_disabled(
				&mut **access.tx,
				&tenant,
				run.context.binding_snapshot.as_deref(),
			)
			.await?
			{
				return Err(Error::Forbidden);
			}
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			lease.lists();
			let result = crate::semantic::native_memory::run_source_query(
				store, &mut lease, run, key, query, mode,
			)
			.await;
			let left_out = lease.take_unconfirmed().into_entries();
			lease
				.finish(result)
				.await
				.map(|outcome| (outcome, left_out))
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn memory_hydrate(
		&self,
		store: &Store,
		run: &Run,
		sources: &[aidash_domain::memory::Evidence],
	) -> Result<serde_json::Value> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let mut access = access_for_run(store, &run.metadata(), true)
				.await?
				.ok_or(Error::Forbidden)?;
			memory_run_check(&mut access, &run.metadata()).await?;
			if crate::apps::knowledge::services::memory_lookup::lookup_disabled(
				&mut **access.tx,
				&access.identity.tenant,
				run.context.binding_snapshot.as_deref(),
			)
			.await?
			{
				return Ok(serde_json::json!({"status": "disabled"}));
			}
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			let result =
				crate::semantic::native_memory::run_hydrate(store, &mut lease, run, sources).await;
			lease.finish(result).await
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn memory_start_l0(
		&self,
		store: &Store,
		run: &Run,
		task: &aidash_domain::Task,
	) -> Result<Option<aidash_application::ports::execution::StartMemory>> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result =
			crate::apps::knowledge::services::memory_lookup::l0::start_l0(store, run, task).await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn memory_hydrate_l0(
		&self,
		store: &Store,
		run: &Run,
		documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<serde_json::Value> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result =
			crate::apps::knowledge::services::memory_lookup::l0::hydrate_l0(store, run, documents)
				.await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn memory_deletion_notices(
		&self,
		store: &Store,
		run: &Run,
	) -> Result<Vec<aidash_domain::memory::DeletionNotice>> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let Some(access) = access_for_run(store, &run.metadata(), true).await? else {
				return Ok(Vec::new());
			};
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			let result =
				crate::apps::knowledge::repositories::deletion_marks::notices(&mut lease, run.id)
					.await;
			lease.finish(result).await
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}

	#[allow(dead_code)] // Retained for PR 14 Hindsight retirement; active startup uses L0.
	pub async fn memory_start_recall(
		&self,
		store: &Store,
		run: &Run,
		query: aidash_domain::memory::RecallQuery,
	) -> Result<crate::semantic::native_memory::Outcome> {
		let mut outer = self.access.write().await;
		if outer.tx.is_active() {
			outer.suspend().await?;
		}
		let result = async {
			let mut access = access_for_run(store, &run.metadata(), true)
				.await?
				.ok_or(Error::Forbidden)?;
			memory_run_check(&mut access, &run.metadata()).await?;
			let mut lease = crate::semantic::service::Lease::Scoped(Box::new(access));
			let result =
				crate::semantic::native_memory::run_start_recall(store, &mut lease, run, query)
					.await;
			lease.finish(result).await
		}
		.await;
		restore_outer(&mut outer, store, run, result).await
	}

	pub async fn assign(
		&self,
		f: &Federation,
		run: &Run,
		task: Uuid,
		policy: &str,
		reason: &str,
		draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<crate::generation::Assignment> {
		let mut lease = self.access.write().await;
		// Read potential references under the outer lease before opening the mutation transaction.
		catalog::list_in(&mut lease, &Search::default()).await?;
		let mut access = Access::under_lease(&lease).await?;
		let target = lease.delegation_task_read(task, &run.metadata()).await?;
		if target.thread_id == run.thread_id && target.task_model.is_none() {
			let model = run
				.context
				.binding_snapshot
				.as_deref()
				.map(|s| s.inherited_model())
				.transpose()?;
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

	pub(crate) async fn create_subnode(
		&self,
		f: &Federation,
		run: &Run,
		key: &str,
		input: &aidash_application::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode> {
		use crate::apps::identity::repositories::subnodes::{
			Creation, binding_authority, check_member_bindings, check_member_lists,
			creator_can_use_binding,
		};
		let mut lease = self.access.write().await;
		let node_address = format!("{}/{}", lease.node_id, run.node);
		let creator =
			aidash_domain::agent_subject(&node_address, &run.agent_id, &run.agent_version);
		if lease.subjects.last() != Some(&creator) {
			return Err(Error::Forbidden);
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
			return Err(Error::Forbidden);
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
				&mut lease,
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
					match crate::marketplace::check_pinned(&mut lease, &entry).await {
						Ok(()) => usable.bindings.push(binding.clone()),
						Err(
							Error::Forbidden
							| Error::ForbiddenBecause(_)
							| Error::NotFound(_)
							| Error::AuthorityRefused(_),
						) => {}
						Err(error) => return Err(error),
					}
				}
				Err(Error::Forbidden | Error::ForbiddenBecause(_))
				| Err(Error::NotFound(_))
				| Err(Error::AuthorityRefused(_)) => {}
				Err(error) => return Err(error),
			}
		}
		let creator_authority = binding_authority(&usable, &config)?;
		let mut members = std::collections::BTreeMap::new();
		for agent in &input.members {
			let entry =
				catalog::tool_entry(&mut lease, agent, "agent.execute", "subnode_create").await?;
			crate::marketplace::check_pinned(&mut lease, &entry).await?;
			let snapshot = crate::apps::registry::repositories::bindings::authorized_child(
				None,
				&mut lease,
				&entry,
				f.store.provider_credentials.is_some(),
			)
			.await?;
			if !snapshot.agent_plugins.is_empty() {
				return Err(Error::Refused(
					"Agent Plugin tools cannot be constrained by a Subnode allowance".into(),
				));
			}
			let config = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
			check_member_bindings(&usable, &snapshot, &config)?;
			// A creator that a Remote Grant started passes on only what both Nodes' lists give it.
			check_member_lists(&mut lease, run.id, &snapshot, &config).await?;
			members.insert(
				format!("{}@{}", agent.id, agent.version),
				binding_authority(&snapshot, &config)?,
			);
		}
		let mut access = Access::under_lease(&lease).await?;
		let result = aidash_application::subnodes::create(
			&mut Creation {
				access: &mut access,
				federation: f,
				node_address,
				card_thread_id: None,
				creator_authority,
				members,
			},
			&run.metadata(),
			key,
			input,
		)
		.await
		.map_err(Into::into);
		access.finish(result).await
	}

	pub(crate) async fn subnode_command(
		&self,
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
		let mut lease = self.access.write().await;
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
			.ok_or(Error::Forbidden)?;
		let subnode = record.domain(lease.tx.native_mut()).await?;
		let is_creator = subnode.creator_run_id == run.id;
		let is_member = subnode.thread_id == run.thread_id
			&& subnode.members.iter().any(|member| {
				member.agent_id == run.agent_id && member.agent_version == run.agent_version
			});
		if !is_creator && !is_member {
			return Err(Error::Forbidden);
		}
		if matches!(command, Command::Task { .. } | Command::Dissolve { .. }) && !is_creator {
			return Err(Error::Forbidden);
		}
		if matches!(command, Command::Message { .. }) && !is_member {
			return Err(Error::Forbidden);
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
				creator_binding_authority(&mut lease, &creator, &subnode).await?;
			creator_authority = authority;
			creator_bindings = Some(bindings);
		}
		let candidate = match command {
			Command::Add { agent, .. } => Some((agent, Some("subnode_add_member"))),
			Command::Task { .. } => Some((subnode.leader.as_ref().ok_or(Error::Forbidden)?, None)),
			_ => None,
		};
		if let Some((candidate, tool)) = candidate {
			lease.set_node(run.node.clone());
			let entry = match tool {
				Some(tool) => {
					catalog::tool_entry(&mut lease, candidate, "agent.execute", tool).await?
				}
				None => catalog::entry(&mut lease, candidate, "agent.execute").await?,
			};
			crate::marketplace::check_pinned(&mut lease, &entry).await?;
			let snapshot = crate::apps::registry::repositories::bindings::authorized_child(
				match command {
					Command::Task { task_model, .. } => task_model.as_ref(),
					_ => None,
				},
				&mut lease,
				&entry,
				f.store.provider_credentials.is_some(),
			)
			.await?;
			if !snapshot.agent_plugins.is_empty() {
				return Err(Error::Refused(
					"Agent Plugin tools cannot be constrained by a Subnode allowance".into(),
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
			check_member_lists(&mut lease, creator.id, &snapshot, &config).await?;
			let required = binding_authority(&snapshot, &config)?;
			aidash_domain::subnodes::member_fits(&required, &subnode.allowance)
				.map_err(|error| Error::Refused(error.to_string()))?;
			candidate_authority = Some(required);
		}
		let message_limit = if matches!(command, Command::Message { .. }) {
			f.run_message_limit(&creator).await?
		} else {
			0
		};
		let mut access = Access::under_lease(&lease).await?;
		let mut scope = Management {
			access: &mut access,
			federation: f,
			creator_authority,
			candidate_authority,
			message_limit,
		};
		let locked = scope.lock(subnode.id).await?.ok_or(Error::Forbidden)?;
		let creator = locked.creator_run_id == run.id;
		let member = locked.thread_id == run.thread_id
			&& locked.members.iter().any(|member| {
				member.agent_id == run.agent_id && member.agent_version == run.agent_version
			});
		if (!member || matches!(command, Command::Task { .. } | Command::Dissolve { .. }))
			&& !creator
			|| (matches!(command, Command::Message { .. }) && !member)
		{
			return Err(Error::Forbidden);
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
				subnodes::add_member(&mut scope, &run.metadata(), *id, agent)
					.await
					.map(|()| json!({"added":true}))
					.map_err(Into::into)
			}
			Command::Remove { id, agent } => {
				subnodes::remove_member(&mut scope, &run.metadata(), *id, agent)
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

	pub async fn create_task(
		&self,
		f: &Federation,
		run: &Run,
		key: &str,
		input: &NewTask,
	) -> Result<Task> {
		let lease = self.access.write().await;
		let mut access = Access::under_lease(&lease).await?;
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

	pub async fn snapshot(&self, thread: Uuid) -> Result<ThreadSnapshot> {
		self.access.write().await.thread_snapshot(thread).await
	}

	/// `exclude_run` leaves that Run's own events out (#942).
	pub async fn workspace_observation(
		&self,
		thread: Uuid,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		let mut access = self.access.write().await;
		// An observation lists the Thread, so it leaves a Node that did not
		// answer alone for a while (#770, Q16).
		let lists = std::mem::replace(&mut access.lists, true);
		let result = access
			.workspace_observation(thread, offset, limit, exclude_run)
			.await;
		access.lists = lists;
		result
	}

	pub async fn workspace_observation_fitted<F>(
		&self,
		thread: Uuid,
		offset: usize,
		limit: usize,
		fits: F,
	) -> Result<Option<(usize, Value)>>
	where
		F: FnMut(usize, &Value) -> Result<bool>,
	{
		let mut access = self.access.write().await;
		// See `workspace_observation` (#770, Q16).
		let lists = std::mem::replace(&mut access.lists, true);
		let result = access
			.workspace_observation_fitted(thread, offset, limit, fits)
			.await;
		access.lists = lists;
		result
	}

	pub(crate) async fn release_skill_loaded(
		&self,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> Result<bool> {
		let outer = self.access.read().await;
		let mut access = Access::under_lease(&outer).await?;
		access.shared_area = true;
		let result = crate::capabilities::skills::release_loaded(&mut access, run, binding).await;
		access.finish(result).await
	}

	pub async fn skill_context(&self, store: &Store, run: &Run) -> Result<String> {
		let mut access = self.access.write().await;
		crate::capabilities::skills::context(store, &mut access, run).await
	}
	pub async fn skill_context_items(
		&self,
		store: &Store,
		run: &Run,
	) -> Result<Vec<aidash_application::capabilities::skills::ContextItem>> {
		let mut access = self.access.write().await;
		aidash_application::capabilities::skills::context_items(
			&mut crate::bootstrap::file_scope(Some(store), &mut access, Some(run)),
			&run.metadata(),
		)
		.await
		.map_err(Into::into)
	}
	pub async fn direct_skills(
		&self,
		store: &Store,
		run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		let mut access = self.access.write().await;
		crate::capabilities::skills::direct(store, &mut access, run).await
	}
	pub async fn direct_skill_body(
		&self,
		store: &Store,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		let mut access = self.access.write().await;
		crate::capabilities::skills::direct_body(store, &mut access, run, skill_id, digest).await
	}
	pub async fn direct_skill_file(
		&self,
		store: &Store,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
		path: &str,
	) -> Result<Option<Vec<u8>>> {
		let mut access = self.access.write().await;
		crate::capabilities::skills::direct_file(store, &mut access, run, skill_id, digest, path)
			.await
	}
	pub(crate) async fn node_input_admission(&self, run: &RunMetadata) -> Result<Option<Uuid>> {
		let mut access = self.access.write().await;
		if access.read_run != Some(run.id) {
			return Err(Error::Forbidden);
		}
		conductor::teams::node_input_admission(&mut access, run).await
	}

	pub(crate) async fn subnode_thread_record(
		&self,
		run: &Run,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		use crate::apps::execution::models::subnodes::SubnodeRecord;
		let mut lease = self.access.write().await;
		let tenant = lease.identity.tenant.clone();
		let creator = SubnodeRecord::creator_of_thread(&mut **lease.tx, &tenant, thread).await?;
		let mut scope = vec![thread];
		if creator.is_some()
			&& run.agent_id == aidash_domain::tool::conductor::ID
			&& let Some(card) = conductor::teams::parent_thread(&mut lease, thread).await?
			&& conductor::plan::subnode_threads(&mut **lease.tx, run.thread_id)
				.await?
				.contains(&card)
			&& lease.thread(run.thread_id).await?.attributes["owner"] == lease.identity.subject
		{
			scope.push(card);
		} else if creator != Some(run.id)
			&& !crate::apps::workspaces::repositories::team_search::scope(&mut lease, run)
				.await?
				.contains(&thread)
		{
			use crate::apps::identity::repositories::visibility::records;
			if records::in_creator_thread(&mut lease, run.thread_id, kind, id).await? {
				return Err(records::creator_thread_boundary());
			}
			return Err(records::wrong_thread(kind, id));
		}
		let mut access = Access::under_lease(&lease).await?;
		access.context = json!({"thread_id":run.thread_id,"subnode_read_threads":scope});
		let result = access
			.tool_thread_record(run.thread_id, thread, kind, id)
			.await;

		access.finish(result).await
	}
	pub(crate) async fn tool_thread_record(
		&self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Value> {
		self.worker_thread_record(thread, kind, id, true).await
	}

	pub async fn thread_record(&self, thread: Uuid, kind: &str, id: Uuid) -> Result<Value> {
		self.worker_thread_record(thread, kind, id, false).await
	}

	async fn worker_thread_record(
		&self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
		tool: bool,
	) -> Result<Value> {
		let mut access = self.access.write().await;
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
				json!(conductor::teams::delivery_proof_threads(&mut access, source).await?);
		}
		let source = source.unwrap_or(thread);
		let result = if tool {
			access.tool_thread_record(thread, source, kind, id).await
		} else {
			access.thread_record(source, kind, id).await
		};
		access.context = context;
		result
	}

	pub async fn thread_child_summary(
		&self,
		thread: Uuid,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		self.access
			.write()
			.await
			.thread_children(thread, parent)
			.await
	}

	pub(crate) async fn authorize_delegation(
		&self,
		run: &Run,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> aidash_application::Result<()> {
		let snapshot = run
			.context
			.binding_snapshot
			.as_deref()
			.ok_or(aidash_application::Error::Forbidden)?;
		let agent = AgentConfig::from_snapshot(snapshot)?;
		aidash_application::authorization::tools::authorize(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, run),
			&run.metadata(),
			&agent,
			call,
			contract,
		)
		.await
	}
	pub async fn delegate_selected(
		&self,
		f: &Federation,
		run: &Run,
		task: Uuid,
		node: &str,
		agent: &EntityRef,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Delegation> {
		let mut lease = self.access.write().await;
		if !run.is_local(f.config.deployment.as_str()) {
			return Err(Error::Forbidden);
		}
		// A missing task and one the Run may not see read the same, as for a local delegation.
		let not_visible =
			|| Error::from(aidash_application::authorization::worker_tasks::task_not_visible(task));
		let record = lease
			.delegation_task_read(task, &run.metadata())
			.await
			.map_err(|error| match error {
				Error::Forbidden | Error::ForbiddenBecause(_) => not_visible(),
				error => error,
			})?;
		if record.thread_id != run.thread_id {
			return Err(not_visible());
		}
		let inherited = if selection.is_none() && record.task_model.is_none() {
			run.context
				.binding_snapshot
				.as_deref()
				.map(|s| s.inherited_model())
				.transpose()?
		} else {
			None
		};
		let selection = selection
			.or(record.task_model.as_ref())
			.or(inherited.as_ref());
		if !aidash_domain::nodes::names_home(node, &run.home_node) {
			let identity = lease.identity.clone();
			if lease.tx.is_active() {
				lease.suspend().await?;
			}
			let repository = crate::apps::identity::repositories::home_execution::Repository {
				runtime: f.clone(),
				actor: Some(super::identity::Actor::Subject(identity)),
				worker: Some(run.metadata()),
				chain: None,
			};
			let result = aidash_application::authorization::home::delegate_with_model(
				&repository,
				task,
				node,
				agent,
				true,
				selection,
			)
			.await
			.map_err(Into::into);
			// The delegation has reached the other Node, so a Run whose authority is gone
			// pauses; the model is not told the call was refused.
			refresh_access_for_run(&mut lease, &f.store, run)
				.await
				.map_err(authority_gone_after_effect)?;
			return result;
		}
		// Prepare the child's closure on the outer transaction: an inner shared
		// lock could queue behind a writer waiting for this same parent lease.
		// Admission below still checks the complete subject chain including the child.
		let entry = catalog::entry(&mut lease, agent, "agent.execute").await?;
		crate::marketplace::check_pinned(&mut lease, &entry).await?;
		crate::apps::registry::repositories::bindings::authorized_child(
			selection,
			&mut lease,
			&entry,
			f.store.provider_credentials.is_some(),
		)
		.await?;
		let mut access = Access::under_lease(&lease).await?;
		set_task_model(&mut access, task, selection).await?;
		let result = aidash_application::authorization::worker_tasks::delegate(
			&mut crate::bootstrap::worker_task_scope(f, &mut access),
			&run.metadata(),
			task,
			node,
			agent,
		)
		.await
		.map_err(Into::into);
		access.finish(result).await
	}
	pub async fn discover(&self, f: &Federation, search: &Search) -> Result<Discovery> {
		let mut access = self.access.write().await;
		let node = access.node.clone();
		super::peer::discovery::discover_in(f, &mut access, node, search).await
	}
	pub(crate) async fn discover_for_conductor(
		&self,
		f: &Federation,
		search: &Search,
		target: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<Discovery> {
		let mut access = self.access.write().await;
		let node = access.node.clone();
		super::peer::discovery::discover_conductor(f, &mut access, node, search, target).await
	}
}

pub(crate) use aidash_application::ports::execution::HumanMediaBatch;

pub(crate) struct Guard {
	pub(crate) scratch_space_id: Uuid,
	remote: Option<Federation>,
	access: Arc<RwLock<Access>>,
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
	pub async fn begin(f: &Federation, run: &Run) -> Result<Self> {
		Guard::begin(f, run).await.map(Self)
	}

	/// The Run's Home carrying the step's authority, as the worker's tools see it.
	pub fn home(&self, f: Federation) -> crate::federation::Home {
		crate::federation::Home::new(f, self.0.run.clone())
			.with_authority(self.0.local_authority())
			.with_receiver_authority(self.0.receiver_authority())
	}

	/// Reads a Scratch Space image for a model request, as the step does.
	pub async fn scratch_image(&self, store: &Store, path: &str) -> Result<(String, Vec<u8>)> {
		use aidash_application::ports::execution::media::SelectedMediaScope as _;
		crate::bootstrap::selected_media(store, &self.0.run, self.0.authority(), None)
			.scratch_snapshot(path, u64::MAX)
			.await
			.map_err(Into::into)
	}

	/// Commits what the step wrote, as the worker does when it waits.
	pub async fn commit(&self) -> Result<()> {
		self.0.suspend().await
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
	remote: Option<Federation>,
	access: Arc<RwLock<Access>>,
	run: Run,
}
#[async_trait::async_trait]
impl aidash_application::ports::bindings::BindingAuthority for SnapshotAuthority {
	async fn refresh(&self, run: &Run) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::Forbidden);
		}

		aidash_application::authorization::tools::refresh(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, run),
		)
		.await?;
		Ok(())
	}

	async fn check(
		&self,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let mut access = self.access.write().await;
		if binding.identity.registry_deployment != access.node_id {
			return Err(aidash_application::Error::Forbidden);
		}
		access.tx.try_native_mut()?;
		let current =
			catalog::entry(&mut access, &binding.identity.local(), "registry.read").await?;
		let current = aidash_domain::registry::bindings::memory_defaults::as_pinned(
			current,
			&binding.definition,
		);
		if aidash_domain::registry::rules::digest(&serde_json::to_value(&current)?)
			!= binding.digest
		{
			return Err(aidash_application::Error::Conflict(
				"admitted Binding definition changed".into(),
			));
		}
		crate::marketplace::check_pinned(&mut access, &current).await?;

		Ok(())
	}
	async fn check_metadata(
		&self,
		run: &Run,
		binding: &aidash_domain::registry::bindings::ResolvedBinding,
	) -> aidash_application::Result<()> {
		if run.id != self.run.id {
			return Err(aidash_application::Error::Forbidden);
		}
		let mut access = self.access.write().await;
		if binding.identity.registry_deployment != access.node_id {
			return Err(aidash_application::Error::Forbidden);
		}
		access.tx.try_native_mut()?;
		let current = aidash_domain::registry::bindings::memory_defaults::as_pinned(
			catalog::metadata(&mut access, &binding.identity.local()).await?,
			&binding.definition,
		);
		if aidash_domain::registry::rules::digest(&serde_json::to_value(current)?) != binding.digest
		{
			return Err(aidash_application::Error::Conflict(
				"admitted Binding definition changed".into(),
			));
		}
		Ok(())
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
			) => Err(Error::Forbidden),
		}
	}

	/// Never share the step's transaction slot with a cancellable recheck.
	pub(crate) async fn for_inference_recheck(&self) -> Self {
		let access = self.access.read().await.for_inference_recheck();
		Self {
			scratch_space_id: self.scratch_space_id,
			remote: self.remote.clone(),
			access: Arc::new(RwLock::new(access)),
			run: self.run.clone(),
			target: self.target.clone(),
			tenancy: self.tenancy.clone(),
		}
	}

	#[cfg(test)]
	pub(crate) async fn transaction_active(&self) -> bool {
		self.access.read().await.tx.is_active()
	}

	pub(crate) fn binding_authority(
		&self,
	) -> Arc<dyn aidash_application::ports::bindings::BindingAuthority> {
		Arc::new(SnapshotAuthority {
			remote: self.remote.clone(),
			access: self.access.clone(),
			run: self.run.clone(),
		})
	}

	pub async fn begin(f: &Federation, run: &Run) -> Result<Self> {
		let parent = Box::pin(super::peer::parent::prepare(f, run)).await?;
		let mut entry = aidash_application::authorization::worker_entry::execution(
			&crate::bootstrap::worker_entry_repository(f),
			run,
		)
		.await?;
		if !entry.remote {
			Self::require_node_inputs(f, &mut entry.scope, &run.metadata(), parent).await?;
		}
		Ok(Self {
			scratch_space_id: entry.scratch_space_id.ok_or_else(|| {
				Error::from(
					aidash_application::authorization::worker_entry::unliftable_refusal(
						"scratch_space",
						"the Run's Scratch Space was not resolved",
					),
				)
			})?,
			tenancy: entry.scope.tenancy()?,
			remote: entry.remote.then(|| f.clone()),
			access: Arc::new(RwLock::new(entry.scope)),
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
		store: &Store,
		tenant: &str,
		first: bool,
		claim: &crate::apps::execution::repositories::task_pods::stint::Claim,
	) -> Result<()> {
		use crate::apps::execution::repositories::{operations::pods, task_pods::stint};
		let authority = self.authority();
		let metadata = self.run.metadata();
		let mut outer = self.access.write().await;
		let was_active = outer.tx.is_active();
		if was_active {
			outer.suspend().await?;
		}
		let needed = stint::needs_mount(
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
			if was_active {
				authority
					.refresh_pod_file_authority(&mut outer, store, &self.run)
					.await?;
			}
			return needed.map(drop);
		}
		authority
			.refresh_pod_file_authority(&mut outer, store, &self.run)
			.await?;
		let admitted = pods::admit_tool(store, &mut outer, &metadata).await;
		let admitted = match admitted {
			// The Pod is placed for the Stint being started.
			Ok(Some(admitted)) => admitted.held_by(claim.authority().clone()),
			refused => {
				if !was_active {
					outer.suspend().await?;
				}
				return Err(refused.map_or_else(Error::from, |_| Error::Forbidden));
			}
		};
		outer.suspend().await?;
		let mounted = async {
			let placed = admitted.place(store).await?;
			let pod = placed.context();
			aidash_application::capabilities::pod::try_ensure_staged(&*pod.runtime, &pod.settings)
				.await
				.map_err(Error::from)?;
			stint::mounted(store, tenant, placed.placement(), Some(claim)).await?;
			Ok::<_, Error>(placed)
		}
		.await;
		authority
			.refresh_pod_file_authority(&mut outer, store, &self.run)
			.await
			.map_err(authority_gone_after_effect)?;
		let rechecked = match mounted {
			Ok(placed) => pods::recheck_placed(store, &mut outer, &metadata, &placed)
				.await
				.map(drop)
				.map_err(|error| authority_gone_after_effect(error.into())),
			Err(error) => Err(error),
		};
		if !was_active {
			outer.suspend().await?;
		}
		rechecked
	}
	/// Who the Run acts for, to hold again where work done with its lease
	/// released is recorded (ADR 0255 §4).
	pub(crate) async fn run_authority(
		&self,
	) -> crate::apps::execution::repositories::operations::pods::RunAuthority {
		crate::apps::execution::repositories::operations::pods::RunAuthority::of(
			&*self.access.read().await,
			&self.run.metadata(),
		)
	}
	/// The Run's open Stint, read through the lease while it is held.
	pub(crate) async fn open_stint(&self) -> Result<Option<Uuid>> {
		let mut access = self.access.write().await;
		if !access.tx.is_active() {
			return Ok(None);
		}
		crate::apps::execution::repositories::operations::pods::open_stint(
			&mut **access.tx,
			self.run.id,
		)
		.await
	}
	/// Release the Run's lease for work that holds no transaction of it;
	/// whether it was held, for [`Self::rejoin`].
	pub(crate) async fn release(&self) -> Result<bool> {
		let mut access = self.access.write().await;
		let held = access.tx.is_active();
		if held {
			access.suspend().await?;
		}
		Ok(held)
	}
	/// Take back the lease [`Self::release`] released, checked as a Pod file
	/// call's return checks it.
	pub(crate) async fn rejoin(&self, store: &Store) -> Result<()> {
		let mut access = self.access.write().await;
		self.authority()
			.refresh_pod_file_authority(&mut access, store, &self.run)
			.await
			.map_err(authority_gone_after_effect)
	}
	pub async fn suspend(&self) -> Result<()> {
		let mut access = self.access.write().await;
		if access.tx.is_active() {
			access.suspend().await?;
		}
		Ok(())
	}
	pub async fn resume(&self, f: &Federation) -> Result<()> {
		let parent = if self.remote.is_none() {
			Box::pin(super::peer::parent::prepare(f, &self.run)).await?
		} else {
			None
		};
		aidash_application::authorization::resume::resume(
			&crate::bootstrap::worker_resume_repository(
				f,
				self.remote.as_ref(),
				&self.access,
				&self.run,
				&self.target,
				self.scratch_space_id,
			),
		)
		.await?;
		if self.remote.is_none() {
			Self::require_node_inputs(
				f,
				&mut *self.access.write().await,
				&self.run.metadata(),
				parent,
			)
			.await?;
		}
		Ok(())
	}

	fn require_node_inputs<'a>(
		f: &'a Federation,
		access: &'a mut Access,
		run: &'a RunMetadata,
		prepared: Option<Box<super::peer::parent::Prepared>>,
	) -> futures_util::future::BoxFuture<'a, Result<()>> {
		Box::pin(async move {
			match conductor::teams::node_input_admission(access, run).await {
				Ok(Some(admission)) => {
					super::peer::parent::require(f, access, admission, prepared).await
				}
				Ok(None) => Ok(()),
				Err(error) => access.reject_worker(error).await,
			}
		})
	}

	pub fn local_authority(&self) -> Option<WorkerAuthority> {
		self.remote.is_none().then(|| self.authority())
	}
	/// The authority of a Run executing for another Home, on this Node: the Peer Mapping's
	/// mapped subject within the Remote Grant (ADR 0139). `None` for a local Run, whose authority
	/// [`Self::local_authority`] already gives. Only core tools and Subnode operations take it;
	/// whatever acts on the Home's own Thread stays a Home command.
	pub fn receiver_authority(&self) -> Option<WorkerAuthority> {
		self.remote.is_some().then(|| self.authority())
	}
	pub fn is_remote(&self) -> bool {
		self.remote.is_some()
	}
	/// The scope of every transaction this Run's step opens.
	pub(crate) fn tenancy(&self) -> &aidash_application::tenancy::TenancyScope {
		&self.tenancy
	}
	/// The executing node's local Tenant of this worker: for a remote Run, the
	/// receiver's mapped Tenant, never the Home node's.
	pub(crate) async fn tenant(&self) -> String {
		self.access.write().await.identity.tenant.clone()
	}
	async fn refresh_remote(&self) -> Result<()> {
		aidash_application::authorization::tools::refresh(&crate::bootstrap::agent_tool_repository(
			self.remote.as_ref(),
			&self.access,
			&self.run,
		))
		.await
		.map_err(Into::into)
	}

	pub fn authority(&self) -> WorkerAuthority {
		WorkerAuthority {
			access: self.access.clone(),
			remote: self.remote.clone(),
		}
	}
	/// Retrieval Key scope: a local Run's subject and policy revision; a remote
	/// Run's admission values, without the Home's policy revision.
	pub(crate) async fn retrieval_scope(
		&self,
		store: &Store,
	) -> Result<aidash_domain::context::sources::RetrievalScope> {
		if let Some(federation) = &self.remote {
			let tenancy = self.access.read().await.tenancy()?;
			let description =
				super::peer::semantic::admission(federation, &self.run, &tenancy).await?;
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
			let corpus_digest = self.access.read().await.home_corpus_digest.clone();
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
			let access = self.access.write().await;
			(
				access.identity.tenant.clone(),
				access.identity.subject.clone(),
				access.snapshot.revision,
			)
		};
		let revisions =
			crate::semantic::services::memory_context::source_revisions(store, &self.run).await?;
		Ok(aidash_domain::context::sources::RetrievalScope {
			tenant,
			subject,
			authorization_revision: Some(authorization_revision),
			index_revision: revisions.index,
			participant_revision: revisions.participant,
			corpus_digest: Some(revisions.corpus),
		})
	}
	pub async fn semantic_context(
		&self,
		store: &Store,
		task: &Task,
		inputs: &[(crate::semantic::remote::InputRead, String)],
		budget: usize,
		key: Option<&aidash_domain::context::sources::RetrievalKey>,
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
			let thread_budget = if self.remote.is_some() {
				budget
			} else {
				crate::semantic::services::memory_context::thread_budget(budget)?
			};
			let semantic = aidash_application::execution::semantic_context::retrieve(
				&crate::bootstrap::run_semantic_repository(
					store,
					self.remote.as_ref(),
					&self.access,
					&self.run,
					agent,
				),
				task,
				inputs,
				thread_budget,
				// Required-Home semantic context never degrades (ADR 0059).
				degrade_on_outage && self.remote.is_none() && agent.thread_degrades,
			)
			.await
			.map_err(Error::from)?;
			thread_retrieved = semantic
				.as_ref()
				.is_some_and(|value| aidash_domain::semantic::degraded::degraded(value).is_none());
			if self.remote.is_some() {
				return Ok(semantic);
			}
			let reserved =
				serde_json::to_vec(&serde_json::json!({"thread":semantic,"memory":null}))?.len();
			let available = budget.saturating_sub(reserved);
			let mut access = self.access.write().await;
			let memory = crate::semantic::services::memory_context::retrieve(
				store,
				&mut crate::semantic::service::Lease::Inherited(&mut access),
				&self.run,
				task,
				inputs,
				available,
				agent,
				key,
			)
			.await?;
			crate::semantic::services::memory_context::complete(
				&mut crate::semantic::service::Lease::Inherited(&mut access),
				&self.run,
				semantic,
				memory,
				budget,
			)
			.await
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
		store: &Store,
		query: &str,
	) -> Result<Option<Value>> {
		if self.remote.is_some() {
			return Err(Error::Invalid(
				"reference images are private to their owning node".into(),
			));
		}
		let mut access = self.access.write().await;
		crate::apps::registry::services::knowledge::reference_image_context(
			&mut access,
			store,
			&self.run,
			aidash_domain::semantic::EmbeddingInput::Text(query),
			8,
		)
		.await
	}
	pub(crate) async fn recheck_source_observation(
		&self,
		store: &Store,
		content: &Value,
	) -> Result<()> {
		self.inference().await?;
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
			if self.remote.is_some() {
				// Remote refresh verifies the retained source-disclosure journal on Home.
				aidash_application::authorization::tools::refresh(
					&crate::bootstrap::agent_tool_repository(
						self.remote.as_ref(),
						&self.access,
						&self.run,
					),
				)
				.await?;
			} else {
				let mut access = self.access.write().await;
				let mut lease = crate::semantic::service::Lease::Inherited(&mut access);
				crate::semantic::services::memory_context::recheck(
					store, &mut lease, &self.run, semantic,
				)
				.await?;
			}
		}
		Ok(())
	}

	pub async fn human_read(&self, id: Uuid) -> Result<()> {
		if let Some(remote) = &self.remote {
			let home = crate::federation::Home::new(remote.clone(), self.run.clone());
			let request = home.human_request_by_id(id).await?;
			if request.run_id != self.run.id || request.thread_id != self.run.thread_id {
				return Err(Error::Forbidden);
			}
			return Ok(());
		}

		aidash_application::authorization::tools::human_read(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, &self.run),
			&self.run.metadata(),
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn action(&self, action: &str, kind: &str, id: impl ToString) -> Result<()> {
		aidash_application::authorization::tools::action(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, &self.run),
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
		store: &Store,
		attempt: Uuid,
		request: &crate::provider::ModelRequest,
	) -> Result<Option<crate::generation::budget::InferenceReservation>> {
		aidash_application::execution::admission::admit(
			&crate::bootstrap::inference_admission_repository(
				store,
				self.remote.as_ref(),
				&self.access,
				&self.run,
			),
			attempt,
			request,
		)
		.await
		.map_err(Into::into)
	}

	/// Whether every message is still readable by this Run under current
	/// authority. The recheck records no new read. Remote visibility belongs
	/// to the Home, so remote message dependencies fail closed.
	pub async fn messages_readable(&self, ids: &std::collections::BTreeSet<Uuid>) -> Result<bool> {
		if ids.is_empty() {
			return Ok(true);
		}
		if self.remote.is_some() {
			return Ok(false);
		}
		let mut access = self.access.write().await;
		aidash_application::authorization::records::messages_readable(
			&mut crate::bootstrap::run_visibility_scope(&mut access),
			self.run.thread_id,
			ids.iter().copied(),
		)
		.await
		.map_err(Into::into)
	}

	pub async fn inference(&self) -> Result<()> {
		self.refresh_remote().await?;
		self.inference_after_resume().await
	}

	pub(crate) async fn inference_after_resume(&self) -> Result<()> {
		let mut access = self.access.write().await;
		self.authorize_inference_with(&mut access).await
	}

	/// Resolve new and historical media under the provider request's execution authority.
	/// The Run stores immutable references.
	pub async fn model_media(
		&self,
		store: &Store,
		request: aidash_application::ports::execution::MediaRequest<'_>,
	) -> Result<Vec<crate::provider::ContentPart>> {
		aidash_application::execution::media::selected(
			&mut crate::bootstrap::selected_media(
				store,
				&self.run,
				self.authority(),
				self.remote
					.as_ref()
					.map(|f| crate::federation::Home::new(f.clone(), self.run.clone())),
			),
			request,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn human_message_media(
		&self,
		store: &Store,
		messages: &[(i64, Uuid)],
		model: &crate::registry::ModelConfig,
	) -> Result<HumanMediaBatch> {
		let mut access = self.access.write().await;
		aidash_application::execution::media::authorized(
			&mut crate::bootstrap::scoped_media(&mut access, store),
			self.run.thread_id,
			messages,
			model,
		)
		.await
		.map_err(Into::into)
	}

	async fn authorize_inference_with(&self, access: &mut Access) -> Result<()> {
		aidash_application::authorization::inference::authorize(
			&mut crate::bootstrap::inference_approval_scope(
				access,
				&self.run,
				self.remote.is_some(),
			),
			&self.run.metadata(),
			self.internal_agent()?,
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn subnode_tool_filter(
		&self,
		tools: &mut aidash_application::ports::execution::Tools,
	) -> Result<Option<Vec<&'static str>>> {
		aidash_application::authorization::tools::filter_subnode(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, &self.run),
			tools,
			|tool| tool.contract(),
		)
		.await
		.map_err(Into::into)
	}

	/// Drop the tools a remote Run may never see (ADR 0139); a Run of this Tenant keeps its tools.
	pub(crate) async fn remote_tool_filter(
		&self,
		tools: &mut aidash_application::ports::execution::Tools,
	) -> Result<()> {
		aidash_application::authorization::tools::filter_remote(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, &self.run),
			tools,
			|tool| tool.contract(),
		)
		.await
		.map_err(Into::into)
	}

	pub async fn tool_contract(
		&self,
		call: &ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		aidash_application::authorization::tools::authorize(
			&crate::bootstrap::agent_tool_repository(self.remote.as_ref(), &self.access, &self.run),
			&self.run.metadata(),
			self.internal_agent()?,
			call,
			contract,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn finish(self, result: Result<()>) -> Result<()> {
		let access = Arc::try_unwrap(self.access)
			.map_err(|_| Error::Conflict("execution boundary still in use".into()))?
			.into_inner();
		access.finish(result).await
	}
}

pub async fn resume(f: &Federation, identity: &SubjectIdentity, id: Uuid) -> Result<RunInspection> {
	aidash_application::authorization::runs::resume(
		&crate::bootstrap::run_control_repository(f, identity),
		id,
	)
	.await
	.map_err(Into::into)
}

pub async fn recompact(
	f: &Federation,
	identity: &SubjectIdentity,
	id: Uuid,
	pause_id: Uuid,
) -> Result<RunInspection> {
	aidash_application::authorization::runs::recompact(
		&crate::bootstrap::run_control_repository(f, identity),
		id,
		pause_id,
	)
	.await
	.map_err(Into::into)
}

/// The Runs `identity` started that an Account suspension paused, in Run
/// order, for its owner to resume them together (#876 decision 17).
pub async fn suspension_paused(f: &Federation, identity: &SubjectIdentity) -> Result<Vec<Uuid>> {
	use crate::apps::execution::models::Run;
	use crate::apps::execution::services::states::RunControl;
	use crate::apps::identity::models::AuthorizationExecution;
	use reinhardt::db::orm::{Model, QuerySet};
	let scope = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
	let mut tx = f.store.pool.begin(&scope).await?.into_executor().await?;
	let grants = AuthorizationExecution::objects()
		.filter(AuthorizationExecution::field_tenant().eq(identity.tenant.clone()))
		.filter(AuthorizationExecution::field_root_subject().eq(identity.subject.clone()))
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
			.filter(|run| run.pending.0["recovery"]["account_suspension_epoch"].is_u64())
			.map(|run| run.id)
			.collect()
	};
	tx.commit().await?;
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
	aidash_application::authorization::runs::decline_call(
		&crate::bootstrap::run_control_repository(f, identity),
		id,
		call,
		rest_of_run,
	)
	.await
	.map_err(Into::into)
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
	let details = aidash_application::authorization::run_details::inspect(
		&crate::bootstrap::run_details_repository(f, identity),
		id,
		page,
	)
	.await?;
	Ok(RunDetails {
		intervention: details.intervention,
		intervention_detail: details.intervention_detail,
		memory_notice_received: details.memory_notice_received.then_some(true),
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
	f: &Federation,
	identity: &SubjectIdentity,
	node: Option<aidash_domain::nodes::NodeName>,
	search: &Search,
) -> Result<Discovery> {
	super::peer::discovery::discover(f, identity, node, search).await
}

pub(crate) async fn cancel_if_scoped(store: &Store, run: &Run, token: Uuid) -> Result<bool> {
	aidash_application::execution::cancellation::cancel_if_scoped(
		&crate::bootstrap::scoped_cancellation(store),
		run,
		token,
	)
	.await
	.map_err(Into::into)
}

pub(crate) struct DeliveryGuard {
	access: Arc<RwLock<Access>>,
	remote: bool,
}

impl DeliveryGuard {
	pub async fn begin(f: &Federation, run: &RunMetadata) -> Result<Self> {
		let entry = aidash_application::authorization::worker_entry::delivery(
			&crate::bootstrap::worker_entry_repository(f),
			run,
		)
		.await?;
		Ok(Self {
			access: Arc::new(RwLock::new(entry.scope)),
			remote: entry.remote,
		})
	}
}

impl DeliveryGuard {
	pub fn local_authority(&self) -> Option<WorkerAuthority> {
		(!self.remote).then(|| WorkerAuthority {
			access: self.access.clone(),
			remote: None,
		})
	}
}

impl DeliveryGuard {
	pub async fn finish<T>(self, result: Result<T>) -> Result<T> {
		Arc::try_unwrap(self.access)
			.map_err(|_| Error::Conflict("delivery boundary still in use".into()))?
			.into_inner()
			.finish(result)
			.await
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
#[path = "execution/subnodes.rs"]
pub(crate) mod subnodes;

impl WorkerAuthority {
	/// Commit and release this authority's transaction around work that may
	/// call a model or embedding provider (ADR 0224), then restore it.
	/// Does not run `work` if the transaction cannot be suspended.
	pub(crate) async fn outside_transaction<F, T>(
		&self,
		store: &Store,
		run: Option<&Run>,
		work: F,
	) -> Result<T>
	where
		F: std::future::Future<Output = T>,
	{
		let mut lease = self.access.write().await;
		let was_active = lease.tx.is_active();
		let suspended = if was_active {
			lease.suspend().await
		} else {
			Ok(())
		};
		drop(lease);
		suspended.map_err(authority_gone_after_effect)?;
		let output = work.await;
		if was_active {
			let mut lease = self.access.write().await;
			let restored = match run {
				Some(run) => refresh_access_for_run(&mut lease, store, run).await,
				None => lease.rejoin(store).await,
			};
			restored.map_err(authority_gone_after_effect)?;
		}
		Ok(output)
	}

	pub(crate) async fn goal_attachments(
		&self,
		store: &Store,
		run: &Run,
		paths: &[String],
	) -> Result<Vec<aidash_domain::goal::evidence::Attachment>> {
		use crate::apps::execution::repositories::{deliverables, operations::pods};
		use aidash_domain::goal::evidence::Attachment;

		let mut outer = self.access.write().await;
		let metadata = run.metadata();
		let pod = self
			.task_pod(store, &mut outer, run)
			.await?
			.ok_or_else(|| Error::Conflict("Scratch Space Execution Pod is unavailable".into()))?;
		let (attachments, _visibility) = self
			.without_pod_file_authority(
				&mut outer,
				store,
				run,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async {
					let mut attachments = Vec::with_capacity(paths.len());
					for path in paths.iter().rev() {
						let file = deliverables::attachment_file(&pod, path).await?;
						attachments.push(Attachment {
							name: path.rsplit('/').next().unwrap_or(path).to_owned(),
							bytes: file.size,
						});
					}
					Ok(attachments)
				},
			)
			.await?;
		pods::recheck_attachment_space(store, &mut outer, &metadata, &pod).await?;
		Ok(attachments)
	}

	pub(crate) async fn completion_attachments(
		&self,
		store: &Store,
		run: &Run,
		home: &Home,
		message: Uuid,
		paths: &[String],
	) -> Result<Vec<Uuid>> {
		self.completion_attachments_for(store, run, Some(home), message, paths)
			.await
	}

	async fn completion_attachments_for(
		&self,
		store: &Store,
		run: &Run,
		home: Option<&Home>,
		message: Uuid,
		paths: &[String],
	) -> Result<Vec<Uuid>> {
		use crate::apps::{
			execution::repositories::{deliverables, operations::pods},
			workspaces::repositories::lineage,
		};
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};

		let mut outer = self.access.write().await;
		if home.is_none_or(Home::local) {
			let thread = outer.thread(run.thread_id).await?;
			outer.require(&thread, "message.create").await?;
		}
		if home.is_none() && !paths.is_empty() {
			let ids: Vec<_> = paths
				.iter()
				.map(|path| Uuid::new_v5(&message, path.as_bytes()))
				.collect();
			let existing: Vec<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("channel_attachments"))
					.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("planned_completion").eq(Expr::value(message)))
					.and_where(
						Expr::col("uploaded_by")
							.eq(Expr::value(run.executor_subject(store.deployment.as_str()))),
					)
					.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **outer.tx)
			.await?;
			if existing.len() == ids.len() {
				return Ok(ids);
			}
		}
		let tenant = outer.identity.tenant.clone();
		let pod = self
			.task_pod(store, &mut outer, run)
			.await?
			.ok_or_else(|| Error::Conflict("Scratch Space Execution Pod is unavailable".into()))?;
		let ((staged, uploads), _visibility) = self
			.without_pod_file_authority(
				&mut outer,
				store,
				run,
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				async {
					deliverables::stage_attachments(
						store,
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
		if let Some(home) = home.filter(|home| !home.local()) {
			// The Home checks its Grant, but only the receiver can verify the
			// Pod that supplied these files after the Runner wait.
			pods::recheck_attachment_space(store, &mut outer, &run.metadata(), &pod).await?;
			drop(outer);
			let ids = home
				.deliver_completion_attachments(&tenant, message, &staged)
				.await?;
			uploads.commit().await?;
			return Ok(ids);
		}
		let mut access = Access::under_lease(&outer).await?;
		let result = async {
			let thread = access.thread(run.thread_id).await?;
			access.require(&thread, "message.create").await?;
			pods::recheck_attachment_space(store, &mut access, &run.metadata(), &pod).await?;
			let mut ids = Vec::with_capacity(staged.len());
			let sender = run.executor_subject(store.deployment.as_str());
			for attachment in staged {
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
					let (object, digest) = attachment.object.publish(&mut access).await?;
					if digest != attachment.digest {
						return Err(Error::Conflict("Attachment digest changed".into()));
					}
					crate::apps::workspaces::models::ChannelAttachment::stage_completion(
						&mut **access.tx,
						crate::apps::workspaces::models::channel_attachments::CompletionAttachment {
							id: attachment.id, thread: run.thread_id, sender: &sender, message,
							filename: &attachment.filename, media_type: &attachment.media_type,
							digest: &digest, size: attachment.size, object,
						}
					).await?;
					lineage::outputs::record_attached_in(
						&mut **access.tx,
						&tenant,
						&lineage::outputs::AttachedFile {
							task: run.task_id,
							run: Some(run.id),
							path: &attachment.path,
							digest: &digest,
							bytes: attachment.size,
							unchanged_in: attachment.unchanged_in,
							thread: run.thread_id,
							attachment: attachment.id,
						},
					)
					.await?;
				}
				ids.push(attachment.id);
			}
			Ok(ids)
		}
		.await;
		let ids = access.finish(result).await?;
		uploads.commit().await?;
		Ok(ids)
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
}
