//! Reconciliation batches keep isolated receipts retryable without repeating execution.
use crate::{
	Error, Result,
	ports::capabilities::{processing::OperationProcessingRepository, runner::RunnerTransport},
};
use aidash_domain::capabilities::operations::processing::{journal_lost, storage_blockage};
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const ALLOCATION_RETRY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct ReceiptCursor {
	operation: Uuid,
	allocation: super::pod_usage::Cursor,
	allocation_retry_at: Option<Instant>,
}
pub fn blocked_publication(error: &Error) -> Option<Value> {
	let message = match error {
		Error::Conflict(message) | Error::Domain(aidash_domain::Error::Conflict(message)) => {
			message
		}
		_ => return None,
	};
	storage_blockage(message)
}
pub async fn sweep(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationProcessingRepository,
	runner: &dyn RunnerTransport,
	cursor: &mut ReceiptCursor,
) -> Result<()> {
	if let Some(usage) = repository.pod_usage()
		&& cursor
			.allocation_retry_at
			.is_none_or(|retry_at| Instant::now() >= retry_at)
	{
		cursor.allocation_retry_at = None;
		if let Err(error) = super::pod_usage::sweep(outside, usage, &mut cursor.allocation).await {
			tracing::warn!(%error, "allocation usage delivery pending");
			cursor.allocation_retry_at = Some(Instant::now() + ALLOCATION_RETRY_INTERVAL);
			outside.continue_after(error)?;
		}
	}
	if let Some(pods) = repository.pods()
		&& let Err(error) = super::pod::sweep(outside, pods).await
	{
		tracing::warn!(%error, "pod operation sweep pending");
		outside.continue_after(error)?;
	}
	let ids = repository.active_operations(outside).await?;
	for id in ids {
		if let Err(error) = Box::pin(super::reconciliation::drive(
			outside, repository, runner, id,
		))
		.await
		{
			if let Some(detail) = blocked_publication(&error) {
				repository.storage_blocked(outside, id, detail).await?;
			}
			tracing::warn!(%id,%error,"capability operation reconciliation pending");
			outside.continue_after(error)?;
		}
	}
	if let Err(error) = acknowledge(outside, repository, cursor).await {
		tracing::warn!(%error,"runner receipt acknowledgement pending");
		outside.continue_after(error)?;
	}
	Ok(())
}
pub async fn acknowledge(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationProcessingRepository,
	cursor: &mut ReceiptCursor,
) -> Result<()> {
	let rows = repository.receipts(outside, cursor.operation).await?;
	if rows.is_empty() {
		cursor.operation = Uuid::nil();
	}
	for receipt in rows {
		cursor.operation = receipt.id;
		if !receipt.external_agent {
			continue;
		}
		let health = repository
			.runner_request(outside, "GET", "/v1/health", None)
			.await?;
		if !journal_lost(receipt.runner_instance.as_deref(), &health) {
			let path = crate::external_agent::runner_acknowledgement(receipt.id);
			let reply = repository
				.runner_request(outside, "POST", &path, None)
				.await?;
			if reply["acknowledged"] == true {
				repository.mark_acknowledged(outside, receipt.id).await?;
			}
		}
	}
	Ok(())
}
#[cfg(test)]
mod tests;
