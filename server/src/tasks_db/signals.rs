use super::*;
use aidash_application::ports::CoreNatsSignal::{self, *};
use aidash_domain::{
	ExecutionGeneration, NoticePriority, RunKind, RunPhase,
	notice::{Interrupt, NoticeKind},
	task::help::HelpStatus,
};
use aidash_integrations::nats;

pub(crate) struct Publisher(pub nats::SignalBus);

#[async_trait::async_trait]
impl aidash_application::ports::SignalPublisher for Publisher {
	async fn publish(
		&self,
		_: &mut aidash_application::OutsideTx,
		signal: CoreNatsSignal,
	) -> aidash_application::Result<()> {
		match signal {
			RunNews {
				workspace_id,
				task_id,
				run_id,
				notice_id,
				goal_revision,
				priority,
			} => self.0.publish_run_news(nats::RunNewsSignal {
				workspace_id: workspace_id.get(),
				task_id: task_id.get(),
				run_id: run_id.get(),
				notice_id: notice_id.get(),
				goal_revision,
				priority: match priority {
					NoticePriority::Normal => nats::NoticePriority::Normal,
					NoticePriority::High => nats::NoticePriority::High,
					NoticePriority::Urgent => nats::NoticePriority::Urgent,
				},
			}),
			WorkReady {
				tenant_id,
				workspace_id,
				task_id,
			} => self.0.publish_work_ready(nats::WorkReadySignal {
				tenant_id: tenant_id.get(),
				workspace_id: workspace_id.get(),
				task_id: task_id.get(),
			}),
			DemandChanged { workspace_id } => {
				self.0.publish_demand_changed(nats::DemandChangedSignal {
					workspace_id: workspace_id.get(),
				})
			}
			Enforcement {
				workspace_id,
				task_id,
				run_id,
				execution_generation,
				cause,
			} => self.0.publish_enforcement(nats::EnforcementSignal {
				workspace_id: workspace_id.get(),
				task_id: task_id.get(),
				run_id: run_id.get(),
				execution_generation,
				cause,
			}),
		}
		Ok(())
	}
}

#[derive(Default)]
pub(crate) struct Changes {
	pub revoked: Vec<(RunId, ExecutionGeneration)>,
	pub signals: Vec<CoreNatsSignal>,
}

impl Changes {
	pub(crate) fn between(before: &WorkspaceState, after: &WorkspaceState, now: Time) -> Self {
		let workspace_id = after.workspace.id;
		let mut changes = Self::default();
		let mut demand = before.duties.duties != after.duties.duties
			|| before.duties.events != after.duties.events
			|| before.files.uploads.len() != after.files.uploads.len()
			|| after.files.uploads.iter().any(|(id, u)| {
				before.files.uploads.get(id).is_none_or(|old| {
					old.expires_at != u.expires_at
						|| old.completed.is_some() != u.completed.is_some()
				})
			});
		for (id, old) in &before.tasks {
			let current = after.tasks.get(id);
			let stopped =
				old.task.status.is_open() && current.is_none_or(|s| !s.task.status.is_open());
			let lost = before.access(old.task.requester_identity_id).is_ok()
				&& after.access(old.task.requester_identity_id).is_err();
			let revoked_grants = old
				.grants
				.iter()
				.zip(current.into_iter().flat_map(|t| &t.grants))
				.filter(|(old, new)| old.revoked_at.is_none() && new.revoked_at.is_some())
				.map(|(_, new)| (new.run_id, new.execution_generation))
				.collect::<std::collections::BTreeSet<_>>();
			for (rid, run) in &old.runs {
				let next = current.and_then(|t| t.runs.get(rid));
				let newly_paused = !stopped
					&& !lost && run.phase.is_executing()
					&& run.paused_at.is_none()
					&& next.is_some_and(|next| {
						next.paused_at.is_some()
							&& !next.phase.has_ended()
							&& next.execution_generation == run.execution_generation
					});
				if newly_paused {
					changes.revoked.push((*rid, run.execution_generation));
					changes.signals.push(Enforcement {
						workspace_id,
						task_id: *id,
						run_id: *rid,
						execution_generation: run.execution_generation,
						cause: Interrupt::Paused,
					});
					continue;
				}
				let newly_image_malware = current.is_some_and(|t| t.is_image_malware_wait(*rid))
					&& !old.is_image_malware_wait(*rid);
				let newly_image_revoked = current.is_some_and(|t| t.is_image_revoked_wait(*rid))
					&& !old.is_image_revoked_wait(*rid);
				if newly_image_malware || newly_image_revoked {
					changes.revoked.push((*rid, run.execution_generation));
					changes.signals.push(Enforcement {
						workspace_id,
						task_id: *id,
						run_id: *rid,
						execution_generation: run.execution_generation,
						cause: if newly_image_malware {
							Interrupt::ImageMalware
						} else {
							Interrupt::ImageRevoked
						},
					});
					continue;
				}
				if stopped
					|| lost || revoked_grants.contains(&(*rid, run.execution_generation))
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
					changes.signals.push(Enforcement {
						workspace_id,
						task_id: *id,
						run_id: *rid,
						execution_generation: run.execution_generation,
						cause: if lost {
							Interrupt::AccessLost
						} else {
							Interrupt::Stopped
						},
					});
				}
			}
		}
		for (&task_id, task) in &after.tasks {
			let old = before.tasks.get(&task_id);
			let advanced = old.is_none_or(|o| o.task != task.task)
				|| (before.access(task.task.requester_identity_id).is_err()
					&& after.access(task.task.requester_identity_id).is_ok());
			let mut ready = advanced
				|| task.help.iter().enumerate().any(|(i, h)| {
					h.status == HelpStatus::Waiting
						&& old
							.and_then(|o| o.help.get(i))
							.is_none_or(|p| p.status != h.status)
				});
			let last = old.map_or(0, TaskState::last_task_seq);
			let appended = task
				.messages
				.get(old.map_or(0, |o| o.messages.len())..)
				.unwrap_or_default();
			let shared = appended
				.iter()
				.any(|m| m.recipient_run_ids.is_empty() && m.priority >= NoticePriority::High);
			let source = if appended.iter().any(|m| m.reply_to_id.is_some()) {
				&task.messages[..]
			} else {
				appended
			};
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
					&& run.paused_at.is_none()
					&& previous.is_none_or(|r| r.phase != RunPhase::Ready || r.paused_at.is_some());
				ready |= run.phase.is_executing()
					&& run.paused_at.is_none()
					&& previous.is_some_and(|r| {
						matches!(
							r.phase,
							RunPhase::WaitingForHuman | RunPhase::WaitingForOperation
						)
					});
				demand |= previous.is_none_or(|r| {
					r.phase != run.phase
						|| r.paused_at != run.paused_at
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
						if let NoticeKind::Interrupt { cause } = notice.kind {
							if !changes.revoked.iter().any(|(id, _)| *id == run_id) {
								changes.signals.push(Enforcement {
									workspace_id,
									task_id,
									run_id,
									execution_generation: run.execution_generation,
									cause,
								});
							}
						} else {
							changes.signals.push(RunNews {
								workspace_id,
								task_id,
								run_id,
								notice_id: notice.id,
								goal_revision: task.task.current_goal_revision,
								priority: notice.priority,
							});
						}
					}
				}
				if run.role_kind != RunKind::Participant || run.phase.has_ended() || !shared {
					continue;
				}
				for notice in inbox.pending(source).into_iter().filter(|n| {
					n.task_seq > last && !inbox.unread.iter().any(|direct| direct.id == n.id)
				}) {
					changes.signals.push(RunNews {
						workspace_id,
						task_id,
						run_id,
						notice_id: notice.id,
						goal_revision: task.task.current_goal_revision,
						priority: notice.priority,
					});
				}
			}
			if ready {
				changes.signals.push(WorkReady {
					workspace_id,
					task_id,
					tenant_id: after.tenant.id,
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
