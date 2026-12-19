//! Document-based memory read validity and run-association helpers.
use super::access::Lease;
use crate::{Error, Result, database::native};
use aidash_domain::{RunMetadata, semantic::Failure};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

enum RunAssociation<'a> {
	Correction,
	Exact(Uuid),
	Requester(&'a str),
}

async fn has_associated_run(
	lease: &mut Lease<'_>,
	thread: Uuid,
	message: Uuid,
	cap: usize,
	association: RunAssociation<'_>,
) -> Result<bool> {
	let mut inputs = Query::select();
	inputs
		.column(Alias::new("run_id"))
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("message_id").eq(Expr::value(message)));
	match association {
		RunAssociation::Correction => {
			use aidash_domain::run_input::{CHANNEL_MESSAGE_PREFIX, THREAD_CONTINUATION_PREFIX};
			inputs
				.and_where(Expr::col("reference_only").eq(false))
				.and_where(
					Expr::col("idempotency_key").not_like(format!("{CHANNEL_MESSAGE_PREFIX}%")),
				)
				.and_where(
					Expr::col("idempotency_key").not_like(format!("{THREAD_CONTINUATION_PREFIX}%")),
				);
		}
		RunAssociation::Exact(run) => {
			inputs.and_where(Expr::col("run_id").eq(Expr::value(run)));
		}
		RunAssociation::Requester(user) => {
			inputs.and_where(
				Expr::col("run_id").in_subquery(
					Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("authorization_execution"))
						.and_where(Expr::col("root_subject").eq(user))
						.to_owned(),
				),
			);
		}
	}
	let runs: Vec<RunMetadata> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("id").in_subquery(inputs))
			.limit(cap.saturating_add(1) as u64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if runs.len() > cap {
		return Err(Error::Conflict(
			"memory Run associations exceed their bound".into(),
		));
	}
	let access = lease.access().ok_or(Error::Forbidden)?;
	for metadata in runs {
		if Box::pin(access.run_visible(metadata)).await? {
			return Ok(true);
		}
	}
	Ok(false)
}

pub(super) async fn is_correction(
	lease: &mut Lease<'_>,
	thread: Uuid,
	message: Uuid,
	cap: usize,
) -> Result<bool> {
	has_associated_run(lease, thread, message, cap, RunAssociation::Correction).await
}

/// A Run depends on Built-in Memory only after at least one document read was recorded.
pub(crate) async fn has_reads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("document_id"))
			.from(Alias::new("memory_document_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}

/// Built-in Memory document dependencies are validated on every walk via `check_documents`.
/// Legacy private-bank gating for retired non-Built-in providers no longer applies.
pub(crate) async fn requires_bank_read(
	_access: &mut crate::authorization::access::Access,
	_run: Uuid,
) -> Result<bool> {
	Ok(false)
}

pub(crate) async fn invalidity(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	check_documents(lease, run_id).await
}

async fn check_documents(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	if let Some(access) = lease.access()
		&& !crate::apps::knowledge::services::memory_lookup::visible(
			access,
			super::memory_lookup::Reader::Run(run_id),
			None,
		)
		.await?
	{
		return Ok(Some(Failure::Authority));
	}
	Ok(None)
}

pub(crate) async fn walk_invalidity(
	lease: &mut Lease<'_>,
	run_id: Uuid,
) -> Result<Option<Failure>> {
	if let Some(access) = lease.access()
		&& access.read_run != Some(run_id)
	{
		access.memory_cause = None;
	}
	check_documents(lease, run_id).await
}

pub(crate) async fn walk_visible(lease: &mut Lease<'_>, run_id: Uuid) -> Result<bool> {
	Ok(walk_invalidity(lease, run_id).await?.is_none())
}
