// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The real Tenant secret broker, the real server-side adapter and the
//! real transports, run together over loopback. The broker's upstream origin is
//! replaced only through the `test-support` feature; the public-address and
//! sealed-host checks still apply to each token's destination.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database/network boundaries directly.

#[path = "tenant_secret_broker/managed.rs"]
mod managed;
#[path = "support/database.rs"]
mod support;

use aidash_application::{
	Error, OutsideTx,
	coordination::WorkspaceState,
	egress::ScopeSettings,
	ports::tools::ToolTransport,
	provider_access::KeylessAccess,
	provider_credentials::Store as SecretStore,
	workspace_secrets::{
		CallSecret, Claim, ClaimOutcome, Put, Repository, Resolved, SecretCall, SecretCallGrant,
		SecretCalls, Service, endpoint_destination,
	},
};
use aidash_broker::Standing;
use aidash_broker::workspace_secret::{
	SecretCallAudit, SecretCallSink, WorkspaceSecretBroker, WorkspaceSecretConfig,
};
use aidash_capability::{
	Claims, InMemorySigner, KeyMaterialError, Operation, PublicKeys, RunSubject, TokenSubject,
	mint,
	workspace_secret::{
		Attach, Destination, SealedSecretSource, SecretClaims, SecretSubject, mint_secret, sealed,
	},
};
use aidash_domain::{
	ConnectionWorkspaceScope, RunAuthority, TenantAccess, TenantId,
	external_operations::DispatchPermit,
	keyless::PermittedOrigins,
	tool::{Replay, ToolConfig},
	workspace_secrets::WorkspaceSecret,
};
use aidash_gcp::capability::{
	run_use::{CredentialUse, LentCredential, TurnUse},
	secret_calls::SecretCallsAdapter,
	secret_issuer::SecretIssuerConfiguration,
};
use aidash_integrations::{
	egress,
	tools::{HttpTools, ToolClients},
};
use aidash_server::database::test_root;
use async_trait::async_trait;
use axum::{
	Json, Router,
	body::{Body, to_bytes},
	extract::{Request, State},
	http::{HeaderMap, StatusCode, header},
	response::{IntoResponse, Response},
	routing::any,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use uuid::Uuid;
use zeroize::Zeroizing;

const KID: &str = "projects/app/locations/us-central1/keyRings/broker/cryptoKeys/tenant-secret/cryptoKeyVersions/1";
const AUDIENCE: &str = "env-tsec";
const VALUE: &str = "canary-tenant-secret-value-never-in-the-sandbox";
const HTTP_HOST: &str = "upstream.test";
const IMAGE_HOST: &str = "images.example.test";
const IMAGE_ENDPOINT: &str = "https://images.example.test/v1/";
const HTTP_ENDPOINT: &str = "https://upstream.test/v1/tools/invoke";
const MCP_ENDPOINT: &str = "https://upstream.test/v1/mcp";

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap()
		.as_secs()
}

struct Lease {
	state: Mutex<WorkspaceState>,
	run: RunAuthority,
	/// The Workspaces that the Connections of the secrets are for.
	workspaces: Mutex<ConnectionWorkspaceScope>,
	/// The message that the Configurator is writing, and the credential that pays for it.
	answer: Mutex<Option<(Uuid, LentCredential)>>,
}

impl Lease {
	fn tenant(&self) -> TenantId {
		self.state.lock().unwrap().tenant.id
	}
	fn subject(&self) -> RunSubject {
		RunSubject {
			tenant_id: self.tenant(),
			workspace_id: self.run.workspace_id.get(),
			task_id: self.run.task_id.get(),
			run_id: self.run.run_id.get(),
			execution_generation: self.run.generation.get(),
			call: Uuid::new_v4(),
		}
	}
	fn owner(&self) -> TenantAccess {
		let state = self.state.lock().unwrap();
		TenantAccess::read(&state.tenant, Some(&state.tenant.owner_membership())).unwrap()
	}
	fn holds(&self, run: RunSubject) -> bool {
		let Ok(generation) = run.execution_generation.try_into() else {
			return false;
		};
		let auth = RunAuthority {
			workspace_id: run.workspace_id.into(),
			task_id: run.task_id.into(),
			run_id: run.run_id.into(),
			generation,
		};
		let state = self.state.lock().unwrap();
		run.tenant_id == state.tenant.id && state.participant(auth, chrono::Utc::now()).is_ok()
	}
	fn lends(&self, asked: CredentialUse) -> bool {
		let asked = match asked {
			CredentialUse::Run(asked) => asked,
			CredentialUse::Turn(TurnUse { turn, credential }) => {
				return *self.answer.lock().unwrap() == Some((turn.turn, credential));
			}
		};
		matches!(asked.credential, LentCredential::Secret(_))
			&& self
				.workspaces
				.lock()
				.unwrap()
				.permits(asked.run.workspace_id.into())
			&& self.holds(asked.run)
	}
}

#[async_trait]
impl aidash_broker::RunAuthority for Lease {
	async fn standing(&self, asked: CredentialUse) -> Standing {
		if self.lends(asked) {
			Standing::Current
		} else {
			Standing::Over
		}
	}
}

// ---------------------------------------------------------------------------
// The fake Secret Store. It seals hosts with the value (ADR 0096) and is also
// the broker's SealedSecretSource, so the same bytes the server wrote are the
// bytes the broker opens.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Version {
	payload: Vec<u8>,
	enabled: bool,
}

#[derive(Clone)]
struct FakeStore {
	/// Whose secrets it keeps.
	tenant_id: Arc<Mutex<TenantId>>,
	versions: Arc<Mutex<BTreeMap<String, BTreeMap<String, Version>>>>,
	reads: Arc<AtomicUsize>,
	store_unavailable: Arc<AtomicBool>,
}
impl FakeStore {
	fn tenant(&self) -> TenantId {
		*self.tenant_id.lock().unwrap()
	}
	fn put_payload(&self, resource: &str, version: &str, payload: Vec<u8>) {
		self.versions
			.lock()
			.unwrap()
			.entry(resource.into())
			.or_default()
			.insert(
				format!("{resource}/versions/{version}"),
				Version {
					payload,
					enabled: true,
				},
			);
	}
	fn disable_version(&self, resource: &str, version: &str) {
		if let Some(entry) = self
			.versions
			.lock()
			.unwrap()
			.get_mut(resource)
			.and_then(|versions| versions.get_mut(&format!("{resource}/versions/{version}")))
		{
			entry.enabled = false;
		}
	}
	fn reads(&self) -> usize {
		self.reads.load(Ordering::SeqCst)
	}
}
#[async_trait]
impl SecretStore for FakeStore {
	fn resource(&self, id: Uuid) -> String {
		format!("projects/1234/secrets/aidash-test-cred-{id}")
	}
	async fn create(&self, _: &mut OutsideTx, tenant_id: TenantId, id: Uuid) -> Result<(), Error> {
		assert_eq!(tenant_id, self.tenant());
		self.versions
			.lock()
			.unwrap()
			.insert(self.resource(id), BTreeMap::new());
		Ok(())
	}
	async fn add_version(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		resource: &str,
		key: &SecretString,
	) -> Result<String, Error> {
		assert_eq!(tenant_id, self.tenant());
		let mut versions = self.versions.lock().unwrap();
		let entry = versions.entry(resource.into()).or_default();
		let number = entry.len() + 1;
		let version = format!("{resource}/versions/{number}");
		entry.insert(
			version.clone(),
			Version {
				payload: key.expose_secret().as_bytes().to_vec(),
				enabled: true,
			},
		);
		Ok(version)
	}
	async fn versions(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		resource: &str,
	) -> Result<Vec<String>, Error> {
		assert_eq!(tenant_id, self.tenant());
		Ok(self
			.versions
			.lock()
			.unwrap()
			.get(resource)
			.map(|versions| {
				versions
					.iter()
					.filter(|(_, entry)| !entry.payload.is_empty())
					.map(|(pin, _)| pin.clone())
					.collect()
			})
			.unwrap_or_default())
	}
	async fn disable(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		version: &str,
	) -> Result<(), Error> {
		assert_eq!(tenant_id, self.tenant());
		for versions in self.versions.lock().unwrap().values_mut() {
			if let Some(entry) = versions.get_mut(version) {
				entry.enabled = false;
			}
		}
		Ok(())
	}
	async fn destroy(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		version: &str,
	) -> Result<(), Error> {
		assert_eq!(tenant_id, self.tenant());
		for versions in self.versions.lock().unwrap().values_mut() {
			if let Some(entry) = versions.get_mut(version) {
				entry.payload.clear();
				entry.enabled = false;
			}
		}
		Ok(())
	}
	async fn delete(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		resource: &str,
	) -> Result<(), Error> {
		assert_eq!(tenant_id, self.tenant());
		self.versions.lock().unwrap().remove(resource);
		Ok(())
	}
	async fn create_secret(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		id: Uuid,
	) -> Result<(), Error> {
		assert_eq!(tenant_id, self.tenant());
		self.versions
			.lock()
			.unwrap()
			.insert(self.secret_resource(id), BTreeMap::new());
		Ok(())
	}
	fn secret_resource(&self, id: Uuid) -> String {
		format!("projects/1234/secrets/aidash-test-tsec-{id}")
	}
	fn seals_secret_hosts(&self) -> bool {
		true
	}
	async fn add_secret_version(
		&self,
		_: &mut OutsideTx,
		tenant_id: TenantId,
		resource: &str,
		hosts: &[String],
		value: &SecretString,
	) -> Result<String, Error> {
		assert_eq!(tenant_id, self.tenant());
		let sealed = sealed::seal(hosts, value.expose_secret())
			.map_err(|_| Error::Invalid("invalid sealed Tenant secret payload".into()))?;
		let mut versions = self.versions.lock().unwrap();
		let entry = versions.entry(resource.into()).or_default();
		let number = entry.len() + 1;
		let version = format!("{resource}/versions/{number}");
		entry.insert(
			version.clone(),
			Version {
				payload: sealed.to_vec(),
				enabled: true,
			},
		);
		Ok(version)
	}
}
#[async_trait]
impl SealedSecretSource for FakeStore {
	async fn access(
		&self,
		tenant_id: TenantId,
		secret: &str,
		version: &str,
	) -> Result<Zeroizing<Vec<u8>>, KeyMaterialError> {
		if tenant_id != self.tenant() {
			return Err(KeyMaterialError::Unavailable);
		}
		self.reads.fetch_add(1, Ordering::SeqCst);
		if self.store_unavailable.load(Ordering::SeqCst) {
			return Err(KeyMaterialError::StoreUnavailable);
		}
		match self
			.versions
			.lock()
			.unwrap()
			.get(secret)
			.and_then(|versions| versions.get(&format!("{secret}/versions/{version}")))
		{
			Some(entry) if entry.enabled => Ok(Zeroizing::new(entry.payload.clone())),
			_ => Err(KeyMaterialError::Unavailable),
		}
	}
}

// ---------------------------------------------------------------------------
// An in-memory Tenant secret metadata repository, matching the application
// test fixture so no PostgreSQL is needed for the broker path.
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Data {
	rows: BTreeMap<Uuid, WorkspaceSecret>,
	events: Vec<(String, i64)>,
}
struct Repo {
	data: AsyncMutex<Data>,
	lease: Arc<Lease>,
}
#[async_trait]
impl Repository for Repo {
	async fn check_call(&self, tenant_id: TenantId, subject: &SecretSubject) -> Result<(), Error> {
		if let SecretSubject::Run(run) = subject
			&& run.tenant_id == tenant_id
			&& self.lease.holds(*run)
		{
			return Ok(());
		}
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
	}
	async fn named(
		&self,
		tenant_id: TenantId,
		name: &str,
	) -> Result<Option<WorkspaceSecret>, Error> {
		Ok(self
			.data
			.lock()
			.await
			.rows
			.values()
			.find(|row| {
				row.tenant_id == tenant_id
					&& row.name == name
					&& row.state != aidash_domain::workspace_secrets::State::Deleted
			})
			.cloned())
	}
	async fn by_id(&self, tenant_id: TenantId, id: Uuid) -> Result<Option<WorkspaceSecret>, Error> {
		Ok(self
			.data
			.lock()
			.await
			.rows
			.get(&id)
			.filter(|row| row.tenant_id == tenant_id)
			.cloned())
	}
	async fn list(&self, tenant_id: TenantId) -> Result<Vec<WorkspaceSecret>, Error> {
		Ok(self
			.data
			.lock()
			.await
			.rows
			.values()
			.filter(|row| {
				row.tenant_id == tenant_id
					&& row.state != aidash_domain::workspace_secrets::State::Deleted
			})
			.cloned()
			.collect())
	}
	async fn acquire_claim(
		&self,
		_tenant_id: TenantId,
		_lease_seconds: i64,
	) -> Result<ClaimOutcome, Error> {
		Ok(ClaimOutcome::Acquired(Claim {
			owner_token: Uuid::new_v4(),
			generation: 1,
		}))
	}
	async fn release_claim(&self, _tenant_id: TenantId, _claim: Claim) -> Result<(), Error> {
		Ok(())
	}
	async fn named_fenced(
		&self,
		tenant_id: TenantId,
		_claim: Claim,
		name: &str,
	) -> Result<Option<WorkspaceSecret>, Error> {
		self.named(tenant_id, name).await
	}
	async fn by_id_fenced(
		&self,
		tenant_id: TenantId,
		_claim: Claim,
		id: Uuid,
	) -> Result<Option<WorkspaceSecret>, Error> {
		self.by_id(tenant_id, id).await
	}
	async fn insert_fenced(
		&self,
		tenant_id: TenantId,
		_claim: Claim,
		max_per_tenant: usize,
		value: &WorkspaceSecret,
	) -> Result<(), Error> {
		let mut data = self.data.lock().await;
		let count = data
			.rows
			.values()
			.filter(|row| {
				row.tenant_id == tenant_id
					&& row.state != aidash_domain::workspace_secrets::State::Deleted
			})
			.count();
		if count >= max_per_tenant {
			return Err(Error::Conflict("Tenant secret quota reached".into()));
		}
		data.rows.insert(value.id, value.clone());
		Ok(())
	}
	async fn save_fenced(
		&self,
		_tenant_id: TenantId,
		_claim: Claim,
		_expected_revision: i64,
		value: &WorkspaceSecret,
		event: &str,
		_actor: &str,
	) -> Result<(), Error> {
		let mut data = self.data.lock().await;
		data.rows.insert(value.id, value.clone());
		data.events.push((event.into(), value.revision));
		Ok(())
	}
	async fn remove_fenced(
		&self,
		_tenant_id: TenantId,
		_claim: Claim,
		id: Uuid,
	) -> Result<(), Error> {
		self.data.lock().await.rows.remove(&id);
		Ok(())
	}
	async fn reconciliation_candidates(
		&self,
		tenant_id: TenantId,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<WorkspaceSecret>, Error> {
		Ok(self
			.data
			.lock()
			.await
			.rows
			.values()
			.filter(|row| row.tenant_id == tenant_id && after.is_none_or(|id| row.id > id))
			.take(limit)
			.cloned()
			.collect())
	}
	async fn all(&self, tenant_id: TenantId) -> Result<Vec<WorkspaceSecret>, Error> {
		Ok(self
			.data
			.lock()
			.await
			.rows
			.values()
			.filter(|row| row.tenant_id == tenant_id)
			.cloned()
			.collect())
	}
}

// ---------------------------------------------------------------------------
// Brokers, upstreams and the server-side service.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Logs(Mutex<Vec<String>>);
impl SecretCallSink for Logs {
	fn record(&self, audit: &SecretCallAudit) {
		self.0
			.lock()
			.unwrap()
			.push(serde_json::to_string(audit).unwrap());
	}
}
impl Logs {
	fn entries(&self) -> Vec<Value> {
		self.0
			.lock()
			.unwrap()
			.iter()
			.map(|line| serde_json::from_str(line).unwrap())
			.collect()
	}
}

#[derive(Default)]
struct Seen {
	method: String,
	path: String,
	headers: HeaderMap,
	body: Vec<u8>,
}

#[derive(Default)]
struct Upstream {
	calls: AtomicUsize,
	seen: Mutex<Vec<Seen>>,
	sse_calls: AtomicUsize,
	session_round_trip: AtomicBool,
}

async fn upstream_handler(State(state): State<Arc<Upstream>>, request: Request) -> Response {
	state.calls.fetch_add(1, Ordering::SeqCst);
	let method = request.method().as_str().to_owned();
	let path = request.uri().path().to_owned();
	let model_answer = managed::answer_of_a_maker(request.uri());
	let headers = request.headers().clone();
	let body = to_bytes(request.into_body(), 1024 * 1024)
		.await
		.unwrap()
		.to_vec();
	state.seen.lock().unwrap().push(Seen {
		method: method.clone(),
		path: path.clone(),
		headers: headers.clone(),
		body: body.clone(),
	});
	if let Some(answer) = model_answer {
		return answer;
	}
	if path == "/v1/mcp" && method == "GET" {
		return StatusCode::METHOD_NOT_ALLOWED.into_response();
	}
	if path == "/v1/mcp" && method == "DELETE" {
		return StatusCode::OK.into_response();
	}
	if path == "/v1/mcp" {
		let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
		match message["method"].as_str().unwrap_or_default() {
			"initialize" => {
				let mut response = Json(json!({
					"jsonrpc": "2.0",
					"id": message["id"],
					"result": {
						"protocolVersion": message["params"]["protocolVersion"],
						"capabilities": {"tools": {}},
						"serverInfo": {"name": "w7-upstream", "version": "1.0.0"}
					}
				}))
				.into_response();
				response
					.headers_mut()
					.insert("mcp-session-id", "w7-session".parse().unwrap());
				return response;
			}
			"tools/list" => {
				return Json(json!({
					"jsonrpc": "2.0", "id": message["id"],
					"result": {"tools": [{"name":"lookup","inputSchema":{"type":"object"}}]}
				}))
				.into_response();
			}
			"tools/call" => {
				if headers
					.get("mcp-session-id")
					.and_then(|value| value.to_str().ok())
					== Some("w7-session")
				{
					state.session_round_trip.store(true, Ordering::SeqCst);
				}
				state.sse_calls.fetch_add(1, Ordering::SeqCst);
				let event = json!({
					"jsonrpc": "2.0",
					"id": message["id"],
					"result": {"content": [{"type": "text", "text": "through the real broker"}]}
				});
				return Response::builder()
					.status(StatusCode::OK)
					.header(header::CONTENT_TYPE, "text/event-stream")
					.body(Body::from(format!("event: message\ndata: {event}\n\n")))
					.unwrap();
			}
			_ => return StatusCode::ACCEPTED.into_response(),
		}
	}
	Json(json!({
		"method": method,
		"path": path,
		"body": String::from_utf8_lossy(&body),
	}))
	.into_response()
}

async fn serve(router: Router) -> (String, JoinHandle<()>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}", listener.local_addr().unwrap());
	let server = tokio::spawn(async move {
		axum::serve(listener, router).await.unwrap();
	});
	(base, server)
}

struct Harness {
	lease: Arc<Lease>,
	store: FakeStore,
	service: Arc<Service>,
	adapter: Arc<SecretCallsAdapter>,
	signer: Arc<InMemorySigner>,
	_broker: Arc<WorkspaceSecretBroker>,
	broker_base: String,
	broker_server: JoinHandle<()>,
	logs: Arc<Logs>,
	upstream: Arc<Upstream>,
	upstream_base: String,
	upstream_server: JoinHandle<()>,
}
impl Drop for Harness {
	fn drop(&mut self) {
		self.broker_server.abort();
		self.upstream_server.abort();
	}
}
impl Harness {
	async fn new() -> Self {
		let upstream = Arc::new(Upstream::default());
		let upstream_router = Router::new()
			.fallback(any(upstream_handler))
			.with_state(upstream.clone());
		let (upstream_base, upstream_server) = serve(upstream_router).await;

		let (state, participants) =
			aidash_application::test_support::participants(1, chrono::Utc::now());
		let lease = Arc::new(Lease {
			state: Mutex::new(state),
			run: participants[0],
			workspaces: Mutex::new(ConnectionWorkspaceScope::AllWorkspaces),
			answer: Mutex::new(None),
		});
		let store = FakeStore {
			tenant_id: Arc::new(Mutex::new(lease.tenant())),
			versions: Default::default(),
			reads: Default::default(),
			store_unavailable: Default::default(),
		};
		let logs = Arc::new(Logs::default());
		let signer = Arc::new(InMemorySigner::new(KID.into(), [7; 32]));
		let mut keys = PublicKeys::default();
		keys.insert(KID.into(), signer.public_key());
		let mut broker = WorkspaceSecretBroker::new(
			WorkspaceSecretConfig {
				byok_project_number: "1234".into(),
				secret_prefix: "aidash-test-tsec-".into(),
				audience: AUDIENCE.into(),
				issuers: BTreeMap::from([(KID.into(), "aidash-server".into())]),
				server_issuers: BTreeMap::from([(KID.into(), "aidash-server".into())]),
				requests_per_second: 100.0,
				burst: 100,
				timeout: Duration::from_secs(5),
			},
			keys,
			Arc::new(store.clone()),
			logs.clone(),
			lease.clone(),
		)
		.unwrap();
		// The only test seam: the token's destination is still `https://upstream.test`,
		// checked against the public-address rule and the sealed hosts.
		broker.test_origin(upstream_base.clone());
		let broker = Arc::new(broker);
		let broker_router = broker.clone().router();
		let (broker_base, broker_server) = serve(broker_router).await;

		let adapter = Arc::new(
			SecretCallsAdapter::with_signer(
				&broker_base,
				SecretIssuerConfiguration {
					issuer: "aidash-server".into(),
					audience: AUDIENCE.into(),
					kid: KID.into(),
				},
				signer.clone(),
			)
			.unwrap(),
		);
		let repo = Repo {
			data: Default::default(),
			lease: lease.clone(),
		};
		let service = Arc::new(Service {
			repository: Arc::new(repo),
			store: Arc::new(store.clone()),
			// The application host is write-only (ADR 0002): no reader exists.
			reader: None,
			calls: Some(adapter.clone()),
			fingerprint_key: Some("w7-integration-fingerprint-key-at-least-32-bytes".into()),
			max_per_tenant: 64,
		});
		Self {
			lease,
			store,
			service,
			adapter,
			signer,
			_broker: broker,
			broker_base,
			broker_server,
			logs,
			upstream,
			upstream_base,
			upstream_server,
		}
	}

	fn tools(&self, permitted: &[&str]) -> HttpTools {
		HttpTools::new(
			self.lease.tenant(),
			KeylessAccess::permitting(PermittedOrigins::parse(permitted).unwrap()),
			ToolClients::new().unwrap(),
		)
	}

	async fn put_secret(
		&self,
		name: &str,
		hosts: &[&str],
	) -> aidash_application::workspace_secrets::Metadata {
		test_root(async |outside| {
			self.service
				.put(
					outside,
					self.lease.tenant(),
					name,
					Put {
						expected_revision: 0,
						value: Some(SecretString::from(VALUE)),
						hosts: Some(hosts.iter().map(|host| (*host).to_owned()).collect()),
					},
					self.lease.owner(),
				)
				.await
		})
		.await
		.unwrap()
	}

	fn claims(&self, secret: Uuid, origin: &str, prefix: &str) -> SecretClaims {
		SecretClaims {
			iss: "aidash-server".into(),
			aud: AUDIENCE.into(),
			iat: now(),
			exp: now() + 60,
			jti: Uuid::new_v4(),
			kid: KID.into(),
			tenant_id: self.lease.tenant(),
			workspace_id: Some(self.lease.run.workspace_id.get()),
			secret_id: secret,
			version: "1".into(),
			destination: Destination {
				origin: origin.into(),
				path_prefix: prefix.into(),
			},
			methods: vec!["GET".into(), "POST".into(), "DELETE".into()],
			attach: Attach::Bearer,
			sub: SecretSubject::Run(self.lease.subject()),
			max_response_bytes: None,
		}
	}

	async fn mint(&self, claims: &SecretClaims) -> SecretString {
		mint_secret(claims, self.signer.as_ref()).await.unwrap()
	}

	async fn forward(
		&self,
		token: &str,
		method: &str,
		path: &str,
		body: &str,
	) -> reqwest::Response {
		reqwest::Client::builder()
			.no_proxy()
			.build()
			.unwrap()
			.request(
				method.parse().unwrap(),
				format!("{}{path}", self.broker_base),
			)
			.header("x-aidash-secret-call", token)
			.header(header::CONTENT_TYPE, "application/json")
			.body(body.to_owned())
			.send()
			.await
			.unwrap()
	}

	async fn call_secret(&self, endpoint: &str, methods: &[&str]) -> CallSecret {
		let secret = self
			.service
			.call_secret(
				self.lease.tenant(),
				"search",
				endpoint,
				SecretCall {
					destination: endpoint_destination(endpoint).unwrap(),
					methods: methods.iter().map(|method| (*method).to_owned()).collect(),
					attach: Attach::Bearer,
					subject: SecretSubject::Run(self.lease.subject()),
					max_response_bytes: Some(256_000),
				},
			)
			.await
			.unwrap();
		assert!(matches!(secret, CallSecret::Brokered { .. }));
		secret
	}
}

fn http_tool(endpoint: &str) -> ToolConfig {
	ToolConfig::Http {
		endpoint: endpoint.into(),
		replay: Replay::ReadOnly,
	}
}

fn mcp_tool(endpoint: &str) -> ToolConfig {
	ToolConfig::Mcp {
		endpoint: endpoint.into(),
		tool_name: "lookup".into(),
		replay: Replay::ReadOnly,
		idempotency_argument: None,
		schema_digest: aidash_domain::agent_plugin::schema_digest(&json!({"type":"object"})),
	}
}

// ---------------------------------------------------------------------------
// A.1 HTTP tool call -> broker -> upstream.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_http_tool_call_carries_the_value_only_between_the_broker_and_upstream() {
	let h = Harness::new().await;
	let metadata = h.put_secret("search", &[HTTP_HOST]).await;
	let call = h.call_secret(HTTP_ENDPOINT, &["POST"]).await;
	let tools = h.tools(&["https://upstream.test"]);
	let tool = http_tool(HTTP_ENDPOINT);
	let result = test_root(async move |outside| {
		tools
			.invoke(
				outside,
				&tool,
				json!({"query":"w7"}),
				"call-key",
				Some(&call),
			)
			.await
	})
	.await
	.unwrap();
	let result = &result[aidash_domain::agent_result::OUTSIDE_BODY];
	assert_eq!(result["path"], "/v1/tools/invoke");
	assert!(!result.to_string().contains(VALUE));

	let seen = h.upstream.seen.lock().unwrap();
	assert_eq!(seen.len(), 1);
	assert_eq!(seen[0].method, "POST");
	assert_eq!(seen[0].path, "/v1/tools/invoke");
	assert_eq!(
		seen[0].headers[header::AUTHORIZATION].to_str().unwrap(),
		format!("Bearer {VALUE}")
	);
	assert!(
		!seen[0].headers.contains_key("x-aidash-secret-call"),
		"the caller's token must never reach the tool endpoint"
	);
	assert!(
		String::from_utf8_lossy(&seen[0].body).contains("w7"),
		"the tool input reached the endpoint"
	);
	assert!(seen[0].headers.get(header::AUTHORIZATION).is_some());
	drop(seen);

	// The broker read the sealed version once; the application host holds no
	// reader at all.
	assert_eq!(h.store.reads(), 1);
	assert!(h.service.calls.is_some());
	assert!(h.service.reader.is_none());

	let logs = h.logs.entries();
	assert_eq!(logs.len(), 1);
	assert_eq!(
		logs[0]["workspace_id"],
		h.lease.run.workspace_id.to_string()
	);
	assert_eq!(logs[0]["tenant_id"], h.lease.tenant().to_string());
	assert_eq!(logs[0]["secret_id"], metadata.id.to_string());
	assert_eq!(logs[0]["version"], "1");
	assert_eq!(logs[0]["host"], HTTP_HOST);
	assert_eq!(logs[0]["status"], 200);
	assert!(!logs[0].to_string().contains(VALUE));
}

// ---------------------------------------------------------------------------
// A.2 MCP Streamable HTTP session -> broker -> upstream.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_mcp_streamable_http_session_passes_through_the_broker_with_its_session() {
	let h = Harness::new().await;
	h.put_secret("search", &[HTTP_HOST]).await;
	let call = h
		.call_secret(MCP_ENDPOINT, &["POST", "GET", "DELETE"])
		.await;
	let tools = h.tools(&["https://upstream.test"]);
	let tool = mcp_tool(MCP_ENDPOINT);
	let result = test_root(async move |outside| {
		tools
			.invoke(
				outside,
				&tool,
				json!({"query":"mcp"}),
				"call-key",
				Some(&call),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(result["content"][0]["text"], "through the real broker");
	assert!(h.upstream.session_round_trip.load(Ordering::SeqCst));
	assert_eq!(h.upstream.sse_calls.load(Ordering::SeqCst), 1);

	let seen = h.upstream.seen.lock().unwrap();
	assert!(seen.iter().any(|seen| seen.path == "/v1/mcp"));
	for seen in seen.iter().filter(|seen| seen.path == "/v1/mcp") {
		assert_eq!(
			seen.headers[header::AUTHORIZATION].to_str().unwrap(),
			format!("Bearer {VALUE}")
		);
		assert!(
			!seen.headers.contains_key("x-aidash-secret-call"),
			"the MCP endpoint must never receive the broker token"
		);
	}
	assert!(
		seen.iter()
			.any(|seen| seen.headers.get("mcp-session-id").is_some()),
		"the session id reached the tool endpoint"
	);
}

// ---------------------------------------------------------------------------
// A.3 Egress gateway -> broker -> upstream for a Scratch Space's External
// service (#738), and a no-secret service direct.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GatewayLog {
	sent: AtomicUsize,
	received: AtomicUsize,
	finished: Mutex<Vec<(u16, Option<String>)>>,
}
#[async_trait]
impl aidash_application::egress::Meter for GatewayLog {
	async fn check_active(&self) -> Result<(), Error> {
		Ok(())
	}
	async fn charge(
		&self,
		direction: aidash_application::egress::Direction,
		bytes: usize,
	) -> Result<(), Error> {
		match direction {
			aidash_application::egress::Direction::Sent => &self.sent,
			aidash_application::egress::Direction::Received => &self.received,
		}
		.fetch_add(bytes, Ordering::Relaxed);
		Ok(())
	}
	async fn finish(
		&self,
		status: u16,
		_: aidash_application::egress::RequestTimes,
		error: Option<&str>,
	) -> Result<(), Error> {
		self.finished
			.lock()
			.unwrap()
			.push((status, error.map(str::to_owned)));
		Ok(())
	}
}

/// The proxy credential the Pod process in this test holds.
const POD_CREDENTIAL: &str = "run-credential";

/// Admits the Scratch Space's two External services; it is never asked about
/// a Host connection.
struct GatewayScopes {
	lease: Arc<Lease>,
	direct_base: String,
	route: Option<aidash_application::workspace_secrets::SecretRoute>,
	log: Arc<GatewayLog>,
}
#[async_trait]
impl aidash_application::egress::EgressScopes for GatewayScopes {
	async fn resolve(
		&self,
		credential: &str,
	) -> Result<aidash_application::egress::ScopeSettings, Error> {
		if credential != POD_CREDENTIAL {
			return Err(Error::Unauthorized);
		}
		Ok(ScopeSettings {
			tenant_id: self.lease.tenant(),
			execution_generation: self.lease.run.generation,
			services: None,
			id: aidash_domain::egress::ScopeId {
				workspace_id: self.lease.run.workspace_id,
				run_id: self.lease.run.run_id,
			},
			allowed_hosts: Default::default(),
			denied_hosts: Default::default(),
			inspect_downloads: false,
			vendor_hosts: Default::default(),
			budget: Default::default(),
			anomaly: Default::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
		})
	}
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		permit: DispatchPermit,
	) -> Result<aidash_application::egress::ExternalAdmission, Error> {
		use aidash_domain::egress::{Authentication, ExternalService};
		if credential != POD_CREDENTIAL {
			return Err(Error::Unauthorized);
		}
		let (definition, route) = match service {
			"images" => (
				ExternalService {
					oauth_connection: None,
					base_url: IMAGE_ENDPOINT.into(),
					methods: vec!["GET".into(), "POST".into()],
					secret: Some("image-key".into()),
					authentication: Authentication::Bearer,
					limits: None,
				},
				self.route.clone(),
			),
			"direct" => (
				ExternalService {
					oauth_connection: None,
					base_url: self.direct_base.clone(),
					methods: vec!["GET".into()],
					secret: None,
					authentication: Authentication::Bearer,
					limits: None,
				},
				None,
			),
			_ => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
		};
		Ok(aidash_application::egress::ExternalAdmission::Admitted(
			Box::new(aidash_application::egress::Admission {
				permit,
				destination: aidash_domain::keyless::Destination::Permitted,
				request: Uuid::new_v4(),
				service: service.into(),
				definition,
				expires_at: chrono::Utc::now() + chrono::Duration::seconds(30),
				credential: None,
				route,
				meter: self.log.clone(),
			}),
		))
	}
	async fn admit_connection(
		&self,
		_: &aidash_application::egress::ScopeSettings,
	) -> Result<(), Error> {
		unreachable!("a service request is not a Host connection")
	}
	async fn check_active(
		&self,
		scope: &ScopeSettings,
		credential: &str,
	) -> Result<ScopeSettings, Error> {
		self.lease.state.lock().unwrap().check_egress(
			scope,
			self.lease.run.task_id,
			chrono::Utc::now(),
		)?;
		self.resolve(credential).await
	}
	async fn debit(
		&self,
		_: &aidash_application::egress::ScopeSettings,
		_: aidash_application::egress::Direction,
		_: u64,
		_: chrono::NaiveDate,
		_: Uuid,
	) -> Result<(), Error> {
		unreachable!("a service request is metered by its own meter")
	}
	async fn report_forwarded(
		&self,
		_: &ScopeSettings,
		_: Uuid,
		_: aidash_application::egress::Direction,
		_: u64,
		_: chrono::NaiveDate,
	) -> Result<(), Error> {
		unreachable!("a service request is metered by its own meter")
	}
	async fn refund(
		&self,
		_: &aidash_application::egress::ScopeSettings,
		_: aidash_application::egress::Direction,
		_: u64,
		_: chrono::NaiveDate,
	) -> Result<(), Error> {
		unreachable!("a service request is metered by its own meter")
	}
	async fn record(&self, _: aidash_application::egress::ConnectionRecord) -> Result<(), Error> {
		unreachable!("a service request is not a Host connection")
	}
	async fn record_refusals(
		&self,
		_: Vec<aidash_application::egress::RefusalTally>,
	) -> Result<(), Error> {
		unreachable!("a service request is not a Host connection")
	}
	async fn notify_many_hosts(
		&self,
		_: &aidash_domain::egress::ScopeId,
		_: usize,
	) -> Result<(), Error> {
		unreachable!("a service request is not a Host connection")
	}
}

#[async_trait]
impl egress::ServiceDispatch for Lease {
	async fn dispatch(
		&self,
		scope: &ScopeSettings,
		request: &egress::ServiceRequest,
	) -> Result<DispatchPermit, Error> {
		use aidash_application::external_operations::{Action, DispatchDecision};
		use aidash_domain::{consent::CallEffect, external_operations::Payload};
		let destination = match (request.service.as_str(), request.method.as_str()) {
			("images", "GET") => IMAGE_HOST,
			("direct", "GET") => "127.0.0.1",
			_ => return Err(Error::Unauthorized),
		};
		let mut state = self.state.lock().unwrap();
		let now = chrono::Utc::now();
		let connection_id = aidash_application::test_support::connect(
			&mut state,
			"http",
			&[destination],
			&["GET"],
			now,
		);
		let effect = CallEffect::KnownRead;
		let op = state.reserve_external(
			self.run,
			Action {
				request: None,
				connection_id,
				operation: request.method.clone(),
				target: request.target(),
				payload: Payload {
					destination: destination.into(),
					arguments: serde_json::to_value(egress::ServiceArguments {
						request: request.clone(),
						upload: vec![],
					})?,
				},
				effect,
				claim: None,
				attempt_id: None,
			},
			now,
		)?;
		let DispatchDecision::Send(permit) =
			state.dispatch_external(self.run, op.id, effect, now)?
		else {
			panic!("a known read needs a permit")
		};
		aidash_application::egress::Transfer::admit(&state, scope, &request.service, &permit, now)?;
		Ok(*permit)
	}
}

#[tokio::test]
async fn the_egress_gateway_forwards_a_scratch_space_secret_service_and_not_a_plain_one() {
	let h = Harness::new().await;
	h.put_secret("image-key", &[IMAGE_HOST]).await;

	let route = match h
		.service
		.resolve(
			h.lease.tenant(),
			"image-key",
			IMAGE_ENDPOINT,
			Some(SecretCall {
				destination: endpoint_destination(IMAGE_ENDPOINT).unwrap(),
				methods: vec!["GET".into(), "POST".into()],
				attach: Attach::Bearer,
				subject: SecretSubject::Run(h.lease.subject()),
				max_response_bytes: None,
			}),
		)
		.await
		.unwrap()
	{
		Resolved::Brokered(route) => route,
		Resolved::Value(_) => panic!("the Cloud path never reads a value"),
	};
	let log = Arc::new(GatewayLog::default());
	let scopes = Arc::new(GatewayScopes {
		lease: h.lease.clone(),
		direct_base: format!("{}/", h.upstream_base),
		route: Some(route),
		log: log.clone(),
	});
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let gateway_base = format!("http://{}", listener.local_addr().unwrap());
	let (stop, receiver) = tokio::sync::watch::channel(false);
	let gateway = tokio::spawn(egress::serve_with_scopes(
		listener,
		scopes,
		egress::GatewaySettings {
			services: Some(h.lease.clone()),
			..Default::default()
		},
		receiver,
	));
	// The Pod process reaches the gateway only as its HTTP proxy.
	let client = reqwest::Client::builder()
		.proxy(
			reqwest::Proxy::http(&gateway_base)
				.unwrap()
				.basic_auth("aidash", POD_CREDENTIAL),
		)
		.build()
		.unwrap();
	let services = format!("http://{}", aidash_domain::egress::SERVICES_HOST);

	let response = client
		.get(format!("{services}/images/upload?q=1"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let body = response.text().await.unwrap();
	assert!(!body.contains(VALUE), "the sandbox saw the value: {body}");
	{
		let seen = h.upstream.seen.lock().unwrap();
		let last = seen.last().unwrap();
		assert_eq!(last.path, "/v1/upload");
		assert_eq!(
			last.headers[header::AUTHORIZATION].to_str().unwrap(),
			format!("Bearer {VALUE}")
		);
		assert!(!last.headers.contains_key("x-aidash-secret-call"));
		assert!(!last.headers.contains_key("proxy-authorization"));
	}
	let audits = h.logs.entries();
	assert!(
		!audits.is_empty(),
		"the broker records the Scratch Space's secret call"
	);

	let broker_calls = h.logs.entries().len();
	let plain = client
		.get(format!("{services}/direct/ping"))
		.send()
		.await
		.unwrap();
	assert_eq!(plain.status(), StatusCode::OK);
	assert!(!plain.text().await.unwrap().contains("canary"));
	{
		let seen = h.upstream.seen.lock().unwrap();
		assert_eq!(seen.last().unwrap().path, "/ping");
		assert!(
			seen.last()
				.unwrap()
				.headers
				.get(header::AUTHORIZATION)
				.is_none()
		);
	}
	assert_eq!(
		h.logs.entries().len(),
		broker_calls,
		"a no-secret External service must not reach the broker"
	);
	assert_eq!(log.finished.lock().unwrap().len(), 2);

	stop.send(true).unwrap();
	gateway.await.unwrap().unwrap();
}

// ---------------------------------------------------------------------------
// A.4 A token is bound to its destination and its Tenant secret, and token
// kinds/audiences/issuers are separate.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tokens_are_refused_for_another_destination_secret_kind_audience_or_issuer() {
	let h = Harness::new().await;
	let a = h.put_secret("search", &[HTTP_HOST]).await;
	let b = h.put_secret("other", &["other.test"]).await;
	assert_ne!(a.id, b.id);

	let minted = |grant: SecretCallGrant| {
		let adapter = h.adapter.clone();
		async move { adapter.route(grant).await.unwrap() }
	};
	// A token minted for secret A and destination A.
	let route_a = minted(SecretCallGrant {
		tenant_id: h.lease.tenant(),
		secret: a.id,
		version: "1".into(),
		destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
		methods: vec!["GET".into(), "POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run(h.lease.subject()),
		max_response_bytes: None,
	})
	.await;
	// The same token cannot reach a path outside its signed prefix.
	let refused = h
		.forward(
			route_a.token.expose_secret(),
			"POST",
			"/v1/forward/%2e%2e/other",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert_eq!(
		refused.headers()["x-aidash-broker-error"],
		"secret_destination_refused"
	);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);

	// A token the real adapter mints with secret A for another destination is
	// refused by the sealed hosts, even though the signature and claims are valid.
	let cross_destination = minted(SecretCallGrant {
		tenant_id: h.lease.tenant(),
		secret: a.id,
		version: "1".into(),
		destination: endpoint_destination("https://other.test/v1/tools/invoke").unwrap(),
		methods: vec!["POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run(h.lease.subject()),
		max_response_bytes: None,
	})
	.await;
	let refused = h
		.forward(
			cross_destination.token.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);

	// A token minted for secret B while the call names secret A is refused the
	// same way.
	let cross_secret = minted(SecretCallGrant {
		tenant_id: h.lease.tenant(),
		secret: b.id,
		version: "1".into(),
		destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
		methods: vec!["POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run(h.lease.subject()),
		max_response_bytes: None,
	})
	.await;
	let refused = h
		.forward(
			cross_secret.token.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);

	// Wrong audience, wrong issuer for this kid, and the provider token kind are
	// all broker rejections.
	let mut wrong_audience = h.claims(a.id, "https://upstream.test", "/v1/tools/");
	wrong_audience.aud = "other".into();
	let refused = h
		.forward(
			h.mint(&wrong_audience).await.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

	let mut wrong_issuer = h.claims(a.id, "https://upstream.test", "/v1/tools/");
	wrong_issuer.iss = "aidash-worker".into();
	let refused = h
		.forward(
			h.mint(&wrong_issuer).await.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

	let provider = Claims {
		provider_tools: vec![],
		data_protection: Default::default(),
		iss: "aidash-server".into(),
		aud: AUDIENCE.into(),
		iat: now(),
		exp: now() + 60,
		jti: Uuid::new_v4(),
		kid: KID.into(),
		tenant_id: h.lease.tenant(),
		workspace_id: Some(h.lease.run.workspace_id.get()),
		provider: "openrouter".into(),
		credential: Uuid::new_v4(),
		version: "1".into(),
		sub: TokenSubject::Run(h.lease.subject()),
		ops: vec![Operation::Chat],
		model: "author/model".into(),
		output_limit: Some(aidash_capability::OutputLimit::Capped(10)),
		max_output_tokens: None,
		cache_breakpoints: false,
		extended_cache_ttl: false,
	};
	let provider_token = mint(&provider, h.signer.as_ref()).await.unwrap();
	let refused = h
		.forward(
			provider_token.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);
	assert!(
		h.store.reads() >= 1,
		"secret A was read for the accepted token only"
	);
}

#[tokio::test]
async fn takeover_invalidates_a_signed_secret_route_while_its_version_is_cached() {
	let h = Harness::new().await;
	let secret = h.put_secret("search", &[HTTP_HOST]).await;
	let claims = h.claims(secret.id, "https://upstream.test", "/v1/tools/");
	let token = h.mint(&claims).await;
	let path = "/v1/forward/invoke";
	let response = h.forward(token.expose_secret(), "POST", path, "{}").await;
	assert_eq!(response.status(), StatusCode::OK);
	response.bytes().await.unwrap();
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 1);
	let auth = h.lease.run;
	let next = h
		.lease
		.state
		.lock()
		.unwrap()
		.acquire(
			auth.task_id,
			auth.run_id,
			"replacement",
			chrono::Duration::minutes(5),
			chrono::Utc::now() + chrono::Duration::hours(1),
		)
		.unwrap();
	assert_ne!(next.generation, auth.generation);
	let refused = h.forward(token.expose_secret(), "POST", path, "{}").await;
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert_eq!(
		refused.headers()["x-aidash-broker-error"],
		"broker_rejected"
	);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 1);
	assert_eq!(h.store.reads(), 1);
}

#[tokio::test]
async fn a_workspace_taken_off_the_connection_loses_a_secret_that_is_cached() {
	let h = Harness::new().await;
	let secret = h.put_secret("search", &[HTTP_HOST]).await;
	let claims = h.claims(secret.id, "https://upstream.test", "/v1/tools/");
	let token = h.mint(&claims).await;
	let own = h.lease.run.workspace_id;
	let sibling = Uuid::new_v4().into();
	for (workspaces, expected) in [
		([own].into(), StatusCode::OK),
		([sibling].into(), StatusCode::FORBIDDEN),
		([own, sibling].into(), StatusCode::OK),
	] {
		*h.lease.workspaces.lock().unwrap() =
			ConnectionWorkspaceScope::SelectedWorkspaces(workspaces);
		let response = h
			.forward(token.expose_secret(), "POST", "/v1/forward/invoke", "{}")
			.await;
		assert_eq!(response.status(), expected);
		response.bytes().await.unwrap();
	}
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 2);
	assert_eq!(h.store.reads(), 1);

	// The Tenant of the token and that of its Run must be the same.
	let mut foreign = h.claims(secret.id, "https://upstream.test", "/v1/tools/");
	foreign.tenant_id = Uuid::new_v4().into();
	let token = h.mint(&foreign).await;
	let refused = h
		.forward(token.expose_secret(), "POST", "/v1/forward/invoke", "{}")
		.await;
	assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 2);
	assert_eq!(h.store.reads(), 1);
}

// ---------------------------------------------------------------------------
// A.5 Sealed hosts are the authority; changing metadata alone cannot move a
// value, and a sealing Store refuses a hosts-only change.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_hosts_and_the_sealing_store_refuse_a_hosts_change_without_the_value() {
	let h = Harness::new().await;
	let metadata = h.put_secret("search", &[HTTP_HOST]).await;
	// Simulate the metadata row changing its hosts without re-sealing: the
	// stored payload still names the old host.
	let resource = format!("projects/1234/secrets/aidash-test-tsec-{}", metadata.id);
	h.store.put_payload(
		&resource,
		"1",
		sealed::seal(&["elsewhere.test".into()], VALUE)
			.unwrap()
			.to_vec(),
	);
	let token = h
		.mint(&h.claims(metadata.id, "https://upstream.test", "/v1/tools/"))
		.await;
	let refused = h
		.forward(
			token.expose_secret(),
			"POST",
			"/v1/forward/tools/invoke",
			"{}",
		)
		.await;
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert_eq!(
		refused.headers()["x-aidash-broker-error"],
		"secret_destination_refused"
	);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);

	// ADR 0096: a sealing Store cannot attach new hosts to a value the
	// application host cannot read.
	let error = test_root(async |outside| {
		h.service
			.put(
				outside,
				h.lease.tenant(),
				"search",
				Put {
					expected_revision: metadata.revision,
					value: None,
					hosts: Some(vec!["new.example.test".into()]),
				},
				h.lease.owner(),
			)
			.await
	})
	.await
	.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("requires its value on this Deployment"),
		"{error}"
	);
}

// ---------------------------------------------------------------------------
// A.6 Version unavailable is repairable; a broker outage is a Deployment Administrator fault
// with no direct fallback.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unavailable_version_maps_to_the_repairable_secret_unavailable_error() {
	let h = Harness::new().await;
	let metadata = h.put_secret("search", &[HTTP_HOST]).await;
	// The value's version is gone while the metadata still names it (a revoke
	// that has not reached the metadata row, or a destroyed version).
	let resource = format!("projects/1234/secrets/aidash-test-tsec-{}", metadata.id);
	h.store.disable_version(&resource, "1");
	let call = h.call_secret(HTTP_ENDPOINT, &["POST"]).await;
	let tools = h.tools(&["https://upstream.test"]);
	let tool = http_tool(HTTP_ENDPOINT);
	let error = test_root(async move |outside| {
		tools
			.invoke(outside, &tool, json!({}), "call-key", Some(&call))
			.await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(message) if message == "secret_unavailable"),
		"{error:?}"
	);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);

	// A deleted Tenant secret is the same repairable refusal before any broker
	// call is minted.
	test_root(async |outside| {
		h.service
			.delete(
				outside,
				h.lease.tenant(),
				"search",
				metadata.revision,
				h.lease.owner(),
			)
			.await
	})
	.await
	.unwrap();
	let error = match h
		.service
		.resolve(
			h.lease.tenant(),
			"search",
			HTTP_ENDPOINT,
			Some(SecretCall {
				destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
				methods: vec!["POST".into()],
				attach: Attach::Bearer,
				subject: SecretSubject::Run(h.lease.subject()),
				max_response_bytes: None,
			}),
		)
		.await
	{
		Ok(_) => panic!("a deleted Tenant secret must not resolve"),
		Err(error) => error,
	};
	assert!(
		matches!(&error, Error::Invalid(message) if message == "secret_unavailable"),
		"{error:?}"
	);
}

#[tokio::test]
async fn a_broker_outage_is_an_deployment_administrator_fault_and_never_falls_back_to_a_direct_call()
 {
	let mut h = Harness::new().await;
	h.put_secret("search", &[HTTP_HOST]).await;
	let call = h.call_secret(HTTP_ENDPOINT, &["POST"]).await;
	// The route was minted; take the broker down before the transport sends it.
	h.broker_server.abort();
	let _ = (&mut h.broker_server).await;

	// Count attempted direct TLS connections too. The fixture upstream
	// only observes requests forwarded by the broker.
	let direct = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	direct.set_nonblocking(true).unwrap();
	let client = reqwest::Client::builder()
		.no_proxy()
		.resolve(HTTP_HOST, direct.local_addr().unwrap())
		.timeout(Duration::from_secs(1))
		.build()
		.unwrap();
	let tools = HttpTools::new(
		h.lease.tenant(),
		KeylessAccess::permitting(PermittedOrigins::parse(["https://upstream.test"]).unwrap()),
		ToolClients::new().unwrap().with_test_client(client),
	);
	let tool = http_tool(HTTP_ENDPOINT);
	let error = test_root(async move |outside| {
		tools
			.invoke(outside, &tool, json!({}), "call-key", Some(&call))
			.await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(&error, Error::BrokerUnavailable { correlation: None }),
		"{error:?}"
	);
	assert_eq!(
		direct.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
	assert_eq!(
		h.upstream.calls.load(Ordering::SeqCst),
		0,
		"a broker outage must not retry the tool endpoint directly"
	);
}

#[tokio::test]
async fn a_secret_store_outage_is_broker_unavailable_not_a_direct_read() {
	let h = Harness::new().await;
	h.put_secret("search", &[HTTP_HOST]).await;
	h.store.store_unavailable.store(true, Ordering::SeqCst);
	let call = h.call_secret(HTTP_ENDPOINT, &["POST"]).await;
	let tools = h.tools(&["https://upstream.test"]);
	let tool = http_tool(HTTP_ENDPOINT);
	let error = test_root(async move |outside| {
		tools
			.invoke(outside, &tool, json!({}), "call-key", Some(&call))
			.await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(
			&error,
			Error::BrokerUnavailable {
				correlation: Some(_)
			}
		),
		"{error:?}"
	);
	assert_eq!(h.upstream.calls.load(Ordering::SeqCst), 0);
}
