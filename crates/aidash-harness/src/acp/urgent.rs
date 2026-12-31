//! A committed cancellation intent fences new calls. A wakeup alone proves neither
//! that the Run still has authority nor that interrupting this turn is safe.
use super::*;
use aidash_domain::NoticePriority;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrgentCancel {
	pub notice_id: NoticeId,
	pub generation: ExecutionGeneration,
	pub operation: OperationId,
}

impl Open {
	fn safe_to_cancel(&self, confirmed: bool) -> bool {
		(confirmed || !self.active_gateway_attempts.is_empty())
			&& self.calls.iter().all(events::OpenCall::is_over)
			&& !self.receipts.iter().any(tools::Receipt::running)
			&& self.parting.is_none()
	}

	/// Count each Notice once regardless of repeated wakeups or fallback reads.
	fn defer(
		&mut self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		for n in state.task(auth.task_id)?.pending_notices(auth.run_id)? {
			if n.priority == NoticePriority::Urgent
				&& n.interrupted_at.is_none()
				&& n.grouped_with.is_none()
				&& self.deferred_ids.insert(n.id)
			{
				self.deferred_since.get_or_insert(now);
				self.deferred_urgent_count += 1;
				activity::notices(state, auth, &[n], now)?;
			}
		}
		Ok(())
	}

	/// Delay until the next safe boundary. The presentation activity independently
	/// measures time until the content itself is saved (possibly on a later turn).
	pub(super) fn record_deferral_latency(&mut self, now: DateTime<Utc>) {
		if let Some(since) = self.deferred_since.take() {
			let delay = (now - since).num_milliseconds().max(0);
			self.deferral_latency_ms =
				Some(delay.max(self.deferral_latency_ms.unwrap_or_default()));
		}
	}
}

/// Return an intent only to the caller that committed it. Pass true only with
/// positive runtime evidence of an interruptible inference for this operation.
/// The caller must request cancellation after commit, outside the transaction.
pub async fn poll_urgent_cancellation(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	confirmed: bool,
) -> Result<Option<UrgentCancel>> {
	urgent_cancellation(outside, repo, auth, operation, confirmed, false).await
}

pub(crate) async fn urgent_cancellation(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	confirmed: bool,
	signalled: bool,
) -> Result<Option<UrgentCancel>> {
	if !signalled {
		let pending = repo
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					if state.admit(auth, now).is_err() {
						return Ok(false);
					}
					Ok(state.next_urgent(auth, now)?.is_some())
				},
			)
			.await?;
		if !pending {
			return Ok(None);
		}
	}
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| {
			if state.admit(auth, now).is_err() {
				return Ok(None);
			}
			let mut exchange = Exchange::load(state, auth)?;
			let Some(open) = exchange.turn_mut(operation) else {
				return Ok(None);
			};
			if open.generation != auth.generation || open.urgent_cancel.is_some() {
				return Ok(None);
			}
			let Some(urgent) = state.next_urgent(auth, now)? else {
				return Ok(None);
			};
			if !open.safe_to_cancel(confirmed) {
				let before = open.deferred_urgent_count;
				open.defer(state, auth, now)?;
				if open.deferred_urgent_count != before {
					exchange.save(state, auth)?;
				}
				return Ok(None);
			}
			let intent = UrgentCancel {
				notice_id: urgent.id,
				generation: auth.generation,
				operation,
			};
			if !activity::interrupt(state, auth, urgent, now)? {
				return Ok(None);
			}
			open.urgent_cancel = Some(intent);
			exchange.save(state, auth)?;
			Ok(Some(intent))
		},
	)
	.await
}
