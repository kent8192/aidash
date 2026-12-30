use super::*;
use crate::apps::execution::models::event_records;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::test_root;
use crate::egress_tests::statements::recorded;
use aidash_server::database::fixture::PoolFixture as _;
use rstest::{fixture, rstest};
use serde_json::json;
use std::{collections::BTreeSet, time::Duration as Timeout};

struct QueuedEvents {
	database: DatabaseFixture,
	events: Vec<Event>,
}

#[fixture]
async fn queued_events(
	#[default(3)] count: i64,
	#[future] database: DatabaseFixture,
) -> QueuedEvents {
	let database = database.await;
	let scope = database.tenant("acme").await;
	let pool = database.pool().await;
	let mut events = Vec::new();
	for sequence in 1..=count {
		let id = pool
			.atomic(&scope, async |tx| {
				event_records::record(tx, None, "fixture", json!({"sequence":sequence}), None).await
			})
			.await
			.unwrap();
		events.push(
			pool.atomic(&scope, async |tx| {
				Ok(Event::objects()
					.filter(Event::field_id().eq(id))
					.get_with_db(tx)
					.await?)
			})
			.await
			.unwrap(),
		);
	}
	QueuedEvents { database, events }
}

#[rstest]
#[tokio::test]
async fn concurrent_publishers_claim_disjoint_bounded_batches(
	#[future]
	#[with(103)]
	queued_events: QueuedEvents,
) {
	// Arrange
	let fixture = queued_events.await;
	let pool = fixture.database.pool().await;
	// Act
	let (first, second) = tokio::join!(
		async {
			tokio::spawn({
				let pool = pool.clone();
				async move { test_root(async |outside| Event::claim_outbox(outside, &pool).await).await }
			})
			.await
			.unwrap()
		},
		test_root(async |outside| Event::claim_outbox(outside, &pool).await)
	);
	let first = first.unwrap();
	let second = second.unwrap();
	// Assert
	// SKIP LOCKED may interleave row acquisition between the two publishers.
	// Each claim stays bounded, and the two claims cover the queue exactly once.
	assert!((1..=100).contains(&first.len()));
	assert!((1..=100).contains(&second.len()));
	assert_eq!(first.len() + second.len(), fixture.events.len());
	let ids: BTreeSet<_> = first.iter().chain(&second).map(|event| event.id).collect();
	assert_eq!(ids.len(), first.len() + second.len());
	assert_eq!(ids, fixture.events.iter().map(|event| event.id).collect());
	for batch in [&first, &second] {
		assert!(
			batch
				.iter()
				.all(|event| event.next_attempt_at == batch[0].next_attempt_at)
		);
	}
	// A poll with no due events needs only the claim read, including its clock.
	let (empty, statements) = recorded(test_root(async |outside| {
		Event::claim_outbox(outside, &pool).await
	}))
	.await;
	assert!(empty.unwrap().is_empty());
	let reads = statements
		.iter()
		.filter(|sql| sql.contains("CURRENT_TIMESTAMP") || sql.contains("next_attempt_at"))
		.count();
	assert_eq!(reads, 1, "{statements:#?}");
}

#[rstest]
#[tokio::test]
async fn a_locked_event_does_not_stall_the_next_publisher(#[future] queued_events: QueuedEvents) {
	// Arrange
	let fixture = queued_events.await;
	let pool = fixture.database.pool().await;
	let connection = fixture.database.lease.handle();
	let locked_id = fixture.events[0].id;
	connection
		.atomic(async |tx| {
			aidash_server::database::lock_order::query_all(
				tx,
				aidash_server::database::lock_order::LockResource::Events,
				vec![aidash_server::database::lock_order::LockKey::Uuid(
					locked_id,
				)],
				aidash_server::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Event::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(locked_id)))
					.order_by(Alias::new("sequence"), reinhardt::query::Order::Asc)
					.to_owned(),
				None,
				None,
			)
			.await
			.unwrap();
			// Act
			let claimed = tokio::time::timeout(
				Timeout::from_secs(3),
				// On a task of its own: this one holds the locked event.
				tokio::spawn({
					let pool = pool.clone();
					test_root(async move |outside| Event::claim_outbox(outside, &pool).await)
				}),
			)
			.await
			.expect("SKIP LOCKED must not wait for this transaction")
			.unwrap()
			.unwrap();
			// Assert
			assert_eq!(claimed.len(), 2);
			assert!(claimed.iter().all(|event| event.id != locked_id));
			Result::Ok(())
		})
		.await
		.unwrap();
	let remaining = test_root(async |outside| Event::claim_outbox(outside, &pool).await)
		.await
		.unwrap();
	assert_eq!(
		remaining.iter().map(|event| event.id).collect::<Vec<_>>(),
		[locked_id]
	);
}

#[rstest]
#[tokio::test]
async fn retry_retains_payload_and_fences_late_publication_results(
	#[future]
	#[with(1)]
	queued_events: QueuedEvents,
) {
	// Arrange
	let fixture = queued_events.await;
	let pool = fixture.database.pool().await;
	let mut connection = fixture.database.lease.handle();
	let first = test_root(async |outside| Event::claim_outbox(outside, &pool).await)
		.await
		.unwrap()
		.pop()
		.unwrap();
	// Act
	assert!(
		crate::database::test_root(async |outside| first
			.finish_publication(outside, &pool, Some("broker unavailable".into()))
			.await)
		.await
		.unwrap()
	);
	assert!(
		test_root(async |outside| Event::claim_outbox(outside, &pool).await)
			.await
			.unwrap()
			.is_empty()
	);
	let saved = Event::objects()
		.filter(Event::field_id().eq(first.id))
		.get_with_db(&mut connection)
		.await
		.unwrap();
	assert_eq!(saved.publish_error.as_deref(), Some("broker unavailable"));
	assert_eq!(saved.data, first.data);
	assert_eq!(saved.published_at, None);
	Event::objects()
		.filter(Event::field_id().eq(first.id))
		.update_fields_with_conn(
			&mut connection,
			[(
				Event::field_next_attempt_at(),
				first.next_attempt_at - Duration::minutes(1),
			)],
		)
		.await
		.unwrap();
	let retry = test_root(async |outside| Event::claim_outbox(outside, &pool).await)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(
		!crate::database::test_root(async |outside| first
			.finish_publication(outside, &pool, None)
			.await)
		.await
		.unwrap()
	);
	assert!(
		crate::database::test_root(async |outside| retry
			.finish_publication(outside, &pool, None)
			.await)
		.await
		.unwrap()
	);
	assert!(
		!crate::database::test_root(async |outside| first
			.finish_publication(outside, &pool, Some("stale failure".into()))
			.await)
		.await
		.unwrap()
	);
	// Assert
	let saved = Event::objects()
		.filter(Event::field_id().eq(first.id))
		.get_with_db(&mut connection)
		.await
		.unwrap();
	assert!(saved.published_at.is_some());
	assert_eq!(saved.publish_error, None);
	assert_eq!(saved.data, first.data);
	assert!(
		test_root(async |outside| Event::claim_outbox(outside, &pool).await)
			.await
			.unwrap()
			.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn concurrent_duplicate_receipts_have_one_durable_winner(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let mut connection = database.lease.handle();
	let pool = database.pool().await;
	let id = Uuid::new_v4();
	// Act
	let (first, second) = tokio::join!(
		async {
			tokio::spawn({
				let pool = pool.clone();
				async move { test_root(async |outside| Inbox::receive(outside, &pool, id).await).await }
			})
			.await
			.unwrap()
		},
		test_root(async |outside| Inbox::receive(outside, &pool, id).await)
	);
	// Assert
	assert_eq!(
		usize::from(first.unwrap()) + usize::from(second.unwrap()),
		1
	);
	assert!(
		!test_root(async |outside| Inbox::receive(outside, &pool, id).await)
			.await
			.unwrap()
	);
	let inbox = Inbox::objects()
		.all()
		.all_with_db(&mut connection)
		.await
		.unwrap();
	assert_eq!(inbox.len(), 1);
	assert_eq!(inbox[0].event_id, id);
}
