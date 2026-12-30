//! PostgreSQL tests for Task Settlement persistence, RLS isolation,
//! prose-free resumes (#1621) against live facts, #1736 disclosure, and #1952
//! abandonment reconciliation across crash windows.
use super::targeted_leases::run_fixtures::{self, run};
use super::{FencedRunMessageOutput, Store};
use crate::apps::execution::models::{
	Run as Record, RunLease,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::repositories::settlement::{
	self as settlements, SettlementRepository,
	terminal::{self, Ending},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, DatabaseFuture, database};
use crate::apps::identity::services::interaction;
use crate::apps::workspaces::repositories::{
	conducted, goals, lineage, topology::test_fixtures::FixtureEnv,
};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource},
	native::{self, Transaction},
};
use crate::domain::{NewTask, RecoveryState, RunState, Task, TaskStatus, TerminalState};
use aidash_application::{
	ports::settlement::{SettlementRepository as _, TerminalFence},
	settlement_mappers::map_application_error,
	tenancy::TenancyScope,
};
use aidash_domain::{
	federation::execution::settlement::SettlementVersion,
	goal::OutcomeDeclaration,
	nodes::NodeName,
	run_state::{RunCauses, TerminalCause, TerminalKind},
	settlement::{
		AttemptEvidence, AttemptId, BoundaryFailure, CancelReason, ConsumedInput,
		ConsumptionSource, DeliverableId, DeliverableKind, ExternalEffectAcknowledgement,
		FoldFailureCode, ForbiddenReason, NonEmptyReason, PreStartDisposition, PreStartTermination,
		ProducedDeliverable, ProviderFailureCode, QueueItemDisposition, ResumeDenied, RetryClass,
		RunDisposition, SettlementId, SettlementOutcome, SettlementRecord, Sha256Digest,
		TerminalTransition, UnrecordedCallRecord,
	},
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	UpdateStatement,
};
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeSet;
use uuid::Uuid;

const SUMMARY_REJECTED: BoundaryFailure =
	BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected);

async fn setup_store(database: &DatabaseFixture) -> (Store, TenancyScope, tempfile::TempDir) {
	let acme = database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://settlements-test").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = blobs.path().join("storage");
	store.capabilities = crate::capabilities::Runtime::new(profile)
		.unwrap()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant, revision, document) VALUES ('acme', 1, '{}'::jsonb) ON CONFLICT DO NOTHING",
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	(store, acme, blobs)
}

fn new_task(title: &str, goal: Option<&str>, parent_id: Option<Uuid>) -> NewTask {
	serde_json::from_value(json!({
		"title": title,
		"description": "test task",
		"goal": goal,
		"parent_id": parent_id,
		"requirements": {},
		"dependencies": [],
	}))
	.unwrap()
}

async fn insert_running_run(
	database: &DatabaseFixture,
	store: &Store,
	run_template: Record,
	task: &Task,
	worker: Uuid,
) -> (Uuid, String) {
	let state = RunState::ToolCall(Box::default());
	let owner = format!("{}#agent/1", store.deployment.as_str());
	let record = Record {
		task_id: task.id,
		thread_id: task.thread_id,
		home_node: store.deployment.node(NodeName::derived("acme")).to_string(),
		phase: serde_json::from_value::<RunPhase>(json!(state.phase())).unwrap(),
		control: RunControl::Active,
		pending: run_fixtures::pending(state, RecoveryState::default()).into(),
		lease_owner: Some(worker),
		..run_template
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	RunLease::objects()
		.create_with_conn(
			&mut db,
			&RunLease {
				run_id: record.id,
				tenant: record.tenant.clone(),
				owner: worker,
				until: Utc::now() + Duration::minutes(5),
			},
		)
		.await
		.unwrap();
	start(store, task.id, &owner).await;
	(record.id, owner)
}

/// `task` as its Agent works on it.
async fn start(store: &Store, task: Uuid, owner: &str) {
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::Tasks,
		vec![LockKey::Uuid(task)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("status"), "RUNNING")
				.value(Alias::new("owner"), owner)
				.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
				.and_where(Expr::col("id").eq(Expr::value(task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// Outside Version evidence belongs to the qualified Home Task, not a bare
/// UUID that another registered Home can independently use (ADR 0139/0253).
#[rstest]
#[case::continued(false)]
#[case::resumed_after_failure(true)]
fn outside_versions_do_not_cross_home_task_identity(
	database: DatabaseFuture,
	run: Record,
	#[case] first_failed: bool,
) {
	const STACK: usize = 64 * 1024 * 1024;
	std::thread::Builder::new()
		.stack_size(STACK)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.thread_stack_size(STACK)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					outside_versions_home_scope(database.await, run, first_failed).await
				});
		})
		.unwrap()
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

async fn outside_versions_home_scope(
	database: DatabaseFixture,
	template: Record,
	first_failed: bool,
) {
	use crate::apps::execution::repositories::deliverables;
	use aidash_domain::{deliverable::OutsideVersion, nodes::NodeAddress};

	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "Local outside note")
		.await
		.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Report", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let (local_id, _) =
		insert_running_run(&database, &store, template.clone(), &task, Uuid::new_v4()).await;
	let local = test_root(async |outside| store.run(outside, &acme, local_id).await)
		.await
		.unwrap();
	assert!(local.is_local(store.deployment.as_str()));
	let note = OutsideVersion {
		system: "Notebook".into(),
		item: "local-home-canary".into(),
		version: "revision-1".into(),
		url: None,
	};
	let mut tx = store.pool.begin(&acme).await.unwrap();
	deliverables::record(
		&store,
		tx.as_mut(),
		&local,
		&format!("{local_id}:1:0"),
		&note,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		test_root(async |outside| store.outside_versions(outside, &acme, &local).await)
			.await
			.unwrap(),
		vec![note.clone()]
	);

	// Represent a distinct, already admitted foreign Home Run in the same
	// receiver Tenant. The exact schema permits both qualified Task IDs.
	// No foreign deliverable_note call is needed to expose the local note.
	let remote_record = Record {
		id: Uuid::new_v4(),
		task_id: task.id,
		thread_id: Uuid::new_v4(),
		home_node: NodeAddress::derived("aidash://other-home", "acme").to_string(),
		..template
	};
	Record::objects()
		.create_with_conn(&mut database.lease.handle(), &remote_record)
		.await
		.unwrap();
	let remote = test_root(async |outside| store.run(outside, &acme, remote_record.id).await)
		.await
		.unwrap();
	assert!(!remote.is_local(store.deployment.as_str()));
	assert_eq!(remote.task_id, local.task_id);
	assert_ne!(remote.home_node, local.home_node);

	assert!(
		test_root(async |outside| store.outside_versions(outside, &acme, &remote).await)
			.await
			.unwrap()
			.is_empty(),
		"a receiver must not collect a different Home's Outside Versions"
	);
	let foreign = aidash_domain::deliverable::OutsideVersion {
		version: "foreign-only".into(),
		..note.clone()
	};
	let mut tx = store.pool.begin(&acme).await.unwrap();
	deliverables::record(
		&store,
		tx.as_mut(),
		&remote,
		&format!("{}:1:0", remote.id),
		&foreign,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		test_root(async |outside| store.outside_versions(outside, &acme, &remote).await)
			.await
			.unwrap(),
		vec![foreign.clone()]
	);
	assert_eq!(
		test_root(async |outside| store.outside_versions(outside, &acme, &local).await)
			.await
			.unwrap(),
		vec![note]
	);
	// Simulate the Home adopting the two frozen records after each freeze.
	// The receiver also hosts an unrelated local Task with this exact UUID.
	use crate::apps::workspaces::repositories::lineage::outputs;
	let mut first = None;
	let mut remote = remote;
	for index in 0..2 {
		let attempt = AttemptId::for_run(remote.id, index);
		let mut tx = store.pool.begin(&acme).await.unwrap();
		// A lost receipt can cause the same invocation key to return again.
		deliverables::record(
			&store,
			tx.as_mut(),
			&remote,
			&format!("{}:1:0", remote.id),
			&foreign,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		if index == 1 {
			let next = OutsideVersion {
				version: "next".into(),
				..foreign.clone()
			};
			// Each note has a transaction of its own.
			let mut tx = store.pool.begin(&acme).await.unwrap();
			deliverables::record(
				&store,
				tx.as_mut(),
				&remote,
				&format!("{}:2:0", remote.id),
				&next,
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let mut completion = aidash_domain::deliverable::Completion::new(
			task.id,
			&remote.completion_key(),
			"Done.".into(),
			None,
		);
		completion.deliverable.outside_versions =
			test_root(async |outside| store.outside_versions(outside, &acme, &remote).await)
				.await
				.unwrap();
		assert_eq!(
			completion.deliverable.outside_versions.len(),
			index as usize + 1
		);
		let failed = first_failed && index == 0;
		let failure = summary_rejected();
		let ending = Ending {
			evidence: AttemptEvidence {
				completion: (!failed).then_some(&completion),
				causes: failed.then_some(&failure),
				..Default::default()
			},
			message: (!failed).then_some(completion.message_id),
			..Default::default()
		};
		let mut tx = store.pool.begin(&acme).await.unwrap();
		let frozen = terminal::freeze_in(
			tx.as_mut(),
			&remote.metadata(),
			if failed {
				aidash_domain::RunPhase::Failed
			} else {
				aidash_domain::RunPhase::Completed
			},
			&ending,
			SettlementVersion::Frozen,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let produced = frozen.record.produced_deliverables();
		assert_eq!(produced.len(), 1);
		assert_eq!(produced[0].producer_attempt(), attempt);
		let id = produced[0].id();
		let mut tx = store.pool.begin(&acme).await.unwrap();
		let before = lineage::load_graph_in(tx.as_mut(), "acme", task.id)
			.await
			.unwrap();
		assert!(
			!before.produced().contains_key(&id),
			"a remote freeze must not write local lineage"
		);
		outputs::adopt_in(tx.as_mut(), "acme", &task, produced)
			.await
			.unwrap();
		if !failed {
			outputs::hand_over_completion_in(tx.as_mut(), "acme", &task, attempt, &completion)
				.await
				.unwrap();
		}
		let graph = lineage::load_graph_in(tx.as_mut(), "acme", task.id)
			.await
			.unwrap();
		if let Some(previous) = first {
			assert_ne!(id, previous);
			assert_eq!(
				graph.handed_over(completion.message_id),
				BTreeSet::from([previous, id])
			);
			assert_eq!(
				graph.bindings_for(previous),
				&[
					aidash_domain::settlement::DeliverableBinding::OutsideVersion {
						deliverable_id: previous,
						version: foreign.clone()
					}
				]
			);
			assert!(graph.is_tainted(previous));
			assert!(!graph.is_tainted(id));
		} else {
			if failed {
				assert!(graph.bindings_for(id).is_empty());
				assert!(graph.handed_over(completion.message_id).is_empty());
			} else {
				assert_eq!(
					graph.handed_over(completion.message_id),
					BTreeSet::from([id])
				);
			}
			lineage::apply_replace_in(
				tx.as_mut(),
				"acme",
				task.id,
				&task.id.to_string(),
				&[id],
				Uuid::new_v4(),
				&NonEmptyReason::parse("Revision retracted").unwrap(),
				Utc::now(),
			)
			.await
			.unwrap();
			first = Some(id);
		}
		tx.commit().await.unwrap();
		if index == 0 {
			let mut tx = store.pool.begin(&acme).await.unwrap();
			remote = goals::restart(tx.as_mut(), remote, Uuid::new_v4())
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
	}
}

/// A Task whose Run is under way with one call of a tool that is not
/// replay-safe still open.
struct World {
	_database: DatabaseFixture,
	store: Store,
	acme: TenancyScope,
	_blobs: tempfile::TempDir,
	task: Uuid,
	run: Uuid,
	owner: String,
	worker: Uuid,
}

impl World {
	async fn new(database: DatabaseFixture, run: Record) -> Self {
		let (store, acme, _blobs) = setup_store(&database).await;
		let thread = store
			.create_thread(&acme, "alice", "Settlements")
			.await
			.unwrap();
		let task = store
			.create_task(
				&acme,
				thread.id,
				&new_task("Report", Some("Produce quarterly report"), None),
				"alice",
				None,
			)
			.await
			.unwrap();
		let worker = Uuid::new_v4();
		let (run, owner) = insert_running_run(&database, &store, run, &task, worker).await;
		let world = Self {
			_database: database,
			store,
			acme,
			_blobs,
			task: task.id,
			run,
			owner,
			worker,
		};
		world
			.store
			.invocation_start(
				&world.acme,
				&world.run().await,
				worker,
				&world.call_key(),
				"workspace_write",
				&json!({}),
				false,
			)
			.await
			.unwrap();
		world
	}

	/// The worker claims the Run after a save that let it go.
	async fn lease_again(&self) {
		let mut tx = self.begin().await;
		Record::worker_context(tx.as_mut()).await.unwrap();
		assert!(
			RunLease::take(tx.as_mut(), self.run, self.worker, 300)
				.await
				.unwrap()
		);
		lock_order::execute_update_for_mode(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(self.run)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("lease_owner"), Expr::value(self.worker))
					.and_where(Expr::col("id").eq(Expr::value(self.run)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	fn call_key(&self) -> String {
		format!("{}:write", self.run)
	}
	async fn run(&self) -> crate::domain::Run {
		test_root(async |outside| self.store.run(outside, &self.acme, self.run).await)
			.await
			.unwrap()
	}
	async fn task(&self) -> Task {
		test_root(async |outside| self.store.task(outside, &self.acme, self.task).await)
			.await
			.unwrap()
	}
	async fn begin(&self) -> Transaction {
		self.store.pool.begin(&self.acme).await.unwrap()
	}
	fn repository(&self) -> SettlementRepository {
		SettlementRepository {
			store: self.store.clone(),
		}
	}
	async fn settled(&self) -> SettlementRecord {
		test_root(async |outside| {
			self.repository()
				.latest_for_task(outside, &self.acme, self.task)
				.await
		})
		.await
		.unwrap()
		.unwrap()
	}
	/// The Run ends without any Completion Message, and its Task with it.
	async fn fail(&self) -> SettlementRecord {
		let mut run = self.run().await;
		run.state = RunState::Failed(TerminalState {});
		run.causes = summary_rejected();
		self.store
			.save_run(
				&self.acme,
				&run,
				self.worker,
				aidash_domain::run_state::RunEventKind::Failed,
			)
			.await
			.unwrap();
		let task = self.task().await;
		self.store
			.transition(
				&self.acme,
				task.id,
				task.revision,
				&self.owner,
				TaskStatus::Failed,
			)
			.await
			.unwrap();
		self.settled().await
	}
	async fn acknowledge(&self, settled: &SettlementRecord) {
		for call in settled.unrecorded_calls() {
			test_root(async |outside| {
				self.repository()
					.acknowledge_external_effect(
						outside,
						&self.acme,
						settled.id(),
						&acknowledgement(call.invocation_id, "confirmed safe to retry"),
					)
					.await
			})
			.await
			.unwrap();
		}
	}
	/// What the authorization layer says when nothing changed.
	fn authority(&self) -> goals::RunAuthority {
		goals::RunAuthority {
			run: self.run,
			current: true,
		}
	}
}

/// Seed the Budget of the Tenant as spent.
async fn spend_budget(tx: &mut Transaction) {
	native::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 1, 'stop', '{}', 1, now(), 'alice', now())")
		.bind(Uuid::now_v7())
		.execute(&mut **tx)
		.await
		.unwrap();
	native::query("INSERT INTO budget_spend (tenant, day, node, root_subject, duty_id, spent_nanocredits, unpriced_calls) VALUES ('acme', date_trunc('day', now(), 'UTC'), 'elsewhere', '', '00000000-0000-0000-0000-000000000000', 1, 0)")
		.execute(&mut **tx)
		.await
		.unwrap();
}

fn summary_rejected() -> RunCauses {
	let mut causes = RunCauses::default();
	causes.end(
		TerminalCause::failed(TerminalKind::HarnessFailure, "summary stage rejected")
			.from_boundary(SUMMARY_REJECTED),
	);
	causes
}

fn acknowledgement(call: Uuid, note: &str) -> ExternalEffectAcknowledgement {
	ExternalEffectAcknowledgement {
		invocation_id: call,
		acknowledged_by: "alice".into(),
		acknowledged_at: Utc::now(),
		note: NonEmptyReason::parse(note).unwrap(),
	}
}

/// A request to continue `task` with the Goal it has.
fn same_goal(task: &Task, operation: u128) -> goals::Change {
	goals::Change {
		goal: task.goal.clone(),
		expected_revision: task.revision,
		resume: true,
		operation_id: Some(Uuid::from_u128(operation)),
	}
}

async fn resume(
	tx: &mut Transaction,
	task: &Task,
	change: goals::Change,
	authority: Option<goals::RunAuthority>,
) -> crate::Result<Option<goals::Resend>> {
	// Match interaction's Task lock before resume acquires the Run or grant.
	let locked = goals::locked_task(tx.as_mut(), task.id).await?;
	crate::apps::identity::services::goal_edits::change_under(
		tx.as_mut(),
		&locked,
		"alice",
		change,
		authority,
	)
	.await
	.map(|(_, resend)| resend)
}

fn denied<T>(result: crate::Result<T>, expected: ResumeDenied) {
	match result {
		Err(crate::Error::Conflict(message)) => assert_eq!(message, expected.to_string()),
		Err(error) => panic!("expected {expected}, got {error:?}"),
		Ok(_) => panic!("expected {expected}, but the attempt resumed"),
	}
}

fn conflicts<T>(result: crate::Result<T>) -> bool {
	matches!(result, Err(crate::Error::Conflict(_)))
}

#[rstest]
#[tokio::test]
async fn settlement_record_persists_with_rls_and_idempotent_replay_and_ack(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let other = database.tenant("other").await;
	let repo = SettlementRepository {
		store: store.clone(),
	};

	let call = UnrecordedCallRecord {
		invocation_id: Uuid::now_v7(),
		tool: "workspace_write".into(),
		moved_on: false,
	};
	let task = Uuid::now_v7();
	let run = Uuid::now_v7();
	let attempt = AttemptId::for_run(run, 0);
	let settle = |calls: Vec<UnrecordedCallRecord>| {
		TerminalTransition::from_settlement(
			SettlementRecord::new(
				SettlementId::for_attempt(attempt),
				SettlementOutcome::RunAttempt {
					task_id: task,
					run_id: run,
					attempt_id: attempt,
					disposition: RunDisposition::Failed {
						failure: SUMMARY_REJECTED,
					},
				},
				vec![],
				vec![],
				calls,
				None,
				Utc::now(),
			)
			.unwrap(),
		)
		.unwrap()
	};

	let mut tx = store.pool.begin(&acme).await.unwrap();
	let saved = settlements::seed_in(tx.as_mut(), "acme", task, &settle(vec![call.clone()]))
		.await
		.unwrap();
	// The same end told again is answered with the stored record.
	let replayed = settlements::seed_in(tx.as_mut(), "acme", task, &settle(vec![call.clone()]))
		.await
		.unwrap();
	assert_eq!(replayed, saved);
	// Another end of the same attempt contradicts it.
	let contradicted = settlements::seed_in(tx.as_mut(), "acme", task, &settle(vec![])).await;
	assert!(conflicts(contradicted));
	tx.commit().await.unwrap();

	// RLS hides the record from another Tenant. That Tenant can hold the other
	// side of the same Run, which names the same attempt, and settles it itself.
	assert!(
		crate::database::test_root(async |outside| repo.by_id(outside, &other, saved.id()).await)
			.await
			.unwrap()
			.is_none()
	);
	let mut tx = store.pool.begin(&other).await.unwrap();
	let theirs = settlements::seed_in(tx.as_mut(), "other", task, &settle(vec![]))
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(theirs.id(), saved.id());
	assert!(theirs.unrecorded_calls().is_empty());
	let stored =
		crate::database::test_root(async |outside| repo.by_id(outside, &acme, saved.id()).await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(stored.unrecorded_calls(), std::slice::from_ref(&call));

	// Unknown invocation_id is rejected.
	assert!(
		test_root(async |outside| repo
			.acknowledge_external_effect(
				outside,
				&acme,
				saved.id(),
				&acknowledgement(Uuid::now_v7(), "checked external system"),
			)
			.await)
		.await
		.is_err()
	);

	// Valid acknowledgement appends separately without mutating unrecorded_calls.
	let ack = acknowledgement(call.invocation_id, "Verified no duplicate write landed");
	test_root(async |outside| {
		repo.acknowledge_external_effect(outside, &acme, saved.id(), &ack)
			.await
	})
	.await
	.unwrap();
	let stored =
		crate::database::test_root(async |outside| repo.by_id(outside, &acme, saved.id()).await)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(stored.unrecorded_calls(), std::slice::from_ref(&call));
	assert_eq!(
		stored.effective_retry_class(
			&test_root(async |outside| repo.acknowledgements_for(outside, &acme, saved.id()).await)
				.await
				.unwrap()
		),
		RetryClass::SameGoalEligible
	);

	// Conflicting re-acknowledgement is rejected.
	assert!(matches!(
		test_root(async |outside| repo
			.acknowledge_external_effect(
				outside,
				&acme,
				saved.id(),
				&acknowledgement(call.invocation_id, "different note"),
			)
			.await)
		.await,
		Err(aidash_application::Error::Conflict(_))
	));
}

#[test]
fn boundary_failure_disclosure_and_forbidden_http_body_preserve_adr_0120() {
	let app_err = aidash_application::Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed);
	assert_eq!(app_err.to_string(), "forbidden");
	let mapped = map_application_error(&app_err);
	assert_eq!(
		mapped,
		BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed)
	);
	assert_eq!(mapped.public_code(), "authority.denied");

	// The external and model tier is the public code alone.
	assert_eq!(
		json!(mapped.disclose_external_or_model()),
		json!({"public_code": "authority.denied"})
	);

	// Same-node without reveal_authority_reason still hides ForbiddenReason.
	let redacted =
		mapped.disclose_same_node_authorized(Some(Uuid::nil()), Some("hidden".into()), false);
	assert!(redacted.same_node_failure().is_none());
	assert!(redacted.scoped_detail().is_none());

	// Outward HTTP body stays identical ("forbidden") per ADR 0120.
	let server_err: crate::Error = app_err.into();
	let resp = server_err.http_response();
	assert_eq!(resp.status, reinhardt::StatusCode::FORBIDDEN);
	let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
	assert_eq!(body, json!({"error": "forbidden"}));
}

#[rstest]
#[tokio::test]
async fn new_invocation_requires_one_journal_statement(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	let run = w.run().await;
	let mut tx = w.begin().await;
	let key = format!("{}:second", run.id);
	let input = json!({"path":"file"});
	let (opened, sql) = crate::egress_tests::statements::recorded(w.store.start_invocation_in(
		&mut tx,
		&run,
		&key,
		"workspace_write",
		&input,
		false,
	))
	.await;
	let (first, unexecuted) = opened.unwrap();
	assert!(unexecuted);
	assert_eq!(first.status, "STARTED");
	assert_eq!(sql.iter().filter(|s| s.contains("invocations")).count(), 1);
	tx.commit().await.unwrap();

	// The first attempt may already have had its effect.
	let mut tx = w.begin().await;
	let (retry, unexecuted) = w
		.store
		.start_invocation_in(&mut tx, &run, &key, "workspace_write", &input, false)
		.await
		.unwrap();
	assert!(!unexecuted);
	assert_eq!(retry.status, "UNCERTAIN");
	assert_eq!(retry.created_at, first.created_at);
	tx.rollback().await.unwrap();
}

/// The port believes the caller only about how the attempt ended.
#[rstest]
#[tokio::test]
async fn the_port_settles_from_the_rows_and_not_from_the_callers_record(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	let (task, run) = (w.task().await, w.run().await);
	let end = |attempt: AttemptId, disposition: RunDisposition| {
		TerminalTransition::from_settlement(
			SettlementRecord::new(
				SettlementId::for_attempt(attempt),
				SettlementOutcome::RunAttempt {
					task_id: w.task,
					run_id: w.run,
					attempt_id: attempt,
					disposition,
				},
				vec![],
				vec![],
				vec![],
				None,
				Utc::now(),
			)
			.unwrap(),
		)
		.unwrap()
	};
	let failed = || RunDisposition::Failed {
		failure: SUMMARY_REJECTED,
	};
	let dispatch = aidash_domain::provider::usage::UsageDispatch {
		attempt: Uuid::now_v7(),
		lease: w.worker,
		response_epoch: 0,
		model_id: "model".into(),
		model_version: "1.0.0".into(),
		projection_version: aidash_domain::projection::ProjectionVersion::Native.number(),
		harness_contract: aidash_domain::harness_contract::HarnessContract::Structured4.number(),
		upstream_model: "vendor/model".into(),
		purpose: aidash_domain::provider::usage::UsagePurpose::Main,
		model_call: None,
		requested_route: None,
		cache_identity: None,
	};
	// An inference attempt belongs to the open Stint of its Run (execution/0155).
	let mut tx = w.begin().await;
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("stints"))
			.columns(
				[
					"id",
					"tenant",
					"run_id",
					"agent_id",
					"agent_version",
					"node",
					"started_at",
					"lease_owner",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
					.expr(Expr::current_timestamp())
					.column(Alias::new("lease_owner"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(w.run)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	w.store
		.record_usage_dispatch(&w.acme, &run, w.worker, &dispatch)
		.await
		.unwrap();
	let resources = async || {
		use crate::apps::execution::models::InferenceUsage;
		let mut tx = w.begin().await;
		let usage = InferenceUsage::objects()
			.filter(InferenceUsage::field_attempt_id().eq(dispatch.attempt))
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		let leases = RunLease::objects()
			.filter(RunLease::field_run_id().eq(w.run))
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(usage.len(), 1);
		let row = &usage[0];
		assert_eq!((row.input_tokens, row.output_tokens), (None, None));
		(row.outcome.clone(), row.completed_at, leases.len())
	};
	let fence = |run_revision| TerminalFence {
		task_id: w.task,
		task_revision: task.revision,
		run_revision,
	};
	let current = AttemptId::for_run(w.run, 0);
	let revision = Some(run.revision);
	let repository = w.repository();
	for (transition, fence) in [
		// Nobody judged this Goal.
		(
			end(current, RunDisposition::Completed { verdict_ref: None }),
			fence(revision),
		),
		(end(AttemptId::for_run(w.run, 1), failed()), fence(revision)),
		// No Fold happened here.
		(
			end(
				current,
				RunDisposition::Failed {
					failure: BoundaryFailure::Fold(FoldFailureCode::Conflict),
				},
			),
			fence(revision),
		),
		// The Run is here, so it cannot be left out.
		(end(current, failed()), fence(None)),
		(end(current, failed()), fence(Some(run.revision + 1))),
	] {
		assert!(matches!(
			test_root(async |outside| repository
				.settle(outside, &w.acme, &transition, &fence)
				.await)
			.await,
			Err(aidash_application::Error::Conflict(_))
		));
	}
	assert_eq!(w.task().await.status, TaskStatus::Running);

	assert_eq!(resources().await, ("dispatched".into(), None, 1));
	let ended = end(current, failed());
	let settled = test_root(async |outside| {
		repository
			.settle(outside, &w.acme, &ended, &fence(revision))
			.await
	})
	.await
	.unwrap();
	let [call] = settled.unrecorded_calls() else {
		panic!("the open call is named: {settled:?}");
	};
	assert_eq!(call.tool, "workspace_write");
	assert_eq!(w.task().await.status, TaskStatus::Failed);
	assert_eq!(w.run().await.phase(), aidash_domain::RunPhase::Failed);
	let closed = resources().await;
	assert_eq!(closed.0, "unknown");
	assert!(closed.1.is_some());
	assert_eq!(closed.2, 0);
	let replayed = test_root(async |outside| {
		repository
			.settle(outside, &w.acme, &ended, &fence(revision))
			.await
	})
	.await
	.unwrap();
	assert_eq!(replayed, settled);
	assert_eq!(resources().await, closed);
}

/// Both settlement refusal sites (`require_proof_in` via `SettlementRepository::settle`
/// and `settle_attempt` via `Store::transition_in`) report only the Run ID and differing
/// verdict reference field names without disclosing Goal text, verdict IDs, or digests (#2296).
#[rstest]
#[tokio::test]
async fn refused_verdict_settlements_log_differing_dimensions_without_disclosing_values(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_domain::{
		goal::{Judgment, Verdict, VerdictRecord},
		settlement::{AdoptedVerdictRef, EvidenceFingerprint},
	};
	use std::{
		fmt::{Debug, Write as _},
		sync::{Arc, Mutex, OnceLock},
	};
	use tracing::{
		Dispatch, Event, Level, Metadata, Subscriber,
		field::{Field, Visit},
		instrument::WithSubscriber,
		level_filters::LevelFilter,
		span::{Attributes, Id, Record as SpanRecord},
		subscriber::Interest,
	};

	#[derive(Clone, Default)]
	struct RefusalRecorder(Arc<Mutex<Vec<String>>>);
	struct Fields(String);
	impl Visit for Fields {
		fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
			let _ = write!(self.0, "{}={value:?} ", field.name());
		}
	}
	impl Subscriber for RefusalRecorder {
		fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
			Interest::sometimes()
		}
		fn max_level_hint(&self) -> Option<LevelFilter> {
			Some(LevelFilter::TRACE)
		}
		fn enabled(&self, metadata: &Metadata<'_>) -> bool {
			*metadata.level() <= Level::WARN && metadata.target().contains("settlement::terminal")
		}
		fn new_span(&self, _: &Attributes<'_>) -> Id {
			Id::from_u64(1)
		}
		fn record(&self, _: &Id, _: &SpanRecord<'_>) {}
		fn record_follows_from(&self, _: &Id, _: &Id) {}
		fn event(&self, event: &Event<'_>) {
			let mut text = Fields(String::new());
			event.record(&mut text);
			self.0.lock().unwrap().push(text.0);
		}
		fn enter(&self, _: &Id) {}
		fn exit(&self, _: &Id) {}
	}
	async fn capture_warnings<T>(future: impl std::future::Future<Output = T>) -> (T, Vec<String>) {
		static ALWAYS_TRACE: OnceLock<Dispatch> = OnceLock::new();
		ALWAYS_TRACE.get_or_init(|| Dispatch::new(RefusalRecorder::default()));
		let recorder = RefusalRecorder::default();
		let value = future
			.with_subscriber(Dispatch::new(recorder.clone()))
			.await;
		let events = recorder.0.lock().unwrap().clone();
		(value, events)
	}

	let w = World::new(database.await, run).await;
	let (task, run_row) = (w.task().await, w.run().await);
	let current = AttemptId::for_run(w.run, 0);
	let fence = TerminalFence {
		task_id: w.task,
		task_revision: task.revision,
		run_revision: Some(run_row.revision),
	};
	let repository = w.repository();
	let make_ref = |id: Uuid, attempt: AttemptId, goal_revision: u64, digit: &str| {
		AdoptedVerdictRef::new(
			id,
			attempt,
			goal_revision,
			EvidenceFingerprint::new(Sha256Digest::parse(&digit.repeat(64)).unwrap()),
		)
		.unwrap()
	};
	let make_record = |disposition: RunDisposition| {
		SettlementRecord::new(
			SettlementId::for_attempt(current),
			SettlementOutcome::RunAttempt {
				task_id: w.task,
				run_id: w.run,
				attempt_id: current,
				disposition,
			},
			vec![],
			vec![],
			vec![],
			None,
			Utc::now(),
		)
		.unwrap()
	};
	let assert_refusal_log = |events: &[String], expected_diff: &str, secret_values: &[&str]| {
		assert_eq!(events.len(), 1, "expected one refusal warning: {events:?}");
		let line = &events[0];
		assert!(
			line.contains("settlement refused a different Goal verdict"),
			"{line}"
		);
		assert!(line.contains(&w.run.to_string()), "{line}");
		assert!(
			line.contains(&format!("differences={expected_diff}")),
			"expected differences={expected_diff}, got: {line}"
		);
		assert!(!line.contains("Produce quarterly report"), "{line}");
		for secret in secret_values {
			assert!(
				!line.contains(secret),
				"log must not disclose {secret}: {line}"
			);
		}
	};

	// 1. require_proof_in: no adopted Goal verdict yet -> missing_adopted.
	let fabricated_id = Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
	let fabricated_digest = "f".repeat(64);
	let fabricated = make_ref(fabricated_id, current, 1, "f");
	let missing_adopted_transition =
		TerminalTransition::from_settlement(make_record(RunDisposition::Completed {
			verdict_ref: Some(fabricated),
		}))
		.unwrap();
	let (result, events) = capture_warnings(test_root(async |outside| {
		repository
			.settle(outside, &w.acme, &missing_adopted_transition, &fence)
			.await
	}))
	.await;
	assert!(matches!(
		result,
		Err(aidash_application::Error::Conflict(_))
	));
	assert_refusal_log(
		&events,
		r#"["missing_adopted"]"#,
		&[&fabricated_id.to_string(), &fabricated_digest],
	);

	// Persist a real adopted Goal verdict through the Reinhardt-backed goals repository.
	let mut tx = w.begin().await;
	let recorded = goals::record(
		tx.as_mut(),
		w.task,
		&VerdictRecord {
			run_id: w.run,
			response_epoch: 1,
			goal: "Produce quarterly report".into(),
			judgment: Judgment {
				verdict: Verdict::Met,
				reason: "Verified against quarterly figures".into(),
				unmet_criterion: None,
				correction: None,
			},
			model: None,
			same_family_judge: false,
			cost_nanocredits: None,
			judged_at: Utc::now(),
			input_digest: Some(Sha256Digest::parse(&"a".repeat(64)).unwrap()),
			identity: None,
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let goal_revision = recorded.identity.as_ref().unwrap().goal_revision;
	let adopted = recorded.adopt(current, goal_revision).unwrap();
	let adopted_id = adopted.verdict_id().to_string();
	let adopted_digest = adopted
		.evidence_fingerprint()
		.as_digest()
		.as_str()
		.to_owned();
	let task = w.task().await;

	// 2. require_proof_in: evidence_fingerprint mismatch only.
	let bad_digest_ref = make_ref(
		adopted.verdict_id(),
		adopted.attempt_id(),
		adopted.goal_revision(),
		"b",
	);
	let bad_digest_record = make_record(RunDisposition::Completed {
		verdict_ref: Some(bad_digest_ref),
	});
	let (result, events) = capture_warnings(test_root(async |outside| {
		repository
			.settle(
				outside,
				&w.acme,
				&TerminalTransition::from_settlement(bad_digest_record).unwrap(),
				&fence,
			)
			.await
	}))
	.await;
	assert!(matches!(
		result,
		Err(aidash_application::Error::Conflict(_))
	));
	assert_refusal_log(
		&events,
		r#"["evidence_fingerprint"]"#,
		&[&adopted_id, &adopted_digest, &"b".repeat(64)],
	);

	// 3. require_proof_in: verdict_id, goal_revision, and evidence_fingerprint mismatch.
	let other_verdict_id = Uuid::from_u128(0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00);
	let different_ref = make_ref(other_verdict_id, current, adopted.goal_revision() + 1, "c");
	let different_verdict_record = make_record(RunDisposition::Completed {
		verdict_ref: Some(different_ref.clone()),
	});
	let (result, events) = capture_warnings(test_root(async |outside| {
		repository
			.settle(
				outside,
				&w.acme,
				&TerminalTransition::from_settlement(different_verdict_record).unwrap(),
				&fence,
			)
			.await
	}))
	.await;
	assert!(matches!(
		result,
		Err(aidash_application::Error::Conflict(_))
	));
	assert_refusal_log(
		&events,
		r#"["verdict_id", "goal_revision", "evidence_fingerprint"]"#,
		&[
			&adopted_id,
			&other_verdict_id.to_string(),
			&adopted_digest,
			&"c".repeat(64),
		],
	);

	// 4. settle_attempt via Store::transition_in: missing_received.
	let mut impossible_causes = RunCauses::default();
	impossible_causes.end(TerminalCause::failed(
		TerminalKind::GoalImpossible,
		"goal impossible",
	));
	let failed_without_verdict = make_record(RunDisposition::Failed {
		failure: SUMMARY_REJECTED,
	});
	let mut tx = w.begin().await;
	let (result, events) = capture_warnings(w.store.transition_in(
		&mut tx,
		w.task,
		task.revision,
		&w.owner,
		TaskStatus::Failed,
		&Ending {
			evidence: AttemptEvidence {
				causes: Some(&impossible_causes),
				adopted: Some(adopted.clone()),
				..AttemptEvidence::default()
			},
			received: Some(&failed_without_verdict),
			..Ending::default()
		},
	))
	.await;
	tx.rollback().await.unwrap();
	assert!(matches!(result, Err(crate::Error::Conflict(_))));
	assert_refusal_log(
		&events,
		r#"["missing_received"]"#,
		&[&adopted_id, &adopted_digest],
	);

	// 5. settle_attempt via Store::transition_in: all four fields differing
	// (including attempt_id against the adopted verdict).
	let other_attempt = AttemptId::for_run(w.run, 1);
	let other_attempt_adopted = make_ref(
		adopted.verdict_id(),
		other_attempt,
		adopted.goal_revision(),
		"d",
	);
	let different_impossible_record = make_record(RunDisposition::GoalImpossible {
		verdict_ref: different_ref,
	});
	let mut tx = w.begin().await;
	let (result, events) = capture_warnings(w.store.transition_in(
		&mut tx,
		w.task,
		task.revision,
		&w.owner,
		TaskStatus::Failed,
		&Ending {
			evidence: AttemptEvidence {
				causes: Some(&impossible_causes),
				adopted: Some(other_attempt_adopted),
				..AttemptEvidence::default()
			},
			received: Some(&different_impossible_record),
			..Ending::default()
		},
	))
	.await;
	tx.rollback().await.unwrap();
	assert!(matches!(result, Err(crate::Error::Conflict(_))));
	assert_refusal_log(
		&events,
		r#"["verdict_id", "attempt_id", "goal_revision", "evidence_fingerprint"]"#,
		&[
			&adopted_id,
			&other_verdict_id.to_string(),
			&"c".repeat(64),
			&"d".repeat(64),
		],
	);

	// 6. Positive control: settling with the exact adopted verdict succeeds with no refusal warning.
	let valid_transition =
		TerminalTransition::from_settlement(make_record(RunDisposition::Completed {
			verdict_ref: Some(adopted.clone()),
		}))
		.unwrap();
	let (settled, events) = capture_warnings(test_root(async |outside| {
		repository
			.settle(outside, &w.acme, &valid_transition, &fence)
			.await
	}))
	.await;
	let settled = settled.unwrap();
	assert!(events.is_empty(), "unexpected refusal warning: {events:?}");
	assert_eq!(settled.outcome().verdict_ref(), Some(&adopted));
	assert_eq!(w.task().await.status, TaskStatus::Completed);
}

/// The port refuses what only another caller can prove: a Run of another Node,
/// started or not, and a Queue Item, whose Fold is not in the caller's hands.
#[rstest]
#[tokio::test]
async fn the_port_refuses_a_remote_run_and_a_queue_item(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	let repository = w.repository();
	let refused = async |outcome: SettlementOutcome, attempt: AttemptId, task: &Task| {
		let transition = TerminalTransition::from_settlement(
			SettlementRecord::new(
				SettlementId::for_attempt(attempt),
				outcome,
				vec![],
				vec![],
				vec![],
				None,
				Utc::now(),
			)
			.unwrap(),
		)
		.unwrap();
		let fence = TerminalFence {
			task_id: task.id,
			task_revision: task.revision,
			run_revision: None,
		};
		assert!(matches!(
			test_root(async |outside| repository
				.settle(outside, &w.acme, &transition, &fence)
				.await)
			.await,
			Err(aidash_application::Error::Conflict(_))
		));
		assert_eq!(
			crate::database::test_root(async |outside| w
				.store
				.task(outside, &w.acme, task.id)
				.await)
			.await
			.unwrap()
			.status,
			task.status
		);
	};

	// The grant of a Run that never started, and then of one that did. It is
	// newer than the Run this Node has.
	let task = w.task().await;
	let remote = Uuid::new_v4();
	let grant = Uuid::new_v4();
	let db = w.store.pool.fixture_driver();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'alice',ARRAY['alice',$6],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')")
		.bind(grant)
		.bind(task.id)
		.bind(task.thread_id)
		.bind(NodeName::derived("acme").as_str())
		.bind(Uuid::new_v4())
		.bind("aidash://peer/main/agents/fixture@1.0.0")
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_remote_execution (grant_id, tenant, admission_id, task_id, task_revision, initial_task, human_requests) VALUES ($1, 'acme', $2, $3, $4, '{}'::jsonb, '[]'::jsonb)")
		.bind(grant)
		.bind(remote)
		.bind(task.id)
		.bind(task.revision)
		.execute(db)
		.await
		.unwrap();
	let attempt = AttemptId::for_run(remote, 0);
	let failed = || SettlementOutcome::RunAttempt {
		task_id: task.id,
		run_id: remote,
		attempt_id: attempt,
		disposition: RunDisposition::Failed {
			failure: SUMMARY_REJECTED,
		},
	};
	refused(failed(), attempt, &task).await;
	sqlx::query("UPDATE authorization_remote_execution SET activated_at = CURRENT_TIMESTAMP, created_at = CURRENT_TIMESTAMP + interval '1 hour' WHERE grant_id = $1")
		.bind(grant)
		.execute(db)
		.await
		.unwrap();
	refused(failed(), attempt, &task).await;

	// An item that ended with a Fold Conflict nobody saw.
	let attempt = AttemptId::for_queue_item(task.id);
	refused(
		SettlementOutcome::QueueItemAttempt {
			queue: "pages".into(),
			item_id: "page-1".into(),
			attempt_id: attempt,
			disposition: QueueItemDisposition::Failed {
				failure: BoundaryFailure::Fold(FoldFailureCode::Conflict),
			},
		},
		attempt,
		&task,
	)
	.await;
}

#[rstest]
#[tokio::test]
async fn child_creation_checks_for_replay_only_after_the_parent_ends(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "Children")
		.await
		.unwrap();
	let parent = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Parent", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let input = new_task("Child", None, Some(parent.id));
	let key = Some("child");
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let (child, sql) = crate::egress_tests::statements::recorded(
		store.create_task_in(&mut tx, thread.id, &input, "alice", key),
	)
	.await;
	let child = child.unwrap();
	tx.commit().await.unwrap();
	// Only the INSERT needs the key while the parent is open.
	assert_eq!(sql.iter().filter(|s| s.contains("creation_key")).count(), 1);
	let replay = async || {
		store
			.create_task(&acme, thread.id, &input, "alice", key)
			.await
			.unwrap()
	};
	assert_eq!(replay().await.id, child.id);
	let different = new_task("Different", None, Some(parent.id));
	assert!(matches!(
		store
			.create_task(&acme, thread.id, &different, "alice", key)
			.await,
		Err(crate::Error::Conflict(_))
	));

	for task in [&child, &parent] {
		store
			.abandon_task(&acme, task.id, task.revision, "Done")
			.await
			.unwrap();
	}
	assert_eq!(replay().await.id, child.id);
	for fresh in [Some("new-child"), None] {
		assert!(matches!(
			store
				.create_task(&acme, thread.id, &input, "alice", fresh)
				.await,
			Err(crate::Error::Conflict(_))
		));
	}
}

/// The Home has no row for a Run that another Node executes. The fence of its
/// input still holds back an answer that did not see that input.
#[rstest]
#[tokio::test]
async fn a_remote_answer_waits_for_an_input_it_did_not_see_without_a_local_run(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "Remote output fence")
		.await
		.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Remote task", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let run_id = Uuid::new_v4();
	let input = format!("human:{run_id}:{}", Uuid::new_v4());
	test_root(async |outside| {
		store
			.reserve_remote_run_message(
				outside,
				&acme,
				task.id,
				run_id,
				"aidash://executor",
				&input,
				"correction",
			)
			.await?;
		store
			.commit_remote_run_message_with_sequence(
				outside,
				&acme,
				task.id,
				run_id,
				&input,
				"correction",
				Some(1),
			)
			.await
	})
	.await
	.unwrap();
	let key = format!("aidash://executor:{}:{run_id}:0:output", task.id);
	let answer = async |included_input_seq, content| {
		test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &acme, async |tx| {
					store
						.run_message_output_in(
							tx,
							FencedRunMessageOutput {
								thread: thread.id,
								task_id: task.id,
								run_id,
								included_input_seq,
								sender: "agent@aidash://executor",
								content,
								key: &key,
							},
						)
						.await
				})
				.await
		})
		.await
	};
	assert!(matches!(
		answer(0, "stale answer").await,
		Err(crate::Error::TransactionPending)
	));
	assert_eq!(
		answer(1, "corrected answer").await.unwrap().content,
		"corrected answer"
	);
}

/// A Task that nobody started has no Run whose phase could name its end. The
/// port abandons it all the same, and once.
#[rstest]
#[tokio::test]
async fn the_port_abandons_a_task_that_nobody_started(#[future] database: DatabaseFixture) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store.create_thread(&acme, "alice", "Open").await.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Later", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	assert_eq!(task.status, TaskStatus::Open);
	let transition = TerminalTransition::from_settlement(
		SettlementRecord::new(
			SettlementId::for_pre_start(task.id, task.revision + 1),
			SettlementOutcome::PreStartTermination {
				end: PreStartTermination::Task {
					task_id: task.id,
					disposition: PreStartDisposition::Abandoned {
						reason: NonEmptyReason::parse("Nobody needs it any more.").unwrap(),
					},
				},
			},
			vec![],
			vec![],
			vec![],
			None,
			Utc::now(),
		)
		.unwrap(),
	)
	.unwrap();
	let fence = TerminalFence {
		task_id: task.id,
		task_revision: task.revision,
		run_revision: None,
	};
	let repository = SettlementRepository {
		store: store.clone(),
	};
	let settled =
		test_root(async |outside| repository.settle(outside, &acme, &transition, &fence).await)
			.await
			.unwrap();
	assert_eq!(settled.outcome(), transition.settlement().outcome());
	let ended =
		crate::database::test_root(async |outside| store.task(outside, &acme, task.id).await)
			.await
			.unwrap();
	assert_eq!(
		(ended.status, ended.revision),
		(TaskStatus::Abandoned, task.revision + 1)
	);
	// The same end sent again finds its record and writes nothing.
	let replayed =
		test_root(async |outside| repository.settle(outside, &acme, &transition, &fence).await)
			.await
			.unwrap();
	assert_eq!(replayed, settled);
	assert_eq!(
		crate::database::test_root(async |outside| store.task(outside, &acme, task.id).await)
			.await
			.unwrap()
			.revision,
		ended.revision
	);
}

/// A call that an earlier save closed is no longer open when the Run ends, and
/// the end still names it, so a person answers for it before a resume (#1195).
#[rstest]
#[tokio::test]
async fn an_end_names_a_call_the_run_moved_on_from(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	// A new input makes the Run think again, so it never returns to its call.
	let mut thinking = w.run().await;
	thinking.state = RunState::Thinking(Default::default());
	w.store
		.save_run(
			&w.acme,
			&thinking,
			w.worker,
			aidash_domain::run_state::RunEventKind::MessageReceived,
		)
		.await
		.unwrap();
	w.lease_again().await;

	let settled = w.fail().await;
	let [call] = settled.unrecorded_calls() else {
		panic!("{:?}", settled.unrecorded_calls());
	};
	assert_eq!(call.tool, "workspace_write");
	assert!(call.moved_on);
	assert_eq!(
		settled.effective_retry_class(&[]),
		RetryClass::RequiresHuman
	);
}

#[rstest]
#[tokio::test]
async fn prose_free_technical_retry_under_same_goal_and_guardrails(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	// The Run failed with zero Completion Messages (#1621).
	let settled = w.fail().await;
	assert_eq!(settled.completion_message_id(), None);
	assert_eq!(settled.unrecorded_calls().len(), 1);
	assert!(!settled.unrecorded_calls()[0].moved_on);
	assert_eq!(
		settled.outcome().retry_class(),
		RetryClass::SameGoalEligible
	);
	assert_eq!(
		settled.effective_retry_class(&[]),
		RetryClass::RequiresHuman
	);
	let failed = w.task().await;
	assert_eq!(failed.status, TaskStatus::Failed);

	// 1. Rejected while a call nobody recorded is unacknowledged.
	let mut tx = w.begin().await;
	denied(
		resume(
			&mut tx,
			&failed,
			same_goal(&failed, 100),
			Some(w.authority()),
		)
		.await,
		ResumeDenied::UnacknowledgedExternalCalls,
	);
	tx.rollback().await.unwrap();

	// 2. Rejected for anybody but the person who gave the Task.
	let mut tx = w.begin().await;
	let unauthorized = crate::apps::identity::services::goal_edits::change_under(
		tx.as_mut(),
		&failed,
		"mallory",
		same_goal(&failed, 101),
		Some(w.authority()),
	)
	.await;
	assert!(matches!(
		unauthorized,
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::PolicyDenied
		))
	));
	tx.rollback().await.unwrap();

	// 3. Rejected for a stale revision.
	let mut tx = w.begin().await;
	let stale = goals::Change {
		expected_revision: failed.revision - 1,
		..same_goal(&failed, 102)
	};
	assert!(conflicts(
		resume(&mut tx, &failed, stale, Some(w.authority())).await
	));
	tx.rollback().await.unwrap();

	// 4. Acknowledge the call and resume under the SAME Goal, without a message.
	w.acknowledge(&settled).await;
	let mut tx = w.begin().await;
	let resend = resume(
		&mut tx,
		&failed,
		same_goal(&failed, 103),
		Some(w.authority()),
	)
	.await
	.unwrap();
	assert!(resend.is_none(), "the Run executes here");
	tx.commit().await.unwrap();
	let resumed = w.task().await;
	assert_eq!(resumed.status, TaskStatus::Running);
	assert_eq!(resumed.revision, failed.revision + 1);
	let restarted = w.run().await;
	assert_eq!(restarted.phase(), aidash_domain::RunPhase::Thinking);
	assert_eq!(
		restarted.context.goal_resume_settlement,
		Some(settled.id().as_uuid())
	);
	assert_eq!(
		restarted.context.goal_resume_operation,
		Some(Uuid::from_u128(103))
	);
	assert_eq!(restarted.context.completion_attempt, 1);

	// 5. The same request again changes nothing. Another operation may not take
	// the attempt that already went on.
	for (operation, accepted) in [(103, true), (104, false)] {
		let mut tx = w.begin().await;
		let again = goals::Change {
			expected_revision: failed.revision,
			..same_goal(&resumed, operation)
		};
		let answered = resume(&mut tx, &resumed, again, Some(w.authority())).await;
		if accepted {
			assert!(answered.unwrap().is_none());
		} else {
			assert!(conflicts(answered));
		}
		tx.commit().await.unwrap();
		assert_eq!(w.run().await.context.completion_attempt, 1);
		assert_eq!(w.task().await.revision, resumed.revision);
	}

	// 6. A cancelled attempt never goes on, and names only its own calls.
	let mut tx = w.begin().await;
	w.store
		.transition_in(
			&mut tx,
			resumed.id,
			resumed.revision,
			&w.owner,
			TaskStatus::Cancelled,
			&Ending::cancelled(CancelReason::AuthorityRevoked),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let cancelled = w.settled().await;
	assert_eq!(
		cancelled.outcome().attempt_id(),
		Some(AttemptId::for_run(w.run, 1))
	);
	assert!(cancelled.unrecorded_calls().is_empty());
	assert_eq!(cancelled.outcome().retry_class(), RetryClass::Never);
	let ended = w.task().await;
	let mut tx = w.begin().await;
	assert!(conflicts(
		resume(&mut tx, &ended, same_goal(&ended, 105), Some(w.authority())).await
	));
	tx.rollback().await.unwrap();
}

/// Each fact alone keeps the attempt from going on, whatever the record says.
#[rstest]
#[tokio::test]
async fn a_resume_reads_every_live_fact_in_its_own_transaction(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	let settled = w.fail().await;
	w.acknowledge(&settled).await;
	let failed = w.task().await;

	// Nobody proved the authority, it lapsed, or it is over another Run.
	for authority in [
		None,
		Some(goals::RunAuthority {
			current: false,
			..w.authority()
		}),
		Some(goals::RunAuthority {
			run: Uuid::new_v4(),
			current: true,
		}),
	] {
		let mut tx = w.begin().await;
		let refused = resume(&mut tx, &failed, same_goal(&failed, 200), authority).await;
		assert!(
			matches!(
				refused,
				Err(crate::Error::ForbiddenBecause(
					ForbiddenReason::ReadRecheckFailed
				))
			),
			"{authority:?}"
		);
		tx.rollback().await.unwrap();
	}
	let mut tx = w.begin().await;
	assert!(matches!(
		crate::apps::identity::services::goal_edits::change(
			tx.as_mut(),
			&failed,
			"alice",
			same_goal(&failed, 201)
		)
		.await,
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::ReadRecheckFailed
		))
	));
	tx.rollback().await.unwrap();

	let mut tx = w.begin().await;
	spend_budget(&mut tx).await;
	denied(
		resume(
			&mut tx,
			&failed,
			same_goal(&failed, 202),
			Some(w.authority()),
		)
		.await,
		ResumeDenied::BudgetUnavailable,
	);
	tx.rollback().await.unwrap();

	for (sql, id, expected) in [
		(
			"UPDATE task_executions SET control = 'PAUSED', control_source = 'deployment_administrator', control_revision = CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END WHERE id = $1",
			w.run,
			ResumeDenied::ResourcesUnavailable,
		),
		(
			"UPDATE threads SET archived_at = now() WHERE id = $1",
			failed.thread_id,
			ResumeDenied::ResourcesUnavailable,
		),
		// The call is open again, so it could still land.
		(
			"UPDATE invocations SET status = 'STARTED' WHERE run_id = $1",
			w.run,
			ResumeDenied::UnsafeExternalDispatchState,
		),
	] {
		let mut tx = w.begin().await;
		native::query(sql).bind(id).execute(&mut *tx).await.unwrap();
		denied(
			resume(
				&mut tx,
				&failed,
				same_goal(&failed, 203),
				Some(w.authority()),
			)
			.await,
			expected,
		);
		tx.rollback().await.unwrap();
	}

	// The Task took in a Deliverable that was withdrawn since.
	let mut tx = w.begin().await;
	taint(&mut tx, failed.id).await;
	denied(
		resume(
			&mut tx,
			&failed,
			same_goal(&failed, 204),
			Some(w.authority()),
		)
		.await,
		ResumeDenied::RequiresGoalChange,
	);
	tx.rollback().await.unwrap();

	// With none of these it goes on.
	let mut tx = w.begin().await;
	resume(
		&mut tx,
		&failed,
		same_goal(&failed, 205),
		Some(w.authority()),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(w.task().await.status, TaskStatus::Running);
}

/// Withdraw a Deliverable that the Root Task `task` consumed.
async fn taint(tx: &mut Transaction, task: Uuid) {
	let withdrawn = DeliverableId::new();
	let produced = ProducedDeliverable::new(
		withdrawn,
		AttemptId::new(),
		"producer",
		DeliverableKind::DriveFile,
		Some(Sha256Digest::parse(&"a".repeat(64)).unwrap()),
		Some(64),
	)
	.unwrap();
	lineage::record_produced_in(tx.as_mut(), "acme", task, &produced)
		.await
		.unwrap();
	lineage::record_consumed_input_in(
		tx.as_mut(),
		"acme",
		task,
		&ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: task.to_string(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([withdrawn]),
		},
	)
	.await
	.unwrap();
	lineage::apply_replace_in(
		tx.as_mut(),
		"acme",
		task,
		"producer",
		&[withdrawn],
		Uuid::new_v4(),
		&NonEmptyReason::parse("upstream retracted").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
}

/// What the parent gave up is recorded however the parent itself ends (#1952).
#[rstest]
#[case::failed(TaskStatus::Failed)]
#[case::cancelled(TaskStatus::Cancelled)]
#[tokio::test]
async fn a_parent_that_does_not_complete_still_names_the_children_it_abandoned(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] status: TaskStatus,
) {
	let w = World::new(database.await, run).await;
	let parent = w.task().await;
	let child = w
		.store
		.create_task(
			&w.acme,
			parent.thread_id,
			&new_task("Early", None, Some(parent.id)),
			"alice",
			None,
		)
		.await
		.unwrap();
	made_by(&w.store, child.id, w.run).await;
	assert_eq!(
		w.store
			.abandon_unassigned_for_run(&w.acme, parent.id, &w.owner, w.run, &[child.id])
			.await
			.unwrap(),
		vec![child.id]
	);

	let causes = summary_rejected();
	let ending = Ending {
		evidence: AttemptEvidence {
			causes: Some(&causes),
			cancelled: Some(CancelReason::AuthorityRevoked),
			..AttemptEvidence::default()
		},
		..Ending::default()
	};
	let parent = w.task().await;
	let mut tx = w.begin().await;
	w.store
		.transition_in(
			&mut tx,
			parent.id,
			parent.revision,
			&w.owner,
			status,
			&ending,
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let settled = w.settled().await;
	let SettlementOutcome::RunAttempt {
		run_id,
		disposition,
		..
	} = settled.outcome()
	else {
		panic!("the parent's Run ends with it: {settled:?}");
	};
	assert_eq!(*run_id, w.run);
	assert_eq!(
		*disposition,
		if status == TaskStatus::Failed {
			RunDisposition::Failed {
				failure: SUMMARY_REJECTED,
			}
		} else {
			RunDisposition::Cancelled {
				reason: CancelReason::AuthorityRevoked,
			}
		}
	);
	let [abandoned] = settled.abandoned_children() else {
		panic!("{:?}", settled.abandoned_children());
	};
	assert_eq!(abandoned.task_id, child.id);
	assert_eq!(abandoned.title, "Early");
	assert!(abandoned.early_abandonment);
	// The call the Run left open is recovered by the same end.
	assert_eq!(settled.unrecorded_calls().len(), 1);

	// The Run ends later and adopts what its Task settled.
	let mut run = w.run().await;
	run.state = RunState::Failed(TerminalState {});
	run.causes = summary_rejected();
	let saved = w
		.store
		.save_run(
			&w.acme,
			&run,
			w.worker,
			aidash_domain::run_state::RunEventKind::Failed,
		)
		.await
		.unwrap();
	assert_eq!(
		saved.phase(),
		if status == TaskStatus::Failed {
			aidash_domain::RunPhase::Failed
		} else {
			aidash_domain::RunPhase::Cancelled
		}
	);
	assert_eq!(w.settled().await, settled);
}

#[rstest]
#[tokio::test]
async fn one_worker_claims_the_judgment_and_replays_the_committed_home_receipt(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_domain::{
		goal::{
			Judgment, JudgmentOutcome, PendingJudgment, Verdict, VerdictRecord,
			evidence::JudgmentValidityFingerprint,
			judge_input_digest,
			settlement::{JudgmentSubject, LogicalJudgmentKey},
		},
		identity::commands,
		run_state::RunEventKind,
	};
	let w = World::new(database.await, run).await;
	let mut run = w.run().await;
	let mut tx = w.begin().await;
	let (goal, revision) = goals::judgment_target(tx.as_mut(), w.task).await.unwrap();
	tx.commit().await.unwrap();
	let digest = judge_input_digest(&Default::default(), "Report", revision).unwrap();
	let epoch = run.state.tool().unwrap().response_epoch;
	let key = LogicalJudgmentKey {
		subject: JudgmentSubject::StandaloneRun { run_id: run.id },
		response_epoch: epoch,
		goal_revision: revision,
		validity: JudgmentValidityFingerprint::parse(digest.as_str()).unwrap(),
	};
	run.context.goal_judging.pending = Some(Box::new(PendingJudgment {
		key,
		attempt_index: 0,
		outcome: JudgmentOutcome::InFlightUnknown,
	}));
	let checkpoint = RunEventKind::GoalCheckpoint;
	let mut claimed = w
		.store
		.save_run(&w.acme, &run, w.worker, checkpoint)
		.await
		.unwrap();
	// Even a duplicate continuation with the same live lease cannot overwrite the winner.
	assert!(matches!(
		w.store.save_run(&w.acme, &run, w.worker, checkpoint).await,
		Err(crate::Error::Conflict(_))
	));
	let paid = VerdictRecord {
		run_id: run.id,
		response_epoch: epoch,
		goal: goal.unwrap(),
		judgment: Judgment {
			verdict: Verdict::Met,
			reason: "Reviewed".into(),
			unmet_criterion: None,
			correction: None,
		},
		model: Some(aidash_domain::registry::EntityRef {
			id: "judge".into(),
			version: "1".into(),
		}),
		same_family_judge: false,
		cost_nanocredits: Some(123),
		judged_at: Utc::now(),
		input_digest: Some(digest),
		identity: None,
	};
	claimed
		.context
		.goal_judging
		.pending
		.as_mut()
		.unwrap()
		.outcome = JudgmentOutcome::Recorded(Box::new(paid.clone()));
	w.store
		.save_run(&w.acme, &claimed, w.worker, checkpoint)
		.await
		.unwrap();
	let first = commands::goal_verdict(run.id, &paid, revision);
	let mut tx = w.begin().await;
	let receipt = goals::record_at(tx.as_mut(), w.task, &paid, revision)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	// Lose the acknowledgment, recover from PostgreSQL and resend through the scoped wire format.
	let restored = w.run().await.context.goal_judging.pending.unwrap();
	let JudgmentOutcome::Recorded(recovered) = restored.outcome else {
		panic!("missing paid verdict")
	};
	let replay = commands::goal_verdict(run.id, &recovered, restored.key.goal_revision);
	let a = commands::prepare("goal_verdict", &first).unwrap();
	let b = commands::prepare("goal_verdict", &replay).unwrap();
	assert_eq!((a.request_key, a.digest), (b.request_key, b.digest));
	let proposed = serde_json::from_value(replay["verdict"].clone()).unwrap();
	assert_eq!(paid, proposed);
	let mut tx = w.begin().await;
	assert_eq!(
		goals::record_at(tx.as_mut(), w.task, &proposed, revision)
			.await
			.unwrap(),
		receipt
	);
	let task = goals::locked_task(tx.as_mut(), w.task).await.unwrap();
	assert_eq!(
		goals::detail(tx.as_mut(), &task).await.unwrap().verdicts,
		vec![receipt]
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn home_rejects_a_judgment_of_a_restored_goal_even_on_replay(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_domain::goal::{Judgment, Verdict, VerdictRecord};

	let w = World::new(database.await, run).await;
	let mut tx = w.begin().await;
	let original = goals::locked_task(tx.as_mut(), w.task).await.unwrap();
	let (_, previous) = goals::judgment_target(tx.as_mut(), w.task).await.unwrap();
	let proposed = VerdictRecord {
		run_id: w.run,
		response_epoch: 1,
		goal: original.goal.clone().unwrap(),
		judgment: Judgment {
			verdict: Verdict::Impossible,
			reason: "The original request cannot be met".into(),
			unmet_criterion: None,
			correction: None,
		},
		model: None,
		same_family_judge: false,
		cost_nanocredits: None,
		judged_at: Utc::now(),
		input_digest: None,
		identity: None,
	};
	for goal in [Some("Review last year's figures".into()), original.goal] {
		let task = goals::locked_task(tx.as_mut(), w.task).await.unwrap();
		let change = goals::Change {
			goal,
			expected_revision: task.revision,
			resume: false,
			operation_id: None,
		};
		crate::apps::identity::services::goal_edits::change(
			tx.as_mut(),
			&task,
			&task.created_by,
			change,
		)
		.await
		.unwrap();
	}
	let task = goals::locked_task(tx.as_mut(), w.task).await.unwrap();
	let current = goals::detail(tx.as_mut(), &task).await.unwrap().revision();
	assert_ne!(previous, current);
	assert_eq!(
		goals::judgment_target(tx.as_mut(), w.task).await.unwrap(),
		(task.goal.clone(), current)
	);
	assert!(matches!(
		goals::record_at(tx.as_mut(), w.task, &proposed, previous).await,
		Err(crate::Error::Conflict(_))
	));
	let mut fresh = proposed.clone();
	fresh.judgment.verdict = Verdict::Met;
	fresh.judgment.reason = "Reviewed the latest figures".into();
	let recorded = goals::record_at(tx.as_mut(), w.task, &fresh, current)
		.await
		.unwrap();
	assert_eq!(recorded.identity.unwrap().goal_revision, current);
	assert!(matches!(
		goals::record_at(tx.as_mut(), w.task, &proposed, previous).await,
		Err(crate::Error::Conflict(_))
	));
	let detail = goals::detail(tx.as_mut(), &task).await.unwrap();
	assert_eq!(detail.verdicts.len(), 1);
	assert_eq!(detail.verdicts[0].judgment.verdict, Verdict::Met);
	tx.commit().await.unwrap();

	// Reuse the very same response epoch for a fresh prompt. A stale Human
	// Request would conflict on the key even if the Run save had been skipped.
	use crate::apps::execution::repositories::store::RunSave;
	let run = w.run().await;
	let stale = RunSave::LocalGoal {
		revision: previous,
		prompt: Some("Obsolete question".into()),
	};
	assert!(
		w.store
			.save_step(&w.acme, &run, w.worker, stale)
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(w.run().await.phase(), run.phase());
	let fresh = RunSave::LocalGoal {
		revision: current,
		prompt: Some("What is the new target?".into()),
	};
	let saved = w
		.store
		.save_step(&w.acme, &run, w.worker, fresh)
		.await
		.unwrap()
		.unwrap();
	let id = saved.context.goal_judging.pending_goal_request.unwrap();
	assert_eq!(
		w.run().await.context.goal_judging.pending_goal_request,
		Some(id)
	);
	assert_eq!(
		w.store
			.human_request_by_id(&w.acme, id)
			.await
			.unwrap()
			.prompt,
		"What is the new target?"
	);
}

/// A worker may stop after closing the inbox but before freezing the result.
/// The next worker must still send the verdict the Home identified (#2296).
#[rstest]
#[case::met(aidash_domain::goal::Verdict::Met, aidash_domain::RunPhase::Completed)]
#[case::impossible(
	aidash_domain::goal::Verdict::Impossible,
	aidash_domain::RunPhase::Failed
)]
#[tokio::test]
async fn finalization_preserves_the_home_verdict_for_freeze_after_restart(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] verdict: aidash_domain::goal::Verdict,
	#[case] phase: aidash_domain::RunPhase,
) {
	use aidash_domain::goal::{Judgment, VerdictRecord};

	let w = World::new(database.await, run).await;
	let mut run = w.run().await;
	let proposed = VerdictRecord {
		run_id: run.id,
		response_epoch: run.state.tool().unwrap().response_epoch,
		goal: w.task().await.goal.unwrap(),
		judgment: Judgment {
			verdict,
			reason: "Reviewed the report.".into(),
			unmet_criterion: None,
			correction: None,
		},
		model: None,
		same_family_judge: false,
		cost_nanocredits: None,
		judged_at: Utc::now(),
		input_digest: None,
		identity: None,
	};
	let mut tx = w.begin().await;
	let recorded = goals::record(tx.as_mut(), w.task, &proposed).await.unwrap();
	tx.commit().await.unwrap();
	let expected = recorded
		.adopt(
			AttemptId::for_run(run.id, 0),
			recorded.identity.as_ref().unwrap().goal_revision,
		)
		.unwrap();
	run.context.final_completion = Some(Box::new(aidash_domain::deliverable::Completion::new(
		w.task,
		&run.completion_key(),
		"Report reviewed.".into(),
		Some(recorded.judgment.clone()),
	)));
	run.context.goal_judging.last = Some(Box::new(recorded));
	assert!(
		w.store
			.begin_final_completion(&w.acme, &run, w.worker)
			.await
			.unwrap()
	);

	let writer = w.run().await.metadata();
	// Freeze from the committed row alone, without a worker's in-memory verdict.
	let mut tx = w.begin().await;
	let frozen = terminal::freeze_in(
		tx.as_mut(),
		&writer,
		phase,
		&Ending::default(),
		SettlementVersion::Frozen,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(frozen.record.outcome().verdict_ref(), Some(&expected));
}

#[rstest]
#[case::legacy(SettlementVersion::HomeOnly)]
#[case::current(SettlementVersion::Frozen)]
#[tokio::test]
async fn a_declaration_cannot_be_cancelled_as_unsent_after_freezing(
	#[future] database: DatabaseFixture,
	mut run: Record,
	#[case] version: SettlementVersion,
) {
	run.context.0["task_outcome"] = json!({"outcome":"could_not","reason":"instrument offline"});
	let w = World::new(database.await, run).await;
	let phase = aidash_domain::RunPhase::Cancelled;
	let writer = w.run().await.metadata();
	let mut tx = w.begin().await;
	assert!(
		terminal::run_end_in(tx.as_mut(), w.run, phase)
			.await
			.unwrap()
			.has_unsettled_declaration()
	);
	terminal::freeze_in(
		tx.as_mut(),
		&writer,
		aidash_domain::RunPhase::Failed,
		&Ending::default(),
		version,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut tx = w.begin().await;
	assert!(
		!terminal::run_end_in(tx.as_mut(), w.run, phase)
			.await
			.unwrap()
			.has_unsettled_declaration()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[case::owner(true)]
#[case::revision(false)]
#[tokio::test]
async fn a_superseded_freeze_cannot_recover_calls(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] replace_owner: bool,
) {
	let w = World::new(database.await, run).await;
	let mut stale = w.run().await.metadata();
	if replace_owner {
		stale.lease_owner = Some(Uuid::new_v4());
	} else {
		stale.revision -= 1;
	}
	let mut tx = w.begin().await;
	assert!(matches!(
		terminal::freeze_in(
			tx.as_mut(),
			&stale,
			aidash_domain::RunPhase::Failed,
			&Ending::default(),
			SettlementVersion::Frozen
		)
		.await,
		Err(crate::Error::Conflict(_))
	));
	tx.commit().await.unwrap();
	assert!(w.run().await.context.final_settlement.is_none());
}

/// A former delivery owner cannot freeze a contradictory new intent after
/// the attempt has already settled (ADR 0253 Section 1).
#[rstest]
#[case::legacy(SettlementVersion::HomeOnly)]
#[case::current(SettlementVersion::Frozen)]
#[tokio::test]
async fn a_late_freeze_cannot_replace_an_already_settled_attempt(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] version: SettlementVersion,
) {
	let w = World::new(database.await, run).await;
	let writer = w.run().await.metadata();
	let settled = w.fail().await;
	let before = w.run().await;
	assert_eq!(before.phase(), aidash_domain::RunPhase::Failed);
	assert!(before.context.final_settlement.is_none());

	// A former worker got its Home capability reply before losing ownership.
	// Its deferred freeze must not create another intent for this ended attempt.
	let mut tx = w.begin().await;
	let stale = terminal::freeze_in(
		tx.as_mut(),
		&writer,
		aidash_domain::RunPhase::Cancelled,
		&Ending::cancelled(CancelReason::AuthorityRevoked),
		version,
	)
	.await;
	if stale.is_ok() {
		tx.commit().await.unwrap();
	} else {
		tx.rollback().await.unwrap();
	}
	let after = w.run().await;
	assert_eq!(after.phase(), before.phase());
	assert_eq!(after.revision, before.revision);
	assert!(after.context.final_settlement.is_none());
	assert_eq!(w.settled().await, settled);
	// A canonical, already-settled receipt is also safe; a contradictory
	// successful freeze is not.
	if let Ok(frozen) = stale {
		assert_eq!(frozen.record, settled);
	}
}

/// The settlement a Home hears is fixed before the first send, with the version
/// it was sent in (ADR 0253 Section 1).
#[rstest]
#[tokio::test]
async fn a_frozen_settlement_keeps_its_content_and_version(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let w = World::new(database.await, run).await;
	let causes = summary_rejected();
	let ending = Ending {
		evidence: AttemptEvidence {
			causes: Some(&causes),
			..AttemptEvidence::default()
		},
		..Ending::default()
	};
	let writer = w.run().await.metadata();
	let failed = aidash_domain::RunPhase::Failed;
	let mut tx = w.begin().await;
	assert!(
		terminal::frozen_in(tx.as_mut(), w.run, failed)
			.await
			.unwrap()
			.is_none()
	);
	let first = terminal::freeze_in(
		tx.as_mut(),
		&writer,
		failed,
		&ending,
		SettlementVersion::HomeOnly,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(first.record.unrecorded_calls().len(), 1);

	// The Home learned the next version since. A resend is still the first one.
	let mut tx = w.begin().await;
	let again = terminal::freeze_in(
		tx.as_mut(),
		&writer,
		failed,
		&Ending::default(),
		SettlementVersion::Frozen,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(again.version, SettlementVersion::HomeOnly);
	assert_eq!(again.record, first.record);

	// The Run's own end stores exactly what was frozen, although its call is
	// closed by now and its last save names no cause.
	let mut run = w.run().await;
	run.state = RunState::Failed(TerminalState {});
	run.causes = RunCauses::default();
	w.store
		.save_run(
			&w.acme,
			&run,
			w.worker,
			aidash_domain::run_state::RunEventKind::Failed,
		)
		.await
		.unwrap();
	assert_eq!(w.settled().await, first.record);

	// An exact already-frozen replay after terminal commit remains safe and
	// keeps the first negotiated version, even if the peer upgraded meanwhile.
	let mut tx = w.begin().await;
	let ended_replay = terminal::freeze_in(
		tx.as_mut(),
		&writer,
		failed,
		&Ending::default(),
		SettlementVersion::Frozen,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(ended_replay.version, first.version);
	assert_eq!(ended_replay.record, first.record);
}

/// The Home's side of a resume for a Run on another Node: it is kept, sent
/// again as it was, and undone only while no send can have started it.
#[rstest]
#[tokio::test]
async fn a_remote_resume_is_resent_and_only_an_unheard_one_is_withdrawn(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store.create_thread(&acme, "alice", "Remote").await.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Report", Some("Produce quarterly report"), None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let owner = "aidash://peer/main/agents/fixture@1.0.0".to_owned();
	start(&store, task.id, &owner).await;
	let run = Uuid::new_v4();
	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'alice',ARRAY['alice',$6],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')")
		.bind(grant)
		.bind(task.id)
		.bind(thread.id)
		.bind(NodeName::derived("acme").as_str())
		.bind(Uuid::new_v4())
		.bind(&owner)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_remote_execution (grant_id, tenant, admission_id, task_id, task_revision, initial_task, human_requests, activated_at) VALUES ($1, 'acme', $2, $3, $4, '{}'::jsonb, '[]'::jsonb, CURRENT_TIMESTAMP)")
		.bind(grant)
		.bind(run)
		.bind(task.id)
		.bind(task.revision + 1)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();

	// The executing Node's own record settles the Task here.
	let attempt = AttemptId::for_run(run, 0);
	let frozen = SettlementRecord::new(
		SettlementId::for_attempt(attempt),
		SettlementOutcome::RunAttempt {
			task_id: task.id,
			run_id: run,
			attempt_id: attempt,
			disposition: RunDisposition::Failed {
				failure: SUMMARY_REJECTED,
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		Utc::now(),
	)
	.unwrap();
	// A record that names a technical failure does not settle a Task whose
	// Agent said it could not reach the goal: only the first may start again.
	let could_not = OutcomeDeclaration {
		outcome: aidash_domain::goal::TaskOutcome::CouldNot,
		reason: None,
	};
	let mut tx = store.pool.begin(&acme).await.unwrap();
	assert!(conflicts(
		store
			.transition_in(
				&mut tx,
				task.id,
				task.revision + 1,
				&owner,
				TaskStatus::Failed,
				&Ending {
					evidence: AttemptEvidence {
						declared: Some(&could_not),
						..AttemptEvidence::default()
					},
					received: Some(&frozen),
					..Ending::default()
				},
			)
			.await
	));
	tx.rollback().await.unwrap();

	let mut tx = store.pool.begin(&acme).await.unwrap();
	let failed = store
		.transition_in(
			&mut tx,
			task.id,
			task.revision + 1,
			&owner,
			TaskStatus::Failed,
			&Ending {
				received: Some(&frozen),
				..Ending::default()
			},
		)
		.await
		.unwrap();
	let settled = settlements::latest_for_task_in(tx.as_mut(), task.id)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(settled.id(), frozen.id());
	assert_eq!(settled.outcome(), frozen.outcome());
	let authority = Some(goals::RunAuthority { run, current: true });

	// The Node refuses the only send, so the Task ends again as it was.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let sent = resume(&mut tx, &failed, same_goal(&failed, 300), authority)
		.await
		.unwrap()
		.expect("the Run executes on another Node");
	assert_eq!(sent.grant_id, grant);
	assert_eq!(sent.resume.settlement_id, settled.id().as_uuid());
	assert_eq!(
		store_status(&mut tx, task.id).await,
		(TaskStatus::Running, failed.revision + 1)
	);
	goals::resume::withdraw_in(tx.as_mut(), "acme", task.id, &sent.resume)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let refused =
		crate::database::test_root(async |outside| store.task(outside, &acme, task.id).await)
			.await
			.unwrap();
	assert_eq!(
		(refused.status, refused.revision),
		(TaskStatus::Failed, failed.revision + 2)
	);

	// A person asks again. The answer is lost, so the same request goes out as
	// it was, and no other operation takes its place.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let sent = resume(&mut tx, &refused, same_goal(&refused, 301), authority)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	let running =
		crate::database::test_root(async |outside| store.task(outside, &acme, task.id).await)
			.await
			.unwrap();
	let again = |operation| goals::Change {
		expected_revision: refused.revision,
		..same_goal(&running, operation)
	};
	let mut tx = store.pool.begin(&acme).await.unwrap();
	assert!(conflicts(
		resume(&mut tx, &running, again(302), authority).await
	));
	tx.rollback().await.unwrap();
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let resent = resume(&mut tx, &running, again(301), authority)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(resent.resume, sent.resume);
	// The first send may have started the attempt unheard, so a refusal of the
	// second one leaves the Task with the Run.
	goals::resume::withdraw_in(tx.as_mut(), "acme", task.id, &resent.resume)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let kept =
		crate::database::test_root(async |outside| store.task(outside, &acme, task.id).await)
			.await
			.unwrap();
	assert_eq!(
		(kept.status, kept.revision),
		(TaskStatus::Running, running.revision)
	);
}

async fn store_status(tx: &mut Transaction, task: Uuid) -> (TaskStatus, i64) {
	let task = goals::task(tx.as_mut(), task, false).await.unwrap();
	(task.status, task.revision)
}

// Match the production ResumeSettlement handler: acquire the strongest Run
// lock and decode that transaction's current row before checking its facts.
async fn resume_received_locked(
	tx: &mut Transaction,
	run: Uuid,
	settled: &SettlementRecord,
	request: &goals::RemoteResume,
) -> crate::Result<aidash_domain::RunInspection> {
	let raw = goals::locked_execution(tx.as_mut(), run)
		.await?
		.expect("the fixture Run exists");
	goals::resume::resume_received_in(tx.as_mut(), raw.decode()?, settled, request).await
}

/// The executing Node's side: it checks the record against its own Run and
/// facts, and answers a repeated request before any of them.
#[rstest]
#[tokio::test]
async fn the_executing_node_checks_a_resume_again_before_it_restarts(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	const STOP: &str = "UPDATE task_executions SET control = 'PAUSED', control_source = 'deployment_administrator', control_revision = CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END WHERE id = $1";
	let w = World::new(database.await, run).await;
	let settled = w.fail().await;
	let request = |operation: u128, acknowledged: BTreeSet<Uuid>| goals::RemoteResume {
		settlement_id: settled.id().as_uuid(),
		operation_id: Uuid::from_u128(operation),
		acknowledged,
		goal_rewritten: false,
	};
	let checked: BTreeSet<Uuid> = settled
		.unrecorded_calls()
		.iter()
		.map(|call| call.invocation_id)
		.collect();
	assert_eq!(checked.len(), 1);

	let mut tx = w.begin().await;
	denied(
		resume_received_locked(&mut tx, w.run, &settled, &request(400, BTreeSet::new())).await,
		ResumeDenied::UnacknowledgedExternalCalls,
	);
	tx.rollback().await.unwrap();

	// The record of a later attempt, or of another Run, is not this one's.
	for (run, attempt) in [(w.run, 1), (Uuid::new_v4(), 0)] {
		let attempt = AttemptId::for_run(run, attempt);
		let other = SettlementRecord::new(
			SettlementId::for_attempt(attempt),
			SettlementOutcome::RunAttempt {
				task_id: w.task,
				run_id: run,
				attempt_id: attempt,
				disposition: RunDisposition::Failed {
					failure: SUMMARY_REJECTED,
				},
			},
			vec![],
			vec![],
			vec![],
			None,
			Utc::now(),
		)
		.unwrap();
		let mut tx = w.begin().await;
		denied(
			resume_received_locked(
				&mut tx,
				w.run,
				&other,
				&goals::RemoteResume {
					settlement_id: other.id().as_uuid(),
					..request(401, checked.clone())
				},
			)
			.await,
			ResumeDenied::TargetMismatch,
		);
		tx.rollback().await.unwrap();
	}

	let mut tx = w.begin().await;
	native::query(STOP)
		.bind(w.run)
		.execute(&mut *tx)
		.await
		.unwrap();
	denied(
		resume_received_locked(&mut tx, w.run, &settled, &request(402, checked.clone())).await,
		ResumeDenied::ResourcesUnavailable,
	);
	tx.rollback().await.unwrap();

	let mut tx = w.begin().await;
	resume_received_locked(&mut tx, w.run, &settled, &request(403, checked.clone()))
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let restarted = w.run().await;
	assert_eq!(restarted.phase(), aidash_domain::RunPhase::Thinking);
	assert_eq!(restarted.context.completion_attempt, 1);

	// Its answer was lost and a Safety Stop came since. The attempt did start.
	let mut tx = w.begin().await;
	native::query(STOP)
		.bind(w.run)
		.execute(&mut *tx)
		.await
		.unwrap();
	let replayed = resume_received_locked(&mut tx, w.run, &settled, &request(403, checked.clone()))
		.await
		.unwrap();
	assert_eq!(replayed.revision, restarted.revision);
	assert!(conflicts(
		resume_received_locked(&mut tx, w.run, &settled, &request(404, checked)).await
	));
	tx.rollback().await.unwrap();
}

/// The Run of a receiving Card works on the Home's Task. The Card's private
/// Root Task ends with it, on an attempt of its own.
#[rstest]
#[case::failed(aidash_domain::RunPhase::Failed, TaskStatus::Failed)]
#[case::cancelled(aidash_domain::RunPhase::Cancelled, TaskStatus::Cancelled)]
#[tokio::test]
async fn a_receiving_cards_root_task_settles_apart_from_the_homes_attempt(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] phase: aidash_domain::RunPhase,
	#[case] status: TaskStatus,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let card = store.create_thread(&acme, "alice", "Card").await.unwrap();
	let root = store
		.create_task(&acme, card.id, &new_task("Root", None, None), "alice", None)
		.await
		.unwrap();
	let record = Record {
		agent_id: aidash_domain::tool::conductor::ID.into(),
		..run
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	{
		let mut tx = store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		lock_order::execute_update_for_mode(
			tx.as_mut(),
			LockResource::Threads,
			vec![LockKey::Uuid(card.id)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("incoming_admission"), record.id)
					.and_where(Expr::col("id").eq(Expr::value(card.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let mut metadata = goals::locked_execution(tx.as_mut(), record.id)
		.await
		.unwrap()
		.unwrap()
		.metadata;
	tx.rollback().await.unwrap();
	assert!(!metadata.is_local(store.deployment.as_str()));
	metadata.causes = summary_rejected();
	start(
		&store,
		root.id,
		&metadata.executor_subject(store.deployment.as_str()),
	)
	.await;

	let mut tx = store.pool.begin(&acme).await.unwrap();
	conducted::stop_received(tx.as_mut(), &store, &metadata, phase)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	assert_eq!(
		crate::database::test_root(async |outside| store.task(outside, &acme, root.id).await)
			.await
			.unwrap()
			.status,
		status
	);
	let repo = SettlementRepository {
		store: store.clone(),
	};
	let settled = test_root(async |outside| repo.latest_for_task(outside, &acme, root.id).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		*settled.outcome(),
		SettlementOutcome::TaskAttempt {
			task_id: root.id,
			attempt_id: AttemptId::for_task(root.id, 0),
			disposition: if status == TaskStatus::Failed {
				RunDisposition::Failed {
					failure: SUMMARY_REJECTED,
				}
			} else {
				RunDisposition::Cancelled {
					reason: CancelReason::RequesterCancelled,
				}
			},
		}
	);
	assert!(
		test_root(async |outside| repo.latest_for_run(outside, &acme, record.id).await)
			.await
			.unwrap()
			.is_none(),
		"the Run's own end settles the Home's attempt"
	);
}

/// The calls of a stopped attempt are the Run's, so only a person who may
/// control the Run reads them, and only that person answers for them.
#[rstest]
#[tokio::test]
async fn a_stopped_attempt_names_its_calls_only_to_who_may_control_the_run(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "stopped-attempt").await;
	let bundle = serde_json::from_value(json!({
		"tenant": env.tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all", "effect": "allow", "subjects": {"any": true},
				"actions": ["*"], "resources": {"kinds": ["*"]}
			},
			{
				"id": "no-control", "effect": "deny", "subjects": {"ids": ["bob"]},
				"actions": ["run.control"], "resources": {"kinds": ["*"]}
			}
		]
	}))
	.unwrap();
	env.authorization
		.replace(&env.tenant, 1, bundle, "fixture")
		.await
		.unwrap();
	let mut tx = env.begin().await;
	let (_, run) = env.seed_conducted_card(&mut tx, "Stopped").await;
	native::query("INSERT INTO invocations (idempotency_key, run_id, tool, input, status, replay_safe, tenant) VALUES ($1, $2, 'workspace_write', '{}', 'STARTED', false, $3)")
		.bind(format!("{}:write", run.id))
		.bind(run.id)
		.bind(env.tenant.as_str())
		.execute(&mut *tx)
		.await
		.unwrap();
	let root = goals::locked_task(tx.as_mut(), run.task_id).await.unwrap();
	let causes = summary_rejected();
	let attempt = terminal::attempt_in(tx.as_mut(), &root, Some(run.id))
		.await
		.unwrap();
	terminal::end_task_in(
		tx.as_mut(),
		&root,
		attempt,
		TaskStatus::Failed,
		&Ending {
			evidence: AttemptEvidence {
				causes: Some(&causes),
				..AttemptEvidence::default()
			},
			..Ending::default()
		},
		&mut next_revision(root.id),
	)
	.await
	.unwrap()
	.unwrap();
	tx.commit().await.unwrap();

	let f = database.federation(env.store.clone());
	let hidden = crate::database::run_owner(crate::database::run_root(async |outside| {
		interaction::task_goal(outside, &f, &env.bob, root.id, None).await
	}))
	.await
	.unwrap();
	assert_eq!(hidden.goal, root.goal);
	assert!(hidden.stopped.is_none());
	let stopped = crate::database::run_owner(crate::database::run_root(async |outside| {
		interaction::task_goal(outside, &f, &env.alice, root.id, None).await
	}))
	.await
	.unwrap()
	.stopped
	.unwrap();
	assert_eq!(stopped.retry_class, RetryClass::RequiresHuman);
	let [call] = &stopped.unrecorded_calls[..] else {
		panic!("{:?}", stopped.unrecorded_calls);
	};
	assert_eq!(call.tool, "workspace_write");
	assert!(call.acknowledgement.is_none());

	let checked = |settlement_id| goals::Acknowledge {
		settlement_id,
		note: "The file was not written.".into(),
	};
	let refused = crate::database::run_owner(crate::database::run_root(async |outside| {
		interaction::acknowledge_call(
			outside,
			&f,
			&env.bob,
			root.id,
			call.invocation_id,
			checked(stopped.settlement_id),
		)
		.await
	}))
	.await;
	assert!(refused.unwrap_err().is_forbidden());
	// Another end than the one the Task stands on.
	assert!(conflicts(
		crate::database::run_owner(crate::database::run_root(async |outside| {
			interaction::acknowledge_call(
				outside,
				&f,
				&env.alice,
				root.id,
				call.invocation_id,
				checked(Uuid::new_v4()),
			)
			.await
		}))
		.await
	));
	let answered = crate::database::run_owner(crate::database::run_root(async |outside| {
		interaction::acknowledge_call(
			outside,
			&f,
			&env.alice,
			root.id,
			call.invocation_id,
			checked(stopped.settlement_id),
		)
		.await
	}))
	.await
	.unwrap()
	.stopped
	.unwrap();
	assert_eq!(answered.retry_class, RetryClass::SameGoalEligible);
	let given = answered.unrecorded_calls[0]
		.acknowledgement
		.as_ref()
		.unwrap();
	assert_eq!(given.acknowledged_by, "alice");
	assert_eq!(given.note, "The file was not written.");
}

/// The part of a Task's end that its caller brings.
fn next_revision(task: Uuid) -> UpdateStatement {
	let mut update = Query::update();
	update
		.value_expr(
			Alias::new("revision"),
			Expr::col("revision").add(Expr::value(1_i64)),
		)
		.and_where(Expr::col("id").eq(Expr::value(task)));
	update
}

/// `child` as a Task that a Run created.
async fn made_by(store: &Store, child: Uuid, run: Uuid) {
	sqlx::query("INSERT INTO authorization_task_origins (task_id, tenant, source_run_id, root_subject, subject_chain) VALUES ($1, 'acme', $2, 'alice', ARRAY['alice','fixture-agent'])")
		.bind(child)
		.bind(run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
}

/// The nested completion futures exceed the default stack in debug builds. The
/// database is opened on the same runtime that uses it: its pool belongs to
/// the runtime that created it.
#[rstest]
fn early_abandonment_survives_crash_window_into_settlement_and_completion_message(
	database: DatabaseFuture,
	run: Record,
) {
	const STACK: usize = 64 * 1024 * 1024;
	std::thread::Builder::new()
		.stack_size(STACK)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.thread_stack_size(STACK)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move { abandon_across_a_crash(database.await, run).await });
		})
		.unwrap()
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

async fn abandon_across_a_crash(database: DatabaseFixture, run: Record) {
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "CrashWindow")
		.await
		.unwrap();
	let parent = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Parent", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let worker = Uuid::new_v4();
	let (run_id, owner) = insert_running_run(&database, &store, run, &parent, worker).await;

	let early = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Early", None, Some(parent.id)),
			"alice",
			None,
		)
		.await
		.unwrap();
	let late = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Late", None, Some(parent.id)),
			"alice",
			None,
		)
		.await
		.unwrap();
	for child_id in [early.id, late.id] {
		made_by(&store, child_id, run_id).await;
	}

	// Commit early abandonment in Home DB (simulating AbandonAndWait before a worker crash).
	let abandoned_early = store
		.abandon_unassigned_for_run(&acme, parent.id, &owner, run_id, &[early.id])
		.await
		.unwrap();
	assert_eq!(abandoned_early, vec![early.id]);

	// A recovering caller cannot skip the unresolved child by submitting a
	// completed transition directly, even after another child was abandoned.
	let attempt = AttemptId::for_run(run_id, 0);
	let transition = TerminalTransition::from_settlement(
		SettlementRecord::new(
			SettlementId::for_attempt(attempt),
			SettlementOutcome::RunAttempt {
				task_id: parent.id,
				run_id,
				attempt_id: attempt,
				disposition: RunDisposition::Completed { verdict_ref: None },
			},
			vec![],
			vec![],
			vec![],
			None,
			Utc::now(),
		)
		.unwrap(),
	)
	.unwrap();
	let fence = TerminalFence {
		task_id: parent.id,
		task_revision: test_root(async |outside| store.task(outside, &acme, parent.id).await)
			.await
			.unwrap()
			.revision,
		run_revision: Some(
			test_root(async |outside| store.run(outside, &acme, run_id).await)
				.await
				.unwrap()
				.revision,
		),
	};
	let repository = SettlementRepository {
		store: store.clone(),
	};
	assert!(matches!(
		test_root(async |outside| repository.settle(outside, &acme, &transition, &fence).await).await,
		Err(aidash_application::Error::Conflict(reason)) if reason == "task has unresolved children"
	));
	assert_eq!(
		test_root(async |outside| store.task(outside, &acme, parent.id).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Running
	);
	assert_eq!(
		test_root(async |outside| store.task(outside, &acme, late.id).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Open
	);

	// Worker crashes and loses early_abandoned_tasks; completion arrives with plain "Done."
	// and only `late.id` in the completion-time abandon list.
	let completion = aidash_domain::deliverable::Completion::new(
		parent.id,
		"parent:complete",
		"Done.".into(),
		None,
	);
	store
		.complete_from_run(
			&acme,
			parent.id,
			&owner,
			"parent:complete",
			&completion,
			crate::store::Publication::by(run_id, false),
			None,
			&[late.id],
		)
		.await
		.unwrap();

	// Both early and late children record abandoned_by_run_id = run_id in Home DB.
	for child_id in [early.id, late.id] {
		let recorded: Option<Uuid> =
			sqlx::query_scalar("SELECT abandoned_by_run_id FROM tasks WHERE id = $1")
				.bind(child_id)
				.fetch_one(store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(recorded, Some(run_id));
	}

	// ADR 0258: Completion Message keeps Agent prose verbatim in `content` and
	// records Early and Late once each in the typed `Abandoned` completion report.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let mut rows = crate::apps::workspaces::models::Message::objects()
		.filter(
			crate::apps::workspaces::models::Message::field_idempotency_key()
				.eq(Some("parent:complete".to_owned())),
		)
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(rows.len(), 1);
	let message = rows.pop().unwrap();
	assert_eq!(message.content, "Done.");
	let persisted = message.into_completion(parent.id).unwrap();
	assert_eq!(persisted.text, "Done.");
	let abandoned_notices: Vec<_> = persisted
		.report
		.iter()
		.filter_map(|notice| match notice {
			aidash_domain::agent_result::CompletionNotice::Abandoned { titles, more } => {
				Some((titles, *more))
			}
			_ => None,
		})
		.collect();
	assert_eq!(abandoned_notices.len(), 1, "{:?}", persisted.report);
	let (titles, more) = abandoned_notices[0];
	assert_eq!(more, 0);
	assert_eq!(titles.len(), 2, "{titles:?}");
	assert_eq!(
		titles
			.iter()
			.filter(|title| title.as_str() == "Early")
			.count(),
		1,
		"{titles:?}"
	);
	assert_eq!(
		titles
			.iter()
			.filter(|title| title.as_str() == "Late")
			.count(),
		1,
		"{titles:?}"
	);

	// SettlementRecord records both children with accurate early_abandonment flags.
	let repo = SettlementRepository {
		store: store.clone(),
	};
	let settled = test_root(async |outside| repo.latest_for_task(outside, &acme, parent.id).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(settled.abandoned_children().len(), 2);
	let early_rec = settled
		.abandoned_children()
		.iter()
		.find(|c| c.task_id == early.id)
		.unwrap();
	let late_rec = settled
		.abandoned_children()
		.iter()
		.find(|c| c.task_id == late.id)
		.unwrap();
	assert!(early_rec.early_abandonment);
	assert!(!late_rec.early_abandonment);
}

/// ADR 0253 Section 3: a continued Task may hand on an Outside Version
/// from its earlier attempt, but cannot create another producing identity for it.
#[rstest]
fn continued_task_hands_over_earlier_outside_version_without_reproducing_it(
	database: DatabaseFuture,
	run: Record,
) {
	const STACK: usize = 64 * 1024 * 1024;
	std::thread::Builder::new()
		.stack_size(STACK)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(2)
				.thread_stack_size(STACK)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move { outside_version_origin(database.await, run).await });
		})
		.unwrap()
		.join()
		.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

async fn outside_version_origin(database: DatabaseFixture, run: Record) {
	use crate::apps::execution::repositories::deliverables;
	use aidash_domain::{
		deliverable::{Completion, OutsideVersion},
		run_state::RunEventKind,
		settlement::DeliverableBinding,
	};
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "Outside Origin")
		.await
		.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Report", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let worker = Uuid::new_v4();
	let (run_id, owner) = insert_running_run(&database, &store, run, &task, worker).await;
	let first = OutsideVersion {
		system: "Notebook".into(),
		item: "sample".into(),
		version: "revision-1".into(),
		url: None,
	};
	let second = OutsideVersion {
		version: "revision-2".into(),
		..first.clone()
	};
	let repo = SettlementRepository {
		store: store.clone(),
	};
	let mut first_id = None;

	for (index, note) in [first.clone(), second.clone()].into_iter().enumerate() {
		let run = test_root(async |outside| store.run(outside, &acme, run_id).await)
			.await
			.unwrap();
		let attempt = AttemptId::for_run(run_id, index as u32);
		assert_eq!(
			AttemptId::for_run(run_id, run.context.completion_attempt),
			attempt
		);
		let mut tx = store.pool.begin(&acme).await.unwrap();
		// The production note ledger stores the invocation key and pinned version.
		deliverables::record(
			&store,
			tx.as_mut(),
			&run,
			&format!("{run_id}:{index}:0"),
			&note,
		)
		.await
		.unwrap();
		let graph = lineage::load_graph_in(tx.as_mut(), "acme", task.id)
			.await
			.unwrap();
		assert!(
			graph
				.produced_by(attempt)
				.into_iter()
				.any(|made| made.kind() == DeliverableKind::OutsideReference)
		);
		tx.commit().await.unwrap();

		let key = format!("outside-origin:{index}");
		let mut completion = Completion::new(task.id, &key, "Done.".into(), None);
		// The production collector uses this Task-wide read.
		completion.deliverable.outside_versions =
			test_root(async |outside| store.outside_versions(outside, &acme, &run).await)
				.await
				.unwrap();
		assert_eq!(
			completion.deliverable.outside_versions,
			if index == 0 {
				vec![first.clone()]
			} else {
				vec![first.clone(), second.clone()]
			}
		);
		let (ended, completion) = store
			.complete_from_run(
				&acme,
				task.id,
				&owner,
				&key,
				&completion,
				crate::store::Publication::by(run_id, false),
				None,
				&[],
			)
			.await
			.unwrap();
		assert_eq!(ended.status, TaskStatus::Completed);
		let settlement =
			test_root(async |outside| repo.latest_for_task(outside, &acme, task.id).await)
				.await
				.unwrap()
				.unwrap();
		assert_eq!(settlement.outcome().attempt_id(), Some(attempt));
		let mut tx = store.pool.begin(&acme).await.unwrap();
		let graph = lineage::load_graph_in(tx.as_mut(), "acme", task.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let handed = graph.handed_over(completion.message_id);
		let output = settlement
			.produced_deliverables()
			.iter()
			.find(|output| {
				graph
					.bindings_for(output.id())
					.contains(&DeliverableBinding::OutsideVersion {
						deliverable_id: output.id(),
						version: note.clone(),
					})
			})
			.expect("new note is recorded at its producing attempt");
		assert_eq!(output.kind(), DeliverableKind::OutsideReference);
		assert_eq!(output.producer_attempt(), attempt);
		assert_eq!(graph.produced().get(&output.id()), Some(output));
		if let Some(first_id) = first_id {
			assert_eq!(handed, BTreeSet::from([first_id, output.id()]));
			assert_eq!(
				settlement.produced_deliverables(),
				std::slice::from_ref(output)
			);
			assert_eq!(
				graph.bindings_for(first_id),
				&[DeliverableBinding::OutsideVersion {
					deliverable_id: first_id,
					version: first.clone(),
				}]
			);
		} else {
			assert_eq!(handed, BTreeSet::from([output.id()]));
			assert_eq!(
				settlement.produced_deliverables(),
				std::slice::from_ref(output)
			);
			first_id = Some(output.id());

			// End the Run after Home completion, then use the production restart
			// used by accepted Root continuations. The fixture supplies the
			// already accepted continuation and reopens its Task, not an HTTP/UI gate.
			let mut run = test_root(async |outside| store.run(outside, &acme, run_id).await)
				.await
				.unwrap();
			run.state = RunState::Completed(TerminalState {});
			run.context.final_completion = Some(Box::new(completion));
			let ended_run = store
				.save_run(&acme, &run, worker, RunEventKind::Completed)
				.await
				.unwrap();
			start(&store, task.id, &owner).await;
			let mut tx = store.pool.begin(&acme).await.unwrap();
			let restarted = goals::restart(tx.as_mut(), ended_run, Uuid::new_v4())
				.await
				.unwrap();
			tx.commit().await.unwrap();
			assert_eq!(restarted.id, run_id);
			assert_eq!(restarted.context.completion_attempt, 1);
		}
	}
}
