//! A retry of the same logical Node Task continues the failed attempt's tree (#1374).
use super::*;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{NewTask, Task, Thread};
use serde_json::json;
use std::collections::BTreeMap;

struct RetryFixture {
	store: Store,
	scope: TenancyScope,
	thread: Thread,
	_blobs: tempfile::TempDir,
}

impl RetryFixture {
	async fn new(db: &DatabaseFixture) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://retry-layer").unwrap(),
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
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Retry Layer")
			.await
			.unwrap();
		Self {
			store,
			scope,
			thread,
			_blobs: blobs,
		}
	}

	async fn task(
		&self,
		parent_id: Option<Uuid>,
		handoff: Option<serde_json::Value>,
		status: &str,
	) -> Task {
		let input = NewTask {
			title: "Build".into(),
			description: "Build the app".into(),
			goal: Some("ship".into()),
			task_model: None,
			requirements: json!({}),
			dependencies: Vec::new(),
			parent_id,
		};
		let task = self
			.store
			.create_task(&self.scope, self.thread.id, &input, "alice", None)
			.await
			.unwrap();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		// A CLAIMED or RUNNING Task needs an owner; an OPEN one must not have one.
		let owner = matches!(status, "RUNNING" | "CLAIMED").then(|| "alice".to_owned());
		let sql = match handoff {
			Some(handoff) => Query::update()
				.table("tasks")
				.value("status", status.to_owned())
				.value("owner", owner)
				.value("node_handoff", handoff)
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
			None => Query::update()
				.table("tasks")
				.value("status", status.to_owned())
				.value("owner", owner)
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		};
		crate::database::native::query(&sql)
			.execute(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		self.store.task(&self.scope, task.id).await.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_retried_task_continues_the_failed_attempts_tree(#[future] database: DatabaseFixture) {
	let db = database.await;
	let f = RetryFixture::new(&db).await;
	let space = f.thread.scratch_space_id;
	let root = f.task(None, None, "RUNNING").await;
	let handoff = json!({
		"path": ["node-a"],
		"asking_run": Uuid::new_v4().to_string(),
		"goal": "ship",
	});
	let failed = f.task(Some(root.id), Some(handoff.clone()), "FAILED").await;
	let retry = f.task(Some(root.id), Some(handoff), "OPEN").await;

	// The failed attempt wrote a tree before it stopped.
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let lower = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let bytes = b"fn main() {}";
	let digest = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
	bases::store_content(
		&f.store,
		&mut tx,
		"acme",
		digest,
		bytes.len() as u64,
		Box::pin(std::io::Cursor::new(bytes)),
	)
	.await
	.unwrap();
	let seeded = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([(
			"backend/src/main.rs".to_string(),
			digest,
		)]))
		.unwrap(),
		false,
	)
	.await
	.unwrap();
	let mut layer = new_layer(
		Uuid::new_v4(),
		"acme",
		space,
		failed.id,
		lower.id,
		&seeded,
		None,
		0,
	);
	layer.result_version_id = None;
	TaskLayer::objects()
		.insert_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	let pod = TaskPod::build()
		.id(Uuid::new_v4())
		.tenant("acme".to_owned())
		.scratch_space_id(space)
		.layer_id(Some(layer.id))
		.task_id(Some(failed.id))
		.generation(1)
		.state("stopped".to_string())
		.image(format!("host/image@sha256:{}", "a".repeat(64)))
		.cpu_millis(1000)
		.memory_bytes(2 << 30)
		.storage_bytes(20 << 30)
		.lease_expires_at(None)
		.last_active_at(Utc::now())
		.finish();
	TaskPod::objects()
		.insert_with_executor(&mut *tx, &pod)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// The Topology re-apply creates `retry`; its Layer must carry the tree.
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let current = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let (space_ancestor, version, inherited, notice) =
		fold::child_base(&f.store, &mut tx, "acme", space, retry.id, current)
			.await
			.unwrap();
	assert!(
		notice.is_some_and(|notice| notice.contains("previous attempt")),
		"the retry states where its tree came from"
	);
	let new = new_layer(
		Uuid::new_v4(),
		"acme",
		space,
		retry.id,
		space_ancestor,
		&version,
		inherited.as_ref(),
		0,
	);
	TaskLayer::objects()
		.insert_with_executor(&mut *tx, &new)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(retry.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let lower = stint::version(&mut tx, layer.base_version_id)
		.await
		.unwrap();
	let files = fold::load_base(&f.store, "acme", &lower.digest, lower.manifest_bytes as u64)
		.await
		.unwrap();
	assert_eq!(files.get("backend/src/main.rs"), Some(&digest));
}

#[rstest::rstest]
#[tokio::test]
async fn a_retry_without_a_surviving_layer_says_so(#[future] database: DatabaseFixture) {
	let db = database.await;
	let f = RetryFixture::new(&db).await;
	let space = f.thread.scratch_space_id;
	let root = f.task(None, None, "RUNNING").await;
	let handoff = json!({
		"path": ["node-a"],
		"asking_run": Uuid::new_v4().to_string(),
		"goal": "ship",
	});
	let failed = f.task(Some(root.id), Some(handoff.clone()), "FAILED").await;
	let retry = f.task(Some(root.id), Some(handoff), "OPEN").await;

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let current = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let (_, version, inherited, notice) =
		fold::child_base(&f.store, &mut tx, "acme", space, retry.id, current)
			.await
			.unwrap();
	let notice = notice.expect("the retry states that its tree is gone");
	assert!(notice.contains(&failed.id.to_string()), "{notice}");
	assert!(notice.contains("starts from an empty base"), "{notice}");
	assert!(inherited.is_none());
	let files = fold::load_base(
		&f.store,
		"acme",
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert!(files.is_empty());
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn a_host_owned_item_pins_its_input_for_later_participants(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = RetryFixture::new(&db).await;
	let space = f.thread.scratch_space_id;
	let feeder = f.task(None, None, "RUNNING").await;
	let item = f.task(None, None, "RUNNING").await;
	let reader = f.task(Some(item.id), None, "RUNNING").await;
	let reviewer = f.task(Some(item.id), None, "RUNNING").await;
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let lower = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let mut source = new_layer(
		Uuid::new_v4(),
		"acme",
		space,
		feeder.id,
		lower.id,
		&lower,
		None,
		0,
	);
	source.retained_version_id = Some(lower.id);
	TaskLayer::objects()
		.insert_with_executor(&mut *tx, &source)
		.await
		.unwrap();
	record_layer_source(&mut tx, "acme", item.id, feeder.id)
		.await
		.unwrap();
	let (_, first, _, _) = fold::child_base(&f.store, &mut tx, "acme", space, reader.id, lower)
		.await
		.unwrap();
	let newer = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::default(),
		false,
	)
	.await
	.unwrap();
	assert_ne!(newer.id, first.id);
	source.retained_version_id = Some(newer.id);
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &source)
		.await
		.unwrap();
	let (_, second, _, _) = fold::child_base(&f.store, &mut tx, "acme", space, reviewer.id, newer)
		.await
		.unwrap();
	assert_eq!(first.id, second.id);
}
