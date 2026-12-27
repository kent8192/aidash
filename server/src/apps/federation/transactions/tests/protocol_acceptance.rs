#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "../../../execution/tests/support/sender_schedule.rs"]
mod sender_schedule;
#[path = "../../../execution/tests/support/worker_process.rs"]
mod worker_process;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	Error,
	apps::federation::transactions::{
		models::{coordinator_records, states::AtomicCoordinatorDecision},
		services::decisions::CoordinatorTransition,
	},
	federation::Federation,
	registry::Registry,
	transactions::{Manifest, coordinator, participant},
};
use chrono::{Duration, Utc};
use common::{TestEnvironment, test_environment};
use reinhardt::db::orm::DatabaseConnectionLease;
use reinhardt::query::Expr;
use reinhardt::test::fixtures::http_client;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;
use worker_process::WorkerProcess;

use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use rstest::fixture;
type EnvironmentFuture = Shared<BoxFuture<'static, Arc<TestEnvironment>>>;
type Pair = (Node, Node, Manifest, Uuid, Uuid);
type PairFuture = BoxFuture<'static, Pair>;

#[fixture]
fn atomic_runtime(
	#[default("a")] suffix: &str,
	#[from(test_environment)] _environment: EnvironmentFuture,
	#[from(common::execution_database)]
	#[with(_environment.clone(), &format!("atomic_{}",suffix.replace('-',"_")), 10)]
	_database: common::DatabaseFuture,
	#[from(common::runtime)]
	#[with(_database.clone())]
	runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	let suffix = suffix.to_owned();
	async move {
		let mut runtime = runtime.await;
		let f = &mut runtime.federation;
		f.config.deployment =
			aidash_domain::nodes::DeploymentId::parse(&format!("aidash://atomic-{suffix}"))
				.unwrap();
		f.store.deployment = f.config.deployment.clone();

		f.registry = Registry::new(f.store.pool.clone(), &f.config.deployment)
			.unwrap()
			.with_keyless_origins(f.store.keyless.clone());
		runtime
	}
	.boxed()
	.shared()
}
type Reservation = Option<Arc<std::net::TcpListener>>;
/// Real-process cases keep this socket owned across stop, SIGKILL and exec.
#[fixture]
fn node_listener(
	#[default(false)] reserve_port: bool,
) -> (common::upstream_fixtures::ListenerFuture, Reservation) {
	let reservation = reserve_port.then(|| {
		let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		reservation.set_nonblocking(true).unwrap();
		Arc::new(reservation)
	});
	let owned = reservation.clone();
	let listener = async move {
		Arc::new(match owned {
			Some(reservation) => {
				tokio::net::TcpListener::from_std(reservation.try_clone().unwrap()).unwrap()
			}
			None => tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
		})
	}
	.boxed()
	.shared();
	(listener, reservation)
}
#[fixture]
fn node(
	#[default("a")] _suffix: &str,
	#[from(test_environment)] _environment: EnvironmentFuture,
	#[default(false)] _reserve_port: bool,
	#[default(aidash_server::sse::Service::new(Default::default()))]
	_streams: aidash_server::sse::Service,
	#[from(node_listener)]
	#[with(_reserve_port)]
	listener: (common::upstream_fixtures::ListenerFuture, Reservation),
	#[from(atomic_runtime)]
	#[with(_suffix,_environment.clone())]
	_atomic: common::RuntimeFuture,
	#[from(common::native_peer)]
	#[with(&format!("aidash://atomic-{_suffix}"),Arc::new(|router|router),_atomic.clone(),_streams.clone(),listener.0.clone())]
	peer: common::PeerFuture,
) -> BoxFuture<'static, Node> {
	let reservation = listener.1;
	async move {
		let peer = peer.await;
		let f = peer.runtime.federation.clone();
		let listen = f
			.config
			.endpoint
			.strip_prefix("http://")
			.unwrap()
			.parse()
			.unwrap();
		Node {
			f,
			listen,
			address: String::new(),
			subject_token: String::new(),
			reservation,
			server: Some(peer.server),
			client: peer.client,
			application: peer.application,
			runtime: peer.runtime,
			_capacity: None,
		}
	}
	.boxed()
}
#[fixture]
fn pair_capacity() -> BoxFuture<'static, tokio::sync::OwnedSemaphorePermit> {
	static CAPACITY: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
		std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));
	async { CAPACITY.clone().acquire_owned().await.unwrap() }.boxed()
}
#[fixture]
fn pair(
	#[from(test_environment)] _environment: EnvironmentFuture,
	#[default(false)] _reserve_ports: bool,
	#[default(aidash_server::sse::Service::new(Default::default()))]
	_streams: aidash_server::sse::Service,
	pair_capacity: BoxFuture<'static, tokio::sync::OwnedSemaphorePermit>,
	#[from(node)]
	#[with("a",_environment.clone(),_reserve_ports,_streams.clone())]
	first: BoxFuture<'static, Node>,
	#[from(node)]
	#[with("b",_environment.clone(),_reserve_ports)]
	second: BoxFuture<'static, Node>,
) -> PairFuture {
	let capacity = Box::pin(pair_capacity);
	async move {
		let capacity = capacity.await;
		let mut a = first.await;
		a._capacity = Some(capacity);
		let mut b = second.await;
		for node in [&mut a, &mut b] {
			node.join().await;
		}
		// Each Deployment accepts and addresses the other's Node.
		common::register_pair(
			(&a.f, &a.application, "acme"),
			(&b.f, &b.application, "acme"),
		)
		.await;
		let scope = common::tenant_scope(&a.f.store, "acme").await;
		let wa = a
			.f
			.store
			.create_thread(&scope, "alice", "A")
			.await
			.unwrap();
		let scope = common::tenant_scope(&b.f.store, "acme").await;
		let wb = b
			.f
			.store
			.create_thread(&scope, "alice", "B")
			.await
			.unwrap();
		let manifest = serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":a.address,"isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),"participants":[{"node_id":a.address,"mutations":[{"kind":"thread_title","thread_id":wa.id,"expected_revision":0,"title":"new-a"}]},{"node_id":b.address,"mutations":[{"kind":"thread_title","thread_id":wb.id,"expected_revision":0,"title":"new-b"}]}]})).unwrap();
		(a, b, manifest, wa.id, wb.id)
	}
	.boxed()
}
struct Node {
	f: Federation,
	server: Option<Arc<common::PeerServerGuard>>,
	client: Arc<reinhardt::test::APIClient>,
	listen: std::net::SocketAddr,
	/// The Tenant's default Node, once `pair` has written it.
	address: String,
	/// A Subject Credential of the Tenant's `alice`, which the requests carry (#484).
	subject_token: String,
	// Real-process cases keep this socket owned across stop, SIGKILL and exec.
	reservation: Reservation,
	application: common::TestApplication,
	runtime: common::RuntimeFixture,
	_capacity: Option<tokio::sync::OwnedSemaphorePermit>,
}
impl Node {
	async fn stop(&mut self) {
		if let Some(server) = self.server.take() {
			server.shutdown().await;
		}
		if self.reservation.is_some() {
			// Child readiness must use a fresh connection to the inherited socket,
			// rather than an idle keep-alive connection to the previous server.
			self.f.client = reqwest::Client::new();
			self.client = Arc::new(
				reinhardt::test::APIClient::builder()
					.base_url(&self.f.config.endpoint)
					.timeout(std::time::Duration::from_secs(5))
					.build(),
			);
		}
	}
	/// Name this Node's database in step failures, which list sessions by database.
	fn stage(&self, action: &str, step: &str) -> String {
		format!(
			"{action} {} (database {}): {step}",
			self.f.config.deployment, self.runtime.schema
		)
	}
	/// Stop serving and close both pools. Each step is bounded because a pool
	/// close waits for every checked-out connection to return (#308).
	async fn close(&mut self, action: &str) {
		let environment = self.runtime.environment();
		environment
			.bounded(self.stage(action, "stop the HTTP server"), self.stop())
			.await;
		environment
			.bounded(
				self.stage(action, "close the pool"),
				self.f.store.pool.close(),
			)
			.await;
		environment
			.bounded(
				self.stage(action, "close the control pool"),
				self.f.store.control_pool.close(),
			)
			.await;
	}
	async fn restart(&mut self) {
		// Act: close and reconnect the participant pools, then rebind its stable origin.
		self.close("restart").await;
		let environment = self.runtime.environment();
		let store = environment
			.bounded(
				self.stage("restart", "reconnect the store"),
				common::native_store(
					&self.f.config.database_url,
					self.f.config.deployment.as_str(),
				),
			)
			.await;
		let original = self.f.clone();
		self.f = Federation {
			registry: Registry::new(store.pool.clone(), &store.deployment)
				.unwrap()
				.with_keyless_origins(original.store.keyless.clone()),
			store,
			notify: Arc::new(tokio::sync::Notify::new()),
			..original.clone()
		};
		// A restarted Node keeps its Deployment's egress and permitted origins.
		common::peering::carry_over(&mut self.f, &original);
		self.f = self.f.clone().bind_in_process();
		self.application = environment
			.bounded(
				self.stage("restart", "rebuild the application"),
				common::application(self.f.clone()),
			)
			.await;
		environment
			.bounded(
				self.stage("restart", "serve the stable origin"),
				self.serve(self.application.native_router()),
			)
			.await;
	}
	async fn serve(&mut self, router: Arc<reinhardt::ServerRouter>) {
		// Act: replace the live participant routes while preserving its advertised port.
		self.stop().await;
		let listener = Arc::new(self.listener().await);
		self.server = Some(Arc::new(common::PeerServerGuard::spawn(
			listener, router, None,
		)));
	}
	async fn listener(&self) -> tokio::net::TcpListener {
		match &self.reservation {
			Some(listener) => {
				tokio::net::TcpListener::from_std(listener.try_clone().unwrap()).unwrap()
			}
			None => tokio::net::TcpListener::bind(self.listen)
				.await
				.unwrap_or_else(|error| {
					panic!(
						"fixture {} bind {}: {error}",
						self.f.config.deployment, self.listen
					)
				}),
		}
	}
	async fn request(
		&self,
		method: reqwest::Method,
		path: &str,
		body: Option<Value>,
	) -> (u16, Value) {
		// Node administration is Tenant administration, held only through a
		// Tenant Administrator's browser Mapping (#484, ADR 0102).
		if method == reqwest::Method::POST
			&& let ["", "api", "tenants", tenant, "nodes", ..] =
				path.split('/').collect::<Vec<_>>().as_slice()
		{
			return common::administer_node(&self.f, tenant, path, body.unwrap_or(Value::Null))
				.await;
		}
		// Participant listing administers the Deployment; every other route here is
		// Tenant content, which only a Tenant Subject reaches.
		let bearer = if path == "/api/transactions/participants" {
			&common::administrator_token(&self.f.store.pool).await
		} else {
			&self.subject_token
		};
		let mut request = self
			.client
			.request(method.clone(), path)
			.header("Authorization", format!("Bearer {bearer}"));
		if method == reqwest::Method::POST {
			request = request.json(&body.unwrap_or(Value::Null));
		} else if let Some(body) = body {
			request = request.json(&body);
		}
		let response = if matches!(method, reqwest::Method::GET | reqwest::Method::POST) {
			request.send().await.unwrap()
		} else {
			// Preserve the existing five-second bound on other protocol methods.
			tokio::time::timeout(std::time::Duration::from_secs(5), request.send())
				.await
				.unwrap()
				.unwrap()
		};
		(
			response.status_code(),
			response.json_value().unwrap_or(Value::Null),
		)
	}
	async fn get(&self, path: &str) -> (u16, Value) {
		self.request(reqwest::Method::GET, path, None).await
	}
	/// Creates the Deployment's Tenant and records its default Node's address.
	async fn join(&mut self) {
		common::tenant_scope(&self.f.store, "acme").await;
		self.subject_token = common::subject_credential(&self.f.store, "acme", "alice").await;
		self.address = common::default_node(&self.f.store, "acme")
			.await
			.to_string();
	}
	fn node_address(&self) -> aidash_domain::nodes::NodeAddress {
		aidash_domain::nodes::NodeAddress::parse(&self.address).unwrap()
	}
	/// The Tenant's mapping from `source`'s default Node, as `subject`.
	fn mapping(
		&self,
		source: &Node,
		credential_id: Uuid,
		enabled: bool,
		expected_revision: i64,
	) -> aidash_server::authorization::peer::PeerMappingInput {
		aidash_server::authorization::peer::PeerMappingInput {
			node: self.node_address().node,
			source_node: source.node_address(),
			source_subject: "alice".into(),
			credential_id,
			enabled,
			expected_revision,
		}
	}
	/// The Sender for work the Tenant's default Node does as itself.
	fn sender(&self) -> aidash_domain::federation::route::Sender {
		aidash_domain::federation::route::Sender {
			tenant: aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			node: None,
			subject: None,
		}
	}
	/// Allows or refuses atomic transactions with `remote`'s Node, replacing the
	/// registration that holds `revision`. Returns the route's status.
	async fn set_trust(&self, remote: &Node, enabled: bool, revision: i64) -> u16 {
		let owner = self.address.rsplit('/').next().unwrap();
		let mut body = common::peering::registration(
			&remote.address,
			Some((
				&remote.f.config.endpoint,
				&common::peering::key_id(&remote.f),
			)),
		);
		body["atomic_transactions"] = json!(enabled);
		body["expected_revision"] = json!(revision);
		// Registrations are administered through a Tenant Administrator Mapping (#484).
		common::BrowserMapping::new(&self.f, "acme", "alice")
			.await
			.send(
				"POST",
				&common::peering::registration_path("acme", owner),
				body,
			)
			.await
			.0
	}
	async fn cleanup(mut self) {
		self.close("clean up").await;
	}
}
impl Drop for Node {
	fn drop(&mut self) {
		if let Some(server) = &self.server {
			server.abort();
		}
	}
}
// Fixture state represents a subject transaction durably admitted before the
// cross-node submission suspension. Production Deployment Administrator admission creates the
// coordinator; ORM fixture records retain its immutable subject authority.
async fn fixture_origin(node: &Node) -> Value {
	let credential = test_root(async |outside| aidash_server::authorization::Authorization {
		pool: node.f.store.control_pool.clone(),
	}
	.credentials(outside,"acme")
	.await).await
	.unwrap()
	.into_iter()
	// Listed newest first: the Subject Credential the requests carry is the newest.
	.find(|credential| credential.subject == "alice")
	.unwrap();
	json!({"credential_id":credential.id,"tenant":credential.tenant,"subject":credential.subject})
}

fn fixture_preflight(manifest: &Manifest, seed: &str, origin: &Value, node: &str) -> Value {
	let origin = aidash_domain::transactions::authority::Origin {
		credential_id: serde_json::from_value(origin["credential_id"].clone()).unwrap(),
		tenant: origin["tenant"].as_str().unwrap().into(),
		subject: origin["subject"].as_str().unwrap().into(),
	};
	let request =
		aidash_application::transactions::authority::sealed_request(manifest, seed, &origin, node)
			.unwrap();
	json!({
		"id":request.id,"coordinator":request.coordinator,"digest":request.digest,
		"origin":{"credential_id":origin.credential_id,"tenant":origin.tenant,"subject":origin.subject},
		"recipients":request.recipients,
		"targets":request.targets.into_iter().map(|target| json!({
			"kind":target.kind,"id":target.id,"task_id":target.task_id
		})).collect::<Vec<_>>()
	})
}

async fn seed_existing_scoped_transaction(
	source: &Node,
	manifest: &Manifest,
	participants: &[&Node],
) {
	use aidash_server::apps::federation::transactions::models::{AtomicPreflights, AtomicSubjects};
	use reinhardt::db::orm::Model;
	assert_eq!(participants.len(), manifest.participants.len());
	// Admitted as the host does: a Deployment Administrator has no HTTP route to
	// submit a transaction (#484).
	let seed = test_root(async |outside| coordinator::submit(outside, &source.f, manifest).await)
		.await
		.unwrap()
		.seed;
	let origin = fixture_origin(source).await;
	let lease =
		DatabaseConnectionLease::register(source.f.store.control_pool.connection()).unwrap();
	let record = AtomicSubjects::build()
		.id(manifest.id)
		.binding(origin.clone().into())
		.finish();
	AtomicSubjects::objects()
		.create_with_conn(&mut lease.handle(), &record)
		.await
		.unwrap();
	for node in participants {
		let local = fixture_origin(node).await;
		let binding = json!({
			"request":fixture_preflight(manifest, &seed, &origin, &node.address),
			"local":local,"subjects":[local["subject"]]
		});
		let lease =
			DatabaseConnectionLease::register(node.f.store.control_pool.connection()).unwrap();
		let record = AtomicPreflights::build()
			.id(manifest.id)
			.binding(binding.into())
			.finish();
		AtomicPreflights::objects()
			.create_with_conn(&mut lease.handle(), &record)
			.await
			.unwrap();
	}
}

async fn assert_no_transaction_state(nodes: &[&Node], id: Uuid) {
	assert_transaction_not_admitted(nodes, id, None).await;
}

async fn assert_transaction_not_admitted(
	nodes: &[&Node],
	id: Uuid,
	allowed_preflight: Option<(&Node, &Manifest)>,
) {
	use aidash_server::apps::federation::transactions::models::{
		AtomicAuthorityAttempts, AtomicCoordinator, AtomicHistory, AtomicParticipant,
		AtomicPreflights, AtomicSubjects, AtomicVote,
	};
	use reinhardt::db::orm::Model;
	for node in nodes {
		let lease =
			DatabaseConnectionLease::register(node.f.store.control_pool.connection()).unwrap();
		macro_rules! empty {
			($model:ty, $field:expr) => {
				assert!(
					<$model>::objects()
						.filter($field.eq(id))
						.all_with_db(&mut lease.handle())
						.await
						.unwrap()
						.is_empty(),
					"rejected transaction {id} persisted {} on {}",
					stringify!($model),
					node.f.config.deployment
				);
			};
		}
		empty!(AtomicCoordinator, AtomicCoordinator::field_id());
		empty!(AtomicSubjects, AtomicSubjects::field_id());
		if let Some((_, manifest)) =
			allowed_preflight.filter(|(peer, _)| peer.address == node.address)
		{
			// The peer can commit its metadata-only preflight before a sibling
			// refuses. That binding does not admit the transaction.
			let preflights = AtomicPreflights::objects()
				.filter(AtomicPreflights::field_id().eq(id))
				.all_with_db(&mut lease.handle())
				.await
				.unwrap();
			for preflight in preflights {
				let request = &preflight.binding["request"];
				assert_eq!(request["id"], json!(id));
				assert_eq!(request["coordinator"], json!(manifest.coordinator));
				assert!(
					request["recipients"]
						.as_array()
						.unwrap()
						.contains(&json!(node.address))
				);
			}
		} else {
			empty!(AtomicPreflights, AtomicPreflights::field_id());
		}
		empty!(AtomicParticipant, AtomicParticipant::field_id());
		empty!(AtomicVote, AtomicVote::field_transaction_id());
		empty!(AtomicHistory, AtomicHistory::field_transaction_id());
		empty!(
			AtomicAuthorityAttempts,
			AtomicAuthorityAttempts::field_transaction_id()
		);
	}
}

async fn peer_preflight(source: &Node, target: &Node, manifest: &Manifest) -> (u16, Value) {
	// A preflight checks only the digest's shape, so any seed seals it.
	let seed = "5e".repeat(32);
	let origin = fixture_origin(source).await;
	let response = common::peering::signed(
		&source.f.client,
		&target.f.config.endpoint,
		"/transactions/preflight",
		(&source.f, &source.node_address()),
		&target.node_address(),
		"alice",
		&fixture_preflight(manifest, &seed, &origin, &target.address),
	)
	.await
	.send()
	.await
	.unwrap();
	let status = response.status().as_u16();
	let body = response.json().await.unwrap();
	(status, body)
}

/// Every participant that recorded `manifest` holds only its own part
/// (ADR 0151): no other participant's mutation reached its records.
async fn assert_only_own_parts(nodes: &[&Node], manifest: &Manifest) {
	use aidash_server::apps::federation::transactions::models::AtomicParticipant;
	use reinhardt::db::orm::Model;
	for node in nodes {
		let lease =
			DatabaseConnectionLease::register(node.f.store.control_pool.connection()).unwrap();
		let rows = AtomicParticipant::objects()
			.filter(AtomicParticipant::field_id().eq(manifest.id))
			.all_with_db(&mut lease.handle())
			.await
			.unwrap();
		for row in rows {
			let share: aidash_domain::transactions::share::Share =
				serde_json::from_value(row.manifest.0.clone()).unwrap();
			assert_eq!(share.part.node_id, node.address);
			let stored = row.manifest.0.to_string();
			for other in manifest
				.participants
				.iter()
				.filter(|participant| participant.node_id != node.address)
			{
				for mutation in &other.mutations {
					let aidash_server::transactions::Mutation::ThreadTitle { thread_id, .. } =
						mutation
					else {
						continue;
					};
					assert!(
						!stored.contains(&thread_id.to_string()),
						"{} holds {}'s target",
						node.address,
						other.node_id
					);
				}
			}
		}
	}
}

async fn steps(node: &Node, id: Uuid, count: usize) {
	for _ in 0..count {
		aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &node.f, id).await
		})
		.await
		.unwrap();
	}
}
async fn complete(node: &Node, id: Uuid) -> aidash_server::transactions::Status {
	for _ in 0..40 {
		let state = aidash_server::database::test_root(async |outside| {
			coordinator::advance(outside, &node.f, id).await
		})
		.await
		.unwrap();
		if state.complete {
			return state;
		}
	}
	panic!(
		"transaction did not finish: {:?}",
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside, &node.f, id
		)
		.await)
		.await
		.unwrap()
	);
}
async fn unavailable(node: &Node, thread: Uuid) {
	for path in [
		"/api/state".to_string(),
		"/api/registry".into(),
		format!("/api/threads/{thread}"),
		"/api/events".into(),
		"/.well-known/aidash".into(),
	] {
		assert_eq!(node.get(&path).await.0, 503, "{path}");
	}
	assert_eq!(node.get("/health").await.0, 200);
	let (session_status, session) = node.get("/api/session").await;
	assert_eq!(session_status, 200);
	assert_eq!(session["access"]["kind"], "subject");
	assert_eq!(node.get("/api/transactions/participants").await.0, 200);
	assert!(matches!(
		aidash_server::harness::Harness {
			federation: node.f.clone()
		}
		.worker_once()
		.await,
		Err(Error::TransactionPending)
	));
	assert!(matches!(
		test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &node.f).await
		})
		.await,
		Err(Error::TransactionPending)
	));
	assert!(
		node.f
			.store
			.update_title(&TEST_FIXTURE, thread, 0, "bypass")
			.await
			.is_err(),
		"statement trigger must reject a direct write"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn abort_records_a_durable_decision_while_recovery_owns_the_transition_lease(
	#[future(awt)] pair: Pair,
) {
	let (a, b, manifest, wa, wb) = pair;
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 4).await; // Both votes are prepared, still undecided.
	let mut transition =
		a.f.store
			.control_pool
			.begin_elsewhere(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	aidash_server::database::lock_order::advisory_xact(
		transition.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryAtomic,
		aidash_server::database::lock_order::LockKey::Uuid(manifest.id),
		vec![SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				Expr::value(format!("atomic:{}", manifest.id)).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	// A recovery step can hold this lease during slow peer I/O. A durable abort
	// must not be lost merely because that step is in flight.
	let aborted = test_root(async |outside| coordinator::abort(outside, &a.f, manifest.id).await)
		.await
		.unwrap();
	transition.commit().await.unwrap();
	assert_eq!(aborted.decision.as_deref(), Some("ABORT"));
	assert!(!aborted.complete);
	assert_eq!(
		test_root(async |outside| coordinator::abort(outside, &a.f, manifest.id).await)
			.await
			.unwrap()
			.decision
			.as_deref(),
		Some("ABORT")
	);
	let final_state = complete(&a, manifest.id).await;
	assert_eq!(final_state.decision.as_deref(), Some("ABORT"));
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	let decisions: i64 = { let query_bind_1 = manifest.id; sqlx::query_scalar(&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new("atomic_history"))
			.and_where(SimpleExpr::CustomWithExpr("(transaction_id = ? AND role = 'coordinator' AND phase IN ('COMMIT', 'ABORT'))".to_owned(), vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()]))
			.to_string(reinhardt::query::PostgresQueryBuilder))
	.fetch_one(a.f.store.control_pool.fixture_driver())
	.await }
	.unwrap();
	assert_eq!(decisions, 1);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn two_node_commit_hides_partial_application_and_releases_only_after_all_apply(
	#[future(awt)] pair: Pair,
) {
	let (a, b, manifest, wa, wb) = pair;
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 2).await;
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	assert!(matches!(
		a.f.request::<Value>(
			&a.sender(),
			b.address.as_str(),
			reqwest::Method::POST,
			"/scoped/discover",
			Some(&json!({}))
		)
		.await,
		Err(Error::TransactionPending)
	));
	steps(&a, manifest.id, 2).await; // Both prepared; speculative writes rolled back.
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	steps(&a, manifest.id, 1).await; // Durable commit precedes any application.
	assert_eq!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("COMMIT")
	);
	assert!(
		test_root(async |outside| coordinator::abort(outside, &a.f, manifest.id).await)
			.await
			.is_err()
	);
	assert!(
		!test_root(async |outside| coordinator_records::transition(
			outside,
			&a.f.store.control_pool,
			manifest.id,
			CoordinatorTransition::Decide(AtomicCoordinatorDecision::Abort),
			"late conflicting decision",
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("COMMIT")
	);
	steps(&a, manifest.id, 1).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.title,
		"new-a"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	steps(&a, manifest.id, 1).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.title,
		"new-b"
	);
	assert!(
		!aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.visible
	);
	steps(&a, manifest.id, 1).await; // Visibility certificate, barriers still retained.
	assert!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.visible
	);
	steps(&a, manifest.id, 1).await;
	assert_eq!(a.get(&format!("/api/threads/{wa}")).await.0, 200);
	assert_eq!(b.get(&format!("/api/threads/{wb}")).await.0, 503);
	let done = complete(&a, manifest.id).await;
	assert!(done.visible);
	for (node, thread) in [(&a, wa), (&b, wb)] {
		assert_eq!(node.get(&format!("/api/threads/{thread}")).await.0, 200);
		assert_eq!(
			aidash_server::database::test_root(async |outside| participant::finish(
				outside,
				&node.f,
				None,
				a.address.as_str(),
				&common::share(&a.f, &manifest, &node.address).await
			)
			.await)
			.await
			.unwrap()
			.phase
			.as_str(),
			"COMMITTED"
		);
		let updates: i64 = {
			let query_bind_1 = thread;
			sqlx::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::Expr::cust("COUNT(*)"))
					.from(reinhardt::query::Alias::new("events"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(thread_id = ? AND kind = 'thread.updated')".to_owned(),
						vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(node.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		assert_eq!(updates, 1);
	}
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn stale_prepare_aborts_every_node_and_delayed_reserve_cannot_resurrect_it(
	#[future(awt)] pair: Pair,
) {
	let (a, b, mut manifest, wa, wb) = pair;
	if let aidash_server::transactions::Mutation::ThreadTitle {
		expected_revision, ..
	} = &mut manifest.participants[1].mutations[0]
	{
		*expected_revision = 9;
	}
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	let done = complete(&a, manifest.id).await;
	assert_eq!(done.decision.as_deref(), Some("ABORT"));
	assert!(!done.visible);
	for (node, thread) in [(&a, wa), (&b, wb)] {
		assert_eq!(
			aidash_server::database::test_root(async |outside| node
				.f
				.store
				.thread(outside, &TEST_FIXTURE, thread)
				.await)
			.await
			.unwrap()
			.revision,
			0
		);
		assert_eq!(node.get(&format!("/api/threads/{thread}")).await.0, 200);
		assert_eq!(
			{
				let before = common::share(&a.f, &manifest, &node.address).await;
				test_root(async |outside| {
					participant::reserve(outside, &node.f, None, a.address.as_str(), &before).await
				})
				.await
			}
			.unwrap()
			.phase
			.as_str(),
			"ABORTED"
		);
		assert_eq!(
			aidash_server::database::test_root(async |outside| participant::finish(
				outside,
				&node.f,
				None,
				a.address.as_str(),
				&common::share(&a.f, &manifest, &node.address).await
			)
			.await)
			.await
			.unwrap()
			.phase
			.as_str(),
			"ABORTED"
		);
	}
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn partition_after_commit_retains_barriers_and_restart_recovers_the_same_decision(
	#[future(awt)] pair: Pair,
) {
	let (mut a, mut b, manifest, wa, wb) = pair;
	let a_file = common::peering::key_file(&a.f).unwrap();
	let b_file = common::peering::key_file(&b.f).unwrap();
	let mut a_keys = sender_schedule::SenderSchedule::install(&mut a.f, a_file).await;
	let mut b_keys = sender_schedule::SenderSchedule::install(&mut b.f, b_file).await;
	a.application.context.set_singleton(a.f.clone());
	b.application.context.set_singleton(b.f.clone());
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 5).await;
	b.stop().await;
	steps(&a, manifest.id, 2).await;
	let waiting = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &a.f, manifest.id).await
	})
	.await
	.unwrap();
	assert_eq!(waiting.decision.as_deref(), Some("COMMIT"));
	assert!(!waiting.visible);
	assert!(waiting.last_error.is_some());
	unavailable(&a, wa).await;
	a_keys.activate(&a.f).await;
	b_keys.activate(&b.f).await;
	a.restart().await;
	b.restart().await;
	a_keys.reload(&mut a.f).await;
	b_keys.reload(&mut b.f).await;
	a.application.context.set_singleton(a.f.clone());
	b.application.context.set_singleton(b.f.clone());
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	// Real remote Finish and its reverse durable-decision read must learn B
	// before virtualizing only the sender's retirement clock.
	steps(&a, manifest.id, 1).await;
	let applied = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &a.f, manifest.id).await
	})
	.await
	.unwrap();
	assert!(
		applied.last_error.is_none(),
		"first pending-COMMIT Finish failed: recorded last_error={:?}",
		applied.last_error
	);
	assert_eq!(applied.decision.as_deref(), Some("COMMIT"));
	assert!(!applied.visible);
	a_keys.assert_selected(true);
	b_keys.assert_selected(true);
	a_keys.assert_trusted_by(&b.f, &b.address, &a.address).await;
	b_keys.assert_trusted_by(&a.f, &a.address, &b.address).await;
	// Authentication-only persistence must neither release visibility nor allow
	// an ordinary registration edit through the still-pending atomic barrier.
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	assert_eq!(
		b.request(
			reqwest::Method::POST,
			&common::peering::registration_path("acme", b.node_address().node.as_str()),
			Some(json!({"source_node":a.address,"atomic_transactions":false,"enabled":false,"expected_revision":1})),
		)
		.await.0,
		503
	);
	a_keys.retire_sender(&a.f).await;
	b_keys.retire_sender(&b.f).await;
	// Reconnect again with learned trust and reload authoritative File sources.
	a.restart().await;
	b.restart().await;
	a_keys.reload(&mut a.f).await;
	b_keys.reload(&mut b.f).await;
	a.application.context.set_singleton(a.f.clone());
	b.application.context.set_singleton(b.f.clone());
	a_keys.assert_trusted_by(&b.f, &b.address, &a.address).await;
	b_keys.assert_trusted_by(&a.f, &a.address, &b.address).await;
	let done = complete(&a, manifest.id).await;
	assert_eq!(done.decision.as_deref(), Some("COMMIT"));
	a_keys.assert_selected(false);
	b_keys.assert_selected(false);
	assert_eq!(
		complete(&a, manifest.id).await.decision.as_deref(),
		Some("COMMIT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn overlapping_coordinators_use_the_same_node_order_without_lost_updates(
	#[future(awt)] pair: Pair,
) {
	let (a, b, first, wa, wb) = pair;
	let mut second = first.clone();
	second.id = Uuid::new_v4();
	second.coordinator = b.address.clone();
	test_root(async |outside| coordinator::submit(outside, &a.f, &first).await)
		.await
		.unwrap();
	test_root(async |outside| coordinator::submit(outside, &b.f, &second).await)
		.await
		.unwrap();
	steps(&a, first.id, 1).await;
	steps(&b, second.id, 1).await;
	let waiting = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &b.f, second.id).await
	})
	.await
	.unwrap();
	assert!(waiting.decision.is_none());
	assert!(waiting.last_error.is_some());
	assert_eq!(
		complete(&a, first.id).await.decision.as_deref(),
		Some("COMMIT")
	);
	assert_eq!(
		complete(&b, second.id).await.decision.as_deref(),
		Some("ABORT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn thread_task_execution_and_completion_message_commit_together_once(
	#[future(awt)] pair: Pair,
) {
	use aidash_server::{
		domain::{NewTask, qualified_agent},
		registry::Entry,
	};
	let (a, b, mut manifest, wa, _wb) = pair;
	let agent:Entry=serde_json::from_value(json!({"id":"executor","version":"1.0.0","kind":"agent","name":{"en":"Executor"},"description":{"en":"Atomic fixture"},"config":{"model":{"id":"fixture","version":"1.0.0"},"instructions":"Atomic execution","bindings":[],"remove_default":[]}})).unwrap();
	let model: Entry = serde_json::from_value(json!({"id":"fixture","version":"1.0.0","kind":"model","name":{"en":"Atomic model"},"description":{"en":"Pinned execution fixture"},"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://localhost:19999/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}})).unwrap();
	test_root(async |outside| {
		b.f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				model,
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		b.f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				agent.clone(),
			)
			.await
	})
	.await
	.unwrap();

	let owner = qualified_agent(&b.node_address(), &agent.id, &agent.version);
	let task =
		a.f.store
			.create_task(
				&TEST_FIXTURE,
				wa,
				&NewTask {
					task_model: None,
					title: "Atomic task".into(),
					description: "Finish with the remote execution".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"deployment_administrator",
				None,
			)
			.await
			.unwrap();
	aidash_server::database::test_root(async |outside| {
		a.f.store
			.claim(outside, &TEST_FIXTURE, task.id, 0, &owner, &agent)
			.await
	})
	.await
	.unwrap();
	let task =
		a.f.store
			.transition(
				&TEST_FIXTURE,
				task.id,
				1,
				&owner,
				aidash_server::domain::TaskStatus::Running,
			)
			.await
			.unwrap();
	{
		let query_bind_1 = task.id;
		let query_bind_2 = b.address.as_str();
		let query_bind_3 = &agent.id;
		let query_bind_4 = &agent.version;
		sqlx::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("delegations"))
				.columns([
					reinhardt::query::Alias::new("task_id"),
					reinhardt::query::Alias::new("node_id"),
					reinhardt::query::Alias::new("agent_id"),
					reinhardt::query::Alias::new("agent_version"),
					reinhardt::query::Alias::new("tenant"),
				])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_4.to_owned()).into()],
						))
						.expr(reinhardt::query::Expr::value("acme"))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(a.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let run = common::remote_run_in(
		&b.f.store,
		"acme",
		&task,
		a.address.as_str(),
		&agent.id,
		&agent.version,
	)
	.await;
	{ let query_bind_1 = run.id; let query_bind_2 = common::tool_pending(json!({"response":{"text":"one committed result","tool_calls":[],"input_tokens":0,"output_tokens":0},"cursor":0})); sqlx::query(&reinhardt::query::Query::update().table(reinhardt::query::Alias::new("task_executions")).value_expr(reinhardt::query::Alias::new("phase"), reinhardt::query::Expr::cust("'TOOL_CALL'")).value_expr(reinhardt::query::Alias::new("pending"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![reinhardt::query::Expr::value(query_bind_2.to_owned()).into()])).and_where(SimpleExpr::CustomWithExpr("(id = ?)".to_owned(), vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()])).to_string(reinhardt::query::PostgresQueryBuilder))
        .execute(b.f.store.pool.fixture_driver())
        .await }
        .unwrap();
	manifest.participants[0].mutations.push(serde_json::from_value(json!({"kind":"complete_task","task_id":task.id,"expected_revision":task.revision,"text":"one committed result"})).unwrap());
	manifest.participants[1].mutations.push(
		serde_json::from_value(
			json!({"kind":"finish_run","run_id":run.id,"task_id":task.id,"expected_revision":run.revision}),
		)
		.unwrap(),
	);
	let mut invalid = manifest.clone();
	invalid.id = Uuid::new_v4();
	{
		let query_bind_1 = run.id;
		let query_bind_2 = json!([{"id":"unfinished","name":"http","arguments":{}}]);
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(JSONB_SET(pending, '{data,response,tool_calls}', ?))".to_owned(),
						vec![reinhardt::query::Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(b.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	test_root(async |outside| coordinator::submit(outside, &a.f, &invalid).await)
		.await
		.unwrap();
	assert_eq!(
		complete(&a, invalid.id).await.decision.as_deref(),
		Some("ABORT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Running
	);
	assert!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.snapshot(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.is_empty()
	);
	{
		let query_bind_1 = run.id;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					reinhardt::query::Expr::cust(
						"JSONB_SET(pending, '{data,response,tool_calls}', CAST('[]' AS JSONB))",
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(b.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	let committed = complete(&a, manifest.id).await;
	assert_eq!(
		committed.decision.as_deref(),
		Some("COMMIT"),
		"{committed:?}"
	);
	for _ in 0..2 {
		aidash_server::database::test_root(async |outside| {
			participant::finish(
				outside,
				&a.f,
				None,
				a.address.as_str(),
				&common::share(&a.f, &manifest, &a.address).await,
			)
			.await
		})
		.await
		.unwrap();
		aidash_server::database::test_root(async |outside| {
			participant::finish(
				outside,
				&b.f,
				None,
				a.address.as_str(),
				&common::share(&a.f, &manifest, &b.address).await,
			)
			.await
		})
		.await
		.unwrap();
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Completed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	let completions = aidash_server::database::test_root(async |outside| {
		a.f.store.snapshot(outside, &TEST_FIXTURE, wa).await
	})
	.await
	.unwrap()
	.messages
	.into_iter()
	.filter(|message| message.completion.is_some())
	.collect::<Vec<_>>();
	assert_eq!(completions.len(), 1);
	assert_eq!(completions[0].sender, owner);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn participant_pulls_only_durable_decisions_and_never_guesses_after_timeout(
	#[future(awt)] pair: Pair,
) {
	let (mut a, b, manifest, wa, wb) = pair;
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 4).await;
	a.stop().await;
	assert_eq!(
		test_root(async |outside| participant::recover_once(outside, &b.f).await)
			.await
			.unwrap(),
		0
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	unavailable(&b, wb).await;
	a.restart().await;
	steps(&a, manifest.id, 1).await;
	// The coordinator has not sent apply, but a participant can recover its vote.
	assert_eq!(
		test_root(async |outside| participant::recover_once(outside, &b.f).await)
			.await
			.unwrap(),
		1
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	assert_eq!(
		complete(&a, manifest.id).await.decision.as_deref(),
		Some("COMMIT")
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_existing_sse_stream_waits_for_atomic_visibility_before_emitting_changes(
	event_streams: aidash_server::sse::Service,
	#[from(test_environment)] _environment: EnvironmentFuture,
	#[future(awt)]
	#[from(pair)]
	#[with(_environment.clone(),false,event_streams.clone())]
	pair: Pair,
) {
	use futures_util::StreamExt;
	let (a, b, manifest, wa, _wb) = pair;
	// APIClient buffers bodies; the fixture-owned raw client preserves incremental SSE polling (#6661).
	let response = a
		.application
		.streaming_http
		.get(
			a.application
				.url(format!("/api/events/stream?thread_id={wa}")),
		)
		.bearer_auth(&a.subject_token)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	let mut stream = response.bytes_stream();
	let first = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(String::from_utf8_lossy(&first).contains("thread.created"));
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 6).await;
	tokio::time::timeout(std::time::Duration::from_secs(3), async {
		while event_streams.snapshot().visibility_waiters != 1 {
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the SSE reader must observe the closed transaction visibility gate");
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(300), stream.next())
			.await
			.is_err()
	);
	complete(&a, manifest.id).await;
	let event = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(String::from_utf8_lossy(&event).contains("new-a"));
	assert_eq!(event_streams.snapshot().visibility_waiters, 0);
	drop(stream);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn peer_trust_denial_aborts_promptly_and_revocation_preserves_admitted_recovery(
	#[future(awt)] pair: Pair,
) {
	let (a, b, manifest, wa, wb) = pair;
	assert_eq!(b.set_trust(&a, false, 1).await, 200);
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 2).await;
	// A terminal peer rejection must abort immediately, without waiting for the deadline.
	assert_eq!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("ABORT")
	);
	complete(&a, manifest.id).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);

	assert_eq!(b.set_trust(&a, true, 2).await, 200);
	let mut admitted = manifest.clone();
	admitted.id = Uuid::new_v4();
	// An authenticated peer cannot claim that a different node coordinates its manifest.
	let mut forged = admitted.clone();
	forged.coordinator = b.address.clone();
	let body = serde_json::to_vec(&common::share(&a.f, &forged, &b.address).await).unwrap();
	let token = common::peering::token(
		a.f.config.deployment_key.as_deref().unwrap(),
		a.f.config.deployment.as_str(),
		&a.address,
		&b.address,
		"",
		("POST", "/transactions/reserve", &body),
	)
	.await;
	let mut request =
		a.f.client
			.post(format!(
				"{}/federation/v0.1/transactions/reserve",
				b.f.config.endpoint
			))
			.header("content-type", "application/json")
			.body(body);
	for (name, value) in common::peering::peer_headers(&token) {
		request = request.header(name, value);
	}
	let response = request.send().await.unwrap();
	assert_eq!(response.status(), 403);
	assert_eq!(b.get(&format!("/api/threads/{wb}")).await.0, 200);
	test_root(async |outside| coordinator::submit(outside, &a.f, &admitted).await)
		.await
		.unwrap();
	steps(&a, admitted.id, 2).await;
	// The registration is guarded like any other Tenant data: while `b` holds
	// the transaction's barrier it cannot be revoked, so the admitted
	// transaction recovers and commits.
	assert_eq!(b.set_trust(&a, false, 3).await, 503);
	assert_eq!(
		complete(&a, admitted.id).await.decision.as_deref(),
		Some("COMMIT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn every_durable_transition_survives_fresh_pools_and_http_servers(#[future(awt)] pair: Pair) {
	let (mut a, mut b, manifest, wa, wb) = pair;
	let environment = a.runtime.environment();
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	let mut transitions = 0;
	loop {
		// Restarts bound their own steps; name the protocol steps between them (#308).
		a.restart().await;
		b.restart().await;
		transitions += 1;
		let state = environment
			.bounded(
				format!("transition {transitions}: advance"),
				aidash_server::database::test_root(async |outside| {
					coordinator::advance(outside, &a.f, manifest.id).await
				}),
			)
			.await
			.unwrap();
		if !state.visible {
			// No node may expose a new value before the global visibility decision.
			for (node, thread) in [(&a, wa), (&b, wb)] {
				let (status, value) = environment
					.bounded(
						format!(
							"transition {transitions}: read {} thread",
							node.f.config.deployment
						),
						node.get(&format!("/api/threads/{thread}")),
					)
					.await;
				assert!(
					status == 503 || (status == 200 && value["thread"]["revision"] == 0),
					"{status}: {value}"
				);
			}
		}
		if state.complete {
			break;
		}
		assert!(transitions < 20);
	}
	assert_eq!(transitions, 11);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn undecided_deadline_aborts_without_publishing_prepared_mutations(
	#[future(awt)] pair: Pair,
) {
	let (a, b, mut manifest, wa, wb) = pair;
	manifest.deadline = Utc::now() + Duration::seconds(2);
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 4).await;
	let remaining = (manifest.deadline - Utc::now())
		.to_std()
		.unwrap_or_default();
	tokio::time::sleep(remaining + std::time::Duration::from_millis(10)).await;
	assert_eq!(
		complete(&a, manifest.id).await.decision.as_deref(),
		Some("ABORT")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wb)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[timeout(common::TEST_BOUND)]
#[tokio::test]
async fn actual_worker_sigkill_after_commit_recovers_without_replaying_effects(
	#[future(awt)] pair: Pair,
	#[from(reinhardt::test::fixtures::temp_dir)] worker_directory: tempfile::TempDir,
	#[from(reinhardt::test::fixtures::temp_dir)] restart_a_directory: tempfile::TempDir,
	#[from(reinhardt::test::fixtures::temp_dir)] restart_b_directory: tempfile::TempDir,
) {
	let (a, mut b, manifest, wa, wb) = pair;
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 5).await;
	b.stop().await;
	// Act: start recovery after the committed transaction and peer partition.
	let mut worker =
		WorkerProcess::start(&a.f, &a.f.config.database_url, "public", worker_directory);
	let reached = tokio::time::timeout(std::time::Duration::from_secs(15), async {
		loop {
			let phase: String = {
				let query_bind_1 = manifest.id;
				sqlx::query_scalar(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("phase")),
						))
						.from(reinhardt::query::Alias::new("atomic_participants"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id = ?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.fetch_one(a.f.store.control_pool.fixture_driver())
				.await
			}
			.unwrap();
			if phase == "APPLIED" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await;
	assert!(
		reached.is_ok(),
		"worker status {:?}; worker log: {}",
		worker.process.try_wait(),
		worker.log()
	);
	drop(worker); // SIGKILL the real coordinator worker, including its recovery loops.
	assert_eq!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("COMMIT")
	);
	unavailable(&a, wa).await;
	b.restart().await;
	// Act: replace killed workers using fresh declared directories.
	let mut restarted_a = WorkerProcess::start(
		&a.f,
		&a.f.config.database_url,
		"public",
		restart_a_directory,
	);
	let mut restarted_b = WorkerProcess::start(
		&b.f,
		&b.f.config.database_url,
		"public",
		restart_b_directory,
	);
	let completed = tokio::time::timeout(std::time::Duration::from_secs(15), async {
		loop {
			if aidash_server::database::test_root(async |outside| {
				coordinator::status(outside, &a.f, manifest.id).await
			})
			.await
			.unwrap()
			.complete
			{
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await;
	assert!(
		completed.is_ok(),
		"restarted worker status {:?}, {:?}; logs: {}\n{}",
		restarted_a.process.try_wait(),
		restarted_b.process.try_wait(),
		restarted_a.log(),
		restarted_b.log()
	);
	drop(restarted_a);
	drop(restarted_b);
	for (node, thread) in [(&a, wa), (&b, wb)] {
		assert_eq!(
			aidash_server::database::test_root(async |outside| node
				.f
				.store
				.thread(outside, &TEST_FIXTURE, thread)
				.await)
			.await
			.unwrap()
			.revision,
			1
		);
		let events: i64 = {
			let query_bind_1 = thread;
			sqlx::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::Expr::cust("COUNT(*)"))
					.from(reinhardt::query::Alias::new("events"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(thread_id = ? AND kind = 'thread.updated')".to_owned(),
						vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(node.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		assert_eq!(events, 1);
	}
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn unreachable_aborted_transactions_cannot_starve_later_local_work(
	#[future(awt)] pair: Pair,
) {
	let (a, mut b, manifest, wa, _wb) = pair;
	for _ in 0..33 {
		let mut old = manifest.clone();
		old.id = Uuid::new_v4();
		test_root(async |outside| coordinator::submit(outside, &a.f, &old).await)
			.await
			.unwrap();
		test_root(async |outside| coordinator::abort(outside, &a.f, old.id).await)
			.await
			.unwrap();
		steps(&a, old.id, 1).await;
	}
	b.stop().await;
	let mut local = manifest.clone();
	local.id = Uuid::new_v4();
	local.participants.truncate(1);
	test_root(async |outside| coordinator::submit(outside, &a.f, &local).await)
		.await
		.unwrap();
	for _ in 0..20 {
		test_root(async |outside| coordinator::recover_once(outside, &a.f).await)
			.await
			.unwrap();
		if aidash_server::database::test_root(async |outside| {
			coordinator::status(outside, &a.f, local.id).await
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
			outside, &a.f, local.id
		)
		.await)
		.await
		.unwrap()
		.complete
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.f
			.store
			.thread(outside, &TEST_FIXTURE, wa)
			.await)
		.await
		.unwrap()
		.revision,
		1
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[case::source_before_any(0, "source", "ABORT")]
#[case::uncertain_source_admission(1, "lost_reply", "ABORT")]
#[case::source_after_one(1, "source", "ABORT")]
#[case::source_after_all(usize::MAX, "source", "COMMIT")]
#[case::receiver_before_admission(1, "receiver", "ABORT")]
#[case::receiver_after_admission(2, "receiver", "COMMIT")]
#[case::trust_before_admission(1, "trust", "ABORT")]
#[case::trust_after_admission(2, "trust", "COMMIT")]
#[case::mapping_before_admission(1, "mapping", "ABORT")]
#[case::mapping_after_admission(2, "mapping", "COMMIT")]
#[case::receiver_policy_denied(0, "denied", "REJECTED")]
#[case::fresh_submission_commits(0, "fresh", "COMMIT")]
#[case::withdrawal_after_preflight(0, "withdrawn", "ABORT")]
#[tokio::test]
async fn mapped_transaction_admission_and_revocation(
	#[case] transitions: usize,
	#[case] revocation: &str,
	#[case] expected: &str,
	#[values(2, 3)] count: usize,

	#[future(awt)]
	#[from(mapped_nodes)]
	#[with(count)]
	nodes: (Pair, Option<Node>),
	fault_signals: FaultSignals,
	http_client: reqwest::Client,
) {
	use aidash_server::authorization::{Authorization, peer::write};
	let (mut a, mut b, mut manifest, _, _) = nodes.0;
	let app_a = a.application.clone();
	let app_b = b.application.clone();
	let (_, mut token_a, task_a) = common::bootstrap(&a.f, &app_a, "http://127.0.0.1:9").await;
	let (_, _, task_b) = common::bootstrap(&b.f, &app_b, "http://127.0.0.1:9").await;
	let wa = aidash_server::database::test_root(async |outside| {
		a.f.store.task(outside, &TEST_FIXTURE, task_a).await
	})
	.await
	.unwrap()
	.thread_id;
	let wb = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, task_b).await
	})
	.await
	.unwrap()
	.thread_id;
	let auth_a = Authorization {
		pool: a.f.store.control_pool.clone(),
	};
	let auth_b = Authorization {
		pool: b.f.store.control_pool.clone(),
	};
	let mut credential_a = test_root(async |outside| auth_a.credentials(outside, "acme").await)
		.await
		.unwrap()
		.into_iter()
		.find(|c| c.subject == "alice")
		.unwrap();
	let credential_b = test_root(async |outside| auth_b.credentials(outside, "acme").await)
		.await
		.unwrap()
		.into_iter()
		.find(|c| c.subject == "alice")
		.unwrap();
	write(&b.f, "acme", b.mapping(&a, credential_b.id, true, 0))
		.await
		.unwrap();
	for (index, thread) in [wa, wb].into_iter().enumerate() {
		manifest.participants[index].mutations =
			vec![aidash_server::transactions::Mutation::ThreadTitle {
				thread_id: thread,
				expected_revision: 0,
				title: "Title".into(),
			}];
	}
	let mut third = None;
	let mut initial_third = nodes.1;
	if count == 3 {
		let mut c = initial_third.take().unwrap();
		c.join().await;
		common::register_pair(
			(&a.f, &a.application, "acme"),
			(&c.f, &c.application, "acme"),
		)
		.await;
		// Registering C issued Mapping credentials on A after `bootstrap`'s, which
		// would no longer be A's newest. Requests and the revocation cases name the
		// newest, so issue the Subject's credential again now (#484).
		token_a = common::subject_credential(&a.f.store, "acme", "alice").await;
		credential_a = test_root(async |outside| auth_a.credentials(outside, "acme").await)
			.await
			.unwrap()
			.into_iter()
			.find(|c| c.subject == "alice")
			.unwrap();
		let app_c = c.application.clone();
		let (_, _, task) = common::bootstrap(&c.f, &app_c, "http://127.0.0.1:9").await;
		let thread = aidash_server::database::test_root(async |outside| {
			c.f.store.task(outside, &TEST_FIXTURE, task).await
		})
		.await
		.unwrap()
		.thread_id;
		let auth = Authorization {
			pool: c.f.store.control_pool.clone(),
		};
		let credential = test_root(async |outside| auth
			.credentials(outside,"acme")
			.await).await
			.unwrap()
			.into_iter()
			// Registering the pair issued Mapping credentials too; a Peer Mapping
			// binds the Subject's own credential, never a Mapping's.
			.find(|r| r.subject == "alice" && r.mapping_id.is_none())
			.unwrap();
		write(&c.f, "acme", c.mapping(&a, credential.id, true, 0))
			.await
			.unwrap();
		manifest
			.participants
			.push(aidash_server::transactions::Participant {
				node_id: c.address.clone(),
				mutations: vec![aidash_server::transactions::Mutation::ThreadTitle {
					thread_id: thread,
					expected_revision: 0,
					title: "Title".into(),
				}],
			});
		third = Some((c, thread));
	}
	if revocation == "denied" {
		let snapshot = aidash_server::database::test_root(async |outside| {
			auth_b.snapshot(outside, "acme").await
		})
		.await
		.unwrap();
		let mut policy = json!(snapshot.bundle);
		policy["policies"].as_array_mut().unwrap().push(json!({"id":"no-transactions","effect":"deny","subjects":{"any":true},"actions":["transaction.submit"],"resources":{"kinds":["*"]}}));
		auth_b
			.replace(
				"acme",
				snapshot.revision,
				serde_json::from_value(policy).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
	}
	// The other cases resubmit a transaction the host already admitted; these
	// submit a new one across Deployments (#1109).
	if !matches!(revocation, "denied" | "fresh" | "withdrawn") {
		let mut participants = vec![&a, &b];
		if let Some((c, _)) = third.as_ref() {
			participants.push(c);
		}
		seed_existing_scoped_transaction(&a, &manifest, &participants).await;
	}
	let (status, body) = common::request(
		&app_a,
		&token_a,
		"POST",
		"/api/transactions",
		json!(manifest),
	)
	.await;
	if revocation == "denied" {
		// B's policy refuses its preflight, so no Node admits the submission.
		// The peer endpoint refuses the same preflight on its own.
		let (peer_status, peer_body) = peer_preflight(&a, &b, &manifest).await;
		assert_eq!(peer_status, 403, "{peer_body}");
		let mut participants = vec![&a, &b];
		if let Some((c, _)) = third.as_ref() {
			participants.push(c);
		}
		assert_transaction_not_admitted(
			&participants,
			manifest.id,
			third.as_ref().map(|(node, _)| (node, &manifest)),
		)
		.await;
		assert_eq!(status, 403, "{body}");
		assert!(matches!(
			aidash_server::database::test_root(async |outside| coordinator::status(
				outside,
				&a.f,
				manifest.id
			)
			.await)
			.await,
			Err(Error::NotFound(_))
		));
		for node in [&a, &b] {
			use reinhardt::query::{Alias, ColumnRef, Expr, Func, PostgresQueryBuilder, Query};
			let count: i64 = sqlx::query_scalar(
				&Query::select()
					.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
					.from(Alias::new("atomic_participants"))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(node.f.store.control_pool.fixture_driver())
			.await
			.unwrap();
			assert_eq!(
				count, 0,
				"nothing is admitted before every participant's preflight passes"
			);
		}
		if let Some((c, _)) = third {
			c.cleanup().await;
		}
		a.cleanup().await;
		b.cleanup().await;
		return;
	}
	assert_eq!(status, 202, "{body}");
	if revocation == "lost_reply" {
		use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
		let query = Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("authorization_decisions"))
			.to_string(PostgresQueryBuilder);
		let before_a: i64 = sqlx::query_scalar(&query)
			.fetch_one(a.f.store.pool.fixture_driver())
			.await
			.unwrap();
		let before_b: i64 = sqlx::query_scalar(&query)
			.fetch_one(b.f.store.pool.fixture_driver())
			.await
			.unwrap();
		for _ in 0..2 {
			let (status, rows) =
				common::request(&app_a, &token_a, "GET", "/api/transactions", Value::Null).await;
			assert_eq!(status, 200, "{rows}");
			assert_eq!(rows[0]["id"], json!(manifest.id));
		}
		assert_eq!(
			sqlx::query_scalar::<_, i64>(&query)
				.fetch_one(a.f.store.pool.fixture_driver())
				.await
				.unwrap(),
			before_a
		);
		assert_eq!(
			sqlx::query_scalar::<_, i64>(&query)
				.fetch_one(b.f.store.pool.fixture_driver())
				.await
				.unwrap(),
			before_b
		);
	}
	steps(
		&a,
		manifest.id,
		if transitions == usize::MAX {
			count
		} else {
			transitions
		},
	)
	.await;
	let mut reconciliation_check = None;
	match revocation {
		"lost_reply" => {
			// Act: delay the durable reservation reply through native middleware.
			b.stop().await;
			let admitted = fault_signals.admitted;
			let release = fault_signals.release;
			let reached = admitted.clone();
			let unblock = release.clone();
			let app = aidash_server::routes()
				.into_server()
				.with_di_context(b.application.context.clone())
				.with_middleware(ClosureMiddleware(
					move |request: reinhardt::Request, next: Arc<dyn reinhardt::Handler>| {
						let reached = reached.clone();
						let unblock = unblock.clone();
						async move {
							let reservation =
								request.uri.path() == "/federation/v0.1/transactions/reserve";
							let response = next.handle(request).await.unwrap();
							if reservation && response.status.is_success() {
								reached.notify_one();
								unblock.notified().await;
								return reinhardt::Response::new(
									http::StatusCode::SERVICE_UNAVAILABLE,
								);
							}
							response
						}
					},
				));
			b.serve(Arc::new(app)).await;
			// Act: use a fresh declared connection pool after replacing the participant transport.
			a.f.client = http_client;
			let f = a.f.clone();
			let id = manifest.id;
			let pending = tokio::spawn(async move {
				aidash_server::database::test_root(async |outside| {
					coordinator::advance(outside, &f, id).await
				})
				.await
				.unwrap()
			});
			tokio::time::timeout(std::time::Duration::from_secs(10), admitted.notified())
				.await
				.unwrap();
			// Retry the actually issued ticket with only one available control slot.
			// The source must read status through the retained authority transaction,
			// even while the original reservation reply is still unknown.
			let mut limited = a.f.clone();
			limited.store.control_pool =
				a.f.store
					.control_pool
					.options()
					.clone()
					.max_connections(1)
					.acquire_timeout(std::time::Duration::from_secs(2))
					.connect_with(a.f.store.control_pool.connect_options().as_ref().clone())
					.await
					.unwrap()
					.into();
			let ticket_app = common::application(limited.clone()).await;
			// Act: rebuild after constraining the durable control pool to one slot.
			for _ in 0..2 {
				let target = format!("/transactions/{}/authority", manifest.id);
				let token = common::peering::token(
					b.f.config.deployment_key.as_deref().unwrap(),
					b.f.config.deployment.as_str(),
					&b.address,
					&a.address,
					"",
					("GET", &target, b""),
				)
				.await;
				let response = async {
					let client = &(ticket_app.client());
					let mut request =
						client.request(http::Method::GET, &format!("/federation/v0.1{target}"));
					for (name, value) in &common::peering::peer_headers(&token) {
						request = request.header(*name, value.as_str());
					}
					request.send().await
				}
				.await
				.unwrap();
				let status = response.status_code();
				let bytes = response.body();
				assert_eq!(
					status,
					200,
					"ticket retry required another control slot: {}",
					String::from_utf8_lossy(bytes)
				);
				let ticket: Value = serde_json::from_slice(bytes).unwrap();
				assert_eq!(ticket["id"], json!(manifest.id));
				assert_eq!(
					ticket["digest"],
					json!(
						aidash_server::database::test_root(async |outside| coordinator::status(
							outside,
							&a.f,
							manifest.id
						)
						.await)
						.await
						.unwrap()
						.digest
					)
				);
			}

			drop(ticket_app);
			limited.store.control_pool.close().await;
			let path = format!(
				"/api/authorization/acme/credentials/{}/revoke",
				credential_a.id
			);
			let (status, body) = common::BrowserMapping::new(&a.f, "acme", "alice")
				.await
				.send("POST", &path, Value::Null)
				.await;
			assert_eq!(
				status, 202,
				"an unknown durable admission cannot acknowledge complete revocation: {body}"
			);
			assert_eq!(body["pending_transactions"], json!([manifest.id]));
			// Registrations are guarded like any Tenant data: while the barrier is
			// held, no one can withdraw the other Node's trust.
			assert_eq!(a.set_trust(&b, false, 1).await, 503);

			assert_eq!(
				common::request(&app_a, &token_a, "GET", "/api/transactions", Value::Null)
					.await
					.0,
				401
			);
			release.notify_one();
			let unknown = pending.await.unwrap();
			assert!(
				unknown.decision.is_none(),
				"an unmarked 503 is not proof of a rejected admission"
			);
			reconciliation_check = Some(path);
		}
		"source" => {
			test_root(async |outside| {
				auth_a
					.revoke_credential(outside, "acme", credential_a.id)
					.await
			})
			.await
			.unwrap();
		}
		// B withdraws the authority its preflight checked before its reservation.
		"receiver" | "withdrawn" => {
			test_root(async |outside| {
				auth_b
					.revoke_credential(outside, "acme", credential_b.id)
					.await
			})
			.await
			.unwrap();
		}
		"fresh" => {}
		"mapping" => {
			write(&b.f, "acme", b.mapping(&a, credential_b.id, false, 1))
				.await
				.unwrap();
		}
		"trust" => {
			// Before admission the registration changes at once; afterwards the
			// barrier guards it, like any other Tenant data.
			let status = b.set_trust(&a, false, 1).await;
			assert_eq!(status, if expected == "ABORT" { 200 } else { 503 });
		}
		_ => unreachable!(),
	}
	// Existing scoped rows still use live source and receiver authority.
	if revocation == "source" {
		assert_eq!(
			common::request(&app_a, &token_a, "GET", "/api/transactions", Value::Null)
				.await
				.0,
			401
		);
	} else if matches!(revocation, "receiver" | "mapping") {
		let (status, rows) =
			common::request(&app_a, &token_a, "GET", "/api/transactions", Value::Null).await;
		assert_eq!(status, 200, "{rows}");
		assert_eq!(
			rows,
			json!([]),
			"revoked receiver authority must hide the existing row"
		);
	}
	let result = complete(&a, manifest.id).await;
	assert_eq!(result.decision.as_deref(), Some(expected), "{result:?}");
	{
		let mut participants = vec![&a, &b];
		if let Some((c, _)) = third.as_ref() {
			participants.push(c);
		}
		assert_only_own_parts(&participants, &manifest).await;
	}
	if let Some(path) = reconciliation_check {
		let (status, body) = common::BrowserMapping::new(&a.f, "acme", "alice")
			.await
			.send("POST", &path, Value::Null)
			.await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["pending_transactions"], json!([]));
	}
	for (node, thread) in [(&a, wa), (&b, wb)] {
		assert_eq!(
			aidash_server::database::test_root(async |outside| node
				.f
				.store
				.thread(outside, &TEST_FIXTURE, thread)
				.await)
			.await
			.unwrap()
			.revision,
			i64::from(expected == "COMMIT")
		);
		assert_eq!(node.get(&format!("/api/threads/{thread}")).await.0, 200);
	}
	if let Some((c, thread)) = third {
		assert_eq!(
			aidash_server::database::test_root(async |outside| c
				.f
				.store
				.thread(outside, &TEST_FIXTURE, thread)
				.await)
			.await
			.unwrap()
			.revision,
			i64::from(expected == "COMMIT")
		);
		assert_eq!(c.get(&format!("/api/threads/{thread}")).await.0, 200);
		c.cleanup().await;
	}
	a.cleanup().await;
	b.cleanup().await;
}

#[path = "transaction_protocol/process.rs"]
mod process;

#[path = "transaction_protocol/tiers.rs"]
mod tiers;

#[path = "transaction_protocol/listing.rs"]
mod listing;

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

#[fixture]
fn mapped_nodes(
	#[default(2)] count: usize,
	#[from(test_environment)] _environment: EnvironmentFuture,
	#[from(pair)]
	#[with(_environment.clone())]
	pair: PairFuture,
	#[from(node)]
	#[with("c",_environment.clone())]
	third: BoxFuture<'static, Node>,
) -> BoxFuture<'static, (Pair, Option<Node>)> {
	async move {
		(
			pair.await,
			if count == 3 { Some(third.await) } else { None },
		)
	}
	.boxed()
}
#[derive(Clone)]
struct FaultSignals {
	admitted: Arc<tokio::sync::Notify>,
	release: Arc<tokio::sync::Notify>,
	barrier: Arc<tokio::sync::Barrier>,
	active: Arc<std::sync::atomic::AtomicUsize>,
	peak: Arc<std::sync::atomic::AtomicUsize>,
}
#[fixture]
fn fault_signals() -> FaultSignals {
	FaultSignals {
		admitted: Arc::new(tokio::sync::Notify::new()),
		release: Arc::new(tokio::sync::Notify::new()),
		barrier: Arc::new(tokio::sync::Barrier::new(2)),
		active: Default::default(),
		peak: Default::default(),
	}
}
/// Type adapter for native middleware closures; all state is fixture-owned.
struct ClosureMiddleware<F>(F);
#[async_trait::async_trait]
impl<F, Fut> reinhardt::Middleware for ClosureMiddleware<F>
where
	F: Fn(reinhardt::Request, Arc<dyn reinhardt::Handler>) -> Fut + Send + Sync + 'static,
	Fut: std::future::Future<Output = reinhardt::Response> + Send + 'static,
{
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::Handler>,
	) -> reinhardt::Result<reinhardt::Response> {
		Ok((self.0)(request, next).await)
	}
}

#[fixture]
fn event_streams() -> aidash_server::sse::Service {
	// No Outbox/NATS subscriber: bound reconciliation while observing the real visibility gate.
	aidash_server::sse::Service::new(aidash_server::sse::Settings {
		reconcile_interval: std::time::Duration::from_millis(250),
		..Default::default()
	})
}

/// Closing both Nodes preserves only the immutable, already-decided obligation.
#[rstest::rstest]
#[tokio::test]
async fn node_closure_preserves_decided_recovery_but_denies_new_or_misbound_requests(
	#[future(awt)] pair: Pair,
) {
	async fn signed(from: &Node, sender: &str, to: &Node, path: &str, manifest: &Manifest) -> u16 {
		let body = serde_json::to_vec(manifest).unwrap();
		let token = common::peering::token(
			from.f.config.deployment_key.as_deref().unwrap(),
			from.f.config.deployment.as_str(),
			sender,
			&to.address,
			"",
			("POST", path, &body),
		)
		.await;
		let mut request = from
			.f
			.client
			.post(format!("{}/federation/v0.1{path}", to.f.config.endpoint))
			.header("content-type", "application/json")
			.body(body);
		for (name, value) in common::peering::peer_headers(&token) {
			request = request.header(name, value);
		}
		request.send().await.unwrap().status().as_u16()
	}
	let (mut a, mut b, manifest, wa, wb) = pair;
	let mut siblings = Vec::new();
	for node in [&a, &b] {
		let (status, sibling) = node
			.request(
				reqwest::Method::POST,
				"/api/tenants/acme/nodes",
				Some(json!({"label":"Recovery sibling"})),
			)
			.await;
		assert_eq!(status, 201, "{sibling}");
		let sibling = sibling["name"].as_str().unwrap().to_owned();
		assert_eq!(
			node.request(
				reqwest::Method::POST,
				&format!("/api/tenants/acme/nodes/{sibling}/default"),
				None
			)
			.await
			.0,
			200
		);
		siblings.push(
			node.f
				.config
				.deployment
				.node(aidash_domain::nodes::NodeName::parse(&sibling).unwrap())
				.to_string(),
		);
	}
	// An independently registered, correctly signed caller still cannot finish another Node's work.
	let mut registration = common::peering::registration(
		&siblings[0],
		Some((&a.f.config.endpoint, &common::peering::key_id(&a.f))),
	);
	registration["atomic_transactions"] = json!(true);
	assert_eq!(
		b.request(
			reqwest::Method::POST,
			&common::peering::registration_path("acme", b.node_address().node.as_str()),
			Some(registration)
		)
		.await
		.0,
		200
	);
	let a_file = common::peering::key_file(&a.f).unwrap();
	let b_file = common::peering::key_file(&b.f).unwrap();
	let mut a_keys = sender_schedule::SenderSchedule::install(&mut a.f, a_file).await;
	let mut b_keys = sender_schedule::SenderSchedule::install(&mut b.f, b_file).await;
	a.application.context.set_singleton(a.f.clone());
	b.application.context.set_singleton(b.f.clone());
	test_root(async |outside| coordinator::submit(outside, &a.f, &manifest).await)
		.await
		.unwrap();
	steps(&a, manifest.id, 5).await;
	b.stop().await;
	steps(&a, manifest.id, 2).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| coordinator::status(
			outside,
			&a.f,
			manifest.id
		)
		.await)
		.await
		.unwrap()
		.decision
		.as_deref(),
		Some("COMMIT")
	);
	b.restart().await;
	b_keys.reload(&mut b.f).await;
	b.application.context.set_singleton(b.f.clone());
	for node in [&a, &b] {
		let name = node.node_address().node;
		let (status, value) = node
			.request(
				reqwest::Method::POST,
				&format!("/api/tenants/acme/nodes/{name}/deletion"),
				Some(json!({"confirmation":name})),
			)
			.await;
		assert_eq!(status, 200, "{value}");
	}
	let pending = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &a.f, manifest.id).await
	})
	.await
	.unwrap();
	assert_eq!(pending.decision.as_deref(), Some("COMMIT"));
	assert!(!pending.visible && !pending.complete);
	// The real closed Nodes retain their exact already-decided obligation.
	// Activate before either participant releases the pending visibility gate.
	a_keys.activate(&a.f).await;
	b_keys.activate(&b.f).await;
	a.restart().await;
	b.restart().await;
	a_keys.reload(&mut a.f).await;
	b_keys.reload(&mut b.f).await;
	a.application.context.set_singleton(a.f.clone());
	b.application.context.set_singleton(b.f.clone());
	steps(&a, manifest.id, 1).await;
	let learned = aidash_server::database::test_root(async |outside| {
		coordinator::status(outside, &a.f, manifest.id).await
	})
	.await
	.unwrap();
	assert!(
		learned.last_error.is_none(),
		"first closed-node Finish failed: recorded last_error={:?}",
		learned.last_error
	);
	assert_eq!(learned.decision.as_deref(), Some("COMMIT"));
	assert!(!learned.visible && !learned.complete);
	a_keys.assert_selected(true);
	b_keys.assert_selected(true);
	a_keys.assert_trusted_by(&b.f, &b.address, &a.address).await;
	b_keys.assert_trusted_by(&a.f, &a.address, &b.address).await;
	unavailable(&a, wa).await;
	unavailable(&b, wb).await;
	let done = complete(&a, manifest.id).await;
	assert_eq!(done.decision.as_deref(), Some("COMMIT"));
	for (node, thread) in [(&a, wa), (&b, wb)] {
		assert_eq!(
			aidash_server::database::test_root(async |outside| node
				.f
				.store
				.thread(outside, &TEST_FIXTURE, thread)
				.await)
			.await
			.unwrap()
			.revision,
			1
		);
	}
	let mut fresh = manifest.clone();
	fresh.id = Uuid::new_v4();
	assert_eq!(
		signed(&a, &a.address, &b, "/transactions/reserve", &fresh).await,
		401,
		"a closed Node cannot reserve new work"
	);
	assert_eq!(
		signed(&a, &a.address, &b, "/transactions/finish", &fresh).await,
		401,
		"an unrelated transaction has no durable recovery proof"
	);
	let mut wrong = manifest.clone();
	wrong.deadline += chrono::Duration::seconds(1);
	assert_eq!(
		signed(&a, &a.address, &b, "/transactions/finish", &wrong).await,
		401,
		"the saved manifest is immutable"
	);
	assert_eq!(
		signed(&a, &siblings[0], &b, "/transactions/finish", &manifest).await,
		401,
		"registration and a valid signature cannot replace the original coordinator"
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_closure_fences_a_participant_snapshot_taken_before_deletion(
	#[future(awt)] pair: Pair,
) {
	use reinhardt::query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query};
	use std::time::Duration as Wait;
	let (a, b, manifest, _, _) = pair;
	let (status, sibling) = a
		.request(
			reqwest::Method::POST,
			"/api/tenants/acme/nodes",
			Some(json!({"label":"Snapshot sibling"})),
		)
		.await;
	assert_eq!(status, 201, "{sibling}");
	let sibling = sibling["name"].as_str().unwrap();
	assert_eq!(
		a.request(
			reqwest::Method::POST,
			&format!("/api/tenants/acme/nodes/{sibling}/default"),
			None
		)
		.await
		.0,
		200
	);

	// Reserve has read the participant in its SERIALIZABLE snapshot before it
	// waits for this gate. The fixture holds no policy or Node authority locks.
	let mut barrier =
		a.f.store
			.control_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let blocker: i32 = aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("pg_backend_pid()"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(barrier.as_mut())
	.await
	.unwrap();
	aidash_server::database::lock_order::query_one(
		barrier.as_mut(),
		aidash_server::database::lock_order::LockResource::AtomicGate,
		vec![aidash_server::database::lock_order::LockKey::Text(
			"singleton".into(),
		)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("singleton"))
			.from(Alias::new("atomic_gate"))
			.to_owned(),
	)
	.await
	.unwrap();
	let attempt = tokio::spawn({
		let f = a.f.clone();
		let caller = a.address.clone();
		let share = common::share(&a.f, &manifest, &a.address).await;
		async move {
			test_root(async |outside| {
				participant::reserve(outside, &f, None, &caller, &share).await
			})
			.await
		}
	});
	let waiting = Query::select()
		.column(Alias::new("pid"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::col("datname").eq(Expr::cust("current_database()")))
		.and_where(Expr::col("query").like("%atomic_gate%"))
		.and_where(SimpleExpr::CustomWithExpr(
			"? = ANY(pg_blocking_pids(pid))".to_owned(),
			vec![Expr::value(blocker).into()],
		))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Wait::from_secs(5), async {
		loop {
			if sqlx::query_scalar::<_, i32>(&waiting)
				.fetch_optional(a.f.store.pool.fixture_driver())
				.await
				.unwrap()
				.is_some()
			{
				break;
			}
			assert!(
				!attempt.is_finished(),
				"reserve must reach the snapshot barrier"
			);
			tokio::time::sleep(Wait::from_millis(10)).await;
		}
	})
	.await
	.expect("reserve did not reach its gate after establishing a snapshot");
	let name = a.node_address().node;
	let deletion_path = format!("/api/tenants/acme/nodes/{name}/deletion");
	let deleted = tokio::time::timeout(
		Wait::from_secs(5),
		a.request(
			reqwest::Method::POST,
			&deletion_path,
			Some(json!({"confirmation":name})),
		),
	)
	.await
	.expect("Node deletion must not deadlock behind the waiting admission");
	assert_eq!(deleted.0, 200, "{}", deleted.1);
	barrier.rollback().await.unwrap();
	let admitted = tokio::time::timeout(Wait::from_secs(5), attempt)
		.await
		.unwrap()
		.unwrap();
	assert!(
		admitted.is_err(),
		"a pre-deletion snapshot admitted new work: {admitted:?}"
	);
	assert!(
		matches!(
			{
				let before =common::share(&a.f, &manifest, &a.address).await;
				test_root(async |outside| {
					participant::reserve(outside, &a.f, None, &a.address, &before).await
})
.await
}, Err(error) if error.is_forbidden()),
		"a fresh retry must observe the closed Node"
	);
	a.cleanup().await;
	b.cleanup().await;
}

#[path = "protocol_acceptance/receiving_keys.rs"]
mod receiving_keys;
