use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::models::memory_documents::{
			MemoryDocument, MemoryDocumentVersion, MemorySource,
		},
		knowledge::repositories::{
			memory_documents::{
				Address, Audit,
				phase2::{self, fences},
				version,
			},
			recovery::FileRecovery,
		},
	},
	authorization::{Authorization, identity::SubjectIdentity},
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	identity::execution::ExecutionGrant,
	memory::documents::{DocumentKind, DocumentPath, PersonalOwner, ProvenanceRef},
	run_state::{RecoveryState, RunState, TerminalState},
};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::Model,
	query::{
		Expr, ExprTrait as _, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
		SimpleExpr,
	},
};
use rstest::rstest;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

const TENANT: &str = "acme";
const DEPLOYMENT: &str = "aidash://promotion-fixture";

struct Fixture {
	_db: DatabaseFixture,
	store: Store,
	node_a: NodeName,
	node_b: NodeName,
	alice: Actor,
	admin: Actor,
	other: Actor,
}

fn policy(multi_party_thread: bool) -> serde_json::Value {
	let mut admin_actions: Vec<&str> =
		aidash_domain::identity::tenant_administration::ADMINISTRATION_ACTIONS.to_vec();
	admin_actions.extend(["node.read", "node.use", "node.administer", "thread.create"]);
	let mut policies = vec![
		json!({
			"id": "admin-tenant-admin",
			"effect": "allow",
			"subjects": {"ids": ["admin"]},
			"actions": admin_actions,
			"resources": {"kinds": ["*"]}
		}),
		json!({
			"id": "member-node-use",
			"effect": "allow",
			"subjects": {"ids": ["alice", "other"]},
			"actions": ["node.read", "node.use", "thread.create"],
			"resources": {"kinds": ["node", "tenant"]}
		}),
		json!({
			"id": "alice-own-threads",
			"effect": "allow",
			"subjects": {"ids": ["alice"]},
			"actions": ["thread.read", "task.read", "run.read", "message.read", "memory.read"],
			"resources": {"kinds": ["thread", "task", "run", "message", "memory"]},
			"condition": {
				"op": "eq",
				"left": {"source": "resource", "path": "/owner"},
				"right": {"source": "literal", "value": "alice"}
			}
		}),
		json!({
			"id": "admin-own-threads",
			"effect": "allow",
			"subjects": {"ids": ["admin"]},
			"actions": ["thread.read", "task.read", "run.read", "message.read", "memory.read"],
			"resources": {"kinds": ["thread", "task", "run", "message", "memory"]},
			"condition": {
				"op": "eq",
				"left": {"source": "resource", "path": "/owner"},
				"right": {"source": "literal", "value": "admin"}
			}
		}),
	];
	if multi_party_thread {
		policies.push(json!({
			"id": "other-reads-thread",
			"effect": "allow",
			"subjects": {"ids": ["other"]},
			"actions": ["thread.read"],
			"resources": {"kinds": ["thread"]}
		}));
	}
	json!({
		"tenant": TENANT,
		"subjects": {
			"alice": {"kind": "user"},
			"admin": {"kind": "user"},
			"other": {"kind": "user"}
		},
		"policies": policies
	})
}

async fn setup(db: DatabaseFixture, multi_party_thread: bool) -> Fixture {
	let external = FileRecovery::new(
		db.recovery_directory.path().join("promotion"),
		DEPLOYMENT.into(),
	)
	.unwrap();
	external.initialize().await.unwrap();
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap()
	.with_memory_recovery(Some(Arc::new(external)));
	let driver = store.pool.fixture_driver().clone();
	let node_a = NodeName::derived("alpha");
	let node_b = NodeName::derived("beta");
	sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ($1,false,clock_timestamp(),'deployment_administrator')")
		.bind(TENANT)
		.execute(&driver)
		.await
		.unwrap();
	for (node, label, is_default) in [(&node_a, "Alpha", true), (&node_b, "Beta", false)] {
		sqlx::query(
			"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,$2,clock_timestamp())",
		)
		.bind(node.as_str())
		.bind(TENANT)
		.execute(&driver)
		.await
		.unwrap();
		sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,$2,$3,$4,clock_timestamp(),'deployment_administrator')")
			.bind(node.as_str())
			.bind(TENANT)
			.bind(label)
			.bind(is_default)
			.execute(&driver)
			.await
			.unwrap();
	}
	Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		TENANT,
		0,
		serde_json::from_value(policy(multi_party_thread)).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let mk_actor = |subject: &'static str, seed: u8| {
		let driver = driver.clone();
		async move {
			let cred = Uuid::new_v4();
			sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,$2,$3,$4,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')")
				.bind(cred)
				.bind(TENANT)
				.bind(subject)
				.bind(vec![seed; 32])
				.execute(&driver)
				.await
				.unwrap();
			Actor::Subject(SubjectIdentity {
				http_session: None,
				credential_id: cred,
				tenant: TENANT.into(),
				subject: subject.into(),
			})
		}
	};
	let alice = mk_actor("alice", 1).await;
	let admin = mk_actor("admin", 2).await;
	let other = mk_actor("other", 3).await;
	Fixture {
		_db: db,
		store,
		node_a,
		node_b,
		alice,
		admin,
		other,
	}
}

impl Fixture {
	fn driver(&self) -> &sqlx::PgPool {
		self.store.pool.fixture_driver()
	}

	async fn wait_for_blocked_writer(&self, pid: i32) {
		let waiting = Query::select()
			.column("pid")
			.from("pg_stat_activity")
			.and_where(Expr::value(pid).eq(SimpleExpr::FunctionCall(
				"ANY".into_iden(),
				vec![SimpleExpr::FunctionCall(
					"pg_blocking_pids".into_iden(),
					vec![Expr::col("pid").into()],
				)],
			)))
			.to_string(PostgresQueryBuilder);
		tokio::time::timeout(std::time::Duration::from_secs(30), async {
			while sqlx::query(&waiting)
				.fetch_optional(self.driver())
				.await
				.unwrap()
				.is_none()
			{
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("a concurrent writer waits on the held transaction");
	}

	async fn create_run(
		&self,
		owner: &str,
		owner_cred: Uuid,
		completed: bool,
	) -> (Uuid, Uuid, Uuid) {
		let driver = self.driver();
		let thread = Uuid::new_v4();
		let scratch = crate::apps::execution::test_database::fixture_scratch_space(
			driver,
			TENANT,
			self.node_a.as_str(),
			owner,
		)
		.await;
		{
			let mut tx = self
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Threads,
				crate::database::lock_order::LockKey::Uuid(thread),
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"tenant",
								"node",
								"title",
								"revision",
								"scratch_space_id",
								"created_by",
							]
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(thread),
							reinhardt::query::Expr::value(TENANT),
							reinhardt::query::Expr::value(self.node_a.as_str()),
							reinhardt::query::Expr::value("Personal Discovery"),
							reinhardt::query::Expr::value(1_i64),
							reinhardt::query::Expr::value(scratch),
							reinhardt::query::Expr::value(owner),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		sqlx::query(
			"INSERT INTO authorization_threads (thread_id,tenant,owner_subject) VALUES ($1,$2,$3)",
		)
		.bind(thread)
		.bind(TENANT)
		.bind(owner)
		.execute(driver)
		.await
		.unwrap();
		let task = Uuid::new_v4();
		{
			let mut tx = self
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				crate::database::lock_order::LockKey::Uuid(task),
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"tenant",
								"thread_id",
								"title",
								"description",
								"status",
								"revision",
								"created_by",
							]
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(task),
							reinhardt::query::Expr::value(TENANT),
							reinhardt::query::Expr::value(thread),
							reinhardt::query::Expr::value("Investigate"),
							reinhardt::query::Expr::value("Investigate"),
							reinhardt::query::Expr::value("COMPLETED"),
							reinhardt::query::Expr::value(1_i64),
							reinhardt::query::Expr::value(owner),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let run = Uuid::new_v4();
		let (phase, state) = if completed {
			("COMPLETED", RunState::Completed(TerminalState {}))
		} else {
			("FAILED", RunState::Failed(TerminalState {}))
		};
		let pending = aidash_domain::run_state::encode(&state, &RecoveryState::default()).unwrap();
		{
			let mut tx = self
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				crate::database::lock_order::LockKey::Uuid(run),
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"tenant",
								"task_id",
								"thread_id",
								"node",
								"home_node",
								"agent_id",
								"agent_version",
								"phase",
								"pending",
								"revision",
							]
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(run),
							reinhardt::query::Expr::value(TENANT),
							reinhardt::query::Expr::value(task),
							reinhardt::query::Expr::value(thread),
							reinhardt::query::Expr::value(self.node_a.as_str()),
							reinhardt::query::Expr::value(DEPLOYMENT),
							reinhardt::query::Expr::value("fixture"),
							reinhardt::query::Expr::value("1.0.0"),
							reinhardt::query::Expr::value(phase),
							reinhardt::query::Expr::value(pending),
							reinhardt::query::Expr::value(1_i64),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		crate::apps::identity::repositories::admission::persist_grant_in(
			&mut *tx,
			&ExecutionGrant {
				run_id: run,
				task_id: task,
				thread_id: thread,
				tenant: TENANT.into(),
				credential_id: owner_cred,
				root_subject: owner.into(),
				subject_chain: vec![owner.into()],
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let msg = Uuid::new_v4();
		let completion = json!({
			"task_id": task,
			"verdict": null,
			"outcome": null,
			"outcome_reason": null,
			"attachments": [],
			"deliverable": {
				"drive_versions": [],
				"outside_versions": []
			}
		});
		sqlx::query("INSERT INTO messages (id,tenant,thread_id,sender,content,run_id,completion) VALUES ($1,$2,$3,'agent','Always pin migrations in CI.',$4,$5)")
			.bind(msg)
			.bind(TENANT)
			.bind(thread)
			.bind(run)
			.bind(completion)
			.execute(driver)
			.await
			.unwrap();
		(thread, run, msg)
	}

	/// What the dependency walk alone finds. A preview first refuses a Run
	/// whose reads have no delivery record, and these fixtures have none.
	async fn blocks(&self, thread: Uuid, run: Uuid) -> BTreeSet<PromotionBlockReason> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		repo::inspect_run_dependencies(
			&mut tx,
			TENANT,
			"alice",
			thread,
			run,
			&MemoryScope::Node(self.node_a.clone()),
			&BTreeSet::new(),
		)
		.await
		.unwrap()
		.blocked_reasons
	}

	async fn active_topic_bodies(&self, scope: &MemoryScope) -> Vec<String> {
		let scope_kind = match scope {
			MemoryScope::Tenant => "tenant",
			MemoryScope::Node(_) => "node",
			MemoryScope::Personal(_) => "personal",
		};
		let node = match scope {
			MemoryScope::Node(n) => Some(n.as_str().to_owned()),
			_ => None,
		};
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let docs = MemoryDocument::objects()
			.filter(MemoryDocument::field_tenant().eq(TENANT))
			.filter(MemoryDocument::field_scope_kind().eq(scope_kind))
			.filter(MemoryDocument::field_doc_kind().eq("topic"))
			.filter(MemoryDocument::field_revoked().eq(false))
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)
			.unwrap();
		tx.commit().await.unwrap();
		docs.into_iter()
			.filter(|d| node.is_none() || d.node == node)
			.map(|d| d.body)
			.collect()
	}
}

#[rstest]
#[case::first_promotion(false)]
#[case::existing_personal_episode(true)]
#[tokio::test]
async fn concurrent_promotions_replay_only_the_same_active_episode(
	#[future] database: DatabaseFixture,
	#[case] existing: bool,
) {
	let f = setup(database.await, false).await;
	let Actor::Subject(alice) = &f.alice else {
		unreachable!()
	};
	let (thread, run_id, _) = f.create_run("alice", alice.credential_id, true).await;
	let request = || PromoteRequest {
		source: PromotionSource::Run { run_id },
		target: PromotionTarget::default(),
		title: Some("Migration hygiene".into()),
		markdown: "Always pin migrations in CI.".into(),
		topic: Some("migrations".into()),
		expected_source_revision: None,
		idempotency_key: Some("share-once".into()),
	};
	if existing {
		// The same key in a different target scope grants independently.
		let mut other = request();
		other.target = PromotionTarget::Node {
			node: Some(f.node_b.clone()),
		};
		let result = test_root(async |outside| {
			promote(outside, &f.store, f.alice.clone(), thread, other).await
		})
		.await
		.unwrap();
		assert!(!result.reused);
	}

	// Keep the winner uncommitted until PostgreSQL observes a waiting retry.
	// With no prior Episode the retry first waits at the source insert. With
	// an existing Episode it reaches the grant race directly.
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	let ctx = repo::load_source_context(&mut tx, TENANT, "alice", thread, request().source)
		.await
		.unwrap();
	assert_eq!(ctx.existing_episode.is_some(), existing);
	let winner = repo::write_promotion(
		&mut tx,
		repo::PromotionWrite {
			tenant: TENANT,
			actor_subject: "alice",
			ctx: &ctx,
			target_scope: &MemoryScope::Node(f.node_a.clone()),
			title: "Migration hygiene",
			markdown: "Always pin migrations in CI.",
			topic_domain: "migrations",
			inherited_provenance: &Default::default(),
			idempotency_key: Some("share-once"),
			expected_source_revision: None,
		},
	)
	.await
	.unwrap();
	assert!(!winner.reused);
	let pid: i32 = crate::database::native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_backend_pid".into_iden(),
				vec![],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let mut pending = tokio::task::JoinSet::new();
	let (store, actor, retry) = (f.store.clone(), f.alice.clone(), request());
	pending.spawn(async move {
		test_root(async |outside| promote(outside, &store, actor, thread, retry).await).await
	});
	f.wait_for_blocked_writer(pid).await;
	tx.commit().await.unwrap();
	let replay = pending.join_next().await.unwrap().unwrap().unwrap();
	assert!(replay.reused);
	assert_eq!(replay.grant_id, winner.grant.id);
	assert_eq!(replay.document_id.unwrap(), winner.document_id.unwrap());
	assert_eq!(replay.virtual_path, winner.virtual_path);
	assert_eq!(replay.topic, winner.topic);

	for changed in [
		PromoteRequest {
			markdown: "Different text".into(),
			..request()
		},
		PromoteRequest {
			title: Some("Different title".into()),
			..request()
		},
		PromoteRequest {
			topic: Some("Different topic".into()),
			..request()
		},
	] {
		assert!(matches!(
			test_root(
				async |outside| promote(outside, &f.store, f.alice.clone(), thread, changed).await
			)
			.await,
			Err(Error::Conflict(_))
		));
	}
	let listed = test_root(async |outside| {
		list_grants(
			outside,
			&f.store,
			f.alice.clone(),
			ListGrantsQuery {
				thread_id: Some(thread),
				..Default::default()
			},
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(listed.grants.len(), if existing { 2 } else { 1 });
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	for key in [
		format!("origin:{}", replay.source_id),
		format!("promotion:{}", replay.grant_id),
	] {
		let versions = MemoryDocumentVersion::objects()
			.filter(MemoryDocumentVersion::field_tenant().eq(TENANT))
			.filter(MemoryDocumentVersion::field_idempotency_key().eq(key))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		assert_eq!(versions.len(), 1);
	}
	tx.commit().await.unwrap();
	test_root(async |outside| unshare(outside, &f.store, f.alice.clone(), replay.grant_id).await)
		.await
		.unwrap();
	assert!(matches!(
		test_root(
			async |outside| promote(outside, &f.store, f.alice.clone(), thread, request()).await
		)
		.await,
		Err(Error::Conflict(_))
	));
}

#[rstest]
#[tokio::test]
async fn promotion_preview_edit_independent_grants_and_deterministic_unshare(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, false).await;
	let Actor::Subject(alice_id) = &f.alice else {
		unreachable!()
	};
	let (thread, run, deliverable_id) = f.create_run("alice", alice_id.credential_id, true).await;

	// Preview on Deliverable shows summary candidate (never raw journal logs).
	let preview_resp = crate::database::test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromotionPreviewRequest {
				source: PromotionSource::Deliverable {
					message_id: deliverable_id,
				},
				target: PromotionTarget::default(),
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(preview_resp.promotable);
	assert_eq!(preview_resp.target_node.as_ref(), Some(&f.node_a));
	assert!(
		preview_resp
			.markdown
			.contains("Always pin migrations in CI.")
	);

	// Edit Markdown and promote the Run to Node A (default) and Node B independently.
	let promoted_a = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromoteRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::default(),
				title: Some("Migration hygiene".into()),
				markdown: "# Migration hygiene\n\nReviewed: always pin migration heads.".into(),
				topic: Some("migrations".into()),
				expected_source_revision: None,
				idempotency_key: Some("node-a-1".into()),
			},
		)
		.await
	})
	.await
	.unwrap();
	let promoted_b = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromoteRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::Node {
					node: Some(f.node_b.clone()),
				},
				title: Some("Migration hygiene".into()),
				markdown: "# Migration hygiene\n\nNode B reviewed copy.".into(),
				topic: Some("migrations".into()),
				expected_source_revision: Some(promoted_a.source_revision),
				idempotency_key: Some("node-b-1".into()),
			},
		)
		.await
	})
	.await
	.unwrap();

	assert_ne!(promoted_a.grant_id, promoted_b.grant_id);
	assert_eq!(promoted_a.source_id, promoted_b.source_id);
	assert_eq!(promoted_a.synthesis_status, "completed");
	assert_eq!(promoted_b.synthesis_status, "completed");

	// Re-sending the exact same idempotency_key reuses the existing active grant.
	let retry_a = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromoteRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::default(),
				title: Some("Migration hygiene".into()),
				markdown: "# Migration hygiene\n\nReviewed: always pin migration heads.".into(),
				topic: Some("migrations".into()),
				expected_source_revision: None,
				idempotency_key: Some("node-a-1".into()),
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(retry_a.reused);
	assert_eq!(retry_a.grant_id, promoted_a.grant_id);

	// Insert a secondary re-learned episode carrying grant_a provenance.
	let secondary_id = {
		let mut tx = f
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let mut doc = Address {
			tenant: TENANT,
			scope: &MemoryScope::Personal(PersonalOwner::Subject("other".into())),
			path: &DocumentPath::parse(&format!("episodes/{}.md", Uuid::new_v4())).unwrap(),
		}
		.row(DocumentKind::Episode, "secondary", "relearned from node A");
		doc.metadata = json!({"topic": "topics/secondary.md"}).into();
		MemoryDocument::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		MemoryDocumentVersion::objects()
			.insert_with_executor(
				&mut *tx,
				&version(
					&doc,
					Audit {
						editor_kind: "dreaming",
						reason: "secondary",
						idempotency_key: "secondary",
					},
				),
			)
			.await
			.unwrap();
		phase2::record(
			&mut tx,
			&doc,
			None,
			&[ProvenanceRef {
				source_id: promoted_a.source_id,
				source_revision: promoted_a.source_revision,
				grant_id: Some(promoted_a.grant_id),
			}]
			.into_iter()
			.collect(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		doc.id
	};

	// List active grants returns both node_a and node_b grants.
	let listed = test_root(async |outside| {
		list_grants(
			outside,
			&f.store,
			f.alice.clone(),
			ListGrantsQuery {
				thread_id: Some(thread),
				..Default::default()
			},
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(listed.grants.len(), 2);

	// Target Node topics exist before Unshare.
	assert!(
		f.active_topic_bodies(&MemoryScope::Node(f.node_a.clone()))
			.await
			.iter()
			.any(|b| b.contains("Reviewed: always pin migration heads."))
	);
	assert!(
		f.active_topic_bodies(&MemoryScope::Node(f.node_b.clone()))
			.await
			.iter()
			.any(|b| b.contains("Node B reviewed copy."))
	);

	// Deterministic Unshare of Node A grant revokes Node A + secondary episode,
	// while keeping Personal original and Node B completely intact!
	// A reader locks the source before the grant. While the Unshare waits for
	// the source it must not hold the grant, or the two would block each other.
	let mut reader = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let pid: i32 = crate::database::lock_order::scalar_one(
		reader.as_mut(),
		crate::database::lock_order::LockResource::MemorySources,
		vec![crate::database::lock_order::LockKey::Uuid(
			promoted_a.source_id,
		)],
		crate::database::lock_order::LockMode::Share,
		None,
		reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("pg_backend_pid()"))
			.from(reinhardt::query::Alias::new("memory_sources"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(promoted_a.source_id)),
			)
			.to_owned(),
	)
	.await
	.unwrap();
	let unsharing = {
		let (store, alice, grant) = (f.store.clone(), f.alice.clone(), promoted_a.grant_id);
		tokio::spawn(async move {
			test_root(async |outside| unshare(outside, &store, alice, grant).await).await
		})
	};
	f.wait_for_blocked_writer(pid).await;
	crate::database::lock_order::query_optional(
		reader.as_mut(),
		crate::database::lock_order::LockResource::MemorySharingGrants,
		vec![crate::database::lock_order::LockKey::Uuid(
			promoted_a.grant_id,
		)],
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::Alias::new("id"))
			.from(reinhardt::query::Alias::new("memory_sharing_grants"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(promoted_a.grant_id)),
			)
			.to_owned(),
		None,
	)
	.await
	.expect("the grant is free until the source is locked");
	reader.rollback().await.unwrap();
	let unshared = unsharing.await.unwrap().unwrap();
	assert_eq!(unshared.grant_id, promoted_a.grant_id);
	assert_eq!(unshared.rebuild_status, "completed");

	assert!(
		f.active_topic_bodies(&MemoryScope::Node(f.node_a.clone()))
			.await
			.is_empty()
	);
	assert!(
		f.active_topic_bodies(&MemoryScope::Node(f.node_b.clone()))
			.await
			.iter()
			.any(|b| b.contains("Node B reviewed copy."))
	);
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant(TENANT).unwrap())
		.await
		.unwrap();
	// Secondary episode carrying grant_a is revoked.
	assert!(matches!(
		fences::read_revision(&mut tx, TENANT, "other", secondary_id, 1, None).await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible
		))
	));
	// Original Personal episode (grant_id = None) stays intact and readable.
	let personal_doc = MemoryDocument::objects()
		.filter(MemoryDocument::field_tenant().eq(TENANT))
		.filter(MemoryDocument::field_scope_kind().eq("personal"))
		.filter(MemoryDocument::field_owner_id().eq(Some("alice".to_owned())))
		.filter(MemoryDocument::field_doc_kind().eq("episode"))
		.filter(MemoryDocument::field_revoked().eq(false))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(personal_doc.len(), 1);
	assert!(
		fences::read_revision(&mut tx, TENANT, "alice", personal_doc[0].id, 1, None)
			.await
			.is_ok()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn promotion_blocks_third_party_restricted_l0_and_all_read_deps_without_bypass(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, false).await;
	let Actor::Subject(alice_id) = &f.alice else {
		unreachable!()
	};

	// 1. Clean own Personal L0 memory read -> promotable via explicit opt-in.
	let (thread_ok, run_ok, _) = f.create_run("alice", alice_id.credential_id, true).await;
	let clean_source_id = Uuid::new_v4();
	let clean_doc_id = Uuid::new_v4();
	{
		let mut tx = f
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		MemorySource::objects()
			.insert_with_executor(
				&mut *tx,
				&MemorySource {
					id: clean_source_id,
					tenant: TENANT.into(),
					source_kind: "run".into(),
					source_key: clean_source_id.to_string(),
					source_revision: 1,
					scope_kind: "personal".into(),
					status: "complete".into(),
					revocation_kind: None,
					grant_id: None,
					do_not_relearn: false,
					fence_epoch: 0,
					canonical_source_key: None,
					effective_at: None,
					metadata: json!({
						"third_party_restricted": false,
						"owner_subject": "alice",
						"publishable": true
					})
					.into(),
				},
			)
			.await
			.unwrap();
		let mut doc = Address {
			tenant: TENANT,
			scope: &MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			path: &DocumentPath::parse("INDEX.md").unwrap(),
		}
		.row(DocumentKind::Index, "Index", "- [Clean](topics/clean.md)\n");
		doc.id = clean_doc_id;
		MemoryDocument::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		let prov = ProvenanceRef {
			source_id: clean_source_id,
			source_revision: 1,
			grant_id: None,
		};
		sqlx::query("INSERT INTO memory_document_reads(tenant,run_id,document_id,revision,scope,provenance) VALUES ($1,$2,$3,1,$4,$5)")
			.bind(TENANT)
			.bind(run_ok)
			.bind(clean_doc_id)
			.bind(json!(MemoryScope::Personal(PersonalOwner::Subject("alice".into()))))
			.bind(json!([prov]))
			.execute(f.driver())
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let promoted = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread_ok,
			PromoteRequest {
				source: PromotionSource::Run { run_id: run_ok },
				target: PromotionTarget::default(),
				title: Some("Own personal insight".into()),
				markdown: "Promoted from clean personal L0.".into(),
				topic: None,
				expected_source_revision: None,
				idempotency_key: None,
			},
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(promoted.synthesis_status, "completed");
	// Flattened provenance includes inherited clean Personal source tuple too.
	let prov_count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM memory_document_sources WHERE tenant=$1 AND document_id=$2",
	)
	.bind(TENANT)
	.bind(promoted.document_id.unwrap())
	.fetch_one(f.driver())
	.await
	.unwrap();
	assert_eq!(prov_count, 2);

	// 2. Personal L0 memory tainted by third_party_restricted source -> strictly blocked!
	let (thread_tainted, run_tainted, _) =
		f.create_run("alice", alice_id.credential_id, true).await;
	let restricted_src = Uuid::new_v4();
	let restricted_doc = Uuid::new_v4();
	sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,$2,'thread',$3,1,'personal','complete',false,0,$4)")
		.bind(restricted_src)
		.bind(TENANT)
		.bind(restricted_src.to_string())
		.bind(json!({
			"third_party_restricted": true,
			"thread_id": thread_tainted,
			// Alice may open the Thread it came from, so her Run stays visible.
			"restricted_threads": [thread_tainted],
		}))
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_documents(id,tenant,scope_kind,owner_kind,owner_id,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,$2,'personal','subject','alice','topics/hr.md','topic','HR','restricted','episode','unverified',1,false,'{}',now(),now())")
		.bind(restricted_doc)
		.bind(TENANT)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_reads(tenant,run_id,document_id,revision,scope,provenance) VALUES ($1,$2,$3,1,$4,$5)")
		.bind(TENANT)
		.bind(run_tainted)
		.bind(restricted_doc)
		.bind(json!(MemoryScope::Personal(PersonalOwner::Subject("alice".into()))))
		.bind(json!([ProvenanceRef { source_id: restricted_src, source_revision: 1, grant_id: None }]))
		.execute(f.driver())
		.await
		.unwrap();
	let blocked_preview = crate::database::test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread_tainted,
			PromotionPreviewRequest {
				source: PromotionSource::Run {
					run_id: run_tainted,
				},
				target: PromotionTarget::default(),
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(!blocked_preview.promotable);
	assert!(
		blocked_preview
			.blocked_reasons
			.contains(&PromotionBlockReason::MemoryDocumentRestricted)
	);
	let err = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread_tainted,
			PromoteRequest {
				source: PromotionSource::Run {
					run_id: run_tainted,
				},
				target: PromotionTarget::default(),
				title: Some("Bypass attempt".into()),
				markdown: "Should be blocked".into(),
				topic: None,
				expected_source_revision: None,
				idempotency_key: None,
			},
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(matches!(&err, Error::Invalid(s) if s.contains("memory_document_restricted")));

	// 3. Cross-Node / Node->Tenant L0 escalation blocked.
	let (thread_node_read, run_node_read, _) =
		f.create_run("alice", alice_id.credential_id, true).await;
	let node_doc = Uuid::new_v4();
	sqlx::query("INSERT INTO memory_documents(id,tenant,node,scope_kind,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,$2,$3,'node','topics/a.md','topic','A','node A','episode','unverified',1,false,'{}',now(),now())")
		.bind(node_doc)
		.bind(TENANT)
		.bind(f.node_a.as_str())
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_reads(tenant,run_id,document_id,revision,scope,provenance) VALUES ($1,$2,$3,1,$4,'[]')")
		.bind(TENANT)
		.bind(run_node_read)
		.bind(node_doc)
		.bind(json!(MemoryScope::Node(f.node_a.clone())))
		.execute(f.driver())
		.await
		.unwrap();
	let err_cross = crate::database::test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread_node_read,
			PromotionPreviewRequest {
				source: PromotionSource::Run {
					run_id: run_node_read,
				},
				target: PromotionTarget::Node {
					node: Some(f.node_b.clone()),
				},
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(!err_cross.promotable);
	assert!(
		err_cross
			.blocked_reasons
			.contains(&PromotionBlockReason::MemoryDocumentScopeExceedsTarget)
	);

	// 4. External invocation blocks direct promotion.
	let (thread_ext, run_ext, _) = f.create_run("alice", alice_id.credential_id, true).await;
	sqlx::query("INSERT INTO invocations(idempotency_key,tenant,run_id,tool,input,status,replay_safe,created_at,connection_id) VALUES ($1,$2,$3,'external_fetch','{}','COMPLETED',true,now(),$4)")
		.bind(format!("ext-{}", Uuid::new_v4()))
		.bind(TENANT)
		.bind(run_ext)
		.bind(Uuid::new_v4())
		.execute(f.driver())
		.await
		.unwrap();
	let ext_err = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f.store,
			f.alice.clone(),
			thread_ext,
			PromoteRequest {
				source: PromotionSource::Run { run_id: run_ext },
				target: PromotionTarget::default(),
				title: Some("Ext".into()),
				markdown: "Should fail".into(),
				topic: None,
				expected_source_revision: None,
				idempotency_key: None,
			},
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(matches!(&ext_err, Error::Invalid(s) if s.contains("external_call_dependency")));

	// 5. Cross-thread read blocks direct promotion.
	let (other_thread, _, other_msg) = f.create_run("alice", alice_id.credential_id, true).await;
	let (thread_ct, run_ct, _) = f.create_run("alice", alice_id.credential_id, true).await;
	sqlx::query("INSERT INTO authorization_run_reads(run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,$2,$3,'message',$4)")
		.bind(run_ct)
		.bind(TENANT)
		.bind(other_thread)
		.bind(other_msg)
		.execute(f.driver())
		.await
		.unwrap();
	assert!(
		f.blocks(thread_ct, run_ct)
			.await
			.contains(&PromotionBlockReason::CrossThreadRead)
	);

	// 6. Cross-node Drive read dependency blocks direct promotion into node_a.
	let (thread_drv, run_drv, _) = f.create_run("alice", alice_id.credential_id, true).await;
	let (drive_id, drive_ver): (Uuid, i64) = sqlx::query_as(
		"UPDATE drives SET head = head + 1 WHERE tenant=$1 AND node=$2 RETURNING id, head",
	)
	.bind(TENANT)
	.bind(f.node_b.as_str())
	.fetch_one(f.driver())
	.await
	.unwrap();
	let drive_version_id = Uuid::new_v4();
	let drive_entry_id = Uuid::new_v4();
	let drive_digest = "a".repeat(64);
	sqlx::query(
		"INSERT INTO core_blobs(tenant,digest,size,storage_generation) VALUES ($1,$2,10,1)",
	)
	.bind(TENANT)
	.bind(&drive_digest)
	.execute(f.driver())
	.await
	.unwrap();
	sqlx::query("INSERT INTO drive_versions(id,tenant,drive_id,version,author,created_at,change_count) VALUES ($1,$2,$3,$4,'alice',clock_timestamp(),1)")
		.bind(drive_version_id)
		.bind(TENANT)
		.bind(drive_id)
		.bind(drive_ver)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO drive_entries(id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed) VALUES ($1,$2,$3,'docs/other-node.md',$4,10,'text/markdown',$5,false)")
		.bind(drive_entry_id)
		.bind(TENANT)
		.bind(drive_id)
		.bind(&drive_digest)
		.bind(drive_ver)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO drive_run_reads(id,tenant,thread_id,run_id,entry_id) VALUES ($1,$2,$3,$4,$5)",
	)
	.bind(Uuid::new_v4())
	.bind(TENANT)
	.bind(thread_drv)
	.bind(run_drv)
	.bind(drive_entry_id)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(
		f.blocks(thread_drv, run_drv)
			.await
			.contains(&PromotionBlockReason::DriveReadDependency)
	);

	// 7. Non-COMPLETED Run is blocked.
	let (thread_fail, run_fail, _) = f.create_run("alice", alice_id.credential_id, false).await;
	let fail_preview = crate::database::test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread_fail,
			PromotionPreviewRequest {
				source: PromotionSource::Run { run_id: run_fail },
				target: PromotionTarget::default(),
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		fail_preview
			.blocked_reasons
			.contains(&PromotionBlockReason::NotCompleted)
	);
}

#[rstest]
#[tokio::test]
async fn promotion_enforces_multi_party_block_and_target_authorization(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, true).await;
	let Actor::Subject(alice_id) = &f.alice else {
		unreachable!()
	};
	let (thread, run, _) = f.create_run("alice", alice_id.credential_id, true).await;

	// Ordinary member cannot promote to Tenant scope.
	assert!(matches!(
		crate::database::test_root(async |outside| preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromotionPreviewRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::Tenant,
			},
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed
		))
	));

	// Multi-party thread (other holds thread.read) blocks direct promotion even for Node scope.
	let mp = crate::database::test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromotionPreviewRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::default(),
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(!mp.promotable);
	assert!(
		mp.blocked_reasons
			.contains(&PromotionBlockReason::SharedOrMultiPartyThread)
	);

	// Unrelated user cannot preview Alice's run.
	assert!(matches!(
		crate::database::test_root(async |outside| preview(
			outside,
			&f.store,
			f.other.clone(),
			thread,
			PromotionPreviewRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::default(),
			},
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}

#[rstest]
#[tokio::test]
async fn tenant_admin_can_promote_to_tenant_and_unshare(#[future] database: DatabaseFixture) {
	let f_clean = setup(database.await, false).await;
	let Actor::Subject(admin_id) = &f_clean.admin else {
		unreachable!()
	};
	let (admin_thread, admin_run, _) = f_clean
		.create_run("admin", admin_id.credential_id, true)
		.await;
	let tenant_promoted = crate::database::test_root(async |outside| {
		promote(
			outside,
			&f_clean.store,
			f_clean.admin.clone(),
			admin_thread,
			PromoteRequest {
				source: PromotionSource::Run { run_id: admin_run },
				target: PromotionTarget::Tenant,
				title: Some("Tenant convention".into()),
				markdown: "Always review diffs.".into(),
				topic: Some("reviews".into()),
				expected_source_revision: None,
				idempotency_key: None,
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(matches!(tenant_promoted.target, PromotionTarget::Tenant));
	// Unrelated user cannot unshare admin's grant.
	assert!(matches!(
		test_root(async |outside| unshare(
			outside,
			&f_clean.store,
			f_clean.other.clone(),
			tenant_promoted.grant_id
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed
		))
	));
	let res = test_root(async |outside| {
		unshare(
			outside,
			&f_clean.store,
			f_clean.admin.clone(),
			tenant_promoted.grant_id,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(res.rebuild_status, "completed");
}

/// ADR 0242: the Run that wrote a message or did a task passes its restrictions on
/// to a Run that read the result.
#[rstest]
#[case::message("message")]
#[case::task("task")]
#[tokio::test]
async fn promotion_follows_the_producer_of_a_message_and_a_task(
	#[case] kind: &str,
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, false).await;
	let Actor::Subject(alice) = &f.alice else {
		unreachable!()
	};
	let (_, producer, message) = f.create_run("alice", alice.credential_id, true).await;
	let (thread, reader, _) = f.create_run("alice", alice.credential_id, true).await;
	let resource = if kind == "task" {
		sqlx::query_scalar("SELECT task_id FROM task_executions WHERE id=$1")
			.bind(producer)
			.fetch_one(f.driver())
			.await
			.unwrap()
	} else {
		// The producer posted this one in the Thread of the reader.
		sqlx::query("INSERT INTO authorization_run_outputs(run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,$2,$3,'message',$4)")
			.bind(producer)
			.bind(TENANT)
			.bind(thread)
			.bind(message)
			.execute(f.driver())
			.await
			.unwrap();
		message
	};
	sqlx::query("INSERT INTO authorization_run_reads(run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,$2,$3,$4,$5)")
		.bind(reader)
		.bind(TENANT)
		.bind(thread)
		.bind(kind)
		.bind(resource)
		.execute(f.driver())
		.await
		.unwrap();
	assert_eq!(f.blocks(thread, reader).await, BTreeSet::new());
	sqlx::query("INSERT INTO invocations(idempotency_key,tenant,run_id,tool,input,status,replay_safe,created_at,connection_id) VALUES ($1,$2,$3,'external_fetch','{}','COMPLETED',true,now(),$4)")
		.bind(format!("ext-{}", Uuid::new_v4()))
		.bind(TENANT)
		.bind(producer)
		.bind(Uuid::new_v4())
		.execute(f.driver())
		.await
		.unwrap();
	assert!(
		f.blocks(thread, reader)
			.await
			.contains(&PromotionBlockReason::ExternalCallDependency)
	);
}

/// ADR 0242 (#1981): revoking `thread.read` on a Thread referenced by a
/// restricted Personal source blocks promotion preview and confirm even without
/// a recorded withdrawal fence, including for pre-retirement `memory_edit` rows
/// without `restricted_threads`.
#[rstest]
#[tokio::test]
async fn promotion_refuses_personal_memory_source_after_thread_read_revocation(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, false).await;
	let Actor::Subject(alice) = &f.alice else {
		unreachable!()
	};
	let (thread, run, _) = f.create_run("alice", alice.credential_id, true).await;
	let other_scope = TenancyScope::tenant(TENANT).unwrap();
	let Actor::Subject(other) = &f.other else {
		unreachable!()
	};
	let (restricted_thread, ..) = f.create_run("other", other.credential_id, true).await;

	// Seed a pre-retirement `memory_edit` Personal source with no `restricted_threads`
	// field and a delivered Personal document read by `run`.
	let source_id = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,$2,'memory_edit',$3,1,'personal','complete',false,0,$4)",
	)
	.bind(source_id)
	.bind(TENANT)
	.bind(source_id.to_string())
	.bind(json!({
		"run_id": Uuid::new_v4(),
		"thread_id": thread,
		"owner_subject": "alice",
		"publishable": false,
		"read_threads": [restricted_thread]
	}))
	.execute(f.driver())
	.await
	.unwrap();

	let doc_scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let doc_path = DocumentPath::parse("topics/personal-note.md").unwrap();
	let doc = Address {
		tenant: TENANT,
		scope: &doc_scope,
		path: &doc_path,
	}
	.row(DocumentKind::Topic, "Personal note", "Personal text");
	{
		let mut tx = f.store.pool.begin(&other_scope).await.unwrap();
		MemoryDocument::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let provenance = vec![ProvenanceRef {
		source_id,
		source_revision: 1,
		grant_id: None,
	}];
	sqlx::query(
		"INSERT INTO memory_document_reads(tenant,run_id,document_id,revision,scope,provenance) VALUES ($1,$2,$3,1,$4,$5)",
	)
	.bind(TENANT)
	.bind(run)
	.bind(doc.id)
	.bind(serde_json::to_value(&doc_scope).unwrap())
	.bind(serde_json::to_value(&provenance).unwrap())
	.execute(f.driver())
	.await
	.unwrap();

	// Alice cannot read `other`'s restricted Thread. A Run that rests on it is not
	// visible to her, so preview and promote refuse without saying why, even
	// without any withdrawal fence.
	let blocked = test_root(async |outside| {
		preview(
			outside,
			&f.store,
			f.alice.clone(),
			thread,
			PromotionPreviewRequest {
				source: PromotionSource::Run { run_id: run },
				target: PromotionTarget::default(),
			},
		)
		.await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(
			blocked,
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
		),
		"{blocked:?}"
	);

	assert!(
		test_root(async |outside| {
			promote(
				outside,
				&f.store,
				f.alice.clone(),
				thread,
				PromoteRequest {
					source: PromotionSource::Run { run_id: run },
					target: PromotionTarget::default(),
					title: Some("Should fail".into()),
					markdown: "# Should fail\n\nDenied.".into(),
					topic: Some("denied".into()),
					expected_source_revision: None,
					idempotency_key: Some("revoked-thread".into()),
				},
			)
			.await
		})
		.await
		.is_err()
	);
}
