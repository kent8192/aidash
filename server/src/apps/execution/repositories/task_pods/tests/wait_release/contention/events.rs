//! #1673: the transaction completing one Item can already hold the event
//! sequence when it needs the creator Run to dispatch the next Item. A
//! Participant notice followed by sibling settlement also needs the Card.
use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{execution::models::RunInput, workspaces::models::Thread},
	authorization::execution::conductor::{settlement, work_queues::notify_run},
};
use aidash_domain::run_input::TEAM_NOTICE_PREFIX;
use serde_json::json;

const KEY: &str = "page-1-ready";
const CONTENT: &str = "Page 1 is ready for review.";

#[derive(Debug, Clone, Copy)]
enum Dependency {
	Creator,
	Card,
}

impl Queue {
	async fn renew_reader(&self) {
		let worker = self.reader.lease_owner.unwrap();
		let before = self.lease_until(self.reader.id).await;
		let start = std::time::Instant::now();
		assert!(
			self.rig
				.store
				.renew_lease(&self.rig.scope, self.reader.id, worker, 360)
				.await
				.unwrap()
		);
		let reader = crate::database::test_root(async |outside| {
			self.rig
				.store
				.run(outside, &self.rig.scope, self.reader.id)
				.await
		})
		.await
		.unwrap();
		assert_eq!(reader.lease_owner, Some(worker));
		assert!(self.lease_until(reader.id).await > before);
		eprintln!(
			"reader={} lease renewed in {:?}",
			reader.id,
			start.elapsed()
		);
	}

	async fn lease_until(&self, run: Uuid) -> Option<chrono::DateTime<chrono::Utc>> {
		let mut tx = self.rig.store.pool.begin(&self.rig.scope).await.unwrap();
		let until = crate::apps::execution::models::RunLease::deadline(tx.as_mut(), run)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		until
	}

	async fn notify(&self, queue: &mut Access, receiver: Uuid) {
		notify_run(
			&self.rig.store,
			queue.tx.native_mut(),
			receiver,
			&[aidash_domain::agent_result::NoticeText::agent(
				"Waiting for review",
			)],
			format!("{TEAM_NOTICE_PREFIX}{receiver}:wq:pages:1"),
		)
		.await
		.unwrap();
	}

	async fn race_event(
		&self,
		target: Dependency,
		receiver: Uuid,
	) -> (bool, Result<()>, Option<Result<()>>) {
		let mut recipient = self.access().await;
		let (mut queue, table) = match target {
			Dependency::Creator => {
				RunInput::locked_run(&mut **recipient.tx, self.creator)
					.await
					.unwrap();
				(Box::pin(self.complete()).await, "task_executions")
			}
			Dependency::Card => {
				Thread::lock_existing(&mut **recipient.tx, self.rig.thread_id)
					.await
					.unwrap();
				let mut queue = self.access().await;
				self.notify(&mut queue, receiver).await;
				(queue, "threads")
			}
		};
		let holder = pid(&mut recipient).await;
		let writer = pid(&mut queue).await;
		let early = holds_event_lock(&self.observer, writer).await;
		let observed = std::time::Instant::now();
		eprintln!("queue={writer} holds_event={early} before acquiring {target:?} from {holder}");

		let mut acquire = std::pin::pin!(async {
			let result = match target {
				Dependency::Creator => {
					crate::apps::identity::repositories::subnodes::lock_for_queue(
						&mut **queue.tx,
						&queue.identity.tenant,
						self.subnode,
					)
					.await
					.map(|_| ())
				}
				Dependency::Card => settlement::lock_card(&mut **queue.tx, self.sibling)
					.await
					.map(|_| ()),
			};
			queue.rollback_attempt().await.unwrap();
			result
		});
		// First establish the exact contested row, before starting the
		// opposing event write. A corrected owner must yield at this point.
		let mut recipient = Some(recipient);
		let outcome = tokio::select! {
			result = &mut acquire => {
				self.renew_reader().await;
				recipient.take().unwrap().rollback_attempt().await.unwrap();
				(early, result, None)
			}
			() = row_wait(&self.observer, writer, holder, table) => {
				self.renew_reader().await;
				let mut rec = recipient.take().unwrap();
				let competing_write = async {
					let result = self.rig.store.accept_run_message_in(
						&mut **rec.tx, self.creator, "alice", CONTENT, KEY, 4096,
					).await;
					rec.rollback_attempt().await.unwrap();
					result
				};
				// Either backend can be the deadlock victim. Drain both
				// statements and roll back both transactions before failing.
				let mut both = std::pin::pin!(async { tokio::join!(acquire, competing_write) });
				let sql = advisory(Expr::value(71_003_201_i64).into(), false)
					.and_where(Expr::col("pid").eq(holder))
					.and_where(blocked_by(writer))
					.to_string(PostgresQueryBuilder);
				let (row, message) = tokio::select! {
					result = &mut both => result,
					waiter = wait_for_pid(&self.observer, sql) => {
						eprintln!("event cycle: backend={waiter} waits for 71003201 held by {writer}, which waits for {table} held by {holder}. Observed hold >= {:?}", observed.elapsed());
						both.await
					}
				};
				(early, row, Some(message))
			}
		};
		assert_released(&self.observer, &[writer, holder]).await;
		outcome
	}

	async fn verify_retry(&self, receiver: Uuid, cursor: i64) {
		let rig = &self.rig;
		let store = &rig.store;
		let scope = &rig.scope;
		assert_eq!(self.sibling_status().await, TaskStatus::Running);
		assert!(
			test_root(async |outside| store.run_inputs(outside, scope, self.creator).await)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			test_root(async |outside| store.run_inputs(outside, scope, receiver).await)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			test_root(async |outside| store.events(outside, scope, cursor, None, 100).await)
				.await
				.unwrap()
				.is_empty(),
			"rolled back events became visible"
		);
		for _ in 0..2 {
			let mut queue = self.access().await;
			self.notify(&mut queue, receiver).await;
			queue.finish(Ok(())).await.unwrap();
			test_root(async |outside| {
				store
					.accept_run_message(outside, scope, self.creator, "alice", CONTENT, KEY, 4096)
					.await
			})
			.await
			.unwrap();
		}
		let inputs =
			test_root(async |outside| store.run_inputs(outside, scope, self.creator).await)
				.await
				.unwrap();
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].idempotency_key, KEY);
		assert_eq!(inputs[0].content, CONTENT);
		let message = inputs[0].message_id.expect("published local input");
		let notices = test_root(async |outside| store.run_inputs(outside, scope, receiver).await)
			.await
			.unwrap();
		assert_eq!(notices.len(), 1);
		let notice = notices[0].message_id.expect("published participant notice");
		let events =
			test_root(async |outside| store.events(outside, scope, cursor, None, 100).await)
				.await
				.unwrap();
		let messages: Vec<_> = events
			.iter()
			.filter(|e| e.kind == "message.created")
			.collect();
		assert_eq!(messages.len(), 2);
		assert_eq!(messages[0].data["id"], json!(notice));
		assert_eq!(messages[1].data["id"], json!(message));
		assert!(messages[0].sequence > cursor && messages[1].sequence > messages[0].sequence);
		let replay = test_root(async |outside| {
			store
				.events(outside, scope, messages[0].sequence, None, 100)
				.await
		})
		.await
		.unwrap();
		let ids: Vec<_> = replay
			.iter()
			.filter(|e| e.kind == "message.created")
			.map(|e| e.data["id"].clone())
			.collect();
		assert_eq!(ids, [json!(message)]);
	}
}

#[rstest::rstest]
#[case::dispatch(Dependency::Creator)]
#[case::settlement(Dependency::Card)]
#[tokio::test]
async fn queue_yields_busy_rows_before_publishing_events(
	#[case] target: Dependency,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	let rig = &queue.rig;
	let thread = queue.reader.thread_id;
	let participant = running(&rig.store, &rig.scope, thread, None).await;
	let receiver = rig
		.insert_run_in(thread, participant.id, "reviewer", "WAITING", None)
		.await;
	let before =
		test_root(async |outside| rig.store.events(outside, &rig.scope, 0, None, 100).await)
			.await
			.unwrap();
	assert!(
		before.len() < 100,
		"fixture cursor must cover every setup event"
	);
	let cursor = before.last().map_or(0, |event| event.sequence);
	let (early, row, competing) = timeout(WATCHDOG, queue.race_event(target, receiver))
		.await
		.expect("event race watchdog expired without a database outcome");
	eprintln!("event race {target:?}: early={early}, dependency={row:?}, competing={competing:?}");
	timeout(WATCHDOG, queue.verify_retry(receiver, cursor))
		.await
		.expect("same-key retry stalled after rollback");
	if let Some(message) = competing {
		// ADR 0222: a Card writer waits its turn for the Card instead of
		// refusing. The queue has not taken the event lock first, so the
		// competing write does not wait for it and nothing cycles.
		if matches!(target, Dependency::Card) {
			assert!(
				!early && row.is_ok() && message.is_ok(),
				"a Card writer must wait without a cycle: early={early}, row={row:?}, message={message:?}"
			);
			return;
		}
		let deadlocked =
			|result: &Result<()>| result.as_ref().is_err_and(|e| e.has_database_code("40P01"));
		assert!(
			early && (deadlocked(&row) ^ deadlocked(&message)),
			"unexpected wait outcome on {target:?}: early={early}, row={row:?}, message={message:?}"
		);
		panic!(
			"#1673: PostgreSQL broke an event lock cycle on {target:?} (40P01): row={row:?}, message={message:?}"
		);
	}
	let error = row.expect_err("a required busy row was treated as absent");
	assert!(
		error.has_database_code("55P03") && error.is_transient_database(),
		"{error:?}"
	);
	assert!(
		!early,
		"queue took the event lock before checking {target:?}"
	);
}
