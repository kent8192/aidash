//! A Correction Request binds exact files to a visible Completion Message or,
//! for an already-closed Goal-Met Root, enters through a dedicated correction
//! Thread referencing original DeliverableIds without reopening the closed
//! Thread (ADR 0173, ADR 0253, #1510).
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_domain::{
	Message, NewTask, Task,
	deliverable::{CLOSED_ROOT_CORRECTION, ClosedRootCorrectionRequest, CorrectionRequest},
	nodes::NodeName,
	settlement::{ForbiddenReason, TaintRecord},
};
use chrono::Utc;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use uuid::Uuid;

pub(crate) async fn source(
	access: &mut Access,
	thread: Uuid,
	request: &CorrectionRequest,
) -> Result<Message> {
	let record = access
		.thread_record(thread, "message", request.completion_message_id)
		.await?;
	let message: Message = serde_json::from_value(record)?;
	let completion = message.completion.as_ref().ok_or_else(|| {
		Error::Invalid("A Correction Request must name a Completion Message".into())
	})?;
	request.validate_source(completion)?;
	Ok(message)
}

/// Apply confirmed Deliverable Taint inside the same transaction that created
/// a human Correction Request task. Only deliverables bound to the exact
/// `(drive_id, version, normalized_path)` or explicitly listed `deliverable_ids`
/// are tainted.
pub(crate) async fn apply_taint_for_correction(
	access: &mut Access,
	correction_task_id: Uuid,
	request: &CorrectionRequest,
	reason_text: &str,
) -> Result<Vec<(Uuid, TaintRecord)>> {
	let tenant = access.identity.tenant.clone();
	let source_event_id = Uuid::new_v5(&correction_task_id, b"human_correction_request");
	let reason = super::lineage::format_reason_or_default(reason_text, "Human Correction Request");
	super::lineage::apply_correction_request_in(
		&mut **access.tx,
		&tenant,
		source_event_id,
		correction_task_id,
		&request.drive_versions,
		&request.deliverable_ids,
		&reason,
		Utc::now(),
	)
	.await
}

/// Dedicated entry point for a human Correction Request targeting a
/// Deliverable of an already-closed Goal-Met Root (ADR 0173, ADR 0253, #1510).
///
/// Creates a new Thread and correction Task referencing the original
/// `DeliverableId`s and/or Drive versions without writing to, unlocking, or
/// reopening the closed Thread, and records confirmed Deliverable Taint on the
/// closed Root's append-only lineage log so its Card and Reports show taint.
pub(crate) async fn create_closed_root_correction(
	access: &mut Access,
	store: &Store,
	scratch_policy: &crate::config::ScratchOperatorPolicy,
	request: &ClosedRootCorrectionRequest,
	mut input: NewTask,
	key: Option<&str>,
) -> Result<(Uuid, Task, Vec<(Uuid, TaintRecord)>)> {
	if access.read_run.is_some()
		|| access.read_grant.is_some()
		|| !crate::apps::identity::repositories::approval_preferences::is_person(
			&access.snapshot.bundle,
			&access.identity.subject,
		) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	request.validate()?;
	access
		.require_thread(request.root_thread_id, "thread.read")
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let node_raw: String = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("node"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
			.and_where(Expr::col("id").eq(Expr::value(request.root_thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?
	.ok_or_else(|| Error::NotFound("closed root thread".into()))?;
	let node = NodeName::parse(&node_raw)?;
	if !request.drive_versions.is_empty() {
		crate::apps::drives::repository::correction_files_for_versions(
			access,
			&request.drive_versions,
			None,
		)
		.await?;
	}
	let mut services = super::scratch::NativeScratchServices {
		policy: scratch_policy,
	};
	let mut scratch = super::scratch::ScratchAdapter {
		access,
		services: &mut services,
		person_override: None,
	};
	let scratch_id =
		aidash_application::scratch::select_for_thread(&mut scratch, &node, None, Utc::now())
			.await?;
	let new_thread_id = Uuid::now_v7();
	store
		.create_thread_in(
			&mut access.tx,
			crate::store::ThreadInsert {
				card_thread_id: None,
				id: new_thread_id,
				tenant: &tenant,
				node: &node,
				title: &input.title,
				scratch_space_id: scratch_id,
				created_by: &subject,
			},
		)
		.await?;
	store
		.record_thread_tenant_in(&mut access.tx, new_thread_id, &tenant, &subject)
		.await?;
	if !input.requirements.is_object() {
		input.requirements = json!({});
	}
	input
		.requirements
		.as_object_mut()
		.expect("requirements object")
		.insert(
			CLOSED_ROOT_CORRECTION.into(),
			serde_json::to_value(request)?,
		);
	let task = store
		.create_cited_task_in(&mut access.tx, new_thread_id, &input, &subject, key)
		.await?;
	let source_event_id = Uuid::new_v5(&task.id, b"closed_root_human_correction_request");
	let reason = super::lineage::format_reason_or_default(
		&request.reason,
		"Closed-Root Human Correction Request",
	);
	let taints = super::lineage::apply_correction_request_in(
		&mut **access.tx,
		&tenant,
		source_event_id,
		task.id,
		&request.drive_versions,
		&request.deliverable_ids,
		&reason,
		Utc::now(),
	)
	.await?;
	if !taints.is_empty() {
		// Record audit event on the NEW correction Thread, never mutating the
		// closed Root Thread's events or revision (ADR 0173).
		crate::apps::execution::models::event_records::append(
			access.tx.as_mut(),
			Some(new_thread_id),
			"lineage.taint_confirmed",
			json!({
				"correction_task_id": task.id,
				"closed_root_thread_id": request.root_thread_id,
				"taint_count": taints.len(),
			}),
		)
		.await?;
	}
	Ok((new_thread_id, task, taints))
}

/// Public service entry point opening a viewer-scoped authorization transaction
/// for a closed-Root human Correction Request (ADR 0173, ADR 0253, #1510).
pub async fn submit_closed_root_correction(
	store: &Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	scratch_policy: &crate::config::ScratchOperatorPolicy,
	request: &ClosedRootCorrectionRequest,
	input: NewTask,
	key: Option<&str>,
) -> Result<(Uuid, Task, Vec<(Uuid, TaintRecord)>)> {
	let mut access = Access::begin(store, identity).await?;
	let result =
		create_closed_root_correction(&mut access, store, scratch_policy, request, input, key)
			.await;
	access.finish(result).await
}
