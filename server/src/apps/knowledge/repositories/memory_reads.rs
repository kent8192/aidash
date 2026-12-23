//! What a Run's reads of Built-in Memory rest on, and which messages correct one.
use super::access::Lease;
use crate::{Error, Result, database::native};
use aidash_domain::{
	RunMetadata,
	run_input::{CHANNEL_MESSAGE_PREFIX, THREAD_CONTINUATION_PREFIX},
	semantic::Failure,
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// Whether a visible Run of the Thread took `message` as direct input, rather
/// than as a Channel message or a continued Thread.
pub(super) async fn is_correction(
	lease: &mut Lease<'_>,
	thread: Uuid,
	message: Uuid,
	cap: usize,
) -> Result<bool> {
	// orm-query-exception: another statement embeds it as a subquery
	let inputs = Query::select()
		.column(Alias::new("run_id"))
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("message_id").eq(Expr::value(message)))
		.and_where(Expr::col("reference_only").eq(false))
		.and_where(Expr::col("idempotency_key").not_like(format!("{CHANNEL_MESSAGE_PREFIX}%")))
		.and_where(Expr::col("idempotency_key").not_like(format!("{THREAD_CONTINUATION_PREFIX}%")))
		.to_owned();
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
	let access = lease.require_access()?;
	for metadata in runs {
		if Box::pin(access.run_visible(metadata)).await? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Why the Run's document reads no longer hold for the current reader, or `None`
/// while they do.
pub(crate) async fn invalidity(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	if let Some(access) = lease.access()
		// The state batch already read which Runs have any document read.
		&& access.state_memory_reads(run_id) != Some(false)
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
