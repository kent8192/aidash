use super::*;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::topology::journal::{AppliedTopology, Change};
use serde_json::json;
use std::{
	sync::Arc,
	time::{Duration, Instant},
};

/// Each attempt owns exactly the transaction it commits. A caller can redeliver
/// the same command after the five-attempt budget has been exhausted.
async fn submit(
	pool: &crate::database::native::Pool,
	scope: &TenancyScope,
	stream: &Stream,
	key: &str,
	change: &Change,
) -> Result<(Append, Duration)> {
	let mut longest = Duration::ZERO;
	for attempt in 1..=5 {
		let mut tx = pool.begin(scope).await?;
		let head: Option<i64> = crate::database::native::query_scalar(
			&Query::select()
				.column("sequence")
				.from("subnode_journal_events")
				.and_where(Expr::col("subnode").eq(Expr::value(stream.subnode)))
				.order_by(Alias::new("sequence"), reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let command = Command {
			expected_sequence: head.unwrap_or(0) as u64,
			sender_task: None,
			trace_id: stream.card,
			cause: None,
			at: chrono::Utc::now(),
			dedup_key: key.to_owned(),
			change: change.clone(),
		};
		let start = Instant::now();
		match stream.append(&mut *tx, command, None).await {
			Ok(result) => {
				tx.commit().await?;
				return Ok((result, longest.max(start.elapsed())));
			}
			Err(error) if batch::conflicted(&error) && attempt < 5 => {
				tx.rollback().await?;
				longest = longest.max(start.elapsed());
			}
			Err(error) => {
				tx.rollback().await?;
				return Err(error);
			}
		}
	}
	unreachable!()
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_subnode_appends_rebuild_search_rows(#[future] database: DatabaseFixture) {
	let database = database.await;
	let scope = database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let thread = store
		.create_thread(&scope, "alice", "Journal")
		.await
		.unwrap();
	let pool = crate::database::native::Pool::from(
		crate::database::runtime::connect(&database.url, 16)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	let stream = Stream {
		tenant: "acme".into(),
		node: aidash_domain::nodes::NodeName::derived("acme").to_string(),
		subnode: thread.id,
		card: thread.id,
	};
	let doc=serde_json::from_value(json!({
		"participants":[{"id":"worker","agent":"worker@1.0.0","why":"Process items"}],
		"shape":{"parallel":{"queue":"items","body":{"one":"worker","why":"Process item"}},"why":"Parallel processing"},
		"load_balancing":[{"queue":"items","source":{"items":[{"item_id":"first","instruction":"Process"}]},"completion_criteria":"Processed","why":"Process items concurrently"}],
		"threads":[],"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"Worker returns the result"
	})).unwrap();
	let topology = Change::TopologyApplied(Box::new(AppliedTopology {
		document: doc,
		conductor: Uuid::new_v4(),
		links: Default::default(),
		bindings: Default::default(),
		limits: Default::default(),
	}));
	submit(&pool, &scope, &stream, "apply", &topology)
		.await
		.unwrap();
	let barrier = Arc::new(tokio::sync::Barrier::new(16));
	let mut writers = tokio::task::JoinSet::new();
	for writer in 0..16 {
		let (pool, scope, stream, barrier) =
			(pool.clone(), scope.clone(), stream.clone(), barrier.clone());
		writers.spawn(async move {
			barrier.wait().await;
			let mut max = Duration::ZERO;
			for n in 0..50 {
				let key = format!("item-{writer}-{n}");
				let change = Change::Enqueued {
					queue: "items".into(),
					wave: Some(key.clone()),
					waiter: None,
					items: vec![
						serde_json::from_value(json!({"item_id":key,"instruction":"Process item"}))
							.unwrap(),
					],
				};
				loop {
					match submit(&pool, &scope, &stream, &key, &change).await {
						Ok((Append::Written(event, _), elapsed)) => {
							assert!(matches!(event.change, Change::Enqueued { .. }));
							max = max.max(elapsed);
							break;
						}
						Err(e) if batch::conflicted(&e) => tokio::task::yield_now().await,
						_ => panic!("append {key} failed or replayed unexpectedly"),
					}
				}
			}
			max
		});
	}
	let mut longest = Duration::ZERO;
	while let Some(done) = writers.join_next().await {
		longest = longest.max(done.unwrap());
	}
	println!(
		"16 writers x 50 appends: longest observed append through commit (includes folding and lock wait) {longest:?}"
	);
	assert!(
		matches!(submit(&pool,&scope,&stream,"apply",&topology).await.unwrap().0,Append::Replay(e) if e.sequence==1)
	);
	let mut tx = pool.begin(&scope).await.unwrap();
	let events = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
	let state = journal::fold(&events).unwrap();
	assert_eq!(
		(events.len(), state.sequence, state.seen.len()),
		(801, 801, 801)
	);
	let items = JournalItem::objects()
		.filter(JournalItem::field_subnode().eq(stream.subnode))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(items.len(), 800);
	for row in items {
		assert_eq!(
			row.record.0,
			serde_json::to_value(&state.queues[&row.queue].state.items[&row.item]).unwrap()
		);
		assert_eq!(row.status, "pending");
	}
	let participants = JournalParticipant::objects()
		.filter(JournalParticipant::field_subnode().eq(stream.subnode))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(participants.len(), 1);
	assert_eq!(
		participants[0].record.0["participant"],
		serde_json::to_value(&state.topology.unwrap().document.participants[0]).unwrap()
	);
	tx.commit().await.unwrap();
}
