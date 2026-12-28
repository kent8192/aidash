//! Snapshot a Task Plan for the author and register the result in its transaction.
use super::{read, visible_cards, write};
use crate::apps::workspaces::models::Publisher;
use crate::{
	Error, Result,
	apps::{
		registry::repositories::requests::TenantRegistration,
		workspaces::{
			models::Thread,
			repositories::{channels, conducted},
		},
	},
	authorization::{access::Access, execution::conductor::work_queues, identity::SubjectIdentity},
	database::native,
	federation::Federation,
};
use aidash_domain::agent_result::{NoticeText, TeamNotice};
use aidash_domain::tool::KnowledgeRefusal;
use aidash_domain::{
	Run,
	playbook::{DraftStructure, copied_draft_text, draft_structure, merge_draft},
};
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const ENDED: &str = "The Thread has ended and the draft could not be written.";

#[derive(Deserialize, Serialize)]
pub(super) struct PendingDraft {
	id: Uuid,
	run: Uuid,
	notice_seq: i64,
	requester: String,
	credential: Uuid,
	name: String,
	structure: DraftStructure,
}

/// Returns false when there is no committed plan and the direct save applies.
pub(crate) async fn request(
	access: &mut Access,
	f: &Federation,
	thread: Uuid,
	revision: i64,
	name: &str,
	key: Uuid,
) -> Result<bool> {
	// A standalone team keeps its direct save, even after the Thread ends.
	if read(&mut **access.tx, thread)
		.await?
		.plan
		.entries
		.is_empty()
	{
		return Ok(false);
	}
	crate::apps::identity::services::person::require_person(access).await?;
	// Take the write lock before the read checks take their shared lock.
	let closed = match conducted::closed(&mut access.tx, thread).await {
		Err(Error::Conflict(_)) => true,
		result => result?,
	};
	if !closed {
		Thread::lock_existing(&mut **access.tx, thread).await?;
	}
	access.require_thread(thread, "thread.read").await?;
	let mut state = read(&mut **access.tx, thread).await?;
	if state.plan.entries.is_empty() {
		return Ok(false);
	}
	let owner = access.thread(thread).await?.attributes["owner"] == access.identity.subject;
	if !owner && visible_cards(access, thread, &state.subnodes).await?.len() != state.subnodes.len()
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let (run, task) = channels::root_execution_in(access, thread)
		.await?
		.ok_or_else(|| Error::Conflict(ENDED.into()))?;
	use aidash_domain::tool::conductor;
	if run.agent_id == conductor::ID
		&& !conductor::uses_playbooks(&run.agent_version)
		&& conductor::supports_version(&run.agent_version)
	{
		return Err(Error::Conflict(format!(
			"This Thread uses Conductor {}. It cannot write a Playbook draft.",
			run.agent_version
		)));
	}
	if closed || task.status.is_terminal() || run.phase().is_terminal() {
		return Err(Error::Conflict(ENDED.into()));
	}
	if run.agent_id != conductor::ID
		|| !conductor::uses_playbooks(&run.agent_version)
		|| !run.is_local(f.config.deployment.as_str())
	{
		return Err(Error::Conflict(
			"The Thread needs a current Conductor to write the draft.".into(),
		));
	}
	access.require_thread(thread, "message.create").await?;
	let id = Uuid::new_v5(
		&thread,
		format!("{}:{key}", access.identity.subject).as_bytes(),
	);
	let notice_key = format!(
		"{}playbook-draft:{id}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX
	);
	let seen: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column("id")
			.from("messages")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("idempotency_key").eq(notice_key.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	if seen.is_some() {
		return Ok(true);
	}
	if state.draft.is_some() {
		return Err(Error::Conflict(
			"A Playbook draft is already pending for this Thread.".into(),
		));
	}
	if u64::try_from(revision).ok() != Some(state.plan.revision) {
		return Err(Error::Conflict(
			"Read the current Task Plan before saving.".into(),
		));
	}
	let name = name.trim();
	aidash_domain::nonempty(name, "draft name")?;
	let draft = access.resource(
		"registry",
		format!("playbook/{id}"),
		json!({"kind":"playbook","id":id,"version":"1.0.0"}),
	);
	access.require(&draft, "registry.create").await?;
	let structure = draft_structure(&state.plan).map_err(Error::InvalidDocument)?;
	let violations = structure.copied_fields(name, person_messages(access, thread).await?);
	if !violations.is_empty() {
		return Err(Error::InvalidDocument(violations));
	}
	let notice: [NoticeText; 2] = [
		TeamNotice::PlaybookSaveRequested.into(),
		// The Goal and the structure hold words of a person or an Agent.
		NoticeText::unrecorded(
			json!({"name":name,"goal":task.goal,"structure":structure}).to_string(),
		),
	];
	work_queues::deliver_notice_in(
		&f.store,
		&mut **access.tx,
		run.id,
		&notice,
		notice_key.clone(),
		None,
		None,
	)
	.await?;
	let notice_seq = native::query_scalar(
		&Query::select()
			.column("seq")
			.from("run_inputs")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("idempotency_key").eq(notice_key))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	state.draft = Some(PendingDraft {
		id,
		run: run.id,
		notice_seq,
		requester: access.identity.subject.clone(),
		credential: access.identity.credential_id,
		name: name.into(),
		structure,
	});
	write(access, thread, &state).await?;
	Ok(true)
}

/// Who asked for the draft that `run` still has to write. [`complete`] saves it
/// under that person's authority, which is not the Conductor's own, so their
/// sign-in has to be checked before the transaction opens.
pub(crate) async fn pending_requester(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	run: Uuid,
) -> Result<Option<String>> {
	let query = Query::select()
		.expr(Expr::cust("threads.task_plan #>> '{draft,requester}'"))
		.from("task_executions")
		.inner_join(
			"threads",
			Expr::col(("threads", "id"))
				.equals(("task_executions", "thread_id"))
				.and(Expr::col(("threads", "tenant")).equals(("task_executions", "tenant"))),
		)
		.and_where(Expr::col(("task_executions", "tenant")).eq(Expr::value(tenant)))
		.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
		.and_where(
			Expr::cust("threads.task_plan #>> '{draft,run}'").eq(Expr::value(run.to_string())),
		)
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&query).scalar_optional(tx).await
}

pub(crate) async fn complete(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: Value,
) -> Result<Value> {
	if !aidash_domain::tool::conductor::uses_playbooks(&run.agent_version)
		|| !run.is_local(f.config.deployment.as_str())
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let mut state = read(&mut **access.tx, run.thread_id).await?;
	let pending = state
		.draft
		.take()
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::PlaybookDraftNotPending.boxed()))?;
	// Only a turn that saw the draft request can complete it.
	let turn = run.state.tool()?;
	let seen = turn
		.media_inferred_through_seq
		.unwrap_or(turn.included_input_seq);
	if pending.run != run.id || seen < pending.notice_seq {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::PlaybookDraftRequestUnread.boxed(),
		));
	}
	let messages = person_messages(access, run.thread_id).await?;
	let violations = pending.structure.copied_fields(&pending.name, &messages);
	if !violations.is_empty() {
		// A later message or a request accepted before the admission check
		// can invalidate a fixed field. Release only this observed request.
		write(access, run.thread_id, &state).await?;
		return Ok(json!({"violations":violations,"pending":false}));
	}
	let playbook = match merge_draft(pending.structure, serde_json::from_value(input)?) {
		Ok(playbook) => playbook,
		Err(violations) => return Ok(json!({"violations":violations})),
	};
	let violations = copied_draft_text(&playbook, &pending.name, messages);
	if !violations.is_empty() {
		return Ok(json!({"violations":violations}));
	}
	let identity = SubjectIdentity {
		tenant: access.identity.tenant.clone(),
		subject: pending.requester,
		credential_id: pending.credential,
		http_session: None,
	};
	let entry = serde_json::from_value(json!({
		"id":pending.id.to_string(),"version":"1.0.0","kind":aidash_domain::playbook::KIND,
		"name":{"en":pending.name}, "description":{"en":playbook.description}, "config":playbook
	}))?;
	let saved = {
		let subjects = vec![identity.subject.clone()];
		let mut requester = access.publisher_view(identity, subjects).await?;
		requester.inherited_lease = false;
		requester
			.require_thread(run.thread_id, "thread.read")
			.await?;
		let owner = requester.thread(run.thread_id).await?.attributes["owner"]
			== requester.identity.subject;
		if !owner
			&& visible_cards(&mut requester, run.thread_id, &state.subnodes)
				.await?
				.len() != state.subnodes.len()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		let mut scope = TenantRegistration {
			access: &mut requester,
			store: &f.store,
			carry_results: Vec::new(),
		};
		aidash_application::registry::register(
			&mut scope,
			&f.registry.validation(),
			entry,
			Some(pending.id),
			true,
			f.config.deployment.as_str(),
		)
		.await?
	};
	write(access, run.thread_id, &state).await?;
	let result = json!({"id":saved.id,"version":saved.version,"name":pending.name});
	let draft_msg = format!(
		"Saved Playbook draft {} ({}@{}).",
		pending.name, saved.id, saved.version
	);
	let draft_key = format!("playbook-draft-saved:{}", pending.id);
	crate::apps::workspaces::models::Message::publish_message(
		&mut **access.tx,
		crate::apps::workspaces::models::NewMessage {
			thread: run.thread_id,
			sender: "system",
			content: &draft_msg,
			key: Some(&draft_key),
			publisher: Publisher::System,
			cause: None,
		},
		aidash_domain::provenance::Audience::Thread(run.thread_id),
	)
	.await?;
	f.store
		.event(
			&mut access.tx,
			Some(run.thread_id),
			"playbook.draft_saved",
			result.clone(),
		)
		.await?;
	Ok(result)
}

pub(crate) async fn check_copy(
	access: &mut Access,
	thread: Uuid,
	playbook: &aidash_domain::playbook::Playbook,
	name: &str,
) -> Result<Vec<aidash_domain::topology::Violation>> {
	Ok(copied_draft_text(
		playbook,
		name,
		person_messages(access, thread).await?,
	))
}

async fn person_messages(access: &mut Access, thread: Uuid) -> Result<Vec<String>> {
	let messages: Vec<String> = native::query_scalar(
		&Query::select()
			.column("content")
			.from("messages")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("run_id").is_null())
			.and_where(Expr::col("sender").ne("system"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **access.tx)
	.await?;

	Ok(messages)
}
