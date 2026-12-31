mod migration;
mod stream;

use super::*;
use crate::models::{Messages, RunActivities, RunNotices, TaskRuns, TaskStateEvents, Tasks};
use aidash_application::ports::{CoreNatsSignal, SignalPublisher};
use aidash_domain::{
	BoardEntryKind, NoticeDeliveryState, NoticePriority, PeerWait, PeerWaitCondition,
	PeerWaitOutcome, RunId,
	ids::GoalRevision,
	message::NewMessage,
	notice::{NoticeException, NoticeKind},
	run_activity::{NewActivity, RunActivityKind},
	task::{Stall, help::Admission},
};
use std::sync::{Arc, Mutex};

fn directed(run: RunId, body: &str, priority: NoticePriority) -> NewMessage {
	NewMessage {
		id: Uuid::new_v4().into(),
		recipient_run_ids: vec![run],
		priority,
		reason: Some("duplicate_work".into()),
		task_seq: 0,
		reply_to: None,
		board_kind: Some(BoardEntryKind::Question),
		body: body.into(),
		artifact_refs: vec![],
	}
}

fn record(
	s: &mut WorkspaceState,
	auth: RunAuthority,
	now: DateTime<Utc>,
) -> aidash_application::Result<()> {
	s.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: RunActivityKind::CoordinationCall,
			label: "Read the receipt".into(),
			status: None,
			started_at: now,
			finished_at: Some(now),
			usage: Default::default(),
			payload: Default::default(),
		},
	)
}

#[tokio::test]
async fn inbox_and_peer_wait_survive_a_fresh_worker_and_keep_the_earlier_deadline() {
	let (_fixture, db, ws, person) = workspace().await;
	test_root(async |outside| {
		let receiver = start(&db, outside, ws).await;
		let (task, run) = (receiver.task_id, receiver.run_id);
		let (sender, first, urgent) = db
			.transact_task(outside, ws, task, |s, now| {
				let pin = s.task(task)?.agents[0].clone();
				let Admission::Joined(peer) =
					s.request_help(receiver, pin, "Check prior work", 1, now)?
				else {
					panic!("expected a peer")
				};
				let sender = s.acquire(task, peer.id, "peer", LEASE, now)?;
				let first = s.post_person(
					person,
					task,
					directed(run, "first", NoticePriority::High),
					now,
				)?;
				let urgent =
					s.post_run(sender, directed(run, "urgent", NoticePriority::Urgent), now)?;
				Ok((sender, first, urgent))
			})
			.await
			.unwrap();
		let (notice, when) = db
			.transact_task(outside, ws, task, |s, now| {
				let saved = s.task(task)?;
				assert_eq!(saved.messages, [first.clone(), urgent.clone()]);
				assert_eq!(saved.messages[1].task_seq, 2);
				assert_eq!(
					saved.inboxes[&sender.run_id].last_urgent_sent_at,
					Some(urgent.created_at)
				);
				let notice = s.next_urgent(receiver, now)?.unwrap();
				assert!(s.note_urgent_interruption(receiver, notice.id, now)?);
				s.presented_messages(receiver, std::slice::from_ref(&urgent), now)?;
				s.post_run(
					sender,
					directed(run, "a new cause", NoticePriority::Urgent),
					now,
				)?;
				s.begin_notice_turn(receiver, Some(20000), now)?;
				Ok((notice.id, now))
			})
			.await
			.unwrap();
		let saved = db
			.transact_task(outside, ws, task, |s, now| {
				let t = s.task(task)?;
				let i = &t.inboxes[&run];
				assert_eq!(i.contiguous_task_seq, 0);
				assert_eq!(
					i.exceptions[&2],
					NoticeException::EarlyPresented { presented_at: when }
				);
				assert_eq!(
					i.exceptions[&3],
					NoticeException::Downgraded { presented_at: None }
				);
				assert_eq!(i.interruptions[&notice], when);
				assert_eq!(i.presented[0].interrupted_at, Some(when));
				assert_eq!(i.unread[0].kind.message_id(), Some(first.id));
				assert_eq!(i.unread[1].priority, NoticePriority::High);
				assert_eq!(i.unread[1].delivery_state, NoticeDeliveryState::Downgraded);
				assert_eq!(i.last_peer_interruption_at, Some(when));
				assert!(i.peer_protected(now + Duration::seconds(90)));
				assert_eq!(i.turn_budget.as_ref().unwrap().remaining_bytes, 4000);
				assert!(s.next_urgent(receiver, now)?.is_none());
				s.note_inference_completed(receiver, now)?;
				let shown = s.turn(receiver, now)?.unwrap();
				assert_eq!(shown.notices.len(), 2);
				let task = s.task_mut(task)?;
				let history = &mut task.runs.get_mut(&run).unwrap().peer_wait_history;
				history.timed_out_conditions = vec![PeerWaitCondition::Mention];
				history.consecutive_timeouts = 2;
				history.last_match_task_seq = 2;
				let wait = PeerWait {
					any_of: vec![PeerWaitCondition::Elapsed { seconds: 60 }],
					timeout_seconds: Some(300),
				};
				let PeerWaitOutcome::Waiting(registered) = s.peer_wait(receiver, wait, now)? else {
					panic!("wait should suspend")
				};
				Ok(registered)
			})
			.await
			.unwrap();
		let db2 = Store::new(db.pool.clone(), db.blobs.clone());
		db2.workspace_tx(outside, ws, async |tx| {
			let rows = TaskRuns::rows(tx, ws.get()).await?;
			let row = rows.iter().find(|r| r.id == run.get()).unwrap();
			assert_eq!(
				row.peer_wait_deadline_at,
				Some(saved.registered_at + Duration::seconds(60))
			);
			assert_eq!(row.stall_paused_at, Some(saved.registered_at));
			assert!(row.retry_wait_at.is_none());
			let notices = RunNotices::rows(tx, ws.get()).await?;
			assert!(notices.iter().all(|r| r.payload.get("excerpt").is_none()));
			assert!(notices.iter().any(|r| r.task_seq == 3
				&& r.delivery_state == "downgraded"
				&& r.presented_at.is_some()));
			Ok(())
		})
		.await
		.unwrap();
		db2.transact_task(outside, ws, task, |s, now| {
			let t = s.task(task)?;
			let r = t.run(run)?;
			assert_eq!(r.peer_wait.as_ref(), Some(&saved));
			assert_eq!(r.peer_wait_history.consecutive_timeouts, 2);
			assert_eq!(r.peer_wait_history.last_match_task_seq, 2);
			assert_eq!(r.stall_paused_at, Some(saved.registered_at));
			let i = &t.inboxes[&run];
			assert_eq!(i.contiguous_task_seq, 3);
			assert_eq!(i.presented.len(), 3);
			assert!(i.inference_completed_since_interruption);
			assert!(i.turn_budget.as_ref().unwrap().remaining_bytes < 4000);
			assert!(i.unread.is_empty());
			assert!(!i.peer_protected(now + Duration::seconds(90)));
			assert!(matches!(
				i.exceptions[&3],
				NoticeException::Downgraded {
					presented_at: Some(_)
				}
			));
			s.revise_goal(
				task,
				person,
				GoalRevision::FIRST,
				GoalText::parse("Review the updated inputs")?,
				now,
			)?;
			Ok(())
		})
		.await
		.unwrap();
		let next = db2
			.acquire_task_run(outside, ws, task, run, "successor", LEASE)
			.await
			.unwrap();
		assert!(next.generation > receiver.generation);
		assert!(db2.heartbeat_run(outside, receiver, LEASE).await.is_err());
		db2.transact_task(outside, ws, task, |s, now| {
			let news = s.next_urgent(next, now)?.unwrap();
			let t = s.task(task)?;
			assert_eq!(
				t.messages.last().unwrap().goal_revision,
				Some(t.task.current_goal_revision)
			);
			assert_eq!(news.priority, NoticePriority::Urgent);
			let NoticeKind::GoalRevised { goal_revision, .. } = news.kind else {
				panic!("expected a Goal revision")
			};
			assert_eq!(goal_revision, Some(t.task.current_goal_revision));
			assert!(t.run(run)?.stall_paused_at.is_none());
			assert!(t.run(run)?.peer_wait.is_none());
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
}

#[tokio::test]
async fn scrubbing_expired_notice_payloads_keeps_the_original_and_the_delivery_outcome() {
	let (_fixture, db, ws, person) = workspace().await;
	test_root(async |outside| {
		let old = start(&db, outside, ws).await;
		let recent = start_named(&db, outside, ws, "second").await;
		let old_message = change(&db, outside, ws, |s, now| {
			let mut old_message = None;
			for (auth, days) in [(old, 30), (recent, 29)] {
				let m = s.post_person(
					person,
					auth.task_id,
					directed(auth.run_id, "Report", NoticePriority::Urgent),
					now,
				)?;
				if days == 30 {
					s.presented_messages(auth, std::slice::from_ref(&m), now)?;
					old_message = Some(m.id);
				}
				s.stop_task(auth.task_id, person, now - Duration::days(days))?;
			}
			Ok(old_message.unwrap())
		})
		.await;
		assert_eq!(db.with_expired_texts(outside).await.unwrap(), [ws]);
		db.forget_expired_texts(outside, ws).await.unwrap();
		assert!(db.with_expired_texts(outside).await.unwrap().is_empty());
		db.workspace_tx(outside, ws, async |tx| {
			let notices = RunNotices::rows(tx, ws.get()).await?;
			let row = notices
				.iter()
				.find(|r| r.message_id == Some(old_message.get()))
				.unwrap();
			assert_eq!(row.payload, json!({}));
			assert_eq!(row.reason, None);
			assert_eq!(row.run_id, old.run_id.get());
			assert_eq!(row.priority, "urgent");
			assert_eq!(row.delivery_state, "presented");
			assert!(row.presented_at.is_some());
			assert!(notices.iter().any(|r| r.task_id == recent.task_id.get()
				&& r.payload != json!({})
				&& r.reason.is_some()));
			Ok(())
		})
		.await
		.unwrap();
		db.transact_task(outside, ws, old.task_id, |s, _| {
			let task = s.task(old.task_id)?;
			let delivered = &task.inboxes[&old.run_id].presented[0];
			assert_eq!(delivered.kind.message_id(), Some(old_message));
			assert_eq!(delivered.delivery_state, NoticeDeliveryState::Presented);
			assert_eq!(delivered.priority, NoticePriority::Urgent);
			assert!(delivered.reason.is_none());
			assert!(
				matches!(&delivered.kind, NoticeKind::Question { excerpt, .. } if excerpt.is_empty())
			);
			let entry = &task.messages[0];
			assert_eq!((entry.id, entry.body.as_str()), (old_message, "Report"));
			Ok(())
		})
		.await
		.unwrap();
		assert!(db.with_expired_texts(outside).await.unwrap().is_empty());
	})
	.await;
}

struct Observer {
	reader: Store,
	signals: Mutex<Vec<CoreNatsSignal>>,
}

impl Observer {
	fn take(&self) -> Vec<CoreNatsSignal> {
		std::mem::take(&mut *self.signals.lock().unwrap())
	}
}

#[async_trait::async_trait]
impl SignalPublisher for Observer {
	async fn publish(
		&self,
		outside: &mut OutsideTx,
		signal: CoreNatsSignal,
	) -> aidash_application::Result<()> {
		if let CoreNatsSignal::RunNews {
			workspace_id,
			task_id,
			run_id,
			notice_id,
			..
		} = signal
		{
			let pending = self
				.reader
				.read_workspace(outside, workspace_id, |s, _| {
					s.task(task_id)?.pending_notices(run_id)
				})
				.await
				.unwrap();
			assert!(
				pending.iter().any(|n| n.id == notice_id),
				"signal must name a committed, unread Notice"
			);
		}
		self.signals.lock().unwrap().push(signal);
		Err(aidash_application::Error::Unavailable("broker down".into()))
	}
}

#[tokio::test]
async fn hints_follow_commit_and_publication_failure_does_not_repeat_a_change() {
	use CoreNatsSignal::*;
	let (_fixture, mut db, ws, person) = workspace().await;
	let observer = Arc::new(Observer {
		reader: db.clone(),
		signals: Default::default(),
	});
	db.signals = Some(observer.clone());
	test_root(async |outside| {
		let tenant_id = db
			.read_workspace(outside, ws, |s, _| Ok(s.tenant.id))
			.await
			.unwrap();
		let auth = start(&db, outside, ws).await;
		let (task, run) = (auth.task_id, auth.run_id);
		let work = WorkReady {
			tenant_id,
			workspace_id: ws,
			task_id: task,
		};
		let demand = DemandChanged { workspace_id: ws };
		assert_eq!(observer.take(), [work, demand]);
		let failed = db
			.transact_task(outside, ws, task, |s, now| {
				s.post_person(
					person,
					task,
					directed(run, "rolled back", NoticePriority::Urgent),
					now,
				)?;
				Err::<(), _>(aidash_application::Error::Conflict("refuse".into()))
			})
			.await;
		assert!(failed.is_err());
		assert!(observer.take().is_empty());
		let n = db
			.transact_task(outside, ws, task, |s, now| {
				s.post_person(
					person,
					task,
					directed(run, "committed", NoticePriority::Urgent),
					now,
				)?;
				Ok(s.next_urgent(auth, now)?.unwrap().id)
			})
			.await
			.unwrap();
		let news = |id, goal_revision| RunNews {
			workspace_id: ws,
			task_id: task,
			run_id: run,
			notice_id: id,
			goal_revision,
			priority: NoticePriority::Urgent,
		};
		assert_eq!(observer.take(), [news(n, GoalRevision::FIRST)]);
		db.transact_task(outside, ws, task, |s, now| {
			assert_eq!(s.task(task)?.messages.len(), 1);
			assert_eq!(s.turn(auth, now)?.unwrap().notices[0].id, n);
			Ok(())
		})
		.await
		.unwrap();
		assert!(observer.take().is_empty());
		let second_rev = GoalRevision::try_from(2).unwrap();
		let goal = db
			.transact_task(outside, ws, task, |s, now| {
				s.revise_goal(
					task,
					person,
					GoalRevision::FIRST,
					GoalText::parse("Another goal")?,
					now,
				)?;
				Ok(s.next_urgent(auth, now)?.unwrap().id)
			})
			.await
			.unwrap();
		assert_eq!(observer.take(), [news(goal, second_rev), work, demand]);
		db.transact_task(outside, ws, task, |s, now| s.stop_task(task, person, now))
			.await
			.unwrap();
		assert!(observer.take().contains(&Enforcement {
			workspace_id: ws,
			task_id: task,
			run_id: run,
			execution_generation: auth.generation,
			cause: aidash_domain::notice::Interrupt::Stopped,
		}));
		assert!(db.heartbeat_run(outside, auth, LEASE).await.is_err());
	})
	.await;
}

#[tokio::test]
async fn scoped_acquisition_checks_live_sibling_slots_without_exposing_sibling_history() {
	struct SingleSlot;

	#[async_trait::async_trait]
	impl crate::store::WorkspaceLimits for SingleSlot {
		async fn admit(
			&self,
			_: &mut reinhardt::db::orm::AtomicTransaction,
			_: &WorkspaceState,
			after: &WorkspaceState,
			now: DateTime<Utc>,
		) -> aidash_application::Result<()> {
			let live = after
				.tasks
				.values()
				.flat_map(|t| t.runs.values())
				.filter(|run| run.phase == RunPhase::Running && !run.lease_has_expired(now))
				.count();
			if live > 1 {
				return Err(aidash_application::Error::Conflict(
					"No free Tenant Slot".into(),
				));
			}
			Ok(())
		}
		fn slots(&self) -> aidash_application::Result<u64> {
			Ok(1)
		}
	}
	let (_fixture, mut db, ws, _) = workspace().await;
	test_root(async |outside| {
		let a = start(&db, outside, ws).await;
		let b = start_named(&db, outside, ws, "waiting").await;
		db.transact_task(outside, ws, b.task_id, |s, now| {
			s.leave(b, Leave::Yield, now)
		})
		.await
		.unwrap();
		db.limits = Some(Arc::new(SingleSlot));
		let refused = db
			.acquire_task_run(outside, ws, b.task_id, b.run_id, "denied", LEASE)
			.await;
		let Err(aidash_application::Error::Conflict(reason)) = refused else {
			panic!("a sibling occupies the only Tenant slot")
		};
		assert_eq!(reason, "No free Tenant Slot");
		db.heartbeat_run(outside, a, LEASE).await.unwrap();
		db.transact_task(outside, ws, a.task_id, |s, now| {
			assert_eq!(s.tasks.len(), 1);
			s.leave(a, Leave::Yield, now)
		})
		.await
		.unwrap();
		let accepted = db
			.acquire_task_run(outside, ws, b.task_id, b.run_id, "accepted", LEASE)
			.await
			.unwrap();
		assert_eq!(accepted.generation.get(), b.generation.get() + 1);
	})
	.await;
}
