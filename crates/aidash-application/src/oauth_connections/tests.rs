use super::*;
use crate::test_support::tenant_owner as access;
use aidash_domain::ForbiddenReason;
use std::{
	collections::BTreeMap,
	sync::{
		Mutex as StdMutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
};
use tokio::sync::Mutex;

mod clients;

const TENANT: TenantId = TenantId::new(Uuid::from_u128(8));

#[derive(Clone, Default)]
struct ClaimRow {
	state: &'static str,
	generation: i64,
	owner_token: Option<Uuid>,
	base_revision: Option<i64>,
	intent_version: Option<String>,
}
#[derive(Clone, Default)]
struct Data {
	rows: BTreeMap<ConnectionId, OAuthConnection>,
	claims: BTreeMap<ConnectionId, ClaimRow>,
}
#[derive(Default)]
struct Repo {
	rows: Arc<Mutex<Data>>,
	clients: StdMutex<Vec<DynamicClient>>,
	/// The next registrations fail: applied without an answer, or refused.
	failing_registrations: StdMutex<Vec<Registration>>,
	answers: StdMutex<Vec<(String, String)>>,
	fail_commit: Arc<AtomicBool>,
	/// The caller's authority ended before the commit.
	refuse_commit: Arc<AtomicBool>,
	/// The next commit applies and then fails, as a connection lost before the
	/// answer would.
	lose_answer: Arc<AtomicBool>,
	/// Reads of the connections to answer before one fails.
	opens_before_failure: StdMutex<Option<usize>>,
	/// A registration whose transaction ends only while the next caller waits
	/// for the registration lock.
	ending_registration: StdMutex<Option<DynamicClient>>,
	unsettled_registrations: AtomicBool,
	/// Another call commits a refresh just before the next claim.
	overtake_claim: AtomicBool,
}
#[derive(Clone, Copy)]
enum Registration {
	Unanswered,
	Refused,
	/// Its commit is still under way when the caller gives up.
	Ending,
}

#[async_trait]
impl Repository for Repo {
	async fn list(&self, owner: &TenantAccess) -> Result<Vec<OAuthConnection>> {
		if let Some(left) = self.opens_before_failure.lock().unwrap().as_mut() {
			*left = left.checked_sub(1).ok_or_else(unavailable)?;
		}
		Ok(self
			.rows
			.lock()
			.await
			.rows
			.values()
			.filter(|r| r.tenant_id == owner.tenant_id() && r.state != ConnectionState::Revoked)
			.cloned()
			.collect())
	}
	async fn find_or_insert_pending(
		&self,
		owner: &TenantAccess,
		resource: &str,
		candidate: &OAuthConnection,
	) -> Result<(OAuthConnection, bool)> {
		let mut data = self.rows.lock().await;
		if let Some(existing) = data.rows.values().find(|r| {
			r.tenant_id == owner.tenant_id()
				&& r.state != ConnectionState::Revoked
				&& r.resource == resource
		}) {
			return Ok((existing.clone(), false));
		}
		if self.refuse_commit.swap(false, Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::forbidden::ForbiddenReason::NotGranted,
			));
		}
		data.rows.insert(candidate.id, candidate.clone());
		Ok((candidate.clone(), true))
	}
	async fn save_if_revision(
		&self,
		owner: &TenantAccess,
		expected_revision: i64,
		row: &OAuthConnection,
	) -> Result<()> {
		if self.fail_commit.swap(false, Ordering::SeqCst) {
			return Err(unavailable());
		}
		let mut data = self.rows.lock().await;
		let Some(existing) = data.rows.get(&row.id) else {
			return Err(Error::Conflict("connection changed while updating".into()));
		};
		if existing.tenant_id != owner.tenant_id() || existing.revision != expected_revision {
			return Err(Error::Conflict("connection changed while updating".into()));
		}
		if self.refuse_commit.swap(false, Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::forbidden::ForbiddenReason::NotGranted,
			));
		}
		data.rows.insert(row.id, row.clone());
		if self.lose_answer.swap(false, Ordering::SeqCst) {
			return Err(unavailable());
		}
		Ok(())
	}
	async fn expire_access(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
		expected_revision: i64,
	) -> Result<()> {
		let mut data = self.rows.lock().await;
		let refreshing = data
			.claims
			.get(&id)
			.is_some_and(|claim| ["dispatched", "uncertain"].contains(&claim.state));
		let row = data
			.rows
			.get_mut(&id)
			.filter(|r| r.tenant_id == owner.tenant_id() && r.revision == expected_revision)
			.ok_or_else(|| Error::Conflict("connection changed while updating".into()))?;
		if !refreshing && fresh(row) {
			row.access_expires_at = Some(Utc::now());
			row.revision += 1;
		}
		Ok(())
	}
	async fn is_disconnecting(&self, _owner: &TenantAccess, id: ConnectionId) -> Result<bool> {
		let data = self.rows.lock().await;
		Ok(data
			.claims
			.get(&id)
			.is_some_and(|claim| claim.state == "disconnecting"))
	}
	async fn mark_disconnected_and_cancel(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
	) -> Result<OAuthConnection> {
		let mut data = self.rows.lock().await;
		let disconnecting = data
			.claims
			.get(&id)
			.is_some_and(|claim| claim.state == "disconnecting");
		let existing = data
			.rows
			.get_mut(&id)
			.filter(|r| r.tenant_id == owner.tenant_id() && r.state != ConnectionState::Revoked)
			.ok_or_else(|| Error::NotFound("OAuth Connection".into()))?;
		if disconnecting {
			return Ok(existing.clone());
		}
		existing.state = ConnectionState::NeedsReconnection;
		existing.updated_at = Utc::now();
		existing.revision += 1;
		let row = existing.clone();
		let claim = data.claims.entry(id).or_default();
		*claim = ClaimRow {
			state: "disconnecting",
			generation: claim.generation + 1,
			..ClaimRow::default()
		};
		Ok(row)
	}
	async fn finish_revocation(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
		expected_revision: i64,
	) -> Result<()> {
		let mut data = self.rows.lock().await;
		let matches = data
			.rows
			.get(&id)
			.is_some_and(|r| r.tenant_id == owner.tenant_id() && r.revision == expected_revision);
		if !matches {
			return Err(Error::Conflict(
				"connection changed while disconnecting".into(),
			));
		}
		let row = data.rows.get_mut(&id).unwrap();
		row.state = ConnectionState::Revoked;
		row.pinned_version.clear();
		row.revision += 1;
		data.claims.remove(&id);
		Ok(())
	}
	async fn cancel_attempts_and_list(&self, owner: &TenantAccess) -> Result<Vec<OAuthConnection>> {
		self.list(owner).await
	}
	async fn acquire_refresh_claim(
		&self,
		owner: &TenantAccess,
		connection_id: ConnectionId,
		expected_revision: i64,
		_lease_seconds: i64,
	) -> Result<ClaimOutcome> {
		let mut data = self.rows.lock().await;
		if self.overtake_claim.swap(false, Ordering::SeqCst) {
			let row = data.rows.get_mut(&connection_id).unwrap();
			row.revision += 1;
			row.state = ConnectionState::Active;
			row.access_expires_at = Some(Utc::now() + Duration::hours(1));
		}
		let row = data
			.rows
			.get(&connection_id)
			.filter(|r| r.tenant_id == owner.tenant_id() && r.state != ConnectionState::Revoked)
			.ok_or_else(|| Error::Conflict("OAuth Connection not found".into()))?;
		if row.revision != expected_revision {
			return Err(Error::Conflict("stale OAuth Connection revision".into()));
		}
		let revision = row.revision;
		let claim = data.claims.entry(connection_id).or_insert(ClaimRow {
			state: "idle",
			generation: 1,
			owner_token: None,
			base_revision: None,
			intent_version: None,
		});
		match claim.state {
			"idle" => {
				claim.generation += 1;
				let token = Uuid::new_v4();
				claim.state = "claimed";
				claim.owner_token = Some(token);
				claim.base_revision = Some(revision);
				claim.intent_version = None;
				Ok(ClaimOutcome::Acquired(RefreshClaim {
					connection: connection_id,
					owner_token: token,
					generation: claim.generation,
					base_revision: revision,
				}))
			}
			"claimed" | "dispatched" => Ok(ClaimOutcome::Busy),
			"disconnecting" => Err(Error::Conflict("connection is being disconnected".into())),
			_ => Ok(ClaimOutcome::Uncertain {
				connection: connection_id,
				generation: claim.generation,
				base_revision: claim.base_revision.unwrap_or(revision),
				intent_version: claim.intent_version.clone(),
			}),
		}
	}
	async fn mark_refresh_dispatched(
		&self,
		_owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		let mut data = self.rows.lock().await;
		if data
			.rows
			.get(&claim.connection)
			.is_none_or(|row| row.revision != claim.base_revision)
		{
			return Err(Error::Conflict(
				"connection changed before its refresh".into(),
			));
		}
		let row = data
			.claims
			.get_mut(&claim.connection)
			.ok_or_else(|| Error::Conflict("OAuth refresh claim lost".into()))?;
		if row.state != "claimed"
			|| row.generation != claim.generation
			|| row.owner_token != Some(claim.owner_token)
		{
			return Err(Error::Conflict("OAuth refresh claim lost".into()));
		}
		row.state = "dispatched";
		row.intent_version = Some(intent_version.to_owned());
		Ok(())
	}
	async fn commit_refresh_fenced(
		&self,
		owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
		row: &OAuthConnection,
	) -> Result<()> {
		if self.fail_commit.swap(false, Ordering::SeqCst) {
			return Err(unavailable());
		}
		let mut data = self.rows.lock().await;
		let valid = data.claims.get(&claim.connection).is_some_and(|c| {
			c.state == "dispatched"
				&& c.generation == claim.generation
				&& c.owner_token == Some(claim.owner_token)
				&& c.intent_version.as_deref() == Some(intent_version)
		});
		if !valid {
			return Err(Error::Conflict("OAuth refresh claim fenced out".into()));
		}
		let existing = data
			.rows
			.get_mut(&row.id)
			.filter(|existing| existing.tenant_id == owner.tenant_id())
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		existing.state = row.state;
		existing.pinned_version.clone_from(&row.pinned_version);
		existing.scopes.clone_from(&row.scopes);
		existing.access_expires_at = row.access_expires_at;
		existing.updated_at = row.updated_at;
		existing.revision = row.revision;
		if self.refuse_commit.swap(false, Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::forbidden::ForbiddenReason::NotGranted,
			));
		}
		if let Some(c) = data.claims.get_mut(&claim.connection) {
			c.state = "idle";
			c.owner_token = None;
			c.base_revision = None;
			c.intent_version = None;
		}
		if self.lose_answer.swap(false, Ordering::SeqCst) {
			return Err(unavailable());
		}
		Ok(())
	}
	async fn release_refresh_claim(
		&self,
		_owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: Option<&str>,
	) -> Result<()> {
		let mut data = self.rows.lock().await;
		if let Some(c) = data.claims.get_mut(&claim.connection)
			&& c.generation == claim.generation
			&& c.owner_token == Some(claim.owner_token)
			&& c.intent_version.as_deref() == intent_version
		{
			c.state = "idle";
			c.owner_token = None;
			c.base_revision = None;
			c.intent_version = None;
		}
		Ok(())
	}
	async fn mark_refresh_uncertain(
		&self,
		_owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()> {
		let mut data = self.rows.lock().await;
		if let Some(c) = data.claims.get_mut(&claim.connection)
			&& c.state == "dispatched"
			&& c.generation == claim.generation
			&& c.owner_token == Some(claim.owner_token)
			&& c.intent_version.as_deref() == Some(intent_version)
		{
			c.state = "uncertain";
			c.owner_token = None;
		}
		Ok(())
	}
	async fn resolve_uncertain_refresh(
		&self,
		owner: &TenantAccess,
		connection_id: ConnectionId,
		expected_generation: i64,
		updated: Option<&OAuthConnection>,
	) -> Result<()> {
		if updated.is_some() && self.fail_commit.swap(false, Ordering::SeqCst) {
			return Err(unavailable());
		}
		let mut data = self.rows.lock().await;
		let valid = data
			.claims
			.get(&connection_id)
			.is_some_and(|c| c.state == "uncertain" && c.generation == expected_generation);
		if !valid {
			return Err(Error::Conflict(
				"OAuth refresh claim changed while recovering".into(),
			));
		}
		if let Some(row) = updated {
			let existing = data
				.rows
				.get_mut(&row.id)
				.filter(|existing| existing.tenant_id == owner.tenant_id())
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			existing.state = row.state;
			existing.pinned_version.clone_from(&row.pinned_version);
			existing.scopes.clone_from(&row.scopes);
			existing.access_expires_at = row.access_expires_at;
			existing.updated_at = row.updated_at;
			existing.revision = row.revision;
		}
		if let Some(c) = data.claims.get_mut(&connection_id) {
			c.state = "idle";
			c.owner_token = None;
			c.base_revision = None;
			c.intent_version = None;
		}
		Ok(())
	}
	async fn prune_candidates(
		&self,
		owner: &TenantAccess,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<OAuthConnection>> {
		Ok(self
			.rows
			.lock()
			.await
			.rows
			.values()
			.filter(|r| {
				r.tenant_id == owner.tenant_id()
					&& r.state == ConnectionState::Active
					&& after.is_none_or(|id| r.id.get() > id)
			})
			.take(limit)
			.cloned()
			.collect())
	}
	async fn dynamic_client(
		&self,
		tenant_id: TenantId,
		issuer: &str,
		redirect_uri: &str,
	) -> Result<Option<DynamicClient>> {
		Ok(self
			.clients
			.lock()
			.unwrap()
			.iter()
			.find(|c| {
				c.tenant_id == tenant_id && c.issuer == issuer && c.redirect_uri == redirect_uri
			})
			.cloned())
	}
	async fn cache_client(&self, c: &DynamicClient) -> Result<DynamicClient> {
		let failing = self.failing_registrations.lock().unwrap().pop();
		match failing {
			Some(Registration::Refused) => {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
			}
			Some(Registration::Ending) => {
				self.ending_registration
					.lock()
					.unwrap()
					.get_or_insert_with(|| c.clone());
				return Err(unavailable());
			}
			_ => {}
		}
		let mut clients = self.clients.lock().unwrap();
		let stored = clients.iter().find(|row| {
			row.tenant_id == c.tenant_id
				&& row.issuer == c.issuer
				&& row.redirect_uri == c.redirect_uri
		});
		let winner = stored.unwrap_or(c).clone();
		if stored.is_none() {
			clients.push(c.clone());
		}
		match failing {
			Some(_) => Err(unavailable()),
			None => Ok(winner),
		}
	}
	async fn settled_client(&self, c: &DynamicClient) -> Result<Option<DynamicClient>> {
		if self.unsettled_registrations.load(Ordering::SeqCst) {
			return Err(unavailable());
		}
		if let Some(ending) = self.ending_registration.lock().unwrap().take() {
			self.clients.lock().unwrap().push(ending);
		}
		self.dynamic_client(c.tenant_id, &c.issuer, &c.redirect_uri)
			.await
	}
	async fn dynamic_clients(&self, tenant_id: TenantId) -> Result<Vec<DynamicClient>> {
		Ok(self
			.clients
			.lock()
			.unwrap()
			.iter()
			.filter(|c| c.tenant_id == tenant_id)
			.cloned()
			.collect())
	}
	async fn delete_dynamic_client(&self, _: TenantId, id: Uuid) -> Result<()> {
		self.clients.lock().unwrap().retain(|c| c.id != id);
		Ok(())
	}
	async fn answer_requests(&self, o: &TenantAccess, r: &str) -> Result<()> {
		self.answers
			.lock()
			.unwrap()
			.push((o.identity_id().to_string(), r.into()));
		Ok(())
	}
}
type SecretVersions = BTreeMap<String, String>;
type SecretResources = BTreeMap<String, (TenantId, SecretVersions)>;
#[derive(Default)]
struct Secrets(StdMutex<SecretResources>, AtomicUsize, AtomicBool);
/// A pre-Connection Store retains its existing operations and inherits the
/// port's refusal for the new namespace.
struct RestrictedStore(Arc<Secrets>);
#[async_trait]
impl Store for RestrictedStore {
	fn resource(&self, id: Uuid) -> String {
		self.0.resource(id)
	}
	async fn create(&self, outside: &mut crate::OutsideTx, t: TenantId, id: Uuid) -> Result<()> {
		self.0.create(outside, t, id).await
	}
	async fn add_version(
		&self,
		outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
		k: &SecretString,
	) -> Result<String> {
		self.0.add_version(outside, t, r, k).await
	}
	async fn versions(
		&self,
		outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
	) -> Result<Vec<String>> {
		self.0.versions(outside, t, r).await
	}
	async fn disable(&self, outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		self.0.disable(outside, t, v).await
	}
	async fn destroy(&self, outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		self.0.destroy(outside, t, v).await
	}
	async fn delete(&self, outside: &mut crate::OutsideTx, t: TenantId, r: &str) -> Result<()> {
		self.0.delete(outside, t, r).await
	}
}
#[async_trait]
impl Store for Secrets {
	fn resource(&self, id: Uuid) -> String {
		self.connection_resource(id)
	}
	async fn create(&self, outside: &mut crate::OutsideTx, t: TenantId, id: Uuid) -> Result<()> {
		self.create_connection(outside, t, id).await
	}
	async fn create_connection(
		&self,
		_outside: &mut crate::OutsideTx,
		t: TenantId,
		id: Uuid,
	) -> Result<()> {
		self.0
			.lock()
			.unwrap()
			.entry(self.connection_resource(id))
			.or_insert_with(|| (t, BTreeMap::new()));
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
		k: &SecretString,
	) -> Result<String> {
		let mut data = self.0.lock().unwrap();
		let (tenant_id, values) = data.get_mut(r).ok_or_else(unavailable)?;
		if *tenant_id != t {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let pin = format!("{r}/versions/{}", self.1.fetch_add(1, Ordering::SeqCst) + 1);
		values.insert(pin.clone(), k.expose_secret().into());
		Ok(pin)
	}
	async fn versions(
		&self,
		_outside: &mut crate::OutsideTx,
		t: TenantId,
		r: &str,
	) -> Result<Vec<String>> {
		if self.2.load(Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		let data = self.0.lock().unwrap();
		Ok(data
			.get(r)
			.filter(|(tenant_id, _)| *tenant_id == t)
			.map(|(_, v)| v.keys().cloned().collect())
			.unwrap_or_default())
	}
	async fn disable(&self, outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		self.destroy(outside, t, v).await
	}
	async fn destroy(&self, _outside: &mut crate::OutsideTx, t: TenantId, v: &str) -> Result<()> {
		if self.2.load(Ordering::SeqCst) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		for (_, (tenant_id, versions)) in self.0.lock().unwrap().iter_mut() {
			if *tenant_id == t {
				versions.remove(v);
			}
		}
		Ok(())
	}
	async fn delete(&self, _outside: &mut crate::OutsideTx, t: TenantId, r: &str) -> Result<()> {
		let mut data = self.0.lock().unwrap();
		if data.get(r).is_some_and(|(tenant_id, _)| *tenant_id != t) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		data.remove(r);
		Ok(())
	}
}
#[async_trait]
impl KeyMaterialReader for Secrets {
	async fn read(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant_id: TenantId,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_isolated(tenant_id, resource, version).await
	}
	async fn read_isolated(&self, t: TenantId, r: &str, v: &str) -> Result<SecretString> {
		self.0
			.lock()
			.unwrap()
			.get(r)
			.filter(|(tenant_id, _)| *tenant_id == t)
			.and_then(|(_, vrs)| vrs.get(v))
			.cloned()
			.map(SecretString::from)
			.ok_or_else(unavailable)
	}
}
#[derive(Default)]
struct Gate {
	arrived: tokio::sync::Notify,
	answer: tokio::sync::Notify,
}
#[derive(Default)]
struct OAuth {
	/// The next refresh reports its arrival here and waits to be answered.
	gate: StdMutex<Option<Arc<Gate>>>,
	short_refresh: AtomicBool,
	registered: AtomicUsize,
	exchanged: AtomicUsize,
	refreshed: AtomicUsize,
	revoked: AtomicUsize,
	mode: AtomicUsize,
	probed: StdMutex<Vec<String>>,
}
fn server() -> AuthorizationServer {
	AuthorizationServer {
		configured: false,
		issuer: "https://auth.example".into(),
		authorization_endpoint: Url::parse("https://auth.example/authorize").unwrap(),
		token_endpoint: Url::parse("https://auth.example/token").unwrap(),
		registration_endpoint: Some(Url::parse("https://auth.example/register").unwrap()),
		revocation_endpoint: Some(Url::parse("https://auth.example/revoke").unwrap()),
		scopes_supported: None,
		code_challenge_methods_supported: vec!["S256".into()],
	}
}
#[async_trait]
impl OAuthDiscovery for OAuth {
	async fn protected_resource(&self, r: &str) -> Result<Option<ProtectedResource>> {
		self.probed.lock().unwrap().push(r.into());
		Ok(Some(ProtectedResource {
			resource: r.into(),
			authorization_servers: vec!["https://auth.example".into()],
			scopes_supported: Some(vec!["read".into(), "write".into()]),
		}))
	}
	async fn authorization_server(&self, _: &str) -> Result<AuthorizationServer> {
		Ok(server())
	}
	async fn register(
		&self,
		_: &AuthorizationServer,
		_: &Url,
		_: &str,
	) -> Result<ClientCredentials> {
		self.registered.fetch_add(1, Ordering::SeqCst);
		Ok(ClientCredentials {
			client_id: "dynamic-client".into(),
			client_secret: Some("client-secret".into()),
		})
	}
}
#[async_trait]
impl OAuthTokens for OAuth {
	async fn exchange(
		&self,
		_: &AuthorizationServer,
		c: &ClientCredentials,
		code: &str,
		_: &SecretString,
		_: &Url,
		r: &str,
	) -> Result<Tokens> {
		assert_eq!(c.client_id, "dynamic-client");
		assert_eq!(code, "code");
		assert_eq!(r, "https://mcp.example/mcp");
		self.exchanged.fetch_add(1, Ordering::SeqCst);
		Ok(Tokens {
			access_token: "access-1".into(),
			refresh_token: Some("refresh-1".into()),
			expires_in: Some(match self.mode.load(Ordering::SeqCst) {
				5 => u64::try_from(i64::MAX).unwrap(),
				6 => u64::MAX,
				_ => 1,
			}),
			scope: (self.mode.load(Ordering::SeqCst) == 4).then(|| "write".into()),
		})
	}
	async fn refresh(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		token: &SecretString,
		_: &str,
	) -> std::result::Result<Tokens, RefreshFailure> {
		assert_eq!(token.expose_secret(), "refresh-1");
		self.refreshed.fetch_add(1, Ordering::SeqCst);
		// Give the concurrent caller a turn while the provider request is in flight.
		tokio::task::yield_now().await;
		let gate = self.gate.lock().unwrap().take();
		if let Some(gate) = gate {
			gate.arrived.notify_one();
			gate.answer.notified().await;
		}
		match self.mode.load(Ordering::SeqCst) {
			1 => Err(RefreshFailure::Ambiguous(unavailable())),
			2 => Err(RefreshFailure::Unavailable(unavailable())),
			3 => Err(RefreshFailure::Terminal),
			_ => Ok(Tokens {
				access_token: "access-2".into(),
				refresh_token: None,
				expires_in: Some(if self.short_refresh.load(Ordering::SeqCst) {
					1
				} else {
					3600
				}),
				scope: None,
			}),
		}
	}
	async fn revoke(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		_: &SecretString,
	) -> Result<()> {
		self.revoked.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}
}
#[derive(Default)]
struct Policy {
	client: Option<domain::OAuthClient>,
}
#[async_trait]
impl ConnectionPolicy for Policy {
	async fn registered_client(
		&self,
		_: &mut crate::OutsideTx,
		_: TenantId,
		_: &str,
	) -> Result<Option<domain::OAuthClient>> {
		Ok(self.client.clone())
	}
	async fn scope_ceiling(
		&self,
		_: &mut crate::OutsideTx,
		_: TenantId,
		_: &str,
	) -> Result<Option<Vec<String>>> {
		Ok(Some(vec!["read".into()]))
	}
}
fn assert_required(result: Result<String>) {
	assert!(
		matches!(&result, Err(Error::Invalid(code)) if code == domain::CONNECTION_REQUIRED),
		"{result:?}"
	);
}
struct Fixture {
	service: Arc<Service>,
	repo: Arc<Repo>,
	secrets: Arc<Secrets>,
	oauth: Arc<OAuth>,
	owner: TenantAccess,
}
impl Fixture {
	fn new() -> Self {
		let repo = Arc::new(Repo::default());
		let secrets = Arc::new(Secrets::default());
		let oauth = Arc::new(OAuth::default());
		Self {
			service: Arc::new(Service {
				repository: repo.clone(),
				store: secrets.clone(),
				reader: Some(secrets.clone()),
				calls: None,
				discovery: oauth.clone(),
				tokens: oauth.clone(),
				policy: Arc::new(Policy::default()),
			}),
			repo,
			secrets,
			oauth,
			owner: access(TENANT),
		}
	}
	/// The service, before any call holds it.
	fn service_mut(&mut self) -> &mut Service {
		Arc::get_mut(&mut self.service).expect("no call holds the service yet")
	}
	/// Mint a route on a task of its own: one task has one root at a time.
	fn route_elsewhere(
		&self,
		resource: &'static str,
	) -> tokio::task::JoinHandle<crate::Result<SecretRoute>> {
		let (service, owner) = (self.service.clone(), self.owner);
		tokio::spawn(async move {
			crate::OutsideTx::test_root(async |outside| {
				service
					.brokered_route(outside, &owner, resource, broker_call())
					.await
			})
			.await
		})
	}
	async fn begin(&self) -> Begin {
		crate::OutsideTx::test_root(async |outside| {
			self.service
				.begin(
					outside,
					&self.owner,
					"https://mcp.example/mcp/",
					&["read".into()],
					None,
					&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
					"/settings",
				)
				.await
		})
		.await
		.unwrap()
	}
	async fn list(&self) -> Vec<Metadata> {
		crate::OutsideTx::test_root(async |outside| self.service.list(outside, &self.owner).await)
			.await
			.unwrap()
	}
	async fn bearer(&self) -> Result<String> {
		crate::OutsideTx::test_root(async |outside| {
			self.service
				.bearer(outside, &self.owner, "https://mcp.example/mcp")
				.await
		})
		.await
		.map(|bearer| bearer.access_token.expose_secret().to_owned())
	}
	async fn row(&self, id: ConnectionId) -> OAuthConnection {
		self.repo.rows.lock().await.rows[&id].clone()
	}
	/// A connection given up while its refresh was still unanswered: by a call
	/// that found the refresh's lease expired, or by a disconnection. `land`
	/// then lets the answer arrive, so that the refresh stores its pair.
	async fn given_up(disconnecting: bool, land: bool) -> (Self, ConnectionId) {
		let f = Self::new();
		let id = f.connect().await;
		let gate = Arc::new(Gate::default());
		*f.oauth.gate.lock().unwrap() = Some(gate.clone());
		// Another caller runs on a task of its own, with its own root.
		let refresh = tokio::spawn({
			let (service, owner) = (f.service.clone(), f.owner);
			async move {
				crate::OutsideTx::test_root(async |outside| {
					service
						.bearer(outside, &owner, "https://mcp.example/mcp")
						.await
				})
				.await
				.map(drop)
			}
		});
		gate.arrived.notified().await;
		let before = f.row(id).await;
		if disconnecting {
			f.repo
				.mark_disconnected_and_cancel(&f.owner, id)
				.await
				.unwrap();
		} else {
			{
				let mut data = f.repo.rows.lock().await;
				let claim = data.claims.get_mut(&id).unwrap();
				assert_eq!(claim.state, "dispatched");
				claim.state = "uncertain";
				claim.generation += 1;
				claim.owner_token = None;
			}
			assert_required(f.bearer().await);
		}
		let row = f.row(id).await;
		assert_eq!(row.state, ConnectionState::NeedsReconnection);
		assert_eq!(row.revision, before.revision + 1);
		assert_eq!(row.pinned_version, before.pinned_version);
		if land {
			gate.answer.notify_one();
			assert!(refresh.await.unwrap().is_err());
			assert_eq!(f.row(id).await.revision, row.revision);
		}
		(f, id)
	}
	/// Neither listing the connection nor calling with it changes anything.
	async fn assert_stays_given_up(&self, id: ConnectionId) {
		let before = self.row(id).await;
		let claim = self.repo.rows.lock().await.claims[&id].clone();
		let stored = self.secrets.0.lock().unwrap().clone();
		for _ in 0..2 {
			assert_eq!(
				self.list().await[0].state,
				ConnectionState::NeedsReconnection
			);
			assert_required(self.bearer().await);
		}
		let after = self.row(id).await;
		assert_eq!(after.revision, before.revision);
		assert_eq!(after.pinned_version, before.pinned_version);
		let now = self.repo.rows.lock().await.claims[&id].clone();
		assert_eq!((now.state, now.generation), (claim.state, claim.generation));
		assert_eq!(*self.secrets.0.lock().unwrap(), stored);
		assert_eq!(self.oauth.refreshed.load(Ordering::SeqCst), 1);
	}
	async fn connect(&self) -> ConnectionId {
		let b = self.begin().await;
		let id = b.pending.connection;
		assert_eq!(
			crate::OutsideTx::test_root(async |outside| self
				.service
				.complete(outside, &self.owner, b.pending, Some("code"), None)
				.await)
			.await
			.unwrap(),
			Outcome::Connected
		);
		id
	}
}
#[tokio::test]
async fn oauth_connections_begin_refuses_a_store_without_connection_support() {
	let mut f = Fixture::new();
	f.service_mut().store = Arc::new(RestrictedStore(f.secrets.clone()));
	let result = crate::OutsideTx::test_root(async |outside| {
		f.service
			.begin(
				outside,
				&f.owner,
				"https://mcp.example/mcp",
				&["read".into()],
				None,
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings",
			)
			.await
	})
	.await;
	assert!(matches!(result, Err(Error::ConnectionStoreUnavailable)));
	assert!(f.repo.rows.lock().await.rows.is_empty());
	assert!(f.secrets.0.lock().unwrap().is_empty());
	assert_eq!(f.oauth.exchanged.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn oauth_connections_discover_the_configured_url_and_store_the_canonical_resource() {
	let f = Fixture::new();
	assert!(
		f.service
			.probe("https://mcp.example/mcp/")
			.await
			.unwrap()
			.oauth
	);
	let begin = f.begin().await;
	// A server mounted only at `/mcp/` must be probed there, not at `/mcp`.
	assert_eq!(
		*f.oauth.probed.lock().unwrap(),
		["https://mcp.example/mcp/", "https://mcp.example/mcp/"]
	);
	assert_eq!(begin.pending.resource, "https://mcp.example/mcp");
	let rows = f.repo.rows.lock().await;
	assert_eq!(
		rows.rows[&begin.pending.connection].resource,
		"https://mcp.example/mcp"
	);
}
#[tokio::test]
async fn oauth_connections_use_a_refresh_that_overtook_the_claim() {
	let f = Fixture::new();
	f.connect().await;
	let resource = "https://mcp.example/mcp";
	f.service.invalidate(&f.owner, resource).await.unwrap();
	f.repo.overtake_claim.store(true, Ordering::SeqCst);
	let bearer = crate::OutsideTx::test_root(async |outside| {
		f.service.bearer(outside, &f.owner, resource).await
	})
	.await
	.unwrap();
	assert_eq!(bearer.access_token.expose_secret(), "access-1");
	assert!(!f.repo.overtake_claim.load(Ordering::SeqCst));
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn oauth_connections_owner_refresh_and_disconnect_lifecycle() {
	let f = Fixture::new();
	let id = f.connect().await;
	let other = access(Uuid::new_v4().into());
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|f.service.bearer(outside,&other,"https://mcp.example/mcp").await).await,Err(Error::Invalid(s)) if s==domain::CONNECTION_REQUIRED)
	);
	let resource = "https://mcp.example/mcp";
	f.repo
		.rows
		.lock()
		.await
		.rows
		.get_mut(&id)
		.unwrap()
		.access_expires_at = Some(Utc::now() + Duration::seconds(120));
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, resource)
			.await)
		.await
		.unwrap()
		.access_token
		.expose_secret(),
		"access-1"
	);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 0);
	f.repo
		.rows
		.lock()
		.await
		.rows
		.get_mut(&id)
		.unwrap()
		.access_expires_at = Some(Utc::now() + Duration::seconds(60));
	let (first, second) = tokio::join!(
		async {
			tokio::spawn({
				let (service, owner) = (Arc::clone(&f.service), f.owner);
				async move {
					crate::OutsideTx::test_root(async |outside| {
						service.bearer(outside, &owner, resource).await
					})
					.await
				}
			})
			.await
			.unwrap()
		},
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, resource)
			.await)
	);
	assert_eq!(second.unwrap().access_token.expose_secret(), "access-2");
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 1);
	let bearer = first.unwrap();
	assert_eq!(bearer.access_token.expose_secret(), "access-2");
	assert_eq!(bearer.connection, id);
	let row = f.repo.rows.lock().await.rows[&id].clone();
	let secret = crate::OutsideTx::test_root(async |outside| {
		f.service.read(outside, &row, &row.pinned_version).await
	})
	.await
	.unwrap();
	let Journal::Tokens(tokens) = secret else {
		panic!()
	};
	assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
	assert_eq!(tokens.scope, ["read"]);
	assert_eq!(
		*f.repo.answers.lock().unwrap(),
		[(
			f.owner.identity_id().to_string(),
			"https://mcp.example/mcp".into()
		)]
	);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.disconnect(outside, &other, id)
			.await)
		.await
		.is_err()
	);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.disconnect(outside, &f.owner, id)
			.await)
		.await
		.unwrap()
		.revoked
	);
	assert!(f.list().await.is_empty());
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.secrets
			.versions(outside, TENANT, &row.secret_resource)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	assert!(f.oauth.revoked.load(Ordering::SeqCst) > 0);
}
#[rstest::rstest]
#[case::readable(false)]
#[case::unreadable_afterwards(true)]
#[tokio::test]
async fn oauth_connections_leave_no_secret_when_the_authority_ended_before_the_commit(
	#[case] unreadable: bool,
) {
	let f = Fixture::new();
	f.repo.refuse_commit.store(true, Ordering::SeqCst);
	let refused = crate::OutsideTx::test_root(async |outside| {
		f.service
			.begin(
				outside,
				&f.owner,
				"https://mcp.example/mcp/",
				&["read".into()],
				None,
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings",
			)
			.await
	})
	.await;
	assert!(matches!(
		refused,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert!(f.repo.rows.lock().await.rows.is_empty());
	let client = f.repo.clients.lock().unwrap()[0].secret_resource.clone();
	assert_eq!(
		f.secrets.0.lock().unwrap().keys().collect::<Vec<_>>(),
		[&client],
		"only the registered client keeps a resource"
	);

	let begin = f.begin().await;
	let id = begin.pending.connection;
	f.repo.refuse_commit.store(true, Ordering::SeqCst);
	if unreadable {
		*f.repo.opens_before_failure.lock().unwrap() = Some(1);
	}
	let refused = crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, begin.pending, Some("code"), None)
			.await
	})
	.await;
	assert!(matches!(
		refused,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	let row = f.repo.rows.lock().await.rows[&id].clone();
	assert_eq!(row.state, ConnectionState::Pending);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.secrets
			.versions(outside, TENANT, &row.secret_resource)
			.await)
		.await
		.unwrap()
		.is_empty(),
		"the token written for the refused change is destroyed"
	);
	assert_eq!(f.oauth.revoked.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn oauth_connections_recovers_receipt_after_failed_database_commit_without_refresh_replay() {
	let f = Fixture::new();
	f.connect().await;
	f.repo.fail_commit.store(true, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await)
		.await
		.is_err()
	);
	let recovered = crate::OutsideTx::test_root(async |outside| {
		f.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await
	})
	.await
	.unwrap();
	assert_eq!(recovered.access_token.expose_secret(), "access-2");
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn oauth_connections_ambiguous_rotation_requires_reconnect_and_never_replays_token() {
	let f = Fixture::new();
	f.connect().await;
	f.oauth.mode.store(1, Ordering::SeqCst);
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|f.service.bearer(outside,&f.owner,"https://mcp.example/mcp").await).await,Err(Error::Upstream(f)) if f.to_string()==domain::CONNECTION_UNAVAILABLE)
	);
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|f.service.bearer(outside,&f.owner,"https://mcp.example/mcp").await).await,Err(Error::Invalid(s)) if s==domain::CONNECTION_REQUIRED)
	);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 1);
	assert_eq!(f.list().await[0].state, ConnectionState::NeedsReconnection);
}
#[tokio::test]
async fn oauth_connections_unavailable_refresh_keeps_grant_for_retry() {
	let f = Fixture::new();
	f.connect().await;
	f.oauth.mode.store(2, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await)
		.await
		.is_err()
	);
	f.oauth.mode.store(0, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await)
		.await
		.is_ok()
	);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn oauth_connections_scope_ceiling_cache_pkce_and_stale_callback() {
	let f = Fixture::new();
	let b = f.begin().await;
	let url = Url::parse(&b.authorization_url).unwrap();
	let pairs: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
	assert_eq!(pairs["resource"], "https://mcp.example/mcp");
	assert_eq!(pairs["scope"], "read");
	assert_eq!(pairs["code_challenge_method"], "S256");
	assert_ne!(pairs["code_challenge"], b.pending.pkce_verifier);
	let b2 = f.begin().await;
	assert_eq!(f.oauth.registered.load(Ordering::SeqCst), 1);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.begin(
				outside,
				&f.owner,
				"https://mcp.example/mcp",
				&["write".into()],
				None,
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings"
			)
			.await)
		.await
		.is_err()
	);
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.disconnect(outside, &f.owner, b2.pending.connection)
			.await
	})
	.await
	.unwrap();
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.complete(outside, &f.owner, b.pending, Some("code"), None)
			.await)
		.await
		.is_err()
	);
	assert_eq!(f.oauth.exchanged.load(Ordering::SeqCst), 0);
	crate::OutsideTx::test_root(async |outside| f.service.retire_tenant(outside, &f.owner).await)
		.await
		.unwrap();
	assert!(f.secrets.0.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::unanswered(&[Registration::Unanswered], true)]
#[case::refused(&[Registration::Refused, Registration::Refused], false)]
#[tokio::test]
async fn oauth_connections_a_failed_registration_keeps_only_a_stored_client_secret(
	#[case] failing: &[Registration],
	#[case] stored: bool,
) {
	let f = Fixture::new();
	*f.repo.failing_registrations.lock().unwrap() = failing.to_vec();
	let begun = crate::OutsideTx::test_root(async |outside| {
		f.service
			.begin(
				outside,
				&f.owner,
				"https://mcp.example/mcp/",
				&["read".into()],
				None,
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings",
			)
			.await
	})
	.await;
	assert_eq!(begun.is_ok(), stored);
	let clients = f.repo.clients.lock().unwrap().clone();
	assert_eq!(clients.len(), usize::from(stored));
	// A begun connection holds a resource of its own.
	let connections = f.repo.rows.lock().await.rows.len();
	assert_eq!(connections, usize::from(stored));
	let secrets = f.secrets.0.lock().unwrap();
	assert_eq!(secrets.len(), clients.len() + connections);
	for client in clients {
		assert!(
			secrets[&client.secret_resource]
				.1
				.contains_key(&client.pinned_version)
		);
	}
}

/// A registration may still commit after its caller failed. Its client secret is
/// deleted only once the registration lock shows that no row names it.
#[rstest::rstest]
#[case::committed_late(false)]
#[case::never_read(true)]
#[tokio::test]
async fn oauth_connections_an_unsettled_registration_keeps_its_client_secret(
	#[case] unsettled: bool,
) {
	let f = Fixture::new();
	*f.repo.failing_registrations.lock().unwrap() =
		vec![Registration::Ending, Registration::Ending];
	f.repo
		.unsettled_registrations
		.store(unsettled, Ordering::SeqCst);
	let begun = crate::OutsideTx::test_root(async |outside| {
		f.service
			.begin(
				outside,
				&f.owner,
				"https://mcp.example/mcp/",
				&["read".into()],
				None,
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings",
			)
			.await
	})
	.await;
	assert!(begun.is_err());
	let late = f.repo.ending_registration.lock().unwrap().take();
	let client = late.unwrap_or_else(|| f.repo.clients.lock().unwrap()[0].clone());
	assert!(
		f.secrets.0.lock().unwrap()[&client.secret_resource]
			.1
			.contains_key(&client.pinned_version)
	);
}

/// A grant is revoked upstream only when no connection names it.
#[rstest::rstest]
#[case::refused(false, false, 1)]
#[case::answer_lost(true, false, 0)]
#[case::never_settled(true, true, 0)]
#[tokio::test]
async fn oauth_connections_revoke_only_a_grant_that_was_not_stored(
	#[values(false, true)] brokered: bool,
	#[case] committed: bool,
	#[case] unreadable: bool,
	#[case] revoked: usize,
) {
	let mut f = Fixture::new();
	let calls = Arc::new(Calls::default());
	if brokered {
		f.service_mut().reader = None;
		f.service_mut().calls = Some(calls.clone());
	}
	let begin = f.begin().await;
	let id = begin.pending.connection;
	if committed {
		f.repo.lose_answer.store(true, Ordering::SeqCst);
	} else {
		f.repo.fail_commit.store(true, Ordering::SeqCst);
	}
	if unreadable {
		*f.repo.opens_before_failure.lock().unwrap() = Some(1);
	}
	let outcome = crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, begin.pending, Some("code"), None)
			.await
	})
	.await;
	assert_eq!(outcome.is_ok(), committed && !unreadable);
	assert_eq!(
		f.oauth.revoked.load(Ordering::SeqCst) + calls.revokes.load(Ordering::SeqCst),
		revoked
	);
	let row = f.repo.rows.lock().await.rows[&id].clone();
	let state = if committed {
		ConnectionState::Active
	} else {
		ConnectionState::Pending
	};
	assert_eq!(row.state, state);
	if !brokered {
		let versions = crate::OutsideTx::test_root(async |outside| {
			f.secrets
				.versions(outside, TENANT, &row.secret_resource)
				.await
		})
		.await
		.unwrap();
		assert_eq!(versions.len(), usize::from(committed));
	}
}

#[tokio::test]
async fn oauth_connections_recovered_rotation_commits_before_a_second_external_refresh() {
	let f = Fixture::new();
	f.connect().await;
	f.oauth.short_refresh.store(true, Ordering::SeqCst);
	f.repo.fail_commit.store(true, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await)
		.await
		.is_err()
	);
	f.repo.fail_commit.store(true, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, "https://mcp.example/mcp")
			.await)
		.await
		.is_err()
	);
	assert_eq!(
		f.oauth.refreshed.load(Ordering::SeqCst),
		1,
		"a recovered grant needs a durable base before another rotating effect"
	);
}

#[tokio::test]
async fn oauth_connections_tool_reference_bounds_scopes_and_the_exact_resource() {
	for (endpoint, scopes, allowed) in [
		("https://mcp.example/mcp", vec!["read".into()], true),
		("https://mcp.example/mcp", vec![], false),
		("https://other.example/mcp", vec!["read".into()], false),
	] {
		let f = Fixture::new();
		let result = crate::OutsideTx::test_root(async |outside| {
			f.service
				.begin(
					outside,
					&f.owner,
					"https://mcp.example/mcp",
					&["read".into()],
					Some(&ToolGrant {
						endpoint: endpoint.into(),
						scopes,
					}),
					&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
					"/settings",
				)
				.await
		})
		.await;
		assert_eq!(result.is_ok(), allowed);
		assert_eq!(
			f.oauth.registered.load(Ordering::SeqCst),
			usize::from(allowed)
		);
	}
}

#[tokio::test]
async fn oauth_connections_rejects_and_revokes_unusable_grants() {
	for mode in [4, 5, 6] {
		let f = Fixture::new();
		let b = f.begin().await;
		f.oauth.mode.store(mode, Ordering::SeqCst);
		assert!(
			crate::OutsideTx::test_root(async |outside| f
				.service
				.complete(outside, &f.owner, b.pending, Some("code"), None)
				.await)
			.await
			.is_err()
		);
		assert_eq!(f.oauth.revoked.load(Ordering::SeqCst), 1);
		assert_eq!(f.list().await[0].state, ConnectionState::Pending);
	}
}

#[tokio::test]
async fn oauth_connections_delayed_cleanup_preserves_a_later_refresh_intent() {
	let f = Fixture::new();
	let id = f.connect().await;
	let row = f.repo.rows.lock().await.rows[&id].clone();
	let intent = Intent {
		connection: id,
		revision: row.revision,
		pin: row.pinned_version.clone(),
	};
	let ClaimOutcome::Acquired(claim) = f
		.repo
		.acquire_refresh_claim(&f.owner, id, row.revision, REFRESH_LEASE_SECONDS)
		.await
		.unwrap()
	else {
		panic!("a new connection has no refresh in flight");
	};
	let intent_version = crate::OutsideTx::test_root(async |outside| {
		f.secrets
			.add_version(
				outside,
				TENANT,
				&row.secret_resource,
				&seal(&Journal::Intent {
					refresh_intent: intent,
				})
				.unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	f.repo
		.mark_refresh_dispatched(&f.owner, claim, &intent_version)
		.await
		.unwrap();
	assert!(
		!crate::OutsideTx::test_root(async |outside| f
			.service
			.prune(outside, &f.owner, &row)
			.await)
		.await
		.unwrap()
	);
	// The refresh was sent and its worker is gone.
	f.repo
		.mark_refresh_uncertain(&f.owner, claim, &intent_version)
		.await
		.unwrap();
	assert!(
		!crate::OutsideTx::test_root(async |outside| f
			.service
			.prune(outside, &f.owner, &row)
			.await)
		.await
		.unwrap()
	);
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|f.service.bearer(outside,&f.owner,"https://mcp.example/mcp").await).await,Err(Error::Invalid(code)) if code==domain::CONNECTION_REQUIRED)
	);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 0);
}

/// A late rejection of the old token must not fence out the refresh that is
/// replacing it: its refresh token is already spent.
#[rstest::rstest]
#[case::in_flight(false)]
#[case::uncertain(true)]
#[tokio::test]
async fn oauth_connections_invalidation_leaves_a_sent_refresh_alone(#[case] uncertain: bool) {
	// Arrange
	let f = Fixture::new();
	let id = f.connect().await;
	let resource = "https://mcp.example/mcp";
	f.service.invalidate(&f.owner, resource).await.unwrap();
	let mut row = f.repo.rows.lock().await.rows[&id].clone();
	let ClaimOutcome::Acquired(claim) = f
		.repo
		.acquire_refresh_claim(&f.owner, id, row.revision, REFRESH_LEASE_SECONDS)
		.await
		.unwrap()
	else {
		panic!("no refresh is in flight yet");
	};
	f.repo
		.mark_refresh_dispatched(&f.owner, claim, "intent")
		.await
		.unwrap();
	if uncertain {
		f.repo
			.mark_refresh_uncertain(&f.owner, claim, "intent")
			.await
			.unwrap();
	}
	// Act
	f.service.invalidate(&f.owner, resource).await.unwrap();
	// Assert
	assert_eq!(f.repo.rows.lock().await.rows[&id].revision, row.revision);
	if !uncertain {
		row.revision += 1;
		f.repo
			.commit_refresh_fenced(&f.owner, claim, "intent", &row)
			.await
			.unwrap();
	}
}

/// A disconnection stopped after it closed the connection. The next grant
/// finishes it and never shares the resource that is being destroyed.
#[tokio::test]
async fn oauth_connections_a_new_grant_never_joins_a_connection_being_disconnected() {
	// Arrange
	let f = Fixture::new();
	let old = f.connect().await;
	let started = f.begin().await;
	let closed = f
		.repo
		.mark_disconnected_and_cancel(&f.owner, old)
		.await
		.unwrap();
	// Act
	let stale = crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, started.pending, Some("code"), None)
			.await
	})
	.await;
	let new = f.connect().await;
	// Assert
	assert!(matches!(stale, Err(Error::Conflict(_))));
	assert_ne!(new, old);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.secrets
			.versions(outside, TENANT, &closed.secret_resource)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	// The first disconnection resumes and finds its work done.
	f.service
		.finish_disconnection(&f.owner, &closed)
		.await
		.unwrap();
	let listed = f.list().await;
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].id, new);
	assert_eq!(listed[0].state, ConnectionState::Active);
}

#[derive(Default)]
struct Calls {
	exchanges: AtomicUsize,
	refreshes: AtomicUsize,
	revokes: AtomicUsize,
	mode: AtomicUsize,
	pins: StdMutex<Vec<String>>,
	hold_route: AtomicBool,
	entered: tokio::sync::Notify,
	release: tokio::sync::Notify,
}
#[async_trait]
impl ConnectionCalls for Calls {
	async fn exchange(
		&self,
		_: TenantId,
		_: ConnectionId,
		grant: ExchangeGrant,
		code: &str,
		verifier: &SecretString,
	) -> Result<Receipt> {
		assert_eq!(grant.issuer, "https://auth.example");
		assert_eq!(grant.client_id, "dynamic-client");
		assert_eq!(grant.resource, "https://mcp.example/mcp");
		assert!(grant.client.is_some());
		assert_eq!(code, "code");
		assert!(!verifier.expose_secret().is_empty());
		self.exchanges.fetch_add(1, Ordering::SeqCst);
		Ok(Receipt {
			version: "100".into(),
			expires_in: Some(3600),
			scope: Some("read".into()),
			refresh: true,
		})
	}
	async fn refresh(
		&self,
		_: TenantId,
		_: ConnectionId,
		version: &str,
	) -> std::result::Result<Receipt, RefreshFailure> {
		assert_eq!(version, "100");
		self.refreshes.fetch_add(1, Ordering::SeqCst);
		match self.mode.load(Ordering::SeqCst) {
			1 => Err(RefreshFailure::Terminal),
			2 => Err(RefreshFailure::Unavailable(unavailable())),
			_ => Ok(Receipt {
				version: "101".into(),
				expires_in: Some(3600),
				scope: None,
				refresh: true,
			}),
		}
	}
	async fn revoke(&self, _: TenantId, _: ConnectionId, _: &str) -> Result<()> {
		self.revokes.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}
	async fn route(
		&self,
		_: TenantId,
		_: ConnectionId,
		version: &str,
		_: SecretCall,
	) -> Result<SecretRoute> {
		self.pins.lock().unwrap().push(version.into());
		if self.hold_route.load(Ordering::SeqCst) {
			self.entered.notify_one();
			self.release.notified().await;
		}
		Ok(SecretRoute {
			tenant_id: TENANT,
			base: Url::parse("https://broker.example/v1/forward").unwrap(),
			token: "opaque-capability".into(),
		})
	}
}
fn broker_call() -> SecretCall {
	use aidash_capability::workspace_secret::{Attach, SecretSubject};
	SecretCall {
		destination: crate::workspace_secrets::endpoint_destination("https://mcp.example/mcp")
			.unwrap(),
		methods: vec!["POST".into()],
		attach: Attach::Bearer,
		subject: SecretSubject::Run(aidash_capability::RunSubject {
			tenant_id: TENANT,
			workspace_id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			run_id: Uuid::new_v4(),
			execution_generation: 1,
			call: Uuid::new_v4(),
		}),
		max_response_bytes: None,
	}
}
#[tokio::test]
async fn brokered_complete_route_invalidate_and_refresh_use_no_local_reader_or_token_adapter() {
	let mut f = Fixture::new();
	let calls = Arc::new(Calls::default());
	f.service_mut().reader = None;
	f.service_mut().calls = Some(calls.clone());
	let pending = f.begin().await.pending;
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.complete(outside, &f.owner, pending, Some("code"), None)
			.await)
		.await
		.unwrap(),
		Outcome::Connected
	);
	assert_eq!(calls.exchanges.load(Ordering::SeqCst), 1);
	assert_eq!(f.oauth.exchanged.load(Ordering::SeqCst), 0);
	let resource = "https://mcp.example/mcp";
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.brokered_route(outside, &f.owner, resource, broker_call())
			.await
	})
	.await
	.unwrap();
	assert_eq!(*calls.pins.lock().unwrap(), vec!["100"]);
	f.service.invalidate(&f.owner, resource).await.unwrap();
	let (a, b) = tokio::join!(f.route_elsewhere(resource), f.route_elsewhere(resource));
	a.unwrap().unwrap();
	b.unwrap().unwrap();
	assert_eq!(calls.refreshes.load(Ordering::SeqCst), 1);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 0);
	assert_eq!(*calls.pins.lock().unwrap(), vec!["100", "101", "101"]);
	let row = f
		.repo
		.rows
		.lock()
		.await
		.rows
		.values()
		.next()
		.unwrap()
		.clone();
	assert_eq!(row.state, ConnectionState::Active);
	assert!(row.pinned_version.ends_with("/versions/101"));
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.bearer(outside, &f.owner, resource)
			.await)
		.await
		.is_err()
	);
	crate::OutsideTx::test_root(async |outside| {
		f.service.disconnect(outside, &f.owner, row.id).await
	})
	.await
	.unwrap();
	assert!(f.list().await.is_empty());
	assert_eq!(
		f.repo.rows.lock().await.rows[&row.id].state,
		ConnectionState::Revoked
	);
}
#[tokio::test]
async fn brokered_outage_keeps_the_pin_and_terminal_refresh_closes_the_connection() {
	let mut f = Fixture::new();
	let calls = Arc::new(Calls::default());
	f.service_mut().reader = None;
	f.service_mut().calls = Some(calls.clone());
	let before = f.begin().await.pending;
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, before, Some("code"), None)
			.await
	})
	.await
	.unwrap();
	let resource = "https://mcp.example/mcp";
	f.service.invalidate(&f.owner, resource).await.unwrap();
	calls.mode.store(2, Ordering::SeqCst);
	let e = crate::OutsideTx::test_root(async |outside| {
		f.service
			.brokered_route(outside, &f.owner, resource, broker_call())
			.await
	})
	.await
	.err()
	.unwrap();
	assert_eq!(e.to_string(), domain::CONNECTION_UNAVAILABLE);
	{
		let data = f.repo.rows.lock().await;
		let row = data.rows.values().next().unwrap();
		assert_eq!(row.state, ConnectionState::Active);
		assert!(row.pinned_version.ends_with("/versions/100"));
	}
	calls.mode.store(1, Ordering::SeqCst);
	let e = crate::OutsideTx::test_root(async |outside| {
		f.service
			.brokered_route(outside, &f.owner, resource, broker_call())
			.await
	})
	.await
	.err()
	.unwrap();
	assert_eq!(e.to_string(), domain::CONNECTION_REQUIRED);
	assert_eq!(
		f.repo.rows.lock().await.rows.values().next().unwrap().state,
		ConnectionState::NeedsReconnection
	);
}

#[tokio::test]
async fn brokered_lost_database_pin_retries_the_old_pin_and_cached_sessions_cannot_switch_grants() {
	let mut f = Fixture::new();
	let calls = Arc::new(Calls::default());
	f.service_mut().reader = None;
	f.service_mut().calls = Some(calls.clone());
	let before = f.begin().await.pending;
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, before, Some("code"), None)
			.await
	})
	.await
	.unwrap();
	let resource = "https://mcp.example/mcp";
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|f.service.brokered_route_for(outside,&f.owner,resource,Uuid::now_v7().into(),broker_call()).await).await,Err(Error::Invalid(c)) if c==domain::CONNECTION_REQUIRED)
	);
	assert!(calls.pins.lock().unwrap().is_empty());
	f.service.invalidate(&f.owner, resource).await.unwrap();
	f.repo.fail_commit.store(true, Ordering::SeqCst);
	assert!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.brokered_route(outside, &f.owner, resource, broker_call())
			.await)
		.await
		.is_err()
	);
	assert!(
		f.repo
			.rows
			.lock()
			.await
			.rows
			.values()
			.next()
			.unwrap()
			.pinned_version
			.ends_with("/versions/100")
	);
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.brokered_route(outside, &f.owner, resource, broker_call())
			.await
	})
	.await
	.unwrap();
	assert_eq!(calls.refreshes.load(Ordering::SeqCst), 2);
	assert!(
		f.repo
			.rows
			.lock()
			.await
			.rows
			.values()
			.next()
			.unwrap()
			.pinned_version
			.ends_with("/versions/101")
	);
}

#[tokio::test]
async fn delayed_broker_cleanup_keeps_newer_rotation_receipts_until_a_pin_commits() {
	let mut f = Fixture::new();
	let calls = Arc::new(Calls::default());
	f.service_mut().reader = None;
	f.service_mut().calls = Some(calls.clone());
	let before = f.begin().await.pending;
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.complete(outside, &f.owner, before, Some("code"), None)
			.await
	})
	.await
	.unwrap();
	let row = f
		.repo
		.rows
		.lock()
		.await
		.rows
		.values()
		.next()
		.unwrap()
		.clone();
	// A broker may have written 101 while its database transaction rolled back.
	// The application cannot read these opaque values to recognize the receipt.
	{
		let mut data = f.secrets.0.lock().unwrap();
		let (_, versions) = data.get_mut(&row.secret_resource).unwrap();
		for v in ["99", "100", "101"] {
			versions.insert(
				format!("{}/versions/{v}", row.secret_resource),
				"opaque broker payload".into(),
			);
		}
	}
	f.secrets.2.store(true, Ordering::SeqCst);
	crate::OutsideTx::test_root(async |outside| {
		f.service
			.brokered_route(outside, &f.owner, "https://mcp.example/mcp", broker_call())
			.await
	})
	.await
	.unwrap();
	f.secrets.2.store(false, Ordering::SeqCst);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.prune_page(outside, &f.owner, None)
			.await)
		.await
		.unwrap()
		.cleaned,
		0
	);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.secrets
			.versions(outside, TENANT, &row.secret_resource)
			.await)
		.await
		.unwrap()
		.len(),
		3
	);
	// An expired pin brings the route through refresh. Once the new pin is
	// committed, a pass may delete the older versions while the route is minted.
	f.repo
		.rows
		.lock()
		.await
		.rows
		.get_mut(&row.id)
		.unwrap()
		.access_expires_at = Some(Utc::now());
	calls.hold_route.store(true, Ordering::SeqCst);
	let route = f.route_elsewhere("https://mcp.example/mcp");
	tokio::pin!(route);
	tokio::select! {
		_ = calls.entered.notified() => {},
		result = &mut route => panic!("the route was not held: {}", result.is_ok()),
	}
	let pass = crate::OutsideTx::test_root(async |outside| {
		f.service.prune_page(outside, &f.owner, None).await
	})
	.await
	.unwrap();
	assert_eq!((pass.cleaned, pass.failed), (1, 0));
	calls.release.notify_one();
	route.await.unwrap().unwrap();
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.service
			.prune_page(outside, &f.owner, None)
			.await)
		.await
		.unwrap()
		.cleaned,
		0
	);
	let pin = format!("{}/versions/101", row.secret_resource);
	assert_eq!(f.repo.rows.lock().await.rows[&row.id].pinned_version, pin);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| f
			.secrets
			.versions(outside, TENANT, &row.secret_resource)
			.await)
		.await
		.unwrap(),
		[pin]
	);
}

#[tokio::test]
async fn a_configured_client_refuses_another_resource_as_invalid() {
	let mut f = Fixture::new();
	let now = chrono::Utc::now();
	Arc::get_mut(&mut f.service).unwrap().policy = Arc::new(Policy {
		client: Some(domain::OAuthClient {
			provider: Some(domain::OAuthProvider {
				authorization_endpoint: "https://auth.example/authorize".into(),
				token_endpoint: "https://auth.example/token".into(),
				resource: "https://mcp.example/mcp".into(),
				scopes: vec!["read".into()],
			}),
			id: Uuid::from_u128(1),
			tenant_id: TENANT,
			issuer: "https://auth.example".into(),
			client_id: "client".into(),
			secret_resource: None,
			pinned_version: None,
			created_at: now,
			updated_at: now,
			revision: 1,
		}),
	});
	let result = crate::OutsideTx::test_root(async |outside| {
		f.service
			.begin_configured(
				outside,
				&f.owner,
				"https://auth.example",
				"https://other.example/mcp",
				&[],
				&Url::parse("https://aidash.example/auth/connections/callback").unwrap(),
				"/settings",
			)
			.await
	})
	.await;
	assert!(matches!(result, Err(Error::Invalid(_))));
}

#[tokio::test]
async fn a_member_can_use_the_tenant_grant_but_cannot_install_or_revoke_one() {
	let f = Fixture::new();
	let id = f.connect().await;
	let resource = "https://mcp.example/mcp";
	let tenant = crate::test_support::shared_tenant(TENANT, f.owner.identity_id());
	let membership = aidash_domain::TenantMembership {
		tenant_id: TENANT,
		identity_id: Uuid::new_v4().into(),
		role: aidash_domain::TenantRole::Member,
		joined_at: Utc::now(),
	};
	let member = TenantAccess::read(&tenant, Some(&membership)).unwrap();
	let pending = f.begin().await.pending;
	crate::OutsideTx::test_root(async |outside| {
		assert!(matches!(
			f.service
				.complete(outside, &member, pending, Some("code"), None)
				.await,
			Err(Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly))
		));
		assert!(matches!(
			f.service.disconnect(outside, &member, id).await,
			Err(Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly))
		));
		assert!(
			f.service
				.bearer_for(outside, &member, resource, id)
				.await
				.is_ok()
		);
		assert!(
			f.service
				.bearer_for(outside, &member, resource, Uuid::new_v4().into())
				.await
				.is_err()
		);
	})
	.await;
}

#[tokio::test]
async fn an_oauth_callback_cannot_follow_another_person_or_a_tenant_change() {
	let f = Fixture::new();
	let mut pending = f.begin().await.pending;
	pending.connected_by = Uuid::new_v4().into();
	crate::OutsideTx::test_root(async |outside| {
		assert!(matches!(
			f.service
				.complete(outside, &f.owner, pending, Some("code"), None)
				.await,
			Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
		));
	})
	.await;
	let pending = f.begin().await.pending;
	let other = access(Uuid::new_v4().into());
	crate::OutsideTx::test_root(async |outside| {
		assert!(matches!(
			f.service
				.complete(outside, &other, pending, Some("code"), None)
				.await,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
	})
	.await;
	assert_eq!(f.oauth.exchanged.load(Ordering::SeqCst), 0);
}

/// The pair the server issued is the only usable copy of the grant, so one
/// stored after its refresh was given up still renews the connection.
#[rstest::rstest]
#[tokio::test]
async fn oauth_connections_recover_a_pair_stored_after_its_refresh_was_given_up(
	#[values(false, true)] with_list: bool,
	#[values(false, true)] interrupted: bool,
) {
	let (f, id) = Fixture::given_up(false, true).await;
	let given_up = f.row(id).await;
	if interrupted {
		f.repo.fail_commit.store(true, Ordering::SeqCst);
		if with_list {
			// A recovery that fails does not hide the connection.
			assert_eq!(f.list().await[0].state, ConnectionState::NeedsReconnection);
		} else {
			assert!(matches!(f.bearer().await, Err(Error::Upstream(_))));
		}
	}
	if with_list {
		assert_eq!(f.list().await[0].state, ConnectionState::Active);
	}
	assert_eq!(f.bearer().await.unwrap(), "access-2");
	let row = f.row(id).await;
	assert_eq!(row.state, ConnectionState::Active);
	assert_eq!(row.revision, given_up.revision + 1);
	assert_ne!(row.pinned_version, given_up.pinned_version);
	assert!(fresh(&row));
	assert_eq!(f.repo.rows.lock().await.claims[&id].state, "idle");
	assert_eq!(f.list().await[0].state, ConnectionState::Active);
	assert_eq!(f.row(id).await.revision, row.revision);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 1);
}

/// Only one pair of exactly the refresh that was given up proves its outcome,
/// and none brings back a connection that is being disconnected.
#[rstest::rstest]
#[case::nothing_stored("nothing")]
#[case::two_pairs("two pairs")]
#[case::another_revision("another revision")]
#[case::unreadable("unreadable")]
#[case::disconnecting("disconnecting")]
#[tokio::test]
async fn oauth_connections_without_the_pair_of_their_refresh_stay_given_up(#[case] stored: &str) {
	let (f, id) = Fixture::given_up(stored == "disconnecting", stored != "nothing").await;
	let row = f.row(id).await;
	{
		let mut resources = f.secrets.0.lock().unwrap();
		let versions = &mut resources.get_mut(&row.secret_resource).unwrap().1;
		let added = format!("{}/versions/99", row.secret_resource);
		match stored {
			"two pairs" => {
				let pair = versions
					.values()
					.find(|value| value.contains("access-2"))
					.unwrap()
					.clone();
				versions.insert(added, pair);
			}
			"unreadable" => {
				versions.insert(added, "not a journal entry".into());
			}
			_ => {}
		}
	}
	if stored == "another revision" {
		f.repo.rows.lock().await.rows.get_mut(&id).unwrap().revision += 1;
	}
	f.assert_stays_given_up(id).await;
}

/// The server's refusal, or an answer that was lost, leaves nothing to recover.
#[rstest::rstest]
#[case::unanswered(1)]
#[case::refused(3)]
#[tokio::test]
async fn oauth_connections_record_a_failed_refresh_once(#[case] mode: usize) {
	let f = Fixture::new();
	let id = f.connect().await;
	f.oauth.mode.store(mode, Ordering::SeqCst);
	assert!(f.bearer().await.is_err());
	assert_required(f.bearer().await);
	f.assert_stays_given_up(id).await;
}

/// A connection that changed while a late pair was being recovered keeps the
/// change: this call serves what is stored now.
#[tokio::test]
async fn oauth_connections_recovering_a_late_pair_never_overwrites_a_change() {
	let (f, id) = Fixture::given_up(false, true).await;
	let given_up = f.row(id).await;
	f.repo.overtake_claim.store(true, Ordering::SeqCst);
	assert_eq!(f.bearer().await.unwrap(), "access-1");
	let row = f.row(id).await;
	assert_eq!(row.pinned_version, given_up.pinned_version);
	assert_eq!(row.revision, given_up.revision + 1);
	assert_eq!(f.oauth.refreshed.load(Ordering::SeqCst), 1);
}
