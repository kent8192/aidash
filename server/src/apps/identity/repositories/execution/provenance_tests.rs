//! Source retention cannot turn a Federated descendant into Local authority.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::authorization::Snapshot;
use rstest::rstest;
use serde_json::json;

#[rstest]
#[case::pruned_execution("run")]
#[case::pruned_home("home")]
#[tokio::test]
async fn node_purge_pruned_source_keeps_descendant_admission_federated(
	#[future] database: DatabaseFixture,
	#[case] scenario: &str,
) {
	let database = database.await;
	let pool = database.pool().await;
	let driver = pool.fixture_driver();
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://origin-fixture").unwrap(),
	)
	.await
	.unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let document = json!({"tenant":"acme","subjects":{"reader":{"kind":"user"}}});
	sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ('acme',false,clock_timestamp(),'deployment_administrator')").execute(driver).await.unwrap();
	sqlx::query(
		"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',clock_timestamp())",
	)
	.bind(&node)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Default',true,clock_timestamp(),'deployment_administrator')").bind(&node).execute(driver).await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant,revision,document) VALUES ('acme',1,$1)",
	)
	.bind(&document)
	.execute(driver)
	.await
	.unwrap();
	let thread = Uuid::new_v4();
	let scratch = crate::apps::execution::test_database::fixture_scratch_space(
		driver, "acme", &node, "reader",
	)
	.await;
	let mut tx = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::Update,
		true,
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
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(thread),
					Expr::value("acme"),
					Expr::value(node.as_str()),
					Expr::value("Origin"),
					Expr::value(1_i64),
					Expr::value(scratch),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads (thread_id,tenant,owner_subject) VALUES ($1,'acme','reader')",
	)
	.bind(thread)
	.execute(driver)
	.await
	.unwrap();
	let sibling = aidash_domain::nodes::NodeName::derived("sibling").to_string();
	sqlx::query(
		"INSERT INTO node_names(name,tenant,created_at) VALUES ($1,'acme',clock_timestamp())",
	)
	.bind(&sibling)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("INSERT INTO nodes(name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Sibling',false,clock_timestamp(),'deployment_administrator')").bind(&sibling).execute(driver).await.unwrap();
	let sibling_thread = Uuid::new_v4();
	let sibling_scratch = crate::apps::execution::test_database::fixture_scratch_space(
		driver, "acme", &sibling, "reader",
	)
	.await;
	let mut tx = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(sibling_thread)],
		crate::database::lock_order::LockMode::Update,
		true,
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
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(sibling_thread),
					Expr::value("acme"),
					Expr::value(sibling.as_str()),
					Expr::value("Sibling"),
					Expr::value(1_i64),
					Expr::value(sibling_scratch),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads(thread_id,tenant,owner_subject) VALUES ($1,'acme','reader')",
	)
	.bind(sibling_thread)
	.execute(driver)
	.await
	.unwrap();
	let foreign_thread = Uuid::new_v4();
	let foreign_node = aidash_domain::nodes::NodeName::derived("other").to_string();
	sqlx::query("INSERT INTO tenants(name,personal,created_at,created_by_kind) VALUES ('other',false,clock_timestamp(),'deployment_administrator')").execute(driver).await.unwrap();
	sqlx::query(
		"INSERT INTO node_names(name,tenant,created_at) VALUES ($1,'other',clock_timestamp())",
	)
	.bind(&foreign_node)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("INSERT INTO nodes(name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'other','Other',true,clock_timestamp(),'deployment_administrator')").bind(&foreign_node).execute(driver).await.unwrap();
	let foreign_scratch = crate::apps::execution::test_database::fixture_scratch_space(
		driver,
		"other",
		&foreign_node,
		"reader",
	)
	.await;
	let mut tx = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(foreign_thread)],
		crate::database::lock_order::LockMode::Update,
		true,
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
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(foreign_thread),
					Expr::value("other"),
					Expr::value(foreign_node.as_str()),
					Expr::value("Other"),
					Expr::value(1_i64),
					Expr::value(foreign_scratch),
					Expr::value("reader"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query("INSERT INTO authorization_bundles(tenant,revision,document) VALUES ('other',1,'{\"tenant\":\"other\"}')").execute(driver).await.unwrap();
	sqlx::query(
		"INSERT INTO authorization_threads(thread_id,tenant,owner_subject) VALUES ($1,'other','reader')",
	)
	.bind(foreign_thread)
	.execute(driver)
	.await
	.unwrap();
	let credential = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,'acme','reader',$2,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')").bind(credential).bind(vec![1u8;32]).execute(driver).await.unwrap();
	let parent = Uuid::new_v4();
	let child = Uuid::new_v4();
	let source = Uuid::new_v4();
	for task in crate::database::lock_order::SortedIds::new([parent, child])
		.iter()
		.copied()
	{
		let mut tx = pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			true,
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
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(task),
						Expr::value("acme"),
						Expr::value(if task == child {
							sibling_thread
						} else {
							thread
						}),
						Expr::value("Origin"),
						Expr::value("Origin"),
						Expr::value("COMPLETED"),
						Expr::value(1_i64),
						Expr::value("reader"),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut tx = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(source)],
		crate::database::lock_order::LockMode::Update,
		true,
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
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(source),
					Expr::value("acme"),
					Expr::value(parent),
					Expr::value(thread),
					Expr::value(sibling.as_str()),
					Expr::value("aidash://origin-fixture"),
					Expr::value("fixture"),
					Expr::value("1.0.0"),
					Expr::value("COMPLETED"),
					Expr::value(pending),
					Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let grant_record = ExecutionGrant {
		run_id: source,
		task_id: parent,
		thread_id: thread,
		tenant: "acme".into(),
		credential_id: credential,
		root_subject: "reader".into(),
		subject_chain: vec!["reader".into(), "fixture-agent".into()],
	};
	let mut tx = pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	for invalid in [
		ExecutionGrant {
			thread_id: sibling_thread,
			..grant_record.clone()
		},
		ExecutionGrant {
			tenant: "other".into(),
			..grant_record.clone()
		},
	] {
		let mut rejected = pool
			.begin(&TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap();
		assert!(matches!(
			crate::apps::identity::repositories::admission::persist_grant_in(
				&mut *rejected,
				&invalid
			)
			.await,
			Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		));
		rejected.rollback().await.unwrap();
	}
	// Broad fixture scope proves explicit source Tenant filtering, not just RLS.
	let mut broad = pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	for absent_or_foreign in [Uuid::new_v4(), foreign_thread] {
		assert!(matches!(
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				&mut *broad,
				source,
				absent_or_foreign,
				&[("task".into(), parent)]
			)
			.await,
			Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		));
	}
	broad.rollback().await.unwrap();
	crate::apps::identity::repositories::admission::persist_grant_in(&mut *tx, &grant_record)
		.await
		.unwrap();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		source,
		thread,
		&[("task".into(), parent)],
	)
	.await
	.unwrap();
	store
		.record_output_in_to(
			&mut tx,
			Some(source),
			thread,
			"task",
			parent,
			aidash_domain::provenance::Audience::Thread(thread),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(parent).bind(thread).bind(node).bind(credential).execute(driver).await.unwrap();
	sqlx::query("INSERT INTO authorization_remote_outputs (grant_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,'acme',$2,'task',$3)").bind(grant).bind(thread).bind(parent).execute(driver).await.unwrap();
	// The child is created by the source Run after its parent arrived from
	// another Node: the origin records the chain as Federated, as
	// `insert_origin` does.
	let mut federated_source = String::new();
	for (index, part) in FEDERATED_SOURCE.split('?').enumerate() {
		federated_source.push_str(part);
		if index < 4 {
			federated_source.push_str(if index % 2 == 0 { "$2" } else { "'acme'" });
		}
	}
	sqlx::query(&format!("INSERT INTO authorization_task_origins (task_id,tenant,source_run_id,root_subject,subject_chain,federated) VALUES ($1,'acme',$2,'reader',ARRAY['reader','fixture-agent'],{federated_source})")).bind(child).bind(source).execute(driver).await.unwrap();
	let recorded: bool =
		sqlx::query_scalar("SELECT federated FROM authorization_task_origins WHERE task_id=$1")
			.bind(child)
			.fetch_one(driver)
			.await
			.unwrap();
	assert!(recorded, "the origin records the Federated chain");
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: credential,
		tenant: "acme".into(),
		subject: "reader".into(),
	};
	for pruned in [false, true] {
		if pruned {
			if scenario == "run" {
				sqlx::query("DELETE FROM authorization_run_outputs WHERE run_id=$1")
					.bind(source)
					.execute(driver)
					.await
					.unwrap();
				sqlx::query("DELETE FROM authorization_run_reads WHERE run_id=$1")
					.bind(source)
					.execute(driver)
					.await
					.unwrap();
				sqlx::query("DELETE FROM authorization_execution WHERE run_id=$1")
					.bind(source)
					.execute(driver)
					.await
					.unwrap();
				let mut tx = pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				crate::database::lock_order::execute_delete_for(
					tx.as_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(source)],
					true,
					|delete| {
						delete.and_where(Expr::col("id").eq(Expr::value(source)));
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			} else {
				sqlx::query("DELETE FROM authorization_remote_outputs WHERE grant_id=$1")
					.bind(grant)
					.execute(driver)
					.await
					.unwrap();
				sqlx::query("DELETE FROM authorization_remote_grants WHERE id=$1")
					.bind(grant)
					.execute(driver)
					.await
					.unwrap();
				let mut tx = pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				crate::database::lock_order::execute_delete_for(
					tx.as_mut(),
					crate::database::lock_order::LockResource::Tasks,
					vec![crate::database::lock_order::LockKey::Uuid(parent)],
					true,
					|delete| {
						delete.and_where(Expr::col("id").eq(Expr::value(parent)));
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
				sqlx::query("DELETE FROM authorization_threads WHERE thread_id=$1")
					.bind(thread)
					.execute(driver)
					.await
					.unwrap();
				let mut tx = pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				crate::database::lock_order::execute_delete_for(
					tx.as_mut(),
					crate::database::lock_order::LockResource::Threads,
					vec![crate::database::lock_order::LockKey::Uuid(thread)],
					true,
					|delete| {
						delete.and_where(Expr::col("id").eq(Expr::value(thread)));
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
				let retained:i64=sqlx::query_scalar("SELECT count(*) FROM authorization_execution e JOIN authorization_run_reads r USING (run_id) WHERE run_id=$1 AND e.task_id=$2 AND r.resource_id=$2").bind(source).bind(parent).fetch_one(driver).await.unwrap();
				assert_eq!(
					retained, 1,
					"Run-owned authority and read provenance outlive Home"
				);
			}
		}
		let tx = pool
			.begin(&TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap();
		let mut access = Access::from_transaction(
			tx,
			&pool,
			"aidash://origin-fixture",
			None,
			&identity,
			Snapshot {
				revision: 1,
				bundle: serde_json::from_value(document.clone()).unwrap(),
			},
		);
		if pruned && scenario == "home" {
			assert!(
				store
					.record_output_in_to(
						&mut access.tx,
						Some(source),
						thread,
						"task",
						parent,
						aidash_domain::provenance::Audience::Thread(thread),
					)
					.await
					.is_err(),
				"store output writer also rejects missing live source"
			);
			assert!(
				access.thread(thread).await.is_err(),
				"missing Home still denies current authority"
			);
			assert!(
				crate::apps::identity::models::AuthorizationRunRead::record_sources(
					&mut *access.tx,
					source,
					thread,
					&[("task".into(), parent)]
				)
				.await
				.is_err(),
				"history is not live Thread existence"
			);
		}
		let federated = GrantScope {
			access: &mut access,
		}
		.federated_origin(child)
		.await
		.unwrap();
		access.finish(Ok(())).await.unwrap();
		assert!(
			federated,
			"source pruned={pruned} must retain Remote admission restrictions"
		);
	}
	let retained: (Uuid,String,Vec<String>) = sqlx::query_as("SELECT source_run_id,root_subject,subject_chain FROM authorization_task_origins WHERE task_id=$1").bind(child).fetch_one(driver).await.unwrap();
	assert_eq!(
		retained,
		(
			source,
			"reader".into(),
			vec!["reader".into(), "fixture-agent".into()]
		)
	);
}
