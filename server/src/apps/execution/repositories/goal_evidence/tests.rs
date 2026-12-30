use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::{Authorization, identity::SubjectIdentity},
};
use aidash_domain::{
	NewTask,
	capabilities::Digest,
	deliverable::Completion,
	nodes::{DeploymentId, NodeName},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

struct TestEnv {
	store: Store,
	scope: TenancyScope,
	alice: SubjectIdentity,
	bob: SubjectIdentity,
	node: NodeName,
	drive_id: Uuid,
	_blobs: tempfile::TempDir,
}

impl TestEnv {
	async fn new(db: &DatabaseFixture) -> Self {
		let scope = db.tenant("acme").await;
		let pool = db.pool().await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://item-evidence").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
		store.capabilities = store.capabilities.clone().with_blob_store(Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
		let _ = crate::tenant_roots::tenant_scope(&store, "acme").await;

		let auth = Authorization { pool: pool.clone() };
		let policy = json!({
			"tenant": "acme",
			"subjects": {
				"alice": {"kind": "user"},
				"bob": {"kind": "user"}
			},
			"policies": [{
				"id": "allow-work",
				"effect": "allow",
				"subjects": {"ids": ["alice"]},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			}, {
				"id": "bob-can-use-the-node",
				"effect": "allow",
				"subjects": {"ids": ["bob"]},
				"actions": ["node.use"],
				"resources": {"kinds": ["*"]}
			}]
		});
		let current_revision =
			crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
				.await
				.unwrap()
				.revision;
		auth.replace(
			"acme",
			current_revision,
			serde_json::from_value(policy).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		let alice_cred = test_root(async |outside| {
			auth.issue_credential(outside, "acme", "alice", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let bob_cred = test_root(async |outside| {
			auth.issue_credential(outside, "acme", "bob", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let alice = SubjectIdentity {
			http_session: None,
			tenant: "acme".into(),
			subject: "alice".into(),
			credential_id: alice_cred.credential.id,
		};
		let bob = SubjectIdentity {
			http_session: None,
			tenant: "acme".into(),
			subject: "bob".into(),
			credential_id: bob_cred.credential.id,
		};
		let node = NodeName::derived("acme");
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let drive_id: Uuid = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("drives"))
				.and_where(Expr::col("tenant").eq("acme"))
				.and_where(Expr::col("node").eq(node.as_str()))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();

		Self {
			store,
			scope,
			alice,
			bob,
			node,
			drive_id,
			_blobs: blobs,
		}
	}

	async fn replace_policy(&self, bundle: Value) {
		let auth = Authorization {
			pool: self.store.pool.clone(),
		};
		let revision =
			crate::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
				.await
				.unwrap()
				.revision;
		auth.replace(
			"acme",
			revision,
			serde_json::from_value(bundle).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
	}

	async fn create_run(&self, thread_id: Uuid, title: &str, agent_id: &str) -> Run {
		let task = self
			.store
			.create_task(
				&self.scope,
				thread_id,
				&NewTask {
					title: title.into(),
					description: title.into(),
					goal: None,
					task_model: None,
					requirements: json!({}),
					dependencies: Vec::new(),
					parent_id: None,
				},
				"alice",
				None,
			)
			.await
			.unwrap();

		let run_id = Uuid::new_v4();
		let home_node = format!("{}/{}", self.store.deployment, self.node);
		let context = serde_json::to_value(aidash_domain::context::Context::default()).unwrap();
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::lock_order::execute_fresh_row(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(run_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"home_node",
							"node",
							"agent_id",
							"agent_version",
							"context",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						run_id.into(),
						"acme".into(),
						task.id.into(),
						thread_id.into(),
						home_node.into(),
						self.node.as_str().into(),
						agent_id.into(),
						"1.0.0".into(),
						context.into(),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		test_root(async |outside| self.store.run(outside, &self.scope, run_id).await)
			.await
			.unwrap()
	}

	async fn create_area(&self, run: &Run, owner: &str) -> Uuid {
		let area_id = Uuid::new_v4();
		let home_node = format!("{}/{}", self.store.deployment, self.node);
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_execution_scopes"))
				.columns(
					[
						"id",
						"tenant",
						"home_node",
						"agent_id",
						"owner",
						"thread_id",
						"state",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					area_id.into(),
					"acme".into(),
					home_node.into(),
					run.agent_id.clone().into(),
					owner.into(),
					run.thread_id.into(),
					"running".into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		self.bind_run(run, owner).await;
		area_id
	}

	async fn bind_run(&self, run: &Run, owner: &str) {
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_runs"))
				.columns(["run_id", "scope_subject", "initialized", "tenant"].map(Alias::new))
				.values_panic::<_, reinhardt::query::Value>([
					run.id.into(),
					owner.into(),
					true.into(),
					"acme".into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn put_blob_object(
		&self,
		area_id: Option<Uuid>,
		kind: &str,
		bytes: &[u8],
	) -> (Uuid, String) {
		let digest = Digest::from_bytes(Sha256::digest(bytes).into());
		let hash = digest.to_string();
		self.store
			.capabilities
			.blob_store()
			.await
			.unwrap()
			.put_if_absent(
				"acme",
				digest,
				bytes.len() as u64,
				Box::pin(std::io::Cursor::new(bytes.to_vec())),
			)
			.await
			.unwrap();
		let object_id = Uuid::new_v4();
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		let mut blob_insert = Query::insert();
		blob_insert
			.into_table(Alias::new("core_blobs"))
			.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
			.values_panic::<_, reinhardt::query::Value>([
				"acme".into(),
				hash.clone().into(),
				(bytes.len() as i64).into(),
				aidash_application::ports::blob_store::StorageGeneration::UNFENCED
					.get()
					.into(),
			])
			.on_conflict(
				reinhardt::query::OnConflict::columns(["tenant", "digest"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			);
		crate::database::native::query(&blob_insert.to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await
			.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_objects"))
				.columns(["id", "tenant", "area_id", "kind", "digest", "size"].map(Alias::new))
				.values_panic::<_, reinhardt::query::Value>([
					object_id.into(),
					"acme".into(),
					reinhardt::query::Value::Uuid(area_id.map(Box::new)),
					kind.into(),
					hash.clone().into(),
					(bytes.len() as i64).into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(object_id, hash)
	}

	async fn insert_shell_op(
		&self,
		run: &Run,
		area_id: Uuid,
		command: &str,
		result: Value,
		created_at: DateTime<Utc>,
	) -> Uuid {
		let op_id = Uuid::new_v4();
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_operations"))
				.columns(
					[
						"id",
						"area_id",
						"run_id",
						"tenant",
						"principal",
						"credential_id",
						"subjects",
						"request_key",
						"digest",
						"kind",
						"state",
						"epoch",
						"generation",
						"revision",
						"policy_revision",
						"input",
						"result",
						"created_at",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					op_id.into(),
					area_id.into(),
					run.id.into(),
					"acme".into(),
					"alice".into(),
					self.alice.credential_id.into(),
					json!([]).into(),
					op_id.to_string().into(),
					"digest".into(),
					aidash_application::capabilities::pod::SHELL.into(),
					"completed".into(),
					1_i64.into(),
					1_i64.into(),
					1_i64.into(),
					1_i64.into(),
					json!({"command": command}).into(),
					result.into(),
					created_at.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		op_id
	}

	async fn insert_drive_file(
		&self,
		run: &Run,
		author: &str,
		version: i64,
		path: &str,
		bytes: &[u8],
	) -> Uuid {
		let (_, digest) = self.put_blob_object(None, "working", bytes).await;
		let entry_id = Uuid::new_v4();
		let version_id = Uuid::new_v4();
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("drive_versions"))
				.columns(
					[
						"id",
						"tenant",
						"drive_id",
						"version",
						"author",
						"created_at",
						"change_count",
						"task_id",
						"run_id",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					version_id.into(),
					"acme".into(),
					self.drive_id.into(),
					version.into(),
					author.into(),
					Utc::now().into(),
					1_i64.into(),
					run.task_id.into(),
					run.id.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("drive_entries"))
				.columns(
					[
						"id",
						"tenant",
						"drive_id",
						"path",
						"digest",
						"size",
						"media_type",
						"added_in_version",
						"indexed",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					entry_id.into(),
					"acme".into(),
					self.drive_id.into(),
					path.into(),
					digest.into(),
					(bytes.len() as i64).into(),
					"text/plain".into(),
					version.into(),
					false.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::update()
				.table(Alias::new("drives"))
				.value("head", version)
				.and_where(Expr::col("id").eq(Expr::value(self.drive_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		entry_id
	}

	async fn insert_drive_job(
		&self,
		run: &Run,
		destination: &str,
		state: &str,
		result: &str,
		created_at: DateTime<Utc>,
	) {
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("drive_jobs"))
				.columns(
					[
						"id",
						"tenant",
						"drive_id",
						"run_id",
						"task_id",
						"author",
						"plan",
						"state",
						"result",
						"created_at",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					Uuid::new_v4().into(),
					"acme".into(),
					self.drive_id.into(),
					run.id.into(),
					run.task_id.into(),
					"alice".into(),
					json!({"destination": destination}).into(),
					state.into(),
					result.to_owned().into(),
					created_at.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn insert_message_attachment(
		&self,
		run: &Run,
		sender: &str,
		filename: &str,
		bytes: &[u8],
	) -> (Uuid, Uuid) {
		let (object_id, sha256) = self.put_blob_object(None, "thread_attachment", bytes).await;
		let message_id = Uuid::new_v4();
		let attachment_id = Uuid::new_v4();
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("messages"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"sender",
						"content",
						"idempotency_key",
						"run_id",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					message_id.into(),
					"acme".into(),
					run.thread_id.into(),
					sender.into(),
					"attached".into(),
					message_id.to_string().into(),
					run.id.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("channel_attachments"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"uploaded_by",
						"idempotency_key",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"object_id",
						"message_id",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					attachment_id.into(),
					"acme".into(),
					run.thread_id.into(),
					sender.into(),
					attachment_id.into(),
					filename.into(),
					"text/plain".into(),
					sha256.into(),
					(bytes.len() as i64).into(),
					object_id.into(),
					message_id.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(message_id, attachment_id)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn item_record_collects_strictly_for_target_run_without_creator_read_dependency(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let env = TestEnv::new(&db).await;
	let thread = env
		.store
		.create_thread(&env.scope, "alice", "Item Evidence Isolation")
		.await
		.unwrap();
	let creator_run = env.create_run(thread.id, "Create queue", "conductor").await;
	let mut target_run = env.create_run(thread.id, "Target item", "reader").await;
	let sibling_run = env.create_run(thread.id, "Sibling item", "reader").await;

	let target_area = env.create_area(&target_run, "alice").await;
	// The same owner, Thread and Agent share one scope across Runs.
	env.bind_run(&sibling_run, "alice").await;

	let now = Utc::now();
	let old_op = env
		.insert_shell_op(
			&target_run,
			target_area,
			"verify-page",
			json!({"exit_code": 1, "preview": "old failure"}),
			now - chrono::Duration::seconds(30),
		)
		.await;
	let new_op = env
		.insert_shell_op(
			&target_run,
			target_area,
			"  verify-page\n",
			json!({"exit_code": 0, "preview": "new success"}),
			now - chrono::Duration::seconds(10),
		)
		.await;
	assert_ne!(old_op, new_op);
	let markdown_op = env
		.insert_shell_op(
			&target_run,
			target_area,
			"echo `literal`",
			json!({"exit_code": 0, "preview": "kept literal"}),
			now - chrono::Duration::seconds(5),
		)
		.await;
	// Sibling Run in the same Thread runs a newer command that must never leak into target_run.
	env.insert_shell_op(
		&sibling_run,
		target_area,
		"verify-page",
		json!({"exit_code": 2, "preview": "sibling failure"}),
		now,
	)
	.await;

	env.insert_drive_file(&target_run, "alice", 1, "out/target.txt", b"target bytes")
		.await;
	env.insert_drive_file(
		&sibling_run,
		"alice",
		2,
		"out/sibling.txt",
		b"sibling bytes",
	)
	.await;
	env.insert_drive_job(
		&target_run,
		"out",
		"finished",
		r#"{"status":"published"}"#,
		now - chrono::Duration::seconds(20),
	)
	.await;
	env.insert_drive_job(
		&sibling_run,
		"sibling-dest",
		"failed",
		r#"{"error_code":"conflict","error":"sibling error"}"#,
		now,
	)
	.await;

	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			env.store
				.record_outside_version(
					outside,
					&env.scope,
					&target_run,
					&format!("{}:0:0", target_run.id),
					&OutsideVersion {
						system: "github".into(),
						item: "target-pr".into(),
						version: "1".into(),
						url: None,
					},
				)
				.await
				.unwrap();
			env.store
				.record_outside_version(
					outside,
					&env.scope,
					&sibling_run,
					&format!("{}:0:0", sibling_run.id),
					&OutsideVersion {
						system: "github".into(),
						item: "sibling-pr".into(),
						version: "2".into(),
						url: None,
					},
				)
				.await
				.unwrap();
		},
	))
	.await;

	let target_sender = target_run.executor_subject(env.store.deployment.as_str());
	let sibling_sender = sibling_run.executor_subject(env.store.deployment.as_str());
	env.insert_message_attachment(&target_run, &target_sender, "target.txt", b"target attach")
		.await;
	env.insert_message_attachment(
		&sibling_run,
		&sibling_sender,
		"sibling.txt",
		b"sibling attach",
	)
	.await;
	target_run.context.publish_failures.push(PublishAttempt {
		destination: "local-fail".into(),
		at: now - chrono::Duration::seconds(1),
		failure: Some(PublishFailure {
			code: "local".into(),
			message: "target local failure".into(),
		}),
	});

	let commands = vec![
		Some("echo `literal`"),
		Some("missing-cmd"),
		Some("verify-page"),
	];
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	access.read_run = Some(creator_run.id);

	let ItemRecord {
		evidence,
		positions,
		omitted,
	} = item_record(&env.store, &env.scope, &mut access, &target_run, &commands)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();

	assert_eq!(evidence.files.len(), 1);
	assert_eq!(evidence.files[0].path, "out/target.txt");
	assert_eq!(evidence.files[0].bytes, 12);

	assert_eq!(evidence.publishes.len(), 2);
	assert_eq!(evidence.publishes[0].destination, "local-fail");
	assert_eq!(evidence.publishes[1].destination, "out");

	assert_eq!(evidence.outside_versions.len(), 1);
	assert_eq!(evidence.outside_versions[0].item, "target-pr");

	// The creator's Run never received the Message with target.txt, so that
	// file alone stays out (ADR 0221, ADR 0274).
	assert!(evidence.attachments.is_empty());
	assert!(evidence.attachment_digests.is_empty());
	assert_eq!(omitted, 1);

	assert_eq!(evidence.commands.len(), 3);
	assert_eq!(evidence.commands[0].0, "echo `literal`");
	assert_eq!(
		evidence.commands[0].1.as_ref().unwrap().output,
		"kept literal"
	);
	assert_eq!(evidence.commands[1].0, "missing-cmd");
	assert!(evidence.commands[1].1.is_none());
	assert_eq!(evidence.commands[2].0, "verify-page");
	let verified = evidence.commands[2].1.as_ref().unwrap();
	assert_eq!(verified.exit_code, Some(0));
	assert_eq!(verified.output, "new success");

	assert_eq!(positions.len(), 3);
	assert_eq!(positions[0].map(|(_, id)| id), Some(markdown_op));
	assert_eq!(positions[1], None);
	assert_eq!(positions[2].map(|(_, id)| id), Some(new_op));

	let mut tx = env.store.pool.begin(&env.scope).await.unwrap();
	let recorded_reads: i64 = crate::database::native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(reinhardt::query::ColumnRef::Asterisk).into(),
			))
			.from(Alias::new("authorization_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(creator_run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(recorded_reads, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn item_record_bounds_command_outputs_and_resolves_planned_completion_attachments(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let env = TestEnv::new(&db).await;
	let thread = env
		.store
		.create_thread(&env.scope, "alice", "Bounded Outputs")
		.await
		.unwrap();
	let mut run = env.create_run(thread.id, "Run 9 commands", "reader").await;
	let area_id = env.create_area(&run, "alice").await;

	let head = "h".repeat(evidence::OUTPUT_EDGE_BYTES);
	let middle = "m".repeat(512);
	let tail = "t".repeat(evidence::OUTPUT_EDGE_BYTES);
	let big_bytes = format!("{head}{middle}{tail}").into_bytes();
	let (big_obj_id, big_digest) = env
		.put_blob_object(Some(area_id), "output", &big_bytes)
		.await;
	let base_time = Utc::now() - chrono::Duration::seconds(20);
	env.insert_shell_op(
		&run,
		area_id,
		"cmd-0",
		json!({
			"exit_code": 0,
			"output_file": {
				"file_id": big_obj_id,
				"path": "stdout.txt",
				"digest": big_digest,
				"size": big_bytes.len(),
				"media_type": "text/plain",
				"scope": "working",
				"provenance": {}
			}
		}),
		base_time + chrono::Duration::seconds(10),
	)
	.await;
	let mut commands = vec!["cmd-0".to_owned()];
	for idx in 1..9 {
		let cmd = format!("cmd-{idx}");
		env.insert_shell_op(
			&run,
			area_id,
			&cmd,
			json!({"exit_code": idx, "preview": format!("out-{idx}")}),
			base_time + chrono::Duration::seconds(idx),
		)
		.await;
		commands.push(cmd);
	}

	// Stage a planned completion attachment before Message::append_completion runs.
	let message_id = Uuid::new_v4();
	let attachment_id = Uuid::new_v4();
	let sender = run.executor_subject(env.store.deployment.as_str());
	let (att_obj, att_digest) = env
		.put_blob_object(None, "thread_attachment", b"staged attachment")
		.await;
	let mut tx = env.store.pool.begin(&env.scope).await.unwrap();
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("channel_attachments"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"uploaded_by",
					"idempotency_key",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"object_id",
					"planned_completion",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				attachment_id.into(),
				"acme".into(),
				run.thread_id.into(),
				sender.into(),
				attachment_id.into(),
				"staged.txt".into(),
				"text/plain".into(),
				att_digest.into(),
				17_i64.into(),
				att_obj.into(),
				message_id.into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut completion = Completion::new(run.task_id, "k", "done".into(), None);
	completion.message_id = message_id;
	completion.attachments = vec![attachment_id];
	run.context.final_completion = Some(Box::new(completion));

	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let mut commands = commands
		.iter()
		.map(|cmd| Some(cmd.as_str()))
		.collect::<Vec<_>>();
	commands.push(Some("cmd-8"));
	let ItemRecord {
		evidence,
		positions,
		omitted,
	} = item_record(&env.store, &env.scope, &mut access, &run, &commands)
		.await
		.unwrap();
	access.finish(Ok(())).await.unwrap();

	assert_eq!(omitted, 0);
	assert_eq!(evidence.attachments.len(), 1);
	assert_eq!(evidence.attachments[0].name, "staged.txt");
	assert_eq!(evidence.attachments[0].bytes, 17);

	assert_eq!(evidence.commands.len(), 10);
	assert_eq!(positions.len(), 10);
	assert_eq!(positions[8], positions[9]);
	assert!(positions.iter().all(Option::is_some));

	let first = evidence.commands[0].1.as_ref().unwrap();
	assert_eq!(first.cut_after_bytes, Some(evidence::OUTPUT_EDGE_BYTES));
	assert_eq!(first.output, format!("{head}{tail}"));

	let oldest = evidence.commands[1].1.as_ref().unwrap();
	assert_eq!(oldest.exit_code, Some(1));
	assert_eq!(oldest.output, "");
	let last_declared = evidence.commands[8].1.as_ref().unwrap();
	assert_eq!(last_declared.exit_code, Some(8));
	assert_eq!(last_declared.output, "out-8");
	assert_eq!(evidence.commands[9].1.as_ref().unwrap().output, "out-8");
}

#[rstest::rstest]
#[tokio::test]
async fn item_record_leaves_out_only_what_its_reader_may_not_see(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let env = TestEnv::new(&db).await;
	let thread = env
		.store
		.create_thread(&env.scope, "alice", "Visibility Checks")
		.await
		.unwrap();
	let run = env.create_run(thread.id, "Private files", "reader").await;

	// Case 1: bob may read the Thread but not alice's private Drive file. He
	// still sees what the Run attached to its Message.
	env.replace_policy(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [
			{
				"id": "allow-work",
				"effect": "allow",
				"subjects": {"ids": ["alice"]},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "bob-reads-threads",
				"effect": "allow",
				"subjects": {"ids": ["bob"]},
				"actions": ["node.use", "thread.read", "message.read"],
				"resources": {"kinds": ["*"]}
			}
		]
	}))
	.await;
	env.insert_drive_file(&run, "alice", 1, "private/alice/secret.txt", b"secret")
		.await;
	let sender = run.executor_subject(env.store.deployment.as_str());
	env.insert_message_attachment(&run, &sender, "shown.txt", b"shown")
		.await;
	let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
	let without_drive = item_record(&env.store, &env.scope, &mut bob_access, &run, &[])
		.await
		.unwrap();
	bob_access.finish(Ok(())).await.unwrap();
	assert!(without_drive.evidence.files.is_empty());
	assert!(without_drive.evidence.verified_publications.is_empty());
	assert_eq!(without_drive.evidence.attachments[0].name, "shown.txt");
	assert_eq!(without_drive.omitted, 1);

	// Alice can read her own private Drive file.
	let mut alice_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let allowed_drive = item_record(&env.store, &env.scope, &mut alice_access, &run, &[])
		.await
		.unwrap();
	assert_eq!(allowed_drive.evidence.files.len(), 1);
	assert_eq!(allowed_drive.omitted, 0);
	alice_access.finish(Ok(())).await.unwrap();

	// Case 2: Scope/Access tenant mismatch returns Forbidden.
	let other_scope = TenancyScope::tenant("other").unwrap();
	let mut alice_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let wrong_tenant = item_record(&env.store, &other_scope, &mut alice_access, &run, &[]).await;
	let wrong_tenant = alice_access.finish(wrong_tenant).await;
	assert!(matches!(&wrong_tenant, Err(error) if error.is_forbidden()));

	// Case 3: Denied message.read leaves out the files of the Message.
	let run_msg = env
		.create_run(thread.id, "Message visibility", "reader")
		.await;
	let sender = run_msg.executor_subject(env.store.deployment.as_str());
	env.insert_message_attachment(&run_msg, &sender, "hidden.txt", b"hidden")
		.await;
	env.replace_policy(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [
			{
				"id": "allow-work",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "deny-bob-messages",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {"kinds": ["message"]}
			}
		]
	}))
	.await;
	let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
	let without_message = item_record(&env.store, &env.scope, &mut bob_access, &run_msg, &[])
		.await
		.unwrap();
	bob_access.finish(Ok(())).await.unwrap();
	assert!(without_message.evidence.attachments.is_empty());
	assert!(without_message.evidence.attachment_digests.is_empty());
	assert_eq!(without_message.omitted, 1);

	// Case 4: Denied file.read on the Working Area leaves out every shell result.
	let area_id = env.create_area(&run_msg, "alice").await;
	env.insert_shell_op(
		&run_msg,
		area_id,
		"check",
		json!({"exit_code": 0, "preview": "ok"}),
		Utc::now(),
	)
	.await;
	env.replace_policy(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [
			{
				"id": "allow-work",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "deny-alice-area-files",
				"effect": "deny",
				"subjects": {"ids": ["alice"]},
				"actions": ["file.read"],
				"resources": {"kinds": ["working_area"]}
			}
		]
	}))
	.await;
	for commands in [&[Some("check")][..], &[]] {
		let mut alice_area_denied = Access::begin(&env.store, &env.alice).await.unwrap();
		let without_commands = item_record(
			&env.store,
			&env.scope,
			&mut alice_area_denied,
			&run_msg,
			commands,
		)
		.await
		.unwrap();
		alice_area_denied.finish(Ok(())).await.unwrap();
		assert!(without_commands.evidence.commands.is_empty());
		assert_eq!(without_commands.positions, vec![None; commands.len()]);
		assert_eq!(without_commands.evidence.attachments[0].name, "hidden.txt");
		assert_eq!(without_commands.omitted, 1);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn judge_input_pin_is_specific_to_the_reading_run_version_and_digest(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let env = TestEnv::new(&db).await;
	let thread = env
		.store
		.create_thread(&env.scope, "alice", "Input pins")
		.await
		.unwrap();
	let publisher = env.create_run(thread.id, "Publisher", "author").await;
	let reader = env.create_run(thread.id, "Reader", "reader").await;
	let replacement = env.create_run(thread.id, "Replacement", "reader").await;
	env.create_area(&publisher, "alice").await;
	env.create_area(&reader, "alice").await;
	env.bind_run(&replacement, "alice").await;
	let path = "input.txt";
	let text = "界合成".as_bytes();
	let id = env
		.insert_drive_file(&publisher, "alice", 1, path, text)
		.await;
	// The same entry is also visible at v2. Only v1 is in the Run's Read set.
	env.insert_drive_file(&publisher, "alice", 2, "other.txt", b"other")
		.await;
	let node = env.node.as_str();
	let access = Access::begin(&env.store, &env.alice).await.unwrap();
	let drives::tools::Step::Ready(metadata) = drives::tools::step(
		&env.store,
		access,
		&reader,
		"file_read",
		json!({"drive":{"node":node,"path":path,"version":1},"representation":"metadata"}),
		None,
	)
	.await
	.unwrap() else {
		panic!("metadata requires no external fetch")
	};
	let digest = metadata["digest"].as_str().unwrap();
	let mut file = JudgeFile {
		run: reader.id,
		node: Some(node.into()),
		version: 1,
		expected_digest: Some(digest.into()),
		path: path.into(),
		offset: 0,
		max_bytes: 256,
	};
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	assert_eq!(
		input_target(&mut access, &env.store, &reader, &file, node, digest)
			.await
			.unwrap(),
		Some((id, digest.into(), text.len() as u64))
	);
	assert!(
		input_target(&mut access, &env.store, &reader, &file, node, "different")
			.await
			.unwrap()
			.is_none()
	);
	file.version = 2;
	assert!(
		input_target(&mut access, &env.store, &reader, &file, node, digest)
			.await
			.unwrap()
			.is_none()
	);
	file.version = 1;
	file.run = replacement.id;
	assert!(
		input_target(&mut access, &env.store, &replacement, &file, node, digest)
			.await
			.unwrap()
			.is_none()
	);
	access.finish(Ok(())).await.unwrap();
}
