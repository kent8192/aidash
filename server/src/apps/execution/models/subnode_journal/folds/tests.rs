use super::*;
use crate::{
	apps::{
		execution::{
			models::subnode_journal::tests::{queue_topology, submit},
			tests::native_database::{DatabaseFixture, database},
		},
		identity::services::execution::conductor::journal::{fetch_targets, read, read_cached},
	},
	cache::JournalCache,
	database::{
		fixture::PoolFixture as _,
		native::{Pool, Transaction},
	},
	egress_tests::statements::recorded,
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{nodes::DeploymentId, subnodes::SubnodeId};
use serde_json::json;

const DEPLOYMENT: &str = "aidash://folds";
const MANAGEMENT: Uuid = Uuid::from_u128(7);

/// A Journal of four events. The first applies a Topology, and each of the
/// others gives its Work Queue one item with the text `private <key>`.
struct Journal {
	store: Store,
	pool: Pool,
	scope: TenancyScope,
	stream: Stream,
	_database: DatabaseFixture,
}

fn enqueue(key: &str) -> Change {
	Change::Enqueued {
		queue: "items".into(),
		waiter: None,
		wave: Some(key.into()),
		items: vec![
			serde_json::from_value(
				json!({"item_id": key, "instruction": format!("private {key}")}),
			)
			.unwrap(),
		],
	}
}

fn view(folded: &Folded) -> Value {
	json!([*folded.state, folded.management_subnode])
}

fn on_the_events(statements: &[String]) -> usize {
	statements
		.iter()
		.filter(|sql| sql.contains("subnode_journal_events"))
		.count()
}

impl Journal {
	async fn new(database: DatabaseFixture) -> Self {
		database.tenant("acme").await;
		let store = Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse(DEPLOYMENT).unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let journal = Self {
			stream: new_stream(&store, &scope).await,
			pool: database.pool().await,
			store,
			scope,
			_database: database,
		};
		let mut tx = journal.begin().await;
		let apply = journal.command(0, "apply", queue_topology());
		journal
			.stream
			.append(&mut *tx, apply, Some(MANAGEMENT))
			.await
			.unwrap();
		tx.commit().await.unwrap();
		for key in ["item-2", "item-3", "item-4"] {
			journal.add(key).await;
		}
		journal
	}

	async fn begin(&self) -> Transaction {
		self.pool.begin(&self.scope).await.unwrap()
	}

	fn command(&self, expected_sequence: u64, key: &str, change: Change) -> Command {
		Command {
			expected_sequence,
			sender_task: None,
			cause: None,
			dedup_key: key.into(),
			trace_id: self.stream.card,
			at: chrono::Utc::now(),
			change,
		}
	}

	/// Enqueue the item `key` in a transaction of its own.
	async fn add(&self, key: &str) {
		let (append, _) = submit(&self.pool, &self.scope, &self.stream, key, &enqueue(key))
			.await
			.unwrap();
		assert!(
			matches!(append, Append::Written(event, ..) if matches!(event.change, Change::Enqueued { .. }))
		);
	}

	/// Enqueue the item `key` in `tx`.
	async fn append(&self, tx: &mut dyn TransactionExecutor, key: &str) -> Append {
		let before = self.stream.folded(tx).await.unwrap().state.sequence;
		let command = self.command(before, key, enqueue(key));
		self.stream.append(tx, command, None).await.unwrap()
	}

	async fn folded(&self) -> Folded {
		let mut tx = self.begin().await;
		let folded = self.stream.folded(&mut *tx).await.unwrap();
		tx.rollback().await.unwrap();
		folded
	}

	/// What folding every stored event gives.
	async fn replayed(&self) -> Value {
		let mut tx = self.begin().await;
		let rows = self.stream.rows(&mut *tx).await.unwrap();
		tx.rollback().await.unwrap();
		let events = self.stream.decode(rows).unwrap();
		json!([journal::fold(&events).unwrap(), MANAGEMENT])
	}

	/// Where the fold that this process keeps ends.
	fn kept(&self) -> i64 {
		folds().get(&self.stream).unwrap().sequence
	}

	/// The rows that the next read gets, and whether each brings its event.
	async fn next_rows(&self) -> Vec<(i64, bool)> {
		let fold = folds().get(&self.stream).unwrap();
		let known = BTreeMap::from([(&self.stream, fold)]);
		let mut tx = self.begin().await;
		let rows = read_after(&mut *tx, &BTreeSet::from([&self.stream]), &known)
			.await
			.unwrap();
		tx.rollback().await.unwrap();
		rows[&self.stream.subnode]
			.iter()
			.map(|row| (row.event.sequence, !row.event.event.0.is_null()))
			.collect()
	}

	/// Change stored events without telling anyone.
	async fn update_events(&self, event: &str, sequences: std::ops::RangeInclusive<i64>) {
		let changed = sqlx::query(&format!(
			"UPDATE subnode_journal_events SET event = {event}
			 WHERE subnode = $1 AND sequence BETWEEN $2 AND $3"
		))
		.bind(self.stream.subnode)
		.bind(sequences.start())
		.bind(sequences.end())
		.execute(self.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(changed.rows_affected() as usize, sequences.count());
	}

	/// Store events with other texts under the same sequences and keys.
	async fn restore(&self, first: i64, text: &str) {
		sqlx::query(
			"WITH old AS (
				DELETE FROM subnode_journal_events WHERE subnode = $1 AND sequence >= $2
				RETURNING *
			)
			INSERT INTO subnode_journal_events
				(subnode, tenant, node, card, sequence, management_subnode, dedup_key, event)
			SELECT subnode, tenant, node, card, sequence, management_subnode, dedup_key,
				replace(event::text, 'private', $3)::jsonb
			FROM old",
		)
		.bind(self.stream.subnode)
		.bind(first)
		.bind(text)
		.execute(self.pool.fixture_driver())
		.await
		.unwrap();
	}

	/// Whether `text` is in what a direct and a cached read in `tx` give.
	async fn shows(
		&self,
		tx: &mut dyn TransactionExecutor,
		cache: &JournalCache,
		text: &str,
	) -> [bool; 2] {
		let direct = read(tx, self.stream.subnode).await.unwrap();
		let cached = read_cached(tx, self.stream.subnode, DEPLOYMENT, cache)
			.await
			.unwrap();
		[direct, cached].map(|saved| json!(saved.unwrap()).to_string().contains(text))
	}

	/// [`Self::shows`] in a transaction of its own.
	async fn shown(&self, cache: &JournalCache, text: &str) -> [bool; 2] {
		let mut tx = self.begin().await;
		let shown = self.shows(&mut *tx, cache, text).await;
		tx.rollback().await.unwrap();
		shown
	}

	/// The latest committed event, as the shared cache looks it up.
	async fn head(&self) -> (u64, Option<String>) {
		let mut tx = self.begin().await;
		let targets = fetch_targets(&mut *tx, DEPLOYMENT, &[self.stream.subnode])
			.await
			.unwrap();
		tx.rollback().await.unwrap();
		let target = &targets[&self.stream.subnode];
		(target.committed_sequence, target.head_dedup_key.clone())
	}
}

async fn new_stream(store: &Store, scope: &TenancyScope) -> Stream {
	let thread = store.create_thread(scope, "alice", "Folds").await.unwrap();
	Stream {
		tenant: "acme".into(),
		node: thread.node.to_string(),
		card: thread.id,
		subnode: thread.id,
	}
}

#[rstest::rstest]
#[tokio::test]
async fn reads_and_appends_load_only_the_events_since_the_last_fold(
	#[future(awt)] database: DatabaseFixture,
) {
	let journal = Journal::new(database).await;
	let first = view(&journal.folded().await);
	assert_eq!(first, journal.replayed().await);

	// From here on, whatever loads one of these events again fails.
	journal
		.update_events("jsonb_build_array(event)", 2..=3)
		.await;
	let mut tx = journal.begin().await;
	let rows = journal.stream.rows(&mut *tx).await.unwrap();
	assert!(journal.stream.decode(rows).is_err());
	tx.rollback().await.unwrap();

	let (again, statements) = recorded(journal.folded()).await;
	assert_eq!(view(&again), first);
	assert_eq!(on_the_events(&statements), 1, "{statements:#?}");
	assert_eq!(journal.next_rows().await, [(4, false)], "not one event");

	journal.add("item-5").await;
	batch::scope(async {
		let mut tx = journal.begin().await;
		batch::begin(&mut *tx).await.unwrap();
		journal.append(&mut *tx, "item-6").await;
		batch::flush(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
	})
	.await;
	assert_eq!(journal.next_rows().await, [(5, false), (6, true)]);
	let later = view(&journal.folded().await);
	let mut tx = journal.begin().await;
	let saved = read(&mut *tx, journal.stream.subnode)
		.await
		.unwrap()
		.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(saved.subnode, Some(SubnodeId(MANAGEMENT)));
	assert_eq!(saved.runtime.queues["items"].state.items.len(), 5);

	journal.update_events("event->0", 2..=3).await;
	assert_eq!(later, journal.replayed().await);
}

#[rstest::rstest]
#[tokio::test]
async fn own_events_leave_no_trace_unless_they_are_committed(
	#[future(awt)] database: DatabaseFixture,
) {
	let journal = Journal::new(database).await;
	let before = view(&journal.folded().await);

	let mut tx = journal.begin().await;
	journal.append(&mut *tx, "mine").await;
	// A savepoint gives its rows another XID, also after it is released.
	tx.savepoint("released").await.unwrap();
	journal.append(&mut *tx, "nested").await;
	tx.release_savepoint("released").await.unwrap();
	tx.savepoint("undone").await.unwrap();
	journal.append(&mut *tx, "undone").await;
	assert_eq!(
		journal
			.stream
			.folded(&mut *tx)
			.await
			.unwrap()
			.state
			.sequence,
		7
	);
	tx.rollback_to_savepoint("undone").await.unwrap();
	let own = journal.stream.folded(&mut *tx).await.unwrap().state;
	assert_eq!(own.sequence, 6);
	assert!(own.seen.contains_key("mine") && own.seen.contains_key("nested"));
	assert_eq!(view(&journal.folded().await), before, "nobody else's");
	tx.rollback().await.unwrap();
	assert_eq!(view(&journal.folded().await), before);
	assert_eq!(journal.kept(), 4);

	// Another event takes the sequence that the rolled back one had.
	batch::scope(async {
		let mut tx = journal.begin().await;
		batch::begin(&mut *tx).await.unwrap();
		journal.append(&mut *tx, "theirs").await;
		let again = journal.append(&mut *tx, "theirs").await;
		assert!(matches!(again, Append::Replay(event) if event.sequence == 5));
		let staged = journal.stream.folded(&mut *tx).await.unwrap().state;
		assert_eq!(staged.sequence, 5);
		assert_eq!(view(&journal.folded().await), before, "only staged");
		batch::flush(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
	})
	.await;
	let after = journal.folded().await;
	assert!(after.state.seen.contains_key("theirs") && !after.state.seen.contains_key("mine"));
	assert_eq!(view(&after), journal.replayed().await);
	assert_eq!(journal.kept(), 5);
}

#[rstest::rstest]
#[tokio::test]
async fn an_older_transaction_keeps_nothing_that_it_cannot_vouch_for(
	#[future(awt)] database: DatabaseFixture,
) {
	let journal = Journal::new(database).await;
	assert_eq!(journal.folded().await.state.sequence, 4);

	// By its XID alone, the next event could be this transaction's own.
	let mut older = journal.begin().await;
	older
		.fetch_one("SELECT pg_current_xact_id()::text AS id", vec![])
		.await
		.unwrap();
	// This one does not see the next event at all.
	let mut snapshot = journal
		.pool
		.begin_serializable(&journal.scope)
		.await
		.unwrap();
	let unchanged = journal.stream.folded(&mut *snapshot).await.unwrap();
	assert_eq!(unchanged.state.sequence, 4);

	journal.add("item-5").await;
	let seen = journal.stream.folded(&mut *older).await.unwrap();
	assert_eq!((seen.state.sequence, journal.kept()), (5, 4));
	older.rollback().await.unwrap();

	assert_eq!(journal.folded().await.state.sequence, 5);
	assert_eq!(journal.kept(), 5);
	let still = journal.stream.folded(&mut *snapshot).await.unwrap();
	assert_eq!(view(&still), view(&unchanged));
	assert_eq!(journal.kept(), 5, "an older version came late");
	snapshot.rollback().await.unwrap();
}

/// An erasure tells no cache. Each reader learns about it from PostgreSQL, so
/// one in another process does as well.
#[rstest::rstest]
#[tokio::test]
async fn an_erasure_withdraws_the_old_texts_from_every_reader(
	#[future(awt)] database: DatabaseFixture,
) {
	let journal = Journal::new(database).await;
	let cache = JournalCache::in_memory_default();
	let erase = async |tx: &mut dyn TransactionExecutor, item: &str| {
		journal
			.stream
			.rewrite(tx, |events| {
				for event in events {
					if let Change::Enqueued { items, .. } = &mut event.change
						&& items[0].item_id == item
					{
						items[0].instruction = "[erased]".into();
					}
				}
			})
			.await
			.unwrap();
	};
	let head = journal.head().await;
	assert_eq!(head, (4, Some("item-4".into())));
	for _ in 0..2 {
		assert_eq!(journal.shown(&cache, "private item-2").await, [true; 2]);
	}
	assert_eq!(cache.stats().journal_exact_hits, 1);

	let mut tx = journal.begin().await;
	erase(&mut *tx, "item-2").await;
	assert_eq!(
		journal.shows(&mut *tx, &cache, "private item-2").await,
		[false; 2]
	);
	assert_eq!(journal.shown(&cache, "private item-2").await, [true; 2]);
	tx.rollback().await.unwrap();
	assert_eq!(journal.shown(&cache, "private item-2").await, [true; 2]);

	// Neither the first event nor the last one has the text.
	let mut tx = journal.begin().await;
	erase(&mut *tx, "item-2").await;
	tx.commit().await.unwrap();
	assert_eq!(journal.head().await, head);
	assert_eq!(journal.shown(&cache, "private item-2").await, [false; 2]);
	assert_eq!(journal.shown(&cache, "private item-3").await, [true; 2]);

	// The Journal can have grown before the next read.
	let mut tx = journal.begin().await;
	erase(&mut *tx, "item-3").await;
	assert_eq!(
		journal.shows(&mut *tx, &cache, "private item-3").await,
		[false; 2],
		"not what the first transaction read"
	);
	tx.commit().await.unwrap();
	journal.add("item-5").await;
	assert_eq!(journal.shown(&cache, "private item-3").await, [false; 2]);
	assert_eq!(journal.shown(&cache, "private item-5").await, [true; 2]);
	assert_eq!(view(&journal.folded().await), journal.replayed().await);
}

#[rstest::rstest]
#[tokio::test]
async fn a_restored_history_is_folded_from_its_first_event(
	#[future(awt)] database: DatabaseFixture,
) {
	let journal = Journal::new(database).await;
	let cache = JournalCache::in_memory_default();
	let head = journal.head().await;
	assert_eq!(journal.shown(&cache, "private item-3").await, [true; 2]);
	journal.restore(1, "restored").await;
	assert_eq!(journal.head().await, head);
	assert_eq!(journal.shown(&cache, "private item-3").await, [false; 2]);
	assert_eq!(journal.shown(&cache, "restored item-3").await, [true; 2]);

	// Only the end, and it has grown past the fold that is kept.
	assert_eq!(journal.kept(), 4);
	journal
		.update_events(
			"jsonb_set(event, '{change,enqueued,items,0,instruction}', '\"replaced\"')",
			3..=4,
		)
		.await;
	sqlx::query(
		"INSERT INTO subnode_journal_events
			(subnode, tenant, node, card, sequence, dedup_key, event)
		SELECT subnode, tenant, node, card, 5, 'item-5',
			replace(replace(event::text, 'item-4', 'item-5'), '\"sequence\": 4', '\"sequence\": 5')::jsonb
		FROM subnode_journal_events WHERE subnode = $1 AND sequence = 4",
	)
	.bind(journal.stream.subnode)
	.execute(journal.pool.fixture_driver())
	.await
	.unwrap();
	let folded = journal.folded().await;
	assert_eq!(folded.state.sequence, 5);
	assert_eq!(view(&folded), journal.replayed().await);
}

#[rstest::rstest]
#[tokio::test]
async fn several_journals_are_read_in_one_statement(#[future(awt)] database: DatabaseFixture) {
	let journal = Journal::new(database).await;
	assert_eq!(journal.folded().await.state.sequence, 4);
	let unread = new_stream(&journal.store, &journal.scope).await;
	submit(
		&journal.pool,
		&journal.scope,
		&unread,
		"apply",
		&queue_topology(),
	)
	.await
	.unwrap();
	let empty = new_stream(&journal.store, &journal.scope).await;
	let twice = journal.stream.clone();
	let streams = [journal.stream.clone(), unread, empty, twice];
	let read_all = async || {
		let mut tx = journal.begin().await;
		let folded = Stream::folded_all(&mut *tx, &streams).await.unwrap();
		tx.rollback().await.unwrap();
		folded
	};

	let (folded, statements) = recorded(read_all()).await;
	assert_eq!(on_the_events(&statements), 1, "{statements:#?}");
	let sequences = streams
		.each_ref()
		.map(|s| folded[&s.subnode].state.sequence);
	assert_eq!(sequences, [4, 1, 0, 4]);
	assert_eq!(
		view(&folded[&journal.stream.subnode]),
		journal.replayed().await
	);

	// Only the Journal that was replaced is read a second time.
	journal.restore(1, "restored").await;
	let (folded, statements) = recorded(read_all()).await;
	assert_eq!(on_the_events(&statements), 2, "{statements:#?}");
	let sequences = streams
		.each_ref()
		.map(|s| folded[&s.subnode].state.sequence);
	assert_eq!(sequences, [4, 1, 0, 4]);
	assert_eq!(
		view(&folded[&journal.stream.subnode]),
		journal.replayed().await
	);
}

fn stream(n: u128) -> Stream {
	Stream {
		tenant: "acme".into(),
		node: "node".into(),
		card: Uuid::nil(),
		subnode: Uuid::from_u128(n),
	}
}

fn fold(origin: &str, sequence: i64, measured: usize) -> Fold {
	Fold {
		origin: origin.into(),
		sequence,
		version: sequence.to_string(),
		folded: Folded::default(),
		size: Size { measured, added: 0 },
	}
}

impl Folds {
	fn sequences(&self) -> Vec<(u128, i64)> {
		self.kept
			.iter()
			.map(|(stream, kept)| (stream.subnode.as_u128(), kept.fold.sequence))
			.collect()
	}

	fn unread_for(&mut self, n: u128, time: Duration) {
		self.kept.get_mut(&stream(n)).unwrap().used -= time;
	}
}

#[rstest::rstest]
fn folds_make_room_by_the_last_time_they_were_read() {
	let mut folds = Folds::new(3 * (OVERHEAD + 100));
	for n in 1..=3 {
		assert!(folds.publish(&stream(n), fold("a", 1, 100)).is_empty());
		folds.unread_for(n, Duration::from_secs(9 - n as u64));
	}
	folds.get(&stream(1)).unwrap();
	assert_eq!(folds.publish(&stream(4), fold("a", 1, 100)).len(), 1);
	assert_eq!(folds.sequences(), [(1, 1), (3, 1), (4, 1)]);

	// One without a reader goes even if there is room.
	folds.unread_for(3, IDLE + Duration::from_secs(1));
	folds.get(&stream(4)).unwrap();
	assert_eq!(folds.sequences(), [(1, 1), (4, 1)]);

	// One that is too large by itself takes all of it and stays.
	folds.publish(&stream(5), fold("a", 1, 3 * (OVERHEAD + 100)));
	assert_eq!(folds.sequences(), [(5, 1)]);
}

#[rstest::rstest]
fn a_late_reader_does_not_replace_a_newer_fold() {
	let mut folds = Folds::new(CAPACITY);
	for (origin, sequence, kept) in [
		("a", 5, 5),
		("a", 4, 5),
		("a", 5, 5),
		("a", 6, 6),
		("b", 1, 1),
	] {
		folds.publish(&stream(1), fold(origin, sequence, 0));
		assert_eq!(folds.sequences(), [(1, kept)], "{origin} {sequence}");
	}
}

#[rstest::rstest]
fn forgetting_a_fold_spares_the_one_that_replaced_it() {
	let mut folds = Folds::new(CAPACITY);
	folds.publish(&stream(1), fold("a", 5, 0));
	let old = folds.get(&stream(1)).unwrap();
	folds.publish(&stream(1), fold("a", 6, 0));
	folds.forget(&stream(1), &old);
	assert_eq!(folds.sequences(), [(1, 6)]);
	let new = folds.get(&stream(1)).unwrap();
	folds.forget(&stream(1), &new);
	assert!(folds.sequences().is_empty());
}

#[rstest::rstest]
fn a_fold_weighs_what_its_state_does_and_not_its_events() {
	let state = State::default();
	let json = serde_json::to_vec(&state).unwrap().len();
	let mut size = Size::default();
	for (events, bytes) in [(100 * json, json), (json, 2 * json), (1, json)] {
		size = size.grown(events, &state).unwrap();
		assert_eq!(size.bytes(), OVERHEAD + bytes);
	}
}
