//! A Completion Review is never a human request or a capability approval.
//! Only an explicit decision can release the saved continuation (ADR 0271).
use crate::{
	Error, Result,
	apps::execution::models::{CompletionReviewRecord as Review, HumanRequest, RunInput},
	authorization::access::Access,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::Transaction,
	},
};
use aidash_domain::{
	ForbiddenReason, Run, RunState, Thread, WaitingState,
	deliverable::Completion,
	threads::kanban::{
		CardCompletionReview, CardFileDeltaSummary, CompletionReviewDecisionRequest,
		CompletionReviewStatus,
	},
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{backends::TransactionExecutor, orm::Model},
	query::{ColumnRef, Expr, ExprTrait, Query},
};
use serde_json::json;
use uuid::Uuid;

pub(crate) async fn read(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Review> {
	Review::objects()
		.filter(Review::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
}

pub(crate) async fn lookup(tx: &mut Transaction, run: &Run, id: Uuid) -> Result<Review> {
	let row = read(tx.as_mut(), id).await?;
	if row.run_id != run.id
		|| row.thread_id != run.thread_id
		|| row.root_task_id != run.task_id
		|| row.completion_key != run.completion_key()
	{
		return Err(Error::Conflict(
			"Completion Review no longer matches this Run".into(),
		));
	}
	Ok(row)
}

#[allow(clippy::too_many_arguments)] // Persist the verified Fold snapshot in the caller-owned transaction.
pub(crate) async fn open(
	tx: &mut Transaction,
	tenant: &str,
	run: &Run,
	thread: &Thread,
	completion: &Completion,
	base: Option<Uuid>,
	digest: Option<String>,
	delta: Option<CardFileDeltaSummary>,
) -> Result<Uuid> {
	if run.thread_id != thread.id || completion.failed() {
		return Err(Error::Conflict(
			"Completion Review requires a successful completion on this Card".into(),
		));
	}
	HumanRequest::require_active_run(tx.as_mut(), run.id).await?;
	let key = run.completion_key();
	if let Some(existing) = Review::objects()
		.filter(Review::field_run_id().eq(run.id))
		.filter(Review::field_completion_key().eq(key.clone()))
		.all_with_executor(tx.as_mut())
		.await
		.map_err(FrameworkError::from)?
		.pop()
	{
		return Ok(existing.id);
	}
	// Retire any obsolete open review on this Thread from a prior cancelled
	// or restarted attempt so the partial unique index allows the new review.
	retire_open_for_thread(
		tx.as_mut(),
		thread.id,
		&key,
		"Superseded by a newer completion attempt",
	)
	.await?;
	let id = Uuid::new_v4();
	let now = Utc::now();
	let held = crate::apps::drives::jobs::review::proposal_ids(tx.as_mut(), tenant, run.id).await?;
	let row = Review {
		id,
		tenant: tenant.to_owned(),
		node: thread.node.to_string(),
		thread_id: thread.id,
		root_task_id: run.task_id,
		run_id: run.id,
		scratch_space_id: thread.scratch_space_id,
		status: "pending".into(),
		thread_revision: thread.revision,
		verified_space_base_version_id: base,
		prior_space_base_version_id: base,
		candidate_digest: digest,
		completion_key: key,
		outcome_snapshot: Some(
			json!({"drive_proposals":held, "card_file_deltas":delta, "verdict":completion.verdict})
				.into(),
		),
		detail: None,
		decided_by: None,
		decided_at: None,
		created_at: now,
		updated_at: now,
	};
	Review::objects()
		.insert_with_executor(tx.as_mut(), &row)
		.await
		.map_err(FrameworkError::from)?;
	Ok(id)
}

/// Idempotently open a Home-side Completion Review for a remote Root Task
/// completion (`Effect::Complete`) so a person can approve or request changes
/// before the remote completion is accepted (ADR 0271).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_remote(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
	task_id: Uuid,
	thread: &Thread,
	completion: &Completion,
	key: &str,
) -> Result<Uuid> {
	if let Some(existing) = Review::objects()
		.filter(Review::field_run_id().eq(run_id))
		.filter(Review::field_completion_key().eq(key.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
	{
		return Ok(existing.id);
	}
	retire_open_for_thread(
		tx,
		thread.id,
		key,
		"Superseded by a newer completion attempt",
	)
	.await?;
	let id = Uuid::new_v4();
	let now = Utc::now();
	let row = Review {
		id,
		tenant: tenant.to_owned(),
		node: thread.node.to_string(),
		thread_id: thread.id,
		root_task_id: task_id,
		run_id,
		scratch_space_id: thread.scratch_space_id,
		status: "pending".into(),
		thread_revision: thread.revision,
		verified_space_base_version_id: None,
		prior_space_base_version_id: None,
		candidate_digest: None,
		completion_key: key.to_owned(),
		outcome_snapshot: Some(
			json!({"drive_proposals": [], "card_file_deltas": null, "verdict": completion.verdict})
				.into(),
		),
		detail: None,
		decided_by: None,
		decided_at: None,
		created_at: now,
		updated_at: now,
	};
	Review::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(FrameworkError::from)?;
	Ok(id)
}

pub(crate) fn card(review: &Review) -> Result<CardCompletionReview> {
	let status: CompletionReviewStatus = serde_json::from_value(json!(review.status))?;
	Ok(CardCompletionReview {
		review_id: review.id,
		status,
		thread_revision: review.thread_revision,
		expected_space_base_version_id: review.verified_space_base_version_id,
		detail: review.detail.clone(),
		decided_by: review.decided_by.clone(),
		decided_at: review.decided_at,
	})
}

async fn resource(access: &mut Access, review: &Review) -> Result<aidash_domain::policy::Resource> {
	let mut attributes = access.thread(review.thread_id).await?.attributes;
	attributes["kind"] = json!("COMPLETION_REVIEW");
	attributes["run_id"] = json!(review.run_id);
	Ok(access.resource("human_request", review.id, attributes))
}

pub(crate) async fn readable(access: &mut Access, review: &Review) -> Result<bool> {
	let resource = resource(access, review).await?;
	access.decide(&resource, "human.read").await
}

pub(crate) async fn authorize(access: &mut Access, review: &Review) -> Result<()> {
	if !crate::apps::identity::services::person::wrote_as_person(access).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	}
	let run = access.run_for_interaction(review.run_id).await?;
	if run.thread_id != review.thread_id
		|| run.task_id != review.root_task_id
		|| review.tenant != access.identity.tenant
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let resource = resource(access, review).await?;
	access.require(&resource, "human.read").await?;
	access.require(&resource, "human.answer").await?;
	require_wait(&run, review)
}

fn require_wait(run: &Run, review: &Review) -> Result<()> {
	if run.control == aidash_domain::RunControl::Cancelled
		|| !matches!(&run.state, RunState::Waiting(wait)
		if matches!(wait.as_ref(), WaitingState::CompletionReview { review_id, .. } if *review_id == review.id))
		|| run.completion_key() != review.completion_key
	{
		return Err(Error::Conflict(
			"Run is not waiting for this Completion Review".into(),
		));
	}
	Ok(())
}

// A concurrent recheck already holds the Scratch Space advisory lock. Use
// the tracked late-lock path so it cannot wait for an earlier review row.
async fn lock_review(tx: &mut dyn TransactionExecutor, id: Uuid, expected: &str) -> Result<Review> {
	let table = LockResource::ExecutionCompletionReviews;
	let keys = vec![LockKey::Uuid(id)];
	let behavior = lock_order::late_in(tx, table, &keys).await?;
	lock_order::queries::query_optional_model(
		tx,
		table,
		keys,
		LockMode::NoKeyUpdate,
		behavior,
		// orm-query-exception: lock only the expected state before the decision or recheck write.
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Review::table_name())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("status").eq(expected.to_owned()))
			.to_owned(),
	)
	.await?
	.ok_or_else(|| Error::Conflict("Completion Review decision changed".into()))
}

pub(crate) async fn decide(
	access: &mut Access,
	id: Uuid,
	input: &CompletionReviewDecisionRequest,
) -> Result<CardCompletionReview> {
	let review = read(access.tx.as_mut(), id).await?;
	authorize(access, &review).await?;
	if review.thread_revision != input.expected_revision() {
		return Err(Error::Conflict("Completion Review revision changed".into()));
	}
	let (status, detail) = match input {
		CompletionReviewDecisionRequest::Approve { .. } if review.status == "pending" => {
			("approved", None)
		}
		CompletionReviewDecisionRequest::RequestChanges { feedback, .. }
			if matches!(
				review.status.as_str(),
				"pending" | "conflict" | "verification_failed"
			) =>
		{
			if feedback.trim().is_empty() {
				return Err(Error::Invalid(
					"Feedback is required when requesting changes".into(),
				));
			}
			("changes_requested", Some(feedback.clone()))
		}
		_ => {
			return Err(Error::Conflict(
				"Completion Review cannot accept this decision".into(),
			));
		}
	};
	let mut review = lock_review(access.tx.as_mut(), id, &review.status).await?;
	HumanRequest::require_active_run(access.tx.as_mut(), review.run_id).await?;
	// Re-read the continuation under the Run lock. A cancellation or handback
	// racing the authority check must roll back the decision and its wake.
	let run = crate::apps::execution::models::Run::read_in(
		access.tx.as_mut(),
		review.run_id,
		Some(review.thread_id),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	require_wait(&run, &review)?;
	review.status = status.into();
	review.updated_at = Utc::now();
	review.decided_at = Some(review.updated_at);
	review.decided_by = Some(access.identity.subject.clone());
	review.detail = detail;
	Review::objects()
		.save_with_executor(access.tx.as_mut(), &review)
		.await
		.map_err(FrameworkError::from)?;
	if status == "changes_requested" {
		crate::apps::drives::jobs::review::withdraw(
			access.tx.as_mut(),
			&review.tenant,
			review.run_id,
		)
		.await?;
	}
	RunInput::request_wake(access.tx.as_mut(), review.run_id, "completion_review").await?;
	card(&review)
}

pub(crate) async fn repark(
	tx: &mut Transaction,
	id: Uuid,
	conflict: bool,
	detail: &str,
) -> Result<()> {
	let status = if conflict {
		"conflict"
	} else {
		"verification_failed"
	};
	let mut review = lock_review(tx.as_mut(), id, "approved").await?;
	review.status = status.into();
	review.detail = Some(detail.to_owned());
	review.updated_at = Utc::now();
	Review::objects()
		.save_with_executor(tx.as_mut(), &review)
		.await
		.map_err(FrameworkError::from)?;
	Ok(())
}

/// Retire open Completion Reviews belonging to a cancelled or restarted Run
/// so a continued Card can open a fresh review for its next attempt.
pub(crate) async fn retire_for_run(
	tx: &mut dyn TransactionExecutor,
	run_id: Uuid,
	reason: &str,
) -> Result<()> {
	let now = Utc::now();
	for mut row in Review::objects()
		.filter(Review::field_run_id().eq(run_id))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if matches!(
			row.status.as_str(),
			"pending" | "approved" | "conflict" | "verification_failed"
		) {
			row.status = "retired".into();
			row.detail = Some(reason.to_owned());
			row.updated_at = now;
			Review::objects()
				.save_with_executor(tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			RunInput::request_wake(tx, row.run_id, "completion_review").await?;
		}
	}
	Ok(())
}

/// Retire obsolete open reviews on a Task (for example after a Goal edit).
pub(crate) async fn retire_for_task(
	tx: &mut dyn TransactionExecutor,
	task_id: Uuid,
	reason: &str,
) -> Result<()> {
	let now = Utc::now();
	for mut row in Review::objects()
		.filter(Review::field_root_task_id().eq(task_id))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if matches!(
			row.status.as_str(),
			"pending" | "approved" | "conflict" | "verification_failed"
		) {
			row.status = "retired".into();
			row.detail = Some(reason.to_owned());
			row.updated_at = now;
			Review::objects()
				.save_with_executor(tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			RunInput::request_wake(tx, row.run_id, "completion_review").await?;
		}
	}
	Ok(())
}

async fn retire_open_for_thread(
	tx: &mut dyn TransactionExecutor,
	thread_id: Uuid,
	except_key: &str,
	reason: &str,
) -> Result<()> {
	let now = Utc::now();
	for mut row in Review::objects()
		.filter(Review::field_thread_id().eq(thread_id))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if row.completion_key != except_key
			&& matches!(
				row.status.as_str(),
				"pending" | "conflict" | "verification_failed"
			) {
			row.status = "retired".into();
			row.detail = Some(reason.to_owned());
			row.updated_at = now;
			Review::objects()
				.save_with_executor(tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			RunInput::request_wake(tx, row.run_id, "completion_review").await?;
		}
	}
	Ok(())
}
