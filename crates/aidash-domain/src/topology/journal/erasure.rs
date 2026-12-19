//! Remove an item's evidence while preserving the transitions needed to
//! replay other work in the stream. A separate Stop ends unfinished work.
use super::{Change, Outcome, execution::ItemPhase};

impl Change {
	pub fn erase_item_evidence(&mut self, queue: &str, item: &str) -> bool {
		const REDACTED: &str = "[erased]";
		match self {
			Self::ItemsAdvanced(progress) => {
				let Some(delta) = progress.queues.get_mut(queue) else {
					return false;
				};
				let mut changed = false;
				if let Some(record) = delta.state.items.get_mut(item) {
					record.summary = None;
					record.error = None;
					record.acp = None;
					if let Some(pass) = &mut record.pass {
						pass.content = REDACTED.into();
					}
					changed = true;
				}
				if let Some(exec) = delta.executions.get_mut(item) {
					exec.phase = ItemPhase::Cancelled;
					exec.evidence_history.clear();
					exec.readings.clear();
					exec.deliveries.clear();
					exec.files.clear();
					exec.delivered_files.clear();
					exec.participant_outputs.clear();
					exec.routed_replies.clear();
					exec.pending_notices.clear();
					exec.deferred_notices.clear();
					exec.open_requests.clear();
					exec.history.clear();
					exec.last_error = None;
					exec.judge_until = None;
					exec.pending_cross_queue = None;
					for participant in exec.participants.values_mut() {
						participant.wait_reason = None;
					}
					changed = true;
				}
				changed
			}
			Self::Settled {
				queue: q,
				item: i,
				outcome,
				..
			} if q == queue && i == item => {
				match outcome {
					Outcome::Completed { summary, acp } => {
						*summary = None;
						*acp = None;
					}
					Outcome::Conflict(reason)
					| Outcome::Failed(reason)
					| Outcome::Retry(reason)
					| Outcome::Reconcile(reason) => *reason = REDACTED.into(),
					_ => return false,
				}
				true
			}
			Self::QueueDelivered {
				queue: q,
				item: i,
				content,
				..
			} if q == queue && i == item => {
				*content = REDACTED.into();
				true
			}
			Self::QueuePassRecorded {
				queue: q,
				item: i,
				pass,
				..
			} if q == queue && i == item => {
				pass.content = REDACTED.into();
				true
			}
			_ => false,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn journal_lifecycle_erasure_preserves_sibling_and_settlement_identity() {
		let task = uuid::Uuid::new_v4();
		let mut change = Change::Settled {
			queue: "batch".into(),
			item: "page".into(),
			task,
			outcome: Outcome::Completed {
				summary: Some("original text".into()),
				acp: None,
			},
		};
		assert!(!change.erase_item_evidence("batch", "sibling"));
		assert!(
			serde_json::to_string(&change)
				.unwrap()
				.contains("original text")
		);
		assert!(change.erase_item_evidence("batch", "page"));
		assert!(
			matches!(change,Change::Settled{task:id,outcome:Outcome::Completed{summary:None,..},..} if id==task)
		);
	}
}
