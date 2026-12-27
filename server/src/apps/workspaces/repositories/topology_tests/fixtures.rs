//! Shared database fixture helpers for topology projection, replay, and request tests.
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		execution::{
			models::subnode_journal::{Append, Stream},
			test_database::DatabaseFixture,
		},
		workspaces::models::Message as MessageRecord,
	},
	authorization::{Authorization, identity::SubjectIdentity},
	database::native,
	store::{Store, ThreadInsert},
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	Message, NewTask, RunMetadata,
	nodes::{DeploymentId, NodeName},
	topology::{
		ALL_PARTICIPANTS,
		journal::{AppliedTopology, Change, Command, Route},
		migration::Record as MigrationRecord,
	},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, IntoValue, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) struct FixtureEnv {
	pub tenancy: TenancyScope,
	pub store: Store,
	pub authorization: Authorization,
	pub alice: SubjectIdentity,
	pub bob: SubjectIdentity,
	pub node: NodeName,
	pub tenant: String,
}

impl FixtureEnv {
	pub async fn new(database: &DatabaseFixture, tenant: &str) -> Self {
		let tenancy = database.tenant(tenant).await;
		let pool = database.pool().await;
		let deployment = DeploymentId::parse("aidash://topology-test").unwrap();
		let store = Store::from_pool(pool.fixture_driver().clone(), deployment)
			.await
			.unwrap();
		let authorization = Authorization { pool };
		let bundle = serde_json::from_value(json!({
			"tenant": tenant,
			"subjects": {
				"alice": {"kind": "user"},
				"bob": {"kind": "user"}
			},
			"policies": [{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			}]
		}))
		.unwrap();
		authorization
			.replace(tenant, 0, bundle, "fixture")
			.await
			.unwrap();
		let alice_cred = test_root(async |outside| {
			authorization
				.issue_credential(outside, tenant, "alice", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let bob_cred = test_root(async |outside| {
			authorization
				.issue_credential(outside, tenant, "bob", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let alice = SubjectIdentity {
			http_session: None,
			credential_id: alice_cred.credential.id,
			tenant: tenant.into(),
			subject: "alice".into(),
		};
		let bob = SubjectIdentity {
			http_session: None,
			credential_id: bob_cred.credential.id,
			tenant: tenant.into(),
			subject: "bob".into(),
		};
		Self {
			tenancy,
			store,
			authorization,
			alice,
			bob,
			node: NodeName::derived(tenant),
			tenant: tenant.into(),
		}
	}

	/// An open transaction for tests that settle it themselves.
	pub async fn begin(&self) -> native::Transaction {
		self.store.pool.begin(&self.tenancy).await.unwrap()
	}

	pub async fn with_tx<T>(
		&self,
		work: impl for<'t> AsyncFnOnce(&'t mut native::Transaction) -> crate::Result<T>,
	) -> T {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.store
					.pool
					.scoped_with(outside, &self.tenancy, work)
					.await
			},
		))
		.await
		.unwrap()
	}

	/// Seed a conducted Card, its Root Conductor Task owned by `alice`, and one Conductor Run.
	pub async fn seed_conducted_card(
		&self,
		tx: &mut native::Transaction,
		title: &str,
	) -> (Uuid, RunMetadata) {
		let scratch_space_id: Uuid = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("scratch_spaces"))
				.and_where(Expr::col("tenant").eq(self.tenant.as_str()))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **tx)
		.await
		.unwrap();

		let card = self
			.store
			.create_thread_in(
				tx,
				ThreadInsert {
					card_thread_id: None,
					id: Uuid::new_v4(),
					tenant: &self.tenant,
					node: &self.node,
					title,
					scratch_space_id,
					created_by: "alice",
					completion_review: None,
				},
			)
			.await
			.unwrap();
		self.store
			.record_thread_tenant_in(tx, card.id, &self.tenant, "alice")
			.await
			.unwrap();
		let root = self
			.store
			.create_task_in(
				tx,
				card.id,
				&NewTask {
					task_model: None,
					title: "Conductor".into(),
					description: "Coordinate".into(),
					goal: Some("Complete".into()),
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"alice",
				None,
			)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut **tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(card.id)],
			crate::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("conducted"), true)
					.value(Alias::new("node_readable"), true)
					.and_where(Expr::col("id").eq(Expr::value(card.id)));
			},
		)
		.await
		.unwrap();

		let run = self
			.seed_agent_run(tx, card.id, root.id, aidash_domain::tool::conductor::ID)
			.await;
		(card.id, run)
	}

	/// A live Run of `agent` on `task_id`.
	pub async fn seed_agent_run(
		&self,
		tx: &mut native::Transaction,
		thread_id: Uuid,
		task_id: Uuid,
		agent: &str,
	) -> RunMetadata {
		let run_id = Uuid::new_v4();
		let home_node = self.store.deployment.node(self.node.clone()).to_string();
		crate::database::lock_order::execute_fresh_row(
			&mut **tx,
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
							"created_at",
							"agent_id",
							"agent_version",
						]
						.map(Alias::new),
					)
					.values_panic([
						run_id.into_value(),
						self.tenant.clone().into_value(),
						task_id.into_value(),
						thread_id.into_value(),
						home_node.into_value(),
						self.node.as_str().to_owned().into_value(),
						chrono::Utc::now().into_value(),
						agent.to_owned().into_value(),
						"1.0.0".into_value(),
					]);
			},
		)
		.await
		.unwrap();

		crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **tx)
		.await
		.unwrap()
	}

	fn stream(&self, card_id: Uuid) -> Stream {
		Stream {
			tenant: self.tenant.clone(),
			node: self.node.as_str().into(),
			card: card_id,
			subnode: card_id,
		}
	}

	pub async fn seed_saved_topology(
		&self,
		tx: &mut native::Transaction,
		card_id: Uuid,
		conductor_run: Uuid,
		doc_value: &Value,
		handoff_text: Option<&str>,
	) -> String {
		let doc =
			aidash_domain::topology::parse(&doc_value.to_string(), &ALL_PARTICIPANTS).unwrap();
		let stream = self.stream(card_id);
		let res = stream
			.append(
				&mut **tx,
				Command {
					sender_task: None,
					expected_sequence: 0,
					cause: None,
					dedup_key: "apply-init".into(),
					trace_id: card_id,
					at: chrono::Utc::now(),
					change: Change::TopologyApplied(Box::new(AppliedTopology {
						document: doc,
						conductor: conductor_run,
						links: BTreeMap::new(),
						limits: BTreeMap::new(),
						bindings: BTreeMap::new(),
						confirmed_inputs: Default::default(),
					})),
				},
				None,
			)
			.await
			.unwrap();
		assert!(matches!(
			res,
			Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_))
		));
		if let Some(text) = handoff_text {
			let res = stream
				.append(
					&mut **tx,
					Command {
						sender_task: None,
						expected_sequence: 1,
						cause: None,
						dedup_key: "handoff-init".into(),
						trace_id: card_id,
						at: chrono::Utc::now(),
						change: Change::Routed(Route::HandedOff { text: text.into() }),
					},
					None,
				)
				.await
				.unwrap();
			assert!(matches!(
				res,
				Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_))
			));
		}
		"piece-2-0".into()
	}

	pub async fn seed_work_migrated(
		&self,
		tx: &mut native::Transaction,
		card_id: Uuid,
		expected_sequence: u64,
		doc_value: &Value,
		record: MigrationRecord,
	) {
		let doc =
			aidash_domain::topology::parse(&doc_value.to_string(), &ALL_PARTICIPANTS).unwrap();
		let dedup_key = format!("migrate-{}", record.plan.id);
		let res = self
			.stream(card_id)
			.append(
				&mut **tx,
				Command {
					sender_task: None,
					expected_sequence,
					cause: None,
					dedup_key,
					trace_id: card_id,
					at: chrono::Utc::now(),
					change: Change::WorkMigrated {
						record: Box::new(record),
						document: Box::new(doc),
					},
				},
				None,
			)
			.await
			.unwrap();
		assert!(matches!(
			res,
			Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_))
		));
	}

	pub async fn append_message(
		&self,
		tx: &mut native::Transaction,
		card_id: Uuid,
		sender: &str,
		content: &str,
		run_id: Option<Uuid>,
	) -> Message {
		MessageRecord::insert_fixture(
			&mut **tx,
			card_id,
			sender,
			content,
			&Uuid::new_v4().to_string(),
			run_id,
		)
		.await
		.unwrap()
	}

	pub async fn hide_run_from(&self, revision: i64, subject: &str, run_id: Uuid) {
		self.hide_from(revision, subject, "run", run_id).await;
	}

	/// Deny `subject` to read one resource of `kind`, and nothing else.
	pub async fn hide_from(&self, revision: i64, subject: &str, kind: &str, id: Uuid) {
		let bundle = serde_json::from_value(json!({
			"tenant": self.tenant,
			"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
			"policies": [
				{
					"id": "all",
					"effect": "allow",
					"subjects": {"any": true},
					"actions": ["*"],
					"resources": {"kinds": ["*"]}
				},
				{
					"id": "hide-one",
					"effect": "deny",
					"subjects": {"ids": [subject]},
					"actions": [format!("{kind}.read")],
					"resources": {"kinds": [kind], "ids": [id.to_string()]}
				}
			]
		}))
		.unwrap();
		self.authorization
			.replace(&self.tenant, revision, bundle, "fixture")
			.await
			.unwrap();
	}
}

pub(crate) fn doc_agents(ids: &[&str], with_node: bool) -> Value {
	let mut participants: Vec<Value> = ids
		.iter()
		.map(|id| json!({"id": id, "agent": "writer@1.0.0", "why": "Works"}))
		.collect();
	if with_node {
		participants.push(json!({
			"id": "remote",
			"node": "peer-node",
			"agent": "helper@1.0.0",
			"why": "External help"
		}));
	}
	json!({
		"participants": participants,
		"threads": [],
		"entry_points": ids,
		"exit_points": ids,
		"why_entry_exit": "Each writer returns its own work"
	})
}

pub(crate) fn doc_with_handoff(ids: &[&str]) -> Value {
	let participants: Vec<Value> = ids
		.iter()
		.map(|id| json!({"id": id, "agent": "writer@1.0.0", "why": "Works"}))
		.collect();
	let threads = if ids.len() >= 2 {
		json!([{
			"id": "handoff",
			"participants": ids,
			"writers": [ids[0]],
			"ask": [],
			"pass": [[ids[0], ids[1]]],
			"why": "Handoff"
		}])
	} else {
		json!([])
	};
	json!({
		"participants": participants,
		"threads": threads,
		"entry_points": [ids[0]],
		"exit_points": [ids[ids.len() - 1]],
		"why_entry_exit": "Flow"
	})
}
