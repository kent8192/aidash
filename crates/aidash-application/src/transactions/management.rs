//! Live disclosure, immutable ownership and trust changes for every management adapter.
use crate::{Error, Result, ports::transactions::management::ManagementRepository};
use aidash_domain::{
	identity::execution::ExecutionPrincipal,
	transactions::{
		Manifest,
		authority::{Decision, Status},
		coordination::LocalStatus,
		management::Details,
	},
};
use futures_util::{StreamExt, stream};
use uuid::Uuid;

/// Transactions are Tenant content: only a Subject submits, lists, reads or
/// aborts them (#484).
pub async fn submit(
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	manifest: &Manifest,
) -> Result<Status> {
	repository.submit_subject(identity, manifest).await
}

pub async fn list(
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	authority_pool_size: usize,
) -> Result<Vec<Status>> {
	let mut visible = Vec::new();
	let mut cursor = None;
	loop {
		let rows = repository.candidates(identity, cursor).await?;
		let exhausted = rows.len() < 200;
		let mut checked = stream::iter(rows.into_iter().map(|row| async move {
			let result = repository
				.authorize(identity, &row, "transaction.read")
				.await;
			(row, result)
		}))
		// Each authority check can open a control transaction. Leave half for other transitions.
		.buffered((authority_pool_size / 2).max(1));
		while let Some((row, result)) = checked.next().await {
			cursor = Some((row.created_at, row.id));
			match result {
				Ok(()) => {}
				Err(
					Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
					| Error::Unauthorized
					| Error::NotFound(_)
					| Error::Upstream(_)
					| Error::Internal(_)
					| Error::Unavailable(_)
					| Error::TransactionPending
					| Error::IdentityStatusUnavailable,
				) => continue,
				Err(error) => return Err(error),
			}
			visible.push(row);
			if visible.len() == 200 {
				break;
			}
		}
		if exhausted || visible.len() == 200 {
			break;
		}
	}
	Ok(visible)
}

pub async fn details(
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	id: Uuid,
) -> Result<Details> {
	repository.require_owner(identity, id).await?;
	let transaction = repository.status(id).await?;
	repository
		.authorize(identity, &transaction, "transaction.read")
		.await?;
	let (participants, history) = repository.history(id).await?;
	Ok(Details {
		transaction,
		participants,
		history,
	})
}

pub async fn abort(
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	id: Uuid,
) -> Result<Status> {
	repository.require_owner(identity, id).await?;
	let state = repository.status(id).await?;
	repository
		.authorize(identity, &state, "transaction.abort")
		.await?;
	repository.status(id).await
}

pub async fn participants(repository: &dyn ManagementRepository) -> Result<Vec<LocalStatus>> {
	repository.participants().await
}

pub async fn decision(
	repository: &dyn ManagementRepository,
	caller: Option<&str>,
	id: Uuid,
) -> Result<Decision> {
	let state = repository.status(id).await?;
	let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
	if !manifest
		.participants
		.iter()
		.any(|participant| Some(participant.node_id.as_str()) == caller)
	{
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	// A participant sees the decision bound to the digest, never the manifest.
	Ok(state.decision())
}

#[cfg(test)]
mod tests;
