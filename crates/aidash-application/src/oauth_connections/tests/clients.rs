//! Registered and configured clients, broker answers and interrupted refreshes.
use super::*;
use aidash_capability::connection::ClientKind;

const RESOURCE: &str = "https://mcp.example/mcp";
const ISSUER: &str = "https://auth.example";
const CLIENT: Uuid = Uuid::from_u128(71);

/// An authorization server that answers from a script and records its callers.
#[derive(Default)]
struct Provider {
	/// Token endpoint, client id and client secret of each token request.
	callers: StdMutex<Vec<(String, String, Option<String>)>>,
	omit_refresh_token: AtomicBool,
	refresh_scope: StdMutex<Option<String>>,
	terminal: AtomicBool,
	refuse_revocation: AtomicBool,
	revoked: StdMutex<Vec<String>>,
	/// What the MCP server publishes about itself; absent means no OAuth.
	metadata: StdMutex<Option<(String, Vec<String>)>>,
	challenge_methods: StdMutex<Vec<String>>,
	unreachable: AtomicBool,
}
impl Provider {
	fn new() -> Arc<Self> {
		let provider = Self::default();
		*provider.metadata.lock().unwrap() = Some((RESOURCE.into(), vec![ISSUER.into()]));
		*provider.challenge_methods.lock().unwrap() = vec!["S256".into()];
		Arc::new(provider)
	}
	fn record(&self, server: &AuthorizationServer, client: &ClientCredentials) {
		self.callers.lock().unwrap().push((
			server.token_endpoint.to_string(),
			client.client_id.clone(),
			client
				.client_secret
				.as_ref()
				.map(|secret| secret.expose_secret().to_owned()),
		));
	}
}
#[async_trait]
impl OAuthDiscovery for Provider {
	async fn protected_resource(&self, _: &str) -> Result<Option<ProtectedResource>> {
		Ok(self
			.metadata
			.lock()
			.unwrap()
			.clone()
			.map(|(resource, authorization_servers)| ProtectedResource {
				resource,
				authorization_servers,
				scopes_supported: Some(vec!["read".into()]),
			}))
	}
	async fn authorization_server(&self, _: &str) -> Result<AuthorizationServer> {
		if self.unreachable.load(Ordering::SeqCst) {
			return Err(unavailable());
		}
		Ok(AuthorizationServer {
			code_challenge_methods_supported: self.challenge_methods.lock().unwrap().clone(),
			..server()
		})
	}
	async fn register(
		&self,
		_: &AuthorizationServer,
		_: &Url,
		_: &str,
	) -> Result<ClientCredentials> {
		Ok(ClientCredentials {
			client_id: "public-client".into(),
			client_secret: None,
		})
	}
}
#[async_trait]
impl OAuthTokens for Provider {
	async fn exchange(
		&self,
		server: &AuthorizationServer,
		client: &ClientCredentials,
		_: &str,
		_: &SecretString,
		_: &Url,
		_: &str,
	) -> Result<Tokens> {
		self.record(server, client);
		Ok(Tokens {
			access_token: "first-access".into(),
			refresh_token: (!self.omit_refresh_token.load(Ordering::SeqCst))
				.then(|| "first-refresh".into()),
			expires_in: Some(1),
			scope: None,
		})
	}
	async fn refresh(
		&self,
		server: &AuthorizationServer,
		client: &ClientCredentials,
		_: &SecretString,
		_: &str,
	) -> std::result::Result<Tokens, RefreshFailure> {
		self.record(server, client);
		if self.terminal.load(Ordering::SeqCst) {
			return Err(RefreshFailure::Terminal);
		}
		Ok(Tokens {
			access_token: "second-access".into(),
			refresh_token: Some("second-refresh".into()),
			expires_in: Some(3600),
			scope: self.refresh_scope.lock().unwrap().clone(),
		})
	}
	async fn revoke(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		token: &SecretString,
	) -> Result<()> {
		if self.refuse_revocation.load(Ordering::SeqCst) {
			return Err(unavailable());
		}
		self.revoked
			.lock()
			.unwrap()
			.push(token.expose_secret().to_owned());
		Ok(())
	}
}

/// The Secret Store, refusing writes once the allowed ones are spent.
struct WriteLimit {
	inner: Arc<Secrets>,
	left: StdMutex<Option<usize>>,
}
#[async_trait]
impl Store for WriteLimit {
	fn resource(&self, id: Uuid) -> String {
		self.inner.resource(id)
	}
	async fn create(&self, outside: &mut crate::OutsideTx, t: TenantId, id: Uuid) -> Result<()> {
		self.inner.create(outside, t, id).await
	}
	async fn create_connection(
		&self,
		outside: &mut crate::OutsideTx,
		t: TenantId,
		id: Uuid,
	) -> Result<()> {
		self.inner.create_connection(outside, t, id).await
	}
	async fn add_version(
		&self,
		outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
		k: &SecretString,
	) -> Result<String> {
		if let Some(left) = self.left.lock().unwrap().as_mut() {
			*left = left.checked_sub(1).ok_or_else(unavailable)?;
		}
		self.inner.add_version(outside, t, r, k).await
	}
	async fn versions(
		&self,
		outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
	) -> Result<Vec<String>> {
		self.inner.versions(outside, t, r).await
	}
	async fn disable(&self, outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		self.inner.disable(outside, t, v).await
	}
	async fn destroy(&self, outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		self.inner.destroy(outside, t, v).await
	}
	async fn delete(&self, outside: &mut crate::OutsideTx, t: TenantId, r: &str) -> Result<()> {
		self.inner.delete(outside, t, r).await
	}
}

/// A broker that keeps the grants it was asked for.
struct Broker {
	grants: StdMutex<Vec<ExchangeGrant>>,
	version: StdMutex<&'static str>,
	refreshed: StdMutex<Vec<String>>,
	ambiguous: AtomicBool,
	refuse_revocation: AtomicBool,
	revoked: StdMutex<Vec<String>>,
	route_tenant: TenantId,
}
impl Broker {
	fn new() -> Self {
		Self {
			grants: StdMutex::default(),
			version: StdMutex::new("7"),
			refreshed: StdMutex::default(),
			ambiguous: AtomicBool::new(false),
			refuse_revocation: AtomicBool::new(false),
			revoked: StdMutex::default(),
			route_tenant: TENANT,
		}
	}
	fn receipt(&self) -> Receipt {
		Receipt {
			version: (*self.version.lock().unwrap()).into(),
			expires_in: Some(3600),
			scope: None,
			refresh: true,
		}
	}
}
#[async_trait]
impl ConnectionCalls for Broker {
	async fn exchange(
		&self,
		_: TenantId,
		_: ConnectionId,
		grant: ExchangeGrant,
		_: &str,
		_: &SecretString,
	) -> Result<Receipt> {
		self.grants.lock().unwrap().push(grant);
		Ok(self.receipt())
	}
	async fn refresh(
		&self,
		_: TenantId,
		_: ConnectionId,
		version: &str,
	) -> std::result::Result<Receipt, RefreshFailure> {
		self.refreshed.lock().unwrap().push(version.into());
		if self.ambiguous.swap(false, Ordering::SeqCst) {
			return Err(RefreshFailure::Ambiguous(unavailable()));
		}
		Ok(self.receipt())
	}
	async fn revoke(&self, _: TenantId, _: ConnectionId, version: &str) -> Result<()> {
		if self.refuse_revocation.load(Ordering::SeqCst) {
			return Err(unavailable());
		}
		self.revoked.lock().unwrap().push(version.into());
		Ok(())
	}
	async fn route(
		&self,
		_: TenantId,
		_: ConnectionId,
		_: &str,
		_: SecretCall,
	) -> Result<SecretRoute> {
		Ok(SecretRoute {
			tenant_id: self.route_tenant,
			base: Url::parse("https://broker.example/v1/forward").unwrap(),
			token: "opaque-capability".into(),
		})
	}
}

fn registered(configured: bool) -> domain::OAuthClient {
	let now = Utc::now();
	domain::OAuthClient {
		provider: configured.then(|| domain::OAuthProvider {
			authorization_endpoint: "https://login.example/authorize".into(),
			token_endpoint: "https://login.example/token".into(),
			resource: RESOURCE.into(),
			scopes: vec!["read".into()],
		}),
		id: CLIENT,
		tenant_id: TENANT,
		issuer: ISSUER.into(),
		client_id: "registered-client".into(),
		secret_resource: None,
		pinned_version: None,
		created_at: now,
		updated_at: now,
		revision: 1,
	}
}
fn callback() -> Url {
	Url::parse("https://aidash.example/auth/connections/callback").unwrap()
}
struct Case {
	f: Fixture,
	provider: Arc<Provider>,
	writes: Arc<WriteLimit>,
}
impl Case {
	fn new(client: Option<domain::OAuthClient>) -> Self {
		let mut f = Fixture::new();
		let provider = Provider::new();
		let writes = Arc::new(WriteLimit {
			inner: f.secrets.clone(),
			left: StdMutex::default(),
		});
		let service = f.service_mut();
		service.discovery = provider.clone();
		service.tokens = provider.clone();
		service.store = writes.clone();
		service.policy = Arc::new(Policy { client });
		Self {
			f,
			provider,
			writes,
		}
	}
	/// A registered client whose secret is in the Secret Store.
	async fn with_client_secret(configured: bool) -> Self {
		let mut case = Self::new(None);
		let secrets = case.f.secrets.clone();
		let resource = secrets.connection_resource(CLIENT);
		let pin = crate::OutsideTx::test_root(async |outside| {
			secrets.create_connection(outside, TENANT, CLIENT).await?;
			secrets
				.add_version(outside, TENANT, &resource, &"client-secret".into())
				.await
		})
		.await
		.unwrap();
		let mut client = registered(configured);
		client.secret_resource = Some(resource);
		client.pinned_version = Some(pin);
		case.f.service_mut().policy = Arc::new(Policy {
			client: Some(client),
		});
		case
	}
	fn broker(&mut self, broker: Broker) -> Arc<Broker> {
		let broker = Arc::new(broker);
		let service = self.f.service_mut();
		service.reader = None;
		service.calls = Some(broker.clone());
		broker
	}
	async fn begin(&self) -> Result<Begin> {
		crate::OutsideTx::test_root(async |outside| {
			self.f
				.service
				.begin(
					outside,
					&self.f.owner,
					RESOURCE,
					&["read".into()],
					None,
					&callback(),
					"/settings",
				)
				.await
		})
		.await
	}
	async fn begin_configured(&self) -> Result<Begin> {
		crate::OutsideTx::test_root(async |outside| {
			self.f
				.service
				.begin_configured(
					outside,
					&self.f.owner,
					ISSUER,
					RESOURCE,
					&[],
					&callback(),
					"/settings",
				)
				.await
		})
		.await
	}
	async fn complete(&self, pending: Pending) -> Result<Outcome> {
		crate::OutsideTx::test_root(async |outside| {
			self.f
				.service
				.complete(outside, &self.f.owner, pending, Some("code"), None)
				.await
		})
		.await
	}
	async fn connect(&self) -> ConnectionId {
		let pending = self.begin().await.unwrap().pending;
		let id = pending.connection;
		assert_eq!(self.complete(pending).await.unwrap(), Outcome::Connected);
		id
	}
	async fn bearer(&self, id: ConnectionId) -> Result<Bearer> {
		crate::OutsideTx::test_root(async |outside| {
			self.f
				.service
				.bearer_for(outside, &self.f.owner, RESOURCE, id)
				.await
		})
		.await
	}
	async fn route(&self) -> Result<SecretRoute> {
		crate::OutsideTx::test_root(async |outside| {
			self.f
				.service
				.brokered_route(outside, &self.f.owner, RESOURCE, broker_call())
				.await
		})
		.await
	}
	async fn disconnect(&self, id: ConnectionId) -> Result<Disconnection> {
		crate::OutsideTx::test_root(async |outside| {
			self.f.service.disconnect(outside, &self.f.owner, id).await
		})
		.await
	}
	async fn row(&self, id: ConnectionId) -> OAuthConnection {
		self.f.repo.rows.lock().await.rows[&id].clone()
	}
	async fn claim(&self, id: ConnectionId) -> &'static str {
		self.f.repo.rows.lock().await.claims[&id].state
	}
}
fn is_required<T>(result: &Result<T>) -> bool {
	matches!(result, Err(Error::Invalid(code)) if code == domain::CONNECTION_REQUIRED)
}

#[tokio::test]
async fn a_configured_client_uses_its_own_endpoints_from_start_to_refresh() {
	let case = Case::with_client_secret(true).await;
	let begin = case.begin_configured().await.unwrap();
	let url = Url::parse(&begin.authorization_url).unwrap();
	assert_eq!(url.host_str(), Some("login.example"));
	let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
	assert_eq!(query["client_id"], "registered-client");
	assert_eq!(query["scope"], "read");
	assert!(
		!query.contains_key("resource"),
		"a configured provider need not know RFC 8707"
	);
	let id = begin.pending.connection;
	assert_eq!(
		case.complete(begin.pending).await.unwrap(),
		Outcome::Connected
	);
	let bearer = case.bearer(id).await.unwrap();
	assert_eq!(bearer.access_token.expose_secret(), "second-access");
	let caller = (
		"https://login.example/token".to_owned(),
		"registered-client".to_owned(),
		Some("client-secret".to_owned()),
	);
	assert_eq!(
		*case.provider.callers.lock().unwrap(),
		[caller.clone(), caller]
	);
	assert_eq!(
		case.row(id).await.client,
		ClientRef::Configured {
			client: CLIENT,
			token_endpoint: "https://login.example/token".into()
		}
	);
}

#[tokio::test]
async fn a_configured_start_needs_a_matching_client_with_endpoints() {
	let missing = Case::new(None).begin_configured().await;
	assert!(matches!(missing, Err(Error::Invalid(message)) if message.contains("Register")));
	let bare = Case::new(Some(registered(false))).begin_configured().await;
	assert!(matches!(bare, Err(Error::Invalid(message)) if message.contains("endpoints")));
	let mut foreign = registered(true);
	foreign.tenant_id = TenantId::new(Uuid::from_u128(9));
	assert!(is_required(
		&Case::new(Some(foreign)).begin_configured().await
	));
	let mut renamed = registered(true);
	renamed.issuer = "https://other.example".into();
	assert!(is_required(
		&Case::new(Some(renamed)).begin_configured().await
	));
}

#[tokio::test]
async fn a_registered_client_connects_with_and_without_a_secret() {
	for secret in [None, Some("client-secret".to_owned())] {
		let case = match secret {
			Some(_) => Case::with_client_secret(false).await,
			None => Case::new(Some(registered(false))),
		};
		let id = case.connect().await;
		assert_eq!(
			case.row(id).await.client,
			ClientRef::Registered { client: CLIENT }
		);
		assert_eq!(
			*case.provider.callers.lock().unwrap(),
			[(
				"https://auth.example/token".to_owned(),
				"registered-client".to_owned(),
				secret
			)]
		);
	}
}

#[tokio::test]
async fn a_registered_client_is_refused_when_its_record_does_not_fit() {
	let mut half = registered(false);
	half.secret_resource = Some("aidash-store/oauth-clients/half".into());
	assert!(matches!(
		Case::new(Some(half.clone())).begin().await,
		Err(Error::Upstream(_))
	));
	let configured = Case::new(Some(registered(true))).begin().await;
	assert!(matches!(configured, Err(Error::Invalid(message)) if message.contains("configured")));

	// The client's record changes while the person authorizes.
	let mut case = Case::new(Some(registered(false)));
	let pending = case.begin().await.unwrap().pending;
	case.f.service_mut().policy = Arc::new(Policy { client: Some(half) });
	assert!(matches!(
		case.complete(pending).await,
		Err(Error::Upstream(_))
	));
	let pending = {
		case.f.service_mut().policy = Arc::new(Policy {
			client: Some(registered(false)),
		});
		case.begin().await.unwrap().pending
	};
	let mut replaced = registered(false);
	replaced.id = Uuid::from_u128(72);
	case.f.service_mut().policy = Arc::new(Policy {
		client: Some(replaced),
	});
	assert!(is_required(&case.complete(pending).await));
	assert!(case.provider.callers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_broker_receives_a_reference_to_the_client_secret_and_never_the_secret() {
	for (configured, secret) in [(false, false), (false, true), (true, true)] {
		let mut case = if secret {
			Case::with_client_secret(configured).await
		} else {
			Case::new(Some(registered(configured)))
		};
		let broker = case.broker(Broker::new());
		let begin = if configured {
			case.begin_configured().await
		} else {
			case.begin().await
		}
		.unwrap();
		let id = begin.pending.connection;
		case.complete(begin.pending).await.unwrap();
		{
			let grants = broker.grants.lock().unwrap();
			let [grant] = grants.as_slice() else {
				panic!("one exchange");
			};
			assert_eq!(grant.configured, configured);
			assert_eq!(
				grant.issuer,
				if configured {
					"https://login.example/token"
				} else {
					ISSUER
				}
			);
			assert_eq!(grant.client_id, "registered-client");
			assert_eq!(
				grant.client,
				secret.then_some(ClientSecretRef {
					kind: ClientKind::Registered,
					id: CLIENT
				})
			);
		}
		assert_eq!(
			case.f
				.service
				.brokered_connection(&case.f.owner, RESOURCE)
				.await
				.unwrap(),
			id
		);
		assert!(case.provider.callers.lock().unwrap().is_empty());
	}
}

#[tokio::test]
async fn a_public_dynamic_client_has_no_secret_to_reference() {
	let mut case = Case::new(None);
	let broker = case.broker(Broker::new());
	case.connect().await;
	let grants = broker.grants.lock().unwrap();
	assert_eq!(grants[0].client_id, "public-client");
	assert_eq!(grants[0].client, None);
}

#[tokio::test]
async fn a_malformed_broker_receipt_never_becomes_a_connection() {
	let mut case = Case::new(None);
	let broker = case.broker(Broker::new());
	*broker.version.lock().unwrap() = "latest";
	let pending = case.begin().await.unwrap().pending;
	let id = pending.connection;
	assert!(matches!(
		case.complete(pending).await,
		Err(Error::Upstream(_))
	));
	assert_eq!(case.row(id).await.state, ConnectionState::Pending);
	assert_eq!(*broker.revoked.lock().unwrap(), ["latest"]);

	*broker.version.lock().unwrap() = "7";
	case.connect().await;
	case.f
		.service
		.invalidate(&case.f.owner, RESOURCE)
		.await
		.unwrap();
	*broker.version.lock().unwrap() = "latest";
	assert!(case.route().await.is_err());
	assert!(case.row(id).await.pinned_version.ends_with("/versions/7"));
	assert_eq!(case.claim(id).await, "uncertain");
}

#[tokio::test]
async fn an_ambiguous_broker_refresh_is_asked_again_for_the_same_version() {
	let mut case = Case::new(None);
	let broker = case.broker(Broker::new());
	let id = case.connect().await;
	case.f
		.service
		.invalidate(&case.f.owner, RESOURCE)
		.await
		.unwrap();
	broker.ambiguous.store(true, Ordering::SeqCst);
	*broker.version.lock().unwrap() = "8";
	assert!(matches!(case.route().await, Err(Error::Upstream(_))));
	assert_eq!(case.claim(id).await, "uncertain");
	case.route().await.unwrap();
	assert_eq!(*broker.refreshed.lock().unwrap(), ["7", "7"]);
	assert!(case.row(id).await.pinned_version.ends_with("/versions/8"));
	assert_eq!(case.claim(id).await, "idle");
}

#[tokio::test]
async fn an_unsaved_broker_refresh_stays_uncertain() {
	let mut case = Case::new(None);
	let broker = case.broker(Broker::new());
	let id = case.connect().await;
	case.f
		.service
		.invalidate(&case.f.owner, RESOURCE)
		.await
		.unwrap();
	*broker.version.lock().unwrap() = "8";
	case.f.repo.fail_commit.store(true, Ordering::SeqCst);
	assert!(case.route().await.is_err());
	assert!(case.row(id).await.pinned_version.ends_with("/versions/7"));
	assert_eq!(case.claim(id).await, "uncertain");
}

#[tokio::test]
async fn a_route_for_another_tenant_is_refused() {
	let mut case = Case::new(None);
	case.broker(Broker {
		route_tenant: TenantId::new(Uuid::from_u128(9)),
		..Broker::new()
	});
	case.connect().await;
	assert!(is_required(&case.route().await));
	// Local reads of a token stay closed while a broker holds it.
	let id = case
		.f
		.service
		.brokered_connection(&case.f.owner, RESOURCE)
		.await
		.unwrap();
	assert!(matches!(case.bearer(id).await, Err(Error::Upstream(_))));
}

#[tokio::test]
async fn a_disconnection_reports_a_provider_that_kept_the_grant() {
	let mut brokered = Case::new(None);
	let broker = brokered.broker(Broker::new());
	broker.refuse_revocation.store(true, Ordering::SeqCst);
	let id = brokered.connect().await;
	// The broker writes its versions itself; give the resource one.
	let row = brokered.row(id).await;
	brokered
		.f
		.secrets
		.0
		.lock()
		.unwrap()
		.get_mut(&row.secret_resource)
		.unwrap()
		.1
		.insert(row.pinned_version, "sealed".into());
	assert!(!brokered.disconnect(id).await.unwrap().revoked);
	assert_eq!(brokered.row(id).await.state, ConnectionState::Revoked);

	let local = Case::new(None);
	let id = local.connect().await;
	local
		.provider
		.refuse_revocation
		.store(true, Ordering::SeqCst);
	assert!(!local.disconnect(id).await.unwrap().revoked);

	let unreadable = Case::new(None);
	let id = unreadable.connect().await;
	unreadable.corrupt(id).await;
	assert!(!unreadable.disconnect(id).await.unwrap().revoked);
	assert_eq!(unreadable.row(id).await.state, ConnectionState::Revoked);
}

impl Case {
	/// Replaces the pinned token journal with bytes that are not one.
	async fn corrupt(&self, id: ConnectionId) {
		let row = self.row(id).await;
		self.f
			.secrets
			.0
			.lock()
			.unwrap()
			.get_mut(&row.secret_resource)
			.unwrap()
			.1
			.insert(row.pinned_version, "not a journal".into());
	}
}

#[tokio::test]
async fn a_refresh_that_cannot_start_releases_its_claim() {
	let corrupt = Case::new(None);
	let id = corrupt.connect().await;
	corrupt.corrupt(id).await;
	assert!(corrupt.bearer(id).await.is_err());
	assert_eq!(corrupt.claim(id).await, "idle");

	let unreachable = Case::new(None);
	let id = unreachable.connect().await;
	unreachable
		.provider
		.unreachable
		.store(true, Ordering::SeqCst);
	assert!(unreachable.bearer(id).await.is_err());
	assert_eq!(unreachable.claim(id).await, "idle");

	let forgotten = Case::new(None);
	let id = forgotten.connect().await;
	forgotten.f.repo.clients.lock().unwrap().clear();
	assert!(is_required(&forgotten.bearer(id).await));
	assert_eq!(forgotten.claim(id).await, "idle");

	let full = Case::new(None);
	let id = full.connect().await;
	*full.writes.left.lock().unwrap() = Some(0);
	assert!(full.bearer(id).await.is_err());
	assert_eq!(full.claim(id).await, "idle");
	for case in [&corrupt, &unreachable, &forgotten, &full] {
		assert_eq!(
			case.provider.callers.lock().unwrap().len(),
			1,
			"only the first exchange reached the provider"
		);
	}
}

#[tokio::test]
async fn a_grant_without_a_refresh_token_asks_the_person_again() {
	let case = Case::new(None);
	case.provider
		.omit_refresh_token
		.store(true, Ordering::SeqCst);
	let id = case.connect().await;
	assert!(is_required(&case.bearer(id).await));
	assert_eq!(case.row(id).await.state, ConnectionState::NeedsReconnection);
	assert_eq!(case.claim(id).await, "idle");
}

#[tokio::test]
async fn a_revoked_grant_asks_the_person_again() {
	let case = Case::new(None);
	let id = case.connect().await;
	case.provider.terminal.store(true, Ordering::SeqCst);
	assert!(is_required(&case.bearer(id).await));
	assert_eq!(case.row(id).await.state, ConnectionState::NeedsReconnection);
}

#[tokio::test]
async fn refreshed_tokens_that_cannot_be_kept_are_revoked() {
	let widened = Case::new(None);
	let id = widened.connect().await;
	*widened.provider.refresh_scope.lock().unwrap() = Some("read write".into());
	assert!(widened.bearer(id).await.is_err());

	let unwritten = Case::new(None);
	let written = unwritten.connect().await;
	*unwritten.writes.left.lock().unwrap() = Some(1);
	assert!(unwritten.bearer(written).await.is_err());

	for (case, id) in [(&widened, id), (&unwritten, written)] {
		assert_eq!(
			*case.provider.revoked.lock().unwrap(),
			["second-refresh".to_owned()]
		);
		assert_eq!(case.claim(id).await, "uncertain");
		assert_eq!(case.row(id).await.state, ConnectionState::Active);
	}
}

#[tokio::test]
async fn an_mcp_server_that_cannot_be_authorized_safely_is_refused() {
	let case = Case::new(None);
	let refused = async |fragment: &str| match case.begin().await {
		Err(Error::Invalid(message)) => assert!(message.contains(fragment), "{message}"),
		_ => panic!("expected a refusal about {fragment}"),
	};
	*case.provider.challenge_methods.lock().unwrap() = vec!["plain".into()];
	refused("PKCE").await;
	*case.provider.metadata.lock().unwrap() = Some((RESOURCE.into(), vec![]));
	refused("no authorization server").await;
	*case.provider.metadata.lock().unwrap() =
		Some(("https://other.example/mcp".into(), vec![ISSUER.into()]));
	refused("mismatch").await;
	*case.provider.metadata.lock().unwrap() = None;
	refused("does not require OAuth").await;
	let probe = case.f.service.probe(RESOURCE).await.unwrap();
	assert!(!probe.oauth);
	assert_eq!(probe.issuer, None);
	assert!(case.f.repo.rows.lock().await.rows.is_empty());
}

#[tokio::test]
async fn retiring_a_tenant_leaves_no_grant_client_or_secret() {
	let f = Fixture::new();
	let id = f.connect().await;
	crate::OutsideTx::test_root(async |outside| f.service.retire_tenant(outside, &f.owner).await)
		.await
		.unwrap();
	assert_eq!(
		f.repo.rows.lock().await.rows[&id].state,
		ConnectionState::Revoked
	);
	assert!(f.repo.clients.lock().unwrap().is_empty());
	assert!(f.secrets.0.lock().unwrap().is_empty());
	assert_eq!(f.oauth.revoked.load(Ordering::SeqCst), 1);
}

#[test]
fn outcomes_keep_their_wire_names() {
	for outcome in [
		Outcome::Connected,
		Outcome::Reconnected,
		Outcome::Denied,
		Outcome::Failed,
	] {
		assert_eq!(serde_json::to_value(outcome).unwrap(), outcome.as_str());
	}
}
