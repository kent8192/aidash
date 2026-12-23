//! A Correction Request binds exact files to a visible Completion Message or,
//! for an already-closed Root, starts a new Thread that names the original
//! Deliverables without reopening the closed one (ADR 0173, ADR 0253, #1510).
use super::lineage::{self, outputs};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_domain::{
	Message, Task, TaskStatus,
	deliverable::{
		ClosedRootCorrectionRequest, Correction, CorrectionRequest, DriveVersionRef,
		require_published,
	},
	settlement::{DeliverableBinding, DeliverableId, LineageGraph},
};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use std::collections::BTreeSet;
use uuid::Uuid;

/// The result a Correction Request is about, after its source was checked.
pub(crate) struct Corrected {
	pub thread: Uuid,
	pub task: Uuid,
	pub message: Option<Uuid>,
}

/// Check what `request` names against records the caller can read. Nothing it
/// names may lie outside the result it corrects.
pub(crate) async fn corrected(
	access: &mut Access,
	thread: Uuid,
	request: &Correction,
) -> Result<Corrected> {
	match request {
		Correction::Completion(request) => {
			let message = source(access, thread, request).await?;
			let completion = message.completion.ok_or_else(not_a_completion)?;
			Ok(Corrected {
				thread,
				task: completion.task_id,
				message: Some(message.id),
			})
		}
		Correction::ClosedRoot(request) => {
			let root = closed_root_source(access, request).await?;
			Ok(Corrected {
				thread: root.thread_id,
				task: root.id,
				message: request.completion_message_id,
			})
		}
	}
}

fn not_a_completion() -> Error {
	Error::Invalid("A Correction Request must name a Completion Message".into())
}

fn outside_the_result() -> Error {
	Error::Invalid("Select only Deliverables of the result you are correcting".into())
}

async fn completion_message(access: &mut Access, thread: Uuid, message: Uuid) -> Result<Message> {
	let record = access.thread_record(thread, "message", message).await?;
	let message: Message = serde_json::from_value(record)?;
	if message.completion.is_none() {
		return Err(not_a_completion());
	}
	Ok(message)
}

/// Every named ID must be one that `message` handed over.
async fn require_handed_over(
	access: &mut Access,
	message: &Message,
	named: &[DeliverableId],
) -> Result<()> {
	if named.is_empty() {
		return Ok(());
	}
	let tenant = access.identity.tenant.clone();
	let known = outputs::handed_over_by_in(&mut **access.tx, &tenant, message).await?;
	if named.iter().all(|id| known.contains(id)) {
		Ok(())
	} else {
		Err(outside_the_result())
	}
}

pub(crate) async fn source(
	access: &mut Access,
	thread: Uuid,
	request: &CorrectionRequest,
) -> Result<Message> {
	let message = completion_message(access, thread, request.completion_message_id).await?;
	request.validate_source(message.completion.as_ref().ok_or_else(not_a_completion)?)?;
	require_handed_over(access, &message, &request.deliverable_ids).await?;
	Ok(message)
}

/// The completed Root Task behind a closed-Root request, once everything the
/// request names is part of that Root.
async fn closed_root_source(
	access: &mut Access,
	request: &ClosedRootCorrectionRequest,
) -> Result<Task> {
	let absent = || Error::NotFound("closed Thread".into());
	access
		.require_thread(request.root_thread_id, "thread.read")
		.await?;
	let root = super::conducted::latest_root(access, request.root_thread_id)
		.await?
		.ok_or_else(absent)?;
	if !access.task_visible(&root).await? {
		return Err(absent());
	}
	let tenant = access.identity.tenant.clone();
	let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root.id).await?;
	if let Some(id) = request.completion_message_id {
		let message = completion_message(access, request.root_thread_id, id).await?;
		require_published(
			&request.drive_versions,
			message.completion.as_ref().ok_or_else(not_a_completion)?,
		)?;
		require_handed_over(access, &message, &request.deliverable_ids).await?;
	} else {
		for id in &request.deliverable_ids {
			require_visible_producer(access, &graph, *id).await?;
		}
	}
	for selected in &request.drive_versions {
		for path in &selected.paths {
			let id = bound_to(&graph, selected, path).ok_or_else(outside_the_result)?;
			if request.completion_message_id.is_none() {
				require_visible_producer(access, &graph, id).await?;
			}
		}
	}
	Ok(root)
}

fn bound_to(graph: &LineageGraph, selected: &DriveVersionRef, path: &str) -> Option<DeliverableId> {
	graph.produced().keys().copied().find(|id| {
		graph.bindings_for(*id).iter().any(|binding| {
			matches!(
				binding,
				DeliverableBinding::DriveVersion { drive_id, version, normalized_path, .. }
					if *drive_id == selected.drive_id
						&& *version == selected.version
						&& normalized_path == path
			)
		})
	})
}

/// A Deliverable of a Task the caller cannot read answers like an unknown one.
async fn require_visible_producer(
	access: &mut Access,
	graph: &LineageGraph,
	id: DeliverableId,
) -> Result<()> {
	let producer = graph
		.produced()
		.get(&id)
		.and_then(|produced| Uuid::parse_str(produced.producer_task()).ok())
		.ok_or_else(outside_the_result)?;
	// `task.read` does not ask for the Thread, so both are checked.
	let readable = match access.task_read(producer).await {
		Ok(task) => access.allowed(task.thread_id, "thread.read").await,
		Err(error) => Err(error),
	};
	match readable {
		Ok(true) => Ok(()),
		Ok(false) => Err(outside_the_result()),
		Err(error) if error.is_forbidden() || matches!(error, Error::NotFound(_)) => {
			Err(outside_the_result())
		}
		Err(error) => Err(error),
	}
}

/// Each named ID must stand for a file the caller can read now. The request may
/// name an ID without the version it was published as, so the check of the named
/// versions does not cover it.
async fn require_readable(
	access: &mut Access,
	thread: Uuid,
	named: &[DeliverableId],
) -> Result<()> {
	if named.is_empty() {
		return Ok(());
	}
	let tenant = access.identity.tenant.clone();
	let root = lineage::owning_root_task_id_of_thread_in(&mut **access.tx, &tenant, thread)
		.await?
		.ok_or_else(outside_the_result)?;
	let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root).await?;
	for id in named {
		let (mut placed, mut readable) = (false, false);
		for binding in graph.bindings_for(*id) {
			let read = match binding {
				DeliverableBinding::DriveVersion {
					drive_id,
					version,
					normalized_path,
					..
				} => {
					let file = DriveVersionRef {
						drive_id: *drive_id,
						version: *version,
						paths: vec![normalized_path.clone()],
					};
					crate::apps::drives::repository::correction_files_for_versions(
						access,
						&[file],
						None,
					)
					.await
					.map(|_| true)
				}
				DeliverableBinding::ThreadAttachment {
					thread_id,
					attachment_id,
					..
				} => access
					.readable_attachment(*thread_id, *attachment_id)
					.await
					.map(|attachment| attachment.is_some()),
				// The other places belong to the Task that made it, whose result
				// the caller was already checked to read.
				_ => continue,
			};
			placed = true;
			match read {
				Ok(true) => {
					readable = true;
					break;
				}
				Ok(false) => {}
				Err(error) if error.is_forbidden() || matches!(error, Error::NotFound(_)) => {}
				Err(error) => return Err(error),
			}
		}
		if placed && !readable {
			return Err(outside_the_result());
		}
	}
	Ok(())
}

/// Check a new Correction Request before its Task is written. A closed Root is
/// corrected only from a Thread of its own, so the closed one stays as it is.
pub(crate) async fn admit(
	access: &mut Access,
	thread: Uuid,
	input: &aidash_domain::NewTask,
	request: &Correction,
) -> Result<()> {
	if let Correction::ClosedRoot(request) = request {
		if input.parent_id.is_some()
			|| !input.dependencies.is_empty()
			|| super::conducted::latest_root(access, thread)
				.await?
				.is_some()
		{
			return Err(Error::Invalid(
				"Correct a closed Thread's result by starting a new Thread for the correction"
					.into(),
			));
		}
		require_closed(access, request.root_thread_id).await?;
	}
	let corrected = corrected(access, thread, request).await?;
	if matches!(request, Correction::ClosedRoot(_))
		&& access.task_read(corrected.task).await?.status != TaskStatus::Completed
	{
		return Err(Error::Conflict(
			"Only a Thread that met its Goal takes a correction after it closed".into(),
		));
	}
	crate::apps::drives::repository::correction_files_for_versions(
		access,
		request.drive_versions(),
		None,
	)
	.await?;
	require_readable(access, corrected.thread, request.deliverable_ids()).await
}

async fn require_closed(access: &mut Access, thread: Uuid) -> Result<()> {
	access.require_thread(thread, "thread.read").await?;
	let closed: Option<Option<DateTime<Utc>>> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("closed_at"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.and_where(Expr::col("card_thread_id").is_null())
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	match closed {
		Some(Some(_)) => Ok(()),
		Some(None) => Err(Error::Conflict(
			"This Thread is still open; ask for the correction in it".into(),
		)),
		None => Err(Error::NotFound("closed Thread".into())),
	}
}

/// Taint exactly what the correction names, in the transaction that created its
/// Task, and wake the Conductor of each affected Root that still works. A closed
/// Root is never written; the event stays in the correcting Thread.
pub(crate) async fn record_taint(
	access: &mut Access,
	store: &Store,
	task: &Task,
	request: &Correction,
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let (event, reason) = match request {
		Correction::Completion(_) => (
			Uuid::new_v5(&task.id, b"human_correction_request"),
			lineage::format_reason_or_default(&task.description, "Human Correction Request"),
		),
		Correction::ClosedRoot(request) => (
			Uuid::new_v5(&task.id, b"closed_root_human_correction_request"),
			lineage::format_reason_or_default(
				&request.reason,
				"Closed-Root Human Correction Request",
			),
		),
	};
	let taints = lineage::apply_correction_request_in(
		&mut **access.tx,
		&tenant,
		event,
		task.id,
		request.drive_versions(),
		request.deliverable_ids(),
		&reason,
		Utc::now(),
	)
	.await?;
	if taints.is_empty() {
		return Ok(());
	}
	if let Correction::ClosedRoot(request) = request {
		crate::apps::execution::models::event_records::append(
			access.tx.as_mut(),
			Some(task.thread_id),
			"lineage.taint_confirmed",
			json!({
				"correction_task_id": task.id,
				"closed_root_thread_id": request.root_thread_id,
				"taint_count": taints.len(),
			}),
		)
		.await?;
	}
	let own_root =
		lineage::root_task_id_of_thread_in(&mut **access.tx, &tenant, task.thread_id).await?;
	let roots: BTreeSet<Uuid> = taints.iter().map(|(root, _)| *root).collect();
	for root in roots {
		let named: Vec<String> = taints
			.iter()
			.filter(|(tainted, _)| *tainted == root)
			.map(|(_, taint)| taint.deliverable_id.as_uuid().to_string())
			.collect();
		// Another Root's Conductor may not be able to read this Thread, so it hears
		// only what became unusable.
		let place = if own_root == Some(root) {
			format!(" in Task {}", task.id)
		} else {
			String::new()
		};
		crate::authorization::execution::conductor::taint::wake_root(
			access.tx.native_mut(),
			store,
			root,
			&format!(
				"A person asked for a correction{place}. Tainted Deliverables: {}. Unstarted consumers, their reuse and your own completion are held until you replace them or waive the taint; running Tasks continue.",
				named.join(", ")
			),
			format!("correction-taint:{root}:{}", task.id),
		)
		.await?;
	}
	Ok(())
}
