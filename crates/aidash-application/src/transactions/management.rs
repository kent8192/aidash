//! Live disclosure, immutable ownership and trust changes for every management adapter.
use crate::{
	Error, OutsideTx, Result, TaskGroup, ports::transactions::management::ManagementRepository,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::execution::ExecutionPrincipal,
	transactions::{
		Manifest,
		authority::{Decision, Status},
		coordination::LocalStatus,
		management::Details,
	},
};
use std::sync::Arc;
use tokio::sync::Semaphore;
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
	outside: &mut OutsideTx,
	repository: Arc<dyn ManagementRepository>,
	identity: &ExecutionPrincipal,
	authority_pool_size: usize,
) -> Result<Vec<Status>> {
	let mut visible = Vec::new();
	let mut cursor = None;
	// Each authority check can open a control transaction. Leave half for other transitions.
	let semaphore = Arc::new(Semaphore::new((authority_pool_size / 2).max(1)));
	loop {
		let rows = repository.candidates(outside, identity, cursor).await?;
		let exhausted = rows.len() < 200;
		let mut group = TaskGroup::new();
		for row in rows {
			let repository = Arc::clone(&repository);
			let identity = identity.clone();
			let semaphore = Arc::clone(&semaphore);
			group.spawn_root(outside, move |child| {
				Box::pin(async move {
					let _permit = semaphore
						.acquire_owned()
						.await
						.expect("transaction management semaphore remains open");
					let result = repository
						.authorize(child, &identity, &row, "transaction.read")
						.await;
					(row, result)
				})
			});
		}
		for item in group.join_all_ordered().await {
			item.apply_refusal_note();
			let (row, result) = item.value;
			cursor = Some((row.created_at, row.id));
			match result {
				Ok(()) => {}
				Err(
					Error::ForbiddenBecause(_)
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
	outside: &mut crate::OutsideTx,
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	id: Uuid,
) -> Result<Details> {
	repository.require_owner(outside, identity, id).await?;
	let transaction = repository.status(outside, id).await?;
	repository
		.authorize(outside, identity, &transaction, "transaction.read")
		.await?;
	let (participants, history) = repository.history(outside, id).await?;
	Ok(Details {
		transaction,
		participants,
		history,
	})
}

pub async fn abort(
	outside: &mut crate::OutsideTx,
	repository: &dyn ManagementRepository,
	identity: &ExecutionPrincipal,
	id: Uuid,
) -> Result<Status> {
	repository.require_owner(outside, identity, id).await?;
	let state = repository.status(outside, id).await?;
	repository
		.authorize(outside, identity, &state, "transaction.abort")
		.await?;
	repository.status(outside, id).await
}

pub async fn participants(
	outside: &mut crate::OutsideTx,
	repository: &dyn ManagementRepository,
) -> Result<Vec<LocalStatus>> {
	repository.participants(outside).await
}

pub async fn decision(
	outside: &mut crate::OutsideTx,
	repository: &dyn ManagementRepository,
	caller: Option<&str>,
	id: Uuid,
) -> Result<Decision> {
	let state = repository.status(outside, id).await?;
	let manifest: Manifest = serde_json::from_value(state.manifest.clone())?;
	if !manifest
		.participants
		.iter()
		.any(|participant| Some(participant.node_id.as_str()) == caller)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	// A participant sees the decision bound to the digest, never the manifest.
	Ok(state.decision())
}

#[cfg(test)]
mod tests;
