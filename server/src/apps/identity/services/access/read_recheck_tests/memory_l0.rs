//! Run-shape-aware L0 `INDEX.md` injection, byte/line budget ceilings,
//! per-delivered-entry Read Recheck fidelity, and disablement coupling.
use super::*;
use crate::apps::knowledge::{
	repositories::{
		memory_documents::phase2::fences::withdraw,
		memory_lookup::{self as journal, Reader},
	},
	services::memory_lookup::{
		l0::{hydrate_documents, hydrate_l0, start_grant, start_l0},
		local,
	},
};
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_domain::{
	Task, TaskStatus,
	memory::{
		Bank,
		documents::{
			IndexAllocation, MemoryScope, PersonalOwner, ProvenanceRef, SourceRevocationKind,
		},
		l0::{
			DeliveredDocument, NODE_INDEX_PATH, PERSONAL_INDEX_PATH, SHARE_INTENDED_REQUIREMENT,
			TENANT_INDEX_PATH,
		},
		lookup::Lookup,
	},
	registry::{
		Entry,
		bindings::{
			BindingOrigin, BindingSnapshot, QualifiedRef, ResolvedBinding, ResolvedDefinition,
			memory_defaults,
		},
	},
	tool::conductor,
};
use serde_json::json;

fn builtin_snapshot(
	deployment: &str,
	agent_id: &str,
	agent_version: &str,
	remove_default: Vec<&str>,
) -> BindingSnapshot {
	let agent = QualifiedRef {
		registry_deployment: deployment.into(),
		id: agent_id.into(),
		version: agent_version.into(),
	};
	let memory_ref = QualifiedRef {
		registry_deployment: deployment.into(),
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	BindingSnapshot {
		task_model: None,
		schema_version: 1,
		agent: agent.clone(),
		remote: false,
		bindings: vec![ResolvedBinding {
			identity: memory_ref,
			definition: Entry {
				id: memory_defaults::MEMORY_ID.into(),
				version: memory_defaults::VERSION.into(),
				kind: "memory".into(),
				name: Default::default(),
				description: Default::default(),
				capabilities: vec![],
				tags: vec![],
				languages: vec![],
				schema: json!({}),
				config: json!({}),
				installation: None,
				binding_normalization: None,
			},
			digest: String::new(),
			origin: BindingOrigin::Default,
			alias: None,
			narrow: Default::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		}],
		definitions: vec![ResolvedDefinition {
			identity: agent,
			definition: Entry {
				id: agent_id.into(),
				version: agent_version.into(),
				kind: "agent".into(),
				name: Default::default(),
				description: Default::default(),
				capabilities: vec![],
				tags: vec![],
				languages: vec![],
				schema: json!({}),
				config: json!({
					"model": {"id": "model", "version": "1.0.0"},
					"instructions": "test",
					"bindings": [],
					"remove_default": remove_default,
				}),
				installation: None,
				binding_normalization: None,
			},
			digest: String::new(),
		}],
		agent_plugins: vec![],
	}
}

fn task_for(f: &Fixture, share_intended: bool) -> Task {
	let mut requirements = json!({});
	if share_intended {
		requirements[SHARE_INTENDED_REQUIREMENT] = json!(true);
	}
	Task {
		task_model: None,
		id: f.task,
		thread_id: f.thread,
		title: "L0 test".into(),
		description: "Verify Run-shape L0 selection".into(),
		goal: None,
		outcome: None,
		outcome_reason: None,
		status: TaskStatus::Running,
		requirements,
		owner: None,
		created_by: "reader".into(),
		dependencies: vec![],
		parent_id: None,
		started_by_duty: None,
		revision: 1,
		created_at: chrono::Utc::now(),
	}
}

async fn insert_index(
	f: &Fixture,
	id: u128,
	scope_kind: &str,
	node: Option<&str>,
	owner_kind: Option<&str>,
	owner_id: Option<&str>,
	thread_generation: Option<i64>,
	path: &str,
	body: &str,
) -> Uuid {
	let id = Uuid::from_u128(id);
	sqlx::query(
		"INSERT INTO memory_documents(id,tenant,scope_kind,node,owner_kind,owner_id,thread_generation,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,'acme',$2,$3,$4,$5,$6,$7,'index',$7,$8,'convention','unverified',1,false,'{}',now(),now())",
	)
	.bind(id)
	.bind(scope_kind)
	.bind(node)
	.bind(owner_kind)
	.bind(owner_id)
	.bind(thread_generation)
	.bind(path)
	.bind(body)
	.execute(f.driver())
	.await
	.unwrap();
	id
}

async fn insert_source(f: &Fixture, id: u128) -> Uuid {
	let id = Uuid::from_u128(id);
	sqlx::query(
		"INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run',$2,1,'tenant','complete',false,0,'{}')",
	)
	.bind(id)
	.bind(format!("case-{id}"))
	.execute(f.driver())
	.await
	.unwrap();
	id
}

async fn attach_entry_source(f: &Fixture, doc: Uuid, rev: i64, entry_key: &str, source: Uuid) {
	sqlx::query(
		"INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,index_entry_key,source_id,source_revision) VALUES ($1,'acme',$2,$3,$4,$5,1)",
	)
	.bind(Uuid::new_v4())
	.bind(doc)
	.bind(rev)
	.bind(entry_key)
	.bind(source)
	.execute(f.driver())
	.await
	.unwrap();
}

async fn ensure_agent_in_policy(
	f: &Fixture,
	home_node: &str,
	node: &str,
	agent_id: &str,
	version: &str,
) {
	if agent_id == conductor::ID {
		return;
	}
	let agent = aidash_domain::agent_subject(home_node, agent_id, version);
	let (revision, mut raw): (i64, Value) = sqlx::query_as(
		"SELECT revision, document FROM authorization_bundles WHERE tenant = 'acme'",
	)
	.fetch_one(f.driver())
	.await
	.unwrap();
	if raw["subjects"].get(&agent).is_some() {
		return;
	}
	raw["subjects"][&agent] = json!({"kind": "agent", "node": node});
	f.replace_policy(revision, raw).await;
}

async fn run_with_snapshot(
	f: &Fixture,
	agent_id: &str,
	remove_default: Vec<&str>,
) -> aidash_domain::Run {
	let mut run = crate::database::test_root(async |outside| {
		f.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), f.run)
			.await
	})
	.await
	.unwrap();
	let version = if agent_id == conductor::ID {
		conductor::VERSION
	} else {
		"1.0.0"
	};
	run.home_node = format!("{DEPLOYMENT}/{}", run.node);
	run.agent_id = agent_id.into();
	run.agent_version = version.into();
	ensure_agent_in_policy(f, &run.home_node, run.node.as_str(), agent_id, version).await;
	let subject_chain = if agent_id == conductor::ID {
		vec!["reader".to_owned()]
	} else {
		vec![
			"reader".to_owned(),
			aidash_domain::agent_subject(&run.home_node, agent_id, version),
		]
	};
	{
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(f.run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(
						reinhardt::query::Alias::new("home_node"),
						run.home_node.as_str(),
					)
					.value(reinhardt::query::Alias::new("agent_id"), agent_id)
					.value(reinhardt::query::Alias::new("agent_version"), version)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(f.run)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	sqlx::query("UPDATE authorization_execution SET subject_chain = $1 WHERE run_id = $2")
		.bind(&subject_chain)
		.bind(f.run)
		.execute(f.driver())
		.await
		.unwrap();
	run.context.binding_snapshot = Some(Box::new(builtin_snapshot(
		f.store.deployment.as_str(),
		agent_id,
		version,
		remove_default,
	)));
	run
}

async fn set_private_thread_policy(f: &Fixture, current_revision: i64) {
	let run = crate::database::test_root(async |outside| {
		f.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), f.run)
			.await
	})
	.await
	.unwrap();
	let home_node = format!("{DEPLOYMENT}/{}", run.node);
	let bundle = json!({
		"tenant": "acme",
		"subjects": {
			"reader": {"kind": "user"},
			"helper": {"kind": "user"},
			"viewer": {"kind": "user"},
			aidash_domain::agent_subject(&home_node, "agent-b", "1.0.0"): {"kind": "agent", "node": run.node.as_str()},
		},
		"policies": [
			{
				"id": "reader-all",
				"effect": "allow",
				"subjects": {"ids": ["reader", aidash_domain::agent_subject(&home_node, "agent-b", "1.0.0")]},
				"actions": ["*"],
				"resources": {"kinds": ["*"]},
			},
			{
				"id": "others-no-thread",
				"effect": "allow",
				"subjects": {"ids": ["helper", "viewer"]},
				"actions": ["node.use", "memory.read"],
				"resources": {"kinds": ["*"]},
			},
		],
	});
	f.replace_policy(current_revision, bundle).await;
}

#[rstest]
#[tokio::test]
async fn l0_run_shape_separates_individual_cross_agent_share_intended_and_collaborative(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let node = crate::database::test_root(async |outside| {
		f.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), f.run)
			.await
	})
	.await
	.unwrap()
	.node;
	insert_index(
		&f,
		1,
		"tenant",
		None,
		None,
		None,
		None,
		TENANT_INDEX_PATH,
		"tenant-entry",
	)
	.await;
	insert_index(
		&f,
		2,
		"node",
		Some(node.as_str()),
		None,
		None,
		None,
		NODE_INDEX_PATH,
		"node-entry",
	)
	.await;
	insert_index(
		&f,
		3,
		"personal",
		None,
		Some("subject"),
		Some("reader"),
		None,
		PERSONAL_INDEX_PATH,
		"personal-secret",
	)
	.await;

	// Default fixture policy grants helper/viewer thread.read -> collaborative (NO Personal L0).
	let collab_run = run_with_snapshot(&f, "agent-a", vec![]).await;
	let collab = test_root(async |outside| {
		start_l0(outside, &f.store, &collab_run, &task_for(&f, false)).await
	})
	.await
	.unwrap()
	.unwrap();
	let collab_scopes: Vec<_> = collab.content["indexes"]
		.as_array()
		.unwrap()
		.iter()
		.map(|v| v["scope"].as_str().unwrap().to_owned())
		.collect();
	assert_eq!(collab_scopes, vec!["tenant", "node"]);
	assert!(!collab.content.to_string().contains("personal-secret"));

	// Conductor never auto-injects Personal L0 even on a single-user Thread. It
	// still gets the shared scopes.
	set_private_thread_policy(&f, 2).await;
	let conductor_run = run_with_snapshot(&f, conductor::ID, vec![]).await;
	let cond = test_root(async |outside| {
		start_l0(outside, &f.store, &conductor_run, &task_for(&f, false)).await
	})
	.await
	.unwrap()
	.unwrap();
	let cond = cond.content.to_string();
	assert!(cond.contains("tenant-entry") && cond.contains("node-entry"));
	assert!(!cond.contains("personal-secret"));
	let without_lookup = run_with_snapshot(&f, conductor::ID, vec!["memory_lookup"]).await;
	assert!(
		test_root(async |outside| start_l0(
			outside,
			&f.store,
			&without_lookup,
			&task_for(&f, false)
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);

	// Share-intended mode omits Personal L0 even on a single-user Thread.
	let private_run = run_with_snapshot(&f, "agent-b", vec![]).await;
	let shared = test_root(async |outside| {
		start_l0(outside, &f.store, &private_run, &task_for(&f, true)).await
	})
	.await
	.unwrap()
	.unwrap();
	assert!(!shared.content.to_string().contains("personal-secret"));

	// node_readable Thread omits Personal L0 even when policy lists only reader.
	{
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(f.thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("node_readable"), true)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(f.thread)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let node_shared = test_root(async |outside| {
		start_l0(outside, &f.store, &private_run, &task_for(&f, false)).await
	})
	.await
	.unwrap()
	.unwrap();
	assert!(!node_shared.content.to_string().contains("personal-secret"));
	{
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(f.thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("node_readable"), false)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(f.thread)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Before Personal L0 is delivered, viewer passes Read Recheck on L0 reads.
	let viewer_cred = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "viewer", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap();
	let viewer_actor = test_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.authenticate(outside, &viewer_cred.token)
		.await
	})
	.await
	.unwrap();
	let crate::authorization::identity::Actor::Subject(viewer_id) = viewer_actor else {
		panic!("subject credential");
	};
	let mut access = Access::begin(&f.store, &viewer_id).await.unwrap();
	let allowed_before = crate::apps::knowledge::services::memory_lookup::visible(
		&mut access,
		crate::apps::knowledge::repositories::memory_lookup::Reader::Run(f.run),
		None,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	assert!(allowed_before);

	// Individual Run across a different Agent receives Tenant -> Node -> Personal.
	let individual = test_root(async |outside| {
		start_l0(outside, &f.store, &private_run, &task_for(&f, false)).await
	})
	.await
	.unwrap()
	.unwrap();
	let scopes: Vec<_> = individual.content["indexes"]
		.as_array()
		.unwrap()
		.iter()
		.map(|v| v["scope"].as_str().unwrap().to_owned())
		.collect();
	assert_eq!(scopes, vec!["tenant", "node", "personal"]);
	assert!(individual.content.to_string().contains("personal-secret"));

	// Cross-user Read Recheck refuses once Personal L0 was delivered.
	let mut access = Access::begin(&f.store, &viewer_id).await.unwrap();
	let allowed_after = crate::apps::knowledge::services::memory_lookup::visible(
		&mut access,
		crate::apps::knowledge::repositories::memory_lookup::Reader::Run(f.run),
		None,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	assert!(!allowed_after);
}

#[rstest]
#[tokio::test]
async fn l0_duty_uses_duty_thread_generation_and_rotates_on_replacement(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let node = crate::database::test_root(async |outside| {
		f.store
			.run(outside, &TenancyScope::tenant("acme").unwrap(), f.run)
			.await
	})
	.await
	.unwrap()
	.node;
	let duty_id = Uuid::new_v4();
	let old_gen = PersonalOwner::duty_thread_generation(f.thread);
	let new_thread = Uuid::new_v4();
	let new_gen = PersonalOwner::duty_thread_generation(new_thread);
	assert_ne!(old_gen, new_gen);

	sqlx::query(
		"INSERT INTO duties(id,tenant,thread_id,origin_thread_id,requester,credential_id,title,mission,procedure,max_lateness_seconds,pause_after_failures,anchor,created_at,updated_at) VALUES ($1,'acme',$2,$2,'reader',$3,'D','M','P',3600,3,NOW(),NOW(),NOW())",
	)
	.bind(duty_id)
	.bind(f.thread)
	.bind(f.identity.credential_id)
	.execute(f.driver())
	.await
	.unwrap();

	insert_index(
		&f,
		10,
		"personal",
		None,
		Some("subject"),
		Some("reader"),
		None,
		PERSONAL_INDEX_PATH,
		"requester-personal",
	)
	.await;
	insert_index(
		&f,
		11,
		"personal",
		None,
		Some("duty"),
		Some(&duty_id.to_string()),
		Some(old_gen),
		PERSONAL_INDEX_PATH,
		"duty-gen-1",
	)
	.await;
	insert_index(
		&f,
		12,
		"personal",
		None,
		Some("duty"),
		Some(&duty_id.to_string()),
		Some(new_gen),
		PERSONAL_INDEX_PATH,
		"duty-gen-2",
	)
	.await;
	insert_index(
		&f,
		13,
		"node",
		Some(node.as_str()),
		None,
		None,
		None,
		NODE_INDEX_PATH,
		"node-shared",
	)
	.await;

	let run = run_with_snapshot(&f, "agent-d", vec![]).await;
	let l0 =
		test_root(async |outside| start_l0(outside, &f.store, &run, &task_for(&f, false)).await)
			.await
			.unwrap()
			.unwrap();
	let text = l0.content.to_string();
	assert!(text.contains("duty-gen-1"));
	assert!(text.contains("node-shared"));
	assert!(!text.contains("requester-personal"));
	assert!(!text.contains("duty-gen-2"));
}

#[rstest]
#[tokio::test]
async fn l0_tracks_per_delivered_entry_provenance_and_unions_later_reads(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let source_a = insert_source(&f, 101).await;
	let source_b = insert_source(&f, 102).await;
	let body = format!(
		"- alpha: {}\n- beta: {}",
		"a".repeat(15 * 1024),
		"b".repeat(15 * 1024)
	);
	let doc = insert_index(
		&f,
		20,
		"tenant",
		None,
		None,
		None,
		None,
		TENANT_INDEX_PATH,
		&body,
	)
	.await;
	attach_entry_source(&f, doc, 1, "alpha", source_a).await;
	attach_entry_source(&f, doc, 1, "beta", source_b).await;

	let run = run_with_snapshot(&f, "agent-a", vec![]).await;
	let l0 =
		test_root(async |outside| start_l0(outside, &f.store, &run, &task_for(&f, false)).await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(l0.content["truncated"], json!(true));
	assert!(l0.content["truncation_note"].is_string());
	assert!(l0.content["bytes"].as_u64().unwrap() as usize <= IndexAllocation::MAX_BYTES);
	assert_eq!(
		l0.content["budget_bytes"],
		json!(IndexAllocation::MAX_BYTES)
	);
	assert_eq!(
		l0.content["budget_lines"],
		json!(IndexAllocation::MAX_LINES)
	);
	assert_eq!(l0.content["omitted_count"], json!(1));
	assert!(l0.content.get("total_tokens").is_none());
	assert_eq!(l0.documents[0].entry_indices, vec![0]);

	// Revoking undelivered Entry B MUST NOT fail Read Recheck for Entry A.
	sqlx::query(
		"UPDATE memory_sources SET status='revoked', revocation_kind='deletion', do_not_relearn=true WHERE id=$1",
	)
	.bind(source_b)
	.execute(f.driver())
	.await
	.unwrap();
	f.recheck().await.unwrap();

	// Purging snapshot history MUST NOT break Read Recheck either.
	sqlx::query("DELETE FROM memory_document_versions WHERE document_id=$1")
		.bind(doc)
		.execute(f.driver())
		.await
		.unwrap();
	f.recheck().await.unwrap();

	// Later explicit memory_read of the full INDEX unions Entry B provenance,
	// so Read Recheck now detects revoked source_b.
	sqlx::query(
		"UPDATE memory_sources SET status='complete', revocation_kind=NULL, do_not_relearn=false WHERE id=$1",
	)
	.bind(source_b)
	.execute(f.driver())
	.await
	.unwrap();
	let (read_req, ere) = Lookup::parse(
		"memory_read",
		json!({"scope": "tenant", "path": TENANT_INDEX_PATH}),
	)
	.unwrap();
	test_root(async |outside| local(outside, &f.store, &run, read_req, ere).await)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE memory_sources SET status='revoked', revocation_kind='deletion', do_not_relearn=true WHERE id=$1",
	)
	.bind(source_b)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(f.recheck().await.is_err());
}

async fn withdraw_source(f: &Fixture, source: Uuid) {
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	withdraw(&mut tx, "acme", source, SourceRevocationKind::Deletion)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn withdrawing_an_undelivered_entry_keeps_the_delivered_ones(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let delivered = insert_source(&f, 111).await;
	let omitted = insert_source(&f, 112).await;
	let body = format!(
		"- alpha: {}\n- beta: {}",
		"a".repeat(15 * 1024),
		"b".repeat(15 * 1024)
	);
	let doc = insert_index(
		&f,
		21,
		"tenant",
		None,
		None,
		None,
		None,
		TENANT_INDEX_PATH,
		&body,
	)
	.await;
	attach_entry_source(&f, doc, 1, "alpha", delivered).await;
	attach_entry_source(&f, doc, 1, "beta", omitted).await;
	let run = run_with_snapshot(&f, "agent-a", vec![]).await;
	let l0 =
		test_root(async |outside| start_l0(outside, &f.store, &run, &task_for(&f, false)).await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(l0.documents[0].entry_indices, vec![0]);

	// The withdrawal retires the whole index revision and builds a new one.
	withdraw_source(&f, omitted).await;
	let retired: bool = sqlx::query_scalar("SELECT revoked FROM memory_documents WHERE id=$1")
		.bind(doc)
		.fetch_one(f.driver())
		.await
		.unwrap();
	assert!(retired);
	f.recheck().await.unwrap();
	let mut asked = l0.documents.clone();
	asked[0].entry_indices.push(1);
	let hydrated = test_root(async |outside| hydrate_l0(outside, &f.store, &run, &asked).await)
		.await
		.unwrap();
	assert_eq!(hydrated["status"], "ready");
	let hydrated = hydrated.to_string();
	assert!(hydrated.contains("- alpha: ") && !hydrated.contains("- beta: "));

	withdraw_source(&f, delivered).await;
	assert!(f.recheck().await.is_err());
}

#[rstest]
#[tokio::test]
async fn a_grant_rehydrates_only_what_its_home_recorded(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let shared = insert_index(
		&f,
		22,
		"tenant",
		None,
		None,
		None,
		None,
		TENANT_INDEX_PATH,
		"- alpha: one\n- beta: two\n- gamma: three",
	)
	.await;
	let unread = insert_index(
		&f,
		23,
		"node",
		Some(node.as_str()),
		None,
		None,
		None,
		NODE_INDEX_PATH,
		"- delta: four",
	)
	.await;
	let sources = [
		insert_source(&f, 121).await,
		insert_source(&f, 122).await,
		insert_source(&f, 123).await,
	];
	let personal = insert_index(
		&f,
		24,
		"personal",
		None,
		Some("subject"),
		Some("reader"),
		None,
		PERSONAL_INDEX_PATH,
		"- epsilon: five",
	)
	.await;
	// `alpha` and `beta` rest on the same source, and only one was sent.
	attach_entry_source(&f, shared, 1, "alpha", sources[0]).await;
	attach_entry_source(&f, shared, 1, "beta", sources[0]).await;
	attach_entry_source(&f, shared, 1, "gamma", sources[1]).await;
	attach_entry_source(&f, personal, 1, "epsilon", sources[0]).await;
	attach_entry_source(&f, unread, 1, "delta", sources[2]).await;
	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(f.task).bind(f.thread).bind(node.as_str()).bind(f.identity.credential_id).execute(f.driver()).await.unwrap();

	// The Home sent `alpha` at the start. The Run read the other indexes later
	// with a lookup tool. The receiver asks for everything it can name.
	let own = MemoryScope::Personal(PersonalOwner::Subject("reader".into()));
	let asked = [
		(shared, MemoryScope::Tenant, vec![0, 1, 2]),
		(unread, MemoryScope::Node(node.clone()), vec![0]),
		(personal, own, vec![0]),
	]
	.map(|(document_id, scope, entry_indices)| DeliveredDocument {
		document_id,
		revision: 1,
		scope,
		path: TENANT_INDEX_PATH.into(),
		entry_indices,
		truncated: false,
		omitted_count: 0,
	});
	let mut access = f.access().await;
	let mut sent = vec![];
	for (delivered, source) in asked.iter().zip([sources[0], sources[2], sources[0]]) {
		journal::record(
			&mut **access.tx,
			"acme",
			Reader::Grant(grant),
			delivered.document_id,
			1,
			&delivered.scope,
			&[ProvenanceRef {
				source_id: source,
				source_revision: 1,
				grant_id: None,
			}],
		)
		.await
		.unwrap();
		if delivered.document_id != unread {
			sent.push(DeliveredDocument {
				entry_indices: vec![0],
				..delivered.clone()
			});
		}
	}
	journal::fix_start(&mut **access.tx, "acme", grant, &sent)
		.await
		.unwrap();
	let bank = Bank {
		home: format!("{DEPLOYMENT}/{node}"),
		tenant: "acme".into(),
		thread: f.thread,
		participant: Some(Uuid::new_v4()),
	};
	let content = hydrate_documents(
		&mut access,
		Reader::Grant(grant),
		Some(&bank),
		false,
		&asked,
	)
	.await
	.unwrap();
	access.finish(Ok(())).await.unwrap();
	assert_eq!(content["status"], "ready");
	let text = content.to_string();
	assert!(text.contains("- alpha: one"), "{text}");
	for hidden in ["beta", "gamma", "delta", "epsilon"] {
		assert!(!text.contains(hidden), "{text}");
	}
}

/// The receiver can lose the first answer and send the request again.
#[rstest]
#[case::with_rows(true)]
#[case::empty(false)]
#[tokio::test]
async fn a_repeated_start_of_a_grant_adds_nothing_to_the_first_one(
	#[case] listed: bool,
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(f.task).bind(f.thread).bind(node.as_str()).bind(f.identity.credential_id).execute(f.driver()).await.unwrap();
	let bank = Bank {
		home: format!("{DEPLOYMENT}/{node}"),
		tenant: "acme".into(),
		thread: f.thread,
		participant: Some(Uuid::new_v4()),
	};
	let start = async || {
		let mut access = f.access().await;
		let memory = start_grant(&mut access, grant, &bank).await;
		access.finish(memory).await.unwrap()
	};
	let kept = insert_source(&f, 131).await;
	if listed {
		let shared = insert_index(
			&f,
			25,
			"tenant",
			None,
			None,
			None,
			None,
			TENANT_INDEX_PATH,
			"- alpha: one",
		)
		.await;
		attach_entry_source(&f, shared, 1, "alpha", kept).await;
	}
	let first = start().await;
	assert_eq!(first.content.to_string().contains("- alpha: one"), listed);

	// Another index gets its first row before the request comes again.
	insert_index(
		&f,
		26,
		"node",
		Some(node.as_str()),
		None,
		None,
		None,
		NODE_INDEX_PATH,
		"- delta: four",
	)
	.await;
	let second = start().await;
	assert_eq!(second.documents, first.documents);
	assert_eq!(second.content, first.content);

	// The fixed rows still follow what the Run may read now.
	withdraw_source(&f, kept).await;
	let third = start().await;
	assert_eq!(third.documents, first.documents);
	let text = third.content.to_string();
	assert!(!text.contains("alpha") && !text.contains("delta"), "{text}");
}

#[rstest]
#[tokio::test]
async fn l0_stops_when_memory_lookup_is_disabled_by_tenant_or_agent(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	insert_index(
		&f,
		30,
		"tenant",
		None,
		None,
		None,
		None,
		TENANT_INDEX_PATH,
		"tenant-entry",
	)
	.await;

	// Agent exclusion stops L0 without touching Tenant settings.
	let excluded = run_with_snapshot(&f, "agent-a", vec!["memory_lookup"]).await;
	assert!(
		test_root(
			async |outside| start_l0(outside, &f.store, &excluded, &task_for(&f, false)).await
		)
		.await
		.unwrap()
		.is_none()
	);

	// Enabled Run gets L0 initially.
	let active = run_with_snapshot(&f, "agent-a", vec![]).await;
	let l0 =
		test_root(async |outside| start_l0(outside, &f.store, &active, &task_for(&f, false)).await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(l0.content["status"], "ready");

	// Disabling Memory Lookup at Tenant level stops both new L0 and live hydration.
	sqlx::query(
		"INSERT INTO tenant_execution_settings(tenant,lease_recovery_limit,revision,updated_at,updated_by,disabled_preinstalled_tools) VALUES('acme',5,1,now(),'reader','[\"aidash.memory_lookup\"]')",
	)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(
		test_root(async |outside| start_l0(outside, &f.store, &active, &task_for(&f, false)).await)
			.await
			.unwrap()
			.is_none()
	);
	let (read_req, ere) = Lookup::parse(
		"memory_read",
		json!({"scope": "tenant", "path": TENANT_INDEX_PATH}),
	)
	.unwrap();
	assert!(
		test_root(async |outside| local(outside, &f.store, &active, read_req, ere).await)
			.await
			.is_err()
	);
	for tool in [
		"aidash.memory_list",
		"aidash.memory_grep",
		"aidash.memory_read",
	] {
		assert!(aidash_domain::tool::preinstalled::disabled(
			tool,
			&["aidash.memory_lookup".into()],
		));
	}
	assert_eq!(
		test_root(async |outside| hydrate_l0(outside, &f.store, &active, &l0.documents).await)
			.await
			.unwrap()["status"],
		"disabled"
	);
}
