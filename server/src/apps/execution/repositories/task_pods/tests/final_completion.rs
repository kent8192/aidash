//! Completion without another Stint, with real completion events and immutable child deltas.
use super::*;
use crate::apps::execution::{
	repositories::task_pods::publication::fixtures, test_database::DatabaseFuture,
};
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_result::Notify as _;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use serde_json::json;
use std::collections::BTreeMap;

/// What another Agent receives: the words as they are when Aidash reports nothing.
fn received(completion: &Completion) -> String {
	if completion.report.is_empty() {
		completion.text.clone()
	} else {
		completion.delivery().render()
	}
}

struct Family {
	store: Store,
	scope: TenancyScope,
	thread: Thread,
	parent: Task,
	_blobs: tempfile::TempDir,
}

impl Family {
	async fn new(db: &DatabaseFixture) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://final-fold").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
		store.capabilities = store
			.capabilities
			.clone()
			.with_blob_store(std::sync::Arc::new(
				aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
			));
		// Threads need the Tenant's authorization bundle, which the bare root lacks.
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Final Fold")
			.await
			.unwrap();
		let parent = running(&store, &scope, thread.id, None).await;
		Self {
			store,
			scope,
			thread,
			parent,
			_blobs: blobs,
		}
	}

	/// A Card with one Work Queue item, whose own Task is the family's parent.
	/// The dispatcher makes that Task in a Subnode, a Thread `nested` in the Card.
	async fn item(db: &DatabaseFixture, nested: bool) -> (Self, Uuid, String) {
		use crate::authorization::execution::conductor::work_queues::pass_tests;
		let (mut store, scope, card) = pass_tests::queue_card(db, &["reader"]).await;
		let blobs = tempfile::tempdir().unwrap();
		store.capabilities = store
			.capabilities
			.clone()
			.with_blob_store(std::sync::Arc::new(
				aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
			));
		let mut thread =
			crate::database::test_root(async |outside| store.thread(outside, &scope, card).await)
				.await
				.unwrap();
		if nested {
			thread = subnode(&store, &scope, &thread).await;
		}
		let parent = running(&store, &scope, thread.id, None).await;
		let item = pass_tests::dispatched_item(&store, &scope, card, parent.id).await;
		let family = Self {
			store,
			scope,
			thread,
			parent,
			_blobs: blobs,
		};
		(family, card, item)
	}

	// Seed the detached result a child would otherwise obtain by reading a Pod.
	// The actual completion transaction assigns its ordering and persists its Message.
	async fn child(&self, bytes: &'static [u8], paths: &[&str], activity: i64) -> (Uuid, Digest) {
		let child = self.prepared_child(bytes, paths, activity).await;
		self.complete(child.0).await;
		child
	}

	async fn prepared_child(
		&self,
		bytes: &'static [u8],
		paths: &[&str],
		activity: i64,
	) -> (Uuid, Digest) {
		let child = running(
			&self.store,
			&self.scope,
			self.thread.id,
			Some(self.parent.id),
		)
		.await;
		let space = self.thread.scratch_space_id;
		let lower =
			test_root(async |outside| bases::ensure(outside, &self.store, "acme", space).await)
				.await
				.unwrap();
		let d = fixtures::store_blobs(&self.store, "acme", [bytes.to_vec()]).await[0];
		let files = paths.iter().map(|p| (p.to_string(), d)).collect();
		let version = fixtures::store_version(&self.store, "acme", space, files, false).await;
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let mut layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			child.id,
			SpaceAncestor {
				id: lower.id,
				seq: None,
			},
			&lower,
			None,
			0,
		);
		layer.last_active_at = DateTime::from_timestamp(activity, 0).unwrap();
		layer.result_version_id = Some(version.id);
		// No sandbox ran for this child. Keep the detached result on a
		// volume-free Stowed Layer until the parent consumes it.
		lifecycle::insert_without_volume(&mut tx, layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(child.id, d)
	}

	async fn complete_in(&self, tx: &mut crate::database::native::Transaction, task: Uuid) {
		let key = format!("complete-{task}");
		self.store
			.complete_in(
				tx,
				task,
				"alice",
				&key,
				&Completion::new(task, &key, "done".into(), None),
				Default::default(),
				None,
				&[],
			)
			.await
			.unwrap();
	}

	async fn completions(&self) -> Vec<(String, i64)> {
		test_root(async |outside| {
			self.store
				.events(outside, &self.scope, 0, Some(self.thread.id), 1000)
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.filter(|event| event.kind == "task.completed")
		.map(|event| {
			(
				event.data["task"]["id"].as_str().unwrap().to_owned(),
				event.sequence,
			)
		})
		.collect()
	}

	async fn complete(&self, task: Uuid) -> String {
		self.complete_as(task, &format!("complete-{task}")).await
	}

	/// Complete `task` in the attempt that `key` names, and read its completion as
	/// [`received`] does.
	async fn complete_as(&self, task: Uuid, key: &str) -> String {
		let completion = self
			.store
			.complete_from_run(
				&self.scope,
				task,
				"alice",
				key,
				&Completion::new(task, key, "done".into(), None),
				Default::default(),
				None,
				&[],
			)
			.await
			.unwrap()
			.1;
		received(&completion)
	}

	/// A Layer of `task` that no sandbox used.
	async fn unfolded_layer(&self, task: Uuid) {
		let space = self.thread.scratch_space_id;
		let lower =
			test_root(async |outside| bases::ensure(outside, &self.store, "acme", space).await)
				.await
				.unwrap();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			task,
			SpaceAncestor {
				id: lower.id,
				seq: None,
			},
			&lower,
			None,
			0,
		);
		lifecycle::insert_without_volume(&mut tx, layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	async fn hold_fold(&self, task: Uuid, pending: bool) {
		sqlx::query("UPDATE execution_task_layers SET fold_pending = $1 WHERE task_id = $2")
			.bind(pending)
			.bind(task)
			.execute(self.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	/// What a completed `task`'s Fold records when its copy cannot be read.
	async fn refuse_fold(&self, task: Uuid) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::apps::workspaces::models::Message::record_fold(
			&mut *tx,
			Completion::message_id(task, &format!("complete-{task}")),
			&[aidash_domain::agent_result::CompletionNotice::LayerDiscarded],
			&aidash_domain::scratch::fold::FoldResult::Refused("unreadable".into()),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// How the attempt of the Work Queue item whose own Task is `task` settled.
	async fn item_settlement(
		&self,
		task: Uuid,
	) -> Option<aidash_domain::settlement::SettlementOutcome> {
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::apps::execution::repositories::settlement::latest_for_task_in(&mut *tx, task)
			.await
			.unwrap()
			.map(|record| record.outcome().clone())
	}

	async fn layer(&self, id: Uuid) -> Option<TaskLayer> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
	}

	async fn current_files(&self) -> fold::Files {
		let row = test_root(async |outside| {
			bases::ensure(outside, &self.store, "acme", self.thread.scratch_space_id).await
		})
		.await
		.unwrap();
		fold::load_base(&self.store, "acme", &row.digest, row.manifest_bytes as u64)
			.await
			.unwrap()
	}
}

/// A Subnode's Thread in `card`, which only a conducted Card can have.
async fn subnode(store: &Store, scope: &TenancyScope, card: &Thread) -> Thread {
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::database::lock_order::execute_update_for(
		&mut *tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(card.id)],
		false,
		|update| {
			update
				.value("conducted", true)
				.and_where(Expr::col("id").eq(Expr::value(card.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// Creating a Thread asks for its Node first, which comes before Threads (ADR 0256).
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let thread = store
		.create_thread_in(
			&mut tx,
			crate::store::ThreadInsert {
				card_thread_id: Some(card.id),
				id: Uuid::new_v4(),
				tenant: "acme",
				node: &card.node,
				title: "Queue Subnode",
				scratch_space_id: card.scratch_space_id,
				created_by: "alice",
				completion_review: None,
			},
		)
		.await
		.unwrap();
	store
		.record_thread_tenant_in(&mut tx, thread.id, "acme", "alice")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	thread
}

pub(super) async fn running(
	store: &Store,
	scope: &TenancyScope,
	thread: Uuid,
	parent_id: Option<Uuid>,
) -> Task {
	let input = NewTask {
		title: "Fold work".into(),
		description: "Complete work".into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: Vec::new(),
		parent_id,
	};
	let task = store
		.create_task(scope, thread, &input, "alice", None)
		.await
		.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(task.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "RUNNING")
				.value("owner", "alice")
				.and_where(Expr::col("id").eq(Expr::value(task.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	test_root(async |outside| store.task(outside, scope, task.id).await)
		.await
		.unwrap()
}

#[rstest::rstest]
#[case::legacy(false)]
#[case::staged(true)]
#[tokio::test]
async fn publication_orders_pending_children_after_a_historical_result_before_same_owner_fold(
	#[future] database: DatabaseFixture,
	#[case] staged: bool,
) {
	let db = database.await;
	let mut f = Family::new(&db).await;
	let (old, _) = f.child(b"old", &["shared/order"], 300).await;
	if !staged {
		f.store.pool = f.store.pool.clone().with_legacy_events();
	}
	let (a, _) = f.prepared_child(b"a", &["shared/order"], 200).await;
	let (b, last) = f.prepared_child(b"b", &["shared/order"], 100).await;
	let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
	// Exercise the pre-column fallback. The stored event for old still exists.
	crate::database::native::query(
		&Query::update()
			.table("execution_task_layers")
			.value_expr("completion_sequence", Expr::cust("NULL"))
			.and_where(Expr::col("task_id").eq(Expr::value(old)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.savepoint("retry").await.unwrap();
	f.complete_in(&mut tx, b).await;
	tx.rollback_to_savepoint("retry").await.unwrap();
	f.complete_in(&mut tx, a).await;
	f.complete_in(&mut tx, b).await;
	tx.release_savepoint("retry").await.unwrap();
	let waiting = stint::pending(&mut tx, f.thread.scratch_space_id, f.parent.id)
		.await
		.unwrap();
	assert_eq!(
		waiting
			.iter()
			.map(|child| child.task_id)
			.collect::<Vec<_>>(),
		[old, a, b]
	);
	if staged {
		assert!(
			waiting
				.iter()
				.all(|child| child.completion_sequence.is_none())
		);
	}
	f.complete_in(&mut tx, f.parent.id).await;
	// The completing transaction leaves the Fold to the feed, which orders
	// the children by the sequences this commit publishes.
	tx.commit().await.unwrap();
	assert!(f.layer(f.parent.id).await.unwrap().fold_pending);
	assert!(f.current_files().await.is_empty());
	test_root(async |outside| events::folds(outside, &f.store).await)
		.await
		.unwrap();
	for task in [old, a, b] {
		assert!(f.layer(task).await.is_none());
	}
	assert_eq!(f.current_files().await["shared/order"], last);
	assert_eq!(
		f.completions()
			.await
			.into_iter()
			.map(|(id, _)| id)
			.collect::<Vec<_>>(),
		[old, a, b, f.parent.id].map(|task| task.to_string())
	);
}

#[rstest::rstest]
#[case::legacy(false)]
#[case::staged(true)]
#[tokio::test]
async fn parent_completion_consumes_children_in_completion_order_and_keeps_conflicts(
	#[future] database: DatabaseFixture,
	#[case] staged: bool,
) {
	let db = database.await;
	let mut f = Family::new(&db).await;
	if !staged {
		f.store.pool = f.store.pool.clone().with_legacy_events();
	}
	let conflict = format!("threads/{}/file", f.thread.id);
	let (first, a) = f
		.child(
			b"first",
			&["shared/order", "shared/only-first", &conflict],
			200,
		)
		.await;
	let (last, b) = f.child(b"second", &["shared/order", &conflict], 100).await;
	let first_sequence = f.layer(first).await.unwrap().completion_sequence.unwrap();
	let last_sequence = f.layer(last).await.unwrap().completion_sequence.unwrap();
	assert!(first_sequence < last_sequence);
	assert_eq!(
		f.completions().await,
		[
			(first.to_string(), first_sequence),
			(last.to_string(), last_sequence)
		]
	);
	assert!(f.current_files().await.is_empty());
	let message = f.complete(f.parent.id).await;
	assert!(message.contains(&format!("files of child Task {last} were Folded except")));
	assert!(message.contains(&format!("{conflict} (add_add)")));
	assert_eq!(
		f.current_files().await,
		fold::Files::from([("shared/only-first".into(), a), ("shared/order".into(), b),])
	);
	assert!(f.layer(first).await.is_none());
	assert!(f.layer(last).await.is_none());
	let layer = f.layer(f.parent.id).await.unwrap();
	let retained = layer.retained_version_id.unwrap();
	assert!(layer.retained_bytes.unwrap() > 0);
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let stored_message =
		crate::apps::workspaces::models::Message::objects()
			.filter(crate::apps::workspaces::models::Message::field_id().eq(
				Completion::message_id(f.parent.id, &format!("complete-{}", f.parent.id)),
			))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	let receipt = stored_message.completion.unwrap().0;
	let delta = &receipt["card_file_deltas"];
	assert_eq!(delta["added"], 2);
	assert_eq!(delta["deleted"], 0);
	assert_eq!(delta["modified"], 0);
	assert_eq!(delta["top_paths"].as_array().unwrap().len(), 2);
	assert!(
		delta["top_paths"]
			.as_array()
			.unwrap()
			.iter()
			.all(|file| file["path"] != conflict)
	);
	assert!(receipt["prior_space_base_version_id"].is_string());
	let version = stint::version(&mut tx, retained).await.unwrap();
	tx.commit().await.unwrap();
	let files = fold::load_base(
		&f.store,
		"acme",
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await
	.unwrap();
	let index: serde_json::Value = serde_json::from_slice(
		&fold::blob(&f.store, "acme", files["index.json"], 65536)
			.await
			.unwrap(),
	)
	.unwrap();
	assert_eq!(
		index["children"][last.to_string()][&conflict],
		json!({"kind":"add_add", "parent":a.to_string(), "child":b.to_string()})
	);
	for d in [a, b] {
		assert_eq!(files[&format!("files/{d}")], d);
	}
	// A reader sees the work at its own paths, with the parent's side of the
	// conflict, and never the archive (#1769 T30).
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let tree = view::saved_tree(&mut tx, &layer).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	let archived = format!("files/{b}");
	let found = tree
		.digests(
			&f.store,
			&[conflict.as_str(), "index.json", archived.as_str()]
				.map(str::to_owned)
				.into(),
		)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(found, BTreeMap::from([(conflict.clone(), a)]));
	// A Task that starts from this Layer gets the same tree.
	let mut attempts = inherit::Attempts::default();
	let mut inherited = None;
	for _ in 0..3 {
		let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
		if let Some(prepared) = attempts.prepared() {
			prepared.lock(&mut tx).await.unwrap();
		}
		let attempt = {
			let mut locked = Locked::borrow(&mut tx, "acme", f.thread.scratch_space_id)
				.await
				.unwrap()
				.with_prepared(attempts.prepared().cloned());
			inherit::recovered(&mut locked, "acme", f.thread.scratch_space_id, &layer)
				.await
				.unwrap()
		};
		match attempt {
			Ok(version) => {
				tx.commit().await.unwrap();
				inherited = version;
				break;
			}
			Err(PlacementWait::Prepare(preparation)) => {
				tx.rollback().await.unwrap();
				assert!(
					crate::database::test_root(async |outside| {
						attempts
							.settle::<()>(
								outside,
								&f.store,
								Ok(inherit::Attempt::Prepare(preparation)),
							)
							.await
					})
					.await
					.is_continue()
				);
			}
			Err(_) => panic!("a recovered Layer waits for nothing else"),
		}
	}
	let inherited = inherited.unwrap();
	let work = fold::load_base(
		&f.store,
		"acme",
		&inherited.digest,
		inherited.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert_eq!(work, fold::Files::from([(conflict.clone(), a)]));
	assert_eq!(f.complete(f.parent.id).await, message);
	// The Task end reaches the Layer, which is then Released and can be cleared.
	test_root(async |outside| events::deliver(outside, &f.store).await)
		.await
		.unwrap();
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	inspection::purge(&mut tx, f.thread.scratch_space_id, f.parent.id, false)
		.await
		.unwrap();
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(retained))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
}

/// How the Fold of a Work Queue item's Task ends without everything folded.
#[derive(Clone, Copy, PartialEq)]
enum Ending {
	Conflict,
	/// The changes cannot be evaluated.
	Refused,
	/// The Layer is cleared before the Fold runs.
	Cleared,
}

/// A Queue Item's attempt that ended because its Fold left something out.
fn assert_fold_failure(settled: Option<aidash_domain::settlement::SettlementOutcome>) {
	use aidash_domain::settlement::{
		BoundaryFailure, FoldFailureCode, QueueItemDisposition, SettlementOutcome,
	};
	assert!(
		matches!(
			settled,
			Some(SettlementOutcome::QueueItemAttempt {
				disposition: QueueItemDisposition::Failed {
					failure: BoundaryFailure::Fold(FoldFailureCode::Conflict),
				},
				..
			})
		),
		"{settled:?}"
	);
}

/// Longer than a `.gitignore` that a Fold evaluates.
static LONG_IGNORE: [u8; (1 << 20) + 1] = [b'#'; (1 << 20) + 1];

/// A Work Queue item is not settled when its Task completes, but by what ends
/// that Task's Fold: a conflicting or refused Fold, or the loss of the Layer
/// before it. None of them releases the item as done.
#[rstest::rstest]
#[case::conflict(Ending::Conflict, "Aidash notice [fold_conflicts]")]
#[case::refused(Ending::Refused, "Aidash notice [task_layer_gitignore]")]
#[case::cleared(Ending::Cleared, fold::NOT_FOLDED)]
fn an_item_waits_for_the_fold_of_its_own_task(
	#[case] ending: Ending,
	#[case] reason: &'static str,
	database: DatabaseFuture,
) {
	use crate::authorization::execution::conductor::work_queues::pass_tests;
	use aidash_domain::topology::work_queue::QueueItemStatus;
	pass_tests::run_settlement_test(database, move |db| async move {
		let (f, card, item) = Family::item(&db, false).await;
		let task = f.parent.id;
		let status = async || pass_tests::item_status(&f.store, &f.scope, card, &item).await;
		let path = format!("threads/{card}/file");
		f.child(b"first", &[&path], 100).await;
		f.child(b"second", &[&path], 200).await;
		if ending == Ending::Refused {
			let ignore = format!("threads/{card}/.gitignore");
			f.child(&LONG_IGNORE, &[&ignore], 300).await;
		}

		let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
		f.complete_in(&mut tx, task).await;
		tx.commit().await.unwrap();
		assert_eq!(status().await, QueueItemStatus::Running);
		assert_eq!(f.item_settlement(task).await, None);

		let task =
			crate::database::test_root(async |outside| f.store.task(outside, &f.scope, task).await)
				.await
				.unwrap();
		let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
		assert!(fold::lost(&mut tx, &task).await.unwrap().is_none());
		tx.commit().await.unwrap();
		if ending == Ending::Cleared {
			sqlx::query("DELETE FROM execution_task_layers WHERE task_id = $1")
				.bind(task.id)
				.execute(f.store.pool.fixture_driver())
				.await
				.unwrap();
			// What the evaluation pass does for an item whose Fold is gone.
			let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
			let completion = fold::lost(&mut tx, &task).await.unwrap().unwrap();
			fold::settle_item_as(&f.store, &mut tx, &task, &completion)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		} else {
			test_root(async |outside| events::folds(outside, &f.store).await)
				.await
				.unwrap();
		}

		assert_eq!(status().await, QueueItemStatus::FoldConflict);
		assert_fold_failure(f.item_settlement(task.id).await);
		let text = f.complete(task.id).await;
		assert!(text.contains(reason), "{text}");
	});
}

/// The dispatcher makes an item's Task in a Subnode, whose Thread is not the
/// Card. The Fold of that Task waits for whoever writes the Card before it takes
/// the Space, so a Card Writer that needs the Space next is not held up by it.
#[rstest::rstest]
fn the_fold_of_an_items_task_waits_for_the_card_without_the_space(database: DatabaseFuture) {
	use crate::apps::execution::models::CardHead;
	use crate::authorization::execution::conductor::work_queues::pass_tests;
	use aidash_domain::topology::work_queue::QueueItemStatus;
	use reinhardt::query::{IntoIden as _, SimpleExpr};
	use tokio::time::{Duration, sleep, timeout};
	pass_tests::run_settlement_test(database, move |db| async move {
		let (f, card, item) = Family::item(&db, true).await;
		assert_ne!(f.thread.id, card);
		let task = f.parent.id;
		let status = async || pass_tests::item_status(&f.store, &f.scope, card, &item).await;
		let path = format!("threads/{}/file", f.thread.id);
		f.child(b"first", &[&path], 100).await;
		f.child(b"second", &[&path], 200).await;
		// Completing it as its Run does would fold it at once.
		let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
		f.complete_in(&mut tx, task).await;
		tx.commit().await.unwrap();
		assert_eq!(status().await, QueueItemStatus::Running);
		let layer = f.layer(task).await.unwrap();
		assert!(layer.fold_pending);

		// A Fold refuses to run while its own task holds a transaction, so the
		// Card Writer begins on another one.
		let (pool, scope) = (f.store.pool.clone(), f.scope.clone());
		let mut writer = tokio::spawn(async move { pool.begin(&scope).await.unwrap() })
			.await
			.unwrap();
		assert!(CardHead::lock_ordered(&mut *writer, card).await.unwrap());
		let backend: i32 = crate::database::native::query_scalar(
			&Query::select()
				.expr(SimpleExpr::FunctionCall(
					"pg_backend_pid".into_iden(),
					vec![],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *writer)
		.await
		.unwrap();

		let write = async {
			timeout(Duration::from_secs(20), async {
				while !sqlx::query_scalar::<_, bool>(
					"SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
				)
				.bind(backend)
				.fetch_one(f.store.pool.fixture_driver())
				.await
				.unwrap()
				{
					sleep(Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the Fold never waited for the Card");
			assert!(
				Locked::try_slot_in(&mut *writer, "acme", f.thread.scratch_space_id)
					.await
					.unwrap(),
				"the Fold kept the Space while it waited for the Card"
			);
			assert_eq!(status().await, QueueItemStatus::Running);
			writer.commit().await.unwrap();
		};
		let fold_task = tokio::spawn({
			let store = f.store.clone();
			let layer_id = layer.id;
			async move {
				test_root(async |outside| fold::complete_pending(outside, &store, layer_id).await)
					.await
			}
		});
		let (folded, ()) = tokio::join!(fold_task, write);
		folded.unwrap().unwrap();

		assert!(!f.layer(task).await.unwrap().fold_pending);
		assert_eq!(status().await, QueueItemStatus::FoldConflict);
		assert_fold_failure(f.item_settlement(task).await);
	});
}

/// A participant's Fold that is refused, before the item's own Task completes or
/// while that Task's Fold waits for it, keeps the item from being released as
/// done, although the item's Task has nothing of its own to fold.
#[rstest::rstest]
#[case::before(false)]
#[case::while_waiting(true)]
fn an_item_is_not_done_when_a_participants_fold_was_refused(
	#[case] waiting: bool,
	database: DatabaseFuture,
) {
	use crate::authorization::execution::conductor::work_queues::pass_tests;
	use aidash_domain::topology::work_queue::QueueItemStatus;
	pass_tests::run_settlement_test(database, move |db| async move {
		let (f, card, item) = Family::item(&db, false).await;
		let task = f.parent.id;
		let child = running(&f.store, &f.scope, card, Some(task)).await.id;
		if waiting {
			f.unfolded_layer(child).await;
		}
		f.complete(child).await;

		if waiting {
			// The copy the child's Fold waits for keeps it pending.
			f.hold_fold(child, true).await;
			f.complete(task).await;
			assert_eq!(
				pass_tests::item_status(&f.store, &f.scope, card, &item).await,
				QueueItemStatus::Running
			);
			assert_eq!(f.item_settlement(task).await, None);
			f.refuse_fold(child).await;
			f.hold_fold(child, false).await;
			test_root(async |outside| events::folds(outside, &f.store).await)
				.await
				.unwrap();
		} else {
			f.refuse_fold(child).await;
			f.complete(task).await;
		}

		assert_eq!(
			pass_tests::item_status(&f.store, &f.scope, card, &item).await,
			QueueItemStatus::FoldConflict
		);
		assert_fold_failure(f.item_settlement(task).await);
		let text = f.complete(task).await;
		assert!(
			text.contains(&format!("Child Task {child} did not hand over")),
			"{text}"
		);
	});
}

/// A parent that starts another Stint after a child's Fold was refused is told
/// so once and can make up for it: its own completion then counts as whole.
#[rstest::rstest]
#[tokio::test]
async fn a_stint_takes_a_childs_refused_fold_over(#[future] database: DatabaseFixture) {
	let db = database.await;
	let f = Family::new(&db).await;
	f.unfolded_layer(f.parent.id).await;
	let child = running(&f.store, &f.scope, f.thread.id, Some(f.parent.id))
		.await
		.id;
	f.complete(child).await;
	f.refuse_fold(child).await;

	let told = |notices: Vec<aidash_domain::agent_result::PodNotice>| {
		notices.iter().any(|notice| {
			aidash_domain::agent_result::Notify::notice(notice)
				.render()
				.contains(&format!("Child Task {child} did not hand over"))
		})
	};
	let start = || {
		test_root(async |outside| {
			stint::start_task(outside, &f.store, f.parent.id, "acme", Uuid::new_v4()).await
		})
	};
	assert!(told(start().await.unwrap()));
	assert!(!told(start().await.unwrap()));
	assert_eq!(f.complete(f.parent.id).await, "done");
}

/// A reopened Task that completes again has two Completion Messages. Its Fold
/// is recorded on the one it ended with; what the first completion came to
/// stays as it was.
#[rstest::rstest]
#[tokio::test]
async fn a_fold_is_recorded_on_the_completion_it_belongs_to(#[future] database: DatabaseFixture) {
	use aidash_domain::scratch::fold::FoldResult;
	let db = database.await;
	let f = Family::new(&db).await;
	let task = f.parent.id;
	let driver = f.store.pool.fixture_driver();
	assert_eq!(f.complete(task).await, "done");

	sqlx::query("UPDATE threads SET closed_at = NULL WHERE id = $1")
		.bind(f.thread.id)
		.execute(driver)
		.await
		.unwrap();
	sqlx::query("UPDATE tasks SET status = 'RUNNING', completion_key = NULL WHERE id = $1")
		.bind(task)
		.execute(driver)
		.await
		.unwrap();
	// Its second attempt's volume vanished before anything was saved.
	f.unfolded_layer(task).await;
	sqlx::query("UPDATE execution_task_layers SET lost = true WHERE task_id = $1")
		.bind(task)
		.execute(driver)
		.await
		.unwrap();
	let text = f.complete_as(task, "again").await;
	assert!(text.contains(fold::NOT_FOLDED), "{text}");

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let mut completions = Vec::new();
	for key in [format!("complete-{task}"), "again".to_owned()] {
		let message = crate::apps::workspaces::models::Message::objects()
			.filter(
				crate::apps::workspaces::models::Message::field_id()
					.eq(Completion::message_id(task, &key)),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.expect("each completion keeps its message");
		completions.push(message.into_completion(task).unwrap());
	}
	assert_eq!(completions[0].text, "done");
	assert_eq!(completions[0].fold, None);
	assert!(matches!(completions[1].fold, Some(FoldResult::Refused(_))));

	// A result with no message to stand on is an error, not a silent loss.
	let missing = crate::apps::workspaces::models::Message::record_fold(
		&mut *tx,
		Uuid::new_v4(),
		&[],
		&FoldResult::Published,
	)
	.await;
	assert!(matches!(missing, Err(Error::Internal(_))), "{missing:?}");
}

/// Two workers that pick the same Layer do not block each other.
#[test]
fn a_layer_is_folded_by_one_worker_at_a_time() {
	let layer = Uuid::new_v4();
	let held = fold::Folding::start(layer).expect("nobody folds it");
	assert!(fold::Folding::start(layer).is_none());
	assert!(fold::Folding::start(Uuid::new_v4()).is_some());
	drop(held);
	assert!(fold::Folding::start(layer).is_some());
}

/// A person clears a child's saved copy after the parent completed but before
/// the parent's own Fold ran: the copy goes, and what the child changed still
/// reaches the parent.
#[rstest::rstest]
#[tokio::test]
async fn a_child_cleared_while_its_parents_fold_is_pending_still_folds(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let (child, digest) = f.child(b"kept", &["shared/kept"], 100).await;
	// The ended child's Layer, which no sandbox used, is released empty.
	test_root(async |outside| events::deliver(outside, &f.store).await)
		.await
		.unwrap();
	let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
	f.complete_in(&mut tx, f.parent.id).await;
	tx.commit().await.unwrap();
	assert!(f.layer(f.parent.id).await.unwrap().fold_pending);

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	inspection::clear_ended(
		&mut tx,
		"acme",
		f.thread.scratch_space_id,
		child,
		TaskStatus::Completed,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(f.layer(child).await.unwrap().result_version_id.is_some());

	test_root(async |outside| events::folds(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.current_files().await["shared/kept"], digest);
	assert!(f.layer(child).await.is_none());
}

/// A child that completed first but whose own Fold still waits holds back the
/// results that completed after it, at the first placement and at a Stint, so
/// the last writer of a shared file is the one that completed last.
#[rstest::rstest]
#[tokio::test]
async fn an_unfolded_child_holds_back_the_results_that_completed_after_it(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let space = f.thread.scratch_space_id;
	let (first, _) = f.child(b"first", &["shared/order"], 100).await;
	let (slow, _) = f.child(b"slow", &["shared/order"], 200).await;
	let (last, digest) = f.child(b"last", &["shared/order"], 300).await;
	let slow_result = f.layer(slow).await.unwrap().result_version_id;
	let hold = async |pending: bool, result: Option<Uuid>| {
		sqlx::query(
			// A version that no Layer names is collected, so the held one stays named.
			"UPDATE execution_task_layers SET fold_pending = $1, result_version_id = $2, retained_version_id = $3 WHERE task_id = $4",
		)
		.bind(pending)
		.bind(result)
		.bind(slow_result.filter(|_| result.is_none()))
		.bind(slow)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	};
	let ready = async || {
		let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
		let ready = stint::pending_for(&mut tx, space, f.parent.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		ready
			.into_iter()
			.map(|layer| layer.task_id)
			.collect::<Vec<_>>()
	};
	hold(true, None).await;
	assert_eq!(ready().await, [first]);

	// A Layer of the parent, so that a Stint start takes the results in.
	let lower = test_root(async |outside| bases::ensure(outside, &f.store, "acme", space).await)
		.await
		.unwrap();
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	lifecycle::insert_without_volume(
		&mut tx,
		new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			f.parent.id,
			SpaceAncestor {
				id: lower.id,
				seq: None,
			},
			&lower,
			None,
			0,
		),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let notices = test_root(async |outside| {
		stint::start_task(outside, &f.store, f.parent.id, "acme", Uuid::new_v4()).await
	})
	.await
	.unwrap();
	assert!(
		notices
			.iter()
			.any(|notice| notice.notice().render().contains(&slow.to_string())),
		"{notices:?}"
	);
	assert!(f.layer(first).await.is_none(), "taken in");
	assert!(f.layer(last).await.is_some(), "held back");

	hold(false, slow_result).await;
	assert_eq!(ready().await, [slow, last]);
	test_root(async |outside| {
		stint::start_task(outside, &f.store, f.parent.id, "acme", Uuid::new_v4()).await
	})
	.await
	.unwrap();
	assert!(f.layer(last).await.is_none());
	f.complete(f.parent.id).await;
	assert_eq!(f.current_files().await["shared/order"], digest);
}

#[rstest::rstest]
#[case(TaskStatus::Failed)]
#[case(TaskStatus::Cancelled)]
#[tokio::test]
async fn unsuccessful_parent_preserves_child_until_cleared(
	#[future] database: DatabaseFixture,
	#[case] status: TaskStatus,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let (child, _) = f.child(b"pending", &["shared/pending"], 100).await;
	let pending = f.layer(child).await.unwrap().result_version_id.unwrap();
	let ended = f
		.store
		.transition(&f.scope, f.parent.id, f.parent.revision, "alice", status)
		.await
		.unwrap();
	if status == TaskStatus::Failed {
		f.store
			.transition(
				&f.scope,
				ended.id,
				ended.revision,
				"alice",
				TaskStatus::Open,
			)
			.await
			.unwrap();
	}
	let layer = f.layer(child).await.unwrap();
	assert_eq!(layer.result_parked, Some(true));
	assert_eq!(layer.result_version_id, Some(pending));
	assert!(f.current_files().await.is_empty());
	assert!(f.layer(f.parent.id).await.is_none());
	// The ended child's Layer, which no sandbox used, is released empty.
	test_root(async |outside| events::deliver(outside, &f.store).await)
		.await
		.unwrap();
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let space = f.thread.scratch_space_id;
	assert!(
		stint::pending(&mut tx, space, f.parent.id)
			.await
			.unwrap()
			.is_empty()
	);
	inspection::purge(&mut tx, space, child, true)
		.await
		.unwrap();
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(pending))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
	assert!(f.layer(child).await.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn publication_rolls_back_both_children_on_an_incomplete_layer_update(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let (a, _) = f.prepared_child(b"a", &["shared/a"], 100).await;
	let (b, _) = f.prepared_child(b"b", &["shared/b"], 200).await;
	// Fixture DDL forces a short UPDATE after INSERT ... RETURNING. No row
	// or task change may escape even when PostgreSQL reports success.
	for ddl in [
		"CREATE FUNCTION suppress_layer_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END; $$".to_owned(),
		format!("CREATE TRIGGER suppress_layer_write BEFORE UPDATE OF completion_sequence ON public.execution_task_layers FOR EACH ROW WHEN (NEW.task_id = '{b}'::uuid AND NEW.completion_sequence IS NOT NULL) EXECUTE FUNCTION suppress_layer_write()"),
	] {
		db.owner_connection.execute(&ddl, vec![]).await.unwrap();
	}
	let mut tx = f.store.pool.begin(&f.scope).await.unwrap();
	f.complete_in(&mut tx, a).await;
	f.complete_in(&mut tx, b).await;
	let error = tx.commit().await.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("Task Layer completion was not published"),
		"{error:?}"
	);
	assert!(f.completions().await.is_empty());
	for id in [a, b] {
		assert_eq!(
			crate::database::test_root(async |outside| f.store.task(outside, &f.scope, id).await)
				.await
				.unwrap()
				.status,
			TaskStatus::Running
		);
		assert_eq!(f.layer(id).await.unwrap().completion_sequence, None);
	}

	db.owner_connection
		.execute(
			"DROP TRIGGER suppress_layer_write ON public.execution_task_layers",
			vec![],
		)
		.await
		.unwrap();
	let mut retry = f.store.pool.begin(&f.scope).await.unwrap();
	f.complete_in(&mut retry, a).await;
	f.complete_in(&mut retry, b).await;
	retry.commit().await.unwrap();
	let events = f.completions().await;
	assert_eq!(events.len(), 2);
	assert!(events[0].1 < events[1].1);
	for ((id, sequence), task) in events.into_iter().zip([a, b]) {
		assert_eq!(id, task.to_string());
		assert_eq!(
			f.layer(task).await.unwrap().completion_sequence,
			Some(sequence)
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn publication_marketplace_overtakes_retried_completion_without_reordering_fold(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::{execution::models::event_records, marketplace::repositories::announcements};
	use aidash_domain::marketplace::{
		Audience,
		events::{DISTRIBUTION_CHANGED, PUBLISHED, audience_announcements},
	};
	use std::time::Duration;
	let db = database.await;
	let f = Family::new(&db).await;
	let (a, _) = f.prepared_child(b"first", &["shared/order"], 200).await;
	let (b, last) = f.prepared_child(b"last", &["shared/order"], 100).await;
	let owner = db.tenant("publisher").await;
	let mut request = f.store.pool.begin(&owner).await.unwrap();
	let previous = Audience {
		revision: 0,
		tenants: Default::default(),
	};
	let next = Audience {
		revision: 1,
		tenants: ["acme".to_owned()].into(),
	};
	let ticket = announcements::stage(
		&mut request,
		"publisher",
		"guide",
		1,
		audience_announcements("guide", "publisher", &previous, &next),
	)
	.await
	.unwrap()
	.unwrap();
	request.commit().await.unwrap();

	let mut failed = f.store.pool.begin(&f.scope).await.unwrap();
	f.complete_in(&mut failed, a).await;
	f.complete_in(&mut failed, b).await;
	let mut holder = db.begin_fixture().await;
	event_records::hold_sequence(&mut *holder).await;
	let error = tokio::time::timeout(Duration::from_secs(3), failed.commit())
		.await
		.expect("completion must yield")
		.unwrap_err();
	assert!(event_records::yielded(&error), "{error:?}");
	holder.rollback().await.unwrap();
	assert!(f.completions().await.is_empty());
	for task in [a, b] {
		assert_eq!(f.layer(task).await.unwrap().completion_sequence, None);
	}

	let mut retry = f.store.pool.begin_elsewhere(&f.scope).await.unwrap();
	f.complete_in(&mut retry, a).await;
	f.complete_in(&mut retry, b).await;
	// On tasks of their own: this one holds the completions.
	let (delivering, sent) = (f.store.clone(), ticket.clone());
	assert!(
		tokio::time::timeout(
			Duration::from_secs(3),
			tokio::spawn(test_root(async move |outside| {
				crate::marketplace::deliver(outside, &delivering, &sent).await
			}))
		)
		.await
		.expect("pending completions must not block Marketplace")
		.unwrap()
		.unwrap()
	);
	assert!(f.completions().await.is_empty());
	let (reading, scope) = (f.store.clone(), f.scope.clone());
	let copies = tokio::spawn(test_root(async move |outside| {
		reading.events(outside, &scope, 0, None, 1000).await
	}))
	.await
	.unwrap()
	.unwrap()
	.into_iter()
	.filter(|event| event.kind.starts_with("marketplace."))
	.collect::<Vec<_>>();
	assert_eq!(
		copies
			.iter()
			.map(|event| event.kind.as_str())
			.collect::<Vec<_>>(),
		[PUBLISHED, DISTRIBUTION_CHANGED]
	);
	assert!(copies[0].sequence < copies[1].sequence);
	retry.commit().await.unwrap();
	let completions = f.completions().await;
	assert_eq!(completions.len(), 2);
	let mut cursor = copies[1].sequence;
	for ((id, sequence), task) in completions.into_iter().zip([a, b]) {
		assert_eq!(id, task.to_string());
		assert!(sequence > cursor);
		assert_eq!(
			f.layer(task).await.unwrap().completion_sequence,
			Some(sequence)
		);
		cursor = sequence;
	}
	f.complete(f.parent.id).await;
	assert_eq!(f.current_files().await["shared/order"], last);
	assert_eq!(f.completions().await.len(), 3);
	assert!(
		!crate::database::test_root(async |outside| crate::marketplace::deliver(
			outside, &f.store, &ticket
		)
		.await)
		.await
		.unwrap()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn busy_child_completion_message_defers_the_entire_parent_fold(
	#[future] database: DatabaseFixture,
) {
	use tokio::time::{Duration, timeout};
	let db = database.await;
	let f = Family::new(&db).await;
	let conflict = format!("threads/{}/file", f.thread.id);
	let (first, digest) = f.child(b"first", &["shared/first", &conflict], 200).await;
	let (last, _) = f.child(b"last", &[&conflict], 100).await;
	let mut other = f
		.store
		.control_pool
		.begin_elsewhere(&f.scope)
		.await
		.unwrap();
	crate::database::lock_order::query_one(
		&mut *other,
		crate::database::lock_order::LockResource::Messages,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("messages")
			.and_where(Expr::col("thread_id").eq(Expr::value(f.thread.id)))
			.and_where(Expr::col("idempotency_key").eq(format!("complete-{last}")))
			.to_owned(),
	)
	.await
	.unwrap();
	let key = format!("complete-{}", f.parent.id);
	let completion = Completion::new(f.parent.id, &key, "done".into(), None);
	let complete = || {
		f.store.complete_from_run(
			&f.scope,
			f.parent.id,
			"alice",
			&key,
			&completion,
			Default::default(),
			None,
			&[],
		)
	};
	let error = timeout(Duration::from_secs(5), complete())
		.await
		.unwrap()
		.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	other.rollback().await.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| f
			.store
			.task(outside, &f.scope, f.parent.id)
			.await)
		.await
		.unwrap(),
		f.parent
	);
	assert!(f.current_files().await.is_empty());
	for child in [first, last] {
		assert!(f.layer(child).await.unwrap().result_version_id.is_some());
	}
	let (task, message) = complete().await.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	let reported = received(&message);
	assert!(reported.contains(&format!("files of child Task {last} were Folded except")));
	assert_eq!(f.current_files().await["shared/first"], digest);
	assert_eq!(received(&complete().await.unwrap().1), reported);
	assert_eq!(f.complete(last).await.matches(&conflict).count(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn verified_union_rechecks_the_base_and_keeps_every_child_file(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let paths = [
		"shared/report.md",
		"shared/totals.csv",
		"shared/appendix.bin",
	];
	let (child, digest) = f.child(b"original", &paths, 100).await;
	let original = f.layer(child).await.unwrap().result_version_id;
	let space = f.thread.scratch_space_id;
	let message = Completion::message_id(f.parent.id, "review");
	let prepare = || {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				fold::gate::build(
					outside, &f.store, &f.scope, "acme", space, &f.parent, message,
				)
				.await
				.unwrap()
			},
		))
	};
	// A rejected candidate cannot make an output visible or consume the child.
	for _ in 0..3 {
		prepare().await.release().await;
		assert!(f.current_files().await.is_empty());
		assert_eq!(f.layer(child).await.unwrap().result_version_id, original);
	}
	let candidate = prepare().await;
	let other = fixtures::store_blobs(&f.store, "acme", [b"newer".to_vec()]).await[0];
	fixtures::store_version(
		&f.store,
		"acme",
		space,
		BTreeMap::from([("shared/other".into(), other)]),
		true,
	)
	.await;
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	candidate.lock(&mut tx).await.unwrap();
	f.complete_in(&mut tx, f.parent.id).await;
	let mut completion = Completion::new(f.parent.id, "review", "done".into(), None);
	assert!(matches!(
		candidate
			.commit(&f.store, &mut tx, &f.parent, &mut completion)
			.await,
		Err(Error::TransactionPending)
	));
	tx.rollback().await.unwrap();
	candidate.release().await;
	assert_eq!(f.layer(child).await.unwrap().result_version_id, original);
	let next = prepare().await;
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	next.lock(&mut tx).await.unwrap();
	f.complete_in(&mut tx, f.parent.id).await;
	next.commit(&f.store, &mut tx, &f.parent, &mut completion)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	next.release().await;
	let files = f.current_files().await;
	assert_eq!(files["shared/other"], other);
	for path in paths {
		assert_eq!(files[path], digest)
	}
}
