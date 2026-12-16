//! Completion without another Stint, with real completion events and immutable child deltas.
use super::*;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use serde_json::json;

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

	// Seed the detached result a child would otherwise obtain by reading a Pod.
	// The actual completion transaction assigns its ordering and persists its Message.
	async fn child(&self, bytes: &'static [u8], paths: &[&str], activity: i64) -> (Uuid, Digest) {
		let child = running(
			&self.store,
			&self.scope,
			self.thread.id,
			Some(self.parent.id),
		)
		.await;
		let d = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let space = self.thread.scratch_space_id;
		let lower = base(&self.store, &mut tx, "acme", space).await.unwrap();
		bases::store_content(
			&self.store,
			&mut tx,
			"acme",
			d,
			bytes.len() as u64,
			Box::pin(std::io::Cursor::new(bytes)),
		)
		.await
		.unwrap();
		let files = paths.iter().map(|p| (p.to_string(), d)).collect();
		let version = bases::version(
			&self.store,
			&mut tx,
			"acme",
			space,
			&SpaceBaseManifest::new(files).unwrap(),
			false,
		)
		.await
		.unwrap();
		let mut layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			child.id,
			lower.id,
			&lower,
			None,
			0,
		);
		layer.last_active_at = DateTime::from_timestamp(activity, 0).unwrap();
		layer.result_version_id = Some(version.id);
		TaskLayer::objects()
			.insert_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		self.complete(child.id).await;
		(child.id, d)
	}

	async fn complete(&self, task: Uuid) -> String {
		let key = format!("complete-{task}");
		self.store
			.complete_from_run(
				&self.scope,
				task,
				"alice",
				&key,
				&Completion::new(task, &key, "done".into(), None),
				Default::default(),
				None,
				&[],
			)
			.await
			.unwrap()
			.1
			.text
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
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let row = base(&self.store, &mut tx, "acme", self.thread.scratch_space_id)
			.await
			.unwrap();
		fold::load_base(&self.store, "acme", &row.digest, row.manifest_bytes as u64)
			.await
			.unwrap()
	}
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
	crate::database::native::query(
		&Query::update()
			.table("tasks")
			.value("status", "RUNNING")
			.value("owner", "alice")
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	store.task(scope, task.id).await.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn parent_completion_consumes_children_in_completion_order_and_keeps_conflicts(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Family::new(&db).await;
	let conflict = format!("threads/{}/file", f.thread.id);
	let (first, a) = f
		.child(
			b"first",
			&["shared/order", "shared/only-first", &conflict],
			200,
		)
		.await;
	let (last, b) = f.child(b"second", &["shared/order", &conflict], 100).await;
	assert!(
		f.layer(first).await.unwrap().completion_sequence.unwrap()
			< f.layer(last).await.unwrap().completion_sequence.unwrap()
	);
	assert!(f.current_files().await.is_empty());
	let message = f.complete(f.parent.id).await;
	assert!(message.contains(&format!("Child Task {last} Fold conflicts:")));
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
	let version = stint::version(&mut tx, retained).await.unwrap();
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
	tx.commit().await.unwrap();
	assert_eq!(f.complete(f.parent.id).await, message);
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	inspection::purge(
		&f.store,
		&mut *tx,
		"acme",
		f.thread.scratch_space_id,
		f.parent.id,
		false,
	)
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
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let space = f.thread.scratch_space_id;
	assert!(
		stint::pending(&mut tx, space, f.parent.id)
			.await
			.unwrap()
			.is_empty()
	);
	inspection::purge(&f.store, &mut *tx, "acme", space, child, true)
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
async fn busy_child_completion_message_defers_the_entire_parent_fold(
	#[future] database: DatabaseFixture,
) {
	use reinhardt::query::LockType;
	use tokio::time::{Duration, timeout};
	let db = database.await;
	let f = Family::new(&db).await;
	let conflict = format!("threads/{}/file", f.thread.id);
	let (first, digest) = f.child(b"first", &["shared/first", &conflict], 200).await;
	let (last, _) = f.child(b"last", &[&conflict], 100).await;
	let mut other = f.store.control_pool.begin(&f.scope).await.unwrap();
	crate::database::native::query(
		&Query::select()
			.column("id")
			.from("messages")
			.and_where(Expr::col("thread_id").eq(Expr::value(f.thread.id)))
			.and_where(Expr::col("idempotency_key").eq(format!("complete-{last}")))
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *other)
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
	assert_eq!(f.store.task(&f.scope, f.parent.id).await.unwrap(), f.parent);
	assert!(f.current_files().await.is_empty());
	for child in [first, last] {
		assert!(f.layer(child).await.unwrap().result_version_id.is_some());
	}
	let (task, message) = complete().await.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	assert!(
		message
			.text
			.contains(&format!("Child Task {last} Fold conflicts:"))
	);
	assert_eq!(f.current_files().await["shared/first"], digest);
	assert_eq!(complete().await.unwrap().1.text, message.text);
	assert_eq!(f.complete(last).await.matches(&conflict).count(), 1);
}
