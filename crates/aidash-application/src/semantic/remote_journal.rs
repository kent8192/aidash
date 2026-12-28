//! Attempt admission, retries, durable dispatch and manual recovery share portable journal rules.
use crate::{
	Error, OutsideTx, Result,
	ports::semantic::remote_journal::{JournalRepository, JournalScope, with_journal},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::semantic::{
	Failure,
	remote::{
		Binding, Operation, Receipt,
		journal::{
			Attempt, Claim, ClaimPlan, OperationState as JournalState, Record, claim_plan, retry,
		},
	},
};
use serde_json::{Value, json};
use uuid::Uuid;
fn code(reason: Failure) -> Result<String> {
	serde_json::to_value(reason)?
		.as_str()
		.map(str::to_owned)
		.ok_or(Error::RemoteSemantic(Failure::ProviderContract))
}
pub async fn prepare(
	repository: &dyn JournalRepository,
	outside: &mut OutsideTx,
	operation: &Operation,
	binding: &Binding,
) -> Result<Record> {
	operation.validate()?;
	let digest = operation.digest()?;
	let value = json!({"operation":operation,"semantic":binding});
	with_journal(repository, outside, |scope, _within| {
		Box::pin(async move {
			scope.insert_binding(operation, &digest, &value).await?;
			let record = scope.shared(operation.id).await?;
			if record.home_node != operation.home_node
				|| record.grant_id != operation.grant_id
				|| record.admission_id != operation.admission_id
				|| record.digest != digest
				|| record.binding != value
			{
				return Err(Error::Conflict(
					"semantic operation id already binds different inputs".into(),
				));
			}
			Ok(record)
		})
	})
	.await
}
pub async fn bound(
	outside: &mut crate::OutsideTx,
	repository: &dyn JournalRepository,
	operation: &Operation,
	binding: &Binding,
) -> Result<Record> {
	let record = repository.bound(outside, operation.id).await?;
	matches(&record, operation, binding)?;
	Ok(record)
}
/// The record belongs to this very operation and memory binding.
pub fn matches(record: &Record, operation: &Operation, binding: &Binding) -> Result<()> {
	if record.digest != operation.digest()?
		|| record.binding != json!({"operation":operation,"semantic":binding})
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	Ok(())
}
pub async fn claim(
	repository: &dyn JournalRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<Claim> {
	enum Outcome {
		Ready { receipt: Box<Receipt>, fence: i64 },
		Expired { delay: Option<i64> },
		Attempt(Attempt),
	}
	let outcome = with_journal(repository, outside, |scope, _within| {
		Box::pin(async move {
			let record = scope.locked(id).await?;
			let now = scope.clock().await?;
			match claim_plan(&record, now) {
				ClaimPlan::Ready => {
					let receipt = serde_json::from_value(
						record
							.receipt
							.ok_or(Error::RemoteSemantic(Failure::ProviderContract))?,
					)?;
					return Ok(Outcome::Ready {
						receipt: Box::new(receipt),
						fence: record.fence,
					});
				}
				ClaimPlan::Rejected(failure) => return Err(Error::RemoteSemantic(failure)),
				ClaimPlan::Expired { failures, delay } => {
					if let Some(previous) = record.attempt_id {
						scope.expire_attempt(previous).await?
					}
					let failure = if delay.is_some() {
						Failure::Unavailable
					} else {
						Failure::RetriesExhausted
					};
					let state = JournalState::after_failure(delay);
					scope
						.wait_expired(id, failures, delay, state, &code(failure)?)
						.await?;
					return Ok(Outcome::Expired { delay });
				}
				ClaimPlan::Fresh => {}
			}
			let attempt = Attempt {
				operation_id: id,
				id: Uuid::new_v4(),
				fence: record.fence + 1,
				cycle: record.cycle,
			};
			scope.activate(id, &attempt, &record).await?;
			Ok(Outcome::Attempt(attempt))
		})
	})
	.await?;
	match outcome {
		Outcome::Ready { receipt, fence } => Ok(Claim::Ready { receipt, fence }),
		Outcome::Expired { delay } => Err(Error::RemoteSemantic(if delay.is_some() {
			Failure::Pending
		} else {
			Failure::RetriesExhausted
		})),
		Outcome::Attempt(attempt) => Ok(Claim::Attempt(attempt)),
	}
}
pub async fn dispatched(
	repository: &dyn JournalRepository,
	outside: &mut OutsideTx,
	attempt: &Attempt,
	reservations: &Value,
) -> Result<()> {
	with_journal(repository, outside, |scope, _within| {
		Box::pin(async move {
			scope.current(attempt).await?;
			if scope.dispatched(attempt, reservations).await? != 1 {
				return Err(Error::RemoteSemantic(Failure::Pending));
			}
			Ok(())
		})
	})
	.await
}
/// `corpus_digest` is the Home Thread corpus read before the retrieval; a
/// later reuse step is admitted only while the corpus still has it.
///
/// Native memory rows come before the operation row in the lock hierarchy
/// (ADR 0256), so they are recorded first and roll back with a refused attempt.
pub async fn complete(
	repository: &dyn JournalRepository,
	outside: &mut OutsideTx,
	attempt: &Attempt,
	receipt: &Receipt,
	corpus_digest: &str,
) -> Result<()> {
	with_journal(repository, outside, |scope, _within| {
		Box::pin(async move {
			let record = match scope.current(attempt).await {
				Err(Error::RemoteSemantic(Failure::Pending)) => {
					// A save whose commit reply was lost finds its own attempt stored.
					let stored = scope.locked(attempt.operation_id).await?;
					if stored.state == JournalState::Ready
						&& stored.attempt_id == Some(attempt.id)
						&& stored.fence == attempt.fence
					{
						return Ok(());
					}
					return Err(Error::RemoteSemantic(Failure::Pending));
				}
				record => record?,
			};
			if record.id != receipt.operation_id
				|| record.digest != receipt.operation_digest
				|| record.home_node != receipt.home_node
				|| record.grant_id != receipt.grant_id
				|| record.admission_id != receipt.admission_id
			{
				return Err(Error::RemoteSemantic(Failure::ProviderContract));
			}
			for source in &receipt.sources {
				scope.record_source(receipt, source).await?
			}
			scope.complete_operation(receipt, corpus_digest).await?;
			scope.complete_attempt(attempt).await?;
			Ok(())
		})
	})
	.await
}
pub async fn failed(
	repository: &dyn JournalRepository,
	outside: &mut OutsideTx,
	attempt: &Attempt,
	failure: Failure,
) -> Result<Failure> {
	with_journal(repository, outside, |scope, _within| {
		Box::pin(async move {
			let record = scope.current(attempt).await?;
			let retry = retry(&record, failure);
			let error = code(retry.failure)?;
			scope
				.fail_operation(&record, retry.failures, retry.delay, retry.state, &error)
				.await?;
			scope.fail_attempt(attempt, &error).await?;
			Ok(retry.failure)
		})
	})
	.await
}
pub async fn resume(
	scope: &mut dyn JournalScope,
	grant: Uuid,
	admission: Uuid,
	thread: Uuid,
	actor: &str,
) -> Result<()> {
	for record in scope.resume_records(grant, admission).await? {
		if record.state == JournalState::Invalidated {
			return Err(Error::RemoteSemantic(Failure::Invalidated));
		};
		if record.state == JournalState::Cancelled {
			return Err(Error::RemoteSemantic(Failure::Authority));
		};
		if !record.state.can_retry() {
			continue;
		};
		scope.resume_record(&record).await?;
		scope.event(thread,"semantic.manual_retry",json!({"operation_id":record.id,"grant_id":grant,"admission_id":admission,"cycle":record.cycle+1,"actor":actor,"reason":"authorized_resume"})).await?;
	}
	Ok(())
}
