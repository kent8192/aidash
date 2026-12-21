//! Keep cancellation possible after credential or source authority is revoked.
use crate::{Result, ports::capabilities::withdrawal::OperationWithdrawalRepository};
use aidash_domain::capabilities::operations::withdrawal::WriterStop;
use uuid::Uuid;
/// End an operation whose authority is gone. A dispatched operation is marked
/// withdrawn, as `cancelling`, in a commit of its own before the Runner is asked
/// to stop it: Egress refuses a stream from that row, so a Runner that cannot be
/// reached leaves nothing running on the revoked authority. The marker releases
/// the locks, so the stop's outcome is applied under fresh ones to whatever the
/// row is by then.
pub async fn withdraw(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationWithdrawalRepository,
	area: Uuid,
	operation: Uuid,
) -> Result<()> {
	let scope = repository.lock(area, operation).await?;
	let snapshot = scope.snapshot();
	if !snapshot.active() {
		return Ok(());
	}
	if snapshot.never_dispatched() {
		return scope.commit(snapshot.change(WriterStop::Confirmed)).await;
	}
	if snapshot.marked_withdrawn() {
		scope.finish_read().await?;
	} else {
		scope
			.commit(snapshot.change(WriterStop::Unconfirmed))
			.await?;
	}
	let reply = repository
		.cancel(
			outside,
			snapshot.operation_id,
			snapshot.undelivered_refusal(),
		)
		.await?;
	let stop = WriterStop::from_reply(&reply);
	if stop == WriterStop::Unconfirmed {
		// The marker already says so, and the sweep goes on asking the Runner.
		return Ok(());
	}
	let scope = repository.lock(area, operation).await?;
	let settled = scope.snapshot();
	if !settled.active() {
		// A pass of the sweep ended it while the Runner was being asked.
		return Ok(());
	}
	let mut change = settled.change(stop);
	if settled.kind == aidash_domain::external_agent::TOOL {
		if reply["history_truncated"] == true {
			change.result["history_truncated"] = serde_json::json!(true);
		}
		if !reply["recovered_exchange_id"].is_null() {
			change.result["recovered_exchange_id"] = reply["recovered_exchange_id"].clone();
			if change.result["history_recovery"] != "replayed" {
				change.result["history_recovery"] = serde_json::json!("partial");
			}
		}
	}
	scope.commit(change).await
}
/// A durable Node deletion owns this exact operation. Unlike authority withdrawal,
/// it must also stop terminal/uncertain writers without rewriting their outcome.
pub async fn stop_captured_writer(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationWithdrawalRepository,
	area: Uuid,
	operation: Uuid,
) -> Result<()> {
	let scope = repository.lock(area, operation).await?;
	let snapshot = scope.snapshot();
	if aidash_domain::capabilities::operations::withdrawal::safe_to_erase(
		&snapshot.state,
		&snapshot.result,
		snapshot.runner_instance.as_deref(),
	) {
		return Ok(());
	}
	if snapshot.never_dispatched() && snapshot.runner_instance.is_some() && !snapshot.pod {
		return Err(crate::Error::Conflict(
			"prepared writer has an unexpected runner instance".into(),
		));
	}
	let (scope, stop) = if (!snapshot.active() && snapshot.result["termination_confirmed"] == true)
		|| (snapshot.never_dispatched() && snapshot.runner_instance.is_none())
	{
		(scope, WriterStop::Confirmed)
	} else {
		scope.finish_read().await?;
		let stop = if snapshot.pod {
			// A Pod operation is stopped through the Pod runtime, which confirms the
			// stop only from the Runner's own answer for it (#745).
			WriterStop::from_reply(
				&repository
					.cancel(outside, snapshot.operation_id, None)
					.await?,
			)
		} else {
			let instance = snapshot.runner_instance.as_deref().ok_or_else(|| {
				crate::Error::Conflict("captured writer has no original runner instance".into())
			})?;
			repository
				.cancel_bound(
					outside,
					snapshot.operation_id,
					&snapshot.digest,
					instance,
					snapshot.undelivered_refusal(),
				)
				.await?
		};
		let current = repository.lock(area, operation).await?;
		if current.snapshot() != snapshot {
			return current.finish_read().await;
		}
		(current, stop)
	};
	let mut change = if snapshot.active() {
		snapshot.change(stop)
	} else {
		snapshot.confirm_terminal_stop(stop != WriterStop::Unconfirmed)
	};
	// A Pod operation has no `/v1` receipt to acknowledge: the Pod runtime's
	// confirmed stop is the whole proof, so the row becomes erasable (#745).
	if snapshot.pod && stop != WriterStop::Unconfirmed {
		change.result["runner_acknowledged"] = serde_json::json!(true);
	}
	scope.commit(change).await
}
#[cfg(test)]
mod tests;
