//! Keep cancellation possible after credential or source authority is revoked.
use crate::{Result, ports::capabilities::withdrawal::OperationWithdrawalRepository};
use aidash_domain::capabilities::operations::withdrawal::{Change, Snapshot, WriterStop};
use serde_json::Value;
use uuid::Uuid;

pub enum WithdrawalPlan {
	Skip,
	Commit(Change),
	Cancel(Snapshot),
}

pub fn plan_withdrawal(snapshot: &Snapshot) -> Result<WithdrawalPlan> {
	if !snapshot.active() {
		return Ok(WithdrawalPlan::Skip);
	}
	if snapshot.never_dispatched() {
		return Ok(WithdrawalPlan::Commit(
			snapshot.change(WriterStop::Confirmed)?,
		));
	}
	if snapshot.marked_withdrawn() {
		Ok(WithdrawalPlan::Cancel(snapshot.clone()))
	} else {
		Ok(WithdrawalPlan::Commit(
			snapshot.change(WriterStop::Unconfirmed)?,
		))
	}
}

pub fn withdrawal_outcome(
	settled: &Snapshot,
	reply: &Value,
	stop: WriterStop,
) -> Result<Option<Change>> {
	if !settled.active() {
		return Ok(None);
	}
	let mut change = settled.change(stop)?;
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
	Ok(Some(change))
}

pub enum CapturedStopPlan {
	Skip,
	Commit(Change),
	Cancel(Snapshot),
}

pub fn plan_captured_stop(snapshot: &Snapshot) -> Result<CapturedStopPlan> {
	if aidash_domain::capabilities::operations::withdrawal::safe_to_erase(
		snapshot.state,
		&snapshot.result,
		snapshot.runner_instance.as_deref(),
	) {
		return Ok(CapturedStopPlan::Skip);
	}
	if snapshot.never_dispatched() && snapshot.runner_instance.is_some() && !snapshot.pod {
		return Err(crate::Error::Conflict(
			"prepared writer has an unexpected runner instance".into(),
		));
	}
	if (!snapshot.active() && snapshot.result["termination_confirmed"] == true)
		|| (snapshot.never_dispatched() && snapshot.runner_instance.is_none())
	{
		let mut change = if snapshot.active() {
			snapshot.change(WriterStop::Confirmed)?
		} else {
			snapshot.confirm_terminal_stop(true)
		};
		if snapshot.pod {
			change.result["runner_acknowledged"] = serde_json::json!(true);
		}
		Ok(CapturedStopPlan::Commit(change))
	} else {
		Ok(CapturedStopPlan::Cancel(snapshot.clone()))
	}
}

pub fn captured_stop_outcome(
	expected: &Snapshot,
	current: &Snapshot,
	stop: WriterStop,
) -> Result<Option<Change>> {
	if current != expected {
		return Ok(None);
	}
	let mut change = if expected.active() {
		expected.change(stop)?
	} else {
		expected.confirm_terminal_stop(stop != WriterStop::Unconfirmed)
	};
	if expected.pod && stop != WriterStop::Unconfirmed {
		change.result["runner_acknowledged"] = serde_json::json!(true);
	}
	Ok(Some(change))
}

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
	let Some(snapshot) = repository
		.prepare_withdrawal(outside, area, operation)
		.await?
	else {
		return Ok(());
	};
	let reply = repository
		.cancel(
			outside,
			snapshot.operation_id,
			snapshot.undelivered_refusal(),
		)
		.await?;
	if WriterStop::from_reply(&reply) == WriterStop::Unconfirmed {
		// The marker already says so, and the sweep goes on asking the Runner.
		return Ok(());
	}
	repository
		.finish_withdrawal(outside, area, operation, &reply)
		.await
}
/// A durable Node deletion owns this exact operation. Unlike authority withdrawal,
/// it must also stop terminal/uncertain writers without rewriting their outcome.
pub async fn stop_captured_writer(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationWithdrawalRepository,
	area: Uuid,
	operation: Uuid,
) -> Result<()> {
	let Some(snapshot) = repository
		.prepare_captured_stop(outside, area, operation)
		.await?
	else {
		return Ok(());
	};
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
	repository
		.finish_captured_stop(outside, area, operation, &snapshot, stop)
		.await
}
#[cfg(test)]
mod tests;
