//! Server integration tests for #1709 / ADR 0259: Runs waiting on a shared
//! Outage sleep until it is their turn, with bounded events/revisions, durable
//! wake obligations on `dependency_outages` transitions, and safe recovery across
//! worker restarts, dropped publications, and representative cancellation.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;

use aidash_application::{
	Error, Result,
	plan_connections::{Authorization, ExchangeRequest, Issued, RefreshFailure, Service},
	provider_access::KeyMaterialReader,
	provider_credentials::Store as SecretStore,
	tenancy::TEST_FIXTURE,
};
use aidash_domain::{
	Run, RunControl, RunPhase, RunState, WaitingState,
	plan_connections::{PlanModel, SCOPES},
	run_state::OutageCadence,
};
use aidash_server::{
	activation::{Broker, Settings},
	apps::identity::repositories::plan_connections::NativeRepository,
	federation::Federation,
	harness::Harness,
};
use async_trait::async_trait;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use secrecy::SecretString;
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::{Duration, Instant},
};
use tokio::sync::Notify;
use uuid::Uuid;

fn a(name: &str) -> Alias {
	Alias::new(name)
}

fn completion_sse() -> MockResponse {
	let completed = json!({
		"type": "response.completed",
		"response": {
			"status": "completed",
			"output": [{"type": "message", "content": [{"type": "output_text", "text": "Recovered."}]}],
			"usage": {"input_tokens": 10, "output_tokens": 3}
		}
	});
	MockResponse::text(format!("data: {completed}\n\n"))
		.with_header("content-type", "text/event-stream")
}

fn completion_chat() -> MockResponse {
	MockResponse::json(json!({
		"choices": [{"finish_reason": "stop", "message": {"content": "Recovered"}}],
		"usage": {"prompt_tokens": 3, "completion_tokens": 2}
	}))
}

#[derive(Default)]
struct MemorySecretStore {
	versions: Mutex<BTreeMap<String, Vec<Option<String>>>>,
}

#[async_trait]
impl SecretStore for MemorySecretStore {
	fn resource(&self, id: Uuid) -> String {
		format!("memory/{id}")
	}
	fn plan_resource(&self, id: Uuid) -> String {
		format!("aidash-store/plan-connections/{id}")
	}
	async fn create(&self, _: &mut aidash_application::OutsideTx, _: &str, id: Uuid) -> Result<()> {
		self.versions
			.lock()
			.unwrap()
			.insert(self.resource(id), vec![]);
		Ok(())
	}
	async fn create_plan(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		id: Uuid,
	) -> Result<()> {
		self.versions
			.lock()
			.unwrap()
			.insert(self.plan_resource(id), vec![]);
		Ok(())
	}
	async fn add_version(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		use secrecy::ExposeSecret;
		let mut versions = self.versions.lock().unwrap();
		let entry = versions
			.get_mut(resource)
			.ok_or_else(|| Error::NotFound("resource".into()))?;
		entry.push(Some(key.expose_secret().to_owned()));
		Ok(format!("{resource}/versions/{}", entry.len()))
	}
	async fn versions(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		let versions = self.versions.lock().unwrap();
		let entry = versions
			.get(resource)
			.ok_or_else(|| Error::NotFound("resource".into()))?;
		Ok(entry
			.iter()
			.enumerate()
			.filter(|(_, value)| value.is_some())
			.map(|(n, _)| format!("{resource}/versions/{}", n + 1))
			.collect())
	}
	async fn disable(&self, _: &mut aidash_application::OutsideTx, _: &str, _: &str) -> Result<()> {
		Ok(())
	}
	async fn destroy(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		version: &str,
	) -> Result<()> {
		let (resource, n) = version.rsplit_once("/versions/").unwrap();
		let n: usize = n.parse().unwrap();
		if let Some(entry) = self.versions.lock().unwrap().get_mut(resource) {
			entry[n - 1] = None;
		}
		Ok(())
	}
	async fn delete(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<()> {
		self.versions.lock().unwrap().remove(resource);
		Ok(())
	}
}

#[async_trait]
impl KeyMaterialReader for MemorySecretStore {
	async fn read(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_isolated(tenant, resource, version).await
	}
	async fn read_isolated(&self, _: &str, resource: &str, version: &str) -> Result<SecretString> {
		let (pinned, n) = version.rsplit_once("/versions/").unwrap();
		assert_eq!(pinned, resource);
		let n: usize = n.parse().unwrap();
		self.versions
			.lock()
			.unwrap()
			.get(resource)
			.and_then(|entry| entry.get(n - 1).cloned().flatten())
			.map(SecretString::from)
			.ok_or_else(|| Error::NotFound("version".into()))
	}
}

#[derive(Default)]
struct StaticPlanAuth;

#[async_trait]
impl Authorization for StaticPlanAuth {
	async fn exchange(&self, _: ExchangeRequest<'_>) -> Result<Issued> {
		unreachable!("direct connect fixture does not exchange codes")
	}
	async fn verify_id_token(&self, _: &SecretString, _: &str, _: &str) -> Result<String> {
		Ok("chatgpt-account-outage".into())
	}
	async fn refresh(
		&self,
		_: &str,
		_: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		Ok(Issued {
			access_token: "plan-access-2".into(),
			refresh_token: "plan-refresh-2".into(),
			id_token: None,
			expires_in: 3600,
			scope: Some(SCOPES.into()),
			earliest_refresh_at: None,
		})
	}
	async fn revoke(&self, _: &str, _: &SecretString) -> Result<()> {
		Ok(())
	}
	async fn models(&self, _: &SecretString) -> Result<Vec<PlanModel>> {
		Ok(vec![])
	}
}

async fn install_plan_connection(
	f: &mut Federation,
	tenant: &str,
	subject: &str,
	model_id: &str,
	openai_url: &str,
) -> String {
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		model_id, openai_url,
	);
	let secrets = Arc::new(MemorySecretStore::default());
	let plan_service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.store.control_pool.clone(),
			node: f.store.deployment.to_string(),
		}),
		store: secrets.clone(),
		reader: secrets,
		authorization: Arc::new(StaticPlanAuth),
	});
	f.store.plan_connections = Some(plan_service.clone());
	f.registry = f.registry.clone().with_plan_connections(true);

	let db = f.store.pool.fixture_driver();
	let identity = Uuid::new_v4();
	sqlx::query(
		&Query::insert()
			.into_table(a("dashboard_identities"))
			.columns(["id", "issuer", "subject", "last_valid_at"].map(a))
			.from_subquery(
				Query::select()
					.expr(Expr::val(identity))
					.expr(Expr::val("https://accounts.google.com"))
					.expr(Expr::val(format!("sub-{identity}")))
					.expr(Expr::cust("clock_timestamp()"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	let credential = Uuid::new_v4();
	sqlx::query(
		&Query::insert()
			.into_table(a("authorization_credentials"))
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"token_hash",
					"created_at",
					"expires_at",
					"issued_by",
				]
				.map(a),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::val(credential))
					.expr(Expr::val(tenant))
					.expr(Expr::val(subject))
					.expr(Expr::val(credential.as_bytes().repeat(2)))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust("clock_timestamp() + interval '1 day'"))
					.expr(Expr::val("fixture"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	sqlx::query(
		&Query::insert()
			.into_table(a("dashboard_mappings"))
			.columns(
				[
					"id",
					"identity_id",
					"tenant",
					"subject",
					"credential_id",
					"enabled",
				]
				.map(a),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::val(Uuid::new_v4()))
					.expr(Expr::val(identity))
					.expr(Expr::val(tenant))
					.expr(Expr::val(subject))
					.expr(Expr::val(credential))
					.expr(Expr::val(true))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();

	let connection_id = Uuid::now_v7();
	let resource = format!("aidash-store/plan-connections/{connection_id}");
	let now = chrono::Utc::now();
	sqlx::query(
		&Query::insert()
			.into_table(a("plan_connections"))
			.columns(
				[
					"id",
					"tenant",
					"subject",
					"provider",
					"state",
					"account",
					"client_id",
					"identity_id",
					"secret_resource",
					"pinned_version",
					"connected_at",
					"access_expires_at",
					"refresh_expires_at",
					"earliest_refresh_at",
					"refreshed_at",
					"revision",
				]
				.map(a),
			)
			.values_panic::<_, reinhardt::query::Value>([
				connection_id.into(),
				tenant.into(),
				subject.into(),
				"chatgpt".into(),
				"active".into(),
				"chatgpt-account-outage".into(),
				"app_test".into(),
				identity.into(),
				resource.clone().into(),
				format!("{resource}/versions/1").into(),
				now.into(),
				(now + chrono::Duration::hours(1)).into(),
				(now + chrono::Duration::days(30)).into(),
				(now + chrono::Duration::hours(1)).into(),
				now.into(),
				1_i64.into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	let plan_store = f.store.plan_connections.as_ref().unwrap();
	aidash_server::database::test_root(async |outside| {
		plan_store
			.store
			.create_plan(outside, tenant, connection_id)
			.await
	})
	.await
	.unwrap();
	let secret_payload = json!({
		"access_token": "plan-access-1",
		"refresh_token": "plan-refresh-1"
	})
	.to_string();
	let access_ver = aidash_server::database::test_root(async |outside| {
		plan_store
			.store
			.add_version(
				outside,
				tenant,
				&resource,
				&SecretString::from(secret_payload),
			)
			.await
	})
	.await
	.unwrap();
	sqlx::query("UPDATE plan_connections SET pinned_version = $1 WHERE id = $2")
		.bind(access_ver)
		.bind(connection_id)
		.execute(db)
		.await
		.unwrap();

	let agent_id = format!("plan-agent-{}", Uuid::new_v4().simple());
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id": format!("plan-model-{}", Uuid::new_v4().simple()),
		"version": "1.0.0",
		"kind": "model",
		"name": {"en": "Plan model"},
		"description": {"en": "Plan allowance test"},
		"config": {
			"provider": "chatgpt",
			"model_id": model_id,
			"endpoint": "https://api.openai.com/v1",
			"plan_connection": "chatgpt",
			"context_window": 128000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {}
		}
	}))
	.unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id": agent_id,
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Plan agent"},
		"description": {"en": "Plan allowance test"},
		"config": {
			"model": {"id": model.id, "version": "1.0.0"},
			"projection_version": "native",
			"instructions": "Answer concisely.",
			"bindings": [],
			"remove_default": ["file_search", "file_read"]
		}
	}))
	.unwrap();
	let tenant_name = aidash_domain::tenancy::TenantName::new(tenant).unwrap();
	crate::common::register_entry(&f.registry, &tenant_name, model).await;
	crate::common::register_entry(&f.registry, &tenant_name, agent.clone()).await;
	common::approve_agent(f, tenant, &agent).await;
	agent_id
}

async fn start_worker_pool_with_settings(
	f: &Federation,
	settings: Settings,
	slots: usize,
) -> (
	tokio::sync::watch::Sender<bool>,
	tokio::task::JoinHandle<()>,
) {
	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let handle = tokio::spawn(async move {
		let mut workers = tokio::task::JoinSet::new();
		for _ in 0..slots.max(1) {
			let worker = worker.clone();
			let mut single = settings.clone();
			single.slots = 1;
			let stopping = stopping.clone();
			workers.spawn(async move {
				let _ = worker.run_worker_with_settings(single, stopping).await;
			});
		}
		while workers.join_next().await.is_some() {}
	});
	(stop, handle)
}

async fn start_worker_pool(
	f: &Federation,
	schema: &str,
	slots: usize,
	recovery_ms: u64,
) -> (
	tokio::sync::watch::Sender<bool>,
	tokio::task::JoinHandle<()>,
) {
	let settings = Settings {
		namespace: schema.to_owned(),
		slots: 1,
		recovery: Duration::from_millis(recovery_ms),
		fallback: Duration::from_millis(recovery_ms),
		status: Duration::from_millis(250),
		..Default::default()
	};
	start_worker_pool_with_settings(f, settings, slots).await
}

async fn stop_worker_pool(
	stop: tokio::sync::watch::Sender<bool>,
	handle: tokio::task::JoinHandle<()>,
) {
	stop.send_replace(true);
	let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

async fn wait_for_runs<F>(f: &Federation, expected: usize, predicate: F) -> Vec<Run>
where
	F: Fn(&[Run]) -> bool,
{
	let start = Instant::now();
	loop {
		let runs = aidash_server::database::test_root(async |outside| {
			f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if runs.len() == expected && predicate(&runs) {
			return runs;
		}
		assert!(
			start.elapsed() < Duration::from_secs(180),
			"timed out waiting for {expected} runs (have {}); states: {:?}",
			runs.len(),
			runs.iter()
				.map(|r| (r.id, r.phase(), r.control, r.revision, r.lease_owner))
				.collect::<Vec<_>>()
		);
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
}

async fn event_count(f: &Federation, run_id: Uuid, kind: &str) -> i64 {
	sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = $1 AND data->>'run_id' = $2")
		.bind(kind)
		.bind(run_id.to_string())
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn open_representative(f: &Federation) -> Uuid {
	let rep: String = sqlx::query_scalar(
		"SELECT state #>> '{open,representative}' FROM dependency_outages WHERE state->>'open' IS NOT NULL LIMIT 1",
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	Uuid::parse_str(&rep).unwrap()
}

/// 1. Amplification bound: 20 members through a simulated 1 h plan-allowance
/// Outage; events and revision growth stay within a per-member constant.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_members_through_one_hour_plan_allowance_outage_have_bounded_events_and_revisions(
	#[from(common::runtime)]
	#[allow(unused_variables)]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFuture,
) {
	let fixture = fixture.await;
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();

	let openai = MockServiceWorker::new();
	openai.start().await;
	let exhausted = Arc::new(AtomicBool::new(true));
	let calls = Arc::new(AtomicUsize::new(0));
	let exhausted_flag = exhausted.clone();
	let call_counter = calls.clone();
	openai.handle(rest::post("/responses").respond_with(move |_| {
		call_counter.fetch_add(1, Ordering::SeqCst);
		if exhausted_flag.load(Ordering::SeqCst) {
			return MockResponse::json(json!({"error":{
				"code":"subscription_sharing_usage_limit_exceeded","message":"limit detail"
			}}))
			.with_status(429);
		}
		completion_sse()
	}));

	let (_, token, _) = common::bootstrap(&f, &app, &openai.url()).await;
	let model_id = format!("gpt-amp-{}", Uuid::new_v4().simple());
	let agent_id = install_plan_connection(&mut f, "acme", "alice", &model_id, &openai.url()).await;
	app.context.set_singleton(f.clone());

	let broker = Broker::provision(
		&f.config.nats_url,
		f.config.deployment.as_str(),
		&Settings {
			namespace: schema.clone(),
			..Default::default()
		},
	)
	.await
	.unwrap();

	common::start_agent_on_node(
		&app,
		&token,
		"acme",
		"Plan outage 0",
		"Answer",
		None,
		&agent_id,
	)
	.await;
	let (stop, handle) = start_worker_pool(&f, &schema, 4, 200).await;

	// Let the first Run open the shared PlanAllowance outage cleanly (`calls == 1`).
	wait_for_runs(&f, 1, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { cadence: OutageCadence::PlanAllowance, outage_id: Some(_), .. }))
		})
	})
	.await;
	assert_eq!(
		calls.load(Ordering::SeqCst),
		1,
		"first representative probed once"
	);

	for i in 1..20 {
		common::start_agent_on_node(
			&app,
			&token,
			"acme",
			&format!("Plan outage {i}"),
			"Answer",
			None,
			&agent_id,
		)
		.await;
	}

	// All 20 Runs must enter WaitingState::Outage (PlanAllowance, ~1h wake_at).
	let runs = wait_for_runs(&f, 20, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { cadence: OutageCadence::PlanAllowance, outage_id: Some(_), .. }))
		})
	})
	.await;
	assert_eq!(
		calls.load(Ordering::SeqCst),
		1,
		"only representative probed"
	);

	let snapshot_revs: BTreeMap<Uuid, i64> = runs.iter().map(|r| (r.id, r.revision)).collect();
	// Let recovery scans and deferred obligations run for 1.5s while the 1h outage stays open.
	tokio::time::sleep(Duration::from_millis(1500)).await;
	assert_eq!(
		calls.load(Ordering::SeqCst),
		1,
		"non-representatives must not probe while sleeping"
	);
	let mid_runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	for r in &mid_runs {
		assert_eq!(
			r.revision, snapshot_revs[&r.id],
			"futile scans must not bump revision for run {}",
			r.id
		);
	}

	// Recover the provider and advance ONLY the representative's due/wake_at
	// (the 19 members still sleep on their ~1h safety net).
	exhausted.store(false, Ordering::SeqCst);
	let rep_id = open_representative(&f).await;
	let mut rep_run = mid_runs.into_iter().find(|r| r.id == rep_id).unwrap();
	common::advance_provider_retry(&f.store, &mut rep_run, false).await;

	let completed = wait_for_runs(&f, 20, |runs| {
		runs.iter().all(|r| r.phase() == RunPhase::Completed)
	})
	.await;
	assert_eq!(calls.load(Ordering::SeqCst), 21);

	for r in &completed {
		let waiting_events = event_count(&f, r.id, "execution.outage_waiting").await;
		let resumed_events = event_count(&f, r.id, "execution.outage_resumed").await;
		assert!(
			waiting_events <= 2,
			"run {} emitted {waiting_events} outage_waiting events",
			r.id
		);
		assert_eq!(
			resumed_events, 1,
			"run {} emitted {resumed_events} outage_resumed events",
			r.id
		);
		// Twelve writes with one outage wait; a second wait adds its own pair.
		assert!(
			r.revision <= 10 + 2 * waiting_events,
			"run {} revision inflated to {} with {waiting_events} outage waits",
			r.id,
			r.revision
		);
	}

	stop_worker_pool(stop, handle).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	common::cleanup(f, &url, &schema).await;
}

/// 2. Worker restart while the cohort is calling: remaining members still reach
/// Release and complete.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_restart_while_cohort_is_calling_still_completes_all_members(
	#[from(common::runtime)]
	#[allow(unused_variables)]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFuture,
) {
	let fixture = fixture.await;
	let (mut f, url, schema) = fixture.runtime.parts();
	f.config.lease_seconds = 10;
	let app = fixture.application.clone();
	app.context.set_singleton(f.clone());

	let server = MockServiceWorker::new();
	server.start().await;

	#[derive(Clone, Copy, PartialEq, Eq)]
	enum Mode {
		Down,
		HoldCohort,
		Open,
	}
	let mode = Arc::new(Mutex::new(Mode::Down));
	let representative_probed = Arc::new(AtomicBool::new(false));
	let cohort_entered = Arc::new(AtomicUsize::new(0));
	let release_barrier = Arc::new(Notify::new());

	let mode_h = mode.clone();
	let probed_h = representative_probed.clone();
	let entered_h = cohort_entered.clone();
	let barrier_h = release_barrier.clone();
	server.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
		let current = *mode_h.lock().unwrap();
		match current {
			Mode::Down => MockResponse::json(json!({"error":{"message":"down"}})).with_status(503),
			Mode::HoldCohort => {
				// First call in HoldCohort is the representative's probe (succeeds to open Release).
				if !probed_h.swap(true, Ordering::SeqCst) {
					completion_chat()
				} else {
					entered_h.fetch_add(1, Ordering::SeqCst);
					let notified = barrier_h.notified();
					tokio::task::block_in_place(|| {
						tokio::runtime::Handle::current().block_on(async {
							let _ = tokio::time::timeout(Duration::from_secs(30), notified).await;
						});
					});
					completion_chat()
				}
			}
			Mode::Open => completion_chat(),
		}
	}));

	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	let broker = Broker::provision(
		&f.config.nats_url,
		f.config.deployment.as_str(),
		&Settings {
			namespace: schema.clone(),
			..Default::default()
		},
	)
	.await
	.unwrap();

	common::start_agent_on_node(
		&app,
		&token,
		"acme",
		"Restart member 0",
		"Reply",
		None,
		"research",
	)
	.await;
	let (stop1, handle1) = start_worker_pool(&f, &schema, 4, 200).await;
	wait_for_runs(&f, 1, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { outage_id: Some(_), .. }))
		})
	})
	.await;
	for i in 1..7 {
		common::start_agent_on_node(
			&app,
			&token,
			"acme",
			&format!("Restart member {i}"),
			"Reply",
			None,
			"research",
		)
		.await;
	}
	let runs = wait_for_runs(&f, 7, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { outage_id: Some(_), .. }))
		})
	})
	.await;

	// Let the representative succeed and hold the first cohort mid-call.
	*mode.lock().unwrap() = Mode::HoldCohort;
	let rep_id = open_representative(&f).await;
	let mut rep_run = runs.into_iter().find(|r| r.id == rep_id).unwrap();
	common::advance_provider_retry(&f.store, &mut rep_run, false).await;

	let start = Instant::now();
	while cohort_entered.load(Ordering::SeqCst) < 2 {
		assert!(
			start.elapsed() < Duration::from_secs(120),
			"cohort did not start calling"
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}

	// Simulate worker crash/restart while cohort members are mid-call.
	*mode.lock().unwrap() = Mode::Open;
	handle1.abort();
	drop(stop1);
	release_barrier.notify_waiters();
	// Wait for the 10-second worker leases to expire before starting the replacement worker.
	tokio::time::sleep(Duration::from_secs(11)).await;

	let (stop2, handle2) = start_worker_pool(&f, &schema, 4, 200).await;
	// A call the crash cut off may have been billed, so its Run waits for a
	// person instead of asking the provider again.
	let settled = wait_for_runs(&f, 7, |runs| {
		runs.iter()
			.all(|r| r.phase() == RunPhase::Completed || r.control == RunControl::Paused)
	})
	.await;
	let held = settled
		.iter()
		.filter(|r| r.phase() != RunPhase::Completed)
		.collect::<Vec<_>>();
	assert!(
		held.len() <= cohort_entered.load(Ordering::SeqCst),
		"only a Run cut off mid-call waits for a person: {held:?}"
	);
	for run in held {
		let detail = &run.causes.current_wait.as_ref().unwrap().detail;
		assert!(detail.contains("no saved response"), "{detail}");
		common::expect(
			common::post(
				&app,
				&token,
				&format!("/api/executions/{}/control", run.id),
				json!({"action":"resume"}),
			)
			.await,
			200,
		);
	}
	let completed = wait_for_runs(&f, 7, |runs| {
		runs.iter().all(|r| r.phase() == RunPhase::Completed)
	})
	.await;
	assert_eq!(completed.len(), 7);

	stop_worker_pool(stop2, handle2).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	common::cleanup(f, &url, &schema).await;
}

/// 3. Dropped `run_activations` publication: the `due` scan alone wakes the
/// next representative and the cohort.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_run_activations_publication_still_wakes_representative_and_cohort_via_due_scan(
	#[from(common::runtime)]
	#[allow(unused_variables)]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFuture,
) {
	let fixture = fixture.await;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();

	let server = MockServiceWorker::new();
	server.start().await;
	let healthy = Arc::new(AtomicBool::new(false));
	let healthy_h = healthy.clone();
	server.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
		if healthy_h.load(Ordering::SeqCst) {
			completion_chat()
		} else {
			MockResponse::json(json!({"error":{"message":"down"}})).with_status(503)
		}
	}));

	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	let broker = Broker::provision(
		&f.config.nats_url,
		f.config.deployment.as_str(),
		&Settings {
			namespace: schema.clone(),
			..Default::default()
		},
	)
	.await
	.unwrap();

	for i in 0..4 {
		common::start_agent_on_node(
			&app,
			&token,
			"acme",
			&format!("Dropped wake {i}"),
			"Reply",
			None,
			"research",
		)
		.await;
	}

	let directory = tempfile::tempdir().unwrap();
	let pause_file = directory.path().join("pause-consumers");
	let settings = Settings {
		namespace: schema.clone(),
		slots: 1,
		recovery: Duration::from_millis(200),
		fallback: Duration::from_millis(200),
		status: Duration::from_millis(250),
		test_pause_file: Some(pause_file.clone()),
		..Default::default()
	};
	let (stop, handle) = start_worker_pool_with_settings(&f, settings, 4).await;

	wait_for_runs(&f, 4, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { outage_id: Some(_), .. }))
		})
	})
	.await;

	// Pause NATS consumers so outage wake publications are dropped (purged from JetStream).
	std::fs::write(&pause_file, b"pause").unwrap();
	let rep_id = open_representative(&f).await;

	// Make `open.due` due now, cancel the representative, and ensure the next
	// representative's `outage` row is published & purged from NATS.
	sqlx::query(
		"UPDATE dependency_outages SET state = jsonb_set(state, '{open,due}', to_jsonb(clock_timestamp())) WHERE state->>'open' IS NOT NULL",
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, _) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/executions/{rep_id}/control"),
		json!({"action": "cancel"}),
	)
	.await;
	assert_eq!(status, 200);

	// Wait until the `outage` activation row is published to NATS, then purge the stream
	// so NATS delivery is dropped and only the `due` recovery scan can wake the Run.
	let start = Instant::now();
	loop {
		let published: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM run_activations WHERE reason = 'outage' AND published_at IS NOT NULL",
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		if published >= 1 {
			break;
		}
		assert!(start.elapsed() < Duration::from_secs(30));
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	broker
		.context
		.get_stream(&broker.stream_name)
		.await
		.unwrap()
		.purge()
		.await
		.unwrap();

	// Mark all `outage` obligations as already published in a future epoch so
	// the publisher doesn't republish them while recovery scan handles them.
	healthy.store(true, Ordering::SeqCst);
	// Also test dropped cohort wakes by letting the `due` scan drive everything:
	// keep consumers paused so NO NATS messages are ever delivered from here on!
	let completed = wait_for_runs(&f, 4, |runs| {
		runs.iter()
			.filter(|r| r.id == rep_id)
			.all(|r| r.phase() == RunPhase::Cancelled)
			&& runs
				.iter()
				.filter(|r| r.id != rep_id)
				.all(|r| r.phase() == RunPhase::Completed)
	})
	.await;
	assert_eq!(completed.len(), 4);

	std::fs::remove_file(&pause_file).unwrap();
	stop_worker_pool(stop, handle).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	common::cleanup(f, &url, &schema).await;
}

/// 4. Representative cancel: the named next representative (earliest `joined`)
/// probes within seconds and no other member wakes.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn representative_cancel_wakes_only_earliest_joined_next_representative_within_seconds(
	#[from(common::runtime)]
	#[allow(unused_variables)]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFuture,
) {
	let fixture = fixture.await;
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();

	let openai = MockServiceWorker::new();
	openai.start().await;
	let calls = Arc::new(AtomicUsize::new(0));
	let calls_h = calls.clone();
	openai.handle(rest::post("/responses").respond_with(move |_| {
		calls_h.fetch_add(1, Ordering::SeqCst);
		MockResponse::json(json!({"error":{
			"code":"subscription_sharing_usage_limit_exceeded","message":"limit detail"
		}}))
		.with_status(429)
	}));

	let (_, token, _) = common::bootstrap(&f, &app, &openai.url()).await;
	let model_id = format!("gpt-cancel-{}", Uuid::new_v4().simple());
	let agent_id = install_plan_connection(&mut f, "acme", "alice", &model_id, &openai.url()).await;
	app.context.set_singleton(f.clone());

	let broker = Broker::provision(
		&f.config.nats_url,
		f.config.deployment.as_str(),
		&Settings {
			namespace: schema.clone(),
			..Default::default()
		},
	)
	.await
	.unwrap();

	common::start_agent_on_node(
		&app,
		&token,
		"acme",
		"Cancel rep 0",
		"Answer",
		None,
		&agent_id,
	)
	.await;
	let (stop, handle) = start_worker_pool(&f, &schema, 2, 200).await;
	wait_for_runs(&f, 1, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { cadence: OutageCadence::PlanAllowance, outage_id: Some(_), .. }))
		})
	})
	.await;
	assert_eq!(calls.load(Ordering::SeqCst), 1);

	for i in 1..6 {
		common::start_agent_on_node(
			&app,
			&token,
			"acme",
			&format!("Cancel rep {i}"),
			"Answer",
			None,
			&agent_id,
		)
		.await;
	}

	let before_cancel = wait_for_runs(&f, 6, |runs| {
		runs.iter().all(|r| {
			matches!(&r.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { cadence: OutageCadence::PlanAllowance, outage_id: Some(_), .. }))
		})
	})
	.await;
	assert_eq!(calls.load(Ordering::SeqCst), 1);

	let rep_id = open_representative(&f).await;
	// Determine the earliest-joined non-representative member from dependency_outages.
	let joined_json: Value = sqlx::query_scalar(
		"SELECT state #> '{open,joined}' FROM dependency_outages WHERE state->>'open' IS NOT NULL LIMIT 1",
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let next_rep = joined_json
		.as_object()
		.unwrap()
		.iter()
		.filter_map(|(id, ts)| {
			let uuid = Uuid::parse_str(id).ok()?;
			if uuid == rep_id {
				return None;
			}
			let at = serde_json::from_value::<chrono::DateTime<chrono::Utc>>(ts.clone()).ok()?;
			Some((at, uuid))
		})
		.min()
		.unwrap()
		.1;

	// Set open.due to now so the next representative is immediately eligible to probe on handoff.
	sqlx::query(
		"UPDATE dependency_outages SET state = jsonb_set(state, '{open,due}', to_jsonb(clock_timestamp())) WHERE state->>'open' IS NOT NULL",
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();

	let revs_before: BTreeMap<Uuid, i64> =
		before_cancel.iter().map(|r| (r.id, r.revision)).collect();
	let cancel_at = Instant::now();
	let (status, _) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/executions/{rep_id}/control"),
		json!({"action": "cancel"}),
	)
	.await;
	assert_eq!(status, 200);

	// The named next representative must probe within seconds.
	while calls.load(Ordering::SeqCst) < 2 {
		assert!(
			cancel_at.elapsed() < Duration::from_secs(30),
			"next representative did not probe within 30s"
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	wait_for_runs(&f, 6, |runs| {
		runs.iter()
			.find(|r| r.id == next_rep)
			.is_some_and(|r| r.revision > revs_before[&next_rep] && r.lease_owner.is_none())
	})
	.await;

	// Give any stray wakes a moment, then verify no other member woke.
	tokio::time::sleep(Duration::from_millis(500)).await;
	assert_eq!(
		calls.load(Ordering::SeqCst),
		2,
		"only next representative probed"
	);
	assert_eq!(open_representative(&f).await, next_rep);
	let after = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	for r in &after {
		if r.id != rep_id && r.id != next_rep {
			assert_eq!(
				r.revision, revs_before[&r.id],
				"bystander run {} woke unexpectedly",
				r.id
			);
			assert_eq!(event_count(&f, r.id, "execution.outage_resumed").await, 0);
		}
	}
	let outage_wakes: Vec<Uuid> =
		sqlx::query_scalar("SELECT run_id FROM run_activations WHERE reason = 'outage'")
			.fetch_all(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(outage_wakes, vec![next_rep]);

	stop_worker_pool(stop, handle).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	common::cleanup(f, &url, &schema).await;
}
