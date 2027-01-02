use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_late_sibling_commit_resumes_after_the_first_visible_cursor() {
	use std::sync::mpsc;
	use std::time::Duration as Elapsed;
	let (_fixture, db, ws, person) = workspace().await;
	let (late, early) = test_root(async |outside| {
		let a = start(&db, outside, ws).await;
		let b = start_named(&db, outside, ws, "sibling").await;
		(a, b)
	})
	.await;
	let waiter = db.clone();
	let (entered, mut locked) = tokio::sync::mpsc::channel(1);
	let (finish, hold) = mpsc::channel();
	let hold = Arc::new(Mutex::new(hold));
	let first = tokio::spawn(async move {
		test_root(async |outside| {
			waiter
				.transact_task(outside, ws, late.task_id, move |s, now| {
					assert_eq!(s.tasks.len(), 1);
					assert!(s.task(early.task_id).is_err());
					s.post_person(
						person,
						late.task_id,
						directed(late.run_id, "late", NoticePriority::High),
						now,
					)?;
					record(s, late, now)?;
					// The callback is synchronous. Hand the runtime driver to another thread
					// while this transaction is deliberately held open.
					tokio::task::block_in_place(|| {
						entered.try_send(()).unwrap();
						hold.lock()
							.unwrap()
							.recv_timeout(Elapsed::from_secs(15))
							.expect("sibling Task was blocked");
					});
					Ok(())
				})
				.await
				.unwrap();
		})
		.await;
	});
	assert_eq!(locked.recv().await, Some(()));
	let cursor = test_root(async |outside| {
		tokio::time::timeout(
			Elapsed::from_secs(8),
			db.transact_task(outside, ws, early.task_id, |s, now| {
				assert_eq!(s.tasks.len(), 1);
				s.post_person(
					person,
					early.task_id,
					directed(early.run_id, "early", NoticePriority::High),
					now,
				)?;
				record(s, early, now)
			}),
		)
		.await
		.expect("other Tasks must not wait on Tenant or Workspace locks")
		.unwrap();
		db.workspace_tx(outside, ws, async |tx| {
			let messages = Messages::rows(tx, ws.get()).await?;
			let activities = RunActivities::rows(tx, ws.get()).await?;
			assert_eq!(messages.len(), 1);
			assert_eq!(activities.len(), 1);
			assert_eq!(messages[0].body, "early");
			assert!(
				messages[0].stream_seq > 0 && messages[0].stream_seq < activities[0].stream_seq
			);
			Ok(activities[0].stream_seq)
		})
		.await
		.unwrap()
	})
	.await;
	finish.send(()).unwrap();
	first.await.unwrap();
	test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			use reinhardt::db::orm::Model;
			let messages = Messages::objects()
				.filter(Messages::field_workspace_id().eq(ws.get()))
				.filter(Messages::field_stream_seq().gt(cursor))
				.all_with_executor(tx)
				.await?;
			let activities = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws.get()))
				.filter(RunActivities::field_task_id().eq(late.task_id.get()))
				.filter(RunActivities::field_stream_seq().gt(cursor))
				.all_with_executor(tx)
				.await?;
			assert_eq!(messages.len(), 1);
			assert_eq!(activities.len(), 1);
			assert_eq!(messages[0].body, "late");
			assert!(activities[0].stream_seq > messages[0].stream_seq);
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
}

#[tokio::test]
async fn publication_retries_but_heartbeats_and_presentation_need_no_cursor() {
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration as Elapsed;
	let (_fixture, db, ws, person) = workspace().await;
	let (auth, cursor) = test_root(async |outside| {
		let auth = start(&db, outside, ws).await;
		db.transact_task(outside, ws, auth.task_id, |s, now| {
			s.post_person(
				person,
				auth.task_id,
				directed(auth.run_id, "read", NoticePriority::High),
				now,
			)
		})
		.await
		.unwrap();
		let cursor = db
			.workspace_tx(outside, ws, async |tx| {
				Ok(Messages::rows(tx, ws.get()).await?[0].stream_seq)
			})
			.await
			.unwrap();
		(auth, cursor)
	})
	.await;
	let blocker = db.clone();
	let (locked, ready) = tokio::sync::oneshot::channel();
	let (release, done) = tokio::sync::oneshot::channel();
	let holder = tokio::spawn(async move {
		test_root(async |outside| {
			blocker
				.workspace_tx(outside, ws, async move |tx| {
					crate::tasks_db::stream::try_lock(tx).await?;
					locked.send(()).unwrap();
					done.await.unwrap();
					Ok(())
				})
				.await
				.unwrap();
		})
		.await;
	});
	ready.await.unwrap();
	let attempts = Arc::new(AtomicUsize::new(0));
	let mut writer = db.clone();
	let observer = Arc::new(Observer {
		reader: db.clone(),
		signals: Default::default(),
	});
	writer.signals = Some(observer.clone());
	let count = attempts.clone();
	let retry = tokio::spawn(async move {
		test_root(async |outside| {
			writer
				.transact_task(outside, ws, auth.task_id, |s, now| {
					count.fetch_add(1, Ordering::SeqCst);
					let unread = s.task(auth.task_id)?.inboxes[&auth.run_id].unread.len();
					s.post_person(
						person,
						auth.task_id,
						directed(auth.run_id, "retry", NoticePriority::High),
						now,
					)?;
					Ok(unread)
				})
				.await
				.unwrap()
		})
		.await
	});
	tokio::time::timeout(Elapsed::from_secs(8), async {
		while attempts.load(Ordering::SeqCst) < 2 {
			tokio::time::sleep(Elapsed::from_millis(5)).await;
		}
		test_root(async |outside| {
			assert_eq!(
				db.heartbeat_run(outside, auth, Duration::minutes(4))
					.await
					.unwrap(),
				Stall::None
			);
			db.transact_task(outside, ws, auth.task_id, |s, now| {
				assert!(s.admit(auth, now)?.lease_expires_at.unwrap() > now + Duration::minutes(3));
				let turn = s.turn(auth, now)?.unwrap();
				assert_eq!(turn.notices.len(), 1);
				Ok(())
			})
			.await
			.unwrap();
		})
		.await;
	})
	.await
	.expect("neither update may wait for publication");
	assert!(observer.take().is_empty());
	release.send(()).unwrap();
	holder.await.unwrap();
	assert_eq!(
		retry.await.unwrap(),
		0,
		"retry must observe intervening presentation"
	);
	assert_eq!(observer.take().len(), 1);
	test_root(async |outside| {
		db.workspace_tx(outside, ws, async |tx| {
			let rows = Messages::rows(tx, ws.get()).await?;
			assert_eq!(rows.len(), 2);
			let next = rows.iter().find(|m| m.body == "retry").unwrap();
			assert_eq!(
				next.stream_seq,
				cursor + 1,
				"no allocation for presentation, heartbeat or rollback"
			);
			assert_eq!(next.task_seq, 2);
			Ok(())
		})
		.await
		.unwrap();
	})
	.await;
}
