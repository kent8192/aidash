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

	async fn lock<'t>(&self, tx: &'t mut crate::database::native::Transaction) -> Locked<'t> {
		Locked::borrow(tx, "acme", self.thread.scratch_space_id)
			.await
			.unwrap()
			.with_blobs(self.store.capabilities.blob_store().await.unwrap())
			.with_deployment(self.store.deployment.clone())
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

	/// The Run that works on `task`, which its completion is published by.
	async fn run(&self, task: &Task) -> Uuid {
		let id = Uuid::new_v4();
		let pending = aidash_domain::run_state::encode(
			&aidash_domain::run_state::RunState::ToolCall(Box::default()),
			&Default::default(),
		)
		.unwrap();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table("task_executions")
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"pending",
				])
				.values_panic([
					Expr::value(id),
					Expr::value("acme"),
					Expr::value(task.id),
					Expr::value(self.thread.id),
					Expr::value(self.thread.node.as_str()),
					Expr::value(format!("{}/{}", self.store.deployment, self.thread.node)),
					Expr::value("agent"),
					Expr::value("1"),
					Expr::value("TOOL_CALL"),
					Expr::value("ACTIVE"),
					Expr::value(pending),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		id
	}

	async fn complete(&self, task: &Task) -> String {
		let key = format!("complete-{}", task.id);
		let mut verdict = None;
		let mut publication = crate::apps::execution::repositories::store::Publication::default();
		if let Some(goal) = &task.goal {
			let run_id = self.run(task).await;
			let judgment = aidash_domain::goal::Judgment {
				verdict: aidash_domain::goal::Verdict::Met,
				reason: "Goal met".into(),
			};
			let record = aidash_domain::goal::VerdictRecord {
				run_id,
				response_epoch: 1,
				goal: goal.clone(),
				judgment: judgment.clone(),
				model: None,
				cost_nanocredits: None,
				judged_at: Utc::now(),
			};
			let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
			crate::apps::workspaces::repositories::goals::record(&mut *tx, task.id, &record)
				.await
				.unwrap();
			tx.commit().await.unwrap();
			verdict = Some(judgment);
			publication =
				crate::apps::execution::repositories::store::Publication::by(run_id, false);
		}
		self.store
			.complete_from_run(
				&self.scope,
				task.id,
				"alice",
				&key,
				&aidash_domain::deliverable::Completion::new(task.id, &key, "done".into(), verdict),
				publication,
				None,
				&[],
			)
			.await
			.unwrap()
			.1
			.text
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
	let layer = lifecycle::insert_layer(&mut tx, layer).await.unwrap();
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
		.start_cpu_millis(Some(250))
		.floor_cpu_millis(None)
		.start_memory_bytes(Some(512 << 20))
		.floor_memory_bytes(None)
		.reservation_cpu_millis(Some(250))
		.reservation_memory_bytes(Some(512 << 20))
		.ready_since(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.lease_expires_at(None)
		.last_active_at(Utc::now())
		.uid(None)
		.node(None)
		.ready(false)
		.stop_at(None)
		.retiring(reinhardt::db::orm::Json(serde_json::json!([])))
		.ensured_at(None)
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
		fold::child_base(&mut f.lock(&mut tx).await, "acme", space, retry.id, current)
			.await
			.unwrap()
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
	lifecycle::insert_layer(&mut tx, new).await.unwrap();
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
		fold::child_base(&mut f.lock(&mut tx).await, "acme", space, retry.id, current)
			.await
			.unwrap()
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
	let initial_digest = store_blob(&f.store, &mut tx, b"initial input").await;
	let initial = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([("input.txt".into(), initial_digest)])).unwrap(),
		false,
	)
	.await
	.unwrap();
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
	source.retained_version_id = Some(initial.id);
	let mut source = lifecycle::insert_layer(&mut tx, source).await.unwrap();
	record_layer_source(&mut tx, "acme", item.id, feeder.id)
		.await
		.unwrap();
	let (first_ancestor, first, _, _) = fold::child_base(
		&mut f.lock(&mut tx).await,
		"acme",
		space,
		reader.id,
		lower.clone(),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(first.id, initial.id);
	assert_eq!(first_ancestor, lower.id);
	let newer_digest = store_blob(&f.store, &mut tx, b"updated input").await;
	let newer = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([("input.txt".into(), newer_digest)])).unwrap(),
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
	let (second_ancestor, second, _, _) = fold::child_base(
		&mut f.lock(&mut tx).await,
		"acme",
		space,
		reviewer.id,
		newer,
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(first.id, second.id);
	assert_eq!(first_ancestor, second_ancestor);
	tx.commit().await.unwrap();
}

async fn store_blob(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	bytes: &[u8],
) -> Digest {
	let digest = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
	bases::store_content(
		store,
		tx,
		"acme",
		digest,
		bytes.len() as u64,
		Box::pin(std::io::Cursor::new(bytes.to_vec())),
	)
	.await
	.unwrap();
	digest
}

async fn store_inherited_layout(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
) -> SpaceBaseVersion {
	let layout = serde_json::to_vec(&json!({
		"work/link": {
			"kind": "symlink",
			"symlink": "target.txt",
			"uid": 0,
			"gid": 0,
			"mtime": 0
		}
	}))
	.unwrap();
	let layout_digest = store_blob(store, tx, &layout).await;
	bases::version(
		store,
		tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([("layout.json".into(), layout_digest)])).unwrap(),
		false,
	)
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn released_item_participant_retry_recovers_predecessor_tree_and_inherited(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = RetryFixture::new(&db).await;
	let space = f.thread.scratch_space_id;
	let item = f.task(None, None, "RUNNING").await;
	let first = f.task(Some(item.id), None, "COMPLETED").await;
	let second = f.task(Some(item.id), None, "RUNNING").await;

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let lower = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let notes_digest = store_blob(&f.store, &mut tx, b"attempt one notes").await;
	let saved_tree = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([("notes.txt".into(), notes_digest)])).unwrap(),
		false,
	)
	.await
	.unwrap();
	let inherited = store_inherited_layout(&f.store, &mut tx, space).await;
	let mut first_layer = new_layer(
		Uuid::new_v4(),
		"acme",
		space,
		first.id,
		lower.id,
		&lower,
		Some(&inherited),
		0,
	);
	first_layer.result_version_id = Some(saved_tree.id);
	super::insert_released(&mut tx, first_layer).await;
	assert!(!hand_over(&mut tx, first.id, second.id).await.unwrap());

	let ancestor_id = lower.id;
	let (ancestor, version, restored_inherited, notice) =
		fold::child_base(&mut f.lock(&mut tx).await, "acme", space, second.id, lower)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(ancestor, ancestor_id);
	assert_eq!(
		restored_inherited.as_ref().map(|v| v.id),
		Some(inherited.id)
	);
	assert!(notice.is_some_and(|n| n.contains("saved tree")));
	let files = fold::load_base(
		&f.store,
		"acme",
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert_eq!(files.get("notes.txt"), Some(&notes_digest));
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn host_owned_item_preserves_inherited_layout_for_all_item_children(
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
	let page_digest = store_blob(&f.store, &mut tx, b"page 1").await;
	let feeder_tree = bases::version(
		&f.store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new(BTreeMap::from([("page1.txt".into(), page_digest)])).unwrap(),
		false,
	)
	.await
	.unwrap();
	let inherited = store_inherited_layout(&f.store, &mut tx, space).await;
	let mut feeder_layer = new_layer(
		Uuid::new_v4(),
		"acme",
		space,
		feeder.id,
		lower.id,
		&lower,
		Some(&inherited),
		0,
	);
	feeder_layer.retained_version_id = Some(feeder_tree.id);
	super::insert_released(&mut tx, feeder_layer).await;
	record_layer_source(&mut tx, "acme", item.id, feeder.id)
		.await
		.unwrap();

	let (_, reader_base, reader_inherited, _) = fold::child_base(
		&mut f.lock(&mut tx).await,
		"acme",
		space,
		reader.id,
		lower.clone(),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(reader_base.id, feeder_tree.id);
	assert_eq!(reader_inherited.as_ref().map(|v| v.id), Some(inherited.id));

	let (_, reviewer_base, reviewer_inherited, _) = fold::child_base(
		&mut f.lock(&mut tx).await,
		"acme",
		space,
		reviewer.id,
		lower,
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(reviewer_base.id, feeder_tree.id);
	assert_eq!(
		reviewer_inherited.as_ref().map(|v| v.id),
		Some(inherited.id)
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn item_modifying_unfolded_feeder_files_folds_without_false_conflict(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = RetryFixture::new(&db).await;
	let space = f.thread.scratch_space_id;
	let dir = format!("threads/{}", f.thread.id);
	let shared_path = format!("{dir}/shared.txt");
	let added_path = format!("{dir}/added.txt");
	let removed_path = format!("{dir}/removed.txt");

	let s0 = {
		let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
		let initial = base(&f.store, &mut tx, "acme", space).await.unwrap();
		let orig_digest = store_blob(&f.store, &mut tx, b"line 1\nline 2\n").await;
		let s0 = bases::replace(
			&f.store,
			&mut tx,
			"acme",
			space,
			Some(initial),
			&SpaceBaseManifest::new(BTreeMap::from([(shared_path.clone(), orig_digest)])).unwrap(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		s0
	};

	let feeder = f.task(None, None, "RUNNING").await;
	let item = f.task(None, None, "RUNNING").await;
	let reader = f.task(Some(item.id), None, "RUNNING").await;

	let (feeder_tree, reader_result) = {
		let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
		let feeder_shared = store_blob(&f.store, &mut tx, b"line 1\nfeeder edit\n").await;
		let feeder_added = store_blob(&f.store, &mut tx, b"created by feeder\n").await;
		let feeder_removed = store_blob(&f.store, &mut tx, b"temporary feeder file\n").await;
		let feeder_tree = bases::version(
			&f.store,
			&mut tx,
			"acme",
			space,
			&SpaceBaseManifest::new(BTreeMap::from([
				(shared_path.clone(), feeder_shared),
				(added_path.clone(), feeder_added),
				(removed_path.clone(), feeder_removed),
			]))
			.unwrap(),
			false,
		)
		.await
		.unwrap();

		let mut feeder_layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			feeder.id,
			s0.id,
			&s0,
			None,
			0,
		);
		feeder_layer.retained_version_id = Some(feeder_tree.id);
		super::insert_released(&mut tx, feeder_layer).await;
		record_layer_source(&mut tx, "acme", item.id, feeder.id)
			.await
			.unwrap();

		let (_, pinned_base, _, _) = fold::child_base(
			&mut f.lock(&mut tx).await,
			"acme",
			space,
			reader.id,
			s0.clone(),
		)
		.await
		.unwrap()
		.unwrap();
		assert_eq!(pinned_base.id, feeder_tree.id);

		let reader_shared = store_blob(&f.store, &mut tx, b"line 1\nreader edit\n").await;
		let reader_added = store_blob(&f.store, &mut tx, b"edited by reader\n").await;
		let reader_result = bases::version(
			&f.store,
			&mut tx,
			"acme",
			space,
			&SpaceBaseManifest::new(BTreeMap::from([
				(shared_path.clone(), reader_shared),
				(added_path.clone(), reader_added),
			]))
			.unwrap(),
			false,
		)
		.await
		.unwrap();
		let mut reader_layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			reader.id,
			s0.id,
			&pinned_base,
			None,
			0,
		);
		reader_layer.result_version_id = Some(reader_result.id);
		lifecycle::insert_layer(&mut tx, reader_layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(feeder_tree, (reader_shared, reader_added))
	};
	let _ = feeder_tree;

	f.complete(&reader).await;

	let item_text = f.complete(&item).await;
	assert!(!item_text.contains("Fold conflict"), "{item_text}");

	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let current = base(&f.store, &mut tx, "acme", space).await.unwrap();
	let files = fold::load_base(
		&f.store,
		"acme",
		&current.digest,
		current.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert_eq!(files.get(&shared_path), Some(&reader_result.0));
	assert_eq!(files.get(&added_path), Some(&reader_result.1));
	assert!(!files.contains_key(&removed_path));
}
