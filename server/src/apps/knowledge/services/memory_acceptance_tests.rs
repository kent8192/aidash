//! Automated E2E acceptance verification suite and PostgreSQL benchmark runners
//! for Issue #1980 (ADR 0196 A1, ADR 0217, ADR 0218 all 15 failure scenarios,
//! and ADR 0219 five-state Context Journal lifecycle).
//!
//! Scenario coverage matrix (see sibling modules `adr0218`, `adr0219`, `benchmarks`):
//! - Benchmarks (non-RAG `Memory Lookup` vs provisional `Memory Semantic Search`):
//!   `benchmarks::pg_benchmark_smoke_1k_episodes_compares_lookup_and_semantic`
//!   `benchmarks::pg_benchmark_scale_10k_episodes` (`#[ignore]`)
//!   `benchmarks::pg_benchmark_scale_100k_episodes` (`#[ignore]`)
//! - ADR 0218 (all 15 table scenarios + Duty/Remote/Dreaming extras):
//!   1. `adr0218::adr0218_01_prompt_injection_verified_refused_and_host_confirmation_bound`
//!   2. `adr0218::adr0218_02_admin_run_restricted_hr_drive_and_thread_blocked_for_amend_and_promotion`
//!   3. `adr0218::adr0218_03_collaborative_conductor_share_intended_omit_personal_and_per_entry_l0_recheck`
//!   4. `adr0218::adr0218_04_independent_sibling_grants_unshare_node_a_preserves_personal_and_node_b`
//!   5. `adr0218::adr0218_05_source_deletion_during_phase2_rejects_inflight_publication`
//!   6. `adr0218::adr0218_06_memory_read_explicit_revoked_revision_refused`
//!   7. `adr0218::adr0218_07_verified_amendment_survives_phase2_regeneration_and_compression`
//!   8. `adr0218::adr0218_08_large_run_early_offloaded_fact_extracted_via_parallel_journal_slices`
//!   9. `adr0218::adr0218_09_disabling_memory_lookup_stops_l0_lookup_and_semantic_search`
//!   10. `adr0218::adr0218_10_disabling_memory_edit_stops_edits_while_dreaming_continues`
//!   11. `adr0218::adr0218_11_mid_pagination_edit_and_revocation_reauthorizes_cleanly`
//!   12. `adr0218::adr0218_12_external_recovery_store_disconnect_fails_closed_single_cell`
//!       (NOTE: multi-Cell replication / cross-Cell watermark staleness is deferred per ADR 0218.)
//!   13. `adr0218::adr0218_13_erased_source_revokes_candidate_and_records_pr12_fence_hook`
//!       (NOTE: PR 12 approved Skill/Playbook suspension attaches to `phase2::fences::withdraw` on `Kind::Erasure`.)
//!   14. `adr0218::adr0218_14_snapshot_history_purge_preserves_active_run_read_recheck`
//!   15. `adr0218::adr0218_15_backup_restore_after_erasure_and_unshare_blocked_by_external_fence`
//!   + `adr0218::adr0218_extra_duty_generation_rotation_and_remote_grant_partition_isolation`
//!   + `adr0218::adr0218_extra_personal_dreaming_billing_pin_and_budget_deferral`
//! - ADR 0219 (Context Journal lifecycle, evidence protection, archive, erasure):
//!   - `adr0219::adr0219_five_state_lifecycle_active_closed_archived_expired_and_erased`
//!   - `adr0219::adr0219_work_queue_and_subnode_protection_and_finalized_proof_survival`
//!   - `adr0219::adr0219_mandatory_archive_precedence_over_hard_ttl_on_storage_failure`
//!   - `adr0219::adr0219_ordered_erasure_preempts_active_run_and_blocks_relearning`
use crate::{
	Error,
	apps::{
		execution::test_database::{DatabaseFixture, fixture_scratch_space},
		knowledge::{
			models::memory_documents::{MemoryDocument, MemoryDocumentVersion, MemorySource},
			repositories::{
				memory_documents::{Address, Audit, phase2, version},
				recovery::FileRecovery,
			},
		},
	},
	authorization::{
		Authorization,
		identity::{Actor, SubjectIdentity},
	},
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	Run, Task, TaskStatus,
	identity::execution::ExecutionGrant,
	memory::documents::{DocumentKind, DocumentPath, MemoryScope, ProvenanceRef},
	nodes::{DeploymentId, NodeName},
	registry::{
		Entry,
		bindings::{
			BindingOrigin, BindingSnapshot, QualifiedRef, ResolvedBinding, ResolvedDefinition,
			memory_defaults,
		},
	},
	run_state::{ReadyState, RecoveryState, RunState, TerminalState},
	tool::conductor,
};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

pub(crate) const TENANT: &str = "acme";
pub(crate) const DEPLOYMENT: &str = "aidash://acceptance-fixture";

pub(crate) struct Fixture {
	pub _db: DatabaseFixture,
	pub store: Store,
	pub recovery_dir: PathBuf,
	pub node_a: NodeName,
	pub node_b: NodeName,
	pub alice: SubjectIdentity,
	pub bob: SubjectIdentity,
	pub admin: SubjectIdentity,
}

impl Fixture {
	pub fn driver(&self) -> &sqlx::PgPool {
		self.store.pool.fixture_driver()
	}

	pub fn tenancy(&self) -> TenancyScope {
		TenancyScope::tenant(TENANT).unwrap()
	}

	pub fn alice_actor(&self) -> Actor {
		Actor::Subject(self.alice.clone())
	}

	pub fn admin_actor(&self) -> Actor {
		Actor::Subject(self.admin.clone())
	}

	pub async fn set_policy(&self, expected_revision: i64, bundle: Value) {
		Authorization {
			pool: self.store.pool.clone(),
		}
		.replace(
			TENANT,
			expected_revision,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	}

	pub async fn policy_revision_and_doc(&self) -> (i64, Value) {
		sqlx::query_as("SELECT revision, document FROM authorization_bundles WHERE tenant = $1")
			.bind(TENANT)
			.fetch_one(self.driver())
			.await
			.unwrap()
	}

	pub async fn ensure_agent_subject(&self, node: &NodeName, agent_id: &str, version: &str) {
		if agent_id == conductor::ID {
			return;
		}
		let home_node = format!("{DEPLOYMENT}/{node}");
		let subject = aidash_domain::agent_subject(&home_node, agent_id, version);
		let (rev, mut doc) = self.policy_revision_and_doc().await;
		if doc["subjects"].get(&subject).is_some() {
			return;
		}
		doc["subjects"][&subject] = json!({"kind": "agent", "node": node.as_str()});
		doc["policies"].as_array_mut().unwrap().push(json!({
			"id": format!("agent-{agent_id}-{version}-allow"),
			"effect": "allow",
			"subjects": {"ids": [subject]},
			"actions": ["node.read", "node.use", "thread.read", "task.read", "run.read", "message.read", "memory.read", "memory.write"],
			"resources": {"kinds": ["node", "tenant", "thread", "task", "run", "message", "memory"]}
		}));
		self.set_policy(rev, doc).await;
	}

	pub async fn create_run_with_agent(
		&self,
		owner: &SubjectIdentity,
		node: &NodeName,
		agent_id: &str,
		agent_version: &str,
		phase: &str,
		node_readable: bool,
	) -> (Uuid, Uuid, Run, Task) {
		self.ensure_agent_subject(node, agent_id, agent_version)
			.await;
		let driver = self.driver();
		let thread = Uuid::new_v4();
		let scratch = fixture_scratch_space(driver, TENANT, node.as_str(), &owner.subject).await;
		sqlx::query(
			"INSERT INTO threads (id,tenant,node,title,revision,scratch_space_id,created_by,node_readable) VALUES ($1,$2,$3,'Acceptance',1,$4,$5,$6)",
		)
		.bind(thread)
		.bind(TENANT)
		.bind(node.as_str())
		.bind(scratch)
		.bind(&owner.subject)
		.bind(node_readable)
		.execute(driver)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO authorization_threads (thread_id,tenant,owner_subject) VALUES ($1,$2,$3)",
		)
		.bind(thread)
		.bind(TENANT)
		.bind(&owner.subject)
		.execute(driver)
		.await
		.unwrap();
		let task_id = Uuid::new_v4();
		let task_status = if phase == "COMPLETED" {
			"COMPLETED"
		} else {
			"RUNNING"
		};
		let task_owner = (task_status == "RUNNING").then_some(owner.subject.as_str());
		sqlx::query(
			"INSERT INTO tasks (id,tenant,thread_id,title,description,status,owner,revision,created_by) VALUES ($1,$2,$3,'Acceptance task','Acceptance task',$4,$5,1,$6)",
		)
		.bind(task_id)
		.bind(TENANT)
		.bind(thread)
		.bind(task_status)
		.bind(task_owner)
		.bind(&owner.subject)
		.execute(driver)
		.await
		.unwrap();
		let run_id = Uuid::new_v4();
		let state = match phase {
			"COMPLETED" => RunState::Completed(TerminalState {}),
			"FAILED" => RunState::Failed(TerminalState {}),
			"CANCELLED" => RunState::Cancelled(TerminalState {}),
			_ => RunState::Ready(ReadyState {}),
		};
		let pending = aidash_domain::run_state::encode(&state, &RecoveryState::default()).unwrap();
		let home_node = format!("{DEPLOYMENT}/{node}");
		sqlx::query(
			"INSERT INTO task_executions (id,tenant,task_id,thread_id,node,home_node,agent_id,agent_version,phase,pending,revision) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,1)",
		)
		.bind(run_id)
		.bind(TENANT)
		.bind(task_id)
		.bind(thread)
		.bind(node.as_str())
		.bind(&home_node)
		.bind(agent_id)
		.bind(agent_version)
		.bind(phase)
		.bind(pending)
		.execute(driver)
		.await
		.unwrap();
		let chain = if agent_id == conductor::ID {
			vec![owner.subject.clone()]
		} else {
			vec![
				owner.subject.clone(),
				aidash_domain::agent_subject(&home_node, agent_id, agent_version),
			]
		};
		let mut tx = self.store.pool.begin(&self.tenancy()).await.unwrap();
		crate::apps::identity::repositories::admission::persist_grant_in(
			&mut *tx,
			&ExecutionGrant {
				run_id,
				task_id,
				thread_id: thread,
				tenant: TENANT.into(),
				credential_id: owner.credential_id,
				root_subject: owner.subject.clone(),
				subject_chain: chain,
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let mut run = self.store.run(&self.tenancy(), run_id).await.unwrap();
		run.home_node = home_node;
		run.context.binding_snapshot = Some(Box::new(builtin_snapshot(
			self.store.deployment.as_str(),
			agent_id,
			agent_version,
			vec![],
		)));
		let task = Task {
			task_model: None,
			id: task_id,
			thread_id: thread,
			title: "Acceptance task".into(),
			description: "Acceptance task".into(),
			goal: None,
			outcome: None,
			outcome_reason: None,
			status: if phase == "COMPLETED" {
				TaskStatus::Completed
			} else {
				TaskStatus::Running
			},
			requirements: json!({}),
			owner: task_owner.map(str::to_owned),
			created_by: owner.subject.clone(),
			dependencies: vec![],
			parent_id: None,
			started_by_duty: None,
			revision: 1,
			created_at: chrono::Utc::now(),
		};
		(thread, run_id, run, task)
	}

	pub async fn insert_source(
		&self,
		scope_kind: &str,
		source_kind: &str,
		revision: i64,
		metadata: Value,
	) -> ProvenanceRef {
		let id = Uuid::new_v4();
		let mut tx = self.store.pool.begin(&self.tenancy()).await.unwrap();
		MemorySource::objects()
			.insert_with_executor(
				&mut *tx,
				&MemorySource {
					id,
					tenant: TENANT.into(),
					source_kind: source_kind.into(),
					source_key: id.to_string(),
					source_revision: revision,
					scope_kind: scope_kind.into(),
					status: "complete".into(),
					revocation_kind: None,
					grant_id: None,
					do_not_relearn: false,
					fence_epoch: 0,
					metadata: metadata.into(),
				},
			)
			.await
			.map_err(FrameworkError::from)
			.unwrap();
		tx.commit().await.unwrap();
		ProvenanceRef {
			source_id: id,
			source_revision: revision,
			grant_id: None,
		}
	}

	pub async fn insert_document(
		&self,
		scope: &MemoryScope,
		path: &str,
		kind: DocumentKind,
		title: &str,
		body: &str,
		keyed_sources: &[(Option<&str>, ProvenanceRef)],
	) -> MemoryDocument {
		let mut tx = self.store.pool.begin(&self.tenancy()).await.unwrap();
		let doc = Address {
			tenant: TENANT,
			scope,
			path: &DocumentPath::parse(path).unwrap(),
		}
		.row(kind, title, body);
		MemoryDocument::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.map_err(FrameworkError::from)
			.unwrap();
		MemoryDocumentVersion::objects()
			.insert_with_executor(
				&mut *tx,
				&version(
					&doc,
					Audit {
						editor_kind: "host",
						reason: "acceptance seed",
						idempotency_key: "seed",
					},
				),
			)
			.await
			.map_err(FrameworkError::from)
			.unwrap();
		for (key, proof) in keyed_sources {
			phase2::record(&mut tx, &doc, *key, &[*proof].into_iter().collect())
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
		doc
	}

	pub async fn set_disabled_preinstalled(&self, tools: Value) {
		let existing: Option<i64> =
			sqlx::query_scalar("SELECT revision FROM tenant_execution_settings WHERE tenant = $1")
				.bind(TENANT)
				.fetch_optional(self.driver())
				.await
				.unwrap();
		match existing {
			Some(rev) => {
				sqlx::query(
					"UPDATE tenant_execution_settings SET disabled_preinstalled_tools = $2, revision = $3, updated_at = now() WHERE tenant = $1",
				)
				.bind(TENANT)
				.bind(tools)
				.bind(rev + 1)
				.execute(self.driver())
				.await
				.unwrap();
			}
			None => {
				sqlx::query(
					"INSERT INTO tenant_execution_settings (tenant,lease_recovery_limit,revision,updated_at,updated_by,disabled_preinstalled_tools) VALUES ($1,5,1,now(),'admin',$2)",
				)
				.bind(TENANT)
				.bind(tools)
				.execute(self.driver())
				.await
				.unwrap();
			}
		}
	}
}

pub(crate) fn builtin_snapshot(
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

pub(crate) async fn setup(db: DatabaseFixture, storage_dir: Option<PathBuf>) -> Fixture {
	let recovery_dir = db.recovery_directory.path().join("acceptance");
	let external = FileRecovery::new(recovery_dir.clone(), DEPLOYMENT.into()).unwrap();
	external.initialize(&[]).await.unwrap();
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap()
	.with_memory_recovery(Some(Arc::new(external)));
	if let Some(storage) = storage_dir {
		store.capabilities = crate::capabilities::Runtime::new(crate::capabilities::Profile {
			storage,
			..Default::default()
		})
		.unwrap();
	}
	let driver = store.pool.fixture_driver().clone();
	let node_a = NodeName::derived("alpha");
	let node_b = NodeName::derived("beta");
	sqlx::query(
		"INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ($1,false,clock_timestamp(),'deployment_administrator')",
	)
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
		sqlx::query(
			"INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,$2,$3,$4,clock_timestamp(),'deployment_administrator')",
		)
		.bind(node.as_str())
		.bind(TENANT)
		.bind(label)
		.bind(is_default)
		.execute(&driver)
		.await
		.unwrap();
	}
	let mut admin_actions: Vec<&str> =
		aidash_domain::identity::tenant_administration::ADMINISTRATION_ACTIONS.to_vec();
	admin_actions.extend([
		"node.read",
		"node.use",
		"node.administer",
		"thread.create",
		"memory.read",
		"memory.write",
	]);
	let own_thread_policy = |id: &str, subject: &str| {
		json!({
			"id": id,
			"effect": "allow",
			"subjects": {"ids": [subject]},
			"actions": ["thread.read", "task.read", "run.read", "message.read", "memory.read"],
			"resources": {"kinds": ["thread", "task", "run", "message", "memory"]},
			"condition": {
				"op": "eq",
				"left": {"source": "resource", "path": "/owner"},
				"right": {"source": "literal", "value": subject}
			}
		})
	};
	let policy = json!({
		"tenant": TENANT,
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"},
			"admin": {"kind": "user"}
		},
		"policies": [
			{
				"id": "admin-tenant-admin",
				"effect": "allow",
				"subjects": {"ids": ["admin"]},
				"actions": admin_actions,
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "members-use",
				"effect": "allow",
				"subjects": {"ids": ["alice", "bob"]},
				"actions": ["node.read", "node.use", "thread.create", "memory.read", "memory.write"],
				"resources": {"kinds": ["node", "tenant", "memory"]}
			},
			own_thread_policy("alice-threads", "alice"),
			own_thread_policy("bob-threads", "bob"),
			own_thread_policy("admin-threads", "admin")
		]
	});
	Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		TENANT,
		0,
		serde_json::from_value(policy).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let mk_id = |subject: &'static str, seed: u8| {
		let driver = driver.clone();
		async move {
			let cred = Uuid::new_v4();
			sqlx::query(
				"INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,$2,$3,$4,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')",
			)
			.bind(cred)
			.bind(TENANT)
			.bind(subject)
			.bind(vec![seed; 32])
			.execute(&driver)
			.await
			.unwrap();
			SubjectIdentity {
				http_session: None,
				credential_id: cred,
				tenant: TENANT.into(),
				subject: subject.into(),
			}
		}
	};
	let alice = mk_id("alice", 11).await;
	let bob = mk_id("bob", 22).await;
	let admin = mk_id("admin", 33).await;
	Fixture {
		_db: db,
		store,
		recovery_dir,
		node_a,
		node_b,
		alice,
		bob,
		admin,
	}
}

mod adr0218;
mod adr0219;
mod benchmarks;
