//! Durable admission and settlement prevent duplicate provider dispatches.
use crate::{
	Error, Result,
	ports::generation::dispatch::{GenerationDispatchRepository, GenerationDispatchSettlement},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	generation::{
		dispatch::{FinalizeInput, Input, Record},
		remote::{Finalization, Reserved},
	},
	semantic::Failure,
};
use serde_json::json;
use uuid::Uuid;

pub fn verify_prepared(record: &Record, input: &Input, peer: &str, digest: &str) -> Result<()> {
	if record.digest != digest
		|| record.boundary != input.boundary
		|| record.peer_node != peer
		|| record.usage != json!(input.usage)
	{
		return Err(Error::Conflict("provider admission binding changed".into()));
	}
	if record.state != aidash_domain::generation::lifecycle::DispatchState::Preparing {
		return Err(Error::RemoteSemantic(Failure::Pending));
	}
	Ok(())
}

pub async fn prepare(
	repository: &dyn GenerationDispatchRepository,
	input: &Input,
	peer: &str,
) -> Result<()> {
	input.usage.validate()?;
	if input.usage.dispatcher_node != repository.node_id() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if serde_json::to_vec(&input.boundary)?.len() > 65536 {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	let digest = input.usage.digest()?;
	repository.prepare(input, peer, &digest).await
}

pub async fn bound(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationDispatchRepository,
	input: &Input,
) -> Result<Record> {
	let record = repository
		.record(outside, input.usage.attempt_id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if record.digest != input.usage.digest()?
		|| record.boundary != input.boundary
		|| record.usage != json!(input.usage)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(record)
}

pub async fn admitted(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationDispatchRepository,
	input: &Input,
	receipts: &[Reserved],
) -> Result<()> {
	if repository.admit(outside, input, receipts).await? != 1 {
		return Err(Error::RemoteSemantic(Failure::Pending));
	}
	Ok(())
}

/// Persist the terminal decision before issuing any refund to either owner.
pub async fn finish(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationDispatchRepository,
	settlement: &dyn GenerationDispatchSettlement,
	input: &Input,
	result: Finalization,
) -> Result<()> {
	let record = bound(outside, repository, input).await?;
	let (from, state) = aidash_domain::generation::lifecycle::DispatchState::finalization(&result);
	let value = json!(result);
	if repository
		.finalize(outside, input.usage.attempt_id, from, state, &value)
		.await?
		!= 1 && (record.state != state || record.finalization.as_ref() != Some(&value))
	{
		return Err(Error::Conflict(
			"provider dispatch cannot be finalized in this state".into(),
		));
	}
	deliver(outside, repository, settlement, input.usage.attempt_id).await
}

pub async fn deliver(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationDispatchRepository,
	settlement: &dyn GenerationDispatchSettlement,
	attempt: Uuid,
) -> Result<()> {
	let mut visibility = repository.begin_visibility(outside).await?;
	let record = visibility
		.terminal_record(outside, attempt)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let input = FinalizeInput {
		usage: serde_json::from_value(record.usage)?,
		result: serde_json::from_value(
			record
				.finalization
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?,
		)?,
	};
	if record.state
		!= aidash_domain::generation::lifecycle::DispatchState::finalization(&input.result).1
	{
		return Err(Error::Conflict(
			"dispatch receipt does not match finalization".into(),
		));
	}
	let local = settlement.local(outside, &input.usage, &input.result).await;
	drop(visibility);
	if !record.peer_finalized {
		let _ = settlement.peer(outside, &record.peer_node, &input).await?;
		if !matches!(
			&local,
			Ok(()) | Err(Error::RemoteSemantic(Failure::ProviderContract))
		) {
			return local;
		}
		repository.mark_peer_finalized(outside, attempt).await?;
	}
	local
}

/// Replay durable decisions after restart without contacting any provider.
pub async fn reconcile(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationDispatchRepository,
	settlement: &dyn GenerationDispatchSettlement,
) -> Result<()> {
	let mut visibility = repository.begin_visibility(outside).await?;
	visibility.abort_stale_preparations(outside).await?;
	let ids = visibility.pending(outside).await?;
	drop(visibility);
	for id in ids {
		// Each failed delivery remains in the bounded, durable retry outbox.
		let _ = deliver(outside, repository, settlement, id).await;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
