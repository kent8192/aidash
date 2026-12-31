//! Only identifiers cross the post-commit boundary. A hint never consumes a delivery.
use super::*;
use aidash_application::ports::CoreNatsSignal::{self, *};
use aidash_domain::{
	ExecutionGeneration, NoticePriority, RunKind, RunPhase, notice::NoticeKind,
	task::help::HelpStatus,
};

#[derive(Default)]
pub(crate) struct Changes {
	pub revoked: Vec<(RunId, ExecutionGeneration)>,
	pub signals: Vec<CoreNatsSignal>,
}

impl Changes {
	pub(crate) fn between(before: &WorkspaceState, after: &WorkspaceState, now: Time) -> Self {
		let workspace_id = after.workspace.id;
		let mut changes = Self::default();
		let mut demand = false;
		if before
			.members
			.keys()
			.any(|id| !after.members.contains_key(id))
			|| before.workspace.access_mode != after.workspace.access_mode
			|| before.workspace.network != after.workspace.network
		{
			changes.signals.push(Enforcement {
				workspace_id,
				task_id: None,
				run_id: None,
			});
		}
		for (id, old) in &before.tasks {
			let current = after.tasks.get(id);
			let stopped =
				old.task.status.is_open() && current.is_none_or(|s| !s.task.status.is_open());
			if stopped {
				changes.signals.push(Enforcement {
					workspace_id,
					task_id: Some(*id),
					run_id: None,
				});
			}
			let revoked_grants = old
				.grants
				.iter()
				.zip(current.into_iter().flat_map(|t| &t.grants))
				.filter(|(old, new)| old.revoked_at.is_none() && new.revoked_at.is_some())
				.map(|(_, new)| (new.run_id, new.execution_generation))
				.collect::<std::collections::BTreeSet<_>>();
			for (rid, run) in &old.runs {
				let next = current.and_then(|t| t.runs.get(rid));
				if revoked_grants.contains(&(*rid, run.execution_generation))
					|| next.is_none_or(|next| {
						(run.lease_holder_worker_id.is_some()
							&& next.execution_generation != run.execution_generation)
							|| (run.phase.is_executing() && !next.phase.is_executing())
							|| (run.lease_holder_worker_id.is_some()
								&& run.lease_holder_worker_id != next.lease_holder_worker_id)
							|| (run.lease_expires_at.is_some_and(|end| end > now)
								&& next.lease_has_expired(now))
							|| (!run.phase.has_ended() && next.phase.has_ended())
					}) {
					changes.revoked.push((*rid, run.execution_generation));
					if !stopped {
						changes.signals.push(Enforcement {
							workspace_id,
							task_id: Some(*id),
							run_id: Some(*rid),
						});
					}
				}
			}
		}
		for (&task_id, task) in &after.tasks {
			let old = before.tasks.get(&task_id);
			let advanced = old.is_none_or(|o| o.task != task.task);
			let mut ready = advanced
				|| task.help.iter().enumerate().any(|(i, h)| {
					h.status == HelpStatus::Waiting
						&& old
							.and_then(|o| o.help.get(i))
							.is_none_or(|p| p.status != h.status)
				});
			let last = old.map_or(0, TaskState::last_task_seq);
			let shared = task
				.messages
				.iter()
				.skip(old.map_or(0, |o| o.messages.len()))
				.any(|m| m.recipient_run_ids.is_empty() && m.priority >= NoticePriority::High);
			demand |= old.is_none_or(|o| {
				o.retry_waits != task.retry_waits
					|| o.help != task.help
					|| o.claims != task.claims
					|| o.delivered_at != task.delivered_at
					|| o.dreaming_pending != task.dreaming_pending
			});
			for (&run_id, run) in &task.runs {
				let previous = old.and_then(|o| o.runs.get(&run_id));
				ready |= run.phase == RunPhase::Ready
					&& previous.is_none_or(|r| r.phase != RunPhase::Ready);
				ready |= run.phase.is_executing()
					&& previous.is_some_and(|r| {
						matches!(
							r.phase,
							RunPhase::WaitingForHuman | RunPhase::WaitingForOperation
						)
					});
				demand |= previous.is_none_or(|r| {
					r.phase != run.phase
						|| r.peer_wait != run.peer_wait
						|| r.execution_generation != run.execution_generation
						|| (r.lease_expires_at != run.lease_expires_at
							&& run.lease_has_expired(now))
				});
				let Some(inbox) = task.inboxes.get(&run_id) else {
					continue;
				};
				let prior = old.and_then(|o| o.inboxes.get(&run_id));
				if prior.is_none_or(|i| i.unread != inbox.unread) {
					let known: std::collections::BTreeSet<_> = prior
						.into_iter()
						.flat_map(|i| i.unread.iter().chain(&i.presented))
						.map(|n| n.id)
						.collect();
					for notice in inbox.unread.iter().filter(|n| !known.contains(&n.id)) {
						if matches!(notice.kind, NoticeKind::Interrupt { .. }) {
							if !changes.revoked.iter().any(|(id, _)| *id == run_id) {
								changes.signals.push(Enforcement {
									workspace_id,
									task_id: Some(task_id),
									run_id: Some(run_id),
								});
							}
						} else {
							changes.signals.push(RunNews {
								workspace_id,
								task_id,
								run_id,
								notice_id: Some(notice.id),
							});
						}
					}
				}
				if run.role_kind != RunKind::Participant || run.phase.has_ended() || !shared {
					continue;
				}
				// Project the same shared deliveries as the Inbox, without allocating per-Run rows.
				for notice in inbox.pending(&task.messages).into_iter().filter(|n| {
					n.priority >= NoticePriority::High
						&& n.task_seq > last
						&& !inbox.unread.iter().any(|direct| direct.id == n.id)
				}) {
					changes.signals.push(RunNews {
						workspace_id,
						task_id,
						run_id,
						notice_id: Some(notice.id),
					});
				}
			}
			if ready {
				changes.signals.push(WorkReady {
					workspace_id,
					task_id: Some(task_id),
				});
				demand = true;
			}
		}
		if demand {
			changes.signals.push(DemandChanged { workspace_id });
		}
		changes
	}
}
