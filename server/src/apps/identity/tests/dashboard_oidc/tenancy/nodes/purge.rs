//! Node purge's primary ownership and physical-erasure boundary (ADR 0083).
use super::*;
use aidash_server::apps::identity::services::node_purge;
use aidash_server::capabilities::services::core::{Profile, Runtime};

fn fixture_bytes(file: Uuid) -> Vec<u8> {
	file.as_bytes()[..4].to_vec()
}
fn blob_path(root: &std::path::Path, tenant: &str, file: Uuid) -> std::path::PathBuf {
	let digest = aidash_server::capabilities::objects::digest(&fixture_bytes(file));
	root.join("tenants")
		.join(aidash_server::capabilities::objects::digest(
			tenant.as_bytes(),
		))
		.join("sha256-g")
		.join(&digest[..2])
		.join(&digest[2..4])
		.join(digest)
		.join("g1")
}
async fn seed_blob(d: &Deployment, tenant: &str, file: Uuid) {
	let bytes = fixture_bytes(file);
	let digest = aidash_server::capabilities::objects::digest(&bytes);
	sqlx::query(
		"INSERT INTO core_blobs (tenant,digest,size,storage_generation) VALUES ($1,$2,4,1)",
	)
	.bind(tenant)
	.bind(digest)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let path = blob_path(&d.federation.store.capabilities.0.storage, tenant, file);
	tokio::fs::create_dir_all(path.parent().unwrap())
		.await
		.unwrap();
	tokio::fs::write(path, bytes).await.unwrap();
}

/// The worker owns cleanup, so its fixture records an already committed deletion
/// directly. Lifecycle HTTP transitions have their own primary tests.
async fn request_purge(d: &Deployment, tenant: &str, node: &str) -> Uuid {
	let id = Uuid::new_v4();
	sqlx::query("INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,purge_step,purge_failures) VALUES ($1,$2,$3,clock_timestamp(),'deployment_administrator',clock_timestamp()+interval '30 days',$4,0)")
		.bind(id).bind(tenant).bind(node).bind(aidash_domain::nodes::deletion::PurgeStep::FIRST.as_str())
		.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	id
}

async fn object(d: &Deployment, tenant: &str, thread: Uuid, file: Uuid) {
	let area = Uuid::new_v4();
	sqlx::query("INSERT INTO core_execution_scopes (id,tenant,home_node,agent_id,owner,thread_id) VALUES ($1,$2,'fixture-home','agent','owner',$3)")
		.bind(area).bind(tenant).bind(thread)
		.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	seed_blob(d, tenant, file).await;
	sqlx::query(
		"INSERT INTO core_objects (id,tenant,area_id,kind,digest,size) VALUES ($1,$2,$3,'working',$4,4)",
	)
	.bind(file)
	.bind(tenant)
	.bind(area)
	.bind(aidash_server::capabilities::objects::digest(
		&fixture_bytes(file),
	))
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	sqlx::query("INSERT INTO core_quotas (tenant,used_bytes) VALUES ($1,4) ON CONFLICT (tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+4")
		.bind(tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
}

async fn subjects(
	d: &Deployment,
	tenant: &str,
	target: &str,
	sibling: &str,
) -> (Uuid, Uuid, String) {
	let path = format!("/api/authorization/{tenant}");
	let (status, snapshot) = d
		.as_deployment_administrator("GET", &path, Value::Null)
		.await;
	assert_eq!(status, 200, "{snapshot}");
	let mut bundle = snapshot["bundle"].clone();
	let user = bundle["subjects"]
		.as_object()
		.unwrap()
		.iter()
		.find(|(_, s)| s["kind"] == "user")
		.unwrap()
		.0
		.clone();
	for (subject, node) in [("purge-target", target), ("purge-sibling", sibling)] {
		bundle["subjects"][subject] = json!({"kind":"service","node":node,"groups":["members"]});
	}
	let (status, response) = d
		.as_deployment_administrator(
			"POST",
			&path,
			json!({"expected_revision":snapshot["revision"],"bundle":bundle}),
		)
		.await;
	assert_eq!(status, 200, "{response}");
	let mut ids = Vec::new();
	for subject in ["purge-target", "purge-sibling"] {
		// The host issues them: a Deployment Administrator has no Tenant
		// credential authority (#484).
		let response = common::issued_credential(&d.federation.store, tenant, subject).await;
		ids.push(Uuid::parse_str(response["credential"]["id"].as_str().unwrap()).unwrap());
	}
	(ids[0], ids[1], user)
}
async fn provisional(d: &Deployment, tenant: &str, owner: &str) -> Uuid {
	let file = Uuid::new_v4();
	let record = Uuid::new_v4();
	seed_blob(d, tenant, file).await;
	let digest = aidash_server::capabilities::objects::digest(&fixture_bytes(file));
	sqlx::query(
		"INSERT INTO core_objects (id,tenant,kind,digest,size) VALUES ($1,$2,'reference_original',$3,4)",
	)
	.bind(file)
	.bind(tenant)
	.bind(&digest)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let descriptor = json!({"file_id":file,"path":"original","digest":digest,"size":4,"media_type":"text/plain","scope":"references","provenance":{"kind":"reference","reference_id":record}});
	sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,revision,data) VALUES ($1,$2,$3,'reference','ready',1,$4)").bind(record).bind(tenant).bind(owner).bind(json!({"original":descriptor,"chunks":[]})).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO core_quotas (tenant,used_bytes) VALUES ($1,4) ON CONFLICT (tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+4").bind(tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();

	file
}
async fn shared_secrets(d: &Deployment, tenant: &str) -> (Uuid, Uuid) {
	let provider = Uuid::now_v7();
	let secret = Uuid::now_v7();
	sqlx::query("INSERT INTO provider_credentials (id,tenant,provider,base_url,secret_resource,pinned_version,fingerprint,last4,key_origin,state,created_at,revision) VALUES ($1,$2,'openrouter','https://openrouter.ai/api/v1','fixture-provider-resource','fixture-provider-resource/versions/1','0123456789abcdef','1234','authorization','active',clock_timestamp(),1)").bind(provider).bind(tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO tenant_secrets (id,tenant,name,hosts,secret_resource,pinned_version,fingerprint,last4,state,created_at,updated_at,revision) VALUES ($1,$2,'shared',ARRAY['example.com'],'aidash-store/tenant-secrets/'||$1::text,'aidash-store/tenant-secrets/'||$1::text||'/versions/1','0123456789abcdef','1234','active',clock_timestamp(),clock_timestamp(),1)").bind(secret).bind(tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	(provider, secret)
}

#[rstest::rstest]
#[tokio::test]
async fn node_purge_erases_owned_files_and_rows_and_preserves_sibling_and_tenant_shared_state(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// A misplaced Tenant selector would erase the sibling; a missing Tenant
	// scope would erase the foreign fixture. Files prove cleanup is physical.
	let mut d = Deployment::new(
		runtime,
		TenancyRules {
			nodes_per_tenant: 2,
			..open_rules()
		},
	)
	.await;
	let storage = tempfile::tempdir().unwrap();
	d.federation.store.capabilities = Runtime::new(Profile {
		storage: storage.path().to_owned(),
		..Profile::default()
	})
	.unwrap();
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let sibling = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, target) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let target = target["name"].as_str().unwrap().to_owned();
	let (foreign_tenant, foreign_context) = d.node_tenant(&bob, "Other").await;
	let foreign = d.nodes_of(&bob, &foreign_context, &foreign_tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let mut work = Vec::new();
	for (person, context, tenant, node) in [
		(&alice, &context, &tenant, &target),
		(&alice, &context, &tenant, &sibling),
		(&bob, &foreign_context, &foreign_tenant, &foreign),
	] {
		let (status, opened) = d.thread_on(person, context, Some(node)).await;
		assert_eq!(status, 200, "{opened}");
		let thread = Uuid::parse_str(opened["id"].as_str().unwrap()).unwrap();
		let root = Uuid::parse_str(opened["task"]["id"].as_str().unwrap()).unwrap();
		let file = Uuid::new_v4();
		object(&d, tenant, thread, file).await;
		work.push((thread, file, root));
	}
	let (target_credential, sibling_credential, user) =
		subjects(&d, &tenant, &target, &sibling).await;
	let (provider, secret) = shared_secrets(&d, &tenant).await;
	let (target_run, sibling_run, sibling_operation, target_operation, descendant) =
		cross_node_execution_evidence(
			&d,
			&tenant,
			CrossNodeOwner {
				node: &target,
				thread: work[0].0,
				credential: target_credential,
			},
			CrossNodeOwner {
				node: &sibling,
				thread: work[1].0,
				credential: sibling_credential,
			},
		)
		.await;
	// Observation bodies follow the executing Run, including
	// when its Thread belongs to the other Node. Tenant settings survive.
	use reinhardt::db::orm::execution::convert_values;
	let mut tx = d
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant(&tenant).unwrap())
		.await
		.unwrap();
	for (run, thread, credential) in [
		(target_run, work[1].0, target_credential),
		(sibling_run, work[0].0, sibling_credential),
	] {
		let rows: [(&str, Vec<&str>, Vec<reinhardt::query::Value>); 3] = [
			(
				"approval_observations",
				vec![
					"id",
					"tenant",
					"approval",
					"approval_type",
					"run_id",
					"thread_id",
					"credential_id",
					"subject",
					"frame",
					"settlement",
					"lease_revision",
					"created_at",
				],
				vec![
					run.into(),
					tenant.clone().into(),
					run.into(),
					"capability".into(),
					run.into(),
					thread.into(),
					credential.into(),
					"fixture".into(),
					json!({"body":"private observation"}).into(),
					"human_allow".into(),
					0i64.into(),
					chrono::Utc::now().into(),
				],
			),
			(
				"approval_observation_attempts",
				vec![
					"id",
					"tenant",
					"observation",
					"decision",
					"record",
					"status",
					"created_at",
				],
				vec![
					run.into(),
					tenant.clone().into(),
					run.into(),
					run.into(),
					json!({"body":"private attempt"}).into(),
					"completed".into(),
					chrono::Utc::now().into(),
				],
			),
			(
				"approval_observation_population",
				vec![
					"approval",
					"tenant",
					"approval_type",
					"kind",
					"run_id",
					"settlement",
					"created_at",
				],
				vec![
					run.into(),
					tenant.clone().into(),
					"capability".into(),
					"tool".into(),
					run.into(),
					"human_allow".into(),
					chrono::Utc::now().into(),
				],
			),
		];
		for (table, columns, values) in rows {
			let (sql, values) = Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.into_iter().map(Alias::new))
				.values_panic(values)
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await.unwrap();
		}
	}
	let (sql, values) = Query::insert()
		.into_table(Alias::new("approval_observer_settings"))
		.columns(["tenant", "revision", "settings", "updated_at"].map(Alias::new))
		.values_panic::<_, reinhardt::query::Value>([
			tenant.clone().into(),
			1i64.into(),
			json!({"enabled":false}).into(),
			chrono::Utc::now().into(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	tx.commit().await.unwrap();

	// A present sibling Thread outranks a target Subject on an area.
	sqlx::query("UPDATE core_execution_scopes SET owner='purge-target' WHERE tenant=$1")
		.bind(&tenant)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let owned_orphan = Uuid::new_v4();
	object(&d, &tenant, Uuid::new_v4(), owned_orphan).await;
	sqlx::query("UPDATE core_execution_scopes SET owner='purge-target' WHERE tenant=$1 AND thread_id NOT IN (SELECT id FROM threads WHERE tenant=$1)").bind(&tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let user_orphan = Uuid::new_v4();
	object(&d, &tenant, Uuid::new_v4(), user_orphan).await;
	sqlx::query(
		"UPDATE core_execution_scopes SET owner=$2 WHERE id=(SELECT area_id FROM core_objects WHERE id=$1)",
	)
	.bind(user_orphan)
	.bind(&user)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let owned_provisional = provisional(&d, &tenant, "purge-target").await;
	let shared_provisional = provisional(&d, &tenant, &user).await;
	// Task dependencies are maintained by a statement trigger and must disappear
	// through the owned Tasks' cascade, never direct worker DML.
	let mut first = None;
	for title in ["first", "dependent"] {
		let input = match first {
			None => json!({"title":title,"description":"owned","parent_id":work[0].2}),
			Some(id) => {
				json!({"title":title,"description":"owned","parent_id":work[0].2,"dependencies":[id]})
			}
		};
		let (status, task) = d
			.as_person(
				&alice,
				"POST",
				&format!("/api/threads/{}/tasks", work[0].0),
				Some(&context),
				input,
			)
			.await;
		assert_eq!(status, 200, "{task}");
		first = Some(task["id"].clone());
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM task_dependencies WHERE tenant='{tenant}'"
		))
		.await,
		1
	);
	let parent = Uuid::parse_str(first.as_ref().unwrap().as_str().unwrap()).unwrap();
	let (status, child) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/threads/{}/tasks", work[0].0),
			Some(&context),
			json!({"title":"child","description":"child A of B","parent_id":parent}),
		)
		.await;
	assert_eq!(status, 200, "{child}");
	let child = Uuid::parse_str(child["id"].as_str().unwrap()).unwrap();
	// Valid under the real parent/dependency writer guards: B owns child A,
	// while B depends on A. The purge must use parent maintenance, not safe-stall.
	let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(parent)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("dependencies"),
					reinhardt::query::Expr::cust_with_values(
						"ARRAY[?::uuid]",
						[reinhardt::query::Expr::value(child)],
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(parent)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	assert_eq!(
		node_purge::retained_storage_bytes(&d.federation.store, &tenant, &target)
			.await
			.unwrap(),
		12
	);
	assert_eq!(
		node_purge::retained_storage_bytes(&d.federation.store, &tenant, &sibling)
			.await
			.unwrap(),
		4
	);
	let management_path = format!("/api/tenants/{tenant}/nodes?include_deleted=true&limit=2");
	let (status, management) = d
		.as_deployment_administrator("GET", &management_path, Value::Null)
		.await;
	assert_eq!(status, 200, "{management}");
	assert_eq!(
		management
			.as_array()
			.unwrap()
			.iter()
			.find(|n| n["name"] == target)
			.unwrap()["retained_storage_bytes"],
		12
	);
	let (status, ordinary) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/nodes"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{ordinary}");
	assert!(
		ordinary
			.as_array()
			.unwrap()
			.iter()
			.all(|n| n["retained_storage_bytes"].is_null())
	);
	let (sibling_journal, source_entry, source_unit) = sibling_reads(
		&d,
		(&alice, &context),
		&tenant,
		work[0].0,
		work[1].0,
		&sibling,
		sibling_credential,
	)
	.await;
	// Separate Entry-only grant: Unit invalidation must not mask leaked text.
	let entry_grant = Uuid::new_v4();
	let entry_journal = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants(id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) SELECT $1,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic FROM authorization_remote_grants WHERE id=(SELECT grant_id FROM semantic_remote_operations WHERE id=$2)").bind(entry_grant).bind(sibling_journal).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO semantic_remote_operations(id,tenant,home_node,grant_id,admission_id,digest,binding,state,receipt) SELECT $1,tenant,home_node,$2,$3,'entry-digest','{}','READY','{\"result\":{\"matches\":[{\"text\":\"target source\"}]}}' FROM semantic_remote_operations WHERE id=$4").bind(entry_journal).bind(entry_grant).bind(sibling_run).bind(sibling_journal).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO semantic_remote_reads(grant_id,tenant,admission_id,entry_id,revision,content_digest) VALUES ($1,$2,$3,$4,1,'fixture')").bind(entry_grant).bind(&tenant).bind(sibling_run).bind(source_entry).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO semantic_remote_receipts(operation_id,tenant,run_id,digest,receipt) VALUES ($1,$2,$3,'entry-digest','{\"result\":{\"matches\":[{\"text\":\"target source\"}]}}')").bind(entry_journal).bind(&tenant).bind(sibling_run).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	// Same-Tenant inconsistent incidental metadata is representable in existing
	// data. Ordinary append(thread) derives the Thread's own Node; this
	// robustness control must not be mistaken for that normal writer path.
	let sibling_event = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO events(id,tenant,node,thread_id,kind,data) VALUES ($1,$2,$3,$4,'fixture.thread',$5)",
	)
	.bind(sibling_event)
	.bind(&tenant)
	.bind(&target)
	.bind(work[1].0)
	.bind(json!({"content":"sibling Event body"}))
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	for node in [&target, &sibling] {
		sqlx::query("INSERT INTO authorization_catalog (tenant,node,entry_id,entry_version,enabled,revision) SELECT tenant,$2,id,version,true,1 FROM registry WHERE tenant=$1 ORDER BY id,version LIMIT 1").bind(&tenant).bind(node).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		sqlx::query("INSERT INTO authorization_catalog_history (tenant,node,entry_id,entry_version,enabled,revision,actor) SELECT tenant,node,entry_id,entry_version,enabled,revision,'fixture' FROM authorization_catalog WHERE tenant=$1 AND node=$2").bind(&tenant).bind(node).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	}
	let prior_cycle = Uuid::new_v4();
	sqlx::query("INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,restored_at,restored_by_kind,purge_failures) VALUES ($1,$2,$3,clock_timestamp()-interval '40 days','deployment_administrator',clock_timestamp()-interval '10 days',clock_timestamp()-interval '20 days','deployment_administrator',0)").bind(prior_cycle).bind(&tenant).bind(&target).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let shared_before = d
		.count(&format!(
			"SELECT count(*) FROM registry WHERE tenant='{tenant}'"
		))
		.await;
	assert!(shared_before > 0);
	// The initial default Node has only Tenant-creation history. Produce an
	// actual separable sibling management event before testing its retention.
	let (status, relabeled) = d
		.as_person(
			&alice,
			"PATCH",
			&format!("/api/tenants/{tenant}/nodes/{sibling}"),
			Some(&context),
			json!({"label":"Retained sibling"}),
		)
		.await;
	assert_eq!(status, 200, "{relabeled}");
	let sibling_audit: Uuid = sqlx::query_scalar("SELECT id FROM dashboard_administration_history WHERE tenant=$1 AND node=$2 AND action='node.update'")
		.bind(&tenant).bind(&sibling).fetch_one(d.federation.store.pool.fixture_driver()).await.unwrap();
	let revisions_before = d
		.count(&format!(
			"SELECT count(*) FROM authorization_revisions WHERE tenant='{tenant}'"
		))
		.await;
	// Node Instructions go with their Node; the sibling's and the Tenant's stay (#1010).
	for path in [
		format!("/api/tenants/{tenant}/nodes/{target}/instructions"),
		format!("/api/tenants/{tenant}/nodes/{sibling}/instructions"),
		format!("/api/tenants/{tenant}/instructions"),
	] {
		let (status, saved) = d
			.as_person(
				&alice,
				"PUT",
				&path,
				Some(&context),
				serde_json::json!({"text":"Keep records.","expected_revision":0}),
			)
			.await;
		assert_eq!(status, 200, "{path}: {saved}");
	}
	// A standalone Model Call has no Run through which to select its Usage Record.
	let pool = d.federation.store.pool.fixture_driver();
	let standalone_calls = [Uuid::new_v4(), Uuid::new_v4()];
	for (node, call) in [
		(&target, standalone_calls[0]),
		(&sibling, standalone_calls[1]),
	] {
		sqlx::query(
			"INSERT INTO model_calls
			 (id, tenant, node, purpose, model_id, model_version, request_digest, started_at)
			 VALUES ($1, $2, $3, 'workbench_test', 'fixture', '1', $4, now())",
		)
		.bind(call)
		.bind(&tenant)
		.bind(node)
		.bind(format!("sha256:{}", "0".repeat(64)))
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO inference_usage
			 (attempt_id, tenant, lease_token, response_epoch, model_id, model_version,
			  projection_version, harness_contract, estimator, estimator_version,
			  estimated_tokens, estimate_confidence, purpose, outcome, model_call_id)
			 VALUES ($1, $2, $1, 0, 'fixture', '1', 3, 5, 'bytes', 1, 32,
			  'conservative', 'auxiliary', 'dispatched', $3)",
		)
		.bind(Uuid::new_v4())
		.bind(&tenant)
		.bind(call)
		.execute(pool)
		.await
		.unwrap();
	}
	let deletion = request_purge(&d, &tenant, &target).await;
	let shared_audit = Uuid::new_v4();
	sqlx::query("INSERT INTO dashboard_administration_history (id,occurred_at,action,tenant,subject,node,actor_kind) VALUES ($1,clock_timestamp(),'fixture.shared',$2,$3,NULL,'deployment_administrator')").bind(shared_audit).bind(&tenant).bind(&target).execute(d.federation.store.pool.fixture_driver()).await.unwrap();

	// A pending durable job fences files even when its retry is in the future.
	// The producer's binding/dispatcher has its own real owner coverage.
	let job = format!("{deletion}:task:{parent}");
	sqlx::query("INSERT INTO node_cancellation_jobs(id,deletion_id,tenant,node,kind,work_id,binding,retry_at) VALUES ($1,$2,$3,$4,'task',$5,'{}',clock_timestamp()+interval '1 day')")
        .bind(&job).bind(deletion).bind(&tenant).bind(&target).bind(parent)
        .execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let claimed = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let error =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::run_step(
				outside,
				&d.federation.store,
				&claimed,
				aidash_domain::nodes::deletion::PurgeStep::FIRST,
			)
			.await
		}))
		.await
		.unwrap_err();
	assert!(
		matches!(error,aidash_server::Error::Conflict(ref reason) if reason.contains("durable cancellation settlement"))
	);
	assert!(blob_path(storage.path(), &tenant, work[0].1).exists());
	sqlx::query("DELETE FROM node_cancellation_jobs WHERE id=$1 AND tenant=$2 AND node=$3")
		.bind(job)
		.bind(&tenant)
		.bind(&target)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	// A real unlink error must preserve row anchors and record a resumable step.
	let path = blob_path(storage.path(), &tenant, work[0].1);
	tokio::fs::remove_file(&path).await.unwrap();
	tokio::fs::create_dir(&path).await.unwrap();
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::purge_node(outside, &d.federation.store, claimed).await
		}),)
		.await
		.is_err()
	);

	assert_eq!(d.count(&format!("SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purge_step='capability_objects' AND purge_failures=1 AND purge_lease IS NULL AND purge_after>clock_timestamp()+interval '29 days'")).await,1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM threads WHERE id='{}'",
			work[0].0
		))
		.await,
		1
	);
	tokio::fs::remove_dir(&path).await.unwrap();
	tokio::fs::write(&path, fixture_bytes(work[0].1))
		.await
		.unwrap();

	for claimed in node_purge::claim(&d.federation.store).await.unwrap() {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::purge_node(outside, &d.federation.store, claimed).await
		}))
		.await
		.unwrap();
	}

	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM threads WHERE id='{}'",
			work[0].0
		))
		.await,
		0
	);
	assert!(!blob_path(storage.path(), &tenant, work[0].1).exists());
	for (index, (thread, file, _)) in work[1..].iter().enumerate() {
		assert_eq!(
			d.count(&format!("SELECT count(*) FROM threads WHERE id='{thread}'"))
				.await,
			1
		);
		assert_eq!(
			tokio::fs::read(blob_path(
				storage.path(),
				if index == 0 { &tenant } else { &foreign_tenant },
				*file
			))
			.await
			.unwrap(),
			fixture_bytes(*file)
		);
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM registry WHERE tenant='{tenant}'"
		))
		.await,
		shared_before
	);
	assert!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_revisions WHERE tenant='{tenant}'"
		))
		.await >= revisions_before
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_names WHERE name='{target}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!("SELECT count(*) FROM nodes WHERE name='{target}'"))
			.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purged_at IS NOT NULL AND purge_step IS NULL")).await,1);
	for (call, expected) in [(standalone_calls[0], 0), (standalone_calls[1], 1)] {
		for (table, key) in [("model_calls", "id"), ("inference_usage", "model_call_id")] {
			assert_eq!(
				d.count(&format!(
					"SELECT count(*) FROM {table} WHERE {key}='{call}'"
				))
				.await,
				expected,
				"{table} for standalone Model Call {call}"
			);
		}
	}
	for (node, expected) in [(&target, 0), (&sibling, 1)] {
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM node_instructions WHERE tenant='{tenant}' AND node='{node}'"
			))
			.await,
			expected,
			"{node}"
		);
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM tenant_instructions WHERE tenant='{tenant}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM task_executions WHERE id='{target_run}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM task_executions WHERE id='{sibling_run}'"
		))
		.await,
		1
	);
	for (table, key) in [
		("approval_observations", "id"),
		("approval_observation_attempts", "id"),
		("approval_observation_population", "approval"),
	] {
		for (run, expected) in [(target_run, 0), (sibling_run, 1)] {
			let count = Query::select()
				.expr(reinhardt::query::Func::count(
					Expr::col(Alias::new(key)).into(),
				))
				.from(Alias::new(table))
				.and_where(Expr::col(Alias::new(key)).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder);
			assert_eq!(d.count(&count).await, expected, "{table}");
		}
	}
	let settings_count = Query::select()
		.expr(reinhardt::query::Func::count(
			Expr::col(Alias::new("tenant")).into(),
		))
		.from(Alias::new("approval_observer_settings"))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.clone())))
		.to_string(PostgresQueryBuilder);
	assert_eq!(d.count(&settings_count).await, 1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM core_runs WHERE run_id='{target_run}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM core_runs WHERE run_id='{sibling_run}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM core_operations WHERE id='{sibling_operation}' AND state='uncertain'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM core_operations WHERE id='{target_operation}'"
		))
		.await,
		0
	);
	// An Egress request record follows the Run that made it (#738), whichever
	// Node's Thread that Run worked in.
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM egress_requests WHERE run_id='{target_run}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM egress_requests WHERE run_id='{sibling_run}'"
		))
		.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM authorization_execution e JOIN authorization_run_reads r USING(run_id) WHERE e.run_id='{sibling_run}' AND e.tenant='{tenant}'")).await,1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM authorization_task_origins WHERE task_id='{descendant}' AND source_run_id='{sibling_run}'")).await,1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM remote_run_message_fences WHERE task_id='{descendant}' AND run_id='{target_run}' AND content='sibling message'")).await,1);

	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM task_dependencies WHERE tenant='{tenant}'"
		))
		.await,
		0
	);
	assert_eq!(
		node_purge::retained_storage_bytes(&d.federation.store, &tenant, &target)
			.await
			.unwrap(),
		0
	);
	assert_eq!(
		node_purge::retained_storage_bytes(&d.federation.store, &tenant, &sibling)
			.await
			.unwrap(),
		4
	);
	let used: i64 = sqlx::query_scalar("SELECT used_bytes FROM core_quotas WHERE tenant=$1")
		.bind(&tenant)
		.fetch_one(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(used, 12);
	for file in [owned_orphan, owned_provisional] {
		assert!(!blob_path(storage.path(), &tenant, file).exists());
	}
	for file in [user_orphan, shared_provisional] {
		assert!(blob_path(storage.path(), &tenant, file).exists());
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_credentials WHERE id='{target_credential}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_credentials WHERE id='{sibling_credential}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM provider_credentials WHERE id='{provider}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM tenant_secrets WHERE id='{secret}'"
		))
		.await,
		1
	);
	let (status, policy) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{tenant}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{policy}");
	assert!(policy["bundle"]["subjects"]["purge-target"].is_null());
	assert!(!policy["bundle"]["subjects"]["purge-sibling"].is_null());
	assert!(!policy["bundle"]["subjects"][&user].is_null());
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM semantic_entries WHERE id='{source_entry}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM memory_units WHERE id='{source_unit}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM semantic_remote_operations WHERE id='{sibling_journal}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM semantic_remote_reads WHERE entry_id='{source_entry}' AND grant_id<>(SELECT grant_id FROM semantic_remote_operations WHERE id='{entry_journal}')"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM memory_remote_reads WHERE unit_id='{source_unit}'"
		))
		.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM semantic_remote_operations WHERE id='{sibling_journal}' AND receipt IS NULL AND state='INVALIDATED' AND fence>0")).await, 1);
	assert_eq!(d.count(&format!("SELECT count(*) FROM semantic_remote_operations WHERE id='{entry_journal}' AND receipt IS NULL AND state='INVALIDATED' AND fence>0")).await,1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM semantic_remote_receipts WHERE operation_id='{entry_journal}'"
		))
		.await,
		0
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM semantic_remote_reads WHERE grant_id='{entry_grant}' AND admission_id='{sibling_run}' AND entry_id='{source_entry}'")).await,1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM events WHERE id='{sibling_event}'"
		))
		.await,
		1,
		"Thread ownership wins over incidental Node evidence"
	);

	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_catalog WHERE tenant='{tenant}' AND node='{target}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_catalog WHERE tenant='{tenant}' AND node='{sibling}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_catalog_history WHERE tenant='{tenant}' AND node='{target}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_deletions WHERE tenant='{tenant}' AND node='{target}'"
		))
		.await,
		2
	);
	// Retrying a completed sweep neither resurrects nor reclaims sibling files.
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::sweep(outside, &d.federation.store, 365).await
	}))
	.await
	.unwrap();
	assert!(blob_path(storage.path(), &tenant, work[1].1).exists());
	let (status, management) = d
		.as_deployment_administrator("GET", &management_path, Value::Null)
		.await;
	assert_eq!(status, 200, "{management}");
	let record = management
		.as_array()
		.unwrap()
		.iter()
		.find(|n| n["name"] == target)
		.unwrap();
	assert_eq!(record["state"], "purged");
	assert_eq!(record["retained_storage_bytes"], 0);
	let live = d.nodes_of(&alice, &context, &tenant).await;
	assert_eq!(live.len(), 1, "retained catalog does not count as live");
	assert_eq!(live[0]["name"], sibling);
	for suffix in ["default", "restore"] {
		let (status, body) = d
			.as_person(
				&alice,
				"POST",
				&format!("/api/tenants/{tenant}/nodes/{target}/{suffix}"),
				Some(&context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 409, "purged catalog never admits {suffix}: {body}");
	}
	let (status, body) = d.thread_on(&alice, &context, Some(&target)).await;
	assert_eq!(status, 404, "purged Node refuses fresh Thread: {body}");
	let (status, replacement) = d
		.create_node(&alice, &context, &tenant, "Replacement")
		.await;
	assert_eq!(
		status, 201,
		"two-Node limit counts only live Nodes despite retained catalog: {replacement}"
	);
	assert_ne!(replacement["name"], target);
	// At day364 audit remains fully retained; final purge, not earlier restore,
	// determines the one deadline for catalog and ALL deletion cycles.
	sqlx::query(
		"UPDATE node_deletions SET purged_at=clock_timestamp()-interval '364 days' WHERE id=$1",
	)
	.bind(deletion)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	node_purge::erase_audit(&d.federation.store, 365)
		.await
		.unwrap();
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant='{tenant}' AND name='{target}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_deletions WHERE tenant='{tenant}' AND node='{target}'"
		))
		.await,
		2
	);

	assert!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE tenant='{tenant}' AND node='{target}'")).await > 0);
	sqlx::query(
		"UPDATE node_deletions SET purged_at=clock_timestamp()-interval '366 days' WHERE id=$1",
	)
	.bind(deletion)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	node_purge::erase_audit(&d.federation.store, 365)
		.await
		.unwrap();
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant='{tenant}' AND name='{target}'"
		))
		.await,
		0
	);
	assert!(
		d.nodes_of(&alice, &context, &tenant)
			.await
			.iter()
			.all(|node| node["name"] != target),
		"erasing deletion audit never reopens the catalog"
	);
	for table in [
		"node_deletions",
		"authorization_catalog_history",
		"dashboard_administration_history",
	] {
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM {table} WHERE tenant='{tenant}' AND node='{target}'"
			))
			.await,
			0
		);
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE id='{shared_audit}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_catalog_history WHERE tenant='{tenant}' AND node='{sibling}'"
		))
		.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE id='{sibling_audit}' AND tenant='{tenant}' AND node='{sibling}'")).await, 1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_names WHERE name='{target}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!("SELECT count(*) FROM events WHERE id='{sibling_event}' AND tenant='{tenant}' AND thread_id='{}' AND node='{target}'", work[1].0)).await,
		1,
		"finite emitter catalog audit preserves the sibling Thread Event unchanged"
	);
	let body: Value = sqlx::query_scalar("SELECT data FROM events WHERE id=$1")
		.bind(sibling_event)
		.fetch_one(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(body, json!({"content":"sibling Event body"}));
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_purge_fences_expired_claimants_and_yields_to_interstep_tenant_deletion(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_domain::nodes::deletion::PurgeStep;
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let (_, target) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let target = target["name"].as_str().unwrap();
	let deletion = request_purge(&d, &tenant, target).await;
	let old = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(
		node_purge::claim(&d.federation.store)
			.await
			.unwrap()
			.is_empty()
	);
	sqlx::query(
		"UPDATE node_deletions SET purge_leased_until=clock_timestamp()-interval '1 second' WHERE id=$1",
	)
	.bind(deletion)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let fresh = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_ne!(old.purge_lease, fresh.purge_lease);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::run_step(
				outside,
				&d.federation.store,
				&old,
				PurgeStep::CapabilityObjects,
			)
			.await
		}),)
		.await
		.is_err()
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::run_step(
			outside,
			&d.federation.store,
			&fresh,
			PurgeStep::CapabilityObjects,
		)
		.await
	}))
	.await
	.unwrap();
	let (status, response) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/deletion"),
			json!({"confirmation":tenant}),
		)
		.await;
	assert_eq!(status, 200, "{response}");
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::run_step(outside, &d.federation.store, &fresh, PurgeStep::Rows).await
		}),)
		.await
		.is_err()
	);
	assert_eq!(
		d.count(&format!("SELECT count(*) FROM nodes WHERE name='{target}'"))
			.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purge_step='rows' AND purged_at IS NULL")).await,1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_purge_refuses_an_unclassified_migrated_table_before_claiming_or_erasing(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let (_, node) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let node = node["name"].as_str().unwrap();
	let deletion = request_purge(&d, &tenant, node).await;
	// Supported fixture DDL: the guard must observe the actual database,
	// not merely compare two checked-in copies of the same table list.
	let owner = common::owner_pool(d.federation.store.pool.driver()).await;
	let create = reinhardt::query::Query::create_table()
		.table("unclassified_node_owned_records")
		.col(
			reinhardt::query::ColumnDef::new("id")
				.uuid()
				.primary_key(true),
		)
		.to_string(reinhardt::query::PostgresQueryBuilder);
	sqlx::query(&create).execute(&owner).await.unwrap();
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::sweep(outside, &d.federation.store, 365).await
		}))
		.await
		.is_err()
	);
	assert_eq!(
		d.count(&format!("SELECT count(*) FROM nodes WHERE name='{node}'"))
			.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purge_lease IS NULL"
		))
		.await,
		1
	);
	let drop = reinhardt::query::Query::drop_table()
		.table("unclassified_node_owned_records")
		.to_string(reinhardt::query::PostgresQueryBuilder);
	sqlx::query(&drop).execute(&owner).await.unwrap();
	owner.close().await;
	d.finish().await;
}

/// A Home-owned sibling journal recalls target-owned source content. The
/// source UUIDs must never become standalone ownership selectors for reads.
async fn sibling_reads(
	d: &Deployment,
	(administrator, context): (&Person, &str),
	tenant: &str,
	target_thread: Uuid,
	sibling_thread: Uuid,
	sibling: &str,
	credential: Uuid,
) -> (Uuid, Uuid, Uuid) {
	let bank = Uuid::new_v4();
	let unit = Uuid::new_v4();
	let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::MemoryBanks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(bank)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					["id", "home", "tenant", "thread_id", "revision"]
						.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					reinhardt::query::Expr::value(bank),
					reinhardt::query::Expr::value(d.federation.config.deployment.to_string()),
					reinhardt::query::Expr::value(tenant),
					reinhardt::query::Expr::value(target_thread),
					reinhardt::query::Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::MemoryUnits,
		vec![aidash_server::database::lock_order::LockKey::Uuid(unit)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"bank_id",
						"revision",
						"text",
						"kind",
						"learning",
						"verification",
						"entities",
						"evidence",
						"links",
						"learned_at",
						"updated_at",
						"deleted",
						"stale",
					]
					.map(reinhardt::query::Alias::new),
				)
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(reinhardt::query::Expr::value(unit))
						.expr(reinhardt::query::Expr::value(tenant))
						.expr(reinhardt::query::Expr::value(bank))
						.expr(reinhardt::query::Expr::value(1_i64))
						.expr(reinhardt::query::Expr::value("target knowledge"))
						.expr(reinhardt::query::Expr::value("world"))
						.expr(reinhardt::query::Expr::value("fact"))
						.expr(reinhardt::query::Expr::value("supported"))
						.expr(reinhardt::query::Expr::cust("'[]'::jsonb"))
						.expr(reinhardt::query::Expr::cust("'[]'::jsonb"))
						.expr(reinhardt::query::Expr::cust("'[]'::jsonb"))
						.expr(reinhardt::query::Expr::cust("clock_timestamp()"))
						.expr(reinhardt::query::Expr::cust("clock_timestamp()"))
						.expr(reinhardt::query::Expr::value(false))
						.expr(reinhardt::query::Expr::value(false))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let path = format!("/api/threads/{target_thread}/semantic");
	let spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256});
	// Semantic indexes are Tenant content (#484): a Tenant member writes them.
	let (status, index) = d
		.as_person(
			administrator,
			"POST",
			&format!("{path}/index"),
			Some(context),
			json!({"expected_revision":0,"spec":spec}),
		)
		.await;
	assert_eq!(status, 200, "{index}");
	let (status,entry)=d.as_person(administrator,"POST",&format!("{path}/entries"),Some(context),json!({"key":"source","expected_revision":0,"source":{"kind":"memory","text":"target source"},"metadata":{}})).await;
	assert_eq!(status, 200, "{entry}");
	let entry = Uuid::parse_str(entry["id"].as_str().unwrap()).unwrap();
	let subject: String =
		sqlx::query_scalar("SELECT subject FROM authorization_credentials WHERE id=$1")
			.bind(credential)
			.fetch_one(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	let task = Uuid::new_v4();
	let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
		aidash_server::database::lock_order::LockMode::Update,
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
					.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					reinhardt::query::Expr::value(task),
					reinhardt::query::Expr::value(tenant),
					reinhardt::query::Expr::value(sibling_thread),
					reinhardt::query::Expr::value("reader"),
					reinhardt::query::Expr::value("sibling Home"),
					reinhardt::query::Expr::value("OPEN"),
					reinhardt::query::Expr::value(1_i64),
					reinhardt::query::Expr::value(subject.as_str()),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let grant = Uuid::new_v4();
	let admission = Uuid::new_v4();
	let operation = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,$2,$3,1,$4,$5,'aidash://peer', $6,$7,ARRAY[$7],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(tenant).bind(task).bind(sibling_thread).bind(sibling).bind(credential).bind(&subject).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let home = d
		.federation
		.config
		.deployment
		.node(aidash_domain::nodes::NodeName::parse(sibling).unwrap())
		.to_string();
	sqlx::query("INSERT INTO semantic_remote_operations (id,tenant,home_node,grant_id,admission_id,digest,binding,state) VALUES ($1,$2,$3,$4,$5,'fixture','{}','READY')").bind(operation).bind(tenant).bind(home).bind(grant).bind(admission).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO semantic_remote_reads (grant_id,tenant,admission_id,entry_id,revision,content_digest) VALUES ($1,$2,$3,$4,1,'fixture')").bind(grant).bind(tenant).bind(admission).bind(entry).execute(d.federation.store.pool.fixture_driver()).await.unwrap();

	sqlx::query(
		"INSERT INTO memory_remote_reads (grant_id,tenant,unit_id,revision) VALUES ($1,$2,$3,1)",
	)
	.bind(grant)
	.bind(tenant)
	.bind(unit)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	sqlx::query("UPDATE semantic_remote_operations SET receipt=$2 WHERE id=$1")
		.bind(operation)
		.bind(json!({"memory":{"banks":[{"recall":{"units":[{"text":"target knowledge"}]}}]}}))
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	(operation, entry, unit)
}

#[rstest::rstest]
#[case::requested(true)]
#[case::deadline(false)]
#[tokio::test]
async fn node_purge_starts_only_from_a_committed_request_or_due_deadline(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] requested: bool,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let (_, node) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let node = node["name"].as_str().unwrap();
	if requested {
		request_purge(&d, &tenant, node).await;
	} else {
		sqlx::query("INSERT INTO node_deletions (id,tenant,node,deleted_at,deleted_by_kind,purge_after,purge_failures) VALUES ($1,$2,$3,clock_timestamp()-interval '31 days','deployment_administrator',clock_timestamp()-interval '1 day',0)").bind(Uuid::new_v4()).bind(&tenant).bind(node).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	}
	let before: chrono::DateTime<chrono::Utc> =
		sqlx::query_scalar("SELECT purge_after FROM node_deletions WHERE tenant=$1 AND node=$2")
			.bind(&tenant)
			.bind(node)
			.fetch_one(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	let claimed = node_purge::claim(&d.federation.store).await.unwrap();
	assert_eq!(claimed.len(), 1);
	assert_eq!(claimed[0].purge_after, before);
	assert_eq!(claimed[0].purge_step.as_deref(), Some("capability_objects"));
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::purge_node(outside, &d.federation.store, claimed[0].clone()).await
	}))
	.await
	.unwrap();
	assert_eq!(
		d.count(&format!("SELECT count(*) FROM nodes WHERE name='{node}'"))
			.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_names WHERE name='{node}'"
		))
		.await,
		1
	);
	d.finish().await;
}

#[rstest::rstest]
#[case::corrupt_sibling_credential_reference("credential")]
#[case::surviving_delegation("delegation")]
#[case::contradictory_home_role("role")]
#[case::conflicting_embedding_thread_and_run("embedding")]
#[case::ack_without_stop("ack")]
#[case::stop_without_ack("stop")]
#[case::uncertain_ack_without_stop("uncertain_ack")]
#[case::uncertain_stop_without_ack("uncertain_stop")]
#[case::uncertain_never_dispatched_shortcut("uncertain_never")]
#[case::string_boolean_stop_proof("string_proof")]
#[case::global_coordinator_recovery("coordinator")]
#[case::global_participant_recovery("participant")]
#[case::visibility_gate_before_unlink("gate")]
#[case::live_preview_without_termination_proof("live_preview")]
#[case::corrupt_terminal_digest("atomic_digest")]
#[case::missing_terminal_owner("atomic_owner")]
#[case::missing_terminal_current_trust("atomic_trust")]
#[tokio::test]
async fn node_purge_stalls_before_unlink_and_preserves_surviving_reference_and_recovery_evidence(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] blocker: &str,
) {
	let mut d = Deployment::new(runtime, open_rules()).await;
	let storage = tempfile::tempdir().unwrap();
	d.federation.store.capabilities = Runtime::new(Profile {
		storage: storage.path().to_owned(),
		..Profile::default()
	})
	.unwrap();
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let sibling = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, node) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let target = node["name"].as_str().unwrap().to_owned();
	let (target_credential, sibling_credential, _) = subjects(&d, &tenant, &target, &sibling).await;
	let mut work = Vec::new();
	for node in [&target, &sibling] {
		let (status, w) = d.thread_on(&alice, &context, Some(node)).await;
		assert_eq!(status, 200, "{w}");
		work.push(Uuid::parse_str(w["id"].as_str().unwrap()).unwrap());
	}
	let file = Uuid::new_v4();
	object(&d, &tenant, work[0], file).await;
	let metadata = Uuid::new_v4();
	let mut displaced_journal = None;
	let expected = match blocker {
		"role" => {
			let (journal, _, _) = sibling_reads(
				&d,
				(&alice, &context),
				&tenant,
				work[0],
				work[1],
				&sibling,
				sibling_credential,
			)
			.await;
			displaced_journal = Some(journal);
			let home = d
				.federation
				.config
				.deployment
				.node(aidash_domain::nodes::NodeName::parse(&target).unwrap())
				.to_string();
			sqlx::query("UPDATE semantic_remote_operations SET home_node=$2 WHERE id=$1")
				.bind(journal)
				.bind(home)
				.execute(d.federation.store.pool.fixture_driver())
				.await
				.unwrap();
			"contradictory local federation"
		}
		"credential" => {
			let source = d
				.federation
				.config
				.deployment
				.node(aidash_domain::nodes::NodeName::parse(&target).unwrap())
				.to_string();
			// Legacy/corrupt cross-owner credential use cannot be repaired by deleting
			// a sibling's mapping or rewriting its immutable historical evidence.
			sqlx::query("INSERT INTO node_registrations (tenant,node,source_node,atomic_transactions,enabled,revision,actor) VALUES ($1,$2,$3,false,false,1,'fixture')").bind(&tenant).bind(&sibling).bind(&source).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			for table in [
				"authorization_peer_mappings",
				"authorization_peer_mapping_history",
			] {
				sqlx::query(&format!("INSERT INTO {table} (tenant,node,source_node,source_subject,credential_id,enabled,revision,actor) VALUES ($1,$2,$3,'source',$4,false,1,'fixture')")).bind(&tenant).bind(&sibling).bind(&source).bind(target_credential).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			}
			"authorization_peer"
		}
		"delegation" => {
			let path = format!("/api/authorization/{tenant}");
			let (status, snapshot) = d
				.as_deployment_administrator("GET", &path, Value::Null)
				.await;
			assert_eq!(status, 200, "{snapshot}");
			let mut bundle = snapshot["bundle"].clone();
			bundle["subjects"]["purge-sibling"]["delegated_by"] = json!("purge-target");
			let (status, response) = d
				.as_deployment_administrator(
					"POST",
					&path,
					json!({"expected_revision":snapshot["revision"],"bundle":bundle}),
				)
				.await;
			assert_eq!(status, 200, "{response}");
			"surviving policy delegation"
		}
		"ack" | "stop" | "uncertain_ack" | "uncertain_stop" | "uncertain_never"
		| "string_proof" => {
			let result = if blocker == "string_proof" {
				json!({"termination_confirmed":"true","runner_acknowledged":"true","effects_may_have_occurred":true})
			} else {
				json!({"termination_confirmed":blocker=="stop" || blocker=="uncertain_stop","runner_acknowledged":blocker=="ack" || blocker=="uncertain_ack","effects_may_have_occurred":blocker!="uncertain_never"})
			};
			let state = if blocker.starts_with("uncertain") {
				"uncertain"
			} else {
				"withdrawn"
			};
			let runner = if blocker == "uncertain_never" {
				None
			} else {
				Some("fixture-runner")
			};
			sqlx::query("INSERT INTO core_operations (id,area_id,run_id,credential_id,tenant,principal,request_key,digest,kind,state,epoch,generation,revision,policy_revision,subjects,input,result,runner_instance) SELECT $1,id,$2,$3,tenant,'purge-target','fixture','fixture','shell',$6,1,1,1,1,'[\"purge-target\"]','{}',$4,$7 FROM core_execution_scopes WHERE thread_id=$5").bind(metadata).bind(Uuid::new_v4()).bind(target_credential).bind(result).bind(work[0]).bind(state).bind(runner).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			"confirmed command termination"
		}
		"atomic_digest" | "atomic_owner" | "atomic_trust" => {
			let local_name = if blocker == "atomic_owner" {
				aidash_domain::nodes::NodeName::derived("absent-permanent-owner")
			} else {
				aidash_domain::nodes::NodeName::parse(&target).unwrap()
			};
			let local = d.federation.config.deployment.node(local_name).to_string();
			let remote = aidash_domain::nodes::DeploymentId::parse("aidash://atomic-peer")
				.unwrap()
				.node(aidash_domain::nodes::NodeName::derived("peer"))
				.to_string();
			let mut participants = vec![
				json!({"node_id":local,"mutations":[{"kind":"thread_title","thread_id":work[0],"expected_revision":0,"title":"Committed"}]}),
				json!({"node_id":remote,"mutations":[]}),
			];
			participants.sort_by(|a, b| a["node_id"].as_str().cmp(&b["node_id"].as_str()));
			let manifest: aidash_domain::transactions::Manifest = serde_json::from_value(json!({
				"id":metadata,"coordinator":remote,"isolation":"serializable",
				"deadline":chrono::Utc::now()+chrono::Duration::minutes(5),"participants":participants
			}))
			.unwrap();
			manifest.validate::<aidash_server::Error>().unwrap();
			// A participant keeps only its own share (ADR 0151).
			let share = manifest.share(&"5e".repeat(32), &local).unwrap();
			let digest = if blocker == "atomic_digest" {
				"corrupt".to_owned()
			} else {
				share.digest().unwrap()
			};
			sqlx::query("INSERT INTO atomic_participants(id,coordinator,digest,manifest,phase) VALUES ($1,$2,$3,$4,'COMMITTED')")
				.bind(metadata).bind(&manifest.coordinator).bind(digest).bind(json!(share))
				.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			"recovery registration dependency"
		}
		"live_preview" | "embedding" => {
			let (task, run) = (Uuid::new_v4(), Uuid::new_v4());
			let pending = aidash_domain::run_state::encode(
				&aidash_domain::run_state::RunState::Completed(
					aidash_domain::run_state::TerminalState {},
				),
				&aidash_domain::run_state::RecoveryState::default(),
			)
			.unwrap();
			let home = d
				.federation
				.config
				.deployment
				.node(aidash_domain::nodes::NodeName::parse(&target).unwrap())
				.to_string();
			let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_insert_for_mode(
				tx.as_mut(),
				aidash_server::database::lock_order::LockResource::Tasks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
				aidash_server::database::lock_order::LockMode::Update,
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
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(task),
							reinhardt::query::Expr::value(tenant.as_str()),
							reinhardt::query::Expr::value(work[0]),
							reinhardt::query::Expr::value("Finished task"),
							reinhardt::query::Expr::value("Purge fixture"),
							reinhardt::query::Expr::value("COMPLETED"),
							reinhardt::query::Expr::value(1_i64),
							reinhardt::query::Expr::value("purge-target"),
						]);
				},
			)
			.await
			.unwrap();
			aidash_server::database::lock_order::execute_insert_for_mode(
				tx.as_mut(),
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
				aidash_server::database::lock_order::LockMode::Update,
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
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(run),
							reinhardt::query::Expr::value(tenant.as_str()),
							reinhardt::query::Expr::value(task),
							reinhardt::query::Expr::value(work[0]),
							reinhardt::query::Expr::value(target.as_str()),
							reinhardt::query::Expr::value(home.as_str()),
							reinhardt::query::Expr::value("fixture"),
							reinhardt::query::Expr::value("1.0.0"),
							reinhardt::query::Expr::value("COMPLETED"),
							reinhardt::query::Expr::value(pending.clone()),
							reinhardt::query::Expr::value(1_i64),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			if blocker == "embedding" {
				// The usage row is charged to a Generation request, which pins a
				// policy revision, so seed the policy, its history and the request
				// before the usage itself.
				sqlx::query("INSERT INTO generation_policies (tenant,id,revision,spec) VALUES ($1,'purge-fixture',1,'{}'::jsonb)")
					.bind(&tenant)
					.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
				sqlx::query("INSERT INTO generation_policy_history (tenant,policy_id,revision,spec,actor) VALUES ($1,'purge-fixture',1,'{}'::jsonb,'purge-target')")
					.bind(&tenant)
					.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
				sqlx::query("INSERT INTO generation_requests (id,tenant,policy_id,policy_revision,task_id,thread_id,credential_id,root_subject,subject_chain,agent_id,agent_version,definition,status,reason,depth,quota_released,expires_at,home_node,node,foreign_intent) VALUES ($1,$2,'purge-fixture',1,$3,$4,$5,'purge-target',ARRAY['purge-target'],$6,'1.0.0','{}'::jsonb,'COMPLETED','purge fixture',1,true,now()+interval '1 hour',$7,$8,'{}'::jsonb)")
					.bind(metadata).bind(&tenant).bind(task).bind(work[0]).bind(target_credential)
					.bind(format!("purge-fixture-{metadata}")).bind(&home).bind(&target)
					.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
				// The Thread and Run both exist in this Tenant, but give
				// contradictory answers about who owns the usage row.
				sqlx::query("INSERT INTO generation_embedding_usage (request_id,tenant,attempt_id,thread_id,run_id,purpose,provider_id,provider_version,request_bytes) VALUES ($1,$2,$3,$4,$5,'query','fixture','1.0.0',64)")
					.bind(metadata).bind(&tenant).bind(Uuid::new_v4()).bind(work[1]).bind(run)
					.execute(d.federation.store.pool.fixture_driver()).await.unwrap();
				"conflicting embedding Thread and Run owners"
			} else {
				// The completed Run cannot stop a preview still awaiting
				// the Runner's termination proof.
				sqlx::query("INSERT INTO core_live_previews (id,tenant,run_id,port,state,stop_reason,idle_seconds,absolute_seconds,started_at,last_request_at,expires_at,termination_confirmed,created_at,updated_at) SELECT $1,tenant,$2,3000,'stopped','run_authority_revoked',600,3600,clock_timestamp(),clock_timestamp(),clock_timestamp()+interval '1 hour',false,clock_timestamp(),clock_timestamp() FROM core_execution_scopes WHERE thread_id=$3").bind(metadata).bind(run).bind(work[0]).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
				"Live preview termination proof"
			}
		}
		"coordinator" => {
			sqlx::query("INSERT INTO atomic_coordinators (id,digest,manifest,seed,complete) VALUES ($1,'fixture','{}','fixture',false)").bind(metadata).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			"incomplete atomic recovery"
		}
		"participant" | "gate" => {
			sqlx::query("INSERT INTO atomic_participants (id,coordinator,digest,manifest,phase) VALUES ($1,'aidash://unrelated','fixture','{}',$2)").bind(metadata).bind(if blocker=="gate"{"COMMITTED"}else{"PREPARED"}).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
			if blocker == "gate" {
				sqlx::query("UPDATE atomic_gate SET transaction_id=$1 WHERE singleton")
					.bind(metadata)
					.execute(d.federation.store.pool.fixture_driver())
					.await
					.unwrap();
				"transaction pending"
			} else {
				"nonterminal atomic participant"
			}
		}
		_ => unreachable!(),
	};
	let deletion = request_purge(&d, &tenant, &target).await;
	let claimed = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let error =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::purge_node(outside, &d.federation.store, claimed).await
		}))
		.await
		.unwrap_err();
	if blocker == "gate" {
		assert!(
			matches!(error, aidash_server::Error::TransactionPending),
			"{error}"
		);
	} else {
		assert!(error.to_string().contains(expected), "{error}");
	}
	assert_eq!(d.count(&format!("SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purge_step='capability_objects' AND purge_failures=1 AND purge_lease IS NULL")).await,1);
	assert!(blob_path(storage.path(), &tenant, file).exists());
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM core_objects WHERE id='{file}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM threads WHERE id='{}'",
			work[0]
		))
		.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM authorization_credentials WHERE id='{target_credential}' OR id='{sibling_credential}'")).await,2);
	match blocker {
		"embedding" => assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM generation_embedding_usage WHERE request_id='{metadata}' AND run_id IS NOT NULL AND thread_id='{}'",
				work[1]
			))
			.await,
			1
		),
		"credential" => {
			for table in [
				"authorization_peer_mappings",
				"authorization_peer_mapping_history",
			] {
				assert_eq!(d.count(&format!("SELECT count(*) FROM {table} WHERE tenant='{tenant}' AND node='{sibling}' AND credential_id='{target_credential}'")).await,1);
			}
		}
		"coordinator" => assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM atomic_coordinators WHERE id='{metadata}' AND NOT complete"
			))
			.await,
			1
		),
		"participant" | "gate" => assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM atomic_participants WHERE id='{metadata}'"
			))
			.await,
			1
		),
		_ => {}
	}
	if blocker == "gate" {
		sqlx::query("UPDATE atomic_gate SET transaction_id=NULL WHERE singleton")
			.execute(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	if let Some(journal) = displaced_journal {
		// Restore the original Home address. The same deletion may now erase
		// the target while the surviving Home's journal retains its identity.
		let home = d
			.federation
			.config
			.deployment
			.node(aidash_domain::nodes::NodeName::parse(&sibling).unwrap())
			.to_string();
		sqlx::query("UPDATE semantic_remote_operations SET home_node=$2 WHERE id=$1")
			.bind(journal)
			.bind(home)
			.execute(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
		let mut claimed = node_purge::claim(&d.federation.store).await.unwrap();
		assert_eq!(claimed.len(), 1);
		assert_eq!(claimed[0].id, deletion);
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::purge_node(outside, &d.federation.store, claimed.pop().unwrap()).await
		}))
		.await
		.unwrap();
		assert!(!blob_path(storage.path(), &tenant, file).exists());
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM node_deletions WHERE id='{deletion}' AND purged_at IS NOT NULL"
			))
			.await,
			1
		);
		assert_eq!(
			d.count(&format!("SELECT count(*) FROM semantic_remote_operations WHERE id='{journal}' AND state='INVALIDATED' AND receipt IS NULL")).await,
			1
		);
	}
	d.finish().await;
}

/// Reciprocal native reads must not pin both source Nodes forever. Purging the
/// first source invalidates body caches while keeping the surviving reader's
/// UUID/revision provenance; the second purge can then finish independently.
#[rstest::rstest]
#[tokio::test]
async fn node_purge_drains_mutual_reads_and_invalidates_body_caches_while_preserving_sibling_files(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut d = Deployment::new(runtime, open_rules()).await;
	let storage = tempfile::tempdir().unwrap();
	d.federation.store.capabilities = Runtime::new(Profile {
		storage: storage.path().to_owned(),
		..Profile::default()
	})
	.unwrap();
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let keeper = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, sibling) = d.create_node(&alice, &context, &tenant, "Reader").await;
	let sibling = sibling["name"].as_str().unwrap().to_owned();
	let (_, target) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let target = target["name"].as_str().unwrap().to_owned();
	let (target_credential, sibling_credential, _) = subjects(&d, &tenant, &target, &sibling).await;
	let mut work = Vec::new();
	for node in [&target, &sibling, &keeper] {
		let (status, w) = d.thread_on(&alice, &context, Some(node)).await;
		assert_eq!(status, 200, "{w}");
		let thread = Uuid::parse_str(w["id"].as_str().unwrap()).unwrap();
		let file = Uuid::new_v4();
		object(&d, &tenant, thread, file).await;
		work.push((thread, file));
	}
	let (sibling_journal, _, target_unit) = sibling_reads(
		&d,
		(&alice, &context),
		&tenant,
		work[0].0,
		work[1].0,
		&sibling,
		sibling_credential,
	)
	.await;
	let (_, _, sibling_unit) = sibling_reads(
		&d,
		(&alice, &context),
		&tenant,
		work[1].0,
		work[0].0,
		&target,
		target_credential,
	)
	.await;
	for node in [&target, &sibling] {
		request_purge(&d, &tenant, node).await;
	}
	let mut claimed = node_purge::claim(&d.federation.store).await.unwrap();
	assert_eq!(claimed.len(), 2);
	let first = claimed.remove(claimed.iter().position(|r| r.node == target).unwrap());
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::purge_node(outside, &d.federation.store, first).await
	}))
	.await
	.unwrap();
	assert!(!blob_path(storage.path(), &tenant, work[0].1).exists());
	assert_eq!(
		tokio::fs::read(blob_path(storage.path(), &tenant, work[1].1))
			.await
			.unwrap(),
		fixture_bytes(work[1].1)
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM memory_remote_reads WHERE unit_id='{target_unit}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM memory_units WHERE id='{target_unit}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM memory_units WHERE id='{sibling_unit}'"
		))
		.await,
		1
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM semantic_remote_operations WHERE id='{sibling_journal}' AND state='INVALIDATED' AND receipt IS NULL")).await, 1);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::purge_node(outside, &d.federation.store, claimed.pop().unwrap()).await
	}))
	.await
	.unwrap();
	assert!(!blob_path(storage.path(), &tenant, work[1].1).exists());
	for table in [
		"memory_remote_reads",
		"memory_units",
		"semantic_remote_operations",
	] {
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM {table} WHERE tenant='{tenant}'"
			))
			.await,
			0
		);
	}
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_names WHERE tenant='{tenant}'"
		))
		.await,
		3
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant='{tenant}' AND name='{keeper}'"
		))
		.await,
		1
	);
	assert_eq!(
		tokio::fs::read(blob_path(storage.path(), &tenant, work[2].1))
			.await
			.unwrap(),
		fixture_bytes(work[2].1)
	);
	d.finish().await;
}

struct CrossNodeOwner<'a> {
	node: &'a str,
	thread: Uuid,
	credential: Uuid,
}

async fn cross_node_execution_evidence(
	d: &Deployment,
	tenant: &str,
	target: CrossNodeOwner<'_>,
	sibling: CrossNodeOwner<'_>,
) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
	let CrossNodeOwner {
		node: target,
		thread: target_thread,
		credential: target_credential,
	} = target;
	let CrossNodeOwner {
		node: sibling,
		thread: sibling_thread,
		credential: sibling_credential,
	} = sibling;
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut result = Vec::new();
	// Executor and Thread Home are deliberately different in both directions.
	for (executor, thread, credential, subject) in [
		(target, sibling_thread, sibling_credential, "purge-sibling"),
		(sibling, target_thread, target_credential, "purge-target"),
	] {
		let task = Uuid::new_v4();
		let run = Uuid::new_v4();
		let operation = Uuid::new_v4();
		let home = d
			.federation
			.config
			.deployment
			.node(
				aidash_domain::nodes::NodeName::parse(if thread == target_thread {
					target
				} else {
					sibling
				})
				.unwrap(),
			)
			.to_string();
		sqlx::query(
			"UPDATE core_execution_scopes SET home_node=$2 WHERE tenant=$1 AND thread_id=$3",
		)
		.bind(tenant)
		.bind(&home)
		.bind(thread)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();

		let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
			aidash_server::database::lock_order::LockMode::Update,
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
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value("execution"),
						reinhardt::query::Expr::value("execution"),
						reinhardt::query::Expr::value("COMPLETED"),
						reinhardt::query::Expr::value(1_i64),
						reinhardt::query::Expr::value(subject),
					]);
			},
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
			aidash_server::database::lock_order::LockMode::Update,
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
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(run),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(executor),
						reinhardt::query::Expr::value(home.as_str()),
						reinhardt::query::Expr::value("fixture"),
						reinhardt::query::Expr::value("1.0.0"),
						reinhardt::query::Expr::value("COMPLETED"),
						reinhardt::query::Expr::value(pending.clone()),
						reinhardt::query::Expr::value(1_i64),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let (execution_credential, execution_subject) = if executor == target {
			(target_credential, "purge-target")
		} else {
			(sibling_credential, "purge-sibling")
		};
		sqlx::query("INSERT INTO authorization_execution(run_id,tenant,task_id,thread_id,credential_id,root_subject,subject_chain) VALUES ($1,$2,$3,$4,$5,$6,ARRAY[$6,'fixture-agent'])").bind(run).bind(tenant).bind(task).bind(thread).bind(execution_credential).bind(execution_subject).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		sqlx::query("INSERT INTO authorization_run_reads(run_id,tenant,thread_id,resource_kind,resource_id) VALUES ($1,$2,$3,'task',$4)").bind(run).bind(tenant).bind(thread).bind(task).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		sqlx::query("INSERT INTO core_runs (run_id,tenant,scope_subject,initialized) SELECT $1,$2,owner,true FROM core_execution_scopes WHERE tenant=$2 AND thread_id=$3").bind(run).bind(tenant).bind(thread).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		sqlx::query("INSERT INTO core_operations (id,tenant,area_id,run_id,credential_id,principal,request_key,digest,kind,state,epoch,generation,revision,policy_revision,subjects,input,result,runner_instance) SELECT $1,$2,id,$3,$4,$5,$1::text,'fixture','shell','uncertain',epoch,generation,1,1,'[]','{}','{\"termination_confirmed\":true,\"runner_acknowledged\":true}','fixture-runner' FROM core_execution_scopes WHERE tenant=$2 AND thread_id=$6").bind(operation).bind(tenant).bind(run).bind(credential).bind(subject).bind(thread).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		sqlx::query("INSERT INTO egress_requests (id,tenant,run_id,via,service,method,path,query_digest,status,sent_bytes,received_bytes,duration_ms,created_at) VALUES ($1,$2,$3,'pod','fixture','GET','/','digest',200,1,1,1,clock_timestamp())").bind(Uuid::new_v4()).bind(tenant).bind(run).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
		result.push((task, run, operation));
	}
	let descendant = Uuid::new_v4();
	let mut tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			descendant,
		)],
		aidash_server::database::lock_order::LockMode::Update,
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
					.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					reinhardt::query::Expr::value(descendant),
					reinhardt::query::Expr::value(tenant),
					reinhardt::query::Expr::value(sibling_thread),
					reinhardt::query::Expr::value("descendant"),
					reinhardt::query::Expr::value("descendant"),
					reinhardt::query::Expr::value("COMPLETED"),
					reinhardt::query::Expr::value(1_i64),
					reinhardt::query::Expr::value("purge-sibling"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query("INSERT INTO authorization_task_origins (task_id,tenant,source_run_id,root_subject,subject_chain) VALUES ($1,$2,$3,'purge-sibling',ARRAY['purge-sibling','fixture-agent'])").bind(descendant).bind(tenant).bind(result[1].1).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO remote_run_message_fences (task_id,tenant,idempotency_key,run_id,content,consumed) VALUES ($1,$2,'retained',$3,'sibling message',true)").bind(descendant).bind(tenant).bind(result[0].1).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	(
		result[0].1,
		result[1].1,
		result[0].2,
		result[1].2,
		descendant,
	)
}

/// A completed whole-Tenant purge erases policy before the older Node audit
/// expires. That legitimate tombstone must not block another Tenant's audit.
#[rstest::rstest]
#[tokio::test]
async fn node_audit_expiry_after_whole_tenant_purge_does_not_starve_live_tenant_audit(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::services::tenant_purge;
	let mut d = Deployment::new(runtime, open_rules()).await;
	let storage = tempfile::tempdir().unwrap();
	d.federation.store.capabilities = Runtime::new(Profile {
		storage: storage.path().to_owned(),
		..Profile::default()
	})
	.unwrap();
	let alice = d.person("alice").await;
	let mut targets = Vec::new();
	for label in ["Later purged Tenant", "Live Tenant"] {
		let (tenant, context) = d.node_tenant(&alice, label).await;
		let (status, node) = d.create_node(&alice, &context, &tenant, "Delete").await;
		assert_eq!(status, 201, "{node}");
		let node = node["name"].as_str().unwrap().to_owned();
		let (status, thread) = d.thread_on(&alice, &context, Some(&node)).await;
		assert_eq!(status, 200, "{thread}");
		let thread = Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap();
		let file = Uuid::new_v4();
		object(&d, &tenant, thread, file).await;
		let deletion = request_purge(&d, &tenant, &node).await;
		let claimed = node_purge::claim(&d.federation.store)
			.await
			.unwrap()
			.pop()
			.unwrap();
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			node_purge::purge_node(outside, &d.federation.store, claimed).await
		}))
		.await
		.unwrap();
		assert!(!blob_path(storage.path(), &tenant, file).exists());
		assert_eq!(
			d.count(&format!("SELECT count(*) FROM threads WHERE id='{thread}'"))
				.await,
			0
		);
		targets.push((tenant, node, deletion));
	}
	let (purged_tenant, _, _) = &targets[0];
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{purged_tenant}/deletion"),
			json!({"confirmation":purged_tenant}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	// Age the normal thirty-day grace and use its actual worker once. The
	// immediate-purge HTTP endpoint spawns its own worker, so deliberately do
	// not race that background lease with a second test-owned claim.
	sqlx::query("UPDATE tenant_deletions SET deleted_at=clock_timestamp()-interval '100 days',purge_after=clock_timestamp()-interval '70 days' WHERE tenant=$1 AND restored_at IS NULL")
        .bind(purged_tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let mut claimed = tenant_purge::claim(&d.federation.store).await.unwrap();
	assert_eq!(claimed.len(), 1);
	tenant_purge::purge_tenant(&d.federation.store, claimed.pop().unwrap())
		.await
		.unwrap();
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_bundles WHERE tenant='{purged_tenant}'"
		))
		.await,
		0
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant='{purged_tenant}'"
		))
		.await,
		0
	);
	assert_eq!(d.count(&format!("SELECT count(*) FROM tenant_deletions WHERE tenant='{purged_tenant}' AND purged_at IS NOT NULL AND restored_at IS NULL AND audit_erased_at IS NULL")).await, 1);
	// Actual owners completed above. Only clock ageing is accelerated: Node
	// day0, whole Tenant day300, Node audit due while Tenant audit remains.
	for (index, (_, _, deletion)) in targets.iter().enumerate() {
		sqlx::query(
			"UPDATE node_deletions SET purged_at=clock_timestamp()-make_interval(days=>$2) WHERE id=$1",
		)
		.bind(deletion)
		.bind(367_i32 - index as i32)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	sqlx::query("UPDATE tenant_deletions SET purged_at=clock_timestamp()-interval '67 days' WHERE tenant=$1 AND purged_at IS NOT NULL")
		.bind(purged_tenant).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	for (_, _, deletion) in &targets {
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM node_deletions WHERE id='{deletion}'"
			))
			.await,
			1
		);
	}
	node_purge::erase_audit(&d.federation.store, 365)
		.await
		.unwrap();
	for (tenant, node, _) in &targets {
		for (table, key) in [
			("nodes", "name"),
			("node_deletions", "node"),
			("dashboard_administration_history", "node"),
			("authorization_catalog_history", "node"),
		] {
			assert_eq!(
				d.count(&format!(
					"SELECT count(*) FROM {table} WHERE tenant='{tenant}' AND {key}='{node}'"
				))
				.await,
				0,
				"{table}: {tenant}"
			);
		}
		assert_eq!(
			d.count(&format!(
				"SELECT count(*) FROM node_names WHERE tenant='{tenant}' AND name='{node}'"
			))
			.await,
			1
		);
	}
	assert_eq!(d.count(&format!("SELECT count(*) FROM tenant_deletions WHERE tenant='{purged_tenant}' AND purged_at IS NOT NULL AND audit_erased_at IS NULL")).await, 1);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_bundles WHERE tenant='{}'",
			targets[1].0
		))
		.await,
		1
	);
	node_purge::erase_audit(&d.federation.store, 365)
		.await
		.unwrap();

	// A missing policy alone is corruption, not proof of completed Tenant
	// purge. It must never authorize deleting retained Node audit/catalog.
	let (tenant, context) = d.node_tenant(&alice, "Missing policy only").await;
	let (_, node) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let node = node["name"].as_str().unwrap();
	let deletion = request_purge(&d, &tenant, node).await;
	let claimed = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::purge_node(outside, &d.federation.store, claimed).await
	}))
	.await
	.unwrap();
	sqlx::query(
		"UPDATE node_deletions SET purged_at=clock_timestamp()-interval '366 days' WHERE id=$1",
	)
	.bind(deletion)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	// Dashboard mappings reference credentials, which reference policy. This
	// Tenant has no Runs/execution origins; remove only its own authority in
	// FK order, without a completed TenantDeletion authorizing audit expiry.
	sqlx::query("DELETE FROM dashboard_mappings WHERE tenant=$1")
		.bind(&tenant)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("DELETE FROM authorization_credentials WHERE tenant=$1")
		.bind(&tenant)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("DELETE FROM authorization_bundles WHERE tenant=$1")
		.bind(&tenant)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(matches!(
		node_purge::erase_audit(&d.federation.store, 365).await,
		Err(aidash_server::Error::NotFound(_))
	));
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_deletions WHERE id='{deletion}'"
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant='{tenant}' AND name='{node}'"
		))
		.await,
		1
	);
	d.finish().await;
}

/// The purge commits a deleting marker before it deletes an object. When the
/// store does not confirm the delete, the marker stays: no writer can adopt the
/// generation that the delete may still reach.
#[rstest::rstest]
#[case::deleted(false)]
#[case::delete_not_confirmed(true)]
#[tokio::test]
async fn node_purge_releases_owned_references_and_preserves_shared_blob(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] unconfirmed: bool,
) {
	async fn seed_receipt(
		d: &Deployment,
		root: &std::path::Path,
		tenant: &str,
		thread: Uuid,
		node: &str,
		files: &[(&[u8], Uuid)],
	) -> Uuid {
		let pool = d.federation.store.pool.fixture_driver();
		let area = Uuid::new_v4();
		let home = format!("{}/{node}", d.federation.config.deployment);
		sqlx::query("INSERT INTO core_execution_scopes (id,tenant,home_node,agent_id,owner,thread_id) VALUES ($1,$2,$3,'agent','alice',$4)")
            .bind(area).bind(tenant).bind(home.to_string()).bind(thread).execute(pool).await.unwrap();
		let receipt = Uuid::new_v4();
		sqlx::query("INSERT INTO core_records (id,tenant,owner,area_id,kind,state,data) VALUES ($1,$2,'alice',$3,'transfer_in','ready','{}')")
			.bind(receipt).bind(tenant).bind(area).execute(pool).await.unwrap();
		for (bytes, id) in files {
			let digest = aidash_server::capabilities::objects::digest(bytes);
			let path = root
				.join("tenants")
				.join(aidash_server::capabilities::objects::digest(
					tenant.as_bytes(),
				))
				.join("sha256-g")
				.join(&digest[..2])
				.join(&digest[2..4])
				.join(&digest)
				.join("g1");
			tokio::fs::create_dir_all(path.parent().unwrap())
				.await
				.unwrap();
			tokio::fs::write(path, bytes).await.unwrap();
			sqlx::query("INSERT INTO core_blobs (tenant,digest,size,storage_generation) VALUES ($1,$2,$3,1) ON CONFLICT (tenant,digest) DO NOTHING")
                .bind(tenant).bind(&digest).bind(bytes.len() as i64).execute(pool).await.unwrap();
			sqlx::query("INSERT INTO core_objects (id,tenant,area_id,kind,digest,size) VALUES ($1,$2,$3,'working',$4,$5)")
                .bind(id).bind(tenant).bind(area).bind(&digest).bind(bytes.len() as i64).execute(pool).await.unwrap();
		}
		for (bytes, id) in files {
			let digest = aidash_server::capabilities::objects::digest(bytes);
			sqlx::query("INSERT INTO core_blob_references (id,tenant,digest,holder_kind,holder_id,object_id,record_id) VALUES ($1,$2,$3,'receipt',$4,$5,$6)")
                .bind(Uuid::new_v4()).bind(tenant).bind(&digest).bind(format!("{receipt}:{id}"))
                .bind(id).bind(receipt).execute(pool).await.unwrap();
		}
		receipt
	}
	let mut d = Deployment::new(
		runtime,
		TenancyRules {
			nodes_per_tenant: 2,
			..open_rules()
		},
	)
	.await;
	let storage = tempfile::tempdir().unwrap();
	d.federation.store.capabilities = Runtime::new(Profile {
		storage: storage.path().to_owned(),
		..Profile::default()
	})
	.unwrap();
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Shared blobs").await;
	let sibling = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, target) = d.create_node(&alice, &context, &tenant, "Delete").await;
	let target = target["name"].as_str().unwrap().to_owned();
	let (_, target_thread) = d.thread_on(&alice, &context, Some(&target)).await;
	let (_, sibling_thread) = d.thread_on(&alice, &context, Some(&sibling)).await;
	let target_thread = Uuid::parse_str(target_thread["id"].as_str().unwrap()).unwrap();
	let sibling_thread = Uuid::parse_str(sibling_thread["id"].as_str().unwrap()).unwrap();
	let exclusive = b"exclusive bytes";
	let shared = b"shared bytes";
	let target_exclusive = Uuid::new_v4();
	let target_shared = Uuid::new_v4();
	let sibling_shared = Uuid::new_v4();
	let target_receipt = seed_receipt(
		&d,
		storage.path(),
		&tenant,
		target_thread,
		&target,
		&[
			(exclusive.as_slice(), target_exclusive),
			(shared.as_slice(), target_shared),
		],
	)
	.await;
	let sibling_receipt = seed_receipt(
		&d,
		storage.path(),
		&tenant,
		sibling_thread,
		&sibling,
		&[(shared.as_slice(), sibling_shared)],
	)
	.await;
	let pool = d.federation.store.pool.fixture_driver();
	sqlx::query("INSERT INTO core_quotas (tenant,used_bytes) VALUES ($1,$2) ON CONFLICT (tenant) DO UPDATE SET used_bytes=$2")
        .bind(&tenant).bind((exclusive.len()+shared.len()) as i64).execute(pool).await.unwrap();
	request_purge(&d, &tenant, &target).await;
	let claimed = node_purge::claim(&d.federation.store)
		.await
		.unwrap()
		.pop()
		.unwrap();

	let exclusive_digest = aidash_server::capabilities::objects::digest(exclusive);
	let shared_digest = aidash_server::capabilities::objects::digest(shared);
	let path = |digest: &str| {
		storage
			.path()
			.join("tenants")
			.join(aidash_server::capabilities::objects::digest(
				tenant.as_bytes(),
			))
			.join("sha256-g")
			.join(&digest[..2])
			.join(&digest[2..4])
			.join(digest)
			.join("g1")
	};
	if unconfirmed {
		// A directory in the object's place cannot be deleted as a file.
		let object = path(&exclusive_digest);
		tokio::fs::remove_file(&object).await.unwrap();
		tokio::fs::create_dir(&object).await.unwrap();
		assert!(
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					node_purge::purge_node(outside, &d.federation.store, claimed).await
				}
			),)
			.await
			.is_err()
		);
		let marked: Vec<(String, i64)> = sqlx::query_as(
			"SELECT digest, storage_generation FROM core_blob_deletions WHERE tenant=$1",
		)
		.bind(&tenant)
		.fetch_all(pool)
		.await
		.unwrap();
		assert_eq!(marked, vec![(exclusive_digest, 1)]);
		let catalogued: Vec<String> =
			sqlx::query_scalar("SELECT digest FROM core_blobs WHERE tenant=$1")
				.bind(&tenant)
				.fetch_all(pool)
				.await
				.unwrap();
		assert_eq!(catalogued, vec![shared_digest]);
		d.finish().await;
		return;
	}
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		node_purge::purge_node(outside, &d.federation.store, claimed).await
	}))
	.await
	.unwrap();
	assert!(!path(&exclusive_digest).exists());
	assert_eq!(tokio::fs::read(path(&shared_digest)).await.unwrap(), shared);
	let refs: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM core_blob_references WHERE tenant=$1 AND record_id=$2",
	)
	.bind(&tenant)
	.bind(target_receipt)
	.fetch_one(pool)
	.await
	.unwrap();
	let surviving: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM core_blob_references WHERE tenant=$1 AND record_id=$2 AND object_id=$3",
	)
	.bind(&tenant)
	.bind(sibling_receipt)
	.bind(sibling_shared)
	.fetch_one(pool)
	.await
	.unwrap();
	let used: i64 = sqlx::query_scalar("SELECT used_bytes FROM core_quotas WHERE tenant=$1")
		.bind(&tenant)
		.fetch_one(pool)
		.await
		.unwrap();
	assert_eq!(refs, 0);
	assert_eq!(surviving, 1);
	assert_eq!(used, shared.len() as i64);
	d.finish().await;
}
