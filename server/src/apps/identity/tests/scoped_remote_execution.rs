#![recursion_limit = "256"] // Layout of nested remote execution test futures exceeds 128 queries.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use common::upstream_fixtures;
use futures_util::{FutureExt, future::BoxFuture};
use reinhardt::ServerRouter as Router;
use upstream_fixtures::reply;
#[path = "scoped_remote_execution/command_refusals.rs"]
mod command_refusals;
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "scoped_remote_execution/connections.rs"]
mod connections;
#[path = "scoped_remote_execution/goal_edits.rs"]
mod goal_edits;
#[path = "scoped_remote_execution/knowledge_e2e.rs"]
mod knowledge_e2e;
#[path = "scoped_remote_execution/outside_versions.rs"]
mod outside_versions;
#[path = "scoped_remote_execution/parent_lease.rs"]
mod parent_lease;
#[path = "scoped_remote_execution/previews.rs"]
mod previews;
#[path = "scoped_remote_execution/queue_deliveries.rs"]
mod queue_deliveries;
#[path = "scoped_remote_execution/receiver_material.rs"]
mod receiver_material;
#[path = "../../execution/tests/support/sender_schedule.rs"]
mod sender_schedule;
#[path = "../../execution/tests/support/tenant_openrouter.rs"]
mod tenant_openrouter;
#[path = "scoped_remote_execution/tool_discovery.rs"]
mod tool_discovery;
use aidash_server::{
	domain::{NewTask, qualified_agent},
	federation::{Federation, Home},
	harness::Harness,
	registry::EntityRef,
};
use common::{cleanup, request};
use futures_util::StreamExt;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use tokio::sync::Mutex;
use tokio::sync::Notify;
use uuid::Uuid;

/// A four-byte blob whose content is unique to this file, so Node purge cannot
/// find it referenced by a sibling.
fn fixture_blob_path(f: &Federation, file: Uuid) -> std::path::PathBuf {
	let digest = aidash_server::capabilities::objects::digest(&file.as_bytes()[..4]);
	f.store
		.capabilities
		.0
		.storage
		.join("tenants")
		.join(aidash_server::capabilities::objects::digest(b"acme"))
		.join("sha256-g")
		.join(&digest[..2])
		.join(&digest[2..4])
		.join(digest)
		.join("g1")
}
async fn seed_fixture_blob(f: &Federation, file: Uuid) -> String {
	let digest = aidash_server::capabilities::objects::digest(&file.as_bytes()[..4]);
	sqlx::query(
		"INSERT INTO core_blobs(tenant,digest,size,storage_generation) VALUES ('acme',$1,4,1)",
	)
	.bind(&digest)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let path = fixture_blob_path(f, file);
	tokio::fs::create_dir_all(path.parent().unwrap())
		.await
		.unwrap();
	tokio::fs::write(path, &file.as_bytes()[..4]).await.unwrap();
	digest
}

/// The address of `f`'s default Node of the fixture Tenant, where its Runs
/// execute and its Threads live.
fn node_of(f: &Federation) -> String {
	aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme").to_string()
}

/// The revision `f`'s acme policy holds now. Startup installs the Tenant
/// Configurator's subject into an existing policy (#1155), so a fixture's
/// policy is no longer at the revision it was written at.
async fn live_revision(f: &Federation) -> i64 {
	sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A Home Thread message carrying `text`, as a semantic entry source. Thread
/// "memory" entries reach no Agent's automatic context since #1160 retired the
/// semantic-memory adapter; Agents read Thread knowledge through Workspace
/// Retrieval, which indexes messages.
async fn message_source(f: &Federation, thread: Uuid, text: &str) -> Value {
	let message = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			"human",
			text,
			Some(&Uuid::new_v4().to_string()),
		)
		.await
		.unwrap();
	json!({"kind":"message","id":message.id})
}

#[derive(Clone)]
struct ModelScript {
	requests: Arc<Mutex<Vec<Value>>>,
	hold: Arc<AtomicBool>,
	entered: Arc<Notify>,
	release: Arc<Notify>,
	reservations: Arc<Mutex<Option<ReservationCheck>>>,
	selected_attachment: Arc<Mutex<Option<String>>>,
	/// Tool-call responses after the first, for Runs that need several inferences.
	extra_tool_rounds: Arc<AtomicUsize>,
	material_calls: Arc<Mutex<std::collections::VecDeque<(String, Value)>>>,
}

#[derive(Clone)]
struct ReservationCheck {
	pools: Vec<sqlx::PgPool>,
	dispatcher: sqlx::PgPool,
	grant: Uuid,
	admission: Uuid,
	purpose: &'static str,
	/// Revoke the grant from inside the provider call (#1823).
	revoke: bool,
}
impl ReservationCheck {
	async fn before_http(&self) {
		if self.revoke {
			// Nothing holds the grant row during the Home's query embedding,
			// so the revocation commits at once.
			tokio::time::timeout(
				std::time::Duration::from_secs(10),
				sqlx::query("UPDATE authorization_remote_grants SET revoked = true WHERE id = $1")
					.bind(self.grant)
					.execute(&self.dispatcher),
			)
			.await
			.expect("the grant row is free during the Home's embedding")
			.unwrap();
		}
		let purposes = if self.purpose == "retrieval" {
			vec!["embedding", "memory"]
		} else {
			vec![self.purpose]
		};
		for pool in &self.pools {
			let count: i64 = {
				let query_bind_1 = self.grant;
				let query_bind_2 = self.admission;
				sqlx::query_scalar(
					&Query::select()
						.expr(Expr::cust("COUNT(*)"))
						.from(Alias::new("generation_remote_usage"))
						.and_where(Expr::col("grant_id").eq(Expr::value(query_bind_1)))
						.and_where(Expr::col("admission_id").eq(Expr::value(query_bind_2)))
						.and_where(Expr::col("purpose").is_in(purposes.clone()))
						.and_where(Expr::col("state").eq("RESERVED"))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(pool)
				.await
			}
			.unwrap();
			assert_eq!(
				count, 1,
				"every allowance owner must have committed its reservation before provider HTTP"
			);
		}
		let count: i64 = {
			let query_bind_1 = self.grant.to_string();
			sqlx::query_scalar(
				&Query::select()
					.expr(Expr::cust("COUNT(*)"))
					.from(Alias::new("generation_remote_dispatches"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(usage->>'grant_id'=? AND state='DISPATCHED')".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.and_where(Expr::cust("usage->>'purpose'").is_in(purposes))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&self.dispatcher)
			.await
		}
		.unwrap();
		assert_eq!(
			count, 1,
			"dispatch admission must commit before provider HTTP"
		);
	}
}
struct Pair {
	// Rebuilt applications must not release both node environments.
	_owners: Vec<common::RuntimeFixture>,
	model: ModelScript,
	drop_reply: Arc<Mutex<Option<String>>>,
	peers: Arc<PeerActivity>,
	a: Federation,
	b: Federation,
	aa: common::TestApplication,
	ba: common::TestApplication,
	source_policy: Value,
	receiver_policy: Value,
	token: String,
	receiver_token: String,
	task: Uuid,
	grant: Uuid,
	admission: Uuid,
	requests: Arc<Mutex<Vec<Value>>>,
	servers: Vec<upstream_fixtures::FixedServerGuard>,
	providers: Vec<Arc<reinhardt::test::fixtures::server::TestServerGuard>>,
	_msw_provider: Option<reinhardt_test::msw::MockServiceWorker>,
	au: String,
	bu: String,
	aschema: String,
	bschema: String,
	semantic: Option<SemanticFixture>,
	generation: Option<(Value, Value)>,
	_memory_recovery_directories: Vec<Arc<tempfile::TempDir>>,
	tenant_embedding: Option<tenant_openrouter::TenantOpenRouter>,
}
struct SemanticFixture {
	requests: Arc<Mutex<Vec<Value>>>,
	response: Arc<Mutex<Option<Value>>>,
	entry: Uuid,
	failing: Arc<AtomicBool>,
	reservations: Arc<Mutex<Option<ReservationCheck>>>,
}
impl Pair {
	/// A backstop for a step that keeps serving peer work without finishing;
	/// the slowest observed step is an order of magnitude shorter.
	const STEP_CEILING: std::time::Duration = std::time::Duration::from_secs(600);
	/// No peer response for this long means a stall. Activity is recorded when
	/// a response completes, so the bound exceeds the longest valid peer
	/// request: a semantic query may run for its full 120s transport timeout.
	const STEP_STALL: std::time::Duration = std::time::Duration::from_secs(150);
	/// Longer than the longest peer-call transport timeout (120s for a
	/// semantic query), so an in-flight call ends on its own.
	const IN_FLIGHT_GRACE: std::time::Duration = std::time::Duration::from_secs(180);
	async fn close(mut self) {
		self.providers.clear();
		for server in self.servers.drain(..) {
			server.abort();
			let _ = server.stopped().await;
		}
		cleanup(self.a.clone(), &self.au, &self.aschema).await;
		cleanup(self.b.clone(), &self.bu, &self.bschema).await;
	}
	fn activation(&self) -> String {
		format!(
			"/api/tasks/{}/remote-grants/{}/activate",
			self.task, self.grant
		)
	}
	async fn run(&self) -> aidash_server::domain::Run {
		aidash_server::database::test_root(async |outside| {
			self.b
				.store
				.run(outside, &TEST_FIXTURE, self.admission)
				.await
		})
		.await
		.unwrap()
	}
	async fn step(&self) {
		let worker = Harness {
			federation: self.b.clone(),
		};
		// One step can include many separately bounded peer/provider calls: a
		// single remote semantic retrieval `worker_once` served 20-59 peer responses in
		// 8-36s on a loaded host, and coverage instrumentation on hosted
		// runners stretches that past any fixed wall-clock bound. Bound the
		// step by served work instead, as `ScopedWorkerProcess::until` does,
		// without changing any production timeout, retry deadline or lease.
		let started = std::time::Instant::now();
		// Set by the watchdog; the loop stops after the in-flight call.
		let abandon = std::cell::Cell::new(false);
		let progress = async {
			loop {
				// Never start another call once the watchdog has fired; an
				// in-flight call is still awaited below.
				if abandon.get()
					|| worker.worker_once().await.unwrap()
					|| abandon.get()
					|| self.run().await.phase().is_terminal()
				{
					// Reconciliation can finish a generated run before another
					// lease is available. Callers still assert its exact final state.
					break;
				}
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
			}
		};
		tokio::pin!(progress);
		let stalled = loop {
			tokio::select! {
				() = &mut progress => break None,
				() = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
					let idle = self.peers.idle(started);
					if idle >= Self::STEP_STALL {
						break Some(format!("no peer response for {idle:.1?}"));
					}
					if started.elapsed() >= Self::STEP_CEILING {
						break Some(format!("still running after {:.1?}", started.elapsed()));
					}
				}
			}
		};
		if let Some(reason) = stalled {
			// Never cancel `worker_once` mid-call: let the in-flight call
			// release its lease first. Its longest peer call, a semantic
			// query, gives up after 120s, so allow well beyond that.
			abandon.set(true);
			let _ = tokio::time::timeout(Self::IN_FLIGHT_GRACE, &mut progress).await;
			let run = self.run().await;
			panic!(
				"scoped step must progress within its bounded retry delay ({reason}): phase={}, control={}, state={:?}",
				run.phase().as_str(),
				run.control.as_str(),
				run.state,
			);
		}
	}
}

/// Federation responses served by the in-test Home and receiver applications.
/// Every scoped worker step performs peer calls, so served work distinguishes
/// a slowly progressing Run from a stalled one independently of host speed.
struct PeerActivity {
	/// Hold a completed activation response before the Home can record it.
	activation_reply: std::sync::OnceLock<(Notify, Notify)>,
	legacy_home: std::sync::OnceLock<()>,
	origin: std::time::Instant,
	served: AtomicUsize,
	attachment_fetches: AtomicUsize,
	/// Starts of byte transfers, excluding authority checks at EOF.
	attachment_starts: AtomicUsize,
	deny_attachment_at_open: AtomicBool,
	spool_probe: std::sync::OnceLock<SpoolProbe>,
	note_probe: std::sync::OnceLock<outside_versions::NoteProbe>,
	/// Opt in for privacy and replay checks. Never print peer payloads.
	exchange: std::sync::OnceLock<std::sync::Mutex<String>>,
	/// Milliseconds after `origin` of the last served response.
	last: AtomicU64,
}
#[derive(Clone, Copy, Debug)]
enum SecondPart {
	Verified,
	Revoked,
	Corrupted,
}

struct SpoolProbe {
	outcome: SecondPart,
	directory: std::path::PathBuf,
	requests: Arc<Mutex<Vec<Value>>>,
	second_part: std::sync::OnceLock<(u64, usize)>,
}
impl SpoolProbe {
	fn spool_files(&self) -> impl Iterator<Item = std::fs::DirEntry> {
		std::fs::read_dir(&self.directory)
			.unwrap()
			.map(|entry| entry.unwrap())
			.filter(|entry| {
				entry
					.file_name()
					.to_string_lossy()
					.starts_with(aidash_application::worker_budget::SPOOL_FILE_PREFIX)
			})
	}
	fn image_bytes_written(&self) -> u64 {
		use std::io::Read as _;
		let prefix = &include_bytes!("../../execution/tests/support/media/pixel.png")[..32];
		self.spool_files()
			.filter_map(|entry| {
				let mut file = std::fs::File::open(entry.path()).unwrap();
				let mut header = [0; 32];
				(file.read_exact(&mut header).is_ok() && header == prefix)
					.then(|| entry.metadata().unwrap().len())
			})
			.max()
			.unwrap_or(0)
	}
}
impl PeerActivity {
	fn new() -> Self {
		Self {
			activation_reply: std::sync::OnceLock::new(),
			legacy_home: std::sync::OnceLock::new(),
			origin: std::time::Instant::now(),
			served: AtomicUsize::new(0),
			attachment_fetches: AtomicUsize::new(0),
			attachment_starts: AtomicUsize::new(0),
			deny_attachment_at_open: AtomicBool::new(false),
			spool_probe: std::sync::OnceLock::new(),
			note_probe: std::sync::OnceLock::new(),
			exchange: std::sync::OnceLock::new(),
			last: AtomicU64::new(0),
		}
	}
	fn served(&self) -> usize {
		self.served.load(Ordering::Acquire)
	}
	fn observe(&self, body: &[u8]) {
		if let Some(exchange) = self.exchange.get() {
			let mut wire = exchange.lock().unwrap();
			wire.push_str(&String::from_utf8_lossy(body));
			wire.push('\n');
		}
	}
	/// Time since the later of `since` and the last served response.
	fn idle(&self, since: std::time::Instant) -> std::time::Duration {
		let last =
			self.origin + std::time::Duration::from_millis(self.last.load(Ordering::Acquire));
		last.max(since).elapsed()
	}
}
/// Count federation responses served by a production route table.
struct PeerActivityMiddleware(Arc<PeerActivity>);
#[async_trait::async_trait]
impl reinhardt::Middleware for PeerActivityMiddleware {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		let federation = request.uri.path().starts_with("/federation/");
		if federation {
			self.0.observe(request.body());
			if let Some(probe) = self.0.note_probe.get() {
				probe.before_refresh().await;
			}
		}
		if request.uri.path() == "/federation/v0.1/thread-attachment/1/fetch" {
			self.0.attachment_fetches.fetch_add(1, Ordering::AcqRel);
			let input: Value = serde_json::from_slice(request.body()).unwrap();
			if input["offset"].as_u64().unwrap_or_default() == 0 {
				self.0.attachment_starts.fetch_add(1, Ordering::AcqRel);
			}
			// Simulate a Home that withdraws permission after selection and
			// request planning, just as the receiver asks for the first byte.
			if self.0.deny_attachment_at_open.load(Ordering::Acquire)
				&& self.0.attachment_starts.load(Ordering::Acquire) > 0
			{
				return Ok(reinhardt::Response::new(reinhardt::StatusCode::FORBIDDEN)
					.with_json(&json!({"error":"forbidden"}))
					.unwrap());
			}
			if let Some(probe) = self.0.spool_probe.get()
				&& input["offset"].as_u64() == Some(4 * 1024 * 1024)
			{
				let _ = probe.second_part.set((
					probe.image_bytes_written(),
					probe.requests.lock().await.len(),
				));
				match probe.outcome {
					SecondPart::Verified => {}
					SecondPart::Revoked => {
						self.0
							.deny_attachment_at_open
							.store(true, Ordering::Release);
						return Ok(reinhardt::Response::new(reinhardt::StatusCode::FORBIDDEN)
							.with_json(&json!({"error":"forbidden"}))
							.unwrap());
					}
					SecondPart::Corrupted => {
						let reply = next.handle(request).await?;
						assert!(reply.status.is_success());
						let mut body: Value = serde_json::from_slice(&reply.body).unwrap();
						let encoded = body["content_base64"].as_str().unwrap();
						let replacement = if encoded.starts_with('A') { "B" } else { "A" };
						body["content_base64"] = json!(format!("{replacement}{}", &encoded[1..]));
						return Ok(reinhardt::Response::ok().with_json(&body).unwrap());
					}
				}
			}
		}
		let activation = request
			.uri
			.path()
			.starts_with("/federation/v0.1/scoped/execution/admissions/")
			&& request.uri.path().ends_with("/activate");
		let legacy = self.0.legacy_home.get().is_some()
			&& request.uri.path().ends_with("/scoped/execution/commands")
			&& request.json::<Value>().unwrap()["operation"] == "run_message_delivery_capability";
		let mut response = next.handle(request).await;
		if activation && let Some((entered, release)) = self.0.activation_reply.get() {
			entered.notify_one();
			tokio::time::timeout(std::time::Duration::from_secs(15), release.notified())
				.await
				.expect("release the activation response");
		}
		// Only downgrade the advertisement after the Home authorizes the request.
		if legacy
			&& response
				.as_ref()
				.is_ok_and(|reply| reply.status.is_success())
		{
			response = Ok(reinhardt::Response::new(http::StatusCode::OK)
				.with_json(&json!({"protocol":2}))
				.unwrap());
		}
		if federation {
			if let Ok(reply) = &response {
				self.0.observe(&reply.body);
			}
			let at = self.0.origin.elapsed().as_millis() as u64;
			self.0.last.fetch_max(at, Ordering::AcqRel);
			self.0.served.fetch_add(1, Ordering::AcqRel);
		}
		response
	}
}
async fn reconnect(f: &mut Federation, notify: Arc<Notify>) {
	let pool = f
		.store
		.pool
		.options()
		.clone()
		.connect_with(f.store.pool.connect_options().as_ref().clone())
		.await
		.unwrap();
	let mut store = aidash_server::store::Store::from_pool(pool, f.config.deployment.clone())
		.await
		.unwrap()
		.with_cache_salt(f.store.cache_salt.clone());
	// A restarted Node keeps its Deployment's network and Cache Salt configuration.
	store.egress = f.store.egress.clone();
	store.keyless = f.store.keyless.clone();
	f.registry = aidash_server::registry::Registry::new(store.pool.clone(), &f.config.deployment)
		.unwrap()
		.with_keyless_origins(store.keyless.clone());
	f.store.pool.close().await;
	f.store.control_pool.close().await;
	f.store = store;
	// Act: replace notification state after reconnecting the durable runtime.
	f.notify = notify;
}

mod scoped_pair_composition {
	// rstest 0.26.1 does not copy function-level allows onto generated partial_N functions.
	// Each flag selects an independent Run shape that tests combine through `#[with]`.
	#![allow(clippy::too_many_arguments)]
	use super::*;
	#[rstest::fixture]
	pub(super) async fn scoped_pair(
		#[default(false)] semantic: bool,
		#[default(false)] generated: bool,
		#[default(false)] approval: bool,
		// Attach the memory recovery ledger to both peers.
		#[default(false)] memory: bool,
		#[default(false)] retrieval: bool,
		#[default(false)] tenant_embedding: bool,
		#[default(false)] media: bool,
		#[default(true)] activate: bool,
		#[default(false)] files: bool,
		#[default(false)] msw: bool,
		#[future(awt)]
		#[from(scoped_infrastructure)]
		#[with(memory)]
		infrastructure: ScopedInfrastructure,
	) -> Pair {
		let ScopedInfrastructure {
			model_state,
			model_server,
			drop_reply,
			peers,
			source,
			receiver,
			embedding_provider,
		} = infrastructure;
		let source_directory = source.application.directory;
		let receiver_directory = receiver.application.directory;
		let _aa = source.application.application;
		let _ba = receiver.application.application;
		let _aserver = source.server;
		let _bserver = receiver.server;
		let _ = tracing_subscriber::fmt()
			.with_env_filter("aidash=debug")
			.with_test_writer()
			.try_init();
		let source = _aa;
		let receiver = _ba;
		let (mut a, au, aschema) = source.runtime.parts();
		let (b, bu, bschema) = receiver.runtime.parts();
		let owners = vec![source.runtime, receiver.runtime];
		let aa = source.application;
		// The Home performs required-Home embeddings with its Tenant's Provider
		// Credential; its application serves the same reconfigured runtime.
		let tenant_embedding = tenant_embedding.then(|| {
			let embedding = tenant_openrouter::install(&mut a);
			aa.context.set_singleton(a.clone());
			embedding
		});
		let ba = receiver.application;
		let memory_recovery_directories = if memory {
			vec![source_directory, receiver_directory]
		} else {
			vec![]
		};
		let requests = model_state.requests.clone();

		let msw_provider = if msw {
			Some(knowledge_e2e::provider(&model_state).await)
		} else {
			None
		};
		let endpoint = msw_provider
			.as_ref()
			.map_or_else(|| model_server.url.clone(), |worker| worker.url());
		let (mut source_policy, token, mut task) =
			common::bootstrap_with_context(&a, &aa, &endpoint, semantic).await;
		let (receiver_policy, _receiver_token, _) = if files {
			common::bootstrap_with_area(&b, &ba, &endpoint).await
		} else {
			common::bootstrap_with_context(&b, &ba, &endpoint, semantic).await
		};
		// Work from another Deployment runs under the strictest Data Protection
		// Level, which no Tenant Keyless endpoint meets (ADR 0104), so each
		// Deployment runs the model fixture itself.
		for f in [&a, &b] {
			f.store.keyless.declare_hosted_origin_of(&endpoint).unwrap();
		}
		source_policy["subjects"]
			[aidash_domain::agent_subject(&node_of(&b), "research", "1.0.0")] =
			json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
		assert_eq!(
			request(
				&aa,
				&common::administrator_token(&a.store.pool).await,
				"POST",
				"/api/authorization/acme",
				json!({"expected_revision":1,"bundle":source_policy})
			)
			.await
			.0,
			200
		);
		// Each Deployment registers the other's default Node, and keeps the
		// Tenant policy it just wrote.
		common::register_pair((&a, &aa, "acme"), (&b, &ba, "acme")).await;
		let credential = common::issued_credential(&b.store, "acme", "alice").await;
		assert_eq!(common::set_peer_mapping(&b, "acme", "alice",json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&a),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await.0,200);
		if semantic {
			let home_reader = common::issued_credential(&a.store, "acme", "alice").await;
			let (status,body) = common::set_peer_mapping(&a, "acme", "alice",json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&b),"source_subject":"alice","credential_id":home_reader["credential"]["id"],"enabled":true,"expected_revision":0})).await;
			assert_eq!(status, 200, "{body}");
		}
		let servers = vec![_aserver, _bserver];
		let mut providers = vec![model_server];
		let semantic = if semantic {
			let thread = aidash_server::database::test_root(async |outside| {
				a.store.task(outside, &TEST_FIXTURE, task).await
			})
			.await
			.unwrap()
			.thread_id;
			let (fixture, server) = configure_semantic(
				&a,
				&aa,
				&token,
				thread,
				&node_of(&b),
				msw_provider.as_ref().map(|_| endpoint.as_str()),
				embedding_provider.await,
				tenant_embedding.as_ref(),
			)
			.await;
			providers.push(server);
			Some(fixture)
		} else {
			None
		};
		let generation = if generated {
			let (created, input, prepared) = prepare_generated_pair(
				&a,
				&b,
				&aa,
				&ba,
				&token,
				task,
				(approval, semantic.is_some()),
			)
			.await;
			task = created;
			Some((input, prepared))
		} else {
			None
		};
		if retrieval {
			retrieval_receiver_agent(&a, &b, &aa, &ba, &mut source_policy, "research").await;
		}
		if media {
			media_receiver_agent(&a, &b, &aa, &ba, &mut source_policy).await;
		}
		let agent = generation.as_ref().map_or_else(
			|| json!({"id":if media { "research-media" } else if retrieval { "research-retrieval" } else { "research" },"version":"1.0.0"}),
			|(_, prepared)| prepared["agent"].clone(),
		);
		let grant = Uuid::new_v4();
		let mode = if semantic.is_some() {
			json!({"mode":"required_home","embedding":{"id":"home-embedding","version":"1.0.0"}})
		} else {
			json!({"mode":"disabled"})
		};
		let admission = if approval {
			Uuid::nil()
		} else {
			// Required-Home and retrieval Runs can outlast five minutes under
			// coverage. Keep the grant live through the final read after Task closure.
			let ttl_seconds = if semantic.is_some() || retrieval {
				3600
			} else {
				300
			};
			let (status, prepared) = request(
				&aa,
				&token,
				"POST",
				&format!("/api/tasks/{task}/remote-grants"),
				json!({"id":grant,"node_id":node_of(&b),"agent":agent,"ttl_seconds":ttl_seconds,"semantic":mode}),
			)
			.await;
			assert_eq!(status, 200, "{prepared}");
			if activate {
				let (status, activated) = request(
					&aa,
					&token,
					"POST",
					&format!("/api/tasks/{task}/remote-grants/{grant}/activate"),
					json!({}),
				)
				.await;
				assert_eq!(status, 200, "{activated}");
				serde_json::from_value(activated["admission_id"].clone()).unwrap()
			} else {
				let receiver = common::default_node(&b.store, "acme").await;
				let (status, admitted) = common::peer_request(
					&ba,
					(&a, "acme"),
					&receiver,
					"",
					"/federation/v0.1/scoped/execution/admissions",
					json!({"grant_id":grant}),
				)
				.await;
				assert_eq!(status, 200, "{admitted}");
				serde_json::from_value(admitted["id"].clone()).unwrap()
			}
		};
		Pair {
			_owners: owners,
			model: model_state,
			drop_reply,
			peers,
			a,
			b,
			aa,
			ba,
			source_policy,
			receiver_policy,
			token,
			task,
			grant,
			admission,
			requests,
			receiver_token: credential["token"].as_str().unwrap().into(),
			servers,
			providers,
			_msw_provider: msw_provider,
			au,
			bu,
			aschema,
			bschema,
			semantic,
			generation,
			_memory_recovery_directories: memory_recovery_directories,
			tenant_embedding,
		}
	}
}
use scoped_pair_composition::scoped_pair;

#[rstest::rstest]
#[case::plain(false)]
#[case::provider_retry(true)]
#[tokio::test]
async fn home_resume_releases_a_media_pause_before_the_receiver_runs_again(
	#[future(awt)] scoped_pair: Pair,
	#[case] retry: bool,
) {
	use aidash_application::{ports::ExecutionRecoveryStore, recovery::Pause};
	use aidash_server::apps::execution::repositories::RecoveryRepository;

	let p = scoped_pair;
	p.step().await;
	let mut lease = Uuid::new_v4();
	let mut run = p.b.store.lease_run(lease, 180).await.unwrap().unwrap();
	assert_eq!(run.id, p.admission);
	assert_eq!(run.phase().as_str(), "THINKING");
	let recovery = RecoveryRepository {
		store: p.b.store.clone(),
	};
	if retry {
		use aidash_domain::run_state::{RetryState, RunEventKind, TransientError, WaitKind};
		run.recovery.retry = Some(RetryState {
			count: 2,
			at: run.updated_at,
			waits: 0,
		});
		run.causes.wait(
			WaitKind::Provider,
			"provider backoff",
			Some(TransientError::ProviderThrottle),
		);
		recovery
			.save(&run, lease, RunEventKind::Retrying)
			.await
			.unwrap();
		lease = Uuid::new_v4();
		run = p.b.store.lease_run(lease, 180).await.unwrap().unwrap();
		assert_eq!(run.id, p.admission);
		assert_eq!(run.recovery.retry.as_ref().unwrap().count, 2);
	}
	recovery
		.pause(
			&run,
			lease,
			"no verified media route",
			Pause::MediaRoute,
			None,
		)
		.await
		.unwrap();
	let paused = p.run().await;
	assert_eq!(paused.control.as_str(), "PAUSED");
	assert_eq!(paused.causes.wait_detail(), Some("no verified media route"));

	// No worker can save another step between Resume and these reads.
	let (status, resumed) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");
	let (status, listed) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	for execution in [&resumed, &listed[0]["execution"]] {
		assert_eq!(execution["control"], "ACTIVE", "{execution}");
		assert_eq!(execution["phase"], "THINKING", "{execution}");
		let wait = &execution["causes"]["current_wait"];
		if retry {
			assert_eq!(wait["kind"], "provider", "{execution}");
			assert_eq!(execution["wait_resolver"]["kind"], "timer", "{execution}");
			assert!(!execution.to_string().contains("no verified media route"));
		} else {
			assert!(wait.is_null(), "{execution}");
		}
	}
	let stored = p.run().await;
	assert_eq!(stored.control.as_str(), "ACTIVE");
	if retry {
		assert_eq!(
			stored.causes.current_wait.as_ref().unwrap().kind,
			aidash_domain::run_state::WaitKind::Provider
		);
		assert_ne!(stored.causes.wait_detail(), Some("no verified media route"));
		assert_eq!(
			stored.causes.last_transient_error,
			run.causes.last_transient_error
		);
		assert_eq!(json!(stored.recovery.retry), json!(run.recovery.retry));
	} else {
		assert!(stored.causes.current_wait.is_none());
	}
	assert_eq!(
		stored.stored_pending().unwrap(),
		paused.stored_pending().unwrap()
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_resume_after_a_second_pause_keeps_the_receivers_question(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let token = Uuid::new_v4();
	let mut run = p.b.store.lease_run(token, 180).await.unwrap().unwrap();
	assert_eq!(run.id, p.admission);
	common::pause_leased_question(&p.b, &mut run, token).await;
	let path = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	let (status, held) = request(&p.aa, &p.token, "POST", &path, json!({"action":"pause"})).await;
	assert_eq!(status, 200, "{held}");
	assert_eq!(
		p.run().await.causes.wait_detail(),
		Some("authority withdrawn")
	);
	let (status, resumed) =
		request(&p.aa, &p.token, "POST", &path, json!({"action":"resume"})).await;
	assert_eq!(status, 200, "{resumed}");
	let (status, listed) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	for view in [&resumed, &listed[0]["execution"]] {
		assert_eq!(view["control"], "ACTIVE", "{view}");
		assert_eq!(view["wait_resolver"]["kind"], "human_request", "{view}");
		assert_eq!(view["causes"]["current_wait"]["kind"], "person", "{view}");
		assert!(!view.to_string().contains("authority withdrawn"));
	}
	let stored = p.run().await;
	assert_eq!(stored.causes.wait_detail(), Some("Waiting for an answer"));
	assert_eq!(
		stored.stored_pending().unwrap(),
		run.stored_pending().unwrap()
	);
	p.close().await;
}

/// The receiving Node starts a second Run while the first still holds its lease.
#[rstest::rstest]
#[tokio::test]
async fn remote_runs_can_start_concurrently_on_the_receiving_node(
	#[with(false, false, false, false, false, false, false, true, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "THINKING");
	let lease = Uuid::new_v4();
	let first = p.b.store.lease_run(lease, 180).await.unwrap().unwrap();
	assert_eq!(first.id, p.admission);

	let (status, task) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{}/tasks", first.thread_id),
		json!({"title":"Follow-up research","description":"Use the same Node Scratch Space","parent_id":p.task}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let task: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
	let grant = Uuid::new_v4();
	let (status, prepared) = request(
		&p.aa, &p.token, "POST", &format!("/api/tasks/{task}/remote-grants"),
		json!({"id":grant,"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300,"semantic":{"mode":"disabled"}}),
	).await;
	assert_eq!(status, 200, "{prepared}");
	let (status, activation) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{task}/remote-grants/{grant}/activate"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{activation}");
	let second: Uuid = serde_json::from_value(activation["admission_id"].clone()).unwrap();
	let worker = Harness {
		federation: p.b.clone(),
	};
	assert!(worker.worker_once().await.unwrap());
	let started = aidash_server::database::test_root(async |outside| {
		p.b.store.run(outside, &TEST_FIXTURE, second).await
	})
	.await
	.unwrap();
	assert_eq!(started.phase().as_str(), "THINKING", "{:?}", started.causes);
	assert!(started.causes.current_wait.is_none());
	assert!(started.recovery.retry.is_none());
	let stints: i64 = sqlx::query_scalar("SELECT count(*) FROM stints WHERE run_id = $1")
		.bind(second)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(stints, 1);
	assert_eq!(p.run().await.lease_owner, Some(lease));
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"RUNNING"
	);
	let due = chrono::Utc::now() + chrono::Duration::minutes(10);
	let expiry = Query::update()
		.table(Alias::new("authorization_remote_grants"))
		.value(Alias::new("expires_at"), due)
		.and_where(Expr::col("id").eq(Expr::value(grant)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&expiry)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let renewal = aidash_server::database::test_root(async |outside| {
		aidash_server::apps::identity::services::remote_renewal::sweep(outside, &p.a).await
	})
	.await
	.unwrap();
	let expiry = Query::select()
		.column(Alias::new("expires_at"))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("id").eq(Expr::value(grant)))
		.to_string(PostgresQueryBuilder);
	let renewed: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(&expiry)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(renewed > due + chrono::Duration::minutes(30), "{renewal:?}");

	p.b.store
		.release_lease(&TEST_FIXTURE, first.id, lease)
		.await
		.unwrap();
	p.close().await;
}

/// The first tool result in a Run's history. Run-start memory recall (#852)
/// may record a history entry before it.
fn first_result(context: &Value) -> &Value {
	context["history"]
		.as_array()
		.and_then(|history| {
			history
				.iter()
				.find(|entry| entry["event"].get("result").is_some())
		})
		.map_or(&Value::Null, |entry| entry)
}

#[rstest::rstest]
#[tokio::test]
async fn direct_thread_attachment_fetch_checks_mapping_and_grant(#[future(awt)] scoped_pair: Pair) {
	use base64::Engine as _;
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let bytes = include_bytes!("../../execution/tests/support/media/pixel.png");
	let (status, attachment) = common::tus_attach(
		&p.aa,
		&p.token,
		&thread.to_string(),
		"sample.png",
		"image/png",
		bytes,
	)
	.await;
	assert_eq!(status, 200, "{attachment}");
	let (status, message) = request(&p.aa, &p.token, "POST", &format!("/api/threads/{thread}/channel-messages"), json!({"content":"remote image", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]})).await;
	assert_eq!(status, 200, "{message}");
	let home = Home::new(p.b.clone(), p.run().await);
	let observation =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.observation(outside, 0, 20).await
		}))
		.await
		.unwrap();
	assert!(
		observation["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| item["attachments"]
				.as_array()
				.is_some_and(|attachments| attachments
					.iter()
					.any(|row| row["id"] == attachment["id"])))
	);
	let mut text_run = p.run().await;
	text_run
		.context
		.push(aidash_domain::context::ContextEvent::Tool {
			media: None,
			call: aidash_domain::provider::ToolCall {
				id: "observe".into(),
				name: "workspace_observe".into(),
				arguments: json!({}),
			},
			result: observation,
		});
	let ctx = aidash_server::tool::ToolContext {
		home: Home::new(p.b.clone(), text_run.clone()),
		store: p.b.store.clone(),
		scope: aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
		run: text_run,
	};
	// #622 decision 6: a model that cannot read images receives the Image
	// Description, file name and message text instead of the image, with no
	// selection and without fetching the attachment bytes from Home.
	let described = |read: &Value| {
		assert_eq!(read["status"], "completed", "{read}");
		assert_eq!(read["metadata"]["filename"], "sample.png", "{read}");
		assert_eq!(
			read["described_instead"]["reason"], "this model cannot read images",
			"{read}"
		);
		assert_eq!(
			read["described_instead"]["message_text"], "remote image",
			"{read}"
		);
		assert!(read["described_instead"]["description"].is_null(), "{read}");
		assert!(read.get("selection").is_none(), "{read}");
	};
	let before = p.peers.attachment_fetches.load(Ordering::Acquire);
	let read =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::tool::builtins()["workspace_read"]
				.invoke(
					outside,
					&ctx,
					json!({"kind":"attachment","id":attachment["id"],"representation":"model_input"}),
					"text-only",
				)
				.await
		}))
		.await
		.unwrap();
	described(&read);
	assert_eq!(
		p.peers.attachment_fetches.load(Ordering::Acquire),
		before,
		"a described image must not fetch attachment bytes from Home"
	);
	let mut without_observation = ctx.clone();
	without_observation.run.context.history.clear();
	let read =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::tool::builtins()["workspace_read"]
				.invoke(
					outside,
					&without_observation,
					json!({"kind":"attachment","id":attachment["id"],"representation":"model_input"}),
					"text-only-no-observation",
				)
				.await
		}))
		.await
		.unwrap();
	described(&read);
	assert_eq!(p.peers.attachment_fetches.load(Ordering::Acquire), before);
	let credential = common::issued_credential(&p.a.store, "acme", "alice").await;
	let mapping = json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0});
	assert_eq!(
		common::set_peer_mapping(&p.a, "acme", "alice", mapping.clone())
			.await
			.0,
		200
	);
	let receiver = common::default_node(&p.a.store, "acme").await;
	let endpoint = "/federation/v0.1/thread-attachment/1/fetch";
	let input =
		json!({"grant_id":p.grant,"admission_id":p.admission,"attachment_id":attachment["id"]});
	let attachment_id = Uuid::parse_str(attachment["id"].as_str().unwrap()).unwrap();
	let journal_query = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new("authorization_remote_grant_reads"))
		.and_where(Expr::col("grant_id").eq(Expr::value(p.grant)))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("resource_kind").eq("attachment"))
		.and_where(Expr::col("resource_id").eq(Expr::value(attachment_id)))
		.to_string(PostgresQueryBuilder);
	let before: i64 = sqlx::query_scalar(&journal_query)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		before, 0,
		"the fetch must be the source of the journal entry"
	);
	let (status, fetched) = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&receiver,
		"alice",
		endpoint,
		input.clone(),
	)
	.await;
	assert_eq!(status, 200, "{fetched}");
	let after: i64 = sqlx::query_scalar(&journal_query)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(after, 1, "the grant must record its attachment read");
	assert_eq!(
		base64::engine::general_purpose::STANDARD
			.decode(fetched["content_base64"].as_str().unwrap())
			.unwrap(),
		bytes
	);
	// The preflight asks the same signed route for an empty range at EOF.
	let mut probe = input.clone();
	probe["offset"] = json!(bytes.len());
	let (status, eof) = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&receiver,
		"alice",
		endpoint,
		probe.clone(),
	)
	.await;
	assert_eq!(status, 200, "{eof}");
	assert_eq!(eof["content_base64"], "");
	assert_eq!(eof.get("next_offset"), Some(&Value::Null));
	assert_eq!(eof["offset"], json!(bytes.len()));
	assert_eq!(eof["size_bytes"], json!(bytes.len()));
	assert_eq!(eof["message_id"], message["message"]["id"]);
	assert_eq!(eof["sha256"], fetched["sha256"]);
	assert_eq!(eof["media_type"], "image/png");
	let third = common::register_source(&p.a, &p.aa, "aidash://attachment-third", "acme").await;
	assert_eq!(common::set_peer_mapping(&p.a, "acme", "alice", json!({"node":receiver.node,"source_node":third.address(),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await.0, 200);
	let body = input.to_string();
	let headers = third
		.remote
		.headers(
			&third.node,
			&receiver.to_string(),
			"alice",
			("POST", "/thread-attachment/1/fetch", body.as_bytes()),
		)
		.await;
	let client = p.aa.client();
	let mut third_request = client
		.request(http::Method::POST, endpoint)
		.body(bytes::Bytes::copy_from_slice(body.as_bytes()))
		.header(http::header::CONTENT_TYPE, "application/json");
	for (name, value) in &headers {
		third_request = third_request.header(*name, value.as_str());
	}
	let response = third_request.send().await.unwrap();
	assert_eq!(
		response.status_code(),
		403,
		"a different registered and mapped Node cannot use this grant"
	);
	let mut revoked = mapping;
	revoked["enabled"] = json!(false);
	revoked["expected_revision"] = json!(1);
	assert_eq!(
		common::set_peer_mapping(&p.a, "acme", "alice", revoked.clone())
			.await
			.0,
		200
	);
	let (status, _) = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&receiver,
		"alice",
		endpoint,
		input.clone(),
	)
	.await;
	assert!([401, 403].contains(&status));
	let (status, _) =
		common::peer_request(&p.aa, (&p.b, "acme"), &receiver, "alice", endpoint, probe).await;
	assert!(
		[401, 403].contains(&status),
		"EOF must require the live mapping"
	);
	let mut restored = revoked;
	restored["enabled"] = json!(true);
	restored["expected_revision"] = json!(2);
	assert_eq!(
		common::set_peer_mapping(&p.a, "acme", "alice", restored)
			.await
			.0,
		200
	);
	assert_eq!(
		request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			json!({})
		)
		.await
		.0,
		200
	);
	let (status, _) =
		common::peer_request(&p.aa, (&p.b, "acme"), &receiver, "alice", endpoint, input).await;
	assert!([401, 403].contains(&status));
	p.close().await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachmentAccess {
	Accessible,
	MappingMissing,
	MappingRevoked,
	WithdrawnAtOpen,
	MessageHidden,
	DigestChanged,
}

#[rstest::rstest]
#[case::accessible(AttachmentAccess::Accessible)]
#[case::mapping_missing(AttachmentAccess::MappingMissing)]
#[case::mapping_revoked(AttachmentAccess::MappingRevoked)]
#[case::withdrawn_at_open(AttachmentAccess::WithdrawnAtOpen)]
#[case::message_hidden(AttachmentAccess::MessageHidden)]
#[case::digest_changed(AttachmentAccess::DigestChanged)]
#[tokio::test]
async fn remote_selected_thread_attachment_reaches_next_inference(
	#[case] access: AttachmentAccess,
	#[future(awt)]
	// Select the media Agent and activate its admission.
	#[with(false, false, false, false, false, false, true, true)]
	scoped_pair: Pair,
) {
	use base64::Engine as _;
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let bytes = include_bytes!("../../execution/tests/support/media/pixel.png");
	let (status, attachment) = common::tus_attach(
		&p.aa,
		&p.token,
		&thread.to_string(),
		"sample.png",
		"image/png",
		bytes,
	)
	.await;
	assert_eq!(status, 200, "{attachment}");
	let (status, message) = request(&p.aa, &p.token, "POST", &format!("/api/threads/{thread}/channel-messages"), json!({"content":"inspect this", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]})).await;
	assert_eq!(status, 200, "{message}");
	// The admission already maps the Home subject on the receiver. Fetching
	// the attachment needs the reverse mapping on the Home as well.
	let credential = common::issued_credential(&p.a.store, "acme", "alice").await;
	if access != AttachmentAccess::MappingMissing {
		assert_eq!(common::set_peer_mapping(&p.a, "acme", "alice", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await.0, 200);
	}
	p.peers.deny_attachment_at_open.store(
		access == AttachmentAccess::WithdrawnAtOpen,
		Ordering::Release,
	);
	*p.model.selected_attachment.lock().await = Some(attachment["id"].as_str().unwrap().to_owned());
	let before_change = if matches!(
		access,
		AttachmentAccess::MappingRevoked
			| AttachmentAccess::MessageHidden
			| AttachmentAccess::DigestChanged
	) {
		for _ in 0..8 {
			if p.peers.attachment_fetches.load(Ordering::Acquire) > 0
				&& p.requests.lock().await.len() == 2
			{
				break;
			}
			p.step().await;
		}
		assert_eq!(
			p.requests.lock().await.len(),
			2,
			"selection must be admitted before revocation"
		);
		let fetched = p.peers.attachment_fetches.load(Ordering::Acquire);
		assert!(fetched > 0);
		assert_eq!(p.peers.attachment_starts.load(Ordering::Acquire), 0);
		match access {
			AttachmentAccess::MappingRevoked => {
				assert_eq!(common::set_peer_mapping(&p.a, "acme", "alice", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":false,"expected_revision":1})).await.0, 200);
			}
			AttachmentAccess::MessageHidden => {
				let (status, mut policy) = request(
					&p.aa,
					&common::administrator_token(&p.a.store.pool).await,
					"GET",
					"/api/authorization/acme",
					Value::Null,
				)
				.await;
				assert_eq!(status, 200, "{policy}");
				policy["bundle"]["policies"]
					.as_array_mut()
					.unwrap()
					.push(json!({
						"id":"hide-attachment-message","effect":"deny","subjects":{"any":true},
						"actions":["message.read"],
						"resources":{"kinds":["message"],"ids":[message["message"]["id"]]}
					}));
				let (status, body) = request(
					&p.aa,
					&common::administrator_token(&p.a.store.pool).await,
					"POST",
					"/api/authorization/acme",
					json!({"expected_revision":policy["revision"],"bundle":policy["bundle"]}),
				)
				.await;
				assert_eq!(status, 200, "{body}");
			}
			AttachmentAccess::DigestChanged => {
				let changed = sqlx::query(
					"UPDATE channel_attachments SET sha256 = repeat('0', 64) WHERE id = $1",
				)
				.bind(Uuid::parse_str(attachment["id"].as_str().unwrap()).unwrap())
				.execute(p.a.store.pool.fixture_driver())
				.await
				.unwrap();
				assert_eq!(changed.rows_affected(), 1);
			}
			AttachmentAccess::Accessible
			| AttachmentAccess::MappingMissing
			| AttachmentAccess::WithdrawnAtOpen => unreachable!(),
		}
		Some(fetched)
	} else {
		None
	};
	let passes = if access == AttachmentAccess::MessageHidden {
		40
	} else {
		8
	};
	for _ in 0..passes {
		let run = p.run().await;
		// A refused authority check pauses the Run; stepping it again does nothing.
		if p.requests.lock().await.len() >= 3
			|| run.phase().is_terminal()
			|| run.control.as_str() == "PAUSED"
		{
			break;
		}
		if access == AttachmentAccess::MessageHidden {
			// The pause can land between worker passes, and `step` waits for
			// work a paused Run never offers, so take single passes here.
			Harness {
				federation: p.b.clone(),
			}
			.worker_once()
			.await
			.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(250)).await;
		} else {
			p.step().await;
		}
	}
	let requests = p.requests.lock().await.clone();
	assert!(requests.len() >= 2, "{requests:?}");
	assert!(requests[1].to_string().contains("sample.png"));
	let fetches = p.peers.attachment_fetches.load(Ordering::Acquire);
	assert!(fetches > 0);
	let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
	if access != AttachmentAccess::Accessible {
		assert_eq!(
			p.peers.attachment_starts.load(Ordering::Acquire),
			usize::from(access == AttachmentAccess::WithdrawnAtOpen)
		);
		assert!(
			requests[2..]
				.iter()
				.all(|request| !request.to_string().contains(&encoded))
		);
	}
	match access {
		AttachmentAccess::Accessible => {
			assert!(requests.len() >= 3, "{requests:?}");
			assert_eq!(p.peers.attachment_starts.load(Ordering::Acquire), 1);
			assert!(
				requests[2].to_string().contains(&encoded),
				"{}",
				requests[2]
			);
		}
		AttachmentAccess::MessageHidden => {
			// Hiding the message refuses the selected attachment's read at the
			// authority check: the system pauses the Run before another inference.
			let run = p.run().await;
			assert_eq!(run.control.as_str(), "PAUSED", "{:?}", run.causes);
			assert_eq!(run.control_source, aidash_domain::ControlSource::System);
			assert!(
				run.causes
					.wait_detail()
					.is_some_and(|error| error.contains("an authority check refused this step")),
				"{:?}",
				run.causes
			);
			assert_eq!(requests.len(), 2, "{requests:?}");
		}
		AttachmentAccess::MappingMissing
		| AttachmentAccess::MappingRevoked
		| AttachmentAccess::WithdrawnAtOpen => {
			assert!(requests.len() >= 3, "{requests:?}");
			let messages = requests[2]["messages"].as_array().unwrap();
			let read = messages
				.iter()
				.position(|message| message["tool_call_id"] == "media-2")
				.expect("the selected attachment's read result");
			let hint = &messages[read + 1];
			assert_eq!(hint["role"], "user");
			assert_eq!(hint["content"].as_array().unwrap().len(), 1);
			assert_eq!(hint["content"][0]["type"], "text");
			assert!(
				hint["content"][0]["text"].as_str().unwrap().contains(
					"[sample.png: image no longer available; its source was removed or your access to it ended]"
				),
				"{hint}"
			);
		}
		AttachmentAccess::DigestChanged => {
			assert_eq!(
				Some(fetches),
				before_change,
				"changed metadata stops the byte fetch"
			);
			let run = p.run().await;
			assert!(
				requests[2..]
					.iter()
					.any(|request| request.to_string().contains("OBJECT_INTEGRITY"))
					|| serde_json::to_string(&run.context)
						.unwrap()
						.contains("OBJECT_INTEGRITY")
					|| format!("{:?}", run.causes).contains("OBJECT_INTEGRITY"),
				"phase={} error={:?} requests={requests:?}",
				run.phase().as_str(),
				run.causes
			);
		}
	}
	for _ in 0..5 {
		let run = p.run().await;
		if run.context.history.iter().any(|entry| {
			matches!(
				&entry.event,
				aidash_domain::context::ContextEvent::ModelMediaObservation {
					through_seq: None,
					..
				}
			)
		}) || run.phase().is_terminal()
			|| run.control.as_str() == "PAUSED"
		{
			break;
		}
		p.step().await;
	}
	let run = p.run().await;
	assert_eq!(run.context.media_inferred_seq, 0);
	assert!(
		access != AttachmentAccess::Accessible
			|| run.context.history.iter().any(|entry| matches!(
				&entry.event,
				aidash_domain::context::ContextEvent::ModelMediaObservation {
					through_seq: None,
					..
				}
			))
	);
	p.close().await;
}

/// A valid one-pixel PNG whose ancillary text makes it span two peer parts.
fn multipart_png() -> Vec<u8> {
	let mut bytes = include_bytes!("../../execution/tests/support/media/pixel.png").to_vec();
	let iend = bytes.split_off(bytes.len() - 12);
	assert_eq!(&iend[4..8], b"IEND");
	let len = 4 * 1024 * 1024 + 64;
	bytes.extend_from_slice(&(len as u32).to_be_bytes());
	let start = bytes.len();
	bytes.extend_from_slice(b"tEXtpadding\0");
	bytes.resize(start + 4 + len, b'x');
	let mut crc = !0u32;
	for &byte in &bytes[start..] {
		crc ^= u32::from(byte);
		for _ in 0..8 {
			crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb88320 } else { 0 };
		}
	}
	bytes.extend_from_slice(&(!crc).to_be_bytes());
	bytes.extend(iend);
	bytes
}

#[rstest::rstest]
#[case::verified(SecondPart::Verified)]
#[case::revoked(SecondPart::Revoked)]
#[case::corrupted(SecondPart::Corrupted)]
#[tokio::test]
async fn remote_attachment_spools_the_first_part_before_fetching_the_second(
	#[case] outcome: SecondPart,
	#[future(awt)]
	#[with(false, false, false, false, false, false, true, true)]
	scoped_pair: Pair,
) {
	use base64::Engine as _;
	let mut p = scoped_pair;
	let directory = tempfile::tempdir().unwrap();
	let memory = p.b.store.step_admission.memory().clone();
	let spool = aidash_application::worker_budget::WorkerSpool::new(
		directory.path().to_path_buf(),
		16 * 1024 * 1024,
	)
	.unwrap();
	p.b.store.step_admission = Arc::new(
		aidash_server::database::admission::StepAdmission::with_budgets(32, 1, memory, spool),
	);
	p.peers
		.spool_probe
		.set(SpoolProbe {
			outcome,
			directory: directory.path().to_path_buf(),
			requests: p.requests.clone(),
			second_part: std::sync::OnceLock::new(),
		})
		.ok()
		.unwrap();
	let thread =
		p.a.store
			.task(&TEST_FIXTURE, p.task)
			.await
			.unwrap()
			.thread_id;
	let bytes = multipart_png();
	let upload = common::tus_upload_in_parts(
		&p.aa,
		&p.token,
		"multipart.png",
		"image/png",
		&bytes,
		1024 * 1024,
	)
	.await;
	let (status, attachment) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{thread}/attachments"),
		json!({"upload_id":upload}),
	)
	.await;
	assert_eq!(status, 200, "{attachment}");
	let (status, message) = request(
		&p.aa, &p.token, "POST", &format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"inspect this", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]}),
	).await;
	assert_eq!(status, 200, "{message}");
	let credential = common::issued_credential(&p.a.store, "acme", "alice").await;
	assert_eq!(common::set_peer_mapping(&p.a, "acme", "alice", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await.0, 200);
	*p.model.selected_attachment.lock().await = Some(attachment["id"].as_str().unwrap().to_owned());
	for _ in 0..8 {
		let run = p.run().await;
		if p.requests.lock().await.len() >= 3
			|| run.phase().is_terminal()
			|| run.control.as_str() == "PAUSED"
		{
			break;
		}
		p.step().await;
	}
	let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
	let requests = p.requests.lock().await.clone();
	let probe = p.peers.spool_probe.get().unwrap();
	let observed = probe.second_part.get().copied();
	let remaining = probe.spool_files().count();
	let run = p.run().await;
	p.close().await;
	match outcome {
		SecondPart::Verified => assert!(requests[2].to_string().contains(&encoded)),
		SecondPart::Revoked => {
			assert!(
				requests[2]
					.to_string()
					.contains("multipart.png: image no longer available")
			);
			assert!(
				requests[2..]
					.iter()
					.all(|r| !r.to_string().contains("image_url"))
			);
		}
		SecondPart::Corrupted => {
			assert_eq!(requests.len(), 2, "corrupt bytes cannot reach the provider");
			assert!(format!("{:?} {:?}", run.causes, run.context).contains("OBJECT_INTEGRITY"));
		}
	}
	let (written, calls) = observed.expect("Home must serve a second byte part");
	assert_eq!(
		calls, 2,
		"provider cannot receive this request before whole verification"
	);
	assert!(
		written >= 3 * 1024 * 1024,
		"first part must reach disk before another is fetched; on-disk bytes: {written}"
	);
	assert_eq!(
		remaining, 0,
		"the verified remote spool is removed after send"
	);
}

/// An image-capable Agent approved on both nodes.
async fn media_receiver_agent(
	a: &Federation,
	b: &Federation,
	aa: &common::TestApplication,
	ba: &common::TestApplication,
	source_policy: &mut Value,
) {
	let receiver_token = common::tenant_token(&b.store, "acme").await;
	let mut entries = Vec::new();
	for id in ["model", "research"] {
		let (status, mut entry) = request(
			ba,
			&receiver_token,
			"GET",
			&format!("/api/registry/{id}/1.0.0"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{entry}");
		entry
			.as_object_mut()
			.unwrap()
			.remove("binding_normalization");
		if id == "model" {
			entry["id"] = json!("model-media");
			entry["config"]["modalities"] = json!(["text", "image"]);
			entry["config"]["media_routes"] = json!([{"tag":"fixture/verified","formats":["image/png"],"source":"fixture","verified_at":chrono::Utc::now()-chrono::Duration::hours(1),"expires_at":chrono::Utc::now()+chrono::Duration::hours(1)}]);
		} else {
			entry["id"] = json!("research-media");
			entry["config"]["model"] = json!({"id":"model-media","version":"1.0.0"});
		}
		entries.push(entry);
	}
	for entry in entries {
		let id = entry["id"].as_str().unwrap().to_owned();
		let (status, body) = request(ba, &receiver_token, "POST", "/api/registry", entry).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = request(ba, &receiver_token, "POST", "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true})).await;
		assert_eq!(status, 200, "{body}");
	}
	let subject = aidash_domain::agent_subject(&node_of(b), "research-media", "1.0.0");
	for (runtime, app) in [(b, ba), (a, aa)] {
		let (_, mut policy) = request(
			app,
			&common::administrator_token(&runtime.store.pool).await,
			"GET",
			"/api/authorization/acme",
			Value::Null,
		)
		.await;
		policy["bundle"]["subjects"][&subject] =
			json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
		let (status, body) = request(
			app,
			&common::administrator_token(&runtime.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":policy["revision"],"bundle":policy["bundle"]}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	source_policy["subjects"][&subject] =
		json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
}

/// A receiver Agent with a semantic retrieval source, approved on both nodes.
/// It copies the receiver's base Agent, so it keeps the Home semantic
/// memory binding when the fixture has one.
async fn retrieval_receiver_agent(
	a: &Federation,
	b: &Federation,
	aa: &common::TestApplication,
	ba: &common::TestApplication,
	source_policy: &mut Value,
	base_agent: &'static str,
) {
	let receiver_token = common::tenant_token(&b.store, "acme").await;
	let reference = |id: &str| json!({"id":id,"version":"1.0.0"});
	let fetch = |id: &'static str| async move {
		let (status, mut entry) = request(
			ba,
			&common::tenant_token(&b.store, "acme").await,
			"GET",
			&format!("/api/registry/{id}/1.0.0"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{entry}");
		// A new authored version, not a copy of server-derived normalization.
		entry
			.as_object_mut()
			.unwrap()
			.remove("binding_normalization");
		entry
	};
	let mut model = fetch("model").await;
	model["id"] = json!("retrieval-model");

	let mut agent = fetch(base_agent).await;
	agent["id"] = json!("research-retrieval");
	agent["config"]["model"] = reference("retrieval-model");
	agent["config"]["projection_version"] = json!("native");
	for entry in [model, agent] {
		let id = entry["id"].as_str().unwrap().to_owned();
		let (status, body) = request(ba, &receiver_token, "POST", "/api/registry", entry).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = request(
			ba,
			&receiver_token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":reference(&id),"expected_revision":0,"enabled":true}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let subject = aidash_domain::agent_subject(&node_of(b), "research-retrieval", "1.0.0");
	for (runtime, app) in [(b, ba), (a, aa)] {
		let (_, mut policy) = request(
			app,
			&common::administrator_token(&runtime.store.pool).await,
			"GET",
			"/api/authorization/acme",
			Value::Null,
		)
		.await;
		policy["bundle"]["subjects"][&subject] =
			json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
		let (status, body) = request(
			app,
			&common::administrator_token(&runtime.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":policy["revision"],"bundle":policy["bundle"]}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	source_policy["subjects"][&subject] =
		json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
}

// Each Home input stays an explicit argument.
#[allow(clippy::too_many_arguments)]
async fn configure_semantic(
	a: &Federation,
	app: &common::TestApplication,
	token: &str,
	thread: Uuid,
	executor: &str,
	provider_url: Option<&str>,
	provider: EmbeddingProvider,
	tenant: Option<&tenant_openrouter::TenantOpenRouter>,
) -> (
	SemanticFixture,
	Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let EmbeddingProvider {
		requests,
		failing,
		reservations,
		response,
		server,
	} = provider;
	let endpoint = format!("{}/v1", provider_url.unwrap_or(&server.url));
	let embedding = if let Some(tenant) = tenant {
		// The catalog base URL is fixed; the fake issuer routes calls here.
		tenant.connect("acme").await;
		*tenant.endpoint.lock().unwrap() = endpoint.clone();
		json!({"provider":"openrouter","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","model":"home-vector","model_version":"1","dimensions":3})
	} else {
		// A loopback embedding fixture the Deployment runs itself (ADR 0036,
		// ADR 0104), so it meets the strictest Data Protection Level.
		a.store.keyless.permit_origin_of(&endpoint).unwrap();
		a.store.keyless.declare_hosted_origin_of(&endpoint).unwrap();
		json!({"provider":"openai_compatible","endpoint":endpoint,"model":"home-vector","model_version":"1","dimensions":3})
	};
	let (status, body) = request(app, token, "POST", "/api/registry", json!({"id":"home-embedding","version":"1.0.0","kind":"embedding","name":{"en":"Home embedding"},"description":{"en":"Deterministic semantic fixture"},"config":embedding})).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(
		app,
		token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"home-embedding","version":"1.0.0"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	// Thread indexes take the Tenant embedding over HTTP; this fixture pins
	// its own model through the service, as the semantic tests do.
	let service_token = common::tenant_token(&a.store, "acme").await;
	let actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: a.store.pool.clone(),
		}
		.authenticate(outside, &service_token)
		.await
	})
	.await
	.unwrap();
	let configured = aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside,
		&a.store,
		&actor,
		thread,
		serde_json::from_value(json!({"expected_revision":0,"spec":{
		"embedding":embedding,"vector":{"provider":"postgres","endpoint":"local","credential_env":null},
		"enabled":true,"auto_context":true,"max_sources":100,"max_results":10,"max_result_tokens":4096,"max_input_bytes":32768
	}})).unwrap(),
	).await)).await;
	assert!(configured.is_ok(), "{configured:?}");

	let mut first = Uuid::nil();
	for (key, owner, text) in [
		("shared", None, "Iridium archive marker: ochre falcon."),
		(
			"exact",
			Some(aidash_domain::agent_subject(executor, "research", "1.0.0")),
			"Exact executor marker: silver fern.",
		),
		(
			"other-node",
			Some(qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(a.config.deployment.as_str(), "acme"),
				"research",
				"1.0.0",
			)),
			"DO NOT DISCLOSE: same name at Home.",
		),
		(
			"other-version",
			Some(aidash_domain::agent_subject(executor, "research", "1.0.1")),
			"DO NOT DISCLOSE: other definition version.",
		),
	] {
		let source = message_source(a, thread, text).await;
		let (status, body) = request(
			app,
			token,
			"POST",
			&format!("/api/threads/{thread}/semantic/entries"),
			json!({"key":key,"expected_revision":0,"source":source,"agent":owner,"metadata":{}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		if key == "shared" {
			first = serde_json::from_value(body["id"].clone()).unwrap();
		}
	}
	aidash_server::semantic::worker::sweep(&a.store)
		.await
		.unwrap();

	(
		SemanticFixture {
			response,
			reservations,
			requests,
			entry: first,
			failing,
		},
		server,
	)
}

#[rstest::rstest]
#[tokio::test]
async fn remote_live_preview_reports_a_host_without_a_preview_domain(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let (status, inspection) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/executions/{}/remote-preview", p.admission),
		json!(null),
	)
	.await;
	assert_eq!(status, 200, "{inspection}");
	assert_eq!(inspection["preview_available"], false);
	assert_eq!(inspection["live_preview"], Value::Null, "{inspection}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/executions/{}/preview-tickets", p.admission),
		json!({
			"kind": "live",
			"live_preview_id": Uuid::new_v4(),
		}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(body.to_string().contains("PREVIEW_UNAVAILABLE"), "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, _) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/executions/{}/remote-preview", p.admission),
		json!(null),
	)
	.await;
	assert_eq!(
		status, 403,
		"a revoked source grant cannot inspect H's Live preview"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn foreign_run_events_keep_the_executing_node(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let events = aidash_server::database::test_root(async |outside| {
		p.b.store
			.events(outside, &TEST_FIXTURE, 0, None, 1000)
			.await
	})
	.await
	.unwrap();
	let run_events: Vec<_> = events
		.iter()
		.filter(|event| event.thread_id.is_none() && event.data["run_id"] == json!(p.admission))
		.collect();
	assert!(
		!run_events.is_empty(),
		"remote inference writes Run events without a local Thread"
	);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	for event in run_events {
		assert_eq!(event.node.as_ref(), Some(&node), "{}", event.kind);
		assert_eq!(
			event.cloud_event(p.b.config.deployment.as_str())["source"],
			node_of(&p.b)
		);
	}
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let tenant_event = aidash_server::database::test_root(async |outside| {
		p.b.store
			.emit(outside, &scope, None, "tenant.fixture", json!({}))
			.await
	})
	.await
	.unwrap();
	assert_eq!(tenant_event.node, None);
	assert_eq!(
		tenant_event.cloud_event(p.b.config.deployment.as_str())["source"],
		p.b.config.deployment.as_str()
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn required_home_search_embeds_with_the_home_tenants_provider_credential(
	#[with(true, false, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	// ADR 0006 leaves `provider_credential` as the only keyed embedding shape.
	// The Home performs required-Home embeddings, so it resolves its own
	// Tenant's binding as memory-retrieval maintenance; the receiver never
	// sees the credential, and the same search and disclosure authority applies.
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
	let requests = p.requests.lock().await;
	assert_eq!(requests.len(), 1, "{run:?}");
	let context: Value = crate::common::captured_context(&requests[0]);
	let semantic = &context["snapshot"]["semantic_memory"];
	assert_eq!(semantic["home_node"], node_of(&p.a), "{context}");
	let encoded = serde_json::to_string(semantic).unwrap();
	assert!(encoded.contains("ochre falcon"));
	assert!(encoded.contains("silver fern"));
	assert!(!encoded.contains("DO NOT DISCLOSE"));
	drop(requests);
	let calls = p.semantic.as_ref().unwrap().requests.lock().await;
	assert_eq!(calls.len(), 5, "four indexing calls and one search");
	drop(calls);
	let mints = p
		.tenant_embedding
		.as_ref()
		.unwrap()
		.mints
		.lock()
		.unwrap()
		.clone();
	use aidash_application::provider_access::MaintenancePurpose;
	let retrieval: Vec<_> = mints
		.iter()
		.filter(|(context, _)| context.maintenance == Some(MaintenancePurpose::MemoryRetrieval))
		.collect();
	assert_eq!(retrieval.len(), 1, "one Home search embedding: {mints:?}");
	assert_eq!(retrieval[0].0.tenant, "acme");
	assert_eq!(retrieval[0].0.run, None);
	assert!(
		mints
			.iter()
			.all(|(context, id)| context.tenant == "acme" && *id == retrieval[0].1)
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_semantic_context_reaches_actual_model_with_home_scope_and_receipts(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
	let requests = p.requests.lock().await;
	assert_eq!(requests.len(), 1, "{run:?}");
	let context: Value = crate::common::captured_context(&requests[0]);
	let semantic = &context["snapshot"]["semantic_memory"];
	assert_eq!(semantic["home_node"], node_of(&p.a), "{context}");
	assert_eq!(
		semantic["executor"],
		aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0")
	);
	assert_eq!(semantic["grant_id"], p.grant.to_string());
	let encoded = serde_json::to_string(semantic).unwrap();
	assert!(encoded.contains("ochre falcon"), "{encoded}");
	assert!(encoded.contains("silver fern"));
	assert!(!encoded.contains("DO NOT DISCLOSE"));
	assert_eq!(semantic["result"]["matches"].as_array().unwrap().len(), 2);
	assert_eq!(semantic["sources"].as_array().unwrap().len(), 2);
	drop(requests);
	let calls = p.semantic.as_ref().unwrap().requests.lock().await;
	assert_eq!(calls.len(), 5, "four indexing calls and one search");
	assert!(
		!calls.last().unwrap()["input"]
			.as_str()
			.unwrap()
			.contains("ochre falcon"),
		"the query does not contain the retrieved text"
	);
	drop(calls);
	let saved: i64 = {
		let query_bind_1 = p.admission;
		sqlx::query_scalar(
			&Query::select()
				.expr(reinhardt::query::Func::count(
					Expr::col(Alias::new("operation_id")).into(),
				))
				.from(Alias::new("semantic_remote_receipts"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(saved, 1);
	p.close().await;
}

/// Semantic retrievals the receiver has stored for the Run. A reused read adds
/// none; a fresh retrieval adds one, because its Home operation differs.
async fn remote_retrievals(p: &Pair) -> i64 {
	sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("semantic_remote_receipts"))
			.and_where(Expr::col("run_id").eq(Expr::value(p.admission)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap()
}
/// Step the Run until the model has received `count` requests.
async fn step_to_model_request(p: &Pair, count: usize) {
	for _ in 0..40 {
		if p.requests.lock().await.len() >= count {
			return;
		}
		p.step().await;
	}
	panic!(
		"model request {count} never arrived: {:?}",
		p.run().await.state
	);
}
/// Write a Home semantic entry and index it, as a Home Deployment Administrator would.
async fn write_home_entry(
	p: &Pair,
	key: &str,
	agent: Option<String>,
	expected_revision: i64,
	text: &str,
) {
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	// A revision edits the entry metadata. Its source Message stays immutable.
	let (source, metadata) = if expected_revision == 0 {
		(message_source(&p.a, thread, text).await, json!({}))
	} else {
		let source: Value = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("source"))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("key").eq(Expr::value(key.to_owned())))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
		(source, json!({"note":text}))
	};
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{thread}/semantic/entries"),
		json!({"key":key,"expected_revision":expected_revision,"source":source,"agent":agent,"metadata":metadata}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["revision"], expected_revision + 1, "{body}");
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
	loop {
		aidash_server::semantic::worker::sweep(&p.a.store)
			.await
			.unwrap();
		let pending: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("state").ne("READY"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
		if pending == 0 {
			return;
		}
		assert!(tokio::time::Instant::now() < deadline, "indexing stalled");
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
}
/// Make the receiver's scheduled semantic retry and the Home operation it
/// waits on due now, leaving their counters as the production path saved them.
async fn advance_semantic_retry(p: &Pair) {
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.execute(tx.as_mut())
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			p.admission,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("pending"),
					Expr::cust(
						"JSONB_SET(pending, '{recovery,retry,at}', TO_JSONB(CLOCK_TIMESTAMP()))",
					),
				)
				.and_where(Expr::col("id").eq(Expr::value(p.admission)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		&Query::update()
			.table(Alias::new("semantic_remote_operations"))
			.value_expr(Alias::new("next_attempt"), Expr::cust("CLOCK_TIMESTAMP()"))
			.and_where(SimpleExpr::CustomWithExpr(
				"(grant_id=? AND state='WAITING')".to_owned(),
				vec![Expr::value(p.grant).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
}
/// The `semantic_memory` a Native model request carried in its current step.
async fn request_semantic_memory(p: &Pair, request: usize) -> Value {
	let requests = p.requests.lock().await;
	common::captured_context(&requests[request - 1])["snapshot"]["semantic_memory"].clone()
}
/// Home embedding calls so far, failed ones included.
async fn home_embeddings(p: &Pair) -> usize {
	p.semantic.as_ref().unwrap().requests.lock().await.len()
}
async fn model_saw(p: &Pair, request: usize, text: &str) -> bool {
	serde_json::to_string(&p.requests.lock().await[request - 1])
		.unwrap()
		.contains(text)
}

/// A remote Run reuses its Home retrieval while the Home corpus is
/// unchanged and retrieves again after an entry is inserted or edited, as a
/// local Run does. The receiver sees the change in the corpus digest
/// and retrieves before it infers.
///
/// The edited entry is one this executor never received: editing a disclosed
/// source invalidates the Run instead (see
/// `consumed_home_semantic_revision_blocks_next_remote_inference`).
#[rstest::rstest]
#[tokio::test]
async fn remote_run_retrieves_again_after_the_home_corpus_changes(
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	// Arrange
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(3, Ordering::Release);

	// Act and assert: the first inference retrieves; the second reuses it.
	step_to_model_request(&p, 1).await;
	assert_eq!(remote_retrievals(&p).await, 1);
	step_to_model_request(&p, 2).await;
	assert_eq!(remote_retrievals(&p).await, 1, "unchanged corpus is reused");

	// An inserted Home entry changes what the Run should see.
	write_home_entry(&p, "late", None, 0, "Late marker: cobalt heron.").await;
	step_to_model_request(&p, 3).await;
	assert!(model_saw(&p, 3, "cobalt heron").await);
	assert_eq!(remote_retrievals(&p).await, 2);

	// An edit does too, even of an entry this executor may not retrieve, and
	// the fresh retrieval still withholds it.
	write_home_entry(
		&p,
		"other-node",
		Some(qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(p.a.config.deployment.as_str(), "acme"),
			"research",
			"1.0.0",
		)),
		1,
		"DO NOT DISCLOSE: edited marker amber lynx.",
	)
	.await;
	step_to_model_request(&p, 4).await;
	assert!(!model_saw(&p, 4, "amber lynx").await);
	let edited = remote_retrievals(&p).await;
	assert_eq!(edited, 3);

	// Reuse resumes once the corpus holds still.
	step_to_model_request(&p, 5).await;
	assert_eq!(remote_retrievals(&p).await, edited);
	p.close().await;
}

/// The Home reports its corpus digest, and only for a grant that gives the
/// receiver Home semantic access.
#[rstest::rstest]
#[tokio::test]
async fn home_describe_reports_the_corpus_digest_and_it_changes_with_the_corpus(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	// Arrange
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let describe = || async {
		let started = std::time::Instant::now();
		let (status, body) = describe_from_receiver(&p).await;
		assert_eq!(status, 200, "{body}");
		eprintln!("scoped describe (0.4): {:?}", started.elapsed());
		body
	};
	let expected = || async {
		aidash_server::database::test_root(async |outside| {
			aidash_server::semantic::services::corpus_digest(
				outside,
				&p.a.store,
				&TEST_FIXTURE,
				thread,
				None,
			)
			.await
		})
		.await
		.unwrap()
	};

	// Act
	let current = describe().await;
	let again = describe().await;
	write_home_entry(&p, "late", None, 0, "Late marker: cobalt heron.").await;
	let changed = describe().await;

	// Assert
	assert_eq!(current["corpus_digest"], again["corpus_digest"]);
	assert_ne!(current["corpus_digest"], changed["corpus_digest"]);
	assert_eq!(changed["corpus_digest"], json!(expected().await));
	// The digest is not part of the Description a receiver pins and compares.
	let mut without = changed.clone();
	without.as_object_mut().unwrap().remove("corpus_digest");
	serde_json::from_value::<aidash_domain::federation::execution::Description>(without)
		.expect("a reply must parse as a plain Description");
	p.close().await;
}

/// The receiver's request to describe the grant, as its Node sends it to Home.
async fn describe_from_receiver(p: &Pair) -> (u16, Value) {
	let home = common::default_node(&p.a.store, "acme").await;
	common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&home,
		"",
		"/federation/v0.1/scoped/execution/grants/describe",
		json!({"grant_id":p.grant}),
	)
	.await
}

/// Hold and fail the first inspect. The second command must fill the cache
/// while the first inspection is still outstanding.
struct PauseFirstInspection {
	entered: Arc<Notify>,
	release: Arc<Notify>,
	first: AtomicBool,
}

#[async_trait::async_trait]
impl reinhardt::Middleware for PauseFirstInspection {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		if request.uri.path() == "/federation/v0.1/scoped/execution/inspect"
			&& self.first.swap(false, Ordering::AcqRel)
		{
			self.entered.notify_one();
			self.release.notified().await;
		}
		next.handle(request).await
	}
}

struct HoldFirstInspection {
	entered: Arc<Notify>,
	release: Arc<Notify>,
	first: AtomicBool,
}

#[async_trait::async_trait]
impl reinhardt::Middleware for HoldFirstInspection {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		if request.uri.path() == "/federation/v0.1/scoped/execution/inspect"
			&& self.first.swap(false, Ordering::AcqRel)
		{
			self.entered.notify_one();
			self.release.notified().await;
			return Ok(reinhardt::Response::new(
				http::StatusCode::SERVICE_UNAVAILABLE,
			));
		}
		next.handle(request).await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn slow_receiver_inspection_does_not_block_another_command_on_the_grant(
	#[future(awt)] scoped_pair: Pair,
) {
	use std::time::Duration;

	let mut p = scoped_pair;
	// Start with an empty Home cache after activation warmed the original Store.
	reconnect(&mut p.a, Arc::new(Notify::new())).await;
	p.aa = common::application(p.a.clone()).await;

	let receiver = p.servers.pop().unwrap();
	receiver.shutdown().await;
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let router = aidash_server::routes()
		.into_server()
		.with_di_context(p.ba.context.clone())
		.with_middleware(HoldFirstInspection {
			entered: entered.clone(),
			release: release.clone(),
			first: AtomicBool::new(true),
		});
	let endpoint = reqwest::Url::parse(&p.b.config.endpoint).unwrap();
	let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
		.await
		.unwrap();
	p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
		Arc::new(listener),
		Arc::new(router),
		Some(p.ba.context.clone()),
	));

	let home = common::default_node(&p.a.store, "acme").await;
	let command = || {
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&home,
			"",
			"/federation/v0.1/scoped/execution/commands",
			json!({"grant_id":p.grant,"admission_id":p.admission,"operation":"task","data":{}}),
		)
	};
	let (first, second) = tokio::join!(command(), async {
		let second = match tokio::time::timeout(Duration::from_secs(5), entered.notified()).await {
			Ok(()) => tokio::time::timeout(Duration::from_secs(5), command())
				.await
				.ok(),
			Err(_) => None,
		};
		release.notify_one();
		second
	});
	let task = p.task.to_string();
	p.close().await;
	let (status, body) =
		second.expect("second command did not finish while the first inspect was held");
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["id"], task);
	assert_eq!(
		first.0, 200,
		"the failed first inspect can use the second reply: {}",
		first.1
	);
	assert_eq!(first.1["id"], task);
}

/// A grant without Home semantic access must not disclose corpus changes.
#[rstest::rstest]
#[tokio::test]
async fn home_describe_omits_the_corpus_digest_without_semantic_access(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let (status, body) = describe_from_receiver(&p).await;
	assert_eq!(status, 200, "{body}");
	assert!(body.get("corpus_digest").is_none(), "{body}");
	p.close().await;
}

/// Step until the Run pauses, within a bound; returns the pausing Run.
async fn step_until_paused(p: &Pair) -> aidash_server::domain::Run {
	for _ in 0..5 {
		let run = p.run().await;
		if run.control.as_str() == "PAUSED" {
			return run;
		}
		p.step().await;
	}
	let run = p.run().await;
	assert_eq!(
		run.control.as_str(),
		"PAUSED",
		"{:?} {:?}",
		run.state,
		run.causes
	);
	run
}
/// The Home journal's corpus digests for the Run's semantic operations.
async fn home_corpus_digests(p: &Pair) -> Vec<Option<String>> {
	sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("corpus_digest"))
			.from(Alias::new("semantic_remote_operations"))
			.and_where(Expr::col("admission_id").eq(Expr::value(p.admission)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(p.a.store.pool.fixture_driver())
	.await
	.unwrap()
}

/// A remote Run with an unchanged Home corpus retrieves once. Each
/// later step cites that retrieval's operation, and the Home admits it (#222).
#[rstest::rstest]
#[tokio::test]
async fn remote_run_reuses_one_retrieval_across_steps(
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(3, Ordering::Release);
	step_to_model_request(&p, 1).await;
	assert_eq!(remote_retrievals(&p).await, 1);
	let recorded = home_corpus_digests(&p).await;
	assert_eq!(recorded.len(), 1);
	assert!(
		recorded[0].is_some(),
		"the Home records the corpus it retrieved from"
	);
	step_to_model_request(&p, 2).await;
	step_to_model_request(&p, 3).await;
	assert_eq!(
		remote_retrievals(&p).await,
		1,
		"an unchanged corpus is reused"
	);
	assert!(model_saw(&p, 3, "ochre falcon").await);
	p.close().await;
}

/// An insert changes the Home corpus but no consumed source. The Home refuses
/// the stale reuse, and the Run retrieves once more instead of pausing.
#[rstest::rstest]
#[tokio::test]
async fn remote_run_retrieves_again_when_the_home_corpus_changed(
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(3, Ordering::Release);
	step_to_model_request(&p, 1).await;
	write_home_entry(&p, "late", None, 0, "Late Home marker: amber heron.").await;
	step_to_model_request(&p, 2).await;
	assert_eq!(
		remote_retrievals(&p).await,
		2,
		"a changed corpus is retrieved again"
	);
	assert!(!model_saw(&p, 1, "amber heron").await);
	assert!(model_saw(&p, 2, "amber heron").await);
	assert_eq!(p.run().await.control.as_str(), "ACTIVE");
	step_to_model_request(&p, 3).await;
	assert_eq!(
		remote_retrievals(&p).await,
		2,
		"the new retrieval is reused"
	);
	p.close().await;
}

/// Issue #2135: the Receiver and the Home build the same query from the Task and
/// the inputs each of them holds. The newest accepted input comes first, and the
/// Home answers instead of refusing the operation as Forbidden.
#[rstest::rstest]
#[tokio::test]
async fn accepted_inputs_lead_the_query_that_both_nodes_agree_on(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(2, Ordering::Release);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let path = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let mut query = format!("{}\n{}", task.title, task.description);

	p.step().await;
	for (index, correction) in [
		"Compare the falcon with the fern.",
		"訂正: only the falcon matters.",
	]
	.into_iter()
	.enumerate()
	{
		// Act: a person corrects the Run before its next retrieval.
		let (status, body) = request(
			&p.aa,
			&p.token,
			"POST",
			&path,
			json!({"id":Uuid::new_v4(),"content":correction}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		step_to_model_request(&p, index + 1).await;

		// Assert: the Home embedded the shared query and its result reached the model.
		query = format!("{correction}\n{query}");
		let calls = p.semantic.as_ref().unwrap().requests.lock().await;
		assert_eq!(calls.last().unwrap()["input"], json!(query));
		drop(calls);
		let memory = request_semantic_memory(&p, index + 1).await;
		assert!(
			memory.to_string().contains("ochre falcon"),
			"request {index}: {memory}"
		);
		assert_eq!(remote_retrievals(&p).await, index as i64 + 1);
	}
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
	p.close().await;
}

/// Issue #236: a remote Run keeps reusing its Home retrieval through an
/// outage of the Home embedding provider while its Retrieval Key holds. A Run
/// message changes the key's query inputs; a pending entry changes its Home
/// corpus digest. Only a step that needs a new retrieval follows the outage
/// policy. Once the provider recovers, the retry retrieves again and the next
/// step reuses it.
#[rstest::rstest]
#[case::run_message(false)]
#[case::pending_index(true)]
#[tokio::test]
async fn remote_run_keeps_reusing_its_retrieval_through_a_home_embedding_outage(
	#[case] pending_entry: bool,
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(4, Ordering::Release);
	let failing = &p.semantic.as_ref().unwrap().failing;

	// Arrange: the first step retrieves while the Home provider is healthy.
	step_to_model_request(&p, 1).await;
	assert_eq!(remote_retrievals(&p).await, 1);
	let retrieved = request_semantic_memory(&p, 1).await;
	assert!(!retrieved.is_null(), "step 1 carries semantic context");

	// Act: the Home provider goes down; the next steps keep the same key.
	failing.store(true, Ordering::Release);
	let outage = home_embeddings(&p).await;
	for step in 2..=3 {
		step_to_model_request(&p, step).await;
		// Assert: the reuse reaches inference with the same bytes, untouched.
		assert_eq!(
			request_semantic_memory(&p, step).await,
			retrieved,
			"step {step}"
		);
		let run = p.run().await;
		assert_eq!(run.control.as_str(), "ACTIVE", "step {step}: {run:?}");
		assert!(run.recovery.retry.is_none(), "step {step}: {run:?}");
		assert!(
			serde_json::to_value(run.recovery.semantic_reason)
				.unwrap()
				.is_null(),
			"step {step}: {run:?}"
		);
	}
	assert_eq!(remote_retrievals(&p).await, 1, "an unchanged key is reused");
	assert_eq!(home_embeddings(&p).await, outage, "a reuse embeds nothing");

	let (path, body) = if pending_entry {
		let thread = aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.thread_id;
		(
			format!("/api/threads/{thread}/semantic/entries"),
			json!({"key":"pending-during-outage","expected_revision":0,"source":message_source(&p.a, thread, "New Home knowledge: ochre falcon.").await,"metadata":{}}),
		)
	} else {
		(
			format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant),
			json!({"id":Uuid::new_v4(),"content":"Also cover the ochre falcon's range."}),
		)
	};
	let (status, body) = request(&p.aa, &p.token, "POST", &path, body).await;
	assert_eq!(status, 200, "{body}");
	if pending_entry {
		assert_eq!(body["state"], "PENDING", "{body}");
	}
	// The refreshed Home corpus digest changes the Retrieval Key before reuse,
	// so a pending entry waits for indexing without a separate stale retry.
	for _ in 0..10 {
		if p.run().await.recovery.retry.is_some() {
			break;
		}
		p.step().await;
	}

	// Assert: the step that needs a new retrieval follows the outage policy.
	let run = p.run().await;
	let retry = run
		.recovery
		.retry
		.as_ref()
		.unwrap_or_else(|| panic!("a scheduled retry: {run:?}"));
	assert_eq!(retry.count, 1, "{run:?}");
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		"unavailable"
	);
	assert_eq!(run.control.as_str(), "ACTIVE");
	assert_eq!(p.requests.lock().await.len(), 3, "no inference");
	if pending_entry {
		assert_eq!(
			home_embeddings(&p).await,
			outage,
			"indexing must finish before embedding"
		);
	} else {
		assert!(
			home_embeddings(&p).await > outage,
			"the Home tried to embed"
		);
	}

	// Act: the provider recovers and the retry is due.
	failing.store(false, Ordering::Release);
	if pending_entry {
		aidash_server::semantic::worker::sweep(&p.a.store)
			.await
			.unwrap();
	}
	advance_semantic_retry(&p).await;
	step_to_model_request(&p, 4).await;
	// Assert: the retry retrieves again, and the next step reuses it.
	assert_eq!(remote_retrievals(&p).await, 2, "the retry retrieves again");
	assert!(p.run().await.recovery.retry.is_none());
	step_to_model_request(&p, 5).await;
	assert_eq!(remote_retrievals(&p).await, 2, "step 5 reuses step 4");
	assert_eq!(
		request_semantic_memory(&p, 5).await,
		request_semantic_memory(&p, 4).await
	);
	p.close().await;
}

/// Revoking the grant or editing a source the Run consumed stops a reuse step
/// before inference, through the existing pause and invalidation paths.
#[rstest::rstest]
#[case::grant_revoked("revoked", Some("authority"))]
#[case::consumed_source_edited("edited", Some("invalidated"))]
#[tokio::test]
async fn remote_reuse_stops_after_revocation_or_a_consumed_source_edit(
	#[case] fault: &str,
	#[case] reason: Option<&str>,
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(3, Ordering::Release);
	step_to_model_request(&p, 1).await;
	if fault == "revoked" {
		let (status, body) = request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			json!({}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	} else {
		write_home_entry(&p, "shared", None, 1, "Edited archive marker: slate owl.").await;
	}
	let run = step_until_paused(&p).await;
	assert_eq!(
		run.recovery
			.semantic_reason
			.map(|reason| serde_json::to_value(reason).unwrap()),
		reason.map(|reason| json!(reason)),
		"{:?}",
		run.causes
	);
	assert_eq!(p.requests.lock().await.len(), 1);
	assert_eq!(remote_retrievals(&p).await, 1);
	p.close().await;
}

/// The Home refuses a citation of an operation it did not retrieve for this
/// Run and grant at or before the current step, and of one that is not READY.
#[rstest::rstest]
#[case::another_run("admission_id", "gen_random_uuid()")]
#[case::another_grant("grant_id", "gen_random_uuid()")]
#[case::not_ready("state", "'PENDING'")]
#[case::future_step(
	"binding",
	"jsonb_set(binding,'{operation,boundary,step}','999'::jsonb)"
)]
#[tokio::test]
async fn the_home_refuses_a_foreign_reused_operation(
	#[case] column: &str,
	#[case] value: &str,
	#[with(true, false, false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.model.extra_tool_rounds.store(3, Ordering::Release);
	step_to_model_request(&p, 1).await;
	// Rewrite only the Home's record of the cited operation; the receiver still
	// holds and cites its own READY copy.
	let tampered = sqlx::query(
		&Query::update()
			.table(Alias::new("semantic_remote_operations"))
			.value_expr(Alias::new(column), Expr::cust(value))
			.and_where(Expr::col("admission_id").eq(Expr::value(p.admission)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(tampered.rows_affected(), 1);
	let run = step_until_paused(&p).await;
	assert_eq!(run.recovery.semantic_reason, None, "{:?}", run.causes);
	assert_eq!(p.requests.lock().await.len(), 1);
	assert_eq!(remote_retrievals(&p).await, 1);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_dependencies_hide_both_node_outputs_and_journals_after_source_change(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	for _ in 0..10 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
		assert_eq!(
			p.run().await.control.as_str(),
			"ACTIVE",
			"{:?}",
			p.run().await
		);
	}
	assert_eq!(
		p.run().await.phase().as_str(),
		"COMPLETED",
		"{:?}",
		p.run().await
	);
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let path = format!("/api/executions/{}", p.admission);
	let (status, body) = request(&p.ba, &p.receiver_token, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["run"]["id"], p.admission.to_string());
	let home = format!("/api/threads/{thread}");
	let (status, body) = request(&p.aa, &p.token, "GET", &home, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert!(body.to_string().contains("Scoped remote result"), "{body}");
	assert!(
		body.to_string().contains("Scoped remote progress"),
		"{body}"
	);
	let artifact = body["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|message| message["completion"].is_object())
		.unwrap()["id"]
		.clone();
	let receipt_path = format!("/api/tasks/{}/remote-grants/{}/semantic", p.task, p.grant);
	let (status, receipt) = request(&p.aa, &p.token, "GET", &receipt_path, json!({})).await;
	assert_eq!(status, 200, "{receipt}");
	assert_eq!(receipt["sources"].as_array().unwrap().len(), 2);
	assert!(
		!receipt.to_string().contains("ochre falcon"),
		"provenance must not return source text"
	);
	// Unbounded SSE uses the fixture-owned streaming client without buffering the body.
	let response =
		p.aa.streaming_http
			.get(p.aa.url(format!("/api/events/stream?thread_id={thread}")))
			.bearer_auth(&p.token)
			.send()
			.await
			.unwrap();
	assert_eq!(response.status(), 200);
	let mut stream = response.bytes_stream();
	tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let source = p.semantic.as_ref().unwrap().entry;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"DELETE",
		&format!("/api/threads/{thread}/semantic/entries/{source}"),
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(&p.ba, &p.receiver_token, "GET", &path, json!({})).await;
	assert_eq!(status, 403, "{body}");
	assert!(!body.to_string().contains("ochre falcon"));
	let (status, body) = request(&p.aa, &p.token, "GET", &home, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert!(!body.to_string().contains("Scoped remote result"), "{body}");
	assert!(
		!body.to_string().contains("Scoped remote progress"),
		"{body}"
	);
	assert_eq!(
		request(&p.aa, &p.token, "GET", &receipt_path, json!({}))
			.await
			.0,
		403
	);
	let (status,body)=request(&p.aa,&p.token,"POST",&format!("/api/threads/{thread}/semantic/entries"),json!({"key":"derived-reingestion","expected_revision":0,"source":{"kind":"message","id":artifact},"metadata":{}})).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"independent-stream-tail","idempotency_key":uuid::Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		loop {
			let chunk = stream.next().await.unwrap().unwrap();
			let frame = String::from_utf8_lossy(&chunk);
			assert!(
				!frame.contains("Scoped remote result")
					&& !frame.contains("Scoped remote progress"),
				"{frame}"
			);
			if frame.contains("independent-stream-tail") {
				break;
			}
		}
	})
	.await
	.unwrap();
	drop(stream);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_journal_reads_require_the_current_viewer_at_home(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let mut source_policy = p.source_policy.clone();
	let mut receiver_policy = p.receiver_policy.clone();
	source_policy["subjects"]["bob"] = json!({"kind":"user"});
	receiver_policy["subjects"]["bob"] = json!({"kind":"user"});
	for (node, app, bundle) in [
		(&p.a, &p.aa, &source_policy),
		(&p.b, &p.ba, &receiver_policy),
	] {
		let revision = live_revision(node).await;
		let (status, body) = request(
			app,
			&common::administrator_token(&node.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":revision,"bundle":bundle}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let viewer = common::issued_credential(&p.b.store, "acme", "bob").await;
	let token = viewer["token"].as_str().unwrap();
	let path = format!("/api/executions/{}", p.admission);
	assert_eq!(
		request(&p.ba, token, "GET", &path, json!({})).await.0,
		403,
		"producer authority must not stand in for an unmapped reader"
	);
	let home_viewer = common::issued_credential(&p.a.store, "acme", "bob").await;
	let (status,body)=common::set_peer_mapping(&p.a, "acme", "alice",json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),"source_subject":"bob","credential_id":home_viewer["credential"]["id"],"enabled":true,"expected_revision":0})).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(&p.ba, token, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{body}");
	source_policy["policies"].as_array_mut().unwrap().push(json!({"id":"reader-source-denial","effect":"deny","subjects":{"ids":["bob"]},"actions":["semantic.read"],"resources":{"kinds":["*"]}}));
	let (status, body) = request(
		&p.aa,
		&common::administrator_token(&p.a.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":live_revision(&p.a).await,"bundle":source_policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(request(&p.ba, token, "GET", &path, json!({})).await.0, 403);
	assert_eq!(
		request(&p.ba, &p.receiver_token, "GET", &path, json!({}))
			.await
			.0,
		200,
		"the producer still has authority; only the current reader was denied"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_empty_receipt_replay_rechecks_candidates_without_an_empty_embedding_charge(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let ids: Vec<Uuid> = {
		let query_bind_1 = thread;
		let query_bind_2 = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("semantic_entries"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id=? AND (agent IS NULL OR agent=?))".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(p.a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(ids.len(), 2);
	for id in ids {
		let (status, body) = request(
			&p.aa,
			&p.token,
			"DELETE",
			&format!("/api/threads/{thread}/semantic/entries/{id}"),
			json!({"expected_revision":1}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	p.step().await;
	*p.drop_reply.lock().await = Some("semantic.query".into());
	p.step().await;
	assert!(p.requests.lock().await.is_empty());
	assert_eq!(
		p.semantic.as_ref().unwrap().requests.lock().await.len(),
		4,
		"empty candidate retrieval does not call embedding"
	);
	let receipt: Value = {
		let query_bind_1 = p.grant;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("receipt"))
				.from(Alias::new("semantic_remote_operations"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(grant_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(receipt["sources"], json!([]));
	let (status,body)=request(&p.aa,&p.token,"POST",&format!("/api/threads/{thread}/semantic/entries"),json!({"key":"new-current-source","expected_revision":0,"source":message_source(&p.a, thread, "Newly admitted cobalt raven.").await,"metadata":{}})).await;
	assert_eq!(status, 200, "{body}");
	aidash_server::semantic::worker::sweep(&p.a.store)
		.await
		.unwrap();
	p.step().await;
	let requests = p.requests.lock().await;
	assert_eq!(requests.len(), 1, "{:?}", p.run().await);
	let body: Value = crate::common::captured_context(&requests[0]);
	assert!(
		body["snapshot"]["semantic_memory"]
			.to_string()
			.contains("cobalt raven")
	);
	assert_eq!(
		body["snapshot"]["semantic_memory"]["sources"]
			.as_array()
			.unwrap()
			.len(),
		1
	);
	drop(requests);
	assert_eq!(
		p.semantic.as_ref().unwrap().requests.lock().await.len(),
		6,
		"one new index embedding and one fresh retrieval embedding"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn consumed_home_semantic_revision_blocks_next_remote_inference(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	assert_eq!(p.requests.lock().await.len(), 1, "{:?}", p.run().await);
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let source = p.semantic.as_ref().unwrap().entry;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"DELETE",
		&format!("/api/threads/{thread}/semantic/entries/{source}"),
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	p.step().await;
	assert_eq!(p.run().await.control.as_str(), "PAUSED");
	assert_eq!(p.requests.lock().await.len(), 1);
	let control = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	let management = format!("/api/executions/{}/management", p.admission);
	let (status, body) = request(&p.ba, &p.receiver_token, "GET", &management, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["semantic_reason"], "invalidated");
	assert!(body.get("context").is_none() && body.get("pending").is_none());
	assert!(!body.to_string().contains("ochre falcon"));
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control,
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		&management,
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["control"], "CANCELLED");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control,
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(!body.to_string().contains("ochre falcon"));
	let followup = format!("/api/tasks/{}/remote-grants/{}/follow-up", p.task, p.grant);
	let input = json!({"id":Uuid::new_v4(),"title":"New independent intent","description":"Use only current authorized material.","requirements":{}});
	let (status, body) = request(&p.aa, &p.token, "POST", &followup, input.clone()).await;
	assert_eq!(status, 200, "{body}");
	assert_ne!(body["id"], p.task.to_string());
	assert!(body["parent_id"].is_null());
	assert_eq!(body["description"], input["description"]);
	assert_eq!(
		body,
		request(&p.aa, &p.token, "POST", &followup, input).await.1
	);
	p.close().await;
}

/// #127: a remote Run stopped by a Home source change stays stopped when both
/// Nodes restart. It keeps its cause and revision, makes no inference, does not
/// loop, and the Home still offers only a Follow-up Task.
#[rstest::rstest]
#[tokio::test]
async fn invalidated_remote_run_stays_paused_across_an_execution_node_restart(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
	#[from(signal_state)] source_notify: Arc<Notify>,
	#[from(signal_state)] receiver_notify: Arc<Notify>,
) {
	// Arrange
	let mut p = scoped_pair;
	let a_file = common::peering::key_file(&p.a).unwrap();
	let b_file = common::peering::key_file(&p.b).unwrap();
	let mut a_keys = sender_schedule::SenderSchedule::install(&mut p.a, a_file).await;
	let mut b_keys = sender_schedule::SenderSchedule::install(&mut p.b, b_file).await;
	p.aa.context.set_singleton(p.a.clone());
	p.ba.context.set_singleton(p.b.clone());
	p.step().await;
	p.step().await;
	assert_eq!(p.requests.lock().await.len(), 1, "{:?}", p.run().await);
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let source = p.semantic.as_ref().unwrap().entry;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"DELETE",
		&format!("/api/threads/{thread}/semantic/entries/{source}"),
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	p.step().await;
	let stopped = p.run().await;
	assert_eq!(stopped.control.as_str(), "PAUSED", "{stopped:?}");

	// Act
	restart_scoped_peers(
		&mut p,
		source_notify.clone(),
		receiver_notify.clone(),
		&mut a_keys,
		&mut b_keys,
	)
	.await;
	// `Pair::step` waits until the worker makes progress, and a paused Run
	// offers none, so drive bounded worker passes directly.
	let worker = Harness {
		federation: p.b.clone(),
	};
	for _ in 0..3 {
		tokio::time::timeout(std::time::Duration::from_secs(60), worker.worker_once())
			.await
			.expect("a worker pass over a paused Run returns")
			.unwrap();
	}

	// Assert
	let after = p.run().await;
	assert_eq!(after.control.as_str(), "PAUSED", "{after:?}");
	assert_eq!(
		after.revision, stopped.revision,
		"no restart loop rewrites the paused Run"
	);
	assert_eq!(
		p.requests.lock().await.len(),
		1,
		"no inference after the restart"
	);
	let management = format!("/api/executions/{}/management", p.admission);
	let (status, body) = request(&p.ba, &p.receiver_token, "GET", &management, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["semantic_reason"], "invalidated");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		body[0]["semantic"]["recovery"],
		json!({"cause":"invalidated","actions":["create_follow_up_task"]})
	);
	let control = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control,
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn lost_semantic_reply_replays_receipt_without_a_second_embedding(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	*p.drop_reply.lock().await = Some("semantic.query".into());
	p.step().await;
	assert!(p.requests.lock().await.is_empty());
	let retry = p.run().await;
	assert_eq!(retry.recovery.retry.as_ref().unwrap().count, 1);
	let due: chrono::DateTime<chrono::Utc> = retry.recovery.retry.as_ref().unwrap().at;
	assert!(due > chrono::Utc::now());
	assert_eq!(
		p.run().await.control.as_str(),
		"ACTIVE",
		"{:?}",
		p.run().await
	);
	p.step().await;
	assert_eq!(p.requests.lock().await.len(), 1, "{:?}", p.run().await);
	assert_eq!(p.semantic.as_ref().unwrap().requests.lock().await.len(), 5);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn source_deleted_during_remote_model_request_rejects_the_response(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.model.hold.store(true, Ordering::Release);
	let worker = Harness {
		federation: p.b.clone(),
	};
	let mut running = tokio::spawn(async move { worker.worker_once().await });
	let stalled = {
		let started = std::time::Instant::now();
		let entered = p.model.entered.notified();
		tokio::pin!(entered);
		loop {
			tokio::select! {
				() = &mut entered => break None,
				result = &mut running => panic!("worker ended before reaching the held model: {result:?}"),
				() = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
					let idle = p.peers.idle(started);
					if idle >= Pair::STEP_STALL {
						break Some(format!("no peer response for {idle:.1?}"));
					}
					if started.elapsed() >= Pair::STEP_CEILING {
						break Some(format!("still running after {:.1?}", started.elapsed()));
					}
				}
			}
		}
	};
	if let Some(reason) = stalled {
		// Release the model if it arrives during cleanup and let an in-flight
		// peer request finish, just as Pair::step does on a stalled worker.
		p.model.hold.store(false, Ordering::Release);
		p.model.release.notify_one();
		let _ = tokio::time::timeout(Pair::IN_FLIGHT_GRACE, &mut running).await;
		panic!("worker did not reach the held model ({reason})");
	}
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let source = p.semantic.as_ref().unwrap().entry;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"DELETE",
		&format!("/api/threads/{thread}/semantic/entries/{source}"),
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	p.model.release.notify_one();
	running.await.unwrap().unwrap();
	assert_eq!(
		p.run().await.control.as_str(),
		"PAUSED",
		"{:?}",
		p.run().await
	);
	assert!(
		!p.run()
			.await
			.context
			.to_string()
			.contains("Scoped remote progress")
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_retry_exhaustion_pauses_and_manual_resume_keeps_attempt_history(
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.semantic
		.as_ref()
		.unwrap()
		.failing
		.store(true, Ordering::Release);
	for failure in 1..=6 {
		p.step().await;
		let run = p.run().await;
		assert!(p.requests.lock().await.is_empty());
		assert_eq!(
			run.control.as_str(),
			if failure == 6 { "PAUSED" } else { "ACTIVE" },
			"{run:?}"
		);
		if failure < 6 {
			assert_eq!(run.recovery.retry.as_ref().unwrap().count, failure);
			let due: chrono::DateTime<chrono::Utc> = run.recovery.retry.as_ref().unwrap().at;
			assert!(due > chrono::Utc::now());
			// Advance only persisted fixture deadlines, after checking that the
			// production path saved a delay and retained its failure counter.
			advance_semantic_retry(&p).await;
		}
	}
	let count = || {
		Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(Alias::new("id")).into(),
			))
			.from(Alias::new("semantic_remote_attempts"))
			.to_string(PostgresQueryBuilder)
	};
	let before: i64 = sqlx::query_scalar(&count())
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(before, 6);
	p.semantic
		.as_ref()
		.unwrap()
		.failing
		.store(false, Ordering::Release);
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(p.run().await.recovery.retry.is_none());
	p.step().await;
	assert_eq!(p.requests.lock().await.len(), 1, "{:?}", p.run().await);
	let after: i64 = sqlx::query_scalar(&count())
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(after, 7);
	let cycles: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::sum(
				Expr::col(Alias::new("cycle")).into(),
			))
			.from(Alias::new("semantic_remote_operations"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(cycles, 1);
	p.close().await;
}

/// Issue #154, contract for a required-Home Run: like a local Run (#233),
/// an unavailable Home embedding provider or vector backend is a typed, transient
/// `unavailable` semantic failure. The step retries with a persisted delay and
/// never reaches inference. `semantic_retry_exhaustion_pauses_and_manual_resume_
/// keeps_attempt_history` shows the same classification for HTTP 503 through
/// exhaustion, `retries_exhausted` and manual resume. Missing vector points are
/// retried the same way but typed `index_repair`, since only an outage waits
/// (ADR 0059, ADR 0129).
#[rstest::rstest]
#[case::provider_transport(true, "unavailable")]
#[case::missing_points(false, "index_repair")]
#[tokio::test]
async fn required_home_semantic_outage_is_a_typed_transient_failure_for_every_cause(
	#[case] provider_gone: bool,
	#[case] expected_reason: &str,
	#[with(true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	p.step().await;
	if provider_gone {
		// The Home embedding provider follows the model provider in `providers`.
		let provider = Arc::into_inner(p.providers.remove(1))
			.expect("the pair owns the Home embedding provider");
		let address = provider.url.trim_start_matches("http://").to_owned();
		drop(provider);
		// The guard owns its listener and every accepted connection, so once the
		// listener refuses, pooled keep-alive sockets can no longer answer either.
		while tokio::net::TcpStream::connect(&address).await.is_ok() {
			tokio::task::yield_now().await;
		}
	} else {
		let mut connection = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::native::query(
			&Query::delete()
				.from_table(Alias::new("semantic_vectors"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *connection)
		.await
		.unwrap();
		connection.commit().await.unwrap();
	}
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
	assert_eq!(run.recovery.retry.as_ref().unwrap().count, 1, "{run:?}");
	assert!(run.recovery.retry.as_ref().unwrap().at > chrono::Utc::now());
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		expected_reason,
		"{run:?}"
	);
	assert!(p.requests.lock().await.is_empty(), "no inference happened");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_remote_worker_finishes_at_home_and_retries_keep_one_execution(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let home_thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let receiver = p.b.store.pool.fixture_driver();
	let local_threads: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(home_thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(receiver)
	.await
	.unwrap();
	assert_eq!(
		local_threads, 0,
		"the receiver must not need a copy of the Home Thread"
	);
	// The Run Input and its publication agree on Tenant and Home Thread.
	let task = p.task;
	let peer_task = move |table: &str, columns: &[&str]| {
		Query::select()
			.columns(columns.iter().map(|column| Alias::new(*column)))
			.from(Alias::new(table))
			.and_where(Expr::col("resource_kind").eq(Expr::value("task")))
			.and_where(Expr::col("resource_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder)
	};
	let inputs: Vec<(String, Uuid, Uuid)> = sqlx::query_as(&peer_task(
		"authorization_run_inputs",
		&["tenant", "thread_id", "run_id"],
	))
	.fetch_all(receiver)
	.await
	.unwrap();
	assert_eq!(inputs, vec![("acme".into(), home_thread, p.admission)]);
	let publications: Vec<(String, Uuid, String, Uuid)> = sqlx::query_as(&peer_task(
		"authorization_publications",
		&["tenant", "thread_id", "audience_scope", "audience_id"],
	))
	.fetch_all(receiver)
	.await
	.unwrap();
	assert_eq!(
		publications,
		vec![("acme".into(), home_thread, "run".into(), p.admission)]
	);
	let exchange = p.peers.exchange.get_or_init(Default::default);
	let (status, replay) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["run_id"], p.admission.to_string());
	for _ in 0..10 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
		let run = p.run().await;
		assert_eq!(
			run.control.as_str(),
			"ACTIVE",
			"{} {:?}",
			run.phase().as_str(),
			run.causes
		);
		assert!(
			run.causes.current_wait.is_none(),
			"{} {:?}",
			run.phase().as_str(),
			run.causes
		);
	}
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.causes);
	assert_eq!(run.agent_version, "1.0.0");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "COMPLETED");
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.len(),
		1
	);
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()[0]
			.content,
		"Scoped remote result"
	);
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|m| m.content == "Scoped remote progress")
			.count(),
		1
	);
	let events = aidash_server::database::test_root(async |outside| {
		p.a.store
			.events(outside, &TEST_FIXTURE, 0, Some(task.thread_id), 1000)
			.await
	})
	.await
	.unwrap();
	let completed = events
		.iter()
		.filter(|event| event.kind == "task.remote_tool_completed")
		.collect::<Vec<_>>();
	assert!(!completed.is_empty());
	assert!(
		completed
			.iter()
			.all(|event| event.data["remote_run_id"] == json!(p.admission)
				&& event.data["detail"]["call"]["name"].is_string())
	);
	assert!(
		completed
			.iter()
			.all(|event| event.data["detail"]["call"]["arguments"].is_null())
	);
	assert!(
		!events
			.iter()
			.any(|event| event.kind == "task.remote_run_recovered")
	);
	assert_eq!(p.requests.lock().await.len(), 2);
	let input = p
		.requests
		.lock()
		.await
		.iter()
		.map(ToString::to_string)
		.collect::<String>();
	assert!(!input.contains(&p.token));
	let (status, replay) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["phase"], "COMPLETED");
	// ADR 0203. Exercise actual delivery before checking for absent data.
	// A provider request, an executing-Node witness and a peer completion
	// must all exist. A disabled recorder cannot pass this test.
	assert!(input.contains("aidash-cache-scope:"));
	let sql = Query::select()
		.column(Alias::new("body"))
		.from(Alias::new("cache_diagnostics"))
		.and_where(Expr::col("run_id").eq(Expr::value(p.admission)))
		.to_string(PostgresQueryBuilder);
	let local: Vec<Value> = sqlx::query_scalar(&sql)
		.fetch_all(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(!local.is_empty());
	let home: Vec<Value> = sqlx::query_scalar(&sql)
		.fetch_all(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(home.is_empty());
	{
		let wire = exchange.lock().unwrap();
		assert!(wire.contains("Scoped remote result"));
		for marker in [
			"aidash-cache-scope:",
			"cache_diagnostic",
			"tail_digest",
			"eligible_upper_bound",
		] {
			assert!(!wire.contains(marker), "peer received {marker}");
		}
		for witness in &local {
			let digest = &witness["snapshot"]["instructions"]["digest"];
			assert_eq!(digest.as_array().unwrap().len(), 32);
			assert!(!wire.contains(&digest.to_string()));
		}
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn new_cross_node_scoped_transaction_is_accepted_now_that_parts_are_sealed(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_server::transactions::{Manifest, coordinator};
	let p = scoped_pair;
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.status == aidash_server::domain::TaskStatus::Running
		{
			break;
		}
		p.step().await;
	}
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	let run = p.run().await;
	let pending = common::tool_pending(
		json!({"response":{"text":"Atomic remote answer","tool_calls":[],"input_tokens":0,"output_tokens":0},"cursor":0}),
	);
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "TOOL_CALL")
				.value_expr(Alias::new("pending"), Expr::value(pending))
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut manifest:Manifest=serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":node_of(&p.a),"isolation":"serializable","deadline":chrono::Utc::now()+chrono::Duration::minutes(5),
		"participants":[{"node_id":node_of(&p.a),"mutations":[{"kind":"complete_task","task_id":task.id,"expected_revision":task.revision,"text":"Atomic remote answer"}]},
		{"node_id":node_of(&p.b),"mutations":[{"kind":"finish_run","run_id":run.id,"task_id":task.id,"expected_revision":run.revision}]}]})).unwrap();
	manifest
		.participants
		.sort_by(|a, b| a.node_id.cmp(&b.node_id));
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		"/api/transactions",
		json!(manifest),
	)
	.await;
	// #869/#1107: the cross-Deployment pause is lifted because each participant
	// now receives only its own sealed part, so the coordinator accepts and
	// persists the transaction. The commit itself is covered by
	// `transaction_acceptance` (fresh cross-Deployment subject submission).
	assert_eq!(status, 202, "{body}");
	assert!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&p.a,
			manifest.id
		)
		.await)
		.await
		.is_ok()
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_grant_reports_the_receivers_missing_catalog_approval(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let authorization = aidash_server::authorization::Authorization {
		pool: p.b.store.pool.clone(),
	};
	let reference = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference,
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let (status, body) = request(&p.aa, &p.token, "POST", &format!("/api/tasks/{}/remote-grants", p.task), json!({"id":Uuid::new_v4(),"node_id":node_of(&p.b),"agent":reference,"ttl_seconds":3600,"semantic":{"mode":"disabled"}})).await;
	assert_eq!(status, 403, "{body}");
	let reason = body.to_string();
	assert!(reason.contains("Catalog Approval"), "{reason}");
	assert!(!reason.contains("agent_discover returned"), "{reason}");
	let denied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM authorization_decisions WHERE decision->>'reason' = 'catalog_approval_missing'")
		.fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
	assert!(
		denied > 0,
		"receiver must record the Catalog Approval refusal"
	);
	p.close().await;
}

/// A Run executing here for another Home is checked against its Binding like any other when an
/// operation acts for it, so a withdrawal on the executing Node stops its running commands (#769).
#[rstest::rstest]
#[tokio::test]
async fn a_withdrawal_on_the_executing_node_stops_a_foreign_runs_actions(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let authorization = aidash_server::authorization::Authorization {
		pool: p.b.store.pool.clone(),
	};
	let blocked = async |local_only: bool| {
		let aidash_server::authorization::identity::Actor::Subject(identity) =
			aidash_server::database::test_root(async |outside| {
				authorization.authenticate(outside, &p.receiver_token).await
			})
			.await
			.unwrap()
		else {
			panic!("a Subject Credential authenticates a subject")
		};
		let run = p.run().await;
		let chain: Vec<String> = sqlx::query_scalar(
			"SELECT subject_chain FROM authorization_remote_admissions WHERE task_id = $1",
		)
		.bind(run.task_id)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		aidash_server::authorization::services::execution::use_recheck_blocks(
			&p.b.store,
			&identity,
			chain,
			&run.metadata(),
			local_only,
		)
		.await
		.unwrap()
	};
	assert_eq!(
		blocked(false).await,
		None,
		"a healthy foreign Run is usable"
	);
	let reference = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference,
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	// An operation acting for it is stopped; a person's resume does not control such a Run.
	assert_eq!(blocked(false).await, Some(reference));
	assert_eq!(blocked(true).await, None);
	p.close().await;
}

/// A Run executing here for another Home has no Thread on this Node, so work done on its
/// behalf is checked through its admission instead (#989): a healthy foreign Run may act, and a
/// withdrawal on the executing Node stops it, as it did before the Thread was left out.
#[rstest::rstest]
#[tokio::test]
async fn a_foreign_run_acts_through_its_admission_and_a_withdrawal_stops_it(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let authorization = aidash_server::authorization::Authorization {
		pool: p.b.store.pool.clone(),
	};
	let may_act = async || {
		let aidash_server::authorization::identity::Actor::Subject(identity) =
			aidash_server::database::test_root(async |outside| {
				authorization.authenticate(outside, &p.receiver_token).await
			})
			.await
			.unwrap()
		else {
			panic!("a Subject Credential authenticates a subject")
		};
		let run = p.run().await;
		let chain: Vec<String> = sqlx::query_scalar(
			"SELECT subject_chain FROM authorization_remote_admissions WHERE task_id = $1",
		)
		.bind(run.task_id)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		aidash_server::authorization::services::execution::operation_may_act(
			&p.b.store, &identity, chain, run.id,
		)
		.await
	};
	may_act()
		.await
		.expect("a healthy foreign Run acts through its admission");
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&EntityRef {
					id: "research".into(),
					version: "1.0.0".into(),
				},
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	assert!(
		may_act().await.is_err_and(|error| error.is_forbidden()),
		"a withdrawal on the executing Node stops a foreign Run's actions"
	);
	p.close().await;
}

/// What the receiver changes while the Task Pod of another Home's Run is worked on.
#[derive(Clone, Copy)]
enum Withdrawal {
	Nothing,
	/// A policy denies `thread.read` to work that this Home's Node sends.
	SourceDenied,
	/// The same policy names a Node that sent nothing here.
	OtherSourceDenied,
	/// A policy denies `thread.read` to work that arrived over Federation.
	TransportDenied,
	/// The Peer Mapping is disabled; its credential stays valid.
	MappingDisabled,
}

/// Task Pod work for another Home's Run is recorded by a transaction that decides for it as
/// the Run's own lease does: by the Peer Mapping as it is then, and by a policy that knows
/// which Node and subject the work came from (ADR 0255 Section 4).
#[rstest::rstest]
#[case::unchanged(Withdrawal::Nothing, true)]
#[case::source_denied(Withdrawal::SourceDenied, false)]
#[case::other_source_denied(Withdrawal::OtherSourceDenied, true)]
#[case::transport_denied(Withdrawal::TransportDenied, false)]
#[case::mapping_disabled(Withdrawal::MappingDisabled, false)]
#[tokio::test]
async fn pod_work_of_a_foreign_run_is_recorded_only_while_the_receiver_allows_its_source(
	#[case] withdrawal: Withdrawal,
	#[case] recorded: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let run = p.run().await.metadata();
	let result = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::services::execution::pod_work_may_commit(
			outside,
			&p.b.store,
			&run,
			async || match withdrawal {
				Withdrawal::Nothing => {}
				Withdrawal::SourceDenied
				| Withdrawal::OtherSourceDenied
				| Withdrawal::TransportDenied => {
					let (attribute, value) = match withdrawal {
						Withdrawal::SourceDenied => (
							json!({"source":"resource","path":"/source_node"}),
							node_of(&p.a),
						),
						Withdrawal::OtherSourceDenied => (
							json!({"source":"resource","path":"/source_node"}),
							node_of(&p.b),
						),
						_ => (
							json!({"source":"environment","path":"/transport"}),
							"federation".to_owned(),
						),
					};
					let mut policy = p.receiver_policy.clone();
					policy["policies"].as_array_mut().unwrap().push(json!({
						"id":"deny-source-threads","effect":"deny","subjects":{"any":true},
						"actions":["thread.read"],"resources":{"kinds":["thread"]},
						"condition":{
							"op":"eq",
							"left":attribute,
							"right":{"source":"literal","value":value}
						}
					}));
					common::replace_policy(&p.b.store, "acme", policy).await;
				}
				Withdrawal::MappingDisabled => {
					let credential: Uuid = sqlx::query_scalar(
						"SELECT credential_id FROM authorization_remote_admissions WHERE id = $1",
					)
					.bind(p.admission)
					.fetch_one(p.b.store.pool.fixture_driver())
					.await
					.unwrap();
					let disabled = common::set_peer_mapping(
						&p.b,
						"acme",
						"alice",
						json!({
							"node":aidash_domain::nodes::NodeName::derived("acme"),
							"source_node":node_of(&p.a),"source_subject":"alice",
							"credential_id":credential,"enabled":false,"expected_revision":1
						}),
					)
					.await;
					assert_eq!(disabled.0, 200, "{}", disabled.1);
					let revoked: bool = sqlx::query_scalar(
						"SELECT revoked_at IS NOT NULL FROM authorization_credentials WHERE id = $1",
					)
					.bind(credential)
					.fetch_one(p.b.store.pool.fixture_driver())
					.await
					.unwrap();
					assert!(!revoked, "only the mapping is withdrawn");
				}
			},
		)
		.await
	})
	.await;
	if recorded {
		result.expect("the receiver still allows the work");
	} else {
		assert!(
			matches!(&result, Err(error) if error.is_forbidden()),
			"{result:?}"
		);
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn review_receiver_only_executor_activates_required_home(
	#[future(awt)]
	#[with(true, false, true)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let executor = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
	p.source_policy["subjects"]
		.as_object_mut()
		.unwrap()
		.remove(&executor);
	let authorization = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let revision = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap()
	.revision;
	authorization
		.replace(
			"acme",
			revision,
			serde_json::from_value(p.source_policy.clone()).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	// Preparation locks the open Task and the Home index. Replaying it also
	// has to read the existing grant while both locks are still held.
	let path = format!("/api/tasks/{}/remote-grants", p.task);
	let input = json!({
		"id": p.grant,
		"node_id": node_of(&p.b),
		"agent": {"id":"research","version":"1.0.0"},
		"ttl_seconds": 3600,
		"semantic": {"mode":"required_home","embedding":{"id":"home-embedding","version":"1.0.0"}}
	});
	let (status, prepared) = request(&p.aa, &p.token, "POST", &path, input.clone()).await;
	assert_eq!(status, 200, "{prepared}");
	assert_eq!(prepared["id"], p.grant.to_string());
	assert_eq!(prepared["semantic"]["mode"], "required_home");
	assert_eq!(
		prepared["semantic"]["embedding"]["entry"],
		input["semantic"]["embedding"]
	);
	assert!(prepared["semantic"]["index_revision"].as_i64().unwrap() > 0);
	let (status, replay) = request(&p.aa, &p.token, "POST", &path, input).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay, prepared);

	let (status, body) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{body}");
	p.admission = serde_json::from_value(body["admission_id"].clone()).unwrap();
	let (status, replay) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["admission_id"], p.admission.to_string());
	assert_eq!(replay["run_id"], p.admission.to_string());
	for _ in 0..10 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
	}
	assert_eq!(
		p.run().await.phase().as_str(),
		"COMPLETED",
		"{:?}",
		p.run().await
	);
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/threads/{thread}"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(body.to_string().contains("Scoped remote result"), "{body}");
	p.close().await;
}

#[rstest::rstest]
#[case("federation.execute", true)]
#[case("agent.execute", true)]
#[case("model.infer", true)]
#[case("federation.execute", false)]
#[tokio::test]
async fn receiver_ancestor_explicit_deny_is_a_policy_refusal(
	#[case] action: &str,
	#[case] explicit_deny: bool,
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let mut policy = p.receiver_policy.clone();
	policy["subjects"]["ancestor"] = json!({"kind":"user"});
	policy["subjects"]["alice"]["delegated_by"] = json!("ancestor");
	if explicit_deny {
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id":"ancestor-deny", "effect":"deny", "subjects":{"ids":["ancestor"]},
			"actions":[action], "resources":{"kinds":["*"]}
		}));
	} else {
		let executor = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
		policy["policies"][0]["subjects"] = json!({"ids":["alice", executor]});
	}
	common::replace_policy(&p.b.store, "acme", policy).await;
	let (status, body) = request(&p.aa, &p.token, "POST", &format!("/api/tasks/{}/remote-grants", p.task), json!({"id":Uuid::new_v4(),"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":3600,"semantic":{"mode":"disabled"}})).await;
	assert_eq!(status, 403, "{body}");
	let expected = if explicit_deny {
		"policy denies"
	} else {
		"requires authority approval"
	};
	assert!(body.to_string().contains(expected), "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn review_receiver_missing_dependency_catalog_is_classified_and_audited(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let authorization = aidash_server::authorization::Authorization {
		pool: p.b.store.pool.clone(),
	};
	let model = EntityRef {
		id: "model".into(),
		version: "1.0.0".into(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&model,
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let (status, body) = request(&p.aa, &p.token, "POST", &format!("/api/tasks/{}/remote-grants", p.task), json!({"id":Uuid::new_v4(),"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":3600,"semantic":{"mode":"disabled"}})).await;
	assert_eq!(status, 403, "{body}");
	assert!(body.to_string().contains("Catalog Approval"), "{body}");
	let denied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM authorization_decisions WHERE decision->>'reason' = 'catalog_approval_missing' AND resource_id = 'model@1.0.0'").fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
	assert!(denied > 0, "missing model approval must be audited");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn receiver_owns_the_remote_executor_subject(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let executor = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
	p.source_policy["subjects"]
		.as_object_mut()
		.unwrap()
		.remove(&executor);
	let authorization = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let revision = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap()
	.revision;
	authorization
		.replace(
			"acme",
			revision,
			serde_json::from_value(p.source_policy.clone()).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	let grant = Uuid::new_v4();
	let (status, body) = request(&p.aa, &p.token, "POST", &format!("/api/tasks/{}/remote-grants", p.task), json!({"id":grant,"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":3600,"semantic":{"mode":"disabled"}})).await;
	assert_eq!(status, 200, "{body}");
	// The source describes the grant by its sending chain, so activation starts
	// remote work although the source policy does not know the executor.
	let (status, activated) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{grant}/activate", p.task),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{activated}");
	p.close().await;
}

impl Pair {
	/// Lists `task_delegate` and `agent_discover` on both Nodes (ADR 0139): the
	/// Home's Federation Tool Request for the receiver and the receiver's
	/// Allowance for the Home, beside the defaults. The pair's Nodes belong to
	/// different Deployments, so a hop through the Home needs both lists, and
	/// neither tool is a default. Both sides read these rows live.
	async fn list_onward_tools(&self) {
		self.list_forwarded_tools(&["task_delegate", "agent_discover"])
			.await;
	}

	async fn list_forwarded_tools(&self, additional: &[&str]) {
		let tools = [
			aidash_domain::federation::tool_lists::DEFAULT_TOOLS,
			additional,
		]
		.concat();
		let updated =
			sqlx::query("UPDATE node_registrations SET tool_request = $1 WHERE source_node = $2")
				.bind(json!({"tools": tools, "hosts": []}))
				.bind(node_of(&self.b))
				.execute(self.a.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(updated.rows_affected(), 1);
		let updated =
			sqlx::query("UPDATE node_registrations SET tool_allowance = $1 WHERE source_node = $2")
				.bind(json!(tools))
				.bind(node_of(&self.a))
				.execute(self.b.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(updated.rows_affected(), 1);
	}
}

/// Multi-hop delegation (#654, ADR 0109 amendment): a Remote Grant Run
/// discovers through its Home, creates a child there and hands it on to a
/// third Node. The Home prepares that grant itself, for the chain that
/// reached it through the receiver, and the child stays a Federated output.
#[rstest::rstest]
#[tokio::test]
async fn a_remote_grant_run_hands_its_child_on_to_a_third_node_through_its_home(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	// A third Node: a second Node of the Home's Tenant with the Agent approved.
	let third =
		p.a.config
			.deployment
			.node(common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research = aidash_server::database::test_root(async |outside| {
		p.a.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	common::approve_agent_on(&p.a, "acme", &research, &third).await;
	let run = p.run().await;
	for operation in ["agent_discover", "task_delegate"] {
		let binding = run
			.context
			.binding_snapshot
			.as_ref()
			.unwrap()
			.bindings
			.iter()
			.find(|binding| binding.definition.config["operation"] == operation)
			.unwrap();
		assert!(binding.excluded_reason.is_none(), "{operation}");
	}
	let home = Home::new(p.b.clone(), run);
	let cards =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.discover_cards(outside, &Default::default()).await
		}))
		.await
		.unwrap();
	assert!(
		cards
			.agents
			.iter()
			.any(|card| card.node_id == third.to_string()),
		"{cards:?}"
	);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"multi-hop-child",
				&NewTask {
					task_model: None,
					title: "Multi-hop child".into(),
					description: "Handed on to a third Node".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	let delegation =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(outside, "multi-hop", child.id, &third.to_string(), &agent)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(delegation.task_id, child.id);
	assert_eq!(delegation.node_id, third.to_string());
	// The Home prepared the next grant for the whole chain, ending with the
	// third Node's executor.
	let chain: Vec<String> = sqlx::query_scalar(
		"SELECT subject_chain FROM authorization_remote_grants WHERE task_id = $1 AND node_id = $2",
	)
	.bind(child.id)
	.bind(third.to_string())
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		chain.last(),
		Some(&aidash_domain::qualified_agent(&third, "research", "1.0.0"))
	);
	assert!(
		chain.contains(&aidash_domain::agent_subject(
			&node_of(&p.b),
			"research",
			"1.0.0"
		)),
		"{chain:?}"
	);
	// The child is the remote Run's output, so its origin stays Federated.
	let output: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM authorization_remote_outputs WHERE grant_id = $1 AND resource_kind = 'task' AND resource_id = $2)",
	)
	.bind(p.grant)
	.bind(child.id)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(output);
	// A retry reuses the grant the first call prepared.
	let again =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(outside, "multi-hop", child.id, &third.to_string(), &agent)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(again.node_id, delegation.node_id);
	let grants: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1 AND node_id = $2",
	)
	.bind(child.id)
	.bind(third.to_string())
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(grants, 1);
	p.close().await;
}

/// An inherited model is a fallback, not authority to overwrite a person's
/// selection made after the original command lease has committed.
#[cfg(feature = "test-support")]
#[rstest::rstest]
#[tokio::test]
async fn onward_delegation_preserves_a_model_selected_after_the_command_lease(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	let third =
		p.a.config
			.deployment
			.node(common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research =
		p.a.registry
			.get(&tenant, "research", "1.0.0")
			.await
			.unwrap();
	common::approve_agent_on(&p.a, "acme", &research, &third).await;
	let run = p.run().await;
	let inherited = run
		.context
		.binding_snapshot
		.as_deref()
		.unwrap()
		.inherited_model()
		.unwrap();
	let mut selected = inherited.clone();
	selected.reasoning_effort = Some(
		if inherited.reasoning_effort == Some(aidash_domain::model::ReasoningEffort::Low) {
			aidash_domain::model::ReasoningEffort::High
		} else {
			aidash_domain::model::ReasoningEffort::Low
		},
	);
	assert_ne!(selected, inherited);
	let home = Home::new(p.b.clone(), run);
	let child = home
		.create_task(
			"model-race-child",
			&NewTask {
				task_model: None,
				title: "Child with concurrent model selection".into(),
				description: "Onward model selection race".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
		.unwrap();
	assert!(child.task_model.is_none());
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	let node = third.to_string();
	let (entered, resume) = aidash_server::onward_model_regression::arm(child.id);
	let delegate = home.delegate_with_key("model-race", child.id, &node, &agent);
	let select = async {
		tokio::time::timeout(std::time::Duration::from_secs(30), entered)
			.await
			.unwrap()
			.unwrap();
		// Commit a competing selection independently. A refused Generation
		// assignment rolls back its selection and cannot model this race.
		let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let changed = aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(child.id)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("task_model"), Expr::value(json!(selected)))
					.and_where(Expr::col("status").eq(Expr::value("OPEN")))
					.and_where(Expr::col("task_model").is_null())
					.and_where(Expr::col("id").eq(Expr::value(child.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(changed, 1);
		let (current, status): (Option<Value>, String) =
			sqlx::query_as("SELECT task_model, status::text FROM tasks WHERE id = $1")
				.bind(child.id)
				.fetch_one(p.a.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(status, "OPEN");
		assert_eq!(current, Some(json!(selected)));
		resume.send(()).unwrap();
	};
	let (delegation, ()) = tokio::join!(delegate, select);
	assert_eq!(delegation.unwrap().task_id, child.id);
	assert_eq!(
		home.delegate_with_key("model-race", child.id, &node, &agent)
			.await
			.unwrap()
			.task_id,
		child.id
	);
	let current: Option<Value> = sqlx::query_scalar("SELECT task_model FROM tasks WHERE id = $1")
		.bind(child.id)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let inspections: Vec<Value> = sqlx::query_scalar(
		"SELECT inspection->'task_model' FROM authorization_remote_grants WHERE task_id = $1 AND node_id = $2",
	).bind(child.id).bind(&node).fetch_all(p.a.store.pool.fixture_driver()).await.unwrap();
	// This fixture's fixed-model Agent attests the Task selection, while its
	// own model binding remains fixed. Check persisted selection and inspection.
	assert_eq!(
		(current, inspections),
		(Some(json!(selected)), vec![json!(selected)])
	);
	p.close().await;
}

/// An earlier hop's executor sits mid-chain at the next hop. The Home judges
/// the whole chain by its own policy, so one it does not know refuses the
/// hop (#654, fail closed), as it refuses to admit a Task that executor made.
#[rstest::rstest]
#[tokio::test]
async fn a_hop_through_an_executor_the_home_does_not_know_is_refused(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	let third =
		p.a.config
			.deployment
			.node(common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research = aidash_server::database::test_root(async |outside| {
		p.a.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	common::approve_agent_on(&p.a, "acme", &research, &third).await;
	let home = Home::new(p.b.clone(), p.run().await);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"unknown-executor-child",
				&NewTask {
					task_model: None,
					title: "Unknown executor child".into(),
					description: "Handed on".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	// The Home forgets the receiver's executor. `common::replace_policy` keeps
	// every Agent subject the policy already has, so this replaces it directly.
	let authorization = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let current = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut policy = serde_json::to_value(&current.bundle).unwrap();
	let executor = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
	assert!(
		policy["subjects"]
			.as_object_mut()
			.unwrap()
			.remove(&executor)
			.is_some(),
		"the Home knew {executor}"
	);
	authorization
		.replace(
			"acme",
			current.revision,
			serde_json::from_value(policy).unwrap(),
			"deployment_administrator",
		)
		.await
		.expect("the Home forgets the executor");
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(
				outside,
				"unknown-executor",
				child.id,
				&third.to_string(),
				&agent,
			)
			.await
		}))
		.await
		.is_err()
	);
	let grants: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child.id)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(grants, 0);
	p.close().await;
}

/// The receiver's own policy lets its Run's `task_delegate` call hand a Home
/// Task on (#654): the call passes the tool authorization here as a real Run's
/// call does, and the Home admits the child on its own Node.
#[rstest::rstest]
#[tokio::test]
async fn a_remote_grant_runs_task_delegate_call_hands_its_child_to_its_home(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	let run = p.run().await;
	let home = Home::new(p.b.clone(), run.clone());
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"tool-hop-child",
				&NewTask {
					task_model: None,
					title: "Tool hop child".into(),
					description: "Handed on by the model".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let pending = common::tool_pending(
		json!({"response":{"text":"","tool_calls":[{"id":"next-hop","name":"task_delegate","arguments":{"task_id":child.id,"node_id":node_of(&p.a),"agent":{"id":"research","version":"1.0.0"}}}],"input_tokens":0,"output_tokens":0},"cursor":0}),
	);
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "TOOL_CALL")
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
	let history = json!(run.context);
	let result = aidash_domain::agent_result::payload(&first_result(&history)["event"]["result"]);
	assert!(result.get("error").is_none(), "{history}");
	assert_eq!(result["task_id"], json!(child.id), "{history}");
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.filter(|run| run.task_id == child.id)
		.count(),
		1
	);
	p.close().await;
}

/// An onward hop acts under the grant's whole chain (#654): the receiver's
/// executor itself must be allowed `federation.execute` on the target Node by
/// the Home's policy, even though the chain's root person holds it. The deny
/// names only the third Node, which the grant's own description never checks,
/// so the grant's other commands still pass and only the hop is refused;
/// without the deny the same hop goes through.
#[rstest::rstest]
#[case::executor_may_not_reach_the_target(true)]
#[case::control(false)]
#[tokio::test]
async fn an_onward_hop_is_refused_when_an_agent_in_the_chain_may_not_delegate(
	#[case] denied: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	let third =
		p.a.config
			.deployment
			.node(common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research = aidash_server::database::test_root(async |outside| {
		p.a.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	common::approve_agent_on(&p.a, "acme", &research, &third).await;
	let home = Home::new(p.b.clone(), p.run().await);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"chain-child",
				&NewTask {
					task_model: None,
					title: "Chain child".into(),
					description: "Handed on".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	if denied {
		// Alice may hand work to the third Node; the receiver's executor may not.
		let executor = aidash_domain::agent_subject(&node_of(&p.b), "research", "1.0.0");
		let authorization = aidash_server::authorization::Authorization {
			pool: p.a.store.pool.clone(),
		};
		let snapshot = aidash_server::database::test_root(async |outside| {
			authorization.snapshot(outside, "acme").await
		})
		.await
		.unwrap();
		let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
		bundle["policies"].as_array_mut().unwrap().push(json!({
			"id":"executor-may-not-reach-the-third-node","effect":"deny","subjects":{"ids":[executor]},
			"actions":["federation.execute"],"resources":{"kinds":["node"],"ids":[third.to_string()]}
		}));
		common::replace_policy(&p.a.store, "acme", bundle).await;
	}
	// The grant's own commands pass the chain's checks either way.
	let read =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.read_record(outside, "task", &child.id.to_string())
				.await
		}))
		.await;
	assert!(read.is_ok(), "{read:?}");
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	let handed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(outside, "chain-hop", child.id, &third.to_string(), &agent)
				.await
		}))
		.await;
	assert_eq!(handed.is_err(), denied, "{handed:?}");
	let grants: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child.id)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(grants, if denied { 0 } else { 1 });
	p.close().await;
}

/// A repeat of an onward `delegate` under the same key, as a harness sends one
/// after losing its lease, answers the Delegation the first call made once the
/// target has claimed the child, instead of refusing a hand-on that happened,
/// and prepares no second grant (#1013 review). Other input under the key is
/// still a conflict.
#[rstest::rstest]
#[tokio::test]
async fn a_repeated_onward_delegation_answers_its_first_delegation_after_the_target_claimed(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.list_onward_tools().await;
	let third =
		p.a.config
			.deployment
			.node(common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research = aidash_server::database::test_root(async |outside| {
		p.a.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	common::approve_agent_on(&p.a, "acme", &research, &third).await;
	let home = Home::new(p.b.clone(), p.run().await);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"replayed-child",
				&NewTask {
					task_model: None,
					title: "Replayed child".into(),
					description: "Handed on once".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	let first =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(
				outside,
				"replayed-hop",
				child.id,
				&third.to_string(),
				&agent,
			)
			.await
		}))
		.await
		.unwrap();
	// The third Node's executor claims the child, so it is no longer open.
	let owner = aidash_domain::qualified_agent(&third, "research", "1.0.0");
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let claimed = aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(child.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("owner"), owner)
				.value(Alias::new("status"), "CLAIMED")
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(child.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(claimed, 1);
	let again =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(
				outside,
				"replayed-hop",
				child.id,
				&third.to_string(),
				&agent,
			)
			.await
		}))
		.await
		.unwrap();
	assert_eq!(json!(again), json!(first));
	let grants: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child.id)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(grants, 1);
	let other =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(outside, "replayed-hop", child.id, &node_of(&p.b), &agent)
				.await
		}))
		.await;
	assert!(other.is_err(), "{other:?}");
	p.close().await;
}

/// Three-Node onward delegation (#2199, #654, ADR 0258): an admitted Run on
/// Worker B delegates through Home A to Target C.
/// - A Catalog Approval denial at Target C reaches Worker B's model, Journal,
///   and ContextEvent as `target_catalog_approval` (`same_call = fails_again`)
///   with zero grants or admissions created.
/// - Proven pre-commit non-delivery on `/scoped/execution/admissions` leaves
///   zero Target C admissions or Runs, emits no false uncertainty, and retries
///   the same worker tool invocation to completion.
/// - Genuine post-commit `/scoped/execution/admissions` reply loss commits the
///   single Home grant and Target C admission without activating a Run yet,
///   records `status = uncertain` (`code = admission_unanswered`), recovers on
///   a follow-up model call reusing the exact same grant and admission UUIDs,
///   and replays the worker's exact command key after Target C claims the Task
///   with zero extra requests to Target C.
/// - Genuine post-commit `/scoped/execution/admissions/{id}/activate` reply
///   loss leaves Target C's activated Run existing once and reports
///   `status = uncertain` (`code = delegation_unrecorded`) quoting that Home
///   could not confirm whether Target C activated it, without claiming
///   non-activation.
#[rstest::rstest]
#[tokio::test]
async fn onward_delegation_preserves_target_refusal_and_uncertain_admission_across_three_nodes(
	#[future(awt)] scoped_pair: Pair,
	#[from(reply_state)] target_drop: Arc<Mutex<Option<String>>>,
	#[from(peer_activity)] target_peers: Arc<PeerActivity>,
	#[future(awt)]
	#[from(scoped_peer_composition::scoped_peer)]
	#[with(
		false,
		"aidash://scoped-target",
		RouterObservers {
			reply: Some(target_drop.clone()),
			activity: Some(target_peers.clone()),
		}
	)]
	target: ScopedPeer,
) {
	use aidash_application::ports::journal_export::JournalSource;

	let p = scoped_pair;
	p.list_onward_tools().await;

	let ScopedPeer {
		application: target_app_owner,
		server: target_server,
	} = target;
	let target_owner = target_app_owner.application;
	let (c, cu, cschema) = target_owner.runtime.parts();
	let ca = target_owner.application;
	let endpoint = p.providers[0].url.clone();
	let (_c_policy, _c_token, _) = common::bootstrap_with_context(&c, &ca, &endpoint, false).await;
	c.store.keyless.declare_hosted_origin_of(&endpoint).unwrap();

	let c_node_addr: aidash_domain::nodes::NodeAddress = node_of(&c).parse().unwrap();
	let c_agent_subject = aidash_domain::agent_subject(&node_of(&c), "research", "1.0.0");

	// Allow Target C's executor subject in Home A's Tenant bundle and register Home A <-> Target C.
	let home_auth = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		home_auth.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
	bundle["subjects"][&c_agent_subject] = json!({"kind": "agent", "node": c_node_addr.node});
	home_auth
		.replace(
			"acme",
			snapshot.revision,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	common::register_pair((&p.a, &p.aa, "acme"), (&c, &ca, "acme")).await;
	let c_credential = common::issued_credential(&c.store, "acme", "alice").await;
	assert_eq!(
		common::set_peer_mapping(
			&c,
			"acme",
			"alice",
			json!({
				"node": aidash_domain::nodes::NodeName::derived("acme"),
				"source_node": node_of(&p.a),
				"source_subject": "alice",
				"credential_id": c_credential["credential"]["id"],
				"enabled": true,
				"expected_revision": 0,
			}),
		)
		.await
		.0,
		200
	);

	// 1. Deny Catalog Approval for research@1.0.0 on Target C.
	let c_auth = aidash_server::authorization::Authorization {
		pool: c.store.pool.clone(),
	};
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		c_auth
			.set_catalog(
				outside,
				"acme",
				&c_node_addr.node,
				&agent,
				1,
				false,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();

	let run = p.run().await;
	let home = Home::new(p.b.clone(), run.clone());
	let child_denied = aidash_server::database::test_root(async |outside| {
		home.create_task(
			outside,
			"three-node-denied",
			&NewTask {
				task_model: None,
				title: "Denied at C".into(),
				description: "Catalog denied on Target C".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
	})
	.await
	.unwrap();
	let child_nondelivered = aidash_server::database::test_root(async |outside| {
		home.create_task(
			outside,
			"three-node-nondelivered",
			&NewTask {
				task_model: None,
				title: "Pre-commit non-delivery at C".into(),
				description: "Admission request not delivered before Target C commits".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
	})
	.await
	.unwrap();
	let child_uncertain = aidash_server::database::test_root(async |outside| {
		home.create_task(
			outside,
			"three-node-uncertain",
			&NewTask {
				task_model: None,
				title: "Admitted at C with dropped reply".into(),
				description: "Admission reply lost between A and C".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
	})
	.await
	.unwrap();
	let child_activate_lost = aidash_server::database::test_root(async |outside| {
		home.create_task(
			outside,
			"three-node-activate-lost",
			&NewTask {
				task_model: None,
				title: "Activated at C with dropped reply".into(),
				description: "Activation reply lost between A and C".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
	})
	.await
	.unwrap();

	// Count the target's Run rows independently of its admissions. An admission
	// join can hide a wrongly created Run when there is no admission yet.
	let target_run_ids = async |task: Uuid| -> Vec<Uuid> {
		sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1 AND home_node = $2")
			.bind(task)
			.bind(node_of(&p.a))
			.fetch_all(c.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let finish_tool_round = async || {
		let before_requests = p.requests.lock().await.len();
		for _ in 0..12 {
			let current = p.run().await;
			assert_eq!(
				current.control.as_str(),
				"ACTIVE",
				"Run paused unexpectedly: {:?}",
				current.causes
			);
			if p.requests.lock().await.len() > before_requests
				&& current.phase().as_str() == "THINKING"
			{
				return current;
			}
			p.step().await;
		}
		panic!(
			"Run did not return to THINKING after model call {}: {:?}",
			before_requests + 1,
			p.run().await
		);
	};

	p.model.material_calls.lock().await.push_back((
		"task_delegate".into(),
		json!({
			"task_id": child_denied.id,
			"node_id": node_of(&c),
			"agent": agent,
		}),
	));
	let after_denied = finish_tool_round().await;
	assert_eq!(after_denied.phase().as_str(), "THINKING");

	let denied_grants: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child_denied.id)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	let denied_admissions: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_remote_admissions WHERE task_id = $1",
	)
	.bind(child_denied.id)
	.fetch_one(c.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!((denied_grants, denied_admissions), (0, 0));
	assert!(target_run_ids(child_denied.id).await.is_empty());

	// 2. Approve research@1.0.0 on Target C and verify proven pre-commit non-delivery
	//    separately from post-commit reply loss.
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let research_c = c.registry.get(&tenant, "research", "1.0.0").await.unwrap();
	common::approve_agent_on(&c, "acme", &research_c, &c_node_addr).await;

	*target_drop.lock().await = Some(format!("execution.admissions.nondelivered:{}", node_of(&c)));
	p.model.material_calls.lock().await.push_back((
		"task_delegate".into(),
		json!({
			"task_id": child_nondelivered.id,
			"node_id": node_of(&c),
			"agent": agent,
		}),
	));
	// Advance THINKING -> TOOL_CALL, then attempt the first (non-delivered) dispatch.
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "TOOL_CALL");
	p.step().await;
	assert!(
		target_drop.lock().await.is_none(),
		"Target C middleware must have blocked `/scoped/execution/admissions` before handler execution"
	);
	let nondelivered_admissions_before_retry: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_remote_admissions WHERE task_id = $1",
	)
	.bind(child_nondelivered.id)
	.fetch_one(c.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(nondelivered_admissions_before_retry, 0);
	assert!(
		target_run_ids(child_nondelivered.id).await.is_empty(),
		"proven non-delivery must commit neither an admission nor a Run on Target C"
	);
	assert_eq!(
		p.run().await.phase().as_str(),
		"TOOL_CALL",
		"proven non-delivery must schedule automatic ToolRetry rather than emitting uncertain"
	);
	let requests_before_retry = p.requests.lock().await.len();
	for _ in 0..12 {
		let current = p.run().await;
		assert_eq!(
			current.control.as_str(),
			"ACTIVE",
			"Run paused during non-delivery retry: {:?}",
			current.causes
		);
		if current.phase().as_str() == "THINKING" {
			break;
		}
		assert!(
			!current.phase().is_terminal(),
			"Run ended during retry: {current:?}"
		);
		p.step().await;
		assert_eq!(
			p.requests.lock().await.len(),
			requests_before_retry,
			"automatic retry must not require another model call"
		);
	}
	let after_nondelivered = p.run().await;
	assert_eq!(after_nondelivered.control.as_str(), "ACTIVE");
	assert_eq!(
		after_nondelivered.phase().as_str(),
		"THINKING",
		"same invocation did not recover within the bounded steps: {after_nondelivered:?}"
	);
	let nondelivered_grants: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child_nondelivered.id)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	let nondelivered_admissions: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM authorization_remote_admissions WHERE task_id = $1")
			.bind(child_nondelivered.id)
			.fetch_all(c.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(nondelivered_grants, 1);
	assert_eq!(nondelivered_admissions.len(), 1);
	assert_eq!(
		target_run_ids(child_nondelivered.id).await,
		nondelivered_admissions,
		"automatic retry after proven non-delivery must converge to the same one admission and Run"
	);

	// 3. Genuine post-commit `/scoped/execution/admissions` reply loss on `child_uncertain`.
	*target_drop.lock().await = Some("execution.admissions".into());
	p.model.material_calls.lock().await.push_back((
		"task_delegate".into(),
		json!({
			"task_id": child_uncertain.id,
			"node_id": node_of(&c),
			"agent": agent,
		}),
	));
	let after_uncertain = finish_tool_round().await;
	assert!(
		target_drop.lock().await.is_none(),
		"Target C middleware must have replaced a 2xx committed admission response"
	);
	assert_eq!(after_uncertain.phase().as_str(), "THINKING");

	// Before queuing the recovery model call, prove the first request genuinely committed
	// one Home grant and one Target C admission while Target C has not activated a Run yet.
	let initial_grants: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child_uncertain.id)
			.fetch_all(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		initial_grants.len(),
		1,
		"first attempt must persist exactly one Home grant: {initial_grants:?}"
	);
	let saved_grant_id = initial_grants[0];

	let initial_admissions: Vec<(Uuid, Uuid)> = sqlx::query_as(
		"SELECT id, grant_id FROM authorization_remote_admissions WHERE task_id = $1",
	)
	.bind(child_uncertain.id)
	.fetch_all(c.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		initial_admissions.len(),
		1,
		"first attempt must commit exactly one Target C admission before losing the reply: {initial_admissions:?}"
	);
	let (saved_admission_id, bound_grant_id) = initial_admissions[0];
	assert_eq!(bound_grant_id, saved_grant_id);

	assert!(
		target_run_ids(child_uncertain.id).await.is_empty(),
		"Target C Run must not be activated yet when `/admissions` reply was lost"
	);

	// 4. Separate model-call recovery on `child_uncertain`, followed by exact-key replay
	//    of the worker's own recorded command key after Target C claims `child_uncertain`.
	p.model.material_calls.lock().await.push_back((
		"task_delegate".into(),
		json!({
			"task_id": child_uncertain.id,
			"node_id": node_of(&c),
			"agent": agent,
		}),
	));
	let _ = finish_tool_round().await;

	let grants_after_recovery: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM authorization_remote_grants WHERE task_id = $1")
			.bind(child_uncertain.id)
			.fetch_all(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	let admissions_after_recovery: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM authorization_remote_admissions WHERE task_id = $1")
			.bind(child_uncertain.id)
			.fetch_all(c.store.pool.fixture_driver())
			.await
			.unwrap();
	let runs_after_recovery = target_run_ids(child_uncertain.id).await;
	assert_eq!(
		grants_after_recovery,
		vec![saved_grant_id],
		"model-call recovery must reuse the exact initial Home grant"
	);
	assert_eq!(
		admissions_after_recovery,
		vec![saved_admission_id],
		"model-call recovery must reuse the exact committed Target C admission"
	);
	assert_eq!(
		runs_after_recovery,
		vec![saved_admission_id],
		"model-call recovery must activate Target C's Run once under the committed admission ID"
	);

	let (actual_request_key, saved_replay_result): (String, Value) = sqlx::query_as(
		"SELECT request_key, result FROM authorization_remote_commands WHERE grant_id = $1 AND result->>'task_id' = $2",
	)
	.bind(p.grant)
	.bind(child_uncertain.id.to_string())
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	let actual_command_key = actual_request_key
		.strip_prefix("delegate:")
		.unwrap_or_else(|| {
			panic!(
				"expected delegate replay key `delegate:{{run_id}}:{{epoch}}:{{cursor}}`, got {actual_request_key}"
			)
		});
	assert!(
		actual_command_key.starts_with(&format!("{}:", run.id)),
		"expected worker harness command key `{{run_id}}:{{epoch}}:{{cursor}}`, got {actual_command_key}"
	);

	// Step Target C's worker until Target C performs a real federated Task claim
	// on Home A for `child_uncertain` (`child_nondelivered` may claim first).
	let target_worker = Harness {
		federation: c.clone(),
	};
	for _ in 0..8 {
		if aidash_server::database::test_root(async |outside| {
			p.a.store
				.task(outside, &TEST_FIXTURE, child_uncertain.id)
				.await
		})
		.await
		.unwrap()
		.status
		.as_str() == "RUNNING"
		{
			break;
		}
		assert!(target_worker.worker_once().await.unwrap());
	}
	let claimed = aidash_server::database::test_root(async |outside| {
		p.a.store
			.task(outside, &TEST_FIXTURE, child_uncertain.id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		claimed.status.as_str(),
		"RUNNING",
		"Target C must claim child_uncertain before exact-key replay"
	);
	let parent = run.context.binding_snapshot.as_deref().unwrap();
	assert_eq!(claimed.task_model, Some(parent.inherited_model().unwrap()));

	let served_before_replay = target_peers.served();
	let home_after = Home::new(p.b.clone(), p.run().await);
	let replayed = aidash_server::database::test_root(async |outside| {
		home_after
			.delegate_with_key(
				outside,
				actual_command_key,
				child_uncertain.id,
				&node_of(&c),
				&agent,
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(json!(replayed), saved_replay_result);
	assert_eq!(replayed.task_id, child_uncertain.id);
	assert_eq!(
		target_peers.served(),
		served_before_replay,
		"replaying the worker's exact command key after Target C claimed the Task must not contact Target C"
	);

	// 5. Genuine post-commit `/scoped/execution/admissions/{id}/activate` reply loss:
	//    Target C commits activation and creates its Run once, and Worker B hears an
	//    uncertain `delegation_unrecorded` result without any false claim of non-activation.
	*target_drop.lock().await = Some("execution.activate".into());
	p.model.material_calls.lock().await.push_back((
		"task_delegate".into(),
		json!({
			"task_id": child_activate_lost.id,
			"node_id": node_of(&c),
			"agent": agent,
		}),
	));
	let after_activate_lost = finish_tool_round().await;
	assert!(
		target_drop.lock().await.is_none(),
		"Target C middleware must have replaced a 2xx committed activation response"
	);
	assert_eq!(after_activate_lost.phase().as_str(), "THINKING");

	let activate_lost_admissions: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM authorization_remote_admissions WHERE task_id = $1")
			.bind(child_activate_lost.id)
			.fetch_all(c.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(activate_lost_admissions.len(), 1);
	let activate_lost_runs = target_run_ids(child_activate_lost.id).await;
	assert_eq!(
		activate_lost_runs,
		vec![activate_lost_admissions[0]],
		"Target C Run must exist once when `/activate` committed before losing its HTTP response"
	);

	// Step once more from THINKING so the model request captures `material-5`'s tool result.
	p.step().await;

	// Verify Model requests, ContextEvents, and Journal agree across every round.
	let model_requests = p.requests.lock().await.clone();
	assert!(
		model_requests.len() >= 6,
		"expected >=6 model calls, got {}",
		model_requests.len()
	);
	let tool_payload = |request: &Value, call_id: &str| -> Value {
		request["messages"]
			.as_array()
			.unwrap()
			.iter()
			.find(|msg| msg["role"] == "tool" && msg["tool_call_id"] == call_id)
			.and_then(|msg| msg["content"].as_str())
			.map(|raw| serde_json::from_str::<Value>(raw).unwrap()["content"].clone())
			.unwrap_or_else(|| panic!("missing tool result {call_id} in {request}"))
	};
	let model_denied = tool_payload(&model_requests[1], "material-1");
	assert_eq!(model_denied["status"], json!("rejected"), "{model_denied}");
	assert_eq!(
		model_denied["error"]["code"],
		json!("target_catalog_approval"),
		"{model_denied}"
	);
	assert_eq!(
		model_denied["error"]["may_have_run"],
		json!(false),
		"{model_denied}"
	);
	assert_eq!(
		model_denied["error"]["same_call"],
		json!("fails_again"),
		"{model_denied}"
	);

	let model_nondelivered_recovered = tool_payload(&model_requests[2], "material-2");
	assert_eq!(
		model_nondelivered_recovered["status"],
		json!("done"),
		"{model_nondelivered_recovered}"
	);

	let model_uncertain = tool_payload(&model_requests[3], "material-3");
	assert_eq!(
		model_uncertain["status"],
		json!("uncertain"),
		"{model_uncertain}"
	);
	assert_eq!(
		model_uncertain["error"]["code"],
		json!("admission_unanswered"),
		"{model_uncertain}"
	);
	assert_eq!(
		model_uncertain["error"]["may_have_run"],
		json!(true),
		"{model_uncertain}"
	);
	assert_eq!(
		model_uncertain["error"]["same_call"],
		json!("unknown"),
		"{model_uncertain}"
	);

	let model_recovered = tool_payload(&model_requests[4], "material-4");
	assert_eq!(
		model_recovered["status"],
		json!("done"),
		"{model_recovered}"
	);

	let model_activate_lost = tool_payload(&model_requests[5], "material-5");
	assert_eq!(
		model_activate_lost["status"],
		json!("uncertain"),
		"{model_activate_lost}"
	);
	assert_eq!(
		model_activate_lost["error"]["code"],
		json!("delegation_unrecorded"),
		"{model_activate_lost}"
	);
	assert_eq!(
		model_activate_lost["error"]["may_have_run"],
		json!(true),
		"{model_activate_lost}"
	);
	assert_eq!(
		model_activate_lost["error"]["same_call"],
		json!("unknown"),
		"{model_activate_lost}"
	);
	assert_eq!(
		model_activate_lost["error"]["quotes"][0]["text"],
		json!(
			"the target Node admitted the task, and this Node could not confirm whether it activated it"
		),
		"{model_activate_lost}"
	);
	assert!(
		!model_activate_lost
			.to_string()
			.contains("did not activate it"),
		"lost activation reply must never claim Target C did not activate: {model_activate_lost}"
	);

	let history = json!(p.run().await.context);
	let result_events: Vec<Value> = history["history"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(|entry| entry["event"].get("result").cloned())
		.collect();
	assert_eq!(result_events.len(), 5, "{history}");
	assert_eq!(result_events[0], model_denied);
	assert_eq!(result_events[1], model_nondelivered_recovered);
	assert_eq!(result_events[2], model_uncertain);
	assert_eq!(result_events[3], model_recovered);
	assert_eq!(result_events[4], model_activate_lost);

	let journal = aidash_server::database::test_root(async |outside| {
		JournalSource::snapshot(&p.b.store, outside, &TEST_FIXTURE, run.id, run.id, None).await
	})
	.await
	.unwrap();
	let journal_payloads: Vec<Value> = journal
		.lines
		.iter()
		.filter_map(|line| line.result.clone())
		.collect();
	assert_eq!(journal_payloads, result_events);

	target_server.abort();
	let _ = target_server.stopped().await;
	cleanup(c, &cu, &cschema).await;
	p.close().await;
}

/// Another Tenant's Node reaches only a `node_event` trigger that names it
/// (#1013): an open trigger refuses it, as an unknown one does.
#[rstest::rstest]
#[tokio::test]
async fn another_tenants_node_wakes_only_a_trigger_that_names_it(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let (status, duty) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{thread}/duties"),
		json!({"title":"Partner events","mission":"Read what the partner sent.","agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let id = duty["id"].as_str().unwrap().to_owned();
	let mut triggers = vec![];
	for body in [
		json!({"kind":"node_event"}),
		json!({"kind":"node_event","from_node":node_of(&p.b)}),
	] {
		let (status, trigger) = request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/duties/{id}/triggers"),
			body,
		)
		.await;
		assert_eq!(status, 200, "{trigger}");
		triggers.push(trigger["id"].as_str().unwrap().to_owned());
	}
	// The receiver's Node sends as itself, as `duty_notify` does across Tenants.
	let sender = aidash_domain::federation::route::Sender {
		tenant: aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		node: Some(aidash_domain::nodes::NodeName::derived("acme")),
		subject: None,
	};
	let send = |trigger: String| {
		let f = p.b.clone();
		let sender = sender.clone();
		let target = node_of(&p.a);
		async move {
			f.request::<Value>(
				&sender,
				&target,
				reqwest::Method::POST,
				"/scoped/duty-events",
				Some(&json!({"trigger_id": trigger, "payload": {"note": "from the partner"}})),
			)
			.await
		}
	};
	assert!(send(triggers[0].clone()).await.is_err());
	let receipt = send(triggers[1].clone()).await.unwrap();
	assert!(receipt["event_id"].is_string(), "{receipt}");
	let (status, events) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/duties/{id}/events"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{events}");
	assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
	assert_eq!(events[0]["payload"]["from_node"], node_of(&p.b));
	p.close().await;
}

/// Across Tenants a hop through the Home needs both Federation tool lists to
/// name the tool (ADR 0139): with the default lists the Home serves neither
/// `discover` nor `delegate`, so nothing is handed on.
#[rstest::rstest]
#[tokio::test]
async fn a_hop_needs_both_lists_to_name_the_tool(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	let home = Home::new(p.b.clone(), p.run().await);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.discover_cards(outside, &Default::default()).await
		}))
		.await
		.is_err()
	);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"unlisted-hop-child",
				&NewTask {
					task_model: None,
					title: "Unlisted hop child".into(),
					description: "Not handed on".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	let refused =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.delegate_with_key(outside, "unlisted-hop", child.id, &node_of(&p.a), &agent)
				.await
		}))
		.await;
	assert!(refused.is_err(), "{refused:?}");
	assert!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.all(|run| run.task_id != child.id)
	);
	p.close().await;
}

/// A Remote Grant Run may hand a child back to its Home's own Node (#654).
#[rstest::rstest]
#[tokio::test]
async fn a_remote_grant_run_hands_its_child_back_to_its_homes_own_node(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};

	let p = scoped_pair;
	p.list_onward_tools().await;
	let run = p.run().await;
	let parent = run.context.binding_snapshot.as_deref().unwrap();
	let model = parent.inherited_model().unwrap();
	let home = Home::new(p.b.clone(), run);
	let child =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.create_task(
				outside,
				"scoped-child-create",
				&NewTask {
					task_model: None,
					title: "Scoped delegated child".into(),
					description: "Created under a remote run".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let agent = EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	};
	// The command already holds the parent's execution binding. It must back
	// out if the child is busy, leaving the same key available for a retry.
	assert!(child.task_model.is_none());
	let mut other = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::query_one(
		other.as_mut(),
		LockResource::Tasks,
		vec![LockKey::Uuid(child.id)],
		LockMode::Update,
		None,
		// orm-query-exception: hold the child row across the peer request.
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(child.id)))
			.to_owned(),
	)
	.await
	.unwrap();
	let address = common::default_node(&p.a.store, "acme").await;
	let command = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&address,
		"",
		"/federation/v0.1/scoped/execution/commands",
		json!({
			"grant_id": p.grant,
			"admission_id": p.admission,
			"operation": "delegate",
			"data": {
				"key": "scoped-child-delegate",
				"task_id": child.id,
				"node_id": address.to_string(),
				"agent": agent,
				"inherited_task_model": model
			}
		}),
	);
	let busy = tokio::time::timeout(std::time::Duration::from_secs(30), command).await;
	other.rollback().await.unwrap();
	let (status, body) = busy.expect("the Home must not wait for the child lock");
	assert_eq!(status, 503, "{body}");
	let unchanged = p.a.store.task(&TEST_FIXTURE, child.id).await.unwrap();
	assert_eq!(unchanged.status.as_str(), "OPEN");
	assert!(unchanged.task_model.is_none());

	// The second successful call is the durable replay of the first.
	for _ in 0..2 {
		let delegation = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				home.delegate_with_key(
					outside,
					"scoped-child-delegate",
					child.id,
					&node_of(&p.a),
					&agent,
				)
				.await
			},
		))
		.await
		.unwrap();
		assert_eq!(delegation.task_id, child.id);
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.filter(|run| run.task_id == child.id)
		.count(),
		1
	);
	let assigned = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, child.id).await
	})
	.await
	.unwrap();
	assert!(assigned.owner.is_some());
	assert_eq!(assigned.task_model, Some(model));
	p.close().await;
}

async fn install_flexible_agent_and_chosen_model(
	f: &Federation,
	app: &common::TestApplication,
	token: &str,
	extra_subjects: &[String],
) -> aidash_domain::TaskModel {
	let (status, mut model_entry) =
		request(app, token, "GET", "/api/registry/model/1.0.0", Value::Null).await;
	assert_eq!(status, 200, "{model_entry}");
	model_entry
		.as_object_mut()
		.unwrap()
		.remove("binding_normalization");
	model_entry["id"] = json!("chosen-model");

	let (status, mut agent_entry) = request(
		app,
		token,
		"GET",
		"/api/registry/research/1.0.0",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{agent_entry}");
	agent_entry
		.as_object_mut()
		.unwrap()
		.remove("binding_normalization");
	agent_entry["id"] = json!("flexible");
	agent_entry["config"]
		.as_object_mut()
		.unwrap()
		.remove("model");

	for entry in [model_entry, agent_entry] {
		let id = entry["id"].as_str().unwrap().to_owned();
		let (status, body) = request(app, token, "POST", "/api/registry", entry).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = request(
			app,
			token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({
				"node": aidash_domain::nodes::NodeName::derived("acme"),
				"entry": {"id": id, "version": "1.0.0"},
				"expected_revision": 0,
				"enabled": true
			}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}

	let admin = common::administrator_token(&f.store.pool).await;
	let (status, current) =
		request(app, &admin, "GET", "/api/authorization/acme", Value::Null).await;
	assert_eq!(status, 200, "{current}");
	let mut bundle = current["bundle"].clone();
	for subject in extra_subjects {
		bundle["subjects"][subject] = json!({
			"kind": "agent",
			"node": aidash_domain::nodes::NodeName::derived("acme")
		});
	}
	let (status, updated) = request(
		app,
		&admin,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision": current["revision"], "bundle": bundle}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
	aidash_domain::TaskModel {
		model: EntityRef {
			id: "chosen-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	}
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_local_delegate_preserves_concurrent_person_model_across_lock_and_replay(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::ExprTrait as _;

	let p = scoped_pair;
	p.list_onward_tools().await;
	let home_addr = common::default_node(&p.a.store, "acme").await;
	let chosen_model = install_flexible_agent_and_chosen_model(
		&p.a,
		&p.aa,
		&p.token,
		&[
			qualified_agent(&home_addr, "flexible", "1.0.0"),
			aidash_domain::agent_subject(p.a.config.deployment.as_str(), "flexible", "1.0.0"),
		],
	)
	.await;
	let run = p.run().await;
	let inherited_model = run
		.context
		.binding_snapshot
		.as_deref()
		.unwrap()
		.inherited_model()
		.unwrap();
	assert_ne!(chosen_model, inherited_model);
	let home = Home::new(p.b.clone(), run);
	let child = home
		.create_task(
			"local-model-race-create",
			&NewTask {
				task_model: None,
				title: "Local model race child".into(),
				description: "Preserve concurrent person model selection".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
		.unwrap();
	let flexible = EntityRef {
		id: "flexible".into(),
		version: "1.0.0".into(),
	};

	// Connection 2 locks the OPEN child and writes the person's chosen model
	// uncommitted, so Connection 1's unlocked read still sees None and its late
	// NOWAIT lock returns 503 without consuming the idempotency key.
	let mut person_tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let chosen_value = serde_json::to_value(&chosen_model).unwrap();
	lock_order::execute_update_for_mode(
		person_tx.as_mut(),
		LockResource::Tasks,
		vec![LockKey::Uuid(child.id)],
		LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("task_model"), Expr::value(chosen_value))
				.and_where(Expr::col("id").eq(Expr::value(child.id)))
				.and_where(Expr::col("status").eq(Expr::value("OPEN")));
		},
	)
	.await
	.unwrap();

	let delegate_body = json!({
		"grant_id": p.grant,
		"admission_id": p.admission,
		"operation": "delegate",
		"data": {
			"key": "local-model-race-delegate",
			"task_id": child.id,
			"node_id": home_addr.to_string(),
			"agent": flexible,
			"inherited_task_model": inherited_model
		}
	});
	let (status, busy) = tokio::time::timeout(
		std::time::Duration::from_secs(30),
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&home_addr,
			"",
			"/federation/v0.1/scoped/execution/commands",
			delegate_body.clone(),
		),
	)
	.await
	.expect("scoped local delegate must not wait on busy child");
	assert_eq!(status, 503, "{busy}");

	// Commit the person's chosen model, then execute and replay with the same key.
	person_tx.commit().await.unwrap();
	for _ in 0..2 {
		let (status, delegated) = common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&home_addr,
			"",
			"/federation/v0.1/scoped/execution/commands",
			delegate_body.clone(),
		)
		.await;
		assert_eq!(status, 200, "{delegated}");
		assert_eq!(delegated["task_id"], child.id.to_string());
	}

	let assigned = p.a.store.task(&TEST_FIXTURE, child.id).await.unwrap();
	assert_eq!(assigned.status.as_str(), "RUNNING");
	assert_eq!(assigned.task_model, Some(chosen_model.clone()));
	let child_runs: Vec<_> =
		p.a.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_iter()
			.filter(|r| r.task_id == child.id)
			.collect();
	assert_eq!(child_runs.len(), 1);
	assert_eq!(
		child_runs[0]
			.context
			.binding_snapshot
			.as_deref()
			.unwrap()
			.task_model,
		Some(chosen_model)
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_onward_delegate_preserves_concurrent_person_model_across_lease_boundary(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::ExprTrait as _;

	let mut p = scoped_pair;
	p.list_onward_tools().await;
	let home_addr = common::default_node(&p.a.store, "acme").await;
	let receiver_addr = common::default_node(&p.b.store, "acme").await;
	let chosen_model = install_flexible_agent_and_chosen_model(
		&p.a,
		&p.aa,
		&p.token,
		&[
			qualified_agent(&home_addr, "flexible", "1.0.0"),
			aidash_domain::agent_subject(&node_of(&p.b), "flexible", "1.0.0"),
		],
	)
	.await;
	let _ = install_flexible_agent_and_chosen_model(
		&p.b,
		&p.ba,
		&p.receiver_token,
		&[
			qualified_agent(&receiver_addr, "flexible", "1.0.0"),
			aidash_domain::agent_subject(p.b.config.deployment.as_str(), "flexible", "1.0.0"),
		],
	)
	.await;

	let run = p.run().await;
	let inherited_model = run
		.context
		.binding_snapshot
		.as_deref()
		.unwrap()
		.inherited_model()
		.unwrap();
	assert_ne!(chosen_model, inherited_model);
	let home = Home::new(p.b.clone(), run);
	let child = home
		.create_task(
			"onward-model-race-create",
			&NewTask {
				task_model: None,
				title: "Onward model race child".into(),
				description: "Preserve concurrent person model across onward lease".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(p.task),
			},
		)
		.await
		.unwrap();

	// Pause the first onward /inspect on Node B so Connection 2 commits the
	// person's chosen model strictly between the unlocked read and locked_task.
	let receiver = p.servers.pop().unwrap();
	receiver.shutdown().await;
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let router = aidash_server::routes()
		.into_server()
		.with_di_context(p.ba.context.clone())
		.with_middleware(PauseFirstInspection {
			entered: entered.clone(),
			release: release.clone(),
			first: AtomicBool::new(true),
		});
	let endpoint = reqwest::Url::parse(&p.b.config.endpoint).unwrap();
	let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
		.await
		.unwrap();
	p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
		Arc::new(listener),
		Arc::new(router),
		Some(p.ba.context.clone()),
	));
	let flexible = EntityRef {
		id: "flexible".into(),
		version: "1.0.0".into(),
	};
	let onward_body = json!({
		"grant_id": p.grant,
		"admission_id": p.admission,
		"operation": "delegate",
		"data": {
			"key": "onward-model-race-delegate",
			"task_id": child.id,
			"node_id": receiver_addr.to_string(),
			"agent": flexible,
			"inherited_task_model": inherited_model
		}
	});

	let ((status, delegated), ()) = tokio::join!(
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&home_addr,
			"",
			"/federation/v0.1/scoped/execution/commands",
			onward_body.clone(),
		),
		async {
			tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
				.await
				.expect("onward preparation must reach /inspect barrier");
			let mut person_tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			let chosen_value = serde_json::to_value(&chosen_model).unwrap();
			lock_order::execute_update_for_mode(
				person_tx.as_mut(),
				LockResource::Tasks,
				vec![LockKey::Uuid(child.id)],
				LockMode::Update,
				true,
				|update| {
					update
						.value_expr(Alias::new("task_model"), Expr::value(chosen_value))
						.and_where(Expr::col("id").eq(Expr::value(child.id)))
						.and_where(Expr::col("status").eq(Expr::value("OPEN")));
				},
			)
			.await
			.unwrap();
			person_tx.commit().await.unwrap();
			release.notify_one();
		}
	);
	assert_eq!(status, 200, "{delegated}");
	assert_eq!(delegated["task_id"], child.id.to_string());

	// Same-key replay must return 200 without altering Home Task or admitted Run.
	let (replay_status, replay_body) = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&home_addr,
		"",
		"/federation/v0.1/scoped/execution/commands",
		onward_body,
	)
	.await;
	assert_eq!(replay_status, 200, "{replay_body}");
	assert_eq!(replay_body["task_id"], child.id.to_string());

	let home_task = p.a.store.task(&TEST_FIXTURE, child.id).await.unwrap();
	assert_eq!(home_task.task_model, Some(chosen_model.clone()));
	let admitted_runs: Vec<_> =
		p.b.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_iter()
			.filter(|r| r.task_id == child.id)
			.collect();
	assert_eq!(admitted_runs.len(), 1);
	assert_eq!(
		admitted_runs[0]
			.context
			.binding_snapshot
			.as_deref()
			.unwrap()
			.task_model,
		Some(chosen_model)
	);
	p.close().await;
}

#[rstest::rstest]
#[case("source_policy")]
#[case("receiver_policy")]
#[case("grant_revocation")]
#[case("source_credential")]
#[case("receiver_mapping")]
#[case("task_revision")]
#[case("disabled_agent")]
#[case("definition_substitution")]
#[tokio::test]
async fn a_changed_execution_boundary_stops_before_inference(
	#[case] fault: &str,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "THINKING");
	match fault {
		"source_policy" | "receiver_policy" => {
			let (f, app, mut bundle) = if fault == "source_policy" {
				(&p.a, &p.aa, p.source_policy.clone())
			} else {
				(&p.b, &p.ba, p.receiver_policy.clone())
			};
			let revision = live_revision(f).await;
			bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-model","effect":"deny","subjects":{"any":true},"actions":["model.infer"],"resources":{"kinds":["model"]}}));
			assert_eq!(
				request(
					app,
					&common::administrator_token(&f.store.pool).await,
					"POST",
					"/api/authorization/acme",
					json!({"expected_revision":revision,"bundle":bundle})
				)
				.await
				.0,
				200
			);
		}
		"grant_revocation" => {
			assert_eq!(
				request(
					&p.aa,
					&p.token,
					"POST",
					&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
					json!({})
				)
				.await
				.0,
				200
			);
		}
		"source_credential" => {
			let id: Uuid = {
				let query_bind_1 = p.grant;
				sqlx::query_scalar(
					&Query::select()
						.column(Alias::new("credential_id"))
						.from(Alias::new("authorization_remote_grants"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(p.a.store.pool.fixture_driver())
				.await
			}
			.unwrap();
			// Revoking a Tenant's credential is a member's act through a Mapping or
			// the host's through the service; the credential is the host's here (#484).
			aidash_server::database::test_root(async |outside| {
				aidash_server::authorization::Authorization {
					pool: p.a.store.pool.clone(),
				}
				.revoke_credential(outside, "acme", id)
				.await
			})
			.await
			.unwrap();
		}
		"receiver_mapping" => {
			let id: Uuid = {
				let query_bind_1 = node_of(&p.a);
				sqlx::query_scalar(
					&Query::select()
						.column(Alias::new("credential_id"))
						.from(Alias::new("authorization_peer_mappings"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(source_node=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(p.b.store.pool.fixture_driver())
				.await
			}
			.unwrap();
			assert_eq!(common::set_peer_mapping(&p.b, "acme", "alice",json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.a),"source_subject":"alice","credential_id":id,"enabled":false,"expected_revision":1})).await.0,200);
		}
		"task_revision" => {
			{
				let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
				aidash_server::database::lock_order::execute_update_for_mode(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::Tasks,
					vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value_expr(Alias::new("revision"), Expr::cust("revision+1"))
							.and_where(Expr::col("id").eq(Expr::value(p.task)));
					},
				)
				.await
				.unwrap();
				tx.commit().await
			}
			.unwrap();
		}
		"disabled_agent" => {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					aidash_server::authorization::Authorization {
						pool: p.b.store.pool.clone(),
					}
					.set_catalog(
						outside,
						"acme",
						&aidash_domain::nodes::NodeName::derived("acme"),
						&aidash_server::registry::EntityRef {
							id: "research".into(),
							version: "1.0.0".into(),
						},
						1,
						false,
						"deployment_administrator",
					)
					.await
				},
			))
			.await
			.unwrap();
		}
		"definition_substitution" => {
			{
				let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
				aidash_server::database::lock_order::execute_update_for_mode(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(
						p.admission,
					)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value_expr(Alias::new("agent_version"), Expr::cust("'9.9.9'"))
							.and_where(Expr::col("id").eq(Expr::value(p.admission)));
					},
				)
				.await
				.unwrap();
				tx.commit().await
			}
			.unwrap();
		}
		_ => panic!("unknown fault"),
	}
	p.step().await;
	let run = p.run().await;
	assert_eq!(
		run.control.as_str(),
		"PAUSED",
		"{fault}: {} {:?}",
		run.phase().as_str(),
		run.causes
	);
	assert!(p.requests.lock().await.is_empty());
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	assert!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.is_empty()
	);
	p.close().await;
}

/// Ends the grant's lifetime in the past on both Nodes, as if it had been
/// prepared with a short one: the receiver pins the Description the Home
/// described, `expires_at` included, and compares every later description
/// with it, so moving only the Home's column would fail for that reason.
async fn lapse_grant(p: &Pair) {
	const LAPSED: &str = "2000-01-01T00:00:00Z";
	sqlx::query(
		"UPDATE authorization_remote_grants SET expires_at = $2::timestamptz WHERE id = $1",
	)
	.bind(p.grant)
	.bind(LAPSED)
	.execute(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	let pinned = sqlx::query(
		"UPDATE authorization_remote_admissions SET description = jsonb_set(description, '{expires_at}', to_jsonb($2::text)) WHERE grant_id = $1",
	)
	.bind(p.grant)
	.bind(LAPSED)
	.execute(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(pinned.rows_affected(), 1);
}

/// Round 3 Q5 of the agent activation grilling (#1013): a Remote Grant lives
/// while its Task is open, however long the Run's Stint sleeps, and ends with
/// the Task. Its lifetime bounds only the admission.
#[rstest::rstest]
#[tokio::test]
async fn a_sleeping_remote_run_keeps_its_grant_past_its_lifetime_until_its_task_ends(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "THINKING");
	// The Run sleeps past its grant's lifetime, as it would on a three-day approval.
	lapse_grant(&p).await;
	// The Home's requester still reaches it, and the receiver takes the input.
	let messages = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let sent = request(
		&p.aa,
		&p.token,
		"POST",
		&messages,
		json!({"id":Uuid::new_v4(),"content":"Still there after the weekend?"}),
	)
	.await;
	assert_eq!(sent.0, 200, "{}", sent.1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.run_inputs(outside, &TEST_FIXTURE, p.admission)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);
	let (status, states) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{states}");
	assert_eq!(states.as_array().unwrap().len(), 1, "{states}");
	// Its next boundary describes the grant afresh and goes on.
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
	assert!(!p.requests.lock().await.is_empty());
	// Once the Task has ended, the grant has too. The receiver took the message
	// above; its fence would otherwise hold the Task open until the Run answers.
	sqlx::query("UPDATE remote_run_message_fences SET consumed = true WHERE task_id = $1")
		.bind(p.task)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("status"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(p.task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let ended = request(
		&p.aa,
		&p.token,
		"POST",
		&messages,
		json!({"id":Uuid::new_v4(),"content":"After the end"}),
	)
	.await;
	assert_ne!(ended.0, 200, "{}", ended.1);
	p.close().await;
}

/// Rewrites the built-in Memory both Nodes pinned for the grant, as if another release had
/// admitted it: the Home's grant, and the receiver's admission and Run. The Home keys its
/// receiver evidence by the saved grant, so nothing it cached answers for these bytes and its
/// next describe inspects the receiver again, as it does once that evidence has expired.
async fn repin_builtin_memory(p: &Pair, change: impl Fn(&mut Value)) {
	use aidash_domain::registry::{
		bindings::memory_defaults::{MEMORY_ID, VERSION, definition},
		rules::digest,
	};
	let mut memory = json!(definition(MEMORY_ID, VERSION).unwrap().unwrap());
	change(&mut memory["config"]);
	let pinned = json!(digest(&memory));
	let repin = |saved: &mut Value, reference: &str, content: &str| {
		let mut found = 0;
		for entry in saved.as_array_mut().unwrap() {
			if entry[reference]["id"] == MEMORY_ID {
				entry[content] = memory.clone();
				entry["digest"] = pinned.clone();
				found += 1;
			}
		}
		assert_eq!(found, 1, "a remote Run pins the built-in Memory");
	};
	let snapshot = |saved: &mut Value| {
		repin(&mut saved["definitions"], "identity", "definition");
		repin(&mut saved["bindings"], "identity", "definition");
	};
	let inspection = |saved: &mut Value| {
		snapshot(&mut saved["binding_snapshot"]);
		repin(&mut saved["definitions"], "entry", "metadata");
	};

	let home = p.a.store.pool.fixture_driver();
	let mut saved: Value =
		sqlx::query_scalar("SELECT inspection FROM authorization_remote_grants WHERE id = $1")
			.bind(p.grant)
			.fetch_one(home)
			.await
			.unwrap();
	inspection(&mut saved);
	sqlx::query("UPDATE authorization_remote_grants SET inspection = $2 WHERE id = $1")
		.bind(p.grant)
		.bind(saved)
		.execute(home)
		.await
		.unwrap();

	let receiver = p.b.store.pool.fixture_driver();
	let mut saved: Value = sqlx::query_scalar(
		"SELECT description FROM authorization_remote_admissions WHERE grant_id = $1",
	)
	.bind(p.grant)
	.fetch_one(receiver)
	.await
	.unwrap();
	inspection(&mut saved["inspection"]);
	sqlx::query("UPDATE authorization_remote_admissions SET description = $2 WHERE grant_id = $1")
		.bind(p.grant)
		.bind(saved)
		.execute(receiver)
		.await
		.unwrap();
	let mut saved: Value = sqlx::query_scalar("SELECT context FROM task_executions WHERE id = $1")
		.bind(p.admission)
		.fetch_one(receiver)
		.await
		.unwrap();
	snapshot(&mut saved["binding_snapshot"]);
	{
		let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				p.admission,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("context"), saved)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(p.admission)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
}

/// A Remote Run admitted before the built-in Memory changed under its version goes on after
/// the Home has to inspect the receiver again: from the Home's describe to the worker's lease,
/// both Nodes compare its own canonical bytes. Altered bytes are refused (#2135, ADR 0202).
#[rstest::rstest]
#[tokio::test]
async fn a_remote_run_of_an_earlier_release_continues_after_the_home_inspects_again(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	repin_builtin_memory(&p, |config| {
		config["context_source"]["query"] = json!("task-inputs@1");
	})
	.await;
	let (status, body) = describe_from_receiver(&p).await;
	assert_eq!(status, 200, "{body}");
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "THINKING", "{:?}", run.causes);
	p.step().await;
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
	let answered = p.requests.lock().await.len();
	assert_ne!(answered, 0, "the retained Run reaches inference");

	repin_builtin_memory(&p, |config| {
		config["context_source"]["query"] = json!("task-inputs@1");
		config["policy"]["bounds"]["max_units"] = json!(63);
	})
	.await;
	let (status, body) = describe_from_receiver(&p).await;
	assert_eq!(status, 403, "{body}");
	step_until_paused(&p).await;
	assert_eq!(p.requests.lock().await.len(), answered);
	p.close().await;
}

impl Pair {
	/// The receiver's Run is paused on its only call, `task_delegate`, because
	/// the Home's Federation Tool Request lacks it, so the Home's people are
	/// asked (ADR 0139). Answers the call's key.
	async fn pause_receiver_on_home_ask(&self) -> String {
		use aidash_domain::federation::tool_lists::{Lacking, ToolAsk};
		use aidash_domain::provider::{ModelResponse, ToolCall};
		use aidash_domain::run_state::{
			PausedCall, RecoveryState, RunState, ToolCallState, encode,
		};
		let key = self.declined_key();
		let state = RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: vec![ToolCall {
					id: "call-0".into(),
					name: "task_delegate".into(),
					arguments: json!({"task_id": Uuid::nil()}),
				}],
				..Default::default()
			},
			response_epoch: DECLINE_EPOCH,
			..Default::default()
		}));
		let recovery = RecoveryState {
			paused_call: Some(PausedCall {
				key: key.clone(),
				index: 0,
				replay_safe: true,
				tool: "task_delegate".into(),
				tool_call: None,
				kind: aidash_domain::tool::RefusalKind::OtherNode,
				ask: Some(ToolAsk {
					key: "task_delegate".into(),
					lacking: Lacking {
						home: true,
						receiver: false,
					},
				}),
			}),
			..Default::default()
		};
		let phase = serde_json::to_value(state.phase()).unwrap();
		let encoded = encode(&state, &recovery).unwrap();
		let phase_value = phase.as_str().unwrap().to_owned();
		let mut tx = self.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		sqlx::query("DELETE FROM run_leases WHERE run_id = $1")
			.bind(self.admission)
			.execute(self.b.store.pool.fixture_driver())
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				self.admission,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("pending"), encoded)
					.value(Alias::new("phase"), phase_value)
					.value(Alias::new("control"), "PAUSED")
					.value(Alias::new("control_source"), "system")
					.value_expr(Alias::new("lease_owner"), Expr::value(Option::<Uuid>::None))
					.value_expr(
						Alias::new("causes"),
						Expr::cust("jsonb_set(causes, '{current_wait}', jsonb_build_object('kind', 'person', 'detail', 'task_delegate: the other Node refused'), true)"),
					)
					.and_where(Expr::col("id").eq(Expr::value(self.admission)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		key
	}
}

/// One liveness rule on the Home (#1013 review): a started grant that sleeps on
/// a tool ask past its lifetime, its renewal missed, still lets the Home's
/// people see the ask and answer it.
#[rstest::rstest]
#[tokio::test]
async fn the_home_answers_the_tool_ask_of_a_run_that_slept_past_its_grants_lifetime(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let call = p.pause_receiver_on_home_ask().await;
	lapse_grant(&p).await;
	let node = common::default_node(&p.a.store, "acme").await.node;
	let receiver = node_of(&p.b).replace(':', "%3A").replace('/', "%2F");
	let asks = format!("/api/tenants/acme/nodes/{node}/registrations/{receiver}/tool-asks");
	let administrator = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let (status, listed) = administrator.send("GET", &asks, Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	let ask = listed["asks"]
		.as_array()
		.unwrap()
		.iter()
		.find(|ask| ask["side"] == "home")
		.unwrap_or_else(|| panic!("the Home lists its ask: {listed}"));
	assert_eq!(ask["id"], json!(p.grant), "{listed}");
	assert_eq!(ask["call"], json!(call), "{listed}");
	assert_eq!(ask["key"], "task_delegate", "{listed}");
	let audited = "SELECT count(*) FROM authorization_decisions WHERE tenant = 'acme' \
		 AND action = 'node.federation_tools.manage' AND (decision->>'allowed')::boolean";
	let before: i64 = sqlx::query_scalar(audited)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, answered) = administrator
		.send(
			"POST",
			&format!("{asks}/{}/answer", p.grant),
			json!({"choice": "run_only", "key": "task_delegate", "call": call}),
		)
		.await;
	assert_eq!(status, 200, "{answered}");
	assert_eq!(answered["resumed"], true, "{answered}");
	let after: i64 = sqlx::query_scalar(audited)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(after - before, 1, "one answer leaves one audit record");
	let additions: Value = sqlx::query_scalar(
		"SELECT tool_request_additions FROM authorization_remote_grants WHERE id = $1",
	)
	.bind(p.grant)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		additions.to_string().contains("task_delegate"),
		"{additions}"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_tool_asks_find_a_waiting_run_beyond_the_first_25_live_grants(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let call = p.pause_receiver_on_home_ask().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let db = p.a.store.pool.fixture_driver();
	let mut grants = vec![p.grant];
	let receiver = node_of(&p.b);
	for index in 0..25 {
		let (status, created) = request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/threads/{}/tasks", task.thread_id),
			json!({"title": format!("Other remote task {index}"), "description": "Unrelated work","parent_id":task.id}),
		)
		.await;
		assert_eq!(status, 200, "{created}");
		let task_id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
		// Sort these before the waiting Run's v4 grant when their expiry ties.
		let grant = Uuid::from_u128(index + 1);
		grants.push(grant);
		let path = format!("/api/tasks/{task_id}/remote-grants");
		let (status, prepared) = request(
			&p.aa, &p.token, "POST", &path,
			json!({"id":grant,"node_id":receiver,"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300,"semantic":{"mode":"disabled"}}),
		)
		.await;
		assert_eq!(status, 200, "{prepared}");
		let (status, activated) = request(
			&p.aa,
			&p.token,
			"POST",
			&format!("{path}/{grant}/activate"),
			json!({}),
		)
		.await;
		assert_eq!(status, 200, "{activated}");
		// Record the receiver's claim without stepping its Run into model work.
		let binding = Query::select()
			.expr(Expr::constant_true())
			.from(Alias::new("authorization_remote_execution"))
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.and_where(Expr::col("activated_at").is_not_null())
			.to_owned();
		let owner = task
			.owner
			.as_deref()
			.expect("the receiver owns the original Task")
			.to_owned();
		let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let claim = aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(task_id)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("owner"), owner)
					.value(Alias::new("status"), "CLAIMED")
					.and_where(Expr::col("id").eq(Expr::value(task_id)))
					.and_where(Expr::exists(binding));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(claim, 1, "{activated}");
	}
	sqlx::query(
		&Query::update()
			.table(Alias::new("authorization_remote_grants"))
			.value(
				Alias::new("expires_at"),
				chrono::Utc::now() + chrono::Duration::hours(1),
			)
			.and_where(Expr::col("id").is_in(grants.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	let node = common::default_node(&p.a.store, "acme").await.node;
	let receiver = receiver.replace(':', "%3A").replace('/', "%2F");
	let asks = format!("/api/tenants/acme/nodes/{node}/registrations/{receiver}/tool-asks");
	let administrator = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let (status, listed) = administrator.send("GET", &asks, Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed["asks"], json!([]), "{listed}");
	let cursor = listed["next_cursor"]
		.as_str()
		.expect("another candidate page");
	let cursor = percent_encoding::utf8_percent_encode(cursor, percent_encoding::NON_ALPHANUMERIC);
	let (status, listed) = administrator
		.send("GET", &format!("{asks}?cursor={cursor}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed.get("next_cursor"), None, "{listed}");
	let home: Vec<_> = listed["asks"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|ask| ask["side"] == "home")
		.collect();
	assert_eq!(home.len(), 1, "{listed}");
	assert_eq!(home[0]["id"], json!(p.grant), "{listed}");
	assert_eq!(home[0]["call"], json!(call), "{listed}");
	assert_eq!(home[0]["task_title"], json!(task.title), "{listed}");
	let (status, invalid) = administrator
		.send("GET", &format!("{asks}?cursor=invalid"), Value::Null)
		.await;
	assert_eq!(status, 400, "{invalid}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_tool_asks_resume_only_the_matching_system_pause(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	let call = p.pause_receiver_on_home_ask().await;
	let receiver = common::default_node(&p.b.store, "acme").await;
	let path = format!(
		"/federation/v0.1/scoped/execution/admissions/{}/control",
		p.admission
	);
	let resume = |call, key| {
		common::peer_request(
			&p.ba,
			(&p.a, "acme"),
			&receiver,
			"",
			&path,
			json!({"grant_id": p.grant, "action": "resume", "tool_ask": {"call": call, "key": key}}),
		)
	};
	let revision = p.run().await.control_revision;
	for target in [
		("stale-call", "task_delegate"),
		(call.as_str(), "stale-tool"),
	] {
		let (status, body) = resume(target.0, target.1).await;
		assert_eq!(status, 409, "{body}");
		assert_eq!(p.run().await.control_revision, revision);
	}
	let (status, body) = resume(&call, "task_delegate").await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(p.run().await.control, aidash_domain::RunControl::Active);

	p.pause_receiver_on_call().await;
	let revision = p.run().await.control_revision;
	let (status, body) = resume(&call, "task_delegate").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(p.run().await.control_revision, revision);

	let overwritten_call = p.pause_receiver_on_home_ask().await;
	let (status, body) = common::peer_request(
		&p.ba,
		(&p.a, "acme"),
		&receiver,
		"",
		&path,
		json!({"grant_id": p.grant, "action": "pause"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let paused = p.run().await;
	let (status, body) = resume(&overwritten_call, "task_delegate").await;
	assert_eq!(status, 409, "{body}");
	let after = p.run().await;
	assert_eq!(after.control, aidash_domain::RunControl::Paused);
	assert_eq!(after.control_source, aidash_domain::ControlSource::Tenant);
	assert_eq!(after.control_revision, paused.control_revision);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_control_revalidates_the_grants_disabled_identity(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	let browser = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let credential = Uuid::parse_str(&browser.credential).unwrap();
	let db = p.a.store.pool.fixture_driver();
	// Give the fixture grant the dashboard credential of the same Home subject.
	sqlx::query(
		&Query::update()
			.table(Alias::new("authorization_remote_grants"))
			.value(Alias::new("credential_id"), credential)
			.and_where(Expr::col("id").eq(Expr::value(p.grant)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	let receiver = common::default_node(&p.b.store, "acme").await;
	let path = format!(
		"/federation/v0.1/scoped/execution/admissions/{}/control",
		p.admission
	);
	let resume = |input| common::peer_request(&p.ba, (&p.a, "acme"), &receiver, "", &path, input);
	let call = p.pause_receiver_on_home_ask().await;
	let input = json!({"grant_id": p.grant, "action": "resume", "tool_ask": {"call": call, "key": "task_delegate"}});
	let (status, body) = resume(input.clone()).await;
	assert_eq!(status, 200, "{body}");
	p.pause_receiver_on_home_ask().await;
	let paused = p.run().await;
	let identity = Query::select()
		.column(Alias::new("identity_id"))
		.from(Alias::new("dashboard_mappings"))
		.and_where(Expr::col("credential_id").eq(Expr::value(credential)))
		.to_owned();
	let result = sqlx::query(
		&Query::update()
			.table(Alias::new("dashboard_identities"))
			.value_expr(Alias::new("disabled_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").in_subquery(identity))
			.to_string(PostgresQueryBuilder),
	)
	.execute(db)
	.await
	.unwrap();
	assert_eq!(result.rows_affected(), 1);
	for input in [input, json!({"grant_id": p.grant, "action": "resume"})] {
		let (status, body) = resume(input).await;
		assert_eq!(status, 403, "{body}");
		let after = p.run().await;
		assert_eq!(after.control, aidash_domain::RunControl::Paused);
		assert_eq!(after.control_revision, paused.control_revision);
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_control_keeps_the_receivers_safety_stop(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	let call = p.pause_receiver_on_home_ask().await;
	let revision = p.run().await.control_revision;
	let token = format!(
		"Bearer {}",
		common::administrator_token(&p.b.store.pool).await
	);
	let operation = Uuid::new_v4().to_string();
	let stop = common::http_response(
		&p.ba,
		"POST",
		&format!("/api/executions/{}/management", p.admission),
		&[("authorization", &token), ("content-type", "application/json"), ("idempotency-key", &operation)],
		&serde_json::to_vec(&json!({"tenant":"acme","action":"pause","expected_control_revision":revision,"reason":"stop the receiver"})).unwrap(),
	)
	.await;
	assert_eq!(stop.status_code(), 200, "{:?}", stop.body());
	let stopped = p.run().await;
	assert_eq!(
		stopped.control_source,
		aidash_domain::ControlSource::DeploymentAdministrator
	);
	// The receiving Tenant's own Pause is weaker. If it replaced the control
	// source, the Home's Resume below would start the Run again.
	let weaker =
		p.b.store
			.control(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				p.admission,
				aidash_domain::RunControlAction::Pause,
			)
			.await;
	assert!(
		matches!(weaker, Err(aidash_server::Error::Conflict(_))),
		"{weaker:?}"
	);
	let receiver = common::default_node(&p.b.store, "acme").await;
	let prefix = format!(
		"/federation/v0.1/scoped/execution/admissions/{}",
		p.admission
	);
	let control = format!("{prefix}/control");
	let declines = format!("{prefix}/declined-calls");
	for (path, input) in [
		(&control, json!({"grant_id": p.grant, "action": "resume"})),
		(
			&control,
			json!({"grant_id": p.grant, "action": "resume", "tool_ask": {"call": call, "key": "task_delegate"}}),
		),
		(&control, json!({"grant_id": p.grant, "action": "pause"})),
		(&declines, json!({"grant_id": p.grant, "call": call})),
	] {
		let (status, body) =
			common::peer_request(&p.ba, (&p.a, "acme"), &receiver, "", path, input).await;
		assert_eq!(status, 409, "{body}");
		let after = p.run().await;
		assert_eq!(after.control, aidash_domain::RunControl::Paused);
		assert_eq!(after.control_source, stopped.control_source);
		assert_eq!(after.control_revision, stopped.control_revision);
	}
	p.close().await;
}

/// The hourly renewal (ADR 0109 amendment of 2026-11-17) uses the Home's one
/// liveness rule (#1013 review): a grant whose activation the Home never
/// recorded is not renewed, though its Run is bound and its Task claimed. Once
/// the activation is recorded, the same grant is.
#[rstest::rstest]
#[tokio::test]
async fn the_renewal_extends_only_a_grant_whose_activation_was_recorded(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let home = p.a.store.pool.fixture_driver();
	// Ten minutes left, inside the renewal window.
	sqlx::query(
		"UPDATE authorization_remote_grants SET expires_at = clock_timestamp() + interval '10 minutes' WHERE id = $1",
	)
	.bind(p.grant)
	.execute(home)
	.await
	.unwrap();
	let unrecorded = sqlx::query(
		"UPDATE authorization_remote_execution SET activated_at = NULL WHERE grant_id = $1",
	)
	.bind(p.grant)
	.execute(home)
	.await
	.unwrap();
	assert_eq!(unrecorded.rows_affected(), 1);
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("status"), "CLAIMED")
				.and_where(Expr::col("id").eq(Expr::value(p.task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let expiry = async || -> chrono::DateTime<chrono::Utc> {
		sqlx::query_scalar("SELECT expires_at FROM authorization_remote_grants WHERE id = $1")
			.bind(p.grant)
			.fetch_one(home)
			.await
			.unwrap()
	};
	let before = expiry().await;
	let pass = aidash_server::database::test_root(async |outside| {
		aidash_server::apps::identity::services::remote_renewal::sweep(outside, &p.a).await
	})
	.await
	.unwrap();
	assert_eq!(pass.renewed, 0, "{pass:?}");
	assert_eq!(expiry().await, before);
	sqlx::query(
		"UPDATE authorization_remote_execution SET activated_at = clock_timestamp() WHERE grant_id = $1",
	)
	.bind(p.grant)
	.execute(home)
	.await
	.unwrap();
	let pass = aidash_server::database::test_root(async |outside| {
		aidash_server::apps::identity::services::remote_renewal::sweep(outside, &p.a).await
	})
	.await
	.unwrap();
	assert_eq!(pass.renewed, 1, "{pass:?}");
	assert!(
		expiry().await > before + chrono::Duration::minutes(30),
		"renewed by another hour"
	);
	p.close().await;
}

/// A started grant lives past its lifetime while its Task is open (#1013), so
/// the Viewer's requests about its Run re-evaluate the grant's whole chain
/// first: once the requester may no longer delegate across Nodes, a sleeping
/// Run's Working Area is out of their reach (#1013 review).
#[rstest::rstest]
#[tokio::test]
async fn a_broken_chain_refuses_the_viewer_of_a_sleeping_remote_run(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	lapse_grant(&p).await;
	let inspect = format!("/api/executions/{}/remote-preview", p.admission);
	let (status, inspection) = request(&p.aa, &p.token, "GET", &inspect, json!(null)).await;
	assert_eq!(status, 200, "the chain holds: {inspection}");
	let authorization = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"alice-stays-home","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["federation.execute"],"resources":{"kinds":["node"]}
	}));
	common::replace_policy(&p.a.store, "acme", bundle).await;
	let (status, body) = request(&p.aa, &p.token, "GET", &inspect, json!(null)).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/executions/{}/preview-tickets", p.admission),
		json!({"kind": "live", "live_preview_id": Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_remote_working_area_citation_reports_the_retired_format(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	lapse_grant(&p).await;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let cite = async || {
		request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/threads/{thread}/channel-messages"),
			json!({
				"content": "See the draft",
				"idempotency_key": Uuid::new_v4(),
				"file_versions": [{"area_id": Uuid::new_v4(), "file_id": Uuid::new_v4(), "run_id": p.admission}],
			}),
		)
		.await
	};
	let (status, body) = cite().await;
	assert_eq!(status, 400, "{body}");
	assert_eq!(
		body["error"],
		"Working Area file citations are retired; use attachments or Drive links"
	);
	let authorization = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"alice-stays-home","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["federation.execute"],"resources":{"kinds":["node"]}
	}));
	common::replace_policy(&p.a.store, "acme", bundle).await;
	let (status, body) = cite().await;
	assert_eq!(status, 400, "{body}");
	assert_eq!(
		body["error"],
		"Working Area file citations are retired; use attachments or Drive links"
	);
	p.close().await;
}

/// A receiving Node's deny on the trusted `source_thread_id` of a Home Thread
/// (once `source_workspace_id`; identity 0111 rewrites stored policies) refuses
/// a remote Run's tool on that Thread, and only there.
#[rstest::rstest]
#[case::that_thread(true)]
#[case::another_thread(false)]
#[tokio::test]
async fn a_receivers_deny_on_the_source_thread_refuses_a_remote_runs_tool(
	#[case] that_thread: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let home_thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let thread = if that_thread {
		home_thread
	} else {
		Uuid::new_v4()
	};
	let mut policy = p.receiver_policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"no-tools-for-that-thread","effect":"deny","subjects":{"any":true},
		"actions":["tool.invoke"],"resources":{"kinds":["tool"]},
		"condition":{"op":"eq","left":{"source":"resource","path":"/source_thread_id"},"right":{"source":"literal","value":thread}}
	}));
	common::replace_policy(&p.b.store, "acme", policy).await;
	let pending = common::tool_pending(
		json!({"response":{"text":"","tool_calls":[{"id":"observe","name":"thread_observe","arguments":{}}],"input_tokens":0,"output_tokens":0},"cursor":0}),
	);
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			p.admission,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "TOOL_CALL")
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(p.admission)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	p.step().await;
	let run = p.run().await;
	let history = json!(run.context);
	if that_thread {
		assert_eq!(run.control.as_str(), "PAUSED", "{:?} {history}", run.causes);
		assert_eq!(
			run.causes.wait_detail(),
			Some("thread_observe: tool.invoke was denied")
		);
		assert_eq!(run.phase().as_str(), "TOOL_CALL");
	} else {
		assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
		let result = &first_result(&history)["event"]["result"];
		assert!(result.get("error").is_none(), "{history}");
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_inputs_are_durable_and_idempotent_and_controls_remain_scoped(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let path = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let input =
		json!({"id":Uuid::new_v4(),"content":"Keep this accepted correction after reconnect."});
	let first = request(&p.aa, &p.token, "POST", &path, input.clone()).await;
	assert_eq!(first.0, 200, "{}", first.1);
	assert_eq!(
		first,
		request(&p.aa, &p.token, "POST", &path, input.clone()).await
	);
	let mut changed = input.clone();
	changed["content"] = json!("Cannot replace an admitted message");
	assert_eq!(
		request(&p.aa, &p.token, "POST", &path, changed).await.0,
		409
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.run_inputs(outside, &TEST_FIXTURE, p.admission)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.filter(|m| m.content == input["content"])
		.count(),
		1
	);
	let control = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	assert_eq!(
		request(&p.aa, &p.token, "POST", &control, json!({"action":"pause"}))
			.await
			.0,
		200
	);
	assert_eq!(p.run().await.control.as_str(), "PAUSED");
	let states = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		json!({}),
	)
	.await;
	assert_eq!(states.0, 200, "{}", states.1);
	let execution = &states.1[0]["execution"];
	assert_eq!(execution["control"], "PAUSED");
	assert_eq!(
		execution["wait_resolver"],
		json!({"kind":"intervention","intervention":"manual_pause"})
	);
	assert_eq!(execution["intervention"]["kind"], "manual_pause");
	assert_eq!(execution["intervention"]["protection"], "human");
	assert!(execution["intervention"].get("detail").is_none());
	assert_eq!(
		request(
			&p.aa,
			&p.token,
			"POST",
			&control,
			json!({"action":"resume"})
		)
		.await
		.0,
		200
	);
	for _ in 0..10 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
		let run = p.run().await;
		assert_eq!(
			run.control.as_str(),
			"ACTIVE",
			"{} {:?}",
			run.phase().as_str(),
			run.causes
		);
		assert!(run.causes.current_wait.is_none(), "{:?}", run.causes);
	}
	assert_eq!(p.run().await.phase().as_str(), "COMPLETED");
	assert!(
		p.requests
			.lock()
			.await
			.iter()
			.any(|r| r.to_string().contains("Keep this accepted correction"))
	);
	assert_eq!(first, request(&p.aa, &p.token, "POST", &path, input).await);
	p.close().await;
}

const DECLINE_EPOCH: i64 = 5;

impl Pair {
	fn declined_key(&self) -> String {
		format!("{}:{DECLINE_EPOCH}:0", self.admission)
	}

	/// The receiver's Run is paused on its only call, as an Authority Pause that no row
	/// contradicts leaves it.
	async fn pause_receiver_on_call(&self) {
		use aidash_domain::provider::{ModelResponse, ToolCall};
		use aidash_domain::run_state::{
			PausedCall, RecoveryState, RunState, ToolCallState, encode,
		};
		let state = RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: vec![ToolCall {
					id: "call-0".into(),
					name: "task_delegate".into(),
					arguments: json!({"task_id": Uuid::nil()}),
				}],
				..Default::default()
			},
			response_epoch: DECLINE_EPOCH,
			..Default::default()
		}));
		let recovery = RecoveryState {
			paused_call: Some(PausedCall {
				key: self.declined_key(),
				index: 0,
				replay_safe: true,
				tool: "task_delegate".into(),
				tool_call: None,
				kind: aidash_domain::tool::RefusalKind::OtherNode,
				ask: None,
			}),
			..Default::default()
		};
		let phase = serde_json::to_value(state.phase()).unwrap();
		let encoded = encode(&state, &recovery).unwrap();
		let phase_value = phase.as_str().unwrap().to_owned();
		let mut tx = self.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		sqlx::query("DELETE FROM run_leases WHERE run_id = $1")
			.bind(self.admission)
			.execute(self.b.store.pool.fixture_driver())
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				self.admission,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("pending"), encoded)
					.value(Alias::new("phase"), phase_value)
					.value(Alias::new("control"), "PAUSED")
					.value_expr(Alias::new("lease_owner"), Expr::value(Option::<Uuid>::None))
					.value_expr(
						Alias::new("causes"),
						Expr::cust("jsonb_set(causes, '{current_wait}', jsonb_build_object('kind', 'person', 'detail', 'task_delegate: the other Node refused'), true)"),
					)
					.and_where(Expr::col("id").eq(Expr::value(self.admission)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn events_of(store: &Federation, run: Uuid, kind: &str) -> Vec<Value> {
		sqlx::query_scalar::<_, Value>(
			"SELECT data FROM events WHERE kind = $1 AND data->>'run_id' = $2",
		)
		.bind(kind)
		.bind(run.to_string())
		.fetch_all(store.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	async fn home_events(&self, kind: &str) -> Vec<Value> {
		sqlx::query_scalar::<_, Value>("SELECT data FROM events WHERE kind = $1")
			.bind(kind)
			.fetch_all(self.a.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	fn decline_path(&self) -> String {
		format!(
			"/api/tasks/{}/remote-grants/{}/declined-calls",
			self.task, self.grant
		)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn the_home_requester_declines_a_call_a_run_on_the_receiver_is_paused_on(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.pause_receiver_on_call().await;
	let key = p.declined_key();

	// The Home sees which call stopped, by tool and kind, and nothing of the receiver's own
	// words: no action, no subject.
	let states = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		json!({}),
	)
	.await;
	assert_eq!(states.0, 200, "{}", states.1);
	let execution = &states.1[0]["execution"];
	assert_eq!(execution["control"], "PAUSED");
	assert_eq!(
		execution["declinable_call"],
		json!({"call": key, "tool": "task_delegate", "kind": "other_node"})
	);
	for leaked in ["task.delegate", "action", "subject", "other Node refused"] {
		assert!(
			!execution.to_string().contains(leaked),
			"{leaked}: {execution}"
		);
	}

	// A person of the receiver's own Node cannot decline, whatever they hold.
	let (status, body) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		&format!("/api/executions/{}/declined-calls", p.admission),
		json!({"call": key}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(p.run().await.control.as_str(), "PAUSED");

	// A sentence cannot be sent first for a Run on another Node: the receiver pauses it, and a
	// paused Run takes no Run message from the Home (see the test of that name). Declining makes
	// it active, after which the message goes through.
	let message_path = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let (status, declined) = request(
		&p.aa,
		&p.token,
		"POST",
		&p.decline_path(),
		json!({"call": key, "rest_of_run": true}),
	)
	.await;
	assert_eq!(status, 200, "{declined}");
	assert_eq!(declined["control"], "ACTIVE");
	assert!(declined.get("declinable_call").is_none(), "{declined}");
	assert_eq!(p.run().await.control.as_str(), "ACTIVE");

	let after = request(
		&p.aa,
		&p.token,
		"POST",
		&message_path,
		json!({"id":Uuid::new_v4(),"content":"Find another way to split the work."}),
	)
	.await;
	assert_eq!(after.0, 200, "{}", after.1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.run_inputs(outside, &TEST_FIXTURE, p.admission)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);

	// The receiver's row holds the result the model gets, and the call is not offered again.
	let declined = aidash_domain::agent_result::AgentReply::new(
		aidash_domain::agent_result::AgentResult::rejected(
			&aidash_domain::tool::RefusalKind::OtherNode,
		),
		std::time::Duration::ZERO,
	)
	.stored()
	.unwrap();
	let (status, result): (String, Option<Value>) =
		sqlx::query_as("SELECT status, result FROM invocations WHERE idempotency_key = $1")
			.bind(&key)
			.fetch_one(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(status, "COMPLETED");
	assert_eq!(result, Some(declined));
	let (status, stale) = request(
		&p.aa,
		&p.token,
		"POST",
		&p.decline_path(),
		json!({"call": key}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");

	// The receiver's event says the Home declined it and names no one; the Home's names the person.
	let there = Pair::events_of(&p.b, p.admission, "execution.call_declined").await;
	assert_eq!(there.len(), 1, "{there:?}");
	assert_eq!(there[0]["by"], "home");
	assert_eq!(there[0]["kind"], "other_node");
	assert_eq!(there[0]["rest_of_run"], true);
	let receiver = p.run().await;
	assert!(
		receiver
			.recovery
			.standing_declines
			.iter()
			.any(|decision| decision.tool == "task_delegate"
				&& decision.kind == aidash_domain::tool::RefusalKind::OtherNode)
	);
	assert!(!there[0].to_string().contains("alice"), "{}", there[0]);
	let here = p.home_events("remote.call_declined").await;
	assert_eq!(here.len(), 1, "{here:?}");
	assert_eq!(here[0]["by"], "alice");
	assert_eq!(here[0]["tool"], "task_delegate");
	assert_eq!(here[0]["kind"], "other_node");
	assert_eq!(here[0]["rest_of_run"], true);
	assert_eq!(here[0]["call"], key);
	assert!(
		!here[0].to_string().contains("task.delegate"),
		"{}",
		here[0]
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_home_member_who_is_not_the_requester_needs_run_decline_call(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.pause_receiver_on_call().await;
	let key = p.declined_key();
	let mut bundle = p.source_policy.clone();
	bundle["subjects"]["mia"] = json!({"kind":"user"});
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"mia-no-task-read","effect":"deny","subjects":{"ids":["mia"]},
		"actions":["task.read"],"resources":{"kinds":["*"]}
	}));
	common::replace_policy(&p.a.store, "acme", bundle.clone()).await;
	let mia = common::subject_credential(&p.a.store, "acme", "mia").await;
	let path = format!("/api/tasks/{}/remote-executions", p.task);
	let (status, body) = request(&p.aa, &mia, "GET", &path, json!({})).await;
	assert_eq!(status, 403, "{body}");
	bundle["policies"]
		.as_array_mut()
		.unwrap()
		.retain(|policy| policy["id"] != "mia-no-task-read");
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"mia-no-decline","effect":"deny","subjects":{"ids":["mia"]},
		"actions":["run.decline_call"],"resources":{"kinds":["*"]}
	}));
	common::replace_policy(&p.a.store, "acme", bundle).await;
	let (status, states) = request(&p.aa, &mia, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{states}");
	assert_eq!(states, json!([]));

	let (status, body) =
		request(&p.aa, &mia, "POST", &p.decline_path(), json!({"call": key})).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(p.run().await.control.as_str(), "PAUSED");
	assert!(p.home_events("remote.call_declined").await.is_empty());

	// Without the denial the same request is allowed for someone who is not the requester.
	let mut bundle = p.source_policy.clone();
	bundle["subjects"]["mia"] = json!({"kind":"user"});
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"mia-no-control-or-delegation","effect":"deny","subjects":{"ids":["mia"]},
		"actions":["run.control", "task.delegate"],"resources":{"kinds":["*"]}
	}));
	common::replace_policy(&p.a.store, "acme", bundle).await;
	let (status, states) = request(&p.aa, &mia, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{states}");
	assert_eq!(states.as_array().unwrap().len(), 1, "{states}");
	assert_eq!(states[0]["view"], "holder");
	assert_eq!(states[0]["grant"]["id"], p.grant.to_string());
	assert_eq!(states[0]["execution"]["control"], "PAUSED");
	assert_eq!(states[0]["execution"]["declinable_call"]["call"], key);
	assert_eq!(states[0].as_object().unwrap().len(), 3, "{states}");
	assert_eq!(states[0]["grant"].as_object().unwrap().len(), 3, "{states}");
	assert_eq!(
		states[0]["execution"].as_object().unwrap().len(),
		2,
		"{states}"
	);
	assert!(states[0].get("human_requests").is_none(), "{states}");
	assert!(states[0].get("semantic").is_none(), "{states}");
	// A revoked Home grant must never offer a call, even while the receiver remains paused.
	sqlx::query("UPDATE authorization_remote_grants SET revoked = true WHERE id = $1")
		.bind(p.grant)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, stale) = request(&p.aa, &mia, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{stale}");
	assert_eq!(stale, json!([]));
	sqlx::query("UPDATE authorization_remote_grants SET revoked = false WHERE id = $1")
		.bind(p.grant)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	// Past its lifetime a held grant still offers the call while its Task is
	// open, and the call can still be declined: the Run sleeps on it, and its
	// grant lives until the Task ends (#1013).
	lapse_grant(&p).await;
	let (status, sleeping) = request(&p.aa, &mia, "GET", &path, json!({})).await;
	assert_eq!(status, 200, "{sleeping}");
	assert_eq!(sleeping.as_array().unwrap().len(), 1, "{sleeping}");
	assert_eq!(sleeping[0]["execution"]["declinable_call"]["call"], key);
	let (status, declined) =
		request(&p.aa, &mia, "POST", &p.decline_path(), json!({"call": key})).await;
	assert_eq!(status, 200, "{declined}");
	assert_eq!(p.run().await.control.as_str(), "ACTIVE");
	let here = p.home_events("remote.call_declined").await;
	assert_eq!(here[0]["by"], "mia");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_message_from_the_home_cannot_reach_a_run_the_receiver_has_paused(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let control = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	let path = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let paused = request(&p.aa, &p.token, "POST", &control, json!({"action":"pause"})).await;
	assert_eq!(paused.0, 200, "{}", paused.1);
	// The receiver's callback to the Home is refused while the Run is not active, so nothing is
	// queued for a paused Run on another Node (`home_commands::require_in`).
	let correction = json!({"id":Uuid::new_v4(),"content":"resend this correction after resume"});
	let sent = request(&p.aa, &p.token, "POST", &path, correction.clone()).await;
	assert_eq!(sent.0, 403, "{}", sent.1);
	assert!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.run_inputs(outside, &TEST_FIXTURE, p.admission)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	let resumed = request(
		&p.aa,
		&p.token,
		"POST",
		&control,
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(resumed.0, 200, "{}", resumed.1);
	let sent = request(&p.aa, &p.token, "POST", &path, correction.clone()).await;
	assert_eq!(sent.0, 200, "{}", sent.1);
	assert_eq!(
		request(&p.aa, &p.token, "POST", &path, correction.clone()).await,
		sent
	);
	let inputs = aidash_server::database::test_root(async |outside| {
		p.b.store
			.run_inputs(outside, &TEST_FIXTURE, p.admission)
			.await
	})
	.await
	.unwrap();
	assert_eq!(inputs.len(), 1);
	assert_eq!(inputs[0].content, correction["content"].as_str().unwrap());
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let history = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		history
			.messages
			.iter()
			.filter(|m| m.content == correction["content"])
			.count(),
		1
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_executor_recovers_all_pages_of_admitted_home_messages(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let path = format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant);
	let mut expected = Vec::new();
	for index in 0..5 {
		let content = format!("Review correction {index}");
		let (status, accepted) = request(
			&p.aa,
			&p.token,
			"POST",
			&path,
			json!({"id":Uuid::new_v4(),"content": content}),
		)
		.await;
		assert_eq!(status, 200, "{accepted}");
		expected.push(content);
	}
	let run = p.run().await;
	let home = aidash_server::federation::Home::new(p.b.clone(), run.clone());
	let delivered = aidash_server::database::test_root(async |outside| {
		home.historical_run_messages(outside).await
	})
	.await
	.unwrap();
	assert_eq!(
		delivered.iter().map(|m| &m.content).collect::<Vec<_>>(),
		expected.iter().collect::<Vec<_>>()
	);
	aidash_server::database::test_root(async |outside| {
		p.b.reconcile_run_messages(outside, &run).await
	})
	.await
	.unwrap();
	let inputs = aidash_server::database::test_root(async |outside| {
		p.b.store.run_inputs(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(inputs.len(), expected.len());
	for (input, message) in inputs.iter().zip(delivered) {
		assert_eq!(input.message_id, Some(message.id));
		assert_eq!(input.content, message.content);
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_cancel_after_a_declaration_settles_the_receiver_without_a_completion(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let reason = "The instrument is offline";
	p.model.material_calls.lock().await.push_back((
		"task_outcome".into(),
		json!({"outcome":"could_not","reason":reason}),
	));
	step_to_model_request(&p, 1).await;
	// Consume the first request's notification before holding the second.
	tokio::time::timeout(
		std::time::Duration::from_secs(60),
		p.model.entered.notified(),
	)
	.await
	.expect("the first request notified the model fixture");
	for _ in 0..12 {
		if p.run().await.phase() == aidash_domain::RunPhase::Thinking {
			break;
		}
		p.step().await;
	}
	let declared = p.run().await;
	assert_eq!(declared.phase(), aidash_domain::RunPhase::Thinking);
	let declaration = declared.context.task_outcome.as_ref().unwrap();
	assert_eq!(
		declaration.outcome,
		aidash_domain::goal::TaskOutcome::CouldNot
	);
	assert_eq!(declaration.reason.as_deref(), Some(reason));
	assert!(declared.context.final_completion.is_none());
	assert!(declared.context.final_settlement.is_none());
	assert_eq!(p.requests.lock().await.len(), 1);

	// Stop from Home while the provider still holds the next response.
	p.model.hold.store(true, Ordering::Release);
	let worker = Harness {
		federation: p.b.clone(),
	};
	let step = tokio::spawn(async move { worker.worker_once().await.unwrap() });
	tokio::time::timeout(
		std::time::Duration::from_secs(60),
		p.model.entered.notified(),
	)
	.await
	.expect("the second inference reached the provider");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
		json!({"action":"cancel"}),
	)
	.await;
	p.model.hold.store(false, Ordering::Release);
	p.model.release.notify_one();
	assert!(
		tokio::time::timeout(std::time::Duration::from_secs(60), step)
			.await
			.expect("the cancelled inference returned")
			.unwrap()
	);
	assert_eq!(status, 200, "{body}");
	let pending = p.run().await;
	assert_eq!(pending.control, aidash_domain::RunControl::Cancelled);
	assert!(pending.state.failure_delivery(), "{pending:?}");
	assert_eq!(pending.causes.end_detail(), Some(reason));

	// A fresh delivery worker can close this attempt without another provider call.
	p.step().await;
	let ended = p.run().await;
	assert_eq!(ended.phase(), aidash_domain::RunPhase::Cancelled);
	assert!(ended.causes.current_wait.is_none());
	assert_eq!(
		ended.causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot)
	);
	assert_eq!(ended.causes.end_detail(), Some(reason));
	assert_eq!(ended.context.task_outcome, declared.context.task_outcome);
	assert!(ended.lease_owner.is_none());
	assert_eq!(p.requests.lock().await.len(), 2);
	let task = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(task.status, aidash_domain::TaskStatus::Cancelled);
	let snapshot =
		p.a.store
			.snapshot(&TEST_FIXTURE, task.thread_id)
			.await
			.unwrap();
	assert!(snapshot.messages.iter().all(|m| m.completion.is_none()));
	let attempt = aidash_domain::settlement::AttemptId::for_run(
		p.admission,
		declared.context.completion_attempt,
	);
	for (admission, id, confirmed) in [
		(p.admission, attempt.as_uuid(), true),
		(p.admission, Uuid::new_v4(), false),
		(Uuid::new_v4(), attempt.as_uuid(), false),
	] {
		let (status, body) = command_refusals::command_as(
			&p,
			p.grant,
			admission,
			"run_message_cancelled_attempt",
			json!({"attempt_id": id}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body, json!(confirmed));
	}
	for node in [&p.a, &p.b] {
		// orm-query-exception: count all attempts in the same snapshot as the disposition.
		let settlement: (Uuid, Uuid, String, Option<Uuid>, i64) = sqlx::query_as(
			&Query::select()
				.columns(
					[
						"run_id",
						"attempt_id",
						"disposition_kind",
						"completion_message_id",
					]
					.map(Alias::new),
				)
				.expr(Expr::cust("COUNT(*) OVER ()"))
				.from(Alias::new("execution_task_settlements"))
				.and_where(Expr::col("task_id").eq(Expr::value(p.task)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			settlement,
			(
				p.admission,
				attempt.as_uuid(),
				"cancelled".to_owned(),
				None,
				1
			)
		);
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn revocation_during_remote_inference_discards_response_and_cancel_closes_both_sides(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	p.model.hold.store(true, Ordering::Release);
	let worker = Harness {
		federation: p.b.clone(),
	};
	let step = tokio::spawn(async move { worker.worker_once().await.unwrap() });
	// Retained bindings require several bounded peer checks before provider HTTP.
	// Match Pair::step's combined fixture budget on loaded CI runners.
	tokio::time::timeout(
		std::time::Duration::from_secs(60),
		p.model.entered.notified(),
	)
	.await
	.expect("remote inference must reach the held provider within the fixture budget");
	assert_eq!(
		request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			json!({})
		)
		.await
		.0,
		200
	);
	p.model.release.notify_one();
	assert!(
		tokio::time::timeout(std::time::Duration::from_secs(60), step)
			.await
			.expect("revoked inference must finish within the fixture budget")
			.unwrap()
	);
	assert_eq!(p.run().await.control.as_str(), "PAUSED");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.is_empty()
	);
	// A conducted Thread records its own request as a message; the discarded
	// response must not add one published by a Run.
	assert!(
		snapshot
			.messages
			.iter()
			.all(|message| message.run_id.is_none()),
		"{:?}",
		snapshot.messages
	);
	let control = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	assert_eq!(
		request(
			&p.aa,
			&p.token,
			"POST",
			&control,
			json!({"action":"resume"})
		)
		.await
		.0,
		403
	);
	let cancelled = request(
		&p.aa,
		&p.token,
		"POST",
		&control,
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(cancelled.0, 200, "{}", cancelled.1);
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "CANCELLED");
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"CANCELLED"
	);
	assert_eq!(
		request(
			&p.aa,
			&p.token,
			"POST",
			&control,
			json!({"action":"cancel"})
		)
		.await
		.0,
		200
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn peer_outage_and_both_node_restarts_reconcile_one_scoped_execution(
	#[future(awt)] scoped_pair: Pair,
	#[from(signal_state)] source_notify: Arc<Notify>,
	#[from(signal_state)] receiver_notify: Arc<Notify>,
) {
	let mut p = scoped_pair;
	let a_file = common::peering::key_file(&p.a).unwrap();
	let b_file = common::peering::key_file(&p.b).unwrap();
	let mut a_keys = sender_schedule::SenderSchedule::install(&mut p.a, a_file).await;
	let mut b_keys = sender_schedule::SenderSchedule::install(&mut p.b, b_file).await;
	p.aa.context.set_singleton(p.a.clone());
	p.ba.context.set_singleton(p.b.clone());
	p.step().await;
	for server in p.servers.drain(..) {
		server.abort();
		let _ = server.stopped().await;
	}
	p.step().await;
	assert!(p.run().await.recovery.retry.is_some());
	assert!(p.run().await.causes.current_wait.is_some());
	assert!(p.requests.lock().await.is_empty());
	assert!(
		{
			let before = aidash_server::database::test_root(async |outside| {
				p.a.store.task(outside, &TEST_FIXTURE, p.task).await
			})
			.await
			.unwrap()
			.thread_id;
			aidash_server::database::test_root(async |outside| {
				p.a.store.snapshot(outside, &TEST_FIXTURE, before).await
			})
			.await
		}
		.unwrap()
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.is_empty()
	);
	restart_scoped_peers(
		&mut p,
		source_notify.clone(),
		receiver_notify.clone(),
		&mut a_keys,
		&mut b_keys,
	)
	.await;
	let replay = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(replay.0, 200, "{}", replay.1);
	assert_eq!(replay.1["run_id"], p.admission.to_string());
	assert_eq!(
		replay.1["control"], "ACTIVE",
		"activation preserves the durable control state"
	);
	let resumed = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(resumed.0, 200, "{}", resumed.1);
	// The already-admitted Run reaches a genuinely held provider before either
	// authoritative schedule activates. Tokens and receiver clocks stay real.
	p.model.hold.store(true, Ordering::Release);
	let worker = Harness {
		federation: p.b.clone(),
	};
	let held = tokio::spawn(async move { worker.worker_once().await.unwrap() });
	tokio::time::timeout(
		std::time::Duration::from_secs(60),
		p.model.entered.notified(),
	)
	.await
	.expect("recovered Run must reach the held provider");
	assert_eq!(p.run().await.id, p.admission);
	assert!(!p.run().await.phase().is_terminal());
	a_keys.activate(&p.a).await;
	b_keys.activate(&p.b).await;
	p.model.hold.store(false, Ordering::Release);
	p.model.release.notify_one();
	assert!(
		tokio::time::timeout(std::time::Duration::from_secs(60), held)
			.await
			.unwrap()
			.unwrap()
	);
	let replay = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(replay.0, 200, "{}", replay.1);
	assert_eq!(replay.1["run_id"], p.admission.to_string());
	a_keys.assert_selected(true);
	b_keys.assert_selected(true);
	// Each receiver must really have learned B before sender-only retirement.
	a_keys
		.assert_trusted_by(&p.b, &node_of(&p.b), &node_of(&p.a))
		.await;
	b_keys
		.assert_trusted_by(&p.a, &node_of(&p.a), &node_of(&p.b))
		.await;
	a_keys.retire_sender(&p.a).await;
	b_keys.retire_sender(&p.b).await;
	restart_scoped_peers(
		&mut p,
		source_notify,
		receiver_notify,
		&mut a_keys,
		&mut b_keys,
	)
	.await;
	let replay = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(replay.0, 200, "{}", replay.1);
	assert_eq!(replay.1["run_id"], p.admission.to_string());
	a_keys
		.assert_trusted_by(&p.b, &node_of(&p.b), &node_of(&p.a))
		.await;
	b_keys
		.assert_trusted_by(&p.a, &node_of(&p.a), &node_of(&p.b))
		.await;
	for _ in 0..10 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
	}
	assert_eq!(p.run().await.phase().as_str(), "COMPLETED");
	let runs = aidash_server::database::test_root(async |outside| {
		p.b.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(
		runs.iter()
			.filter(|run| run.home_node == node_of(&p.a) && run.task_id == p.task)
			.count(),
		1
	);
	let count: i64 = {
		let query_bind_1 = p.grant;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(grant_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(count, 1);
	let snapshot = {
		let before = aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.thread_id;
		aidash_server::database::test_root(async |outside| {
			p.a.store.snapshot(outside, &TEST_FIXTURE, before).await
		})
		.await
	}
	.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.len(),
		1
	);
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.content == "Scoped remote progress")
			.count(),
		1
	);
	assert_eq!(p.requests.lock().await.len(), 2);
	a_keys.assert_selected(false);
	b_keys.assert_selected(false);
	p.close().await;
}

/// Reuse the owner's actual stable-origin restart, now reloading SQL/File
/// schedules too. No direct token or persisted schedule/journal edits.
async fn restart_scoped_peers(
	p: &mut Pair,
	source_notify: Arc<Notify>,
	receiver_notify: Arc<Notify>,
	a_keys: &mut sender_schedule::SenderSchedule,
	b_keys: &mut sender_schedule::SenderSchedule,
) {
	for server in p.servers.drain(..) {
		server.abort();
		let _ = server.stopped().await;
	}
	reconnect(&mut p.a, source_notify).await;
	reconnect(&mut p.b, receiver_notify).await;
	a_keys.reload(&mut p.a).await;
	b_keys.reload(&mut p.b).await;
	p.aa = common::application(p.a.clone()).await;
	p.ba = common::application(p.b.clone()).await;
	for (f, application) in [(&p.a, p.aa.clone()), (&p.b, p.ba.clone())] {
		let app: Arc<dyn reinhardt::Handler> = Arc::new(
			aidash_server::routes()
				.into_server()
				.with_di_context(application.context.clone())
				.with_middleware(SourceReplyMiddleware(p.drop_reply.clone())),
		);
		let endpoint = reqwest::Url::parse(&f.config.endpoint).unwrap();
		let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
			.await
			.unwrap();
		p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
			Arc::new(listener),
			app,
			Some(application.context.clone()),
		));
	}
}

#[rstest::rstest]
#[case("message")]
#[case("run_message_complete")]
#[tokio::test]
async fn lost_home_effect_reply_reconciles_without_duplicate_effects(
	#[case] operation: &str,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	*p.drop_reply.lock().await = Some(operation.to_owned());
	for _ in 0..15 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
		let run = p.run().await;
		if run.control == aidash_server::domain::RunControl::Paused {
			let response = request(
				&p.aa,
				&p.token,
				"POST",
				&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
				json!({"action":"resume"}),
			)
			.await;
			assert_eq!(response.0, 200, "{}", response.1);
		}
	}
	assert!(
		p.drop_reply.lock().await.is_none(),
		"the fault must be exercised"
	);
	assert_eq!(
		p.run().await.phase().as_str(),
		"COMPLETED",
		"{:?}",
		p.run().await.causes
	);
	let snapshot = {
		let before = aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.thread_id;
		aidash_server::database::test_root(async |outside| {
			p.a.store.snapshot(outside, &TEST_FIXTURE, before).await
		})
		.await
	}
	.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.len(),
		1
	);
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.content == "Scoped remote progress")
			.count(),
		1
	);
	assert_eq!(
		p.requests.lock().await.len(),
		2,
		"completed inference is never replayed after a lost home reply"
	);
	p.close().await;
}

async fn prepare_generated_pair(
	a: &Federation,
	b: &Federation,
	aa: &common::TestApplication,
	ba: &common::TestApplication,
	token: &str,
	task: Uuid,
	(approval, semantic): (bool, bool),
) -> (Uuid, Value, Value) {
	let thread = aidash_server::database::test_root(async |outside| {
		a.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let (_, mut parent_template) = request(
		aa,
		&common::tenant_token(&a.store, "acme").await,
		"GET",
		"/api/registry/research/1.0.0",
		Value::Null,
	)
	.await;
	let (_, child_template) = request(
		ba,
		&common::tenant_token(&b.store, "acme").await,
		"GET",
		"/api/registry/research/1.0.0",
		Value::Null,
	)
	.await;
	parent_template["capabilities"] = json!(["unique-parent-specialist"]);
	let model_ref = child_template["config"]["model"].clone();
	let (_, model) = request(
		ba,
		&common::tenant_token(&b.store, "acme").await,
		"GET",
		&format!(
			"/api/registry/{}/{}",
			model_ref["id"].as_str().unwrap(),
			model_ref["version"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	let descriptor = |node: &str, entry: &Value| json!({"node_id":node,"entry":{"id":entry["id"],"version":entry["version"]},"digest":aidash_server::registry::digest(entry),"configuration_digest":aidash_server::registry::digest(&entry["config"])});
	let embedding_descriptor = if semantic {
		let (status, embedding) = request(
			aa,
			&common::tenant_token(&a.store, "acme").await,
			"GET",
			"/api/registry/home-embedding/1.0.0",
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{embedding}");
		Some(descriptor(a.config.deployment.as_str(), &embedding))
	} else {
		None
	};
	let model_descriptor = descriptor(b.config.deployment.as_str(), &model);
	let common = json!({"enabled":true,"permissions":{"roles":[],"groups":[],"attributes":{}},"approval_required":false,"limits":{"max_agents":4,"max_concurrent":4,"max_depth":4,"lifetime_seconds":3600}});
	let mut parent_spec = common.clone();
	parent_spec["template"] = parent_template;
	if semantic {
		parent_spec["embedding"] = json!({"provider":{"id":"home-embedding","version":"1.0.0"},"calls_per_agent":10,"call_budget":40});
	}
	parent_spec["remote"] = json!({"inference":[model_descriptor],"memory":[]});
	let (status, body) = request(
		aa,
		&common::tenant_token(&a.store, "acme").await,
		"POST",
		"/api/generation/acme/policies/remote-parent",
		json!({"expected_revision":0,"spec":parent_spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status,parent)=request(aa,token,"POST",&format!("/api/threads/{thread}/tasks"),json!({"title":"Generated origin","description":"Delegate scoped memory research","parent_id":task,"requirements":{"capability":"unique-parent-specialist"}})).await;
	assert_eq!(status, 200, "{parent}");
	let parent_id: Uuid = serde_json::from_value(parent["id"].clone()).unwrap();
	let (status, parent) = request(
		aa,
		token,
		"POST",
		&format!("/api/generation/acme/tasks/{parent_id}/assign"),
		json!({"policy_id":"remote-parent","reason":"ancestor restriction fixture"}),
	)
	.await;
	assert_eq!(status, 200, "{parent}");
	assert_eq!(parent["kind"], "generated");
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, a).await
	})
	.await
	.unwrap();
	let parent_run: Uuid = {
		let query_bind_1 = parent_id;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let parent_run = aidash_server::database::test_root(async |outside| {
		a.store.run(outside, &TEST_FIXTURE, parent_run).await
	})
	.await
	.unwrap();
	// A conducted Thread refuses a second Root Task, so the origin sits under the
	// Task it seeds. Only its Run and authority chain matter here; settle it so
	// the Task under test does not wait on it as an unfinished child.
	let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			parent_id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("status"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(parent_id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// Seed the trusted origin to isolate the two-owner allowance assertions.
	// The cluster driver creates this child through the actual task_create tool.
	let chain = vec![
		"alice".to_owned(),
		qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(a.config.deployment.as_str(), "acme"),
			&parent_run.agent_id,
			&parent_run.agent_version,
		),
	];
	{
		let query_bind_1 = task;
		let query_bind_2 = parent_run.id;
		let query_bind_3 = chain;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("authorization_task_origins"))
				.columns(
					[
						"task_id",
						"source_run_id",
						"tenant",
						"root_subject",
						"subject_chain",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(Expr::cust("'acme'"))
						.expr(Expr::cust("'alice'"))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![
								Expr::value(reinhardt::query::Value::Array(
									reinhardt::query::ArrayType::String,
									Some(Box::new(
										query_bind_3
											.into_iter()
											.map(reinhardt::query::IntoValue::into_value)
											.collect(),
									)),
								))
								.into(),
							],
						))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let mut child_spec = common;
	child_spec["approval_required"] = json!(approval);
	child_spec["template"] = child_template;
	if let Some(embedding_descriptor) = embedding_descriptor {
		child_spec["remote"] = json!({"embedding":{"provider":embedding_descriptor,"calls_per_agent":10,"call_budget":40},"memory":[]});
	}
	let (status, body) = request(
		ba,
		&common::tenant_token(&b.store, "acme").await,
		"POST",
		"/api/generation/acme/policies/remote-child",
		json!({"expected_revision":0,"spec":child_spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let input = json!({"id":Uuid::new_v4(),"node_id":node_of(b),"policy_id":"remote-child","policy_revision":1,"ttl_seconds":600,"reason":"foreign task specialist"});
	let route = format!("/api/tasks/{task}/remote-generation");
	let (status, prepared) = request(aa, token, "POST", &route, input.clone()).await;
	assert_eq!(status, 200, "{prepared}");
	assert_eq!(prepared["prepared"], !approval);
	let (status, replayed) = request(aa, token, "POST", &route, input.clone()).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed, prepared);
	let count: i64 = {
		let query_bind_1 = task;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("tasks"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		count, 0,
		"foreign preparation cannot create a fake local task"
	);
	let count: i64 = {
		let query_bind_1 = node_of(a);
		let query_bind_2 = task;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(count, 0, "preparation cannot activate before the grant");
	(task, input, prepared)
}

#[rstest::rstest]
#[tokio::test]
async fn foreign_generation_waits_for_approval_and_replays_one_exact_definition(
	#[with(true, true, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let (input, pending) = p.generation.as_ref().unwrap();
	assert_eq!(pending["status"], "PENDING_APPROVAL");
	let route = format!("/api/tasks/{}/remote-generation", p.task);
	let (first, second) = tokio::join!(
		request(&p.aa, &p.token, "POST", &route, input.clone()),
		request(&p.aa, &p.token, "POST", &route, input.clone()),
	);
	for (status, body) in [first, second] {
		assert_eq!(status, 200, "{body}");
		assert_eq!(body, *pending);
	}
	let grant = json!({"id":p.grant,"node_id":node_of(&p.b),"agent":pending["agent"],"ttl_seconds":300,"semantic":{"mode":"required_home","embedding":{"id":"home-embedding","version":"1.0.0"}}});
	let grant_route = format!("/api/tasks/{}/remote-grants", p.task);
	let mut nil_grant = grant.clone();
	nil_grant["id"] = json!(Uuid::nil());
	assert_eq!(
		request(&p.aa, &p.token, "POST", &grant_route, nil_grant)
			.await
			.0,
		400
	);
	assert_ne!(
		request(&p.aa, &p.token, "POST", &grant_route, grant.clone())
			.await
			.0,
		200
	);
	let control = format!(
		"/api/generation/acme/requests/{}/control",
		pending["request_id"].as_str().unwrap()
	);
	let decision = json!({"action":"approve","reason":"Approve the exact foreign preparation"});
	let approver = common::tenant_token(&p.b.store, "acme").await;
	for _ in 0..2 {
		let (status, body) = request(&p.ba, &approver, "POST", &control, decision.clone()).await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["status"], "QUEUED");
	}
	let (first, second) = tokio::join!(
		request(&p.aa, &p.token, "POST", &route, input.clone()),
		request(&p.aa, &p.token, "POST", &route, input.clone()),
	);
	for (status, body) in [first, second] {
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["prepared"], true);
		assert_eq!(body["agent"], pending["agent"]);
		assert_eq!(body["request_id"], pending["request_id"]);
	}
	let count: i64 = {
		let query_bind_1 = node_of(&p.a);
		let query_bind_2 = p.task;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		count, 0,
		"approval publishes the definition but cannot activate a Run"
	);
	// The generation approval publishes everything the receiver needs to admit
	// the exact version through the bound Remote Grant.
	let (status, body) = request(&p.aa, &p.token, "POST", &grant_route, grant).await;
	assert_eq!(status, 200, "{body}");
	let (status, activated) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{activated}");
	let (status, replayed) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed["admission_id"], activated["admission_id"]);
	let approval: (bool, String) = sqlx::query_as(
		&Query::select()
			.columns(["enabled", "actor"].map(Alias::new))
			.from(Alias::new("authorization_catalog_history"))
			.and_where(Expr::col("tenant").eq(Expr::value("acme")))
			.and_where(Expr::col("node").eq(Expr::value(
				aidash_domain::nodes::NodeName::derived("acme").as_str(),
			)))
			.and_where(
				Expr::col("entry_id").eq(Expr::value(pending["agent"]["id"].as_str().unwrap())),
			)
			.and_where(
				Expr::col("entry_version")
					.eq(Expr::value(pending["agent"]["version"].as_str().unwrap())),
			)
			.and_where(Expr::col("revision").eq(Expr::value(1_i64)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(approval, (true, "alice".into()));
	let rows: (i64, i64) = {
		let query_bind_1 = node_of(&p.a);
		let query_bind_2 = p.task;
		sqlx::query_as(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.expr(Expr::cust("COUNT(DISTINCT agent_id)"))
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=? AND status='ACTIVE')".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(rows, (1, 1));
	let foreign_with_local_ids: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM generation_requests WHERE foreign_intent IS NOT NULL \
		 AND (local_task_id IS NOT NULL OR local_thread_id IS NOT NULL)",
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		foreign_with_local_ids, 0,
		"a foreign request leaves both local columns null"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn foreign_generation_policy_can_publish_for_a_requester_without_catalog_approval(
	#[with(false, false, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let mut policy = p.receiver_policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-catalog-approval", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["catalog.approve"], "resources":{"kinds":["registry"]}
	}));
	common::replace_policy(&p.b.store, "acme", policy).await;

	let (task, _, prepared) =
		prepare_generated_pair(&p.a, &p.b, &p.aa, &p.ba, &p.token, p.task, (false, false)).await;
	let grant = Uuid::new_v4();
	let route = format!("/api/tasks/{task}/remote-grants");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&route,
		json!({"id":grant,"node_id":node_of(&p.b),"agent":prepared["agent"],"ttl_seconds":300,"semantic":{"mode":"disabled"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("{route}/{grant}/activate"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let history: (bool, String) = sqlx::query_as(
		"SELECT enabled, actor FROM authorization_catalog_history \
		 WHERE tenant = 'acme' AND node = $1 AND entry_id = $2 AND entry_version = $3 AND revision = 1",
	)
	.bind(aidash_domain::nodes::NodeName::derived("acme").as_str())
	.bind(prepared["agent"]["id"].as_str().unwrap())
	.bind(prepared["agent"]["version"].as_str().unwrap())
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(history, (true, "generation-service".into()));
	p.close().await;
}

#[rstest::rstest]
#[case("deny", "DENIED")]
#[case("cancel", "STOPPED")]
#[case("expire", "EXPIRED")]
#[tokio::test]
async fn foreign_preparation_termination_releases_unused_allocations_once(
	#[with(true, true, true)]
	#[future(awt)]
	scoped_pair: Pair,
	#[case] action: &str,
	#[case] expected: &str,
) {
	let p = scoped_pair;
	let (_, pending) = p.generation.as_ref().unwrap();
	let job: Uuid = serde_json::from_value(pending["request_id"].clone()).unwrap();
	let route = format!("/api/generation/acme/requests/{job}/control");
	for _ in 0..2 {
		match action {
			"deny" => {
				let (status, body) = request(
					&p.ba,
					&common::tenant_token(&p.b.store, "acme").await,
					"POST",
					&route,
					json!({"action":"deny","reason":"Decline foreign preparation"}),
				)
				.await;
				assert_eq!(status, 200, "{body}");
			}
			"cancel" => {
				let route = format!(
					"/api/tasks/{}/remote-generation/{}/cancel",
					p.task,
					pending["intent_id"].as_str().unwrap()
				);
				let (status, body) = request(&p.aa, &p.token, "POST", &route, json!({})).await;
				assert_eq!(status, 200, "{body}");
			}
			"expire" => {
				{
					let query_bind_1 = job;
					sqlx::query(
						&Query::update()
							.table(Alias::new("generation_requests"))
							.value_expr(
								Alias::new("expires_at"),
								Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
							)
							.and_where(SimpleExpr::CustomWithExpr(
								"(id=?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.to_string(PostgresQueryBuilder),
					)
					.execute(p.b.store.pool.fixture_driver())
					.await
				}
				.unwrap();
				aidash_server::database::test_root(async |outside| {
					aidash_server::generation::provision::reconcile(outside, &p.b).await
				})
				.await
				.unwrap();
			}
			_ => unreachable!(),
		}
	}
	let state: (String, bool, Option<Uuid>) = {
		let query_bind_1 = job;
		sqlx::query_as(
			&Query::select()
				.columns(["status", "quota_released", "admission_id"].map(Alias::new))
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(state, (expected.into(), true, None));
	let budgets: i64 = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("allocated_embedding_calls"))
			.from(Alias::new("generation_policies"))
			.and_where(Expr::cust("tenant='acme' AND id='remote-child'"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		budgets, 0,
		"only unused allocations are released, exactly once"
	);
	let (status, _) = request(
		&p.ba,
		&common::tenant_token(&p.b.store, "acme").await,
		"POST",
		&route,
		json!({"action":"approve","reason":"Late approval must not resurrect terminated work"}),
	)
	.await;
	assert_eq!(status, 409);
	assert_eq!(p.requests.lock().await.len(), 0);
	assert_eq!(
		p.semantic.as_ref().unwrap().requests.lock().await.len(),
		4,
		"preparation makes no query embedding call"
	);
	let (input, _) = p.generation.as_ref().unwrap();
	let mut replacement = input.clone();
	replacement["id"] = json!(Uuid::new_v4());
	let (status, fresh) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-generation", p.task),
		replacement,
	)
	.await;
	assert_eq!(status, 200, "{fresh}");
	assert_ne!(fresh["request_id"], pending["request_id"]);
	let retained: i64 = {
		let query_bind_1 = node_of(&p.a);
		let query_bind_2 = p.task;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(home_node=? AND task_id=?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(retained, 2, "terminal history must survive replacement");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn cancelled_foreign_intent_retries_delivery_after_an_uncertain_ack(
	#[future(awt)]
	#[with(true, true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let (_, prepared) = p.generation.as_ref().unwrap();
	let intent: Uuid = serde_json::from_value(prepared["intent_id"].clone()).unwrap();
	let route = format!("/api/tasks/{}/remote-generation/{intent}/cancel", p.task);
	assert_eq!(
		request(&p.aa, &p.token, "POST", &route, json!({})).await.0,
		200
	);
	let delivered = || {
		let pool = p.a.store.pool.fixture_driver().clone();
		async move {
			{
				let query_bind_1 = intent;
				sqlx::query_scalar::<_, bool>(
					&Query::select()
						.column(Alias::new("cancel_delivered"))
						.from(Alias::new("generation_remote_intents"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_one(&pool)
				.await
			}
			.unwrap()
		}
	};
	assert!(delivered().await);
	// Model an acknowledgement lost before Home persisted its delivery mark.
	{
		let query_bind_1 = intent;
		sqlx::query(
			&Query::update()
				.table(Alias::new("generation_remote_intents"))
				.value(Alias::new("cancel_delivered"), false)
				.value_expr(
					Alias::new("cancel_retry_at"),
					Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(p.a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.a).await
	})
	.await
	.unwrap();
	assert!(delivered().await);
	p.close().await;
}

/// #1823: the Home's query embedding runs with the description lease
/// committed. A grant revoked during it is seen when the Home comes back, and
/// the retrieval is refused before any answer leaves the Home.
#[rstest::rstest]
#[tokio::test]
async fn a_grant_revoked_during_the_home_embedding_refuses_the_retrieval(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	*p.semantic.as_ref().unwrap().reservations.lock().await = Some(ReservationCheck {
		pools: vec![],
		dispatcher: p.a.store.pool.fixture_driver().clone(),
		grant: p.grant,
		admission: p.admission,
		purpose: "embedding",
		revoke: true,
	});
	let run = step_until_paused(&p).await;
	assert_eq!(
		run.recovery
			.semantic_reason
			.map(|reason| serde_json::to_value(reason).unwrap()),
		Some(json!("authority")),
		"{:?}",
		run.causes
	);
	assert!(p.requests.lock().await.is_empty());
	assert_eq!(remote_retrievals(&p).await, 0);
	let dispatches: Vec<(String, Option<Value>)> = sqlx::query_as(
		&Query::select()
			.columns(["state", "finalization"].map(Alias::new))
			.from(Alias::new("generation_remote_dispatches"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		dispatches,
		vec![(
			"SETTLED".into(),
			Some(json!({"state":"settled","reported":1}))
		)]
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn generated_foreign_executor_and_home_ancestor_share_durable_provider_allowances(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	let pair = scoped_pair;
	let expectation = ReservationCheck {
		pools: vec![
			pair.a.store.pool.fixture_driver().clone(),
			pair.b.store.pool.fixture_driver().clone(),
		],
		dispatcher: pair.a.store.pool.fixture_driver().clone(),
		grant: pair.grant,
		admission: pair.admission,
		purpose: "embedding",
		revoke: false,
	};
	*pair.semantic.as_ref().unwrap().reservations.lock().await = Some(expectation.clone());
	*pair.model.reservations.lock().await = Some(ReservationCheck {
		dispatcher: pair.b.store.pool.fixture_driver().clone(),
		purpose: "inference",
		..expectation
	});

	for _ in 0..4 {
		pair.step().await;
		if !pair.requests.lock().await.is_empty() || pair.run().await.control.as_str() == "PAUSED" {
			break;
		}
	}
	let requests = pair.requests.lock().await;
	assert_eq!(requests.len(), 1, "{:?}", pair.run().await);
	let input: Value = crate::common::captured_context(&requests[0]);
	assert!(
		input["snapshot"]["semantic_memory"]
			.to_string()
			.contains("ochre falcon")
	);
	drop(requests);

	for (dispatcher, owner) in [(&pair.a, &pair.b), (&pair.b, &pair.a)] {
		let records: Vec<(Value, Value)> = sqlx::query_as(
			&Query::select()
				.columns(["usage", "finalization"].map(Alias::new))
				.from(Alias::new("generation_remote_dispatches"))
				.and_where(Expr::cust("state='SETTLED'"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(dispatcher.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(records.len(), 1);
		for (usage, finalization) in records {
			let client = dispatcher.client.clone();
			let sender = common::default_node(&dispatcher.store, "acme").await;
			let receiver = common::default_node(&owner.store, "acme").await;
			for _ in 0..3 {
				let response = common::peering::signed(
					&client,
					&owner.config.endpoint,
					"/scoped/usage/finalize",
					(dispatcher, &sender),
					&receiver,
					"",
					&json!({"usage":usage,"result":finalization}),
				)
				.await
				.send()
				.await
				.unwrap();
				assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
			}
		}
	}
	for node in [&pair.a, &pair.b] {
		let usage: Vec<(String, String, Option<i64>)> = {
			let query_bind_1 = pair.grant;
			let query_bind_2 = pair.admission;
			sqlx::query_as(
				&Query::select()
					.columns(["purpose", "state", "reported_tokens"].map(Alias::new))
					.from(Alias::new("generation_remote_usage"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(grant_id=? AND admission_id=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.order_by(Alias::new("purpose"), reinhardt::query::Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(node.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		assert_eq!(
			usage.len(),
			2,
			"both embedding and inference must debit {}: {usage:?}",
			node.config.deployment
		);
		let finalized: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("generation_remote_finalizations"))
				.and_where(Expr::cust("result IS NOT NULL"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(finalized, 2, "each owner retains a terminal attempt fence");
		assert_eq!(usage[0].0, "embedding");
		assert_eq!(usage[0].1, "SETTLED");
		assert_eq!(usage[0].2, Some(1));
		assert_eq!(usage[1].0, "inference");
		assert_eq!(usage[1].1, "SETTLED");
		assert_eq!(usage[1].2, Some(2));
		let budget: (i64, i64) = sqlx::query_as(
			&Query::select()
				.columns(["used_tokens", "embedding_calls"].map(Alias::new))
				.from(Alias::new("generation_budgets"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			budget,
			(3, 1),
			"exact one-call settlement at {}",
			node.config.deployment
		);
		let (app, token, route) = if node.config.deployment == pair.a.config.deployment {
			(
				&pair.aa,
				&pair.token,
				format!(
					"/api/tasks/{}/remote-grants/{}/semantic",
					pair.task, pair.grant
				),
			)
		} else {
			(
				&pair.ba,
				&pair.receiver_token,
				format!("/api/executions/{}/semantic", pair.admission),
			)
		};
		let (status, view) = request(app, token, "GET", &route, Value::Null).await;
		assert_eq!(status, 200, "{view}");
		assert_eq!(view["allowance_node"], node.config.deployment);
		assert_eq!(view["allowances"].as_array().unwrap().len(), 1);
		assert_eq!(view["allowances"][0]["used_tokens"], 3);
		assert_eq!(view["allowances"][0]["embedding_calls"], 1);
		let (status, usage) = request(
			app,
			token,
			"GET",
			&format!(
				"/api/generation/acme/requests/{}/usage",
				view["allowances"][0]["request_id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{usage}");
		assert_eq!(usage["inference_attempts"], 1);
	}
	pair.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn event_polling_refuses_a_deployment_administrator_and_shows_a_subject_no_hidden_events(
	#[future(awt)]
	#[with(true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let cursor: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COALESCE(MAX(sequence),0)"))
			.from(Alias::new("events"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	let tenant = aidash_application::tenancy::TenancyScope::Tenant(
		aidash_domain::tenancy::TenantName::new("acme").unwrap(),
	);
	let mut tx = p.a.store.pool.begin(&tenant).await.unwrap();
	for _ in 0..501 {
		p.a.store
			.event(
				&mut tx,
				Some(thread),
				"test.hidden",
				json!({"secret":"hidden-burst"}),
			)
			.await
			.unwrap();
	}
	p.a.store
		.event(
			&mut tx,
			None,
			"test.visible",
			json!({"marker":"after-hidden-burst"}),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let path = format!("/api/events?after={cursor}");
	// A Deployment Administrator holds no Tenant authority: polling is refused
	// and carries no event, however many hidden pages precede a visible one.
	let (status, refused) = request(
		&p.aa,
		&common::administrator_token(&p.a.store.pool).await,
		"GET",
		&path,
		Value::Null,
	)
	.await;
	assert_eq!(status, 403, "{refused}");
	assert!(!refused.to_string().contains("secret"), "{refused}");
	// A Tenant Subject polls the same cursor and sees no hidden event.
	let (status, page) = request(
		&p.aa,
		&common::tenant_token(&p.a.store, "acme").await,
		"GET",
		&path,
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{page}");
	assert!(!page.to_string().contains("\"secret\""), "{page}");
	// The State keeps the Deployment's identity for an administrator and no Tenant event.
	let (status, state) = request(
		&p.aa,
		&common::administrator_token(&p.a.store.pool).await,
		"GET",
		"/api/state",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{state}");
	assert_eq!(state["events"], json!([]), "{state}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deployment_administrator_content_views_cannot_bypass_both_node_subject_authority(
	#[future(awt)]
	#[with(true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	for _ in 0..8 {
		p.step().await;
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
	}
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.state);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let (status, viewer) = request(
		&p.ba,
		&p.receiver_token,
		"GET",
		&format!("/api/executions/{}", p.admission),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{viewer}");
	assert_eq!(viewer["run"]["id"], p.admission.to_string());
	assert!(
		p.model.requests.lock().await[0]
			.to_string()
			.contains("ochre falcon")
	);
	for (f, app) in [(&p.a, &p.aa), (&p.b, &p.ba)] {
		for path in [
			"/api/state".to_owned(),
			"/api/events".into(),
			"/api/tasks".into(),
		] {
			// `/api/state` answers an administrator with no Tenant content; the
			// Tenant's own content routes refuse it.
			let (status, body) = request(
				app,
				&common::administrator_token(&f.store.pool).await,
				"GET",
				&path,
				Value::Null,
			)
			.await;
			let expected = if path == "/api/state" { 200 } else { 403 };
			assert_eq!(status, expected, "{path}: {body}");
			for hidden in [
				"ochre falcon",
				"Scoped remote result",
				"Scoped remote progress",
			] {
				assert!(
					!body.to_string().contains(hidden),
					"Deployment Administrator path {} {path} leaked {hidden}: {:?}",
					f.config.deployment,
					body.as_object().map(|fields| fields
						.iter()
						.filter(|(_, value)| value.to_string().contains(hidden))
						.collect::<Vec<_>>())
				);
			}
		}
		// The notification-backed stream is Tenant content: an administrator is refused
		// at connection, as on the unpaired routes.
		let response = app
			.streaming_http
			.get(app.url("/api/events/stream"))
			.bearer_auth(&common::administrator_token(&f.store.pool).await)
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 403);
	}
	for path in [
		format!("/api/threads/{}", task.thread_id),
		format!("/api/threads/{}/message-history", task.thread_id),
	] {
		assert_eq!(
			request(
				&p.aa,
				&common::administrator_token(&p.a.store.pool).await,
				"GET",
				&path,
				Value::Null
			)
			.await
			.0,
			403
		);
	}
	assert_eq!(
		request(
			&p.ba,
			&common::administrator_token(&p.b.store.pool).await,
			"GET",
			&format!("/api/executions/{}", p.admission),
			Value::Null
		)
		.await
		.0,
		403
	);
	let (status, control) = request(
		&p.ba,
		&common::administrator_token(&p.b.store.pool).await,
		"GET",
		&format!("/api/executions/{}/management?tenant=acme", p.admission),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{control}");
	let mut keys: Vec<_> = control.as_object().unwrap().keys().cloned().collect();
	keys.sort();
	assert_eq!(
		keys,
		[
			"control",
			"control_revision",
			"control_source",
			"id",
			"phase"
		],
		"the administrator reads the allowlisted metadata only"
	);
	// A receiver whose content is hidden by required Home is still stoppable
	// here, with no message to its Home Deployment.
	let operation = Uuid::new_v4().to_string();
	let before_phase = control["phase"].as_str().unwrap().to_owned();
	let stop = common::http_response(
		&p.ba,
		"POST",
		&format!("/api/executions/{}/management", p.admission),
		&[
			("authorization", &format!("Bearer {}", common::administrator_token(&p.b.store.pool).await)),
			("content-type", "application/json"),
			("idempotency-key", &operation),
		],
		json!({"tenant":"acme","action":"pause","expected_control_revision":control["control_revision"],"reason":"stop the receiver"})
			.to_string()
			.as_bytes(),
	)
	.await;
	assert_eq!(stop.status_code(), 200, "{:?}", stop.body());
	let receipt: Value = serde_json::from_slice(stop.body()).unwrap();
	let ended = ["COMPLETED", "FAILED", "CANCELLED"].contains(&before_phase.as_str());
	// A Run that has ended changes nothing; any other is paused by this stop.
	assert_eq!(
		receipt["outcome"],
		if ended { "no_op" } else { "accepted" },
		"{receipt}"
	);
	let (status, control) = request(
		&p.ba,
		&common::administrator_token(&p.b.store.pool).await,
		"GET",
		&format!("/api/executions/{}/management?tenant=acme", p.admission),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{control}");
	if !ended {
		assert_eq!(control["control"], "PAUSED");
		assert_eq!(control["control_source"], "deployment_administrator");
	}
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let artifact = snapshot
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.find(|message| message.completion.is_some())
		.unwrap();
	let (status,_)=request(&p.aa,&common::administrator_token(&p.a.store.pool).await,"POST",&format!("/api/threads/{}/semantic/entries",task.thread_id),json!({"key":"deployment-administrator-bypass","expected_revision":0,"source":{"kind":"message","id":artifact.id},"metadata":{}})).await;
	assert_eq!(status, 403);
	let (status, independent) = request(
		&p.aa,
		&common::administrator_token(&p.a.store.pool).await,
		"POST",
		"/api/threads",
		json!({"title":"Independent Deployment Administrator work","request":"Must be refused","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 403, "{independent}");
	// Required-Home content stays protected, and the Tenant's index is configured by
	// its Subject, never by a Deployment Administrator (#484).
	let index_path = format!("/api/threads/{}/semantic/index", task.thread_id);
	let (status, index) = request(&p.aa, &p.token, "GET", &index_path, Value::Null).await;
	assert_eq!(status, 200, "{index}");
	// The HTTP route takes the Thread options; the model is the Tenant's.
	let mut options = index["spec"].clone();
	options.as_object_mut().unwrap().remove("embedding");
	let update = json!({"expected_revision":index["revision"],"spec":options});
	let (status, refused) = request(
		&p.aa,
		&common::administrator_token(&p.a.store.pool).await,
		"POST",
		&index_path,
		update.clone(),
	)
	.await;
	assert_eq!(status, 403, "{refused}");
	let (status, configured) = request(&p.aa, &p.token, "POST", &index_path, update).await;
	assert_eq!(status, 200, "{configured}");
	p.close().await;
}

#[rstest::rstest]
#[case("COMPLETED", "COMPLETED", None)]
#[case("FAILED", "FAILED", None)]
#[case("CANCELLED", "STOPPED", None)]
#[case("THINKING", "EXPIRED", Some("expire"))]
#[case("THINKING", "STOPPED", Some("stop"))]
#[tokio::test]
async fn generated_foreign_terminal_runs_retain_reads_with_current_dependency_authority(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
	#[case] phase: &str,
	#[case] expected: &str,
	#[case] control: Option<&str>,
) {
	let p = scoped_pair;
	for _ in 0..8 {
		p.step().await;
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
	}
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.state);
	// Retain produced output, then seed the durable worker terminal cut. The
	// generation lifecycle and every subsequent read use the production paths.
	if phase != "COMPLETED" {
		{
			let query_bind_1 = p.admission;
			let query_bind_2 = phase;
			let query_bind_3 = common::pending(match phase {
				"THINKING" => aidash_server::domain::RunState::Thinking(Default::default()),
				"FAILED" => {
					aidash_server::domain::RunState::Failed(aidash_server::domain::TerminalState {})
				}
				"CANCELLED" => aidash_server::domain::RunState::Cancelled(
					aidash_server::domain::TerminalState {},
				),
				_ => panic!("unexpected fixture phase"),
			});
			let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(
					query_bind_1,
				)],
				aidash_server::database::lock_order::LockMode::Update,
				true,
				|update| {
					update
						.value(Alias::new("phase"), query_bind_2)
						.value(Alias::new("pending"), query_bind_3)
						.and_where(Expr::col("id").eq(Expr::value(query_bind_1)));
				},
			)
			.await
			.unwrap();
			tx.commit().await
		}
		.unwrap();
	}
	let job = &p.generation.as_ref().unwrap().1["request_id"];
	if control == Some("expire") {
		{
			let query_bind_1 = serde_json::from_value::<Uuid>(job.clone()).unwrap();
			sqlx::query(
				&Query::update()
					.table(Alias::new("generation_requests"))
					.value_expr(
						Alias::new("expires_at"),
						Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(p.b.store.pool.fixture_driver())
			.await
		}
		.unwrap();
	} else if let Some(action) = control {
		let (status, body) = request(
			&p.ba,
			&common::tenant_token(&p.b.store, "acme").await,
			"POST",
			&format!(
				"/api/generation/acme/requests/{}/control",
				job.as_str().unwrap()
			),
			json!({"action":action,"reason":"Retire an executor while retaining its journal"}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.b).await
	})
	.await
	.unwrap();
	let run = p.run().await;
	let actual: String = {
		let query_bind_1 = serde_json::from_value::<Uuid>(job.clone()).unwrap();
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("status"))
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(actual, expected);
	let catalog: (bool, i64) = {
		let query_bind_1 = &run.agent_id;
		let query_bind_2 = &run.agent_version;
		sqlx::query_as(
			&Query::select()
				.columns(["enabled", "revision"].map(Alias::new))
				.from(Alias::new("authorization_catalog"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(tenant='acme' AND entry_id=? AND entry_version=?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert!(
		!catalog.0,
		"terminal lifecycle must retire the generated executor"
	);
	let path = format!("/api/executions/{}", p.admission);
	let (status, view) = request(&p.ba, &p.receiver_token, "GET", &path, Value::Null).await;
	assert_eq!(
		status, 200,
		"terminal execution must remain readable: {view}"
	);
	assert_eq!(view["run"]["id"], json!(p.admission));
	assert_eq!(view["run"]["phase"], phase);
	assert_eq!(view["memory"], Value::Null);
	let home_path = format!("/api/threads/{}", run.thread_id);
	let (status, output) = request(&p.aa, &p.token, "GET", &home_path, Value::Null).await;
	assert_eq!(status, 200, "{output}");
	assert_eq!(output["unconfirmed"], json!([]), "{output}");
	assert!(
		output["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| {
				message["content"] == "Scoped remote result" && message["completion"].is_object()
			}),
		"{output}"
	);
	let (status, revoked) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.0"},"expected_revision":1,"enabled":false}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	assert_ne!(
		request(&p.ba, &p.receiver_token, "GET", &path, Value::Null)
			.await
			.0,
		200
	);
	let (status, restored) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.0"},"expected_revision":2,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{restored}");
	let snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: p.b.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	let mut denied = serde_json::to_value(&snapshot.bundle).unwrap();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-retired-agent-model", "effect":"deny",
		"subjects":{"ids":[aidash_domain::agent_subject(&node_of(&p.b), &run.agent_id,&run.agent_version)]},
		"actions":["model.infer"], "resources":{"kinds":["model"]}
	}));
	let (status, policy) = request(
		&p.ba,
		&common::administrator_token(&p.b.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":snapshot.revision,"bundle":denied}),
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	assert_ne!(
		request(&p.ba, &p.receiver_token, "GET", &path, Value::Null)
			.await
			.0,
		200,
		"current denies must still govern the retired executor's reads"
	);
	let (status, restored) = request(
		&p.ba,
		&common::administrator_token(&p.b.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":snapshot.revision+1,"bundle":snapshot.bundle}),
	)
	.await;
	assert_eq!(status, 200, "{restored}");
	assert_eq!(
		request(&p.ba, &p.receiver_token, "GET", &path, Value::Null)
			.await
			.0,
		200
	);
	let (status, revoked) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":run.agent_id,"version":run.agent_version},"expected_revision":catalog.1,"enabled":false}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	assert_ne!(
		request(&p.ba, &p.receiver_token, "GET", &path, Value::Null)
			.await
			.0,
		200,
		"explicit catalog revocation must supersede automatic retirement"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_cross_node_producer_cycle_terminates_and_still_requires_receiver_authority(
	#[future(awt)]
	#[with(true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	for _ in 0..8 {
		p.step().await;
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
	}
	assert_eq!(p.run().await.phase().as_str(), "COMPLETED");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let artifact = snapshot
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.find(|message| message.completion.is_some())
		.unwrap();
	// Reproduce a persisted observation cycle: A's grant reads an A Completion Message
	// produced by that grant's B Run. Such provenance must neither recurse over
	// HTTP nor suppress the receiver's current-reader check.
	{
		let query_bind_1 = p.grant;
		let query_bind_2 = task.thread_id;
		let query_bind_3 = artifact.id;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("authorization_remote_grant_reads"))
				.columns(
					[
						"grant_id",
						"thread_id",
						"resource_kind",
						"resource_id",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(Expr::cust("'message'"))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(Expr::value("acme"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(p.a.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let path = format!("/api/tasks/{}/remote-grants/{}/semantic", p.task, p.grant);
	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		request(&p.aa, &p.token, "GET", &path, Value::Null),
	)
	.await
	.expect("cross-node cycle must terminate");
	assert_eq!(status, 200, "{body}");
	let mut denied = p.receiver_policy.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({"id":"deny-cycle-read","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["run"]}}));
	assert_eq!(
		request(
			&p.ba,
			&common::administrator_token(&p.b.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":live_revision(&p.b).await,"bundle":denied})
		)
		.await
		.0,
		200
	);
	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		request(&p.aa, &p.token, "GET", &path, Value::Null),
	)
	.await
	.expect("denied cross-node cycle must also terminate");
	assert_eq!(status, 403, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/threads/{}", task.thread_id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(
		!body["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| message["completion"].is_object())
	);
	p.close().await;
}

/// #2016: a reservation asks for a budget while it holds its attempt, so a
/// budget that another attempt is charging refuses it. That refusal must delay the
/// reservation, not abort the attempt.
#[rstest::rstest]
#[tokio::test]
async fn a_busy_budget_delays_a_reservation_without_aborting_its_attempt(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
	let p = scoped_pair;
	let request: Uuid = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("request_id"))
			.from(Alias::new("generation_budgets"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	let mut other = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::query_one(
		other.as_mut(),
		LockResource::GenerationBudgets,
		vec![LockKey::Uuid(request)],
		LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("request_id"))
			.from(Alias::new("generation_budgets"))
			.and_where(Expr::col("request_id").eq(Expr::value(request)))
			.to_owned(),
	)
	.await
	.unwrap();
	let dispatches = async || -> Vec<String> {
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("state"))
				.from(Alias::new("generation_remote_dispatches"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(p.b.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	let release = async {
		// The attempt is recorded before its budget is asked for.
		while dispatches().await.is_empty() {
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
		tokio::time::sleep(std::time::Duration::from_millis(300)).await;
		other.rollback().await.unwrap();
	};
	tokio::time::timeout(std::time::Duration::from_secs(180), async {
		tokio::join!(step_to_model_request(&p, 1), release)
	})
	.await
	.expect("the reservation goes on once the budget is free");
	let states = dispatches().await;
	assert!(
		!states.is_empty() && states.iter().all(|state| state != "ABORTED"),
		"{states:?}"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn generated_home_allowance_failure_releases_only_predispatch_receiver_reservations(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	let pair = scoped_pair;
	sqlx::query(
		&Query::update()
			.table(Alias::new("generation_budgets"))
			.value(Alias::new("embedding_call_limit"), 0)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pair.a.store.pool.fixture_driver())
	.await
	.unwrap();
	for _ in 0..4 {
		pair.step().await;
		if pair.run().await.control.as_str() == "PAUSED" {
			break;
		}
	}
	let run = pair.run().await;
	assert_eq!(run.control.as_str(), "PAUSED", "{run:?}");
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		"allowance"
	);
	assert!(pair.requests.lock().await.is_empty());
	assert_eq!(
		pair.semantic.as_ref().unwrap().requests.lock().await.len(),
		4,
		"only pre-existing index embeddings are permitted"
	);
	let debit: (i64, i64) = sqlx::query_as(
		&Query::select()
			.columns(["used_tokens", "embedding_calls"].map(Alias::new))
			.from(Alias::new("generation_budgets"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pair.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(debit, (0, 0));
	let state: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("generation_remote_usage"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pair.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(state, "RELEASED");
	pair.close().await;
}

// Act: redirect an existing peer after the test mutates durable reconciliation state.
type PairFuture = futures_util::future::Shared<BoxFuture<'static, Arc<Mutex<Option<Pair>>>>>;
#[rstest::fixture]
fn pair_future(
	#[default(false)] _generated: bool,
	#[with(true, _generated)] scoped_pair: impl std::future::Future<Output = Pair> + Send + 'static,
) -> PairFuture {
	async move { Arc::new(Mutex::new(Some(scoped_pair.await))) }
		.boxed()
		.shared()
}
#[rstest::fixture]
fn status_router(
	#[default(false)] status_available: bool,
	#[from(pair_future)] pair: PairFuture,
	#[from(count_state)] inspections: Arc<AtomicUsize>,
) -> upstream_fixtures::RouterFuture {
	async move {
		let state = pair.await;
		let pair = state.lock().await;
		let p = pair.as_ref().unwrap();
		let activation = json!({"grant_id":p.grant,"admission_id":p.admission,"run_id":p.admission,"phase":"THINKING","control":"ACTIVE","error":null});
		let reply = Arc::new(upstream_fixtures::any_handler(move |request| {
			let activation = activation.clone(); let observed = inspections.clone();
			async move {
				if request.uri.path().ends_with("/scoped/execution/status") {
					return if status_available {reinhardt::Response::new(http::StatusCode::OK).with_json(&activation).unwrap()} else {reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE)};
				}
				observed.fetch_add(1, Ordering::AcqRel);
				tokio::time::sleep(std::time::Duration::from_secs(10)).await;
				reinhardt::Response::new(http::StatusCode::OK).with_json(&false).unwrap()
			}
		}));
		Arc::new(Router::new().handler_arc("/", reply.clone()).handler_arc("/{*rest}", reply))
	}.boxed().shared()
}
#[rstest::fixture]
async fn status_scenario(
	#[default(false)] _status_available: bool,
	#[from(pair_future)] pair: PairFuture,
	#[from(count_state)] inspections: Arc<AtomicUsize>,
	#[from(status_router)]
	#[with(_status_available, pair.clone(), inspections.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(upstream_fixtures::async_upstream)]
	#[with(_router.clone())]
	#[future(awt)]
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) -> (
	Pair,
	Arc<AtomicUsize>,
	Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let state = pair.await;
	let p = state.lock().await.take().unwrap();
	(p, inspections, server)
}
#[rstest::fixture]
fn reconciliation_router(
	#[from(signal_state)] entered: Arc<Notify>,
	#[from(signal_state)] release: Arc<Notify>,
) -> Arc<Router> {
	let reply = Arc::new(upstream_fixtures::any_handler(move |request| {
		let wait = release.clone();
		let reached = entered.clone();
		async move {
			assert!(
				request.uri.path().ends_with("/finalize")
					|| request.uri.path().ends_with("/cancel")
			);
			reached.notify_one();
			wait.notified().await;
			reinhardt::Response::new(http::StatusCode::OK)
				.with_json(&true)
				.unwrap()
		}
	}));
	Arc::new(
		Router::new()
			.handler_arc("/", reply.clone())
			.handler_arc("/{*rest}", reply),
	)
}
#[rstest::fixture]
async fn reconciliation_provider(
	#[from(signal_state)] entered: Arc<Notify>,
	#[from(signal_state)] release: Arc<Notify>,
	#[from(reconciliation_router)]
	#[with(entered.clone(), release.clone())]
	_router: Arc<Router>,
	#[from(upstream_fixtures::upstream)]
	#[with(_router.clone())]
	#[future(awt)]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> (
	Arc<Notify>,
	Arc<Notify>,
	Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	(entered, release, Arc::new(server))
}
/// Points the registration of the Node `node` at `endpoint`, which the Deployment
/// permits like any fixture origin. The registration keeps what it pinned.
async fn redirect_peer(f: &Federation, node: &str, endpoint: &str) {
	common::peering::permit(f, endpoint);
	let mut tx =
		aidash_server::database::scope::begin_fixture_deployment(f.store.pool.fixture_driver())
			.await
			.unwrap();
	sqlx::query(
		&Query::update()
			.table(Alias::new("node_registrations"))
			.value(Alias::new("source_endpoint"), endpoint)
			.and_where(Expr::col(Alias::new("source_node")).eq(node))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn remote_status_uses_one_deadline_and_skips_unavailable_dependencies(
	#[case] status_available: bool,
	#[from(status_scenario)]
	#[with(status_available)]
	#[future(awt)]
	status_scenario: (
		Pair,
		Arc<AtomicUsize>,
		Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	),
) {
	let (p, inspections, server) = status_scenario;
	redirect_peer(&p.a, &node_of(&p.b), &server.url).await;
	let start = tokio::time::Instant::now();
	let response = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		request(
			&p.aa,
			&p.token,
			"GET",
			&format!("/api/tasks/{}/remote-executions", p.task),
			Value::Null,
		),
	)
	.await;
	drop(server);
	let (status, body) =
		response.expect("status and dependency checks must share a bounded deadline");
	assert_eq!(status, 200, "{body}");
	assert_eq!(body[0]["unavailable"], true, "{body}");
	assert_eq!(body[0]["semantic"]["reason"], "unavailable", "{body}");
	if status_available {
		assert!(inspections.load(Ordering::Acquire) > 0);
	} else {
		assert_eq!(
			inspections.load(Ordering::Acquire),
			0,
			"an unavailable peer must not be traversed again"
		);
		assert!(start.elapsed() < std::time::Duration::from_secs(1));
	}
	p.close().await;
}

#[rstest::rstest]
#[case("finalization")]
#[case("cancellation")]
#[tokio::test]
async fn remote_reconciliation_releases_atomic_visibility_before_peer_io(
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
	#[future(awt)] reconciliation_provider: (
		Arc<Notify>,
		Arc<Notify>,
		Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	),
	#[case] kind: &str,
) {
	let p = scoped_pair;
	let local = if kind == "finalization" {
		for _ in 0..4 {
			p.step().await;
			if !p.requests.lock().await.is_empty() {
				break;
			}
		}
		assert_eq!(p.requests.lock().await.len(), 1);
		sqlx::query(
			&Query::update()
				.table(Alias::new("generation_remote_dispatches"))
				.value(Alias::new("peer_finalized"), false)
				.and_where(Expr::cust(
					"state='SETTLED' AND usage->>'purpose'='inference'",
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		&p.b
	} else {
		let intent = p.generation.as_ref().unwrap().1["intent_id"]
			.as_str()
			.unwrap();
		let (status, body) = request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/tasks/{}/remote-generation/{intent}/cancel", p.task),
			json!({}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		{
			let query_bind_1 = intent.parse::<Uuid>().unwrap();
			sqlx::query(
				&Query::update()
					.table(Alias::new("generation_remote_intents"))
					.value(Alias::new("cancel_delivered"), false)
					.value_expr(Alias::new("cancel_retry_at"), Expr::cust("NULL"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(p.a.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		&p.a
	};
	let remote = if kind == "finalization" { &p.a } else { &p.b };
	let (entered, release, server) = reconciliation_provider;
	redirect_peer(local, &node_of(remote), &server.url).await;
	let f = local.clone();
	let reconcile = tokio::spawn(async move {
		aidash_server::database::test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &f).await
		})
		.await
	});
	tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
		.await
		.unwrap();
	let mut tx = local.store.control_pool.begin(&TEST_FIXTURE).await.unwrap();
	// A participant could take the gate's exclusive lock now (ADR 0153).
	let exclusive: Result<bool, _> = aidash_server::database::lock_order::try_advisory_xact(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryVisibility,
		aidash_server::database::lock_order::LockKey::Int(71_153_001),
		vec![Expr::value(71_153_001_i64).into()],
	)
	.await;
	tx.rollback().await.unwrap();
	release.notify_one();
	let result = tokio::time::timeout(std::time::Duration::from_secs(5), reconcile)
		.await
		.unwrap()
		.unwrap();
	drop(server);
	assert!(
		matches!(exclusive, Ok(true)),
		"peer I/O must not retain the shared atomic gate: {exclusive:?}"
	);
	result.unwrap();
	let pending: i64 = if kind == "finalization" {
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("generation_remote_dispatches"))
				.and_where(Expr::cust(
					"state IN ('ABORTED','SETTLED') AND NOT peer_finalized",
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(local.store.pool.fixture_driver())
		.await
		.unwrap()
	} else {
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("generation_remote_intents"))
				.and_where(Expr::cust("cancelled AND NOT cancel_delivered"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(local.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	assert_eq!(pending, 0, "the acknowledged durable outbox must be closed");
	p.close().await;
}

#[rstest::rstest]
#[case("expired")]
#[case("disabled")]
#[tokio::test]
async fn generated_home_lineage_is_rechecked_when_semantic_memory_is_disabled(
	#[future(awt)]
	#[with(false, true)]
	scoped_pair: Pair,
	#[case] scenario: &str,
) {
	let p = scoped_pair;
	for _ in 0..4 {
		p.step().await;
		if !p.requests.lock().await.is_empty() {
			break;
		}
	}
	assert_eq!(p.requests.lock().await.len(), 1);
	assert_eq!(p.run().await.phase().as_str(), "TOOL_CALL");
	if scenario == "expired" {
		sqlx::query(
			&Query::update()
				.table(Alias::new("generation_requests"))
				.value_expr(
					Alias::new("expires_at"),
					Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
				)
				.and_where(Expr::cust("local_task_id IS NOT NULL AND status='ACTIVE'"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	} else {
		let mut spec: Value = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("spec"))
				.from(Alias::new("generation_policies"))
				.and_where(Expr::cust("tenant='acme' AND id='remote-parent'"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
		spec["enabled"] = json!(false);
		let (status, body) = request(
			&p.aa,
			&common::tenant_token(&p.a.store, "acme").await,
			"POST",
			"/api/generation/acme/policies/remote-parent",
			json!({"expected_revision":1,"spec":spec}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let still_enabled: bool = sqlx::query_scalar(&Query::select().expr(Expr::cust("COUNT(*)=1"))
		.from(Alias::new("authorization_catalog"))
		.and_where(Expr::cust("tenant='acme' AND entry_id IN (SELECT agent_id FROM generation_requests WHERE local_task_id IS NOT NULL) AND enabled"))
		.to_string(PostgresQueryBuilder)).fetch_one(p.a.store.pool.fixture_driver()).await.unwrap();
	assert!(still_enabled, "this cut must precede lifecycle retirement");
	p.step().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|message| message.content.contains("Scoped remote progress")),
		"a previously produced tool call must not run under expired/disabled Home ancestry"
	);
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "PAUSED", "{run:?}");
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		"authority",
		"{run:?}"
	);
	assert_eq!(p.requests.lock().await.len(), 1);
	p.close().await;
}

/// A real receiver `runworker` launch. Startup and Run progress are bounded
/// separately so a failure names its milestone and distinguishes an exited
/// process from a live worker whose Run stopped progressing.
struct ScopedWorkerCommand {
	command: std::process::Command,
	log: std::path::PathBuf,
	_settings_directory: tempfile::TempDir,
	_binary: Arc<ScopedWorkerBinary>,
}
/// The exact worker executable for every process one test starts.
struct ScopedWorkerBinary {
	path: std::path::PathBuf,
	_directory: tempfile::TempDir,
}
#[rstest::fixture]
fn scoped_worker_binary(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<ScopedWorkerBinary> {
	// Own the exact local executable until every child is reaped: another
	// build can replace the shared Cargo output. macOS delays the first exec
	// of each new executable file by seconds with no CPU in the child, while
	// later execs of that file start in milliseconds; one snapshot per test
	// keeps that delay out of the post-SIGKILL restart.
	#[cfg(target_os = "macos")]
	let path = {
		let snapshot = directory.path().join("aidash");
		std::fs::copy(env!("CARGO_BIN_EXE_aidash"), &snapshot)
			.expect("snapshot the exact scoped worker executable");
		snapshot
	};
	#[cfg(not(target_os = "macos"))]
	let path = std::path::PathBuf::from(env!("CARGO_BIN_EXE_aidash"));
	Arc::new(ScopedWorkerBinary {
		path,
		_directory: directory,
	})
}
#[rstest::fixture]
fn scoped_worker_command(
	#[from(pair_future)] pair: PairFuture,
	scoped_worker_binary: Arc<ScopedWorkerBinary>,
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> BoxFuture<'static, ScopedWorkerCommand> {
	async move {
		let state = pair.await;
		let pair = state.lock().await;
		let p = pair.as_ref().unwrap();
		let mut database = reqwest::Url::parse(&p.bu).unwrap();
		database
			.query_pairs_mut()
			.append_pair("options", &format!("-c application_name={}", p.bschema));
		let log = directory.path().join("worker.log");
		let output = std::fs::File::create(&log).unwrap();
		let mut command = std::process::Command::new(&scoped_worker_binary.path);
		command
			// The fixture has already migrated both databases. Starting only the
			// worker keeps crash recovery independent of another migration pass.
			.args(common::native_process_args(&p.b, "runworker"))
			.envs(common::native_process_environment(
				&p.b,
				database.as_str(),
				directory.path(),
				"runworker",
				1,
			))
			.env("AIDASH_ACTIVATION_NAMESPACE", &p.bschema)
			.env("AIDASH_ENV", "test")
			// Activation claims and deferred step recovery are logged by the
			// harness and application crates.
			.env(
				"RUST_LOG",
				"aidash_server=info,aidash_harness=info,aidash_application=info",
			)
			.stdin(std::process::Stdio::null())
			.stdout(output.try_clone().unwrap())
			.stderr(output);
		ScopedWorkerCommand {
			command,
			log,
			_settings_directory: directory,
			_binary: scoped_worker_binary,
		}
	}
	.boxed()
}
struct ScopedWorkerProcess {
	child: std::process::Child,
	spawned: std::time::Instant,
	probe: std::net::SocketAddr,
	command: ScopedWorkerCommand,
}
impl ScopedWorkerProcess {
	/// Process start through settings, database pools and system seeding, as
	/// in the other process fixtures. It precedes every Run milestone.
	const STARTUP: std::time::Duration = std::time::Duration::from_secs(60);
	/// Worker steps serve peer responses continuously: the longest gap was
	/// 19s at saturated host load, and the worker abandons a command, grant
	/// or usage call after 60s. No response for this long means a stall.
	const STALL: std::time::Duration = std::time::Duration::from_secs(60);
	/// Each milestone spans at most two worker steps and served 26-41 peer
	/// responses at both low and saturated host load; one retried semantic
	/// query raised that to 59. Beyond this bound the worker repeats work,
	/// such as in a retry loop, rather than progressing slowly.
	const PEER_RESPONSES: usize = 120;
	const LOG_LINES: usize = 40;

	// Process primitive used by the initial fixture and by the explicit restart Act.
	fn spawn(mut command: ScopedWorkerCommand) -> Self {
		// Readiness uses the production probe listener, which cannot inherit a
		// descriptor. Reserve its port just before each spawn: a port reserved
		// when the restart command is built stays released for the whole
		// initial Run, and another process can take it.
		let probe = std::net::TcpListener::bind("127.0.0.1:0")
			.unwrap()
			.local_addr()
			.unwrap();
		let child = command
			.command
			.env("AIDASH_PROBE_LISTEN", probe.to_string())
			.spawn()
			.unwrap();
		Self {
			child,
			spawned: std::time::Instant::now(),
			probe,
			command,
		}
	}
	/// Process state and a bounded tail of this worker's own log.
	fn report(&mut self) -> String {
		let state = match self.child.try_wait() {
			Ok(Some(status)) => format!("exited ({status})"),
			Ok(None) => format!("alive (pid {})", self.child.id()),
			Err(error) => format!("unobservable ({error})"),
		};
		let log = std::fs::read_to_string(&self.command.log).unwrap_or_default();
		let lines: Vec<&str> = log.lines().collect();
		let tail = lines[lines.len().saturating_sub(Self::LOG_LINES)..]
			.iter()
			.map(|line| line.chars().take(400).collect::<String>())
			.collect::<Vec<_>>()
			.join("\n");
		format!(
			"worker {state} {:.1?} after spawn; last {} of {} log lines:\n{tail}",
			self.spawned.elapsed(),
			lines.len().min(Self::LOG_LINES),
			lines.len()
		)
	}
	/// Run milestones are measured only after the process can claim work.
	/// `/ready` covers only database connectivity: the probe listener starts
	/// before the runtime tasks, so the worker slot's activation startup
	/// recovery is awaited from the log, as in the other worker process
	/// fixtures. That pass completes with the broker transport or in its
	/// database fallback, and either way the slot can then claim the Run.
	async fn ready(&mut self, http_client: &reqwest::Client) {
		let mut probed = false;
		loop {
			assert!(
				self.child.try_wait().unwrap().is_none(),
				"scoped worker exited before readiness: {}",
				self.report()
			);
			if !probed {
				probed = http_client
					.get(format!("http://{}/ready", self.probe))
					.timeout(std::time::Duration::from_millis(500))
					.send()
					.await
					.is_ok_and(|response| response.status().is_success());
			}
			let log = std::fs::read_to_string(&self.command.log).unwrap_or_default();
			if probed && log.contains("activation startup recovery complete") {
				break;
			}
			assert!(
				self.spawned.elapsed() < Self::STARTUP,
				"scoped worker did not become ready: {}",
				self.report()
			);
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
		eprintln!(
			"scoped worker {} ready {:.1?} after spawn",
			self.child.id(),
			self.spawned.elapsed()
		);
	}
	/// Wait for one Run milestone while this process remains alive and its
	/// active Run keeps serving bounded peer work.
	async fn until(&mut self, p: &Pair, milestone: &str, mut reached: impl AsyncFnMut() -> bool) {
		let started = std::time::Instant::now();
		let baseline = p.peers.served();
		loop {
			let served = p.peers.served() - baseline;
			if reached().await {
				eprintln!(
					"scoped worker {} reached {milestone} in {:.1?} after {served} peer responses",
					self.child.id(),
					started.elapsed()
				);
				return;
			}
			if self.child.try_wait().unwrap().is_some() {
				panic!(
					"{milestone}: worker exited after {served} peer responses; {}\n{}",
					run_progress(p).await,
					self.report()
				);
			}
			if run_state(p).await.1 == "PAUSED" {
				panic!(
					"{milestone}: Run paused after {served} peer responses; {}\n{}",
					run_progress(p).await,
					self.report()
				);
			}
			let idle = p.peers.idle(started);
			if idle >= Self::STALL {
				panic!(
					"{milestone}: live worker stalled; no peer response for {idle:.1?} after {served} in {:.1?}; {}\n{}",
					started.elapsed(),
					run_progress(p).await,
					self.report()
				);
			}
			if served > Self::PEER_RESPONSES {
				panic!(
					"{milestone}: live worker repeated work; not reached after {served} peer responses in {:.1?}; {}\n{}",
					started.elapsed(),
					run_progress(p).await,
					self.report()
				);
			}
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	}
}
/// Both launches share one executable snapshot, so the post-SIGKILL restart
/// reuses a file that has already been executed once.
#[rstest::fixture]
async fn running_scoped_pair(
	#[from(pair_future)]
	#[with(true)]
	pair: PairFuture,
	#[from(scoped_worker_binary)] _binary: Arc<ScopedWorkerBinary>,
	#[from(scoped_worker_command)]
	#[with(pair.clone(),_binary.clone())]
	#[future(awt)]
	initial: ScopedWorkerCommand,
	#[from(scoped_worker_command)]
	#[with(pair.clone(),_binary.clone())]
	#[future(awt)]
	restart: ScopedWorkerCommand,
) -> (Pair, ScopedWorkerProcess, ScopedWorkerCommand) {
	let state = pair.await;
	let p = state.lock().await.take().unwrap();
	p.model.hold.store(true, Ordering::Release);
	(p, ScopedWorkerProcess::spawn(initial), restart)
}
impl Drop for ScopedWorkerProcess {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}
/// Phase and control only: this test runtime also serves every peer call,
/// and decoding the whole Run on each poll would compete with that work.
async fn run_state(p: &Pair) -> (String, String) {
	sqlx::query_as(
		&Query::select()
			.columns(["phase", "control"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(p.admission)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap()
}
/// Durable Run progress and activation claims, without the Run context.
async fn run_progress(p: &Pair) -> String {
	let run = p.run().await;
	let claims: (i64, Option<i64>, Option<f64>) = {
		let query_bind_1 = p.admission;
		sqlx::query_as(
			&Query::select()
				.expr(Expr::cust("COUNT(claimed_at)"))
				.expr(Expr::cust(
					"(ARRAY_AGG(worker_pid ORDER BY claimed_at DESC NULLS LAST))[1]",
				))
				.expr(Expr::cust(
					"EXTRACT(EPOCH FROM CLOCK_TIMESTAMP()-MAX(claimed_at))::float8",
				))
				.from(Alias::new("run_activations"))
				.and_where(Expr::col("run_id").eq(Expr::value(query_bind_1)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let lease_until: Option<chrono::DateTime<chrono::Utc>> =
		sqlx::query_scalar("SELECT until FROM run_leases WHERE run_id = $1")
			.bind(p.admission)
			.fetch_optional(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
	let now = chrono::Utc::now();
	format!(
		"run phase={} control={} step={} revision={} updated {:.1}s ago, lease_owner={:?} lease_remaining={:?}s, lease_recoveries={}, error={:?}, retry={:?}; activation claims={} last_pid={:?} last_claim {:?}s ago; peer responses={} last {:.1?} ago; provider requests={}",
		run.phase().as_str(),
		run.control.as_str(),
		run.step,
		run.revision,
		(now - run.updated_at).as_seconds_f64(),
		run.lease_owner,
		lease_until.map(|until| (until - now).as_seconds_f64()),
		run.recovery.lease_recoveries,
		run.causes,
		run.recovery.retry,
		claims.0,
		claims.1,
		claims.2,
		p.peers.served(),
		p.peers.idle(p.peers.origin),
		p.requests.lock().await.len(),
	)
}

#[rstest::rstest]
#[tokio::test]
async fn process_sigkill_preserves_remote_receipt_and_uncertain_origin_charges(
	#[future(awt)] running_scoped_pair: (Pair, ScopedWorkerProcess, ScopedWorkerCommand),
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) {
	let (p, mut worker, restart) = running_scoped_pair;
	worker.ready(&http_client).await;
	worker
		.until(&p, "initial inference arrival", async || {
			!p.requests.lock().await.is_empty()
		})
		.await;
	drop(worker); // Actual SIGKILL. No worker cleanup or settlement runs.
	let old_attempt: Uuid = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("attempt_id"))
			.from(Alias::new("generation_remote_dispatches"))
			.and_where(Expr::cust(
				"state='DISPATCHED' AND usage->>'purpose'='inference'",
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	let before = p.run().await;
	let before_receipts: i64 = {
		let query_bind_1 = p.admission;
		sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("semantic_remote_receipts"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		before_receipts, 1,
		"receipt must have survived before inference HTTP"
	);
	for node in [&p.a, &p.b] {
		let state: String = {
			let query_bind_1 = old_attempt;
			sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("state"))
					.from(Alias::new("generation_remote_usage"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(attempt_id=?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(node.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		assert_eq!(state, "RESERVED");
	}
	p.model.hold.store(false, Ordering::Release);
	p.model.release.notify_one();
	// Advance only the dead process's lease, retaining the original durable
	// attempt and fencing. Recovery otherwise waits the production lease delay.
	{
		let query_bind_1 = p.admission;
		sqlx::query(
			&Query::update()
				.table(Alias::new("run_leases"))
				.value_expr(
					Alias::new("until"),
					Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.execute(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	// Act: replace the killed worker after preserving its durable receipt and advancing its lease.
	let mut worker = ScopedWorkerProcess::spawn(restart);
	worker.ready(&http_client).await;
	worker
		.until(&p, "recovered inference arrival", async || {
			p.requests.lock().await.len() >= 2
		})
		.await;
	worker
		.until(
			&p,
			"same remote Run completion under its original admission",
			async || run_state(&p).await.0 == "COMPLETED",
		)
		.await;
	drop(worker);
	let after = p.run().await;
	assert_eq!(after.id, before.id);
	assert_eq!(after.task_id, before.task_id);
	assert_eq!(after.agent_id, before.agent_id);
	assert_eq!(p.requests.lock().await.len(), 2);
	assert_eq!(
		p.semantic.as_ref().unwrap().requests.lock().await.len(),
		5,
		"persisted receipt replay must not embed the same boundary again"
	);
	for node in [&p.a, &p.b] {
		let usages: Vec<(Uuid, String, Option<i64>)> = sqlx::query_as(
			&Query::select()
				.columns(["attempt_id", "state", "reported_tokens"].map(Alias::new))
				.from(Alias::new("generation_remote_usage"))
				.and_where(Expr::cust("purpose='inference'"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(usages.len(), 2);
		let old = usages.iter().find(|usage| usage.0 == old_attempt).unwrap();
		assert_eq!(old.1, "RESERVED");
		assert_eq!(old.2, None);
		let new = usages.iter().find(|usage| usage.0 != old_attempt).unwrap();
		assert_eq!(new.1, "SETTLED");
		assert_eq!(new.2, Some(2));
		let used: i64 = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("used_tokens"))
				.from(Alias::new("generation_budgets"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(used, 3, "only reported usage is charged at each origin");
	}
	let state: String = {
		let query_bind_1 = old_attempt;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("state"))
				.from(Alias::new("generation_remote_dispatches"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(attempt_id=?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(state, "DISPATCHED");
	p.close().await;
}

#[rstest::rstest]
#[case("missing_usage", false)]
#[case("malformed_usage", false)]
#[case("overreported_usage", false)]
#[case("wrong_model", true)]
#[case("wrong_dimensions", true)]
#[case("oversized_response", true)]
#[tokio::test]
async fn generated_remote_embedding_validates_contract_and_retains_uncertain_charge(
	#[case] fault: &str,
	#[case] rejected: bool,
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let mut response = json!({"model":"home-vector","data":[{"index":0,"embedding":[1.0,0.0,0.0]}],"usage":{"prompt_tokens":1,"total_tokens":1}});
	match fault {
		"missing_usage" => {
			response.as_object_mut().unwrap().remove("usage");
		}
		"malformed_usage" => response["usage"] = json!({"prompt_tokens":-1,"total_tokens":-1}),
		"overreported_usage" => {
			response["usage"] = json!({"prompt_tokens":99999999,"total_tokens":99999999})
		}
		"wrong_model" => response["model"] = json!("unapproved-model"),
		"wrong_dimensions" => response["data"][0]["embedding"] = json!([1.0]),
		"oversized_response" => response["padding"] = json!("x".repeat(1_048_577)),
		_ => unreachable!(),
	}
	*p.semantic.as_ref().unwrap().response.lock().await = Some(response);
	p.step().await;
	p.step().await;
	let run = p.run().await;
	if rejected {
		assert_eq!(run.control.as_str(), "PAUSED", "{fault}: {run:?}");
		assert_eq!(
			serde_json::to_value(run.recovery.semantic_reason).unwrap(),
			"provider_contract",
			"{fault}: {run:?}"
		);
		assert!(p.requests.lock().await.is_empty());
	} else {
		assert_eq!(run.control.as_str(), "ACTIVE", "{fault}: {run:?}");
		assert_eq!(p.requests.lock().await.len(), 1);
	}
	let calls = p.semantic.as_ref().unwrap().requests.lock().await;
	assert_eq!(calls.len(), 5);
	let embedding_tokens = if fault == "overreported_usage" {
		99999999
	} else {
		0
	};
	drop(calls);
	for node in [&p.a, &p.b] {
		let budget: (i64, i64) = sqlx::query_as(
			&Query::select()
				.columns(["used_tokens", "embedding_calls"].map(Alias::new))
				.from(Alias::new("generation_budgets"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(node.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			budget,
			(embedding_tokens + if rejected { 0 } else { 2 }, 1),
			"{fault} {}",
			node.config.deployment
		);
	}
	p.close().await;
}

#[rstest::rstest]
#[case("receiver_calls")]
#[case("home_catalog")]
#[case("receiver_expiry")]
#[tokio::test]
async fn generated_remote_prerequisites_stop_before_embedding_dispatch(
	#[case] fault: &str,
	#[future(awt)]
	#[with(true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	match fault {
		"receiver_calls" => {
			sqlx::query(
				&Query::update()
					.table(Alias::new("generation_budgets"))
					.value(Alias::new("embedding_call_limit"), 0)
					.to_string(PostgresQueryBuilder),
			)
			.execute(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		"home_catalog" => {
			assert_eq!(request(&p.aa, &p.token, "POST", "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"home-embedding","version":"1.0.0"},"expected_revision":1,"enabled":false})).await.0, 200);
		}
		"receiver_expiry" => {
			sqlx::query(
				&Query::update()
					.table(Alias::new("generation_requests"))
					.value_expr(
						Alias::new("expires_at"),
						Expr::cust("CLOCK_TIMESTAMP()-INTERVAL '1 second'"),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		_ => unreachable!(),
	}
	for _ in 0..3 {
		p.step().await;
		if p.run().await.control.as_str() == "PAUSED" {
			break;
		}
	}
	let run = p.run().await;
	assert_eq!(run.control.as_str(), "PAUSED", "{fault}: {run:?}");
	assert_ne!(run.phase().as_str(), "FAILED");
	assert!(p.requests.lock().await.is_empty());
	assert_eq!(
		p.semantic.as_ref().unwrap().requests.lock().await.len(),
		4,
		"no query embedding may dispatch"
	);
	p.close().await;
}

impl Drop for Pair {
	fn drop(&mut self) {
		// Preserve task ownership if a contract assertion fails or is cancelled.
		for server in &self.servers {
			server.abort();
		}
	}
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _, SimpleExpr};

#[rstest::fixture]
fn values_state() -> Arc<Mutex<Vec<Value>>> {
	Arc::new(Mutex::new(Vec::new()))
}
#[rstest::fixture]
fn bool_state() -> Arc<AtomicBool> {
	Arc::new(AtomicBool::new(false))
}
#[rstest::fixture]
fn signal_state() -> Arc<Notify> {
	Arc::new(Notify::new())
}
#[rstest::fixture]
fn count_state() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}
#[rstest::fixture]
fn reservation_state() -> Arc<Mutex<Option<ReservationCheck>>> {
	Arc::new(Mutex::new(None))
}
#[rstest::fixture]
fn reply_state() -> Arc<Mutex<Option<String>>> {
	Arc::new(Mutex::new(None))
}
#[rstest::fixture]
fn response_state() -> Arc<Mutex<Option<Value>>> {
	Arc::new(Mutex::new(None))
}
#[rstest::fixture]
fn recovery_directory(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<tempfile::TempDir> {
	Arc::new(directory)
}
#[rstest::fixture]
fn model_script(
	#[from(values_state)] requests: Arc<Mutex<Vec<Value>>>,
	#[from(bool_state)] hold: Arc<AtomicBool>,
	#[from(signal_state)] entered: Arc<Notify>,
	#[from(signal_state)] release: Arc<Notify>,
	#[from(reservation_state)] reservations: Arc<Mutex<Option<ReservationCheck>>>,
) -> ModelScript {
	ModelScript {
		requests,
		hold,
		entered,
		release,
		reservations,
		selected_attachment: Arc::new(Mutex::new(None)),
		extra_tool_rounds: Arc::new(AtomicUsize::new(0)),
		material_calls: Default::default(),
	}
}
#[rstest::fixture]
fn model_router(model_script: ModelScript) -> Arc<Router> {
	let model_app=reinhardt::test::stub::StubRouter::new()
.route("/v1/models/fixture/endpoints", http::Method::GET, reply(|_request:reinhardt::Request| async {reinhardt::Response::ok().with_json(&json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"fixture/verified","context_length":128000}]}})).unwrap()}))
// The fixture route is strict zero data retention: a missing
// `safety_retention` counts as Safety Retention, which a remote admission
// that assumes the strictest policy refuses (#961).
.route("/v1/endpoints/zdr", http::Method::GET, reply(|_request:reinhardt::Request| async {reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"fixture","tag":"fixture/verified","safety_retention":false}]})).unwrap()}))
.route("/v1/chat/completions", http::Method::POST, reply({let script=model_script.clone();move |request:reinhardt::Request| {let script=script.clone();let input=request.json::<Value>().unwrap();async move {
        let check=script.reservations.lock().await.clone();
        if let Some(check)=check {check.before_http().await;}
        let mut calls=script.requests.lock().await;
        calls.push(input);
        let count=calls.len(); drop(calls); script.entered.notify_one(); if script.hold.load(Ordering::Acquire) {script.release.notified().await;}
        let selected = script.selected_attachment.lock().await.clone();
        let material_call = script.material_calls.lock().await.pop_front();
        let message=if let Some((name, arguments))=material_call {
            json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("material-{count}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]})
        } else if let Some(id)=selected.filter(|_| count <= 2) {
            let (name, arguments) = if count == 1 { ("thread_observe", json!({})) } else { ("thread_read", json!({"kind":"attachment", "id":id, "representation":"model_input"})) };
            json!({"role":"assistant","content":if count == 2 { Some("Image selected") } else { None },"tool_calls":[{"id":format!("media-{count}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]})
        } else if count<=1+script.extra_tool_rounds.load(Ordering::Acquire) {json!({"role":"assistant","content":null,"tool_calls":[{"id":if count==1 {"note".to_owned()} else {format!("note-{count}")},"type":"function","function":{"name":"thread_message","arguments":"{\"content\":\"Scoped remote progress\"}"}}]})} else {json!({"role":"assistant","content":"Scoped remote result"})};
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":if message.get("tool_calls").is_some(){"tool_calls"}else{"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
    }}}))
.into_server_router();
	Arc::new(model_app)
}
#[rstest::fixture]
fn scoped_runtime(
	#[default(false)] memory: bool,
	#[default("aidash://execution-test")] node: &str,
	#[from(upstream_fixtures::fixed_listener)] listener: upstream_fixtures::ListenerFuture,
	#[from(recovery_directory)] directory: Arc<tempfile::TempDir>,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	let node = aidash_domain::nodes::DeploymentId::parse(node).unwrap();
	async move {
		let mut owner = runtime.await;
		let f = &mut owner.federation;
		f.config.deployment = node.clone();
		f.store.deployment = node.clone();
		f.config.endpoint = format!("http://{}", listener.await.local_addr().unwrap());
		if memory {
			f.store = aidash_server::semantic::services::memory_recovery::initialize(
				&f.store,
				directory.path().to_owned(),
			)
			.await
			.unwrap();
		}
		f.registry = aidash_server::registry::Registry::new(f.store.pool.clone(), &node)
			.unwrap()
			.with_keyless_origins(f.store.keyless.clone());
		owner
	}
	.boxed()
	.shared()
}

#[derive(Clone)]
struct EmbeddingProvider {
	requests: Arc<Mutex<Vec<Value>>>,
	failing: Arc<AtomicBool>,
	reservations: Arc<Mutex<Option<ReservationCheck>>>,
	response: Arc<Mutex<Option<Value>>>,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
}
#[rstest::fixture]
fn embedding_router(
	#[from(values_state)] requests: Arc<Mutex<Vec<Value>>>,
	#[from(bool_state)] failing: Arc<AtomicBool>,
	#[from(reservation_state)] reservations: Arc<Mutex<Option<ReservationCheck>>>,
	#[from(response_state)] response: Arc<Mutex<Option<Value>>>,
) -> Arc<Router> {
	let embedding_app = reinhardt::test::stub::StubRouter::new()
.route("/v1/embeddings", http::Method::POST, reply(move |request:reinhardt::Request| {let requests=requests.clone();let failing=failing.clone();let reservations=reservations.clone();let response=response.clone();let headers=request.headers.clone();let body=request.json::<Value>().unwrap();async move {
		assert!(!headers.contains_key(http::header::AUTHORIZATION), "an unsigned provider must not receive the subject or peer bearer");
        let check=reservations.lock().await.clone();
        if let Some(check)=check {check.before_http().await;}
		requests.lock().await.push(body.clone());
        if failing.load(Ordering::Acquire) {
            return reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE).with_json(&json!({"error":"fixture outage"})).unwrap();
        }
		if let Some(value) = response.lock().await.clone() { return reinhardt::Response::ok().with_json(&value).unwrap(); }
        reinhardt::Response::ok().with_json(&json!({"model":body["model"],"data":[{"index":0,"embedding":[1.0,0.0,0.0]}],"usage":{"prompt_tokens":1,"total_tokens":1}})).unwrap()
	}})).into_server_router();
	Arc::new(embedding_app)
}
#[rstest::fixture]
fn embedding_provider(
	#[from(values_state)] requests: Arc<Mutex<Vec<Value>>>,
	#[from(bool_state)] failing: Arc<AtomicBool>,
	#[from(reservation_state)] reservations: Arc<Mutex<Option<ReservationCheck>>>,
	#[from(response_state)] response: Arc<Mutex<Option<Value>>>,
	#[from(embedding_router)]
	#[with(requests.clone(),failing.clone(),reservations.clone(),response.clone())]
	_router: Arc<Router>,
	#[from(upstream_fixtures::async_upstream)]
	#[with(futures_util::future::ready(_router.clone()).boxed().shared())]
	server: upstream_fixtures::UpstreamFuture,
) -> BoxFuture<'static, EmbeddingProvider> {
	async move {
		EmbeddingProvider {
			requests,
			failing,
			reservations,
			response,
			server: server.await,
		}
	}
	.boxed()
}

#[derive(Clone)]
struct ScopedModel {
	state: ModelScript,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
}
#[rstest::fixture]
fn scoped_model(
	model_script: ModelScript,
	#[from(model_router)]
	#[with(model_script.clone())]
	router: Arc<Router>,
	#[from(upstream_fixtures::ready_router)]
	#[with(router.clone())]
	ready: upstream_fixtures::RouterFuture,
	#[from(upstream_fixtures::async_upstream)]
	#[with(ready.clone())]
	server: upstream_fixtures::UpstreamFuture,
) -> BoxFuture<'static, ScopedModel> {
	async move {
		let _ = (router, ready);
		ScopedModel {
			state: model_script,
			server: server.await,
		}
	}
	.boxed()
}
#[derive(Clone)]
struct ScopedApplication {
	application: common::ApplicationFixture,
	directory: Arc<tempfile::TempDir>,
	listener: upstream_fixtures::ListenerFuture,
}
type ScopedApplicationFuture = futures_util::future::Shared<BoxFuture<'static, ScopedApplication>>;
#[rstest::fixture]
fn scoped_application(
	#[default(false)] _memory: bool,
	#[default("aidash://execution-test")] _node: &str,
	#[from(recovery_directory)] directory: Arc<tempfile::TempDir>,
	#[from(upstream_fixtures::fixed_listener)] listener: upstream_fixtures::ListenerFuture,
	#[from(scoped_runtime)]
	#[with(_memory,_node,listener.clone(),directory.clone())]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	// A Thread read can perform several live peer checks under coverage.
	#[with(aidash_server::http::Settings { timeout: std::time::Duration::from_secs(120), ..aidash_server::http::Settings::from_env().unwrap_or_default() },aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),runtime.clone())]
	application: common::ApplicationFuture,
) -> ScopedApplicationFuture {
	async move {
		drop(runtime);
		ScopedApplication {
			application: application.await,
			directory,
			listener,
		}
	}
	.boxed()
	.shared()
}
struct SourceReplyMiddleware(Arc<Mutex<Option<String>>>);
#[async_trait::async_trait]
impl reinhardt::Middleware for SourceReplyMiddleware {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		let semantic = request.uri.path().ends_with("/scoped/semantic/query");
		let admissions = request.uri.path() == "/federation/v0.1/scoped/execution/admissions";
		let activate = request
			.uri
			.path()
			.starts_with("/federation/v0.1/scoped/execution/admissions/")
			&& request.uri.path().ends_with("/activate");
		let control = request
			.uri
			.path()
			.starts_with("/federation/v0.1/scoped/execution/admissions/")
			&& request.uri.path().ends_with("/control");
		if !semantic
			&& !admissions
			&& !activate
			&& !control
			&& !request.uri.path().ends_with("/scoped/execution/commands")
		{
			return next.handle(request).await;
		}
		let input: Value = request.json().unwrap();
		if admissions {
			let nondelivered_node = {
				let mut wanted = self.0.lock().await;
				let node = wanted
					.as_deref()
					.and_then(|v| v.strip_prefix("execution.admissions.nondelivered:"))
					.map(str::to_owned);
				if node.is_some() {
					wanted.take();
				}
				node
			};
			if let Some(node) = nondelivered_node {
				return Ok(
					reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE)
						.with_json(&json!({
							"error": "Node could not be reached",
							"code": "node_unreachable",
							"node": node,
							"after_effect": false,
						}))
						.unwrap(),
				);
			}
		}
		let matches_wanted = |v: &str| {
			if semantic {
				v == "semantic.query"
			} else if admissions {
				v == "execution.admissions"
			} else if activate {
				v == "execution.activate"
			} else if control {
				v == "execution.control"
			} else {
				input["operation"] == v
			}
		};
		let lose = self.0.lock().await.as_deref().is_some_and(matches_wanted);
		let response = next.handle(request).await?;
		if lose && response.status.is_success() {
			let mut wanted = self.0.lock().await;
			if wanted.as_deref().is_some_and(matches_wanted) {
				wanted.take();
				return Ok(
					reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE)
						.with_json(&json!({"error":"fixture lost a committed reply"}))
						.unwrap(),
				);
			}
		}
		Ok(response)
	}
}
/// Optional fault and observation middleware for a scoped peer's production routes.
#[derive(Clone, Default)]
struct RouterObservers {
	reply: Option<Arc<Mutex<Option<String>>>>,
	activity: Option<Arc<PeerActivity>>,
}
#[rstest::fixture]
fn peer_activity() -> Arc<PeerActivity> {
	Arc::new(PeerActivity::new())
}
#[rstest::fixture]
fn scoped_router(
	scoped_application: ScopedApplicationFuture,
	#[default(RouterObservers::default())] observers: RouterObservers,
) -> upstream_fixtures::RouterFuture {
	async move {
		let owner = scoped_application.await;
		// reinhardt-web#6673: apply fault middleware to production routes directly, preserving HEAD.
		let mut router = aidash_server::routes()
			.into_server()
			.with_di_context(owner.application.application.context.clone());
		if let Some(reply) = observers.reply {
			router = router.with_middleware(SourceReplyMiddleware(reply));
		}
		if let Some(activity) = observers.activity {
			router = router.with_middleware(PeerActivityMiddleware(activity));
		}
		Arc::new(router)
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn scoped_listener(
	scoped_application: ScopedApplicationFuture,
) -> upstream_fixtures::ListenerFuture {
	async move { scoped_application.await.listener.await }
		.boxed()
		.shared()
}
struct ScopedPeer {
	application: ScopedApplication,
	server: upstream_fixtures::FixedServerGuard,
}
struct ScopedInfrastructure {
	model_state: ModelScript,
	model_server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	drop_reply: Arc<Mutex<Option<String>>>,
	peers: Arc<PeerActivity>,
	source: ScopedPeer,
	receiver: ScopedPeer,
	embedding_provider: BoxFuture<'static, EmbeddingProvider>,
}
mod scoped_peer_composition {
	// rstest 0.26.1 does not copy function-level allows onto generated partial_N functions.
	// Each peer fixture threads the node shape flags to its runtime explicitly.
	#![allow(clippy::too_many_arguments)]
	use super::*;
	#[rstest::fixture]
	pub(super) fn scoped_peer(
		#[default(false)] _memory: bool,
		#[default("aidash://execution-test")] _node: &str,
		#[default(RouterObservers::default())] _observers: RouterObservers,
		#[from(scoped_application)]
		#[with(_memory, _node)]
		application: ScopedApplicationFuture,
		#[from(scoped_router)]
		#[with(application.clone(),_observers.clone())]
		router: upstream_fixtures::RouterFuture,
		#[from(scoped_listener)]
		#[with(application.clone())]
		listener: upstream_fixtures::ListenerFuture,
		#[from(upstream_fixtures::fixed_upstream)]
		#[with(None,listener.clone(),router.clone())]
		server: BoxFuture<'static, upstream_fixtures::FixedServerGuard>,
	) -> BoxFuture<'static, ScopedPeer> {
		async move {
			let _ = (router, listener);
			ScopedPeer {
				application: application.await,
				server: server.await,
			}
		}
		.boxed()
	}
	#[rstest::fixture]
	pub(super) fn scoped_infrastructure(
		#[default(false)] _memory: bool,
		scoped_model: BoxFuture<'static, ScopedModel>,
		#[from(reply_state)] drop_reply: Arc<Mutex<Option<String>>>,
		#[from(peer_activity)] peers: Arc<PeerActivity>,
		#[from(scoped_peer)]
		#[with(_memory,"aidash://execution-test",RouterObservers{reply:Some(drop_reply.clone()),activity:Some(peers.clone())})]
		source: BoxFuture<'static, ScopedPeer>,
		#[from(scoped_peer)]
		#[with(_memory,"aidash://scoped-receiver",RouterObservers{reply:Some(drop_reply.clone()),activity:Some(peers.clone())})]
		receiver: BoxFuture<'static, ScopedPeer>,
		embedding_provider: BoxFuture<'static, EmbeddingProvider>,
	) -> BoxFuture<'static, ScopedInfrastructure> {
		async move {
			let model = scoped_model.await;
			ScopedInfrastructure {
				model_state: model.state,
				model_server: model.server,
				drop_reply,
				peers,
				source: source.await,
				receiver: receiver.await,
				embedding_provider,
			}
		}
		.boxed()
	}
}
use scoped_peer_composition::scoped_infrastructure;

#[rstest::rstest]
#[tokio::test]
async fn remote_human_continuations_survive_retries_and_restart_without_a_shadow_run(
	#[future(awt)] scoped_pair: Pair,
	#[from(signal_state)] source_notify: Arc<Notify>,
	#[from(signal_state)] receiver_notify: Arc<Notify>,
) {
	let mut p = scoped_pair;
	p.step().await;
	let home = Home::new(p.b.clone(), p.run().await);
	let key = format!("{}:binding-human", p.admission);
	let prompt = "Proceed with the saved task? ".repeat(2_300);
	*p.drop_reply.lock().await = Some("human_request".into());
	assert!(
		aidash_server::database::test_root(async |outside| home
			.human_request(outside, "QUESTION", &prompt, &key)
			.await)
		.await
		.is_err()
	);
	let saved = aidash_server::database::test_root(async |outside| {
		home.human_request(outside, "QUESTION", &prompt, &key).await
	})
	.await
	.unwrap();
	assert_eq!(saved.prompt, prompt);
	assert_eq!(saved.run_id, p.admission);
	assert_eq!(
		saved.thread_id,
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.thread_id
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| home
			.human_request(outside, "QUESTION", &prompt, &key)
			.await)
		.await
		.unwrap()
		.id,
		saved.id
	);
	assert!(
		aidash_server::database::test_root(async |outside| home
			.human_request(outside, "QUESTION", "Changed input", &key)
			.await)
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.run(outside, &TEST_FIXTURE, p.admission)
			.await)
		.await
		.is_err(),
		"Home must not create a shadow execution Run"
	);
	// The model guard lives in providers; both peer transports must stop before rebinding.
	for server in p.servers.drain(..) {
		server.shutdown().await;
	}
	reconnect(&mut p.a, source_notify).await;
	reconnect(&mut p.b, receiver_notify).await;
	// Act: rebuild peers over their durable journals after stopping the transports.
	p.aa = common::application(p.a.clone()).await;
	p.ba = common::application(p.b.clone()).await;
	for (f, application) in [(&p.a, p.aa.clone()), (&p.b, p.ba.clone())] {
		let router = aidash_server::routes()
			.into_server()
			.with_di_context(application.context.clone())
			.with_middleware(SourceReplyMiddleware(p.drop_reply.clone()));
		let endpoint = reqwest::Url::parse(&f.config.endpoint).unwrap();
		let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
			.await
			.unwrap();
		// Act: restart the production transport at its original address.
		p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
			Arc::new(listener),
			Arc::new(router),
			Some(application.context.clone()),
		));
	}
	let home = Home::new(p.b.clone(), p.run().await);
	assert_eq!(
		aidash_server::database::test_root(async |outside| home
			.human_request_by_id(outside, saved.id)
			.await)
		.await
		.unwrap()
		.id,
		saved.id
	);
	let projection = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		Value::Null,
	)
	.await;
	assert_eq!(projection.0, 200, "{}", projection.1);
	assert_eq!(projection.1[0]["human_requests"][0]["id"], json!(saved.id));
	let events: Vec<Value> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("data"))
			.from(Alias::new("events"))
			.and_where(Expr::col(Alias::new("kind")).eq("task.remote_human_requested"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		events.len(),
		1,
		"idempotent retries must not duplicate notifications"
	);
	assert_eq!(events[0]["task_id"], json!(p.task));
	assert_eq!(events[0]["request_id"], json!(saved.id));
	let answer_path = format!(
		"/api/tasks/{}/remote-grants/{}/human-requests/answer",
		p.task, p.grant
	);
	let (status, answered) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":saved.id,"response":{"answer":"Continue"}}),
	)
	.await;
	assert_eq!(status, 200, "{answered}");
	assert_eq!(
		aidash_server::database::test_root(async |outside| home
			.human_request_by_id(outside, saved.id)
			.await)
		.await
		.unwrap()
		.response,
		Some(json!({"answer":"Continue"}))
	);
	let approval = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"APPROVAL_REQUIRED",
			"Approve this exact saved operation?",
			"binding-approval",
		)
		.await
	})
	.await
	.unwrap();
	let response = json!({"approved":true});
	let input = json!({"id":approval.id,"response":response});
	let first = request(&p.aa, &p.token, "POST", &answer_path, input.clone()).await;
	assert_eq!(first.0, 200, "{}", first.1);
	assert_eq!(
		request(&p.aa, &p.token, "POST", &answer_path, input).await,
		first
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| home
			.human_request_by_id(outside, approval.id)
			.await)
		.await
		.unwrap()
		.response,
		Some(response)
	);
	let denial = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"APPROVAL_REQUIRED",
			"Deny the other saved operation?",
			"binding-denial",
		)
		.await
	})
	.await
	.unwrap();
	let denied = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":denial.id,"response":{"approved":false}}),
	)
	.await;
	assert_eq!(denied.0, 200, "{}", denied.1);
	let unanswered = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"APPROVAL_REQUIRED",
			"Expire an unanswered operation",
			"binding-unanswered",
		)
		.await
	})
	.await
	.unwrap();
	// Advance only the Home journal's request deadlines. The answers above
	// were durably accepted in time; later polling must retain both decisions.
	let mut journal: Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("human_requests"))
			.from(Alias::new("authorization_remote_execution"))
			.and_where(Expr::col(Alias::new("grant_id")).eq(Expr::value(p.grant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	for record in journal.as_array_mut().unwrap() {
		record["request"]["created_at"] = json!(chrono::Utc::now() - chrono::Duration::minutes(16));
	}
	sqlx::query(
		&Query::update()
			.table(Alias::new("authorization_remote_execution"))
			.value(Alias::new("human_requests"), journal)
			.and_where(Expr::col(Alias::new("grant_id")).eq(Expr::value(p.grant)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	for (id, expected, actor) in [
		(
			approval.id,
			json!({"approved":true}),
			first.1["answered_by"].clone(),
		),
		(
			denial.id,
			json!({"approved":false}),
			denied.1["answered_by"].clone(),
		),
	] {
		for _ in 0..2 {
			let retained = aidash_server::database::test_root(async |outside| {
				home.human_request_by_id(outside, id).await
			})
			.await
			.unwrap();
			assert_eq!(retained.response, Some(expected.clone()));
			assert_eq!(json!(retained.answered_by), actor);
		}
	}
	let expired = aidash_server::database::test_root(async |outside| {
		home.human_request_by_id(outside, unanswered.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		expired.response,
		Some(json!({"approved":false,"expired":true}))
	);
	assert_eq!(expired.answered_by.as_deref(), Some("system"));
	let (status, wrong) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":Uuid::new_v4(),"response":{"answer":"Wrong request"}}),
	)
	.await;
	assert_eq!(status, 403, "{wrong}");
	let (status, revoked) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	let (status, denied) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":saved.id,"response":{"answer":"Continue"}}),
	)
	.await;
	assert_eq!(status, 403, "{denied}");
	assert!(
		aidash_server::database::test_root(async |outside| home
			.human_request_by_id(outside, saved.id)
			.await)
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| home
			.human_request(outside, "QUESTION", "After revocation", "revoked")
			.await)
		.await
		.is_err()
	);
	p.close().await;
}

#[rstest::rstest]
#[case::request("human.request")]
#[case::read("human.read")]
#[case::answer("human.answer")]
#[tokio::test]
async fn remote_human_authorization_uses_the_home_nodes_address(
	#[future(awt)] scoped_pair: Pair,
	#[case] action: &str,
) {
	let p = scoped_pair;
	p.step().await;
	let home = Home::new(p.b.clone(), p.run().await);
	let saved = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"QUESTION",
			"A Node-scoped question",
			"node-scoped-human",
		)
		.await
	})
	.await
	.unwrap();
	let address = node_of(&p.a);
	let (kind, id) = if action == "human.request" {
		("run", format!("{address}/runs/{}", p.admission))
	} else {
		(
			"human_request",
			format!("{address}/human_requests/{}", saved.id),
		)
	};
	let answer_path = format!(
		"/api/tasks/{}/remote-grants/{}/human-requests/answer",
		p.task, p.grant
	);
	let answer = json!({"id":saved.id,"response":{"answer":"Continue"}});
	let mut policy = p.source_policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-node-human","effect":"deny","subjects":{"any":true},
		"actions":[action],"resources":{"kinds":[kind],"ids":[id]},
	}));
	common::replace_policy(&p.a.store, "acme", policy).await;
	match action {
		"human.request" => {
			let denied = aidash_server::database::test_root(async |outside| {
				home.human_request(
					outside,
					"QUESTION",
					"Another Node-scoped question",
					"node-scoped-denied",
				)
				.await
			})
			.await;
			assert!(denied.is_err(), "{denied:?}");
		}
		"human.read" => {
			let denied = aidash_server::database::test_root(async |outside| {
				home.human_request_by_id(outside, saved.id).await
			})
			.await;
			let (status, projection) = request(
				&p.aa,
				&p.token,
				"GET",
				&format!("/api/tasks/{}/remote-executions", p.task),
				Value::Null,
			)
			.await;
			assert_eq!(status, 200, "{projection}");
			assert_eq!(projection[0]["human_requests"], json!([]), "{projection}");
			assert!(denied.is_err(), "{denied:?}");
		}
		"human.answer" => {
			let (status, response) =
				request(&p.aa, &p.token, "POST", &answer_path, answer.clone()).await;
			assert_eq!(status, 403, "{response}");
			assert_eq!(
				aidash_server::database::test_root(async |outside| home
					.human_request_by_id(outside, saved.id)
					.await)
				.await
				.unwrap()
				.response,
				None
			);
		}
		_ => unreachable!(),
	}
	common::replace_policy(&p.a.store, "acme", p.source_policy.clone()).await;
	match action {
		"human.request" => {
			aidash_server::database::test_root(async |outside| {
				home.human_request(
					outside,
					"QUESTION",
					"Another Node-scoped question",
					"node-scoped-denied",
				)
				.await
			})
			.await
			.unwrap();
		}
		"human.read" => {
			assert_eq!(
				aidash_server::database::test_root(async |outside| home
					.human_request_by_id(outside, saved.id)
					.await)
				.await
				.unwrap()
				.id,
				saved.id
			);
		}
		"human.answer" => {
			let (status, response) = request(&p.aa, &p.token, "POST", &answer_path, answer).await;
			assert_eq!(status, 200, "{response}");
			assert_eq!(
				aidash_server::database::test_root(async |outside| home
					.human_request_by_id(outside, saved.id)
					.await)
				.await
				.unwrap()
				.response,
				Some(json!({"answer":"Continue"}))
			);
		}
		_ => unreachable!(),
	}
	p.close().await;
}

#[rstest::rstest]
#[case::name(None)]
#[case::label(Some(("/label", json!("Default"))))]
#[case::default(Some(("/default", json!(true))))]
#[tokio::test]
async fn foreign_generation_uses_the_receiving_nodes_policy_resource(
	#[with(false, true)]
	#[future(awt)]
	scoped_pair: Pair,
	#[case] condition: Option<(&str, Value)>,
) {
	let p = scoped_pair;
	let receiver = common::default_node(&p.b.store, "acme").await;
	let (input, _) = p.generation.as_ref().unwrap();
	let mut policy = p.receiver_policy.clone();
	policy["policies"] = json!([
		{"id":"generation","effect":"allow","subjects":{"any":true},"actions":["node.use","task.read","generation.read","generation.request"],"resources":{"kinds":["*"]}},
		{"id":"receiver","effect":"allow","subjects":{"any":true},"actions":["federation.execute"],"resources":{"kinds":["node"],"ids":[receiver.node]}},
	]);
	if let Some((path, value)) = condition {
		policy["policies"][1]["condition"] = json!({"op":"eq","left":{"source":"resource","path":path},"right":{"source":"literal","value":value}});
	}
	for (denied, id) in [
		(false, json!(receiver.node)),
		(
			true,
			json!(aidash_domain::nodes::NodeName::derived("other")),
		),
		(true, json!(receiver.to_string())),
		(true, json!(receiver.deployment)),
	] {
		policy["policies"][1]["resources"]["ids"] = json!([id]);
		common::replace_policy(&p.b.store, "acme", policy.clone()).await;
		let (status, body) = common::peer_request(
			&p.ba,
			(&p.a, "acme"),
			&receiver,
			"",
			"/federation/v0.1/scoped/generation/prepare",
			json!({"intent_id":input["id"]}),
		)
		.await;
		assert_eq!(status, if denied { 403 } else { 200 }, "{body}");
		if !denied {
			assert_eq!(body["node_id"], receiver.to_string());
		}
	}
	p.close().await;
}

/// A queued receiver grant stays cancelled after restoration without inventing a Run.
#[rstest::rstest]
#[case::delete_then_restore(true)]
#[case::cancel_before_activation(false)]
#[tokio::test]
async fn node_deletion_or_explicit_cancel_prevents_late_activation(
	#[case] deletion: bool,
	#[future(awt)]
	// Prepare the admission without activating a receiver Run.
	#[with(false, false, false, false, false, false, false, false)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let receiver = common::default_node(&p.b.store, "acme").await;
	assert!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	if deletion {
		let sibling = common::second_node_in(p.b.store.pool.fixture_driver(), "acme").await;
		let base = "/api/tenants/acme/nodes";
		for (path, body) in [
			(format!("{base}/{sibling}/default"), Value::Null),
			(
				format!("{base}/{}/deletion", receiver.node),
				json!({"confirmation":receiver.node}),
			),
		] {
			let (status, body) = common::administer_node(&p.b, "acme", &path, body).await;
			assert_eq!(status, 200, "{body}");
		}
		aidash_server::database::test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &p.b).await
		})
		.await
		.unwrap();
	}
	use aidash_application::{
		federation::key::Signing,
		ports::federation::inbound::{InboundRepository, ReceivingKeyOwner},
	};
	use aidash_capability::{
		InMemorySigner, TokenSigner,
		federation::rollover::{RolloverClaims, mint_transition},
	};
	use aidash_domain::{nodes::DeploymentKeyId, tenancy::TenantName};
	use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

	// Exercise the production TCP router and recovery CAS with an authentic
	// successor, not the in-process admission shortcut or a synthetic journal.

	let tenant = TenantName::new("acme").unwrap();
	let sender = aidash_domain::nodes::NodeAddress::parse(&node_of(&p.a)).unwrap();
	let owner = ReceivingKeyOwner::Registration {
		tenant: tenant.clone(),
		node: receiver.node.clone(),
		source_node: sender.clone(),
	};
	let before = aidash_server::database::test_root(async |outside| {
		p.b.registration(outside, &tenant, &receiver.node, &sender)
			.await
	})
	.await
	.unwrap()
	.unwrap();
	let raw = InMemorySigner::new("temporary".into(), [24; 32]);
	let next = InMemorySigner::new(
		DeploymentKeyId::of_public_key(&raw.public_key().to_bytes()).to_string(),
		[24; 32],
	);
	let old = p.a.config.deployment_key.as_deref().unwrap();
	let now = chrono::Utc::now().timestamp() as u64;
	let transition = mint_transition(
		&RolloverClaims {
			deployment: p.a.config.deployment.to_string(),
			predecessor_kid: old.key_id().to_string(),
			successor_kid: next.kid().into(),
			successor_public_key: URL_SAFE_NO_PAD.encode(next.public_key().to_bytes()),
			published_at: now - 90_000,
			activates_at: now - 3_600,
			retires_at: now - 3_600 + 604_800,
		},
		&Signing(old),
	)
	.await
	.unwrap();
	let initial = aidash_server::database::test_root(async |outside| {
		p.b.receiving_keys(outside, &owner).await
	})
	.await
	.unwrap()
	.unwrap();
	if deletion {
		// Each denied request is otherwise correctly signed. None may advance
		// cryptographic trust before the durable stop binding is established.
		for (subject, body) in [
			(
				"",
				json!({"grant_id":Uuid::from_u128(91),"action":"cancel"}),
			),
			("", json!({"grant_id":p.grant,"action":"resume"})),
			(
				"",
				json!({"grant_id":p.grant,"action":"cancel","message":"new effect"}),
			),
			("root", json!({"grant_id":p.grant,"action":"cancel"})),
		] {
			let (status, response) = successor_cancel(&p, &next, &transition, subject, body).await;
			assert!(
				matches!(status, 400 | 401 | 403 | 404 | 409),
				"closed stop proof admitted another request: {status} {response}"
			);
			assert_eq!(
				aidash_server::database::test_root(async |outside| p
					.b
					.receiving_keys(outside, &owner)
					.await)
				.await
				.unwrap()
				.unwrap(),
				initial
			);
		}
	}
	for _ in 0..2 {
		let body = json!({"grant_id":p.grant,"action":"cancel"});
		let (status, body) = if deletion {
			successor_cancel(&p, &next, &transition, "", body).await
		} else {
			common::peer_request(
				&p.ba,
				(&p.a, "acme"),
				&receiver,
				"",
				&format!(
					"/federation/v0.1/scoped/execution/admissions/{}/control",
					p.admission
				),
				body,
			)
			.await
		};
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["phase"], "ADMITTED");
		assert_eq!(body["control"], "CANCELLED");
		assert!(body["causes"]["current_wait"].is_null(), "{body}");
		let retained: Value = sqlx::query_scalar(
			"SELECT activation FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			retained, body,
			"inactive cancelled admission persists without a fabricated Run"
		);

		assert!(
			aidash_server::database::test_root(async |outside| p
				.b
				.store
				.runs(outside, &TEST_FIXTURE)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
		if deletion {
			let learned = aidash_server::database::test_root(async |outside| {
				p.b.receiving_keys(outside, &owner).await
			})
			.await
			.unwrap()
			.unwrap();
			assert_eq!(learned.keys.current.key_id.as_str(), next.kid());
			assert_eq!(learned.keys_revision, initial.keys_revision + 1);
			let after = aidash_server::database::test_root(async |outside| {
				p.b.registration(outside, &tenant, &receiver.node, &sender)
					.await
			})
			.await
			.unwrap()
			.unwrap();
			assert_eq!(
				(
					after.enabled,
					after.atomic_transactions,
					after.revision,
					after.actor,
					after.created_at,
					after.updated_at
				),
				(
					before.enabled,
					before.atomic_transactions,
					before.revision,
					before.actor.clone(),
					before.created_at,
					before.updated_at
				)
			);
		}
	}
	if deletion {
		let (status, body) = common::administer_node(
			&p.b,
			"acme",
			&format!("/api/tenants/acme/nodes/{}/restore", receiver.node),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let (status, body) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert!(
		matches!(status, 403 | 409),
		"late activation must reject original cancelled admission: {status} {body}"
	);
	assert!(
		aidash_server::database::test_root(async |outside| p
			.b
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	let cancelled: bool = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("cancelled"))
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(p.admission)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(cancelled);
	if deletion {
		// Restoration refusal above is checked before quarantine, so it cannot
		// be explained by an unrelated authentication failure.
		let learned = aidash_server::database::test_root(async |outside| {
			p.b.receiving_keys(outside, &owner).await
		})
		.await
		.unwrap()
		.unwrap();
		let (status, state) = common::administer_node(&p.b, "acme",
			&format!("/api/tenants/acme/nodes/{}/registration-keys", receiver.node),
			json!({"source_node":sender.to_string(),"action":"quarantine",
				"expected_keys_revision":learned.keys_revision,"expected_authorization_revision":before.revision})).await;
		assert_eq!(status, 200, "{state}");
		let quarantined = aidash_server::database::test_root(async |outside| {
			p.b.receiving_keys(outside, &owner).await
		})
		.await
		.unwrap()
		.unwrap();
		assert!(quarantined.keys.quarantined);
		assert_eq!(quarantined.keys_revision, learned.keys_revision + 1);
		assert_eq!(
			successor_cancel(
				&p,
				&next,
				&transition,
				"",
				json!({"grant_id":p.grant,"action":"cancel"})
			)
			.await
			.0,
			401
		);
		assert_eq!(
			aidash_server::database::test_root(async |outside| p
				.b
				.receiving_keys(outside, &owner)
				.await)
			.await
			.unwrap()
			.unwrap(),
			quarantined
		);
		assert!(
			aidash_server::database::test_root(async |outside| p
				.b
				.store
				.runs(outside, &TEST_FIXTURE)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
	}
	p.close().await;
}

/// The real final-completion owner survives deletion, while a cached Home cannot
/// use restoration to admit a different effect.
#[rstest::rstest]
#[case::saved_finalization(false, false)]
#[case::saved_failure(true, false)]
#[case::receiver_only_deletion_after_could_not(true, true)]
#[tokio::test]
async fn node_deletion_blocks_cached_home_but_preserves_exact_finalization(
	#[case] saved_failure: bool,
	#[case] declared: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	for _ in 0..10 {
		let run = p.run().await;
		if run
			.state
			.tool()
			.is_ok_and(|tool| tool.response.tool_calls.is_empty())
		{
			break;
		}
		p.step().await;
	}
	let token = Uuid::new_v4();
	let mut run =
		p.b.store
			.lease_run(token, 60)
			.await
			.unwrap()
			.expect("the saved final answer has a real worker lease");
	let text = run.state.tool().unwrap().response.text.clone();
	assert!(run.state.tool().unwrap().response.tool_calls.is_empty());
	let home = Home::new(p.b.clone(), run.clone());
	let task =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.task(outside).await
		}))
		.await
		.unwrap();
	let artifact =
		aidash_domain::deliverable::Completion::new(task.id, &run.completion_key(), text, None);
	if declared {
		run.context.task_outcome = Some(aidash_domain::goal::OutcomeDeclaration {
			outcome: aidash_domain::goal::TaskOutcome::CouldNot,
			reason: Some("The instrument is offline".into()),
		});
		run.causes.end(
			aidash_domain::run_state::TerminalCause::declared(run.context.task_outcome.as_ref())
				.unwrap(),
		);
	} else {
		run.context.final_completion = Some(Box::new(artifact.clone()));
	}
	if saved_failure {
		run.state = aidash_domain::RunState::Waiting(Box::new(
			aidash_domain::WaitingState::FailureDelivery {
				target: aidash_domain::run_state::FailureTarget::Failed,
				wake_at: chrono::Utc::now(),
				last_delivery_error: Some("saved failure awaiting Home".into()),
			},
		));
		p.b.store
			.save_run(
				&TEST_FIXTURE,
				&run,
				token,
				aidash_domain::run_state::RunEventKind::FailurePending,
			)
			.await
			.unwrap();
	} else {
		assert!(
			p.b.store
				.begin_final_completion(&TEST_FIXTURE, &run, token)
				.await
				.unwrap()
		);
	}
	let receiver = common::default_node(&p.b.store, "acme").await;
	let sibling = common::second_node_in(p.b.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", receiver.node),
			json!({"confirmation":receiver.node}),
		),
		(
			format!("/api/tenants/acme/nodes/{}/restore", receiver.node),
			Value::Null,
		),
	] {
		let (status, body) = common::administer_node(&p.b, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	assert!(
		!p.b.store
			.renew_lease(&TEST_FIXTURE, run.id, token, 60)
			.await
			.unwrap()
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.message(outside, "post-restore-fresh", "must never appear")
				.await
		}))
		.await
		.is_err()
	);
	let mut different = artifact.clone();
	different.text = "a new answer".into();
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.complete(outside, &format!("{}:complete", run.id), &different, &[])
				.await
		}))
		.await
		.is_err()
	);
	let endpoint: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("source_endpoint"))
			.from(Alias::new("node_registrations"))
			.and_where(Expr::col("source_node").eq(node_of(&p.a)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	let unavailable = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let unavailable_url = format!("http://{}", unavailable.local_addr().unwrap());
	drop(unavailable);
	redirect_peer(&p.b, &node_of(&p.a), &unavailable_url).await;
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.b).await
	})
	.await
	.unwrap();
	assert!(
		!p.run().await.phase().is_terminal(),
		"a failed saved delivery must stay retryable"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"RUNNING"
	);
	redirect_peer(&p.b, &node_of(&p.a), &endpoint).await;
	// Restart both durable runtimes and their real HTTP transports. Home
	// settlement still verifies the receiver; no old closed pool may survive
	// behind the original peer address.
	for server in p.servers.drain(..) {
		server.shutdown().await;
	}
	reconnect(&mut p.a, Arc::new(Notify::new())).await;
	reconnect(&mut p.b, Arc::new(Notify::new())).await;
	p.aa = common::application(p.a.clone()).await;
	p.ba = common::application(p.b.clone()).await;
	for (f, application) in [(&p.a, p.aa.clone()), (&p.b, p.ba.clone())] {
		let router = aidash_server::routes()
			.into_server()
			.with_di_context(application.context.clone())
			.with_middleware(SourceReplyMiddleware(p.drop_reply.clone()));
		let endpoint = reqwest::Url::parse(&f.config.endpoint).unwrap();
		let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
			.await
			.unwrap();
		p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
			Arc::new(listener),
			Arc::new(router),
			Some(application.context.clone()),
		));
	}
	sqlx::query(
		&Query::update()
			.table(Alias::new("node_cancellation_jobs"))
			.value_expr(Alias::new("retry_at"), Expr::current_timestamp())
			.and_where(Expr::col("work_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	// Reconciliation wins the race with the stale worker/callback. It must
	// finish only the durable continuation, including after retry/reload.
	for _ in 0..2 {
		aidash_server::database::test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &p.b).await
		})
		.await
		.unwrap();
	}
	assert_eq!(
		p.run().await.phase().as_str(),
		if saved_failure { "FAILED" } else { "COMPLETED" }
	);
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message.completion.is_some())
			.collect::<Vec<_>>()
			.iter()
			.filter(|saved| saved.content == artifact.text)
			.count(),
		if saved_failure { 0 } else { 1 }
	);
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|message| message.content == "must never appear")
	);
	assert_eq!(
		p.requests.lock().await.len(),
		2,
		"saved inference must not repeat"
	);
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.b).await
	})
	.await
	.unwrap();
	assert_eq!(
		p.run().await.phase().as_str(),
		if saved_failure { "FAILED" } else { "COMPLETED" }
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		if saved_failure { "FAILED" } else { "COMPLETED" }
	);
	if declared {
		let attempt =
			aidash_domain::settlement::AttemptId::for_run(run.id, run.context.completion_attempt);
		for store in [&p.a.store, &p.b.store] {
			let disposition: String = sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("disposition_kind"))
					.from(Alias::new("execution_task_settlements"))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("attempt_id").eq(Expr::value(attempt.as_uuid())))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
			assert_eq!(disposition, "failed");
		}
	}
	// Cancel reports an already terminal semantic outcome without rewriting it.
	let (status, terminal) = common::peer_request(
		&p.ba,
		(&p.a, "acme"),
		&receiver,
		"",
		&format!(
			"/federation/v0.1/scoped/execution/admissions/{}/control",
			p.admission
		),
		json!({"grant_id":p.grant,"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{terminal}");
	assert_eq!(
		terminal["phase"],
		if saved_failure { "FAILED" } else { "COMPLETED" }
	);
	let retained: Value = sqlx::query_scalar(
		"SELECT activation FROM authorization_remote_terminal_receipts WHERE id=$1",
	)
	.bind(p.admission)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		retained, terminal,
		"actual response and durable snapshot are the same transaction's projection"
	);
	assert_eq!(
		p.run().await.phase().as_str(),
		if saved_failure { "FAILED" } else { "COMPLETED" }
	);
	p.close().await;
}

async fn successor_cancel(
	p: &Pair,
	next: &aidash_capability::InMemorySigner,
	transition: &str,
	subject: &str,
	body: Value,
) -> (u16, Value) {
	use aidash_capability::{
		TokenSigner,
		federation::{FederationClaims, body_digest},
	};
	use secrecy::ExposeSecret;
	let path = format!("/scoped/execution/admissions/{}/control", p.admission);
	let bytes = serde_json::to_vec(&body).unwrap();
	let now = chrono::Utc::now().timestamp() as u64;
	let token = FederationClaims {
		iss: p.a.config.deployment.to_string(),
		sub: node_of(&p.a),
		aud: node_of(&p.b),
		subject: subject.into(),
		iat: now,
		exp: now + 60,
		jti: Uuid::new_v4(),
		kid: next.kid().into(),
		protocol: aidash_domain::federation::protocol::CURRENT.into(),
		method: "POST".into(),
		path: path.clone(),
		body: body_digest(&bytes),
		transition: Some(transition.into()),
	}
	.mint(next)
	.await
	.unwrap();
	let mut request =
		p.a.client
			.post(format!("{}/federation/v0.1{path}", p.b.config.endpoint))
			.header("content-type", "application/json")
			.body(bytes);
	for (name, value) in common::peering::peer_headers(token.expose_secret()) {
		request = request.header(name, value);
	}
	let response = request.send().await.unwrap();
	(response.status().as_u16(), response.json().await.unwrap())
}

/// Pause only after the real peer boundary has accepted the signed request.
/// The public control endpoint and all its DI/persistence remain production code.
#[derive(Clone)]
struct AcceptedControl {
	arrived: Arc<AtomicUsize>,
	entered: Arc<tokio::sync::Barrier>,
	release: Arc<tokio::sync::Semaphore>,
}
#[async_trait::async_trait]
impl reinhardt::Middleware for AcceptedControl {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		self.arrived.fetch_add(1, Ordering::SeqCst);
		self.entered.wait().await;
		self.release.acquire().await.unwrap().forget();
		next.handle(request).await
	}
}

/// The Home's durable grant owns stop delivery while the Home Node is closed.
#[rstest::rstest]
#[case::ordinary_retry(false, false)]
#[case::receiver_purged_lost_reply(true, true)]
#[case::receiver_purged_before_terminal_reply(true, false)]
#[tokio::test]
async fn node_deletion_retries_delegated_stop_until_receiver_and_home_settle(
	#[case] purge_receiver: bool,
	#[case] lose_reply: bool,
	#[future(awt)] scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let storage = tempfile::tempdir().unwrap();
	if purge_receiver {
		let mut profile = (*p.b.store.capabilities.0).clone();
		profile.storage = storage.path().to_owned();
		p.b.store.capabilities =
			aidash_server::capabilities::services::core::Runtime::new(profile).unwrap();
		p.ba.context.set_singleton(p.b.clone());
	}
	async fn exact_request(
		p: &Pair,
		method: &str,
		path: &str,
		source: &str,
		receiver: &str,
		subject: &str,
		body: Value,
	) -> u16 {
		let encoded = serde_json::to_vec(&body).unwrap();
		let token = common::peering::token(
			p.a.config.deployment_key.as_deref().unwrap(),
			p.a.config.deployment.as_str(),
			source,
			receiver,
			subject,
			(method, path, &encoded),
		)
		.await;
		let mut request =
			p.a.client
				.request(
					reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
					format!("{}/federation/v0.1{path}", p.b.config.endpoint),
				)
				.header("content-type", "application/json")
				.body(encoded);
		for (name, value) in common::peering::peer_headers(&token) {
			request = request.header(name, value);
		}
		request.send().await.unwrap().status().as_u16()
	}

	let home = common::default_node(&p.a.store, "acme").await;
	let sibling = common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", home.node),
			json!({"confirmation":home.node}),
		),
	] {
		let (status, body) = common::administer_node(&p.a, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.a).await
	})
	.await
	.unwrap();
	assert_eq!(p.run().await.control.as_str(), "CANCELLED");
	assert!(
		!p.run().await.phase().is_terminal(),
		"a control acknowledgement is not terminal settlement"
	);
	assert_ne!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"CANCELLED"
	);
	let pending: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("node_cancellation_jobs"))
			.and_where(Expr::col("kind").eq("grant"))
			.and_where(Expr::col("work_id").eq(Expr::value(p.grant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(pending, 1);
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "CANCELLED");
	sqlx::query(
		&Query::update()
			.table(Alias::new("node_cancellation_jobs"))
			.value_expr(Alias::new("retry_at"), Expr::current_timestamp())
			.and_where(Expr::col("node").eq(home.node.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.execute(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	if purge_receiver {
		if lose_reply {
			// The terminal response commits at the receiver, then is lost before Home learns it.
			*p.drop_reply.lock().await = Some("execution.control".into());
			aidash_server::database::test_root(async |outside| {
				aidash_server::generation::provision::reconcile(outside, &p.a).await
			})
			.await
			.unwrap();
			assert!(
				p.drop_reply.lock().await.is_none(),
				"actual terminal reply was lost"
			);
		}
		let captured_before: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(
			captured_before,
			i64::from(lose_reply),
			"actual response commits capture; offline Home leaves Rows as producer"
		);
		assert_ne!(
			aidash_server::database::test_root(async |outside| p
				.a
				.store
				.task(outside, &TEST_FIXTURE, p.task)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"CANCELLED"
		);
		let receiver = common::default_node(&p.b.store, "acme").await;
		let keeper = common::second_node_in(p.b.store.pool.fixture_driver(), "acme").await;
		let target_thread =
			p.b.store
				.create_thread(
					&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
					"alice",
					"Doomed receiver",
				)
				.await
				.unwrap();
		async fn owned_file(f: &Federation, thread: Uuid) -> Uuid {
			let area = Uuid::new_v4();
			let file = Uuid::new_v4();
			sqlx::query("INSERT INTO core_execution_scopes(id,tenant,home_node,agent_id,owner,thread_id) VALUES ($1,'acme',$2,'fixture','alice',$3)")
                .bind(area).bind(node_of(f)).bind(thread).execute(f.store.pool.fixture_driver()).await.unwrap();
			let digest = seed_fixture_blob(f, file).await;
			sqlx::query("INSERT INTO core_objects(id,tenant,area_id,kind,digest,size) VALUES ($1,'acme',$2,'working',$3,4)")
                .bind(file).bind(area).bind(digest).execute(f.store.pool.fixture_driver()).await.unwrap();
			sqlx::query("INSERT INTO core_quotas(tenant,used_bytes) VALUES ('acme',4) ON CONFLICT(tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+4")
                .execute(f.store.pool.fixture_driver()).await.unwrap();
			file
		}
		let target_file = owned_file(&p.b, target_thread.id).await;
		let (status, body) = common::administer_node(
			&p.b,
			"acme",
			&format!("/api/tenants/acme/nodes/{keeper}/default"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let keeper_thread =
			p.b.store
				.create_thread(
					&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
					"alice",
					"Keeper receiver",
				)
				.await
				.unwrap();
		let keeper_file = owned_file(&p.b, keeper_thread.id).await;
		let accepted = AcceptedControl {
			arrived: Arc::new(AtomicUsize::new(0)),
			entered: Arc::new(tokio::sync::Barrier::new(3)),
			release: Arc::new(tokio::sync::Semaphore::new(0)),
		};
		let mut inflight = tokio::task::JoinSet::new();
		let accepted_app = if lose_reply {
			let pause = accepted.clone();
			let app = common::application_with(p.b.clone(), move |_| {
				Router::new()
					.endpoint(aidash_server::apps::identity::views::peer_execution::control)
					.with_route_middleware(
						aidash_server::apps::identity::services::boundary::AccessBoundary::peer()
							.with_visibility(),
					)
					.with_route_middleware(pause.clone())
			})
			.await;
			let canonical = format!("/scoped/execution/admissions/{}/control", p.admission);
			let payload = json!({"grant_id":p.grant,"action":"cancel"});
			let denied = common::peering::post_as(
				&app.client(),
				"unused",
				common::peering::Bearer::Raw("invalid"),
				"",
				&format!("/federation/v0.1{canonical}"),
				&payload,
			)
			.await;
			assert_eq!(denied.status_code(), 401);
			assert_eq!(
				accepted.arrived.load(Ordering::SeqCst),
				0,
				"authentication precedes the pause"
			);
			for path in [
				format!("{canonical}?extra=1"),
				format!(
					"/scoped/execution/admissions/{}/control",
					p.admission.simple()
				),
			] {
				let bytes = serde_json::to_vec(&payload).unwrap();
				let token = common::peering::token(
					p.a.config.deployment_key.as_deref().unwrap(),
					p.a.config.deployment.as_str(),
					&node_of(&p.a),
					&receiver.to_string(),
					"",
					("POST", &path, &bytes),
				)
				.await;
				let client = app.client();
				inflight.spawn(async move {
					let mut call = client
						.request(http::Method::POST, &format!("/federation/v0.1{path}"))
						.body(bytes::Bytes::from(bytes))
						.header("content-type", "application/json");
					for (name, value) in common::peering::peer_headers(&token) {
						call = call.header(name, value);
					}
					let reply = call.send().await.unwrap();
					(path, reply.status_code())
				});
			}
			tokio::time::timeout(std::time::Duration::from_secs(10), accepted.entered.wait())
				.await
				.unwrap();
			assert_eq!(
				accepted.arrived.load(Ordering::SeqCst),
				2,
				"both original signed requests were admitted live"
			);
			Some(app)
		} else {
			None
		};
		for (path, body) in [
			(
				format!("/api/tenants/acme/nodes/{keeper}/default"),
				Value::Null,
			),
			(
				format!("/api/tenants/acme/nodes/{}/deletion", receiver.node),
				json!({"confirmation":receiver.node}),
			),
		] {
			let (status, body) = common::administer_node(&p.b, "acme", &path, body).await;
			assert_eq!(status, 200, "{body}");
		}
		aidash_server::database::test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &p.b).await
		})
		.await
		.unwrap();
		sqlx::query("UPDATE node_deletions SET purge_step='capability_objects' WHERE tenant='acme' AND node=$1 AND restored_at IS NULL")
			.bind(receiver.node.as_str()).execute(p.b.store.pool.fixture_driver()).await.unwrap();
		let deletion = aidash_server::database::test_root(async |outside| {
			aidash_server::apps::identity::services::node_purge::claim(outside, &p.b.store).await
		})
		.await
		.unwrap()
		.pop()
		.unwrap();
		if lose_reply {
			// A structurally valid but contradictory saved outcome must block
			// before physical unlink, rather than fail only when Rows persists.
			let saved: Value = sqlx::query_scalar(
				"SELECT activation FROM authorization_remote_terminal_receipts WHERE tenant='acme' AND id=$1",
			)
			.bind(p.admission)
			.fetch_one(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
			assert_eq!(saved["phase"], "CANCELLED");
			let mut contradictory = saved.clone();
			contradictory["phase"] = json!("COMPLETED");
			sqlx::query(
				"UPDATE authorization_remote_terminal_receipts SET activation=$2 WHERE tenant='acme' AND id=$1",
			)
			.bind(p.admission)
			.bind(&contradictory)
			.execute(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
			let error = aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					aidash_server::apps::identity::services::node_purge::run_step(
						outside,
						&p.b.store,
						&deletion,
						aidash_domain::nodes::deletion::PurgeStep::FIRST,
					)
					.await
				},
			))
			.await
			.unwrap_err();
			assert!(
				matches!(error,aidash_server::Error::Conflict(ref why) if why.contains("terminal execution recovery evidence"))
			);
			assert!(fixture_blob_path(&p.b, target_file).exists());
			let preserved: Value = sqlx::query_scalar(
				"SELECT activation FROM authorization_remote_terminal_receipts WHERE tenant='acme' AND id=$1",
			)
			.bind(p.admission)
			.fetch_one(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
			assert_eq!(preserved, contradictory);
			sqlx::query(
				"UPDATE authorization_remote_terminal_receipts SET activation=$2 WHERE tenant='acme' AND id=$1",
			)
			.bind(p.admission)
			.bind(saved)
			.execute(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		if !lose_reply {
			// No terminal receipt exists yet. A contradictory planned current
			// keyset must block before files, while all valid mapping FKs stay intact.
			let encoded: String = sqlx::query_scalar(
				"SELECT source_keys FROM node_registrations WHERE tenant='acme' AND node=$1 AND source_node=$2",
			)
			.bind(receiver.node.as_str())
			.bind(node_of(&p.a))
			.fetch_one(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
			let mut conflicting: aidash_domain::nodes::keys::TrustedDeploymentKeys =
				serde_json::from_str(&encoded).unwrap();
			conflicting.current.public_key[0] ^= 1;
			conflicting.current.key_id = aidash_domain::nodes::DeploymentKeyId::of_public_key(
				&conflicting.current.public_key,
			);
			sqlx::query("UPDATE node_registrations SET source_keys=$3 WHERE tenant='acme' AND node=$1 AND source_node=$2")
                .bind(receiver.node.as_str()).bind(node_of(&p.a)).bind(serde_json::to_string(&conflicting).unwrap())
                .execute(p.b.store.pool.fixture_driver()).await.unwrap();
			let error = aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					aidash_server::apps::identity::services::node_purge::run_step(
						outside,
						&p.b.store,
						&deletion,
						aidash_domain::nodes::deletion::PurgeStep::FIRST,
					)
					.await
				},
			))
			.await
			.unwrap_err();
			assert!(
				matches!(error,aidash_server::Error::Conflict(ref why) if why.contains("recovery registration dependency"))
			);
			assert!(fixture_blob_path(&p.b, target_file).exists());
			// Restore only the exact fixture keyset, with all metadata unchanged.
			sqlx::query("UPDATE node_registrations SET source_keys=$3 WHERE tenant='acme' AND node=$1 AND source_node=$2")
                .bind(receiver.node.as_str()).bind(node_of(&p.a)).bind(encoded)
                .execute(p.b.store.pool.fixture_driver()).await.unwrap();
		}

		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::identity::services::node_purge::purge_node(
				outside, &p.b.store, deletion,
			)
			.await
		}))
		.await
		.unwrap();
		sqlx::query("UPDATE node_deletions SET purged_at=clock_timestamp()-interval '366 days' WHERE tenant='acme' AND node=$1 AND restored_at IS NULL")
			.bind(receiver.node.as_str()).execute(p.b.store.pool.fixture_driver()).await.unwrap();
		aidash_server::database::test_root(async |outside| {
			aidash_server::apps::identity::services::node_purge::erase_audit(
				outside, &p.b.store, 365,
			)
			.await
		})
		.await
		.unwrap();
		for table in ["authorization_remote_admissions", "task_executions"] {
			let count: i64 =
				sqlx::query_scalar(&format!("SELECT count(*) FROM {table} WHERE id=$1"))
					.bind(p.admission)
					.fetch_one(p.b.store.pool.fixture_driver())
					.await
					.unwrap();
			assert_eq!(count, 0, "{table} payload must be erased");
		}
		let count: i64 =
			sqlx::query_scalar("SELECT count(*) FROM nodes WHERE tenant='acme' AND name=$1")
				.bind(receiver.node.as_str())
				.fetch_one(p.b.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(count, 0, "finite catalog audit expired");
		if lose_reply {
			let before: Value = sqlx::query_scalar("SELECT jsonb_build_object('receipt',to_jsonb(r),'trust',to_jsonb(n)) FROM authorization_remote_terminal_receipts r JOIN node_registrations n ON n.tenant=r.tenant AND n.node=r.node AND n.source_node=r.source_node WHERE r.id=$1")
				.bind(p.admission).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
			accepted.release.add_permits(2);
			while let Some(reply) = inflight.join_next().await {
				let (path, status) = reply.unwrap();
				assert!(
					(400..500).contains(&status),
					"an admitted live noncanonical request must not replay after purge: {path}: {status}"
				);
			}
			let after: Value = sqlx::query_scalar("SELECT jsonb_build_object('receipt',to_jsonb(r),'trust',to_jsonb(n)) FROM authorization_remote_terminal_receipts r JOIN node_registrations n ON n.tenant=r.tenant AND n.node=r.node AND n.source_node=r.source_node WHERE r.id=$1")
				.bind(p.admission).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
			assert_eq!(after, before);
		}
		drop(accepted_app);
		assert!(!fixture_blob_path(&p.b, target_file).exists());
		assert!(fixture_blob_path(&p.b, keeper_file).exists());
		let saved: Value = sqlx::query_scalar(
			"SELECT activation FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(saved["phase"], "CANCELLED");
		assert_eq!(saved["grant_id"], p.grant.to_string());
		assert_eq!(saved["admission_id"], p.admission.to_string());
		assert_eq!(saved["run_id"], p.admission.to_string());
		assert!(saved.get("description").is_none() && saved.get("output").is_none());
		let names: i64 =
			sqlx::query_scalar("SELECT count(*) FROM node_names WHERE tenant='acme' AND name=$1")
				.bind(receiver.node.as_str())
				.fetch_one(p.b.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(names, 1);
		// Restart the actual receiver HTTP service on its existing registered endpoint.
		for server in p.servers.drain(..) {
			server.shutdown().await;
		}
		let capabilities = p.b.store.capabilities.clone();
		reconnect(&mut p.b, Arc::new(Notify::new())).await;
		// Same storage configuration across restart; no admission/Run cache survives.
		p.b.store.capabilities = capabilities;
		p.ba = common::application(p.b.clone()).await;
		for (f, application) in [(&p.a, p.aa.clone()), (&p.b, p.ba.clone())] {
			let router = aidash_server::routes()
				.into_server()
				.with_di_context(application.context.clone())
				.with_middleware(SourceReplyMiddleware(p.drop_reply.clone()));
			let endpoint = reqwest::Url::parse(&f.config.endpoint).unwrap();
			let listener = tokio::net::TcpListener::bind(("127.0.0.1", endpoint.port().unwrap()))
				.await
				.unwrap();
			p.servers.push(upstream_fixtures::FixedServerGuard::spawn(
				Arc::new(listener),
				Arc::new(router),
				Some(application.context.clone()),
			));
		}
		// Every request has a valid signature bound to its actual method/path/body.

		let path = format!("/scoped/execution/admissions/{}/control", p.admission);
		let exact = json!({"grant_id":p.grant,"action":"cancel"});
		let trust_before:Value=sqlx::query_scalar("SELECT to_jsonb(r) FROM node_registrations r WHERE tenant='acme' AND node=$1 AND source_node=$2")
            .bind(receiver.node.as_str()).bind(node_of(&p.a)).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
		for (method, path, source, target, subject, body) in [
			(
				"POST",
				path.clone(),
				node_of(&p.a),
				node_of(&p.b),
				"alice",
				exact.clone(),
			),
			(
				"POST",
				path.clone(),
				p.a.config.deployment.node(sibling.clone()).to_string(),
				node_of(&p.b),
				"",
				exact.clone(),
			),
			(
				"POST",
				path.clone(),
				node_of(&p.a),
				p.b.config.deployment.node(keeper.clone()).to_string(),
				"",
				exact.clone(),
			),
			(
				"POST",
				path.clone(),
				node_of(&p.a),
				node_of(&p.b),
				"",
				json!({"grant_id":Uuid::new_v4(),"action":"cancel"}),
			),
			(
				"POST",
				format!("/scoped/execution/admissions/{}/control", Uuid::new_v4()),
				node_of(&p.a),
				node_of(&p.b),
				"",
				exact.clone(),
			),
			(
				"POST",
				path.clone(),
				node_of(&p.a),
				node_of(&p.b),
				"",
				json!({"grant_id":p.grant,"action":"resume"}),
			),
			(
				"POST",
				path.clone(),
				node_of(&p.a),
				node_of(&p.b),
				"",
				json!({"grant_id":p.grant,"action":"cancel","effect":"new"}),
			),
			(
				"GET",
				path.clone(),
				node_of(&p.a),
				node_of(&p.b),
				"",
				exact.clone(),
			),
			(
				"POST",
				format!("{path}?extra=1"),
				node_of(&p.a),
				node_of(&p.b),
				"",
				exact.clone(),
			),
			(
				"POST",
				format!("/scoped/execution/admissions/{}/activate", p.admission),
				node_of(&p.a),
				node_of(&p.b),
				"",
				json!({"grant_id":p.grant}),
			),
		] {
			let status = exact_request(&p, method, &path, &source, &target, subject, body).await;
			assert!(
				(400..500).contains(&status),
				"wrong exact binding must refuse: {method} {path} {status}"
			);
		}
		let trust_after:Value=sqlx::query_scalar("SELECT to_jsonb(r) FROM node_registrations r WHERE tenant='acme' AND node=$1 AND source_node=$2")
            .bind(receiver.node.as_str()).bind(node_of(&p.a)).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
		assert_eq!(trust_before, trust_after);
		// Raw fixture quarantine tests denial, not the separate manual API acceptance.
		let encoded: String = serde_json::from_value(trust_before["source_keys"].clone()).unwrap();
		let mut quarantined: aidash_domain::nodes::keys::TrustedDeploymentKeys =
			serde_json::from_str(&encoded).unwrap();
		quarantined.quarantined = true;
		sqlx::query("UPDATE node_registrations SET source_keys=$3 WHERE tenant='acme' AND node=$1 AND source_node=$2")
            .bind(receiver.node.as_str()).bind(node_of(&p.a)).bind(serde_json::to_string(&quarantined).unwrap())
            .execute(p.b.store.pool.fixture_driver()).await.unwrap();
		assert_eq!(
			exact_request(
				&p,
				"POST",
				&path,
				&node_of(&p.a),
				&node_of(&p.b),
				"",
				exact.clone()
			)
			.await,
			401
		);
		sqlx::query("UPDATE node_registrations SET source_keys=$3 WHERE tenant='acme' AND node=$1 AND source_node=$2")
            .bind(receiver.node.as_str()).bind(node_of(&p.a)).bind(encoded)
            .execute(p.b.store.pool.fixture_driver()).await.unwrap();
		if lose_reply {
			use aidash_application::{
				federation::key::Signing,
				ports::federation::inbound::{InboundRepository, ReceivingKeyOwner},
			};
			use aidash_capability::{
				InMemorySigner, TokenSigner,
				federation::rollover::{RolloverClaims, mint_transition},
			};
			use aidash_domain::{nodes::DeploymentKeyId, tenancy::TenantName};
			use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
			let raw = InMemorySigner::new("temporary".into(), [24; 32]);
			let next = InMemorySigner::new(
				DeploymentKeyId::of_public_key(&raw.public_key().to_bytes()).to_string(),
				[24; 32],
			);
			let old = p.a.config.deployment_key.as_deref().unwrap();
			let now = chrono::Utc::now().timestamp() as u64;
			let transition = mint_transition(
				&RolloverClaims {
					deployment: p.a.config.deployment.to_string(),
					predecessor_kid: old.key_id().to_string(),
					successor_kid: next.kid().into(),
					successor_public_key: URL_SAFE_NO_PAD.encode(next.public_key().to_bytes()),
					published_at: now - 90_000,
					activates_at: now - 3600,
					retires_at: now - 3600 + 604_800,
				},
				&Signing(old),
			)
			.await
			.unwrap();
			let owner = ReceivingKeyOwner::Registration {
				tenant: TenantName::new("acme").unwrap(),
				node: receiver.node.clone(),
				source_node: aidash_domain::nodes::NodeAddress::parse(&node_of(&p.a)).unwrap(),
			};
			let initial = aidash_server::database::test_root(async |outside| {
				p.b.receiving_keys(outside, &owner).await
			})
			.await
			.unwrap()
			.unwrap();
			assert_eq!(
				successor_cancel(
					&p,
					&next,
					&transition,
					"",
					json!({"grant_id":Uuid::new_v4(),"action":"cancel"})
				)
				.await
				.0,
				401
			);
			assert_eq!(
				aidash_server::database::test_root(async |outside| p
					.b
					.receiving_keys(outside, &owner)
					.await)
				.await
				.unwrap()
				.unwrap(),
				initial,
				"wrongbinding never advances trust"
			);
			let (status, response) =
				successor_cancel(&p, &next, &transition, "", exact.clone()).await;
			assert_eq!(status, 200, "{response}");
			assert_eq!(response, saved);
			let learned = aidash_server::database::test_root(async |outside| {
				p.b.receiving_keys(outside, &owner).await
			})
			.await
			.unwrap()
			.unwrap();
			assert_eq!(learned.keys_revision, initial.keys_revision + 1);
			assert_eq!(learned.keys.current.key_id.as_str(), next.kid());
			let after:Value=sqlx::query_scalar("SELECT to_jsonb(r) FROM node_registrations r WHERE tenant='acme' AND node=$1 AND source_node=$2")
                .bind(receiver.node.as_str()).bind(node_of(&p.a)).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
			for field in [
				"revision",
				"enabled",
				"atomic_transactions",
				"actor",
				"created_at",
				"updated_at",
				"source_endpoint",
			] {
				assert_eq!(
					after[field], trust_before[field],
					"successor must preserve authority/endpoint/history field {field}"
				);
			}
		}
		let saved_after: Value = sqlx::query_scalar(
			"SELECT activation FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(saved, saved_after);
		assert_eq!(
			exact_request(
				&p,
				"POST",
				&path,
				&node_of(&p.a),
				&node_of(&p.b),
				"",
				exact.clone()
			)
			.await,
			200
		);
		assert_eq!(
			exact_request(&p, "POST", &path, &node_of(&p.a), &node_of(&p.b), "", exact).await,
			200,
			"idempotent replay"
		);
		sqlx::query(
			"UPDATE node_cancellation_jobs SET retry_at=clock_timestamp() WHERE tenant='acme' AND node=$1",
		)
		.bind(home.node.as_str())
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.a.clone()).await
	})
	.await
	.unwrap();
	let jobs: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM node_cancellation_jobs WHERE tenant='acme' AND kind='grant' AND work_id=$1",
	)
	.bind(p.grant)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(jobs, 0, "original Home grant job retired");
	if purge_receiver {
		for table in ["task_executions", "authorization_remote_admissions"] {
			let count: i64 = sqlx::query_scalar(&format!(
				"SELECT count(*) FROM {table} WHERE tenant='acme' AND id=$1"
			))
			.bind(p.admission)
			.fetch_one(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
			assert_eq!(count, 0, "replay cannot recreate {table}");
		}
		let usage: i64 =
			sqlx::query_scalar("SELECT count(*) FROM generation_remote_usage WHERE tenant='acme'")
				.fetch_one(p.b.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(usage, 0, "terminal replay creates no usage");
	}
	let stopped = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(stopped.status.as_str(), "CANCELLED");
	let (status, body) = common::administer_node(
		&p.a,
		"acme",
		&format!("/api/tenants/acme/nodes/{}/restore", home.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		request(&p.aa, &p.token, "POST", &p.activation(), json!({}))
			.await
			.0,
		403
	);
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &p.a).await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.revision,
		stopped.revision
	);
	assert!(
		p.requests.lock().await.is_empty(),
		"cancelled execution never invokes the provider"
	);
	if purge_receiver {
		let before: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(before, 1);
		let recovery_before:Value=sqlx::query_scalar("SELECT jsonb_build_object('receipt',to_jsonb(r),'trust',to_jsonb(n)) FROM authorization_remote_terminal_receipts r JOIN node_registrations n ON n.tenant=r.tenant AND n.node=r.node AND n.source_node=r.source_node WHERE r.id=$1")
            .bind(p.admission).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();

		let (status, body) = request(
			&p.ba,
			&common::administrator_token(&p.b.store.pool).await,
			"POST",
			"/api/tenants/acme/deletion",
			json!({"confirmation":"acme"}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let denied = exact_request(
			&p,
			"POST",
			&format!("/scoped/execution/admissions/{}/control", p.admission),
			&node_of(&p.a),
			&node_of(&p.b),
			"",
			json!({"grant_id":p.grant,"action":"cancel"}),
		)
		.await;
		assert!(
			(400..500).contains(&denied),
			"current deleted Tenant denies exact retained retry"
		);
		let recovery_after:Value=sqlx::query_scalar("SELECT jsonb_build_object('receipt',to_jsonb(r),'trust',to_jsonb(n)) FROM authorization_remote_terminal_receipts r JOIN node_registrations n ON n.tenant=r.tenant AND n.node=r.node AND n.source_node=r.source_node WHERE r.id=$1")
            .bind(p.admission).fetch_one(p.b.store.pool.fixture_driver()).await.unwrap();
		assert_eq!(
			recovery_before, recovery_after,
			"Tenant denial cannot mutate retained evidence/trust"
		);
		sqlx::query("UPDATE tenant_deletions SET deleted_at=clock_timestamp()-interval '100 days',purge_after=clock_timestamp()-interval '70 days' WHERE tenant='acme' AND restored_at IS NULL")
            .execute(p.b.store.pool.fixture_driver()).await.unwrap();
		let deletion = aidash_server::database::test_root(async |outside| {
			aidash_server::apps::identity::services::tenant_purge::claim(outside, &p.b.store).await
		})
		.await
		.unwrap()
		.pop()
		.unwrap();
		aidash_server::database::test_root(async |outside| {
			aidash_server::apps::identity::services::tenant_purge::purge_tenant(
				outside, &p.b.store, deletion,
			)
			.await
		})
		.await
		.unwrap();
		let after: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM authorization_remote_terminal_receipts WHERE id=$1",
		)
		.bind(p.admission)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(after, 0, "wholeTenant purge deletes Tenant-owned receipt");
	}
	p.close().await;
}

/// Captured OPEN source Tasks cannot mint unsnapshotted grants after restore.
#[rstest::rstest]
#[tokio::test]
async fn node_deletion_fences_source_preparation_before_maintenance(
	#[future(awt)]
	#[with(false, false, false, false, false, false, false)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let home = common::default_node(&p.a.store, "acme").await;
	let sibling = common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", home.node),
			json!({"confirmation":home.node}),
		),
		(
			format!("/api/tenants/acme/nodes/{}/restore", home.node),
			Value::Null,
		),
	] {
		let (status, body) = common::administer_node(&p.a, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"OPEN"
	);
	let (status, body) = request(&p.aa, &p.token, "POST", &format!("/api/tasks/{}/remote-grants", p.task),
		json!({"id":Uuid::new_v4(),"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300,"semantic":{"mode":"disabled"}})).await;
	assert!(
		matches!(status, 403 | 409),
		"captured source Task minted a new grant: {status} {body}"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_deletion_fences_old_home_grant_after_decided_recovery(
	#[future(awt)] scoped_pair: Pair,
) {
	use aidash_server::transactions::{Manifest, coordinator};
	let p = scoped_pair;
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.status
		.as_str() == "RUNNING"
		{
			break;
		}
		p.step().await;
	}
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	let home = Home::new(p.b.clone(), p.run().await);
	let revision: i64 = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(task.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	let manifest: Manifest = serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":node_of(&p.a),
		"isolation":"serializable","deadline":chrono::Utc::now()+chrono::Duration::minutes(5),
		"participants":[{"node_id":node_of(&p.a),"mutations":[{"kind":"thread_title","thread_id":task.thread_id,
		"expected_revision":revision,"title":"Committed"}]}]})).unwrap();
	aidash_server::database::test_root(async |outside| {
		coordinator::submit(outside, &p.a, &manifest).await
	})
	.await
	.unwrap();
	for _ in 0..12 {
		let state = aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &p.a, manifest.id).await
		})
		.await
		.unwrap();
		if state.decision.is_some() {
			break;
		}
	}
	let decided = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &p.a, manifest.id).await
	})
	.await
	.unwrap();
	assert_eq!(decided.decision.as_deref(), Some("COMMIT"));
	assert!(!decided.complete);
	let node = common::default_node(&p.a.store, "acme").await;
	let sibling = common::second_node_in(p.a.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", node.node),
			json!({"confirmation":node.node}),
		),
		(
			format!("/api/tenants/acme/nodes/{}/restore", node.node),
			Value::Null,
		),
	] {
		let (status, body) = common::administer_node(&p.a, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	let revoked: bool = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("revoked"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(p.grant)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		!revoked,
		"the real pending decision deferred grant mutation"
	);
	for _ in 0..12 {
		if aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &p.a, manifest.id).await
		})
		.await
		.unwrap()
		.complete
		{
			break;
		}
	}
	assert!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&p.a,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.complete
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.message(
				outside,
				"fresh-after-atomic-restore",
				"must not be admitted",
			)
			.await
		}))
		.await
		.is_err()
	);
	// History remains readable; cancellation maintenance has not changed the Task.
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|m| m.content == "must not be admitted")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"RUNNING"
	);
	p.close().await;
}

/// Actual local registered delivery owns query binding; required recovery trust
/// must keep its local counterpart kind before any receiver file is unlinked.
#[rstest::rstest]
#[case::query_binding(false)]
#[case::required_counterpart(true)]
#[tokio::test]
async fn local_terminal_cancel_preserves_request_and_trust(
	#[case] wrong_counterpart: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_application::ports::federation::inbound::InboundRepository;
	use aidash_domain::{
		federation::route::Sender, nodes::registration::Counterpart, tenancy::TenantName,
	};
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let directory = tempfile::tempdir().unwrap();
	let mut profile = (*f.store.capabilities.0).clone();
	profile.storage = directory.path().to_owned();
	f.store.capabilities =
		aidash_server::capabilities::services::core::Runtime::new(profile).unwrap();
	app.context.set_singleton(f.clone());
	let (_, _, receiver_task) = common::bootstrap(&f, &app, "http://localhost:1").await;
	let beta_token = common::tenant_token(&f.store, "beta").await;
	let source = common::register_local_node(&f, &app, "acme", "beta").await;
	let receiver = common::register_local_node(&f, &app, "beta", "acme").await;
	let tenant = TenantName::new("acme").unwrap();
	let registered = aidash_server::database::test_root(async |outside| {
		f.registration(outside, &tenant, &receiver.node, &source)
			.await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(registered.counterpart, Counterpart::SameDeployment);
	let (status, mut policy) = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"GET",
		"/api/authorization/beta",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	policy["bundle"]["subjects"]
		[aidash_domain::agent_subject(&receiver.to_string(), "research", "1.0.0")] =
		json!({"kind":"agent","node":source.node});
	let (status, body) = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/beta",
		json!({"expected_revision":policy["revision"],"bundle":policy["bundle"]}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	// A person's credential and Peer Mapping are set from the host (#484).
	let credential = common::issued_credential(&f.store, "acme", "alice").await;
	let (status, body) = common::set_peer_mapping(&f, "acme", "alice", json!({"node":receiver.node,"source_node":source,"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await;
	assert_eq!(status, 200, "{body}");
	let (status, thread) = request(
		&app,
		&beta_token,
		"POST",
		"/api/threads",
		json!({"title":"Local Home","request":"Never activate","target_kind":"node","target":{"id":source.node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	let task = &thread["task"];
	let grant = Uuid::new_v4();
	let (status, prepared) = request(&app, &beta_token, "POST", &format!("/api/tasks/{}/remote-grants",task["id"].as_str().unwrap()), json!({"id":grant,"node_id":receiver,"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300,"semantic":{"mode":"disabled"}})).await;
	assert_eq!(status, 200, "{prepared}");
	let sender = Sender {
		tenant: TenantName::new("beta").unwrap(),
		node: Some(source.node.clone()),
		subject: None,
	};
	assert_eq!(
		f.route(&sender, &receiver.to_string())
			.await
			.unwrap()
			.counterpart,
		Counterpart::SameDeployment
	);
	let admitted: Value = f
		.request(
			&sender,
			&receiver.to_string(),
			reqwest::Method::POST,
			"/scoped/execution/admissions",
			Some(&json!({"grant_id":grant})),
		)
		.await
		.unwrap();
	let admission: Uuid = serde_json::from_value(admitted["id"].clone()).unwrap();
	let path = format!("/scoped/execution/admissions/{admission}/control");
	let control = json!({"grant_id":grant,"action":"cancel"});
	let actual: Value = f
		.request(
			&sender,
			&receiver.to_string(),
			reqwest::Method::POST,
			&path,
			Some(&control),
		)
		.await
		.unwrap();
	assert_eq!(actual["phase"], "ADMITTED");
	assert_eq!(actual["control"], "CANCELLED");
	let saved: Value = sqlx::query_scalar(
		"SELECT activation FROM authorization_remote_terminal_receipts WHERE tenant='acme' AND id=$1",
	)
	.bind(admission)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		saved, actual,
		"the real local response owner captured the receipt"
	);
	let receiver_thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, receiver_task).await
	})
	.await
	.unwrap()
	.thread_id;
	let area = Uuid::new_v4();
	let file = Uuid::new_v4();
	sqlx::query("INSERT INTO core_execution_scopes(id,tenant,home_node,agent_id,owner,thread_id) VALUES($1,'acme',$2,'fixture','alice',$3)")
		.bind(area).bind(receiver.to_string()).bind(receiver_thread).execute(f.store.pool.fixture_driver()).await.unwrap();
	let digest = seed_fixture_blob(&f, file).await;
	sqlx::query("INSERT INTO core_objects(id,tenant,area_id,kind,digest,size) VALUES($1,'acme',$2,'working',$3,4)")
		.bind(file).bind(area).bind(digest).execute(f.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO core_quotas(tenant,used_bytes) VALUES('acme',4) ON CONFLICT(tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+4")
		.execute(f.store.pool.fixture_driver()).await.unwrap();
	let file_path = fixture_blob_path(&f, file);
	let keeper = common::second_node_in(f.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{keeper}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", receiver.node),
			json!({"confirmation":receiver.node}),
		),
	] {
		let (status, body) = common::administer_node(&f, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	aidash_server::database::test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &f).await
	})
	.await
	.unwrap();
	sqlx::query("UPDATE node_deletions SET purge_step='capability_objects' WHERE tenant='acme' AND node=$1 AND restored_at IS NULL")
		.bind(receiver.node.as_str()).execute(f.store.pool.fixture_driver()).await.unwrap();
	let deletion = aidash_server::database::test_root(async |outside| {
		aidash_server::apps::identity::services::node_purge::claim(outside, &f.store).await
	})
	.await
	.unwrap()
	.pop()
	.unwrap();
	if wrong_counterpart {
		let before: Value = sqlx::query_scalar("SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2")
			.bind(receiver.node.as_str()).bind(source.to_string()).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
		let key = f.config.deployment_key.as_deref().unwrap();
		let pinned = aidash_domain::nodes::registration::PinnedKey {
			key_id: key.key_id().clone(),
			public_key_pem: key.public_key_pem().to_owned(),
		};
		let keys = aidash_application::federation::registrations::trusted_keys(&pinned).unwrap();
		// The column constraints allow this shape, but local InProcess proof cannot use it.
		sqlx::query("UPDATE node_registrations SET source_endpoint='http://127.0.0.1:9',source_public_key_pem=$3,source_key_id=$4,source_keys=$5 WHERE tenant='acme' AND node=$1 AND source_node=$2")
			.bind(receiver.node.as_str()).bind(source.to_string()).bind(pinned.public_key_pem).bind(pinned.key_id.as_str()).bind(serde_json::to_string(&keys).unwrap()).execute(f.store.pool.fixture_driver()).await.unwrap();
		assert!(matches!(
			aidash_server::database::test_root(async |outside| f
				.registration(outside, &tenant, &receiver.node, &source)
				.await)
			.await
			.unwrap()
			.unwrap()
			.counterpart,
			Counterpart::OtherDeployment { .. }
		));
		let corrupt: Value = sqlx::query_scalar("SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2")
			.bind(receiver.node.as_str()).bind(source.to_string()).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
		let error = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				aidash_server::apps::identity::services::node_purge::run_step(
					outside,
					&f.store,
					&deletion,
					aidash_domain::nodes::deletion::PurgeStep::FIRST,
				)
				.await
			},
		))
		.await
		.unwrap_err();
		assert!(
			matches!(error,aidash_server::Error::Conflict(ref why) if why.contains("recovery registration dependency"))
		);
		assert!(file_path.exists());
		let count: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM authorization_remote_admissions WHERE tenant='acme' AND id=$1",
		)
		.bind(admission)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(count, 1);
		let after: Value = sqlx::query_scalar(
			"SELECT activation FROM authorization_remote_terminal_receipts WHERE tenant='acme' AND id=$1",
		)
		.bind(admission)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(after, saved);
		let after:Value=sqlx::query_scalar("SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2").bind(receiver.node.as_str()).bind(source.to_string()).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
		assert_eq!(after, corrupt, "no automatic trust repair");
		sqlx::query("UPDATE node_registrations SET source_endpoint=NULL,source_public_key_pem=NULL,source_key_id=NULL,source_keys=NULL WHERE tenant='acme' AND node=$1 AND source_node=$2")
			.bind(receiver.node.as_str()).bind(source.to_string()).execute(f.store.pool.fixture_driver()).await.unwrap();
		let restored:Value=sqlx::query_scalar("SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2").bind(receiver.node.as_str()).bind(source.to_string()).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
		assert_eq!(restored, before);
	}
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::identity::services::node_purge::purge_node(outside, &f.store, deletion)
			.await
	}))
	.await
	.unwrap();
	assert!(!file_path.exists());
	let remaining: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_remote_admissions WHERE tenant='acme' AND id=$1",
	)
	.bind(admission)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(remaining, 0);
	let canonical: Value = f
		.request(
			&sender,
			&receiver.to_string(),
			reqwest::Method::POST,
			&path,
			Some(&control),
		)
		.await
		.unwrap();
	assert_eq!(canonical, saved);
	let trust: Value = sqlx::query_scalar(
		"SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2",
	)
	.bind(receiver.node.as_str())
	.bind(source.to_string())
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	if !wrong_counterpart {
		let query: aidash_server::Result<Value> = f
			.request(
				&sender,
				&receiver.to_string(),
				reqwest::Method::POST,
				&format!("{path}?extra=1"),
				Some(&control),
			)
			.await;
		assert!(
			query.is_err(),
			"local query-bearing receipt replay must be denied: {query:?}"
		);
	}
	let after: Value = sqlx::query_scalar(
		"SELECT to_jsonb(n) FROM node_registrations n WHERE tenant='acme' AND node=$1 AND source_node=$2",
	)
	.bind(receiver.node.as_str())
	.bind(source.to_string())
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(after, trust);
	let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM task_executions WHERE id=$1")
		.bind(admission)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(runs, 0, "inactive cancellation never invents a Run");
	f.store.pool.close().await;
	cleanup(f, &url, &schema).await;
}

/// A Run on another Node answers finally while the only open subtask is one
/// it created and nobody was given (#772). The Home reports it through the
/// guarded summary, the Run is told once, and the second final answer
/// abandons it in the completion the Home commits. A remote Run leaves no
/// origin row: the Home recorded the Task as that execution's output.
#[rstest::rstest]
#[tokio::test]
async fn a_run_on_another_node_abandons_the_unassigned_task_it_created(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	// The Home marks the binding once the receiver's activation response matched.
	let activated: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
		"SELECT activated_at FROM authorization_remote_execution WHERE grant_id = $1",
	)
	.bind(p.grant)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(activated.is_some(), "activation was confirmed");
	let parent = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	// The remote Run has not claimed the parent yet, so it has no owner; the
	// root subject of the execution stands in for its creator.
	let creator = "alice".to_owned();
	let child =
		p.a.store
			.create_task(
				&TEST_FIXTURE,
				parent.thread_id,
				&aidash_server::domain::NewTask {
					task_model: None,
					title: "Remote subtask".into(),
					description: "Nobody is given this".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(p.task),
				},
				&creator,
				None,
			)
			.await
			.unwrap();
	sqlx::query("INSERT INTO authorization_remote_outputs (grant_id, thread_id, resource_kind, resource_id, tenant) VALUES ($1, $2, 'task', $3, 'acme')")
		.bind(p.grant)
		.bind(parent.thread_id)
		.bind(child.id)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	for _ in 0..15 {
		if p.run().await.phase().as_str() == "COMPLETED" {
			break;
		}
		p.step().await;
		let run = p.run().await;
		if run.control == aidash_server::domain::RunControl::Paused {
			let response = request(
				&p.aa,
				&p.token,
				"POST",
				&format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant),
				json!({"action":"resume"}),
			)
			.await;
			assert_eq!(response.0, 200, "{}", response.1);
		}
	}
	assert_eq!(
		p.run().await.phase().as_str(),
		"COMPLETED",
		"{:?}",
		p.run().await.causes
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, child.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Abandoned
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Completed
	);
	// The fixture model first sends a progress message (1), answers finally and
	// is told (2), then answers finally again (3): the notice costs exactly one
	// extra model call, not one per held answer.
	assert_eq!(p.requests.lock().await.len(), 3);
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, parent.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		snapshot
			.messages
			.iter()
			.any(|message| message.completion.is_some()
				&& message.content.contains("Remote subtask"))
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_question_closes_when_home_observes_cancelled_run(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	let home = Home::new(p.b.clone(), p.run().await);
	let question = aidash_server::database::test_root(async |outside| {
		home.human_request(outside, "QUESTION", "Continue?", "run-end-question")
			.await
	})
	.await
	.unwrap();
	let management = format!("/api/executions/{}/management", p.admission);
	let (status, body) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		&management,
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let requests = body[0]["human_requests"].as_array().unwrap();
	let closed = requests
		.iter()
		.find(|entry| entry["id"] == json!(question.id))
		.unwrap();
	assert_eq!(closed["answered_by"], "system");
	assert_eq!(
		closed["response"],
		json!({"answered":false,"reason":"run_ended"})
	);
	// A concurrent reader of the closed journal must not stall another poll.
	let mut reader = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::scalar_one::<Uuid>(
		reader.as_mut(),
		aidash_server::database::lock_order::LockResource::AuthorizationRemoteExecution,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.grant)],
		aidash_server::database::lock_order::LockMode::Share,
		None,
		Query::select()
			.column("grant_id")
			.from("authorization_remote_execution")
			.and_where(Expr::col("grant_id").eq(Expr::value(p.grant)))
			.to_owned(),
	)
	.await
	.unwrap();
	let list_path = format!("/api/tasks/{}/remote-executions", p.task);
	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		request(&p.aa, &p.token, "GET", &list_path, Value::Null),
	)
	.await
	.expect("a repeated status poll tried to lock an already closed journal");
	assert_eq!(status, 200, "{body}");
	assert_eq!(body[0]["unavailable"], false, "{body}");
	assert_eq!(body[0]["human_requests"][0]["response"], closed["response"]);
	reader.rollback().await.unwrap();
	let path = format!(
		"/api/tasks/{}/remote-grants/{}/human-requests/answer",
		p.task, p.grant
	);
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&path,
		json!({"id":question.id,"response":{"answer":"late"}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn home_cancellation_closes_remote_questions_and_refuses_late_answers(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let home = Home::new(p.b.clone(), p.run().await);
	let question = aidash_server::database::test_root(async |outside| {
		home.human_request(outside, "QUESTION", "Continue?", "home-cancel-question")
			.await
	})
	.await
	.unwrap();
	let answer_path = format!(
		"/api/tasks/{}/remote-grants/{}/human-requests/answer",
		p.task, p.grant
	);
	let answered = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"QUESTION",
			"Already answered?",
			"home-answer-before-cancel",
		)
		.await
	})
	.await
	.unwrap();
	let (status, response) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":answered.id,"response":{"answer":"yes"}}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let control_path = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);
	let (status, body) = {
		// Match the Task lock taken by the Node-deletion and flow-stop cancel.
		let pool = &p.a.store.pool;
		let mut blocker = pool.begin(&TEST_FIXTURE).await.unwrap();
		let pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
			.scalar_one(&mut *blocker)
			.await
			.unwrap();
		aidash_server::database::lock_order::scalar_one::<Uuid>(
			blocker.as_mut(),
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column("id")
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(p.task)))
				.to_owned(),
		)
		.await
		.unwrap();
		let cancel = request(
			&p.aa,
			&p.token,
			"POST",
			&control_path,
			json!({"action":"cancel"}),
		);
		tokio::pin!(cancel);
		tokio::select! {
			result = &mut cancel => panic!("cancel did not wait for the Task: {result:?}"),
			() = common::wait_for_blocked(pool, pid, 1) => {},
		}
		// The lifecycle transaction can still take the journal lock while
		// the person's cancel waits for the Task.
		aidash_server::database::lock_order::scalar_one::<Uuid>(
			blocker.as_mut(),
			aidash_server::database::lock_order::LockResource::AuthorizationRemoteExecution,
			vec![aidash_server::database::lock_order::LockKey::Uuid(p.grant)],
			aidash_server::database::lock_order::LockMode::Update,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.column("grant_id")
				.from("authorization_remote_execution")
				.and_where(Expr::col("grant_id").eq(Expr::value(p.grant)))
				.to_owned(),
		)
		.await
		.expect("cancel locked the journal while waiting for the Task");
		blocker.rollback().await.unwrap();
		cancel.await
	};
	assert_eq!(status, 200, "{body}");
	let journal: Value = sqlx::query_scalar(
		"SELECT human_requests FROM authorization_remote_execution WHERE grant_id = $1",
	)
	.bind(p.grant)
	.fetch_one(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	let closed = journal
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["request"]["id"] == json!(question.id))
		.unwrap();
	let retained = journal
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["request"]["id"] == json!(answered.id))
		.unwrap();
	assert_eq!(retained["request"]["response"], json!({"answer":"yes"}));
	assert_eq!(closed["request"]["answered_by"], "system");
	assert_eq!(
		closed["request"]["response"],
		json!({"answered":false,"reason":"run_ended"})
	);
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":question.id,"response":{"answer":"late"}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&answer_path,
		json!({"id":answered.id,"response":{"answer":"yes"}}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

/// Make the delegated Task a child of a new Root Task in its Thread, so it is
/// a flow's remote child, and return that Root Task.
async fn flow_root_of_the_delegated_task(p: &Pair) -> Uuid {
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let root = common::seed_thread_root(
		&p.a.store,
		"acme",
		thread,
		"alice",
		"Flow root",
		"Hands work on",
	)
	.await
	.id;
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("parent_id"), root)
				.and_where(Expr::col("id").eq(Expr::value(p.task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	root
}

async fn grant_revoked(p: &Pair) -> bool {
	sqlx::query_scalar("SELECT revoked FROM authorization_remote_grants WHERE id = $1")
		.bind(p.grant)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A flow whose remote child already ended leaves no grant unrevoked: the
/// stop revokes it and reports it already stopped, without asking the
/// receiver to cancel finished work (#1012).
#[rstest::rstest]
#[tokio::test]
async fn stopping_a_flow_revokes_the_grant_of_remote_work_that_already_ended(
	#[future(awt)] scoped_pair: Pair,
) {
	// Arrange: the remote child's Task has ended; its grant is not revoked.
	let p = scoped_pair;
	let root = flow_root_of_the_delegated_task(&p).await;
	let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p.task)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("status"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(p.task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(!grant_revoked(&p).await);
	// Act
	let alice = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let (status, stopped) = alice
		.send(
			"POST",
			&format!("/api/tenants/acme/flows/{root}/stop"),
			Value::Null,
		)
		.await;
	// Assert
	assert_eq!(status, 200, "{stopped}");
	assert_eq!(
		stopped["remote"],
		json!([{"id": p.grant, "outcome": "already_stopped"}]),
		"{stopped}"
	);
	assert!(grant_revoked(&p).await);
	p.close().await;
}

/// Stopping a flow reaches the work it handed to another Deployment (#1012,
/// ADR 0143): the grant is revoked, so it renews no more, the receiver
/// cancels its Run, and the Home Task is cancelled. The stop cancels it as the
/// system, the way a Node deletion does, not as the grant's root person.
#[rstest::rstest]
#[tokio::test]
async fn stopping_a_flow_cancels_the_work_it_handed_to_another_deployment(
	#[future(awt)] scoped_pair: Pair,
) {
	// Arrange: the delegated Task becomes a child of a new Root Task in its
	// Thread, and the receiver's Run has started.
	let p = scoped_pair;
	let root = flow_root_of_the_delegated_task(&p).await;
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "THINKING");
	let path = format!("/api/tenants/acme/flows/{root}/stop");
	// Act
	let alice = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let (status, stopped) = alice.send("POST", &path, Value::Null).await;
	// Assert: the remote item is listed and every side has stopped.
	assert_eq!(status, 200, "{stopped}");
	assert_eq!(
		stopped["remote"],
		json!([{"id": p.grant, "outcome": "stopped"}]),
		"{stopped}"
	);
	assert!(grant_revoked(&p).await);
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.task(outside, &TEST_FIXTURE, p.task)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"CANCELLED"
	);
	assert_eq!(p.run().await.control.as_str(), "CANCELLED");
	p.step().await;
	assert_eq!(p.run().await.phase().as_str(), "CANCELLED");
	// The grant takes no more input, and a second stop finds it stopped.
	let sent = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/messages", p.task, p.grant),
		json!({"id": Uuid::new_v4(), "content": "Still there?"}),
	)
	.await;
	assert_ne!(sent.0, 200, "{}", sent.1);
	let (status, again) = alice.send("POST", &path, Value::Null).await;
	assert_eq!(status, 200, "{again}");
	assert_eq!(again["remote"][0]["outcome"], "already_stopped");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_root_person_can_stop_a_remote_only_flow_without_node_administration(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	assert!(
		aidash_server::database::test_root(async |outside| p
			.a
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.all(|run| run.task_id != p.task)
	);
	let mut policy = p.source_policy.clone();
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "stop-requires-run-control",
		"effect": "deny",
		"subjects": {"ids": ["alice", "bob"]},
		"actions": ["node.administer"],
		"resources": {"kinds": ["node"]},
	}));
	common::replace_policy(&p.a.store, "acme", policy.clone()).await;
	let path = format!("/api/tenants/acme/flows/{}/stop", p.task);
	let alice = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let bob = common::BrowserMapping::new(&p.a, "acme", "bob").await;
	let (status, body) = bob.send("POST", &path, Value::Null).await;
	assert_eq!(status, 403, "{body}");
	let rules = policy["policies"].as_array_mut().unwrap();
	rules.push(json!({
		"id": "cannot-control-remote-run",
		"effect": "deny",
		"subjects": {"ids": ["alice"]},
		"actions": ["run.control"],
		"resources": {"kinds": ["run"], "ids": [p.admission]},
	}));
	common::replace_policy(&p.a.store, "acme", policy.clone()).await;
	let (status, body) = alice.send("POST", &path, Value::Null).await;
	assert_eq!(status, 403, "{body}");
	assert!(!grant_revoked(&p).await);
	policy["policies"].as_array_mut().unwrap().pop();
	common::replace_policy(&p.a.store, "acme", policy).await;
	let (status, stopped) = alice.send("POST", &path, Value::Null).await;
	assert_eq!(status, 200, "{stopped}");
	assert_eq!(stopped["runs"], json!([]));
	assert_eq!(
		stopped["remote"],
		json!([{"id": p.grant, "outcome": "stopped"}])
	);
	assert!(grant_revoked(&p).await);
	assert_eq!(p.run().await.control, aidash_domain::RunControl::Cancelled);
	p.step().await;
	assert_eq!(p.run().await.phase(), aidash_domain::RunPhase::Cancelled);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn cross_node_run_pins_another_node_role_prompt_when_enabled(
	#[with(false, false, false, false, false, false, false, true, true)]
	#[future(awt)]
	scoped_pair: Pair,
) {
	use aidash_domain::role_prompts::{Pinned, Position, Requester};

	let p = scoped_pair;
	p.b.store.set_role_prompts(true);
	let first = p.run().await;
	let (status, task) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{}/tasks", first.thread_id),
		json!({"title":"Cross-node role","description":"Verify AnotherNode role prompt","parent_id":p.task}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let task: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
	let grant = Uuid::new_v4();
	let (status, prepared) = request(
		&p.aa, &p.token, "POST", &format!("/api/tasks/{task}/remote-grants"),
		json!({"id":grant,"node_id":node_of(&p.b),"agent":{"id":"research","version":"1.0.0"},"ttl_seconds":300,"semantic":{"mode":"disabled"}}),
	)
	.await;
	assert_eq!(status, 200, "{prepared}");
	let (status, activation) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{task}/remote-grants/{grant}/activate"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{activation}");
	let second: Uuid = serde_json::from_value(activation["admission_id"].clone()).unwrap();
	let started = aidash_server::database::test_root(async |outside| {
		p.b.store.run(outside, &TEST_FIXTURE, second).await
	})
	.await
	.unwrap();
	assert_eq!(
		started.context.role_prompt,
		Some(Pinned::new(Requester::AnotherNode, Position::Direct))
	);
	p.close().await;
}

#[path = "support/summary_allowance.rs"]
mod summary_allowance;

async fn pause_remote_for_summary_exhaustion(
	p: &Pair,
	pause_id: Uuid,
	scope: &str,
	control_source: &str,
) {
	summary_allowance::pause_for_summary_exhaustion(
		&p.b,
		p.admission,
		pause_id,
		scope,
		control_source,
	)
	.await;
}
async fn receiver_manual_recompaction_events(p: &Pair) -> Vec<Value> {
	summary_allowance::manual_recompaction_events(&p.b, p.admission).await
}

#[rstest::rstest]
#[tokio::test]
async fn federated_manual_recompaction_preserves_exhaustion_and_enforces_requester_and_peer_checks(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let pause_id = Uuid::new_v4();
	pause_remote_for_summary_exhaustion(&p, pause_id, "until_accepted", "system").await;

	// Home status exposes summary_exhaustion on RemoteExecutionActivation when paused for it.
	let (status, listed) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/tasks/{}/remote-executions", p.task),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	let execution = &listed[0]["execution"];
	assert_eq!(execution["context_reason"], "summary_allowance_exhausted");
	assert_eq!(execution["summary_exhaustion"]["pause_id"], json!(pause_id));
	assert_eq!(execution["summary_exhaustion"]["scope"], "until_accepted");

	let control_path = format!("/api/tasks/{}/remote-grants/{}/control", p.task, p.grant);

	// Agents, non-requesters, and Deployment Administrators are rejected on Home before peer RPC.
	let node = common::default_node(&p.a.store, "acme").await;
	let mut policy = p.source_policy.clone();
	policy["subjects"]["agent-caller"] = json!({"kind": "agent", "node": node.node});
	policy["subjects"]["bob"] = json!({"kind": "user"});
	common::replace_policy(&p.a.store, "acme", policy).await;
	let agent_token = common::subject_credential(&p.a.store, "acme", "agent-caller").await;
	let bob_token = common::subject_credential(&p.a.store, "acme", "bob").await;
	let deployment_token = common::administrator_token(&p.a.store.pool).await;
	for caller_token in [&agent_token, &bob_token, &deployment_token] {
		let (status, body) = request(
			&p.aa,
			caller_token,
			"POST",
			&control_path,
			json!({"action": {"recompact": {"pause_id": pause_id}}}),
		)
		.await;
		assert_eq!(status, 403, "{body}");
	}
	assert!(receiver_manual_recompaction_events(&p).await.is_empty());

	// Peer rejects tool_ask alongside recompact.
	let receiver = common::default_node(&p.b.store, "acme").await;
	let peer_path = format!(
		"/federation/v0.1/scoped/execution/admissions/{}/control",
		p.admission
	);
	let (status, body) = common::peer_request(
		&p.ba,
		(&p.a, "acme"),
		&receiver,
		"",
		&peer_path,
		json!({
			"grant_id": p.grant,
			"action": {"recompact": {"pause_id": pause_id}},
			"tool_ask": {"call": "call-0", "key": "task_delegate"}
		}),
	)
	.await;
	assert_eq!(status, 400, "{body}");

	// Receiver Safety Stop blocks Home manual recompaction (same as Resume).
	let revision = p.run().await.control_revision;
	let admin_token = format!(
		"Bearer {}",
		common::administrator_token(&p.b.store.pool).await
	);
	let op = Uuid::new_v4().to_string();
	let stop = common::http_response(
		&p.ba,
		"POST",
		&format!("/api/executions/{}/management", p.admission),
		&[
			("authorization", &admin_token),
			("content-type", "application/json"),
			("idempotency-key", &op),
		],
		&serde_json::to_vec(&json!({
			"tenant": "acme",
			"action": "pause",
			"expected_control_revision": revision,
			"reason": "stop receiver"
		}))
		.unwrap(),
	)
	.await;
	assert_eq!(stop.status_code(), 200);
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": {"recompact": {"pause_id": pause_id}}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(receiver_manual_recompaction_events(&p).await.is_empty());

	// Restore system pause: explicit run scope and stale pause_id are rejected.
	let explicit_pause = Uuid::new_v4();
	pause_remote_for_summary_exhaustion(&p, explicit_pause, "run", "system").await;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": {"recompact": {"pause_id": explicit_pause}}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(receiver_manual_recompaction_events(&p).await.is_empty());

	pause_remote_for_summary_exhaustion(&p, pause_id, "until_accepted", "system").await;
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": {"recompact": {"pause_id": Uuid::new_v4()}}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(receiver_manual_recompaction_events(&p).await.is_empty());

	// Ordinary remote resume grants no manual recompaction.
	let (status, ordinary) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": "resume"}),
	)
	.await;
	assert_eq!(status, 200, "{ordinary}");
	assert_eq!(ordinary["control"], "ACTIVE");
	assert!(ordinary.get("summary_exhaustion").is_none(), "{ordinary}");
	assert!(receiver_manual_recompaction_events(&p).await.is_empty());
	assert!(p.run().await.recovery.manual_summary.is_none());

	// Valid human recompact resumes, clears summary_exhaustion, audits once, and rejects replay.
	pause_remote_for_summary_exhaustion(&p, pause_id, "until_accepted", "system").await;
	let (status, activation) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": {"recompact": {"pause_id": pause_id}}}),
	)
	.await;
	assert_eq!(status, 200, "{activation}");
	assert_eq!(activation["control"], "ACTIVE");
	assert!(
		activation.get("summary_exhaustion").is_none(),
		"{activation}"
	);
	assert_eq!(
		p.run().await.recovery.manual_summary.map(|g| g.pause_id),
		Some(pause_id)
	);
	let audited = receiver_manual_recompaction_events(&p).await;
	assert_eq!(audited.len(), 1, "{audited:?}");
	assert_eq!(audited[0]["run_id"], json!(p.admission));
	assert_eq!(audited[0]["pause_id"], json!(pause_id));

	let (status, replay) = request(
		&p.aa,
		&p.token,
		"POST",
		&control_path,
		json!({"action": {"recompact": {"pause_id": pause_id}}}),
	)
	.await;
	assert_eq!(status, 409, "{replay}");
	assert_eq!(receiver_manual_recompaction_events(&p).await.len(), 1);
	p.close().await;
}

/// A rejected generation assignment must not invalidate an activated, unclaimed
/// Remote Grant by committing a new Task Model before request validation.
#[rstest::rstest]
#[tokio::test]
async fn rejected_generation_assignment_keeps_queued_remote_grant_valid(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let before = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(before.status, aidash_domain::TaskStatus::Open);
	assert!(before.owner.is_none());
	assert!(before.task_model.is_none());
	let (status, description) = describe_from_receiver(&p).await;
	assert_eq!(status, 200, "{description}");

	// The optional Task Model is valid, but the generation reason is not.
	// Returning 400 must leave the Task and its existing binding unchanged.
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/generation/acme/tasks/{}/assign", p.task),
		json!({
			"policy_id": "missing",
			"reason": "",
			"task_model": {"model": {"id": "model", "version": "1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("generation reason")
	);

	// A valid reason reaches the live binding guard before policy lookup.
	let (status, body) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/generation/acme/tasks/{}/assign", p.task),
		json!({"policy_id":"missing", "reason":"Select a worker",
			"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
	)
	.await;
	assert_eq!(status, 409, "{body}");

	let after = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(
		after.task_model, before.task_model,
		"rejected assignment changed the Task Model"
	);
	assert_eq!(after.revision, before.revision);
	assert_eq!(after.status, before.status);
	let (status, description) = describe_from_receiver(&p).await;
	assert_eq!(
		status, 200,
		"rejected assignment invalidated the grant: {description}"
	);

	for _ in 0..10 {
		if p.run().await.phase().is_terminal() {
			break;
		}
		p.step().await;
	}
	assert_eq!(p.run().await.phase().as_str(), "COMPLETED");
	let terminal = p.a.store.task(&TEST_FIXTURE, p.task).await.unwrap();
	assert_eq!(terminal.status, aidash_domain::TaskStatus::Completed);
	p.close().await;
}
