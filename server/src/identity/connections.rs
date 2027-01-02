mod consent;
mod mcp;
use super::*;
use crate::{
	models::{
		CredentialStoreResources as Resource, CredentialStoreVersions as Version,
		TenantConnections as Connection,
	},
	store::tenants,
};
use aidash_domain::{
	ConnectionScope, ConnectionWorkspaceScope, ForbiddenReason, Tenant, TenantAccess, TenantId,
	workspace_secrets as secrets,
};
use aidash_integrations::oauth::McpOAuth;
use app::{
	registry::{ConnectionState, TenantConnection},
	tenants::TenantState,
	workspace_secrets::Metadata,
};
use std::collections::BTreeSet;

/// The resources whose versions are in the database itself.
pub(crate) const LOCAL_CREDENTIAL: &str = "aidash-store/";

fn missing() -> Error {
	Error::NotFound(secrets::UNAVAILABLE.into())
}
pub(super) fn denied() -> Error {
	app::Error::ForbiddenBecause(ForbiddenReason::WrongScope).into()
}

/// The Tenant of the scope, if `person` is in it and, for a change, also
/// administrates it.
pub(super) async fn access(
	tx: &mut AtomicTransaction,
	id: TenantId,
	person: IdentityId,
	administrates: bool,
) -> Result<Tenant> {
	let tenant = tenants::read_tenant(tx, id).await?;
	let members = tenants::read_members(tx, id).await?;
	let access = TenantAccess::read(&tenant, members.get(&person))?;
	if administrates {
		access.require_administrator(id)?;
	}
	Ok(tenant)
}

pub(crate) async fn purge(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	resource: &str,
) -> Result<()> {
	Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_resource().eq(resource))
		.delete_with_conn(tx)
		.await?;
	Ok(())
}

pub(crate) fn resource(tenant: TenantId, key: String) -> Resource {
	let now = Utc::now();
	Resource {
		tenant_id: tenant.get(),
		resource: key,
		current_version: None,
		pinned_version: None,
		secret_id: None,
		name: None,
		hosts: None,
		fingerprint: None,
		last4: None,
		revision: 1,
		created_at: now,
		updated_at: now,
		retired_at: None,
	}
}

pub(crate) async fn find_resource(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	key: &str,
) -> Result<Option<Resource>> {
	Ok(Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_resource().eq(key))
		.all_with_executor(tx)
		.await?
		.pop())
}

/// Seal the next version of `row`, which is in the database already or is added here. The number
/// belongs to what the seal authenticates, so none is used twice.
pub(crate) async fn add_version(
	store: &Store,
	tx: &mut AtomicTransaction,
	row: &mut Resource,
	value: &SecretString,
) -> Result<i64> {
	let version = row
		.current_version
		.unwrap_or(0)
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Secret versions exhausted".into()))?;
	let sealed = seal(store, row.tenant_id.into(), &row.resource, version, value)?;
	row.current_version = Some(version);
	row.updated_at = Utc::now();
	if find_resource(tx, row.tenant_id.into(), &row.resource)
		.await?
		.is_some()
	{
		row.revision += 1;
		row.put(tx).await?;
	} else {
		row.add(tx).await?;
	}
	sealed.add(tx).await?;
	Ok(version)
}

/// Replace the value of `row` and pin the new one.
pub(crate) async fn write(
	store: &Store,
	tx: &mut AtomicTransaction,
	mut row: Resource,
	value: &SecretString,
) -> Result<Resource> {
	let version = add_version(store, tx, &mut row, value).await?;
	row.pinned_version = Some(version);
	row.put(tx).await?;
	Version::objects()
		.filter(Version::field_tenant_id().eq(row.tenant_id))
		.filter(Version::field_resource().eq(&row.resource))
		.filter(Version::field_version().ne(version))
		.delete_with_conn(tx)
		.await?;
	Ok(row)
}

/// The version of `key` that is pinned, which no other version replaces.
pub(crate) async fn read(
	store: &Store,
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	key: &str,
) -> Result<SecretString> {
	let version = find_resource(tx, tenant, key)
		.await?
		.filter(|row| row.retired_at.is_none())
		.and_then(|row| row.pinned_version)
		.ok_or_else(missing)?;
	read_version(store, tx, tenant, key, version).await
}

pub(crate) async fn read_version(
	store: &Store,
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	key: &str,
	version: i64,
) -> Result<SecretString> {
	let row = Version::objects()
		.filter(Version::field_tenant_id().eq(tenant.get()))
		.filter(Version::field_resource().eq(key))
		.filter(Version::field_version().eq(version))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)?;
	open(store, &row)
}

// The sealed value repeats the host set. Editing the clear metadata alone
// cannot make a credential available to a new host.
fn bound(hosts: &[String], value: &SecretString) -> Result<SecretString> {
	let clear = value.expose_secret();
	if clear.is_empty()
		|| clear.len() > 4096
		|| clear.trim() != clear
		|| !clear.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
	{
		return Err(Error::Invalid(
			"A credential needs 1 to 4096 printable ASCII characters".into(),
		));
	}
	Ok(serde_json::to_string(&(hosts, clear))?.into())
}

fn unbind(sealed: SecretString, hosts: &[String]) -> Result<SecretString> {
	let (recorded, value): (Vec<String>, SecretString) =
		serde_json::from_str(sealed.expose_secret()).map_err(|_| missing())?;
	if recorded != hosts {
		return Err(missing());
	}
	Ok(value)
}

async fn named(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	name: &str,
) -> Result<Option<Resource>> {
	secrets::validate_name(name)?;
	Ok(Resource::objects()
		.filter(Resource::field_tenant_id().eq(tenant.get()))
		.filter(Resource::field_name().eq(Some(name.to_owned())))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|row| row.retired_at.is_none() && row.secret_id.is_some()))
}

pub(super) async fn resolve(
	store: &Store,
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	name: &str,
	url: &str,
) -> Result<SecretString> {
	let row = named(tx, tenant, name).await?.ok_or_else(missing)?;
	let hosts = row.hosts.as_deref().ok_or_else(missing)?;
	if !secrets::permits(hosts, url)? {
		return Err(missing());
	}
	unbind(read(store, tx, tenant, &row.resource).await?, hosts)
}

async fn find_connection(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	id: ConnectionId,
) -> Result<Connection> {
	Connection::objects()
		.filter(Connection::field_tenant_id().eq(tenant.get()))
		.filter(Connection::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)
}

fn credential_key(id: ConnectionId) -> String {
	format!("{LOCAL_CREDENTIAL}connections/{id}")
}

fn hosts(row: &Connection) -> Result<Vec<String>> {
	Ok(serde_json::from_value(row.destinations.clone())?)
}

/// Resolve for an already authorized dispatch. No HTTP response exposes this projection.
pub(crate) async fn credential(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	id: ConnectionId,
	destination: &str,
) -> app::Result<(String, SecretString)> {
	let result = store
		.in_tenant(outside, tenant, async |tx| {
			let row = find_connection(tx, tenant, id).await?;
			let destinations = hosts(&row)?;
			if row.revoked_at.is_some()
				|| row.state != "active"
				|| !destinations.iter().any(|host| host == destination)
			{
				return Err(missing());
			}
			if store.connection_broker.is_some() {
				return Ok(mcp::Resolution::Broker);
			}
			let now = crate::store::clock(tx).await?;
			if row.settings["oauth"] == true {
				return mcp::reserve(store, tx, row, now).await;
			}
			if row.access_expires_at.is_some_and(|until| until <= now) {
				return Err(missing());
			}
			let value = if let Some(name) = row.settings.get("secret").and_then(Value::as_str) {
				resolve(store, tx, tenant, name, &format!("https://{destination}/")).await?
			} else {
				let key = row.credential_resource.as_deref().ok_or_else(missing)?;
				if key != credential_key(id) {
					return Err(missing());
				}
				unbind(read(store, tx, tenant, key).await?, &destinations)?
			};
			Ok(mcp::Resolution::Access(value))
		})
		.await?;
	let value = match result {
		// A managed call is only authorized through a typed route. Even a
		// direct reader with a valid destination cannot receive a bearer.
		mcp::Resolution::Broker => return Err(app::Error::ConnectionStoreUnavailable),
		mcp::Resolution::Access(value) => value,
		mcp::Resolution::Reconnect => return Err(missing().into()),
		mcp::Resolution::Refresh(rotation) => {
			Box::pin(rotation.perform(store, outside, &McpOAuth::new()?)).await?
		}
	};
	Ok((destination.to_owned(), value))
}

/// What people and Agents may know of a Connection.
pub(crate) fn summary(connection: &TenantConnection) -> Value {
	json!({
		"id": connection.id(),
		"name": connection.name,
		"provider": connection.provider,
		"account": connection.account,
		"destinations": connection.scope.destinations,
		"operations": connection.scope.operations,
		"workspace_scope": connection.scope.workspace_scope,
		"state": connection.state,
		"created_at": connection.created_at,
	})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
	name: String,
	provider: String,
	account: Option<String>,
	#[serde(default)]
	destinations: Option<Vec<String>>,
	#[serde(default)]
	operations: Option<BTreeSet<String>>,
	#[serde(default)]
	workspace_scope: ConnectionWorkspaceScope,
	credential: Option<SecretString>,
	secret: Option<String>,
}

/// Canonical host and optional non-default HTTPS port for a Connection.
pub fn destination(text: &str) -> Result<String> {
	let (host, port) = match text.split_once(':') {
		None => (text, None),
		Some((host, port)) => (
			host,
			Some(
				port.parse::<u16>()
					.ok()
					.filter(|n| *n > 0)
					.ok_or_else(|| Error::Invalid("Invalid destination port".into()))?,
			),
		),
	};
	let name = secrets::normalize_host(host)?;
	Ok(match port {
		Some(port) if port != 443 => format!("{name}:{port}"),
		_ => name,
	})
}

fn destinations(hosts: &[String]) -> Result<BTreeSet<String>> {
	hosts.iter().map(|host| destination(host)).collect()
}

/// Save what `change` does to the Tenant, and read the row of the Connection that it names.
/// Whoever may not change it learns nothing of what is there, so `change` begins after that.
async fn changed(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	person: IdentityId,
	change: impl FnOnce(&mut TenantState, DateTime<Utc>) -> Result<ConnectionId> + Send,
) -> Result<(TenantState, Connection)> {
	access(tx, tenant, person, true).await?;
	let (mut state, now) = tenants::load(tx, tenant).await?;
	let before = state.clone();
	let id = change(&mut state, now)?;
	tenants::save(tx, &before, &state, now).await?;
	let row = find_connection(tx, tenant, id).await?;
	Ok((state, row))
}

/// Scripts name a Connection in a URL, so only one live Connection has the name.
fn check_name(state: &TenantState, name: &str) -> Result<()> {
	if name.contains(['/', '?', '#']) || name.chars().any(char::is_whitespace) {
		return Err(Error::Invalid("Invalid Connection name".into()));
	}
	if state
		.registry
		.connections
		.values()
		.any(|other| other.name == name && other.scope.revoked_at.is_none())
	{
		return Err(Error::Conflict(
			"another Connection has this name already".into(),
		));
	}
	Ok(())
}

/// The Connection of `body` in its first state. Known providers have a host and an operation of
/// their own.
fn prepare(
	state: &mut TenantState,
	person: IdentityId,
	body: &New,
	connection_state: ConnectionState,
	now: DateTime<Utc>,
) -> Result<TenantConnection> {
	check_name(state, &body.name)?;
	if body.credential.is_some() && body.secret.is_some() {
		return Err(Error::Invalid(
			"A Connection has either a key of its own or a named Secret".into(),
		));
	}
	let provider = body.provider.trim().to_ascii_lowercase();
	let known = app::registry::inference_host(&provider);
	let connection = TenantConnection {
		scope: ConnectionScope {
			connection_id: Uuid::now_v7().into(),
			tenant_id: state.tenant.id,
			workspace_scope: body.workspace_scope.clone(),
			destinations: match &body.destinations {
				Some(hosts) => destinations(hosts)?,
				None => known.map(str::to_owned).into_iter().collect(),
			},
			operations: match &body.operations {
				Some(operations) => operations.clone(),
				None => known
					.map(|_| app::registry::INFERENCE.to_owned())
					.into_iter()
					.collect(),
			},
			revoked_at: None,
		},
		name: body.name.clone(),
		provider,
		account: body.account.clone(),
		state: connection_state,
		created_by: Some(person),
		created_at: now,
		updated_at: now,
	};
	state.add_connection(person, connection.clone())?;
	Ok(connection)
}

/// Seal `value` for the hosts of `row`, and let the Connection use it from now on.
async fn keep(
	store: &Store,
	tx: &mut AtomicTransaction,
	mut row: Connection,
	value: &SecretString,
) -> Result<()> {
	let tenant = row.tenant_id.into();
	let key = credential_key(row.id.into());
	let sealed = bound(&hosts(&row)?, value)?;
	let stored = find_resource(tx, tenant, &key)
		.await?
		.unwrap_or_else(|| resource(tenant, key));
	row.credential_resource = Some(write(store, tx, stored, &sealed).await?.resource);
	// The key replaces a sign-in or a named Secret that paid before.
	row.settings = json!({});
	row.access_expires_at = None;
	row.refresh_expires_at = None;
	mcp::clear(&mut row);
	row.put(tx).await
}

async fn create(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	body: New,
) -> Result<Reply> {
	let created = store
		.in_tenant(outside, tenant, async |tx| {
			let (state, mut row) = changed(tx, tenant, person, |state, now| {
				Ok(prepare(state, person, &body, ConnectionState::Active, now)?.id())
			})
			.await?;
			let id = ConnectionId::from(row.id);
			if let Some(value) = &body.credential {
				keep(store, tx, row, value).await?;
			} else if let Some(secret) = &body.secret {
				let stored = named(tx, tenant, secret).await?.ok_or_else(missing)?;
				for host in hosts(&row)? {
					app::workspace_secrets::admit(
						secret,
						&format!("https://{host}/"),
						stored.hosts.as_deref(),
					)?;
				}
				row.settings = json!({ "secret": secret });
				row.put(tx).await?;
			}
			Ok(summary(state.registry.connection(id)?))
		})
		.await?;
	Reply::json(created)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	name: Option<String>,
	destinations: Option<Vec<String>>,
	operations: Option<BTreeSet<String>>,
	workspace_scope: Option<ConnectionWorkspaceScope>,
}

/// Change what a Connection is for. Its key was given for the hosts it has, so other hosts leave it
/// without one until a person gives it again.
async fn update(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	id: ConnectionId,
	patch: Patch,
) -> Result<Reply> {
	let changed = store
		.in_tenant(outside, tenant, async |tx| {
			let (state, _) = changed(tx, tenant, person, |state, now| {
				// Adding it again asks every rule about it that a new one has to follow.
				let mut connection = state
					.registry
					.connections
					.remove(&id)
					.filter(|connection| connection.scope.revoked_at.is_none())
					.ok_or_else(missing)?;
				if let Some(name) = patch.name {
					connection.name = name;
				}
				check_name(state, &connection.name)?;
				if let Some(hosts) = &patch.destinations {
					let hosts = destinations(hosts)?;
					if hosts != connection.scope.destinations {
						connection.scope.destinations = hosts;
						connection.state = ConnectionState::Pending;
					}
				}
				if let Some(operations) = patch.operations {
					connection.scope.operations = operations;
				}
				if let Some(workspaces) = patch.workspace_scope {
					connection.scope.workspace_scope = workspaces;
				}
				connection.updated_at = now;
				state.add_connection(person, connection)?;
				Ok(id)
			})
			.await?;
			Ok(summary(state.registry.connection(id)?))
		})
		.await?;
	// A Workspace that lost it stops what waits for it.
	store.settle_tenant(outside, tenant).await?;
	Reply::json(changed)
}

/// Only a person sends a key. No reply, no Agent and no activity ever has it.
async fn give_key(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	id: ConnectionId,
	req: &Request,
) -> Result<Reply> {
	#[derive(Deserialize)]
	#[serde(deny_unknown_fields)]
	struct Key {
		credential: SecretString,
		destinations: Option<Vec<String>>,
	}
	let key: Key = serde_json::from_slice(&req.body)?;
	let hosts = key.destinations.as_deref().map(destinations).transpose()?;
	let connected = store
		.in_tenant(outside, tenant, async |tx| {
			let (state, row) = changed(tx, tenant, person, |state, now| {
				// A port is not part of a host name, so the hosts are set beside the rule.
				state.connect(person, id, None, now)?;
				if let Some(hosts) = hosts {
					if hosts.is_empty() {
						return Err(Error::Invalid("A Connection needs a destination".into()));
					}
					state
						.registry
						.connections
						.get_mut(&id)
						.ok_or_else(missing)?
						.scope
						.destinations = hosts;
				}
				Ok(id)
			})
			.await?;
			keep(store, tx, row, &key.credential).await?;
			Ok(summary(state.registry.connection(id)?))
		})
		.await?;
	Reply::json(connected)
}

/// What the page of a provider sent the browser back with.
struct Answer<'a> {
	state: &'a str,
	tenant: TenantId,
	id: ConnectionId,
	code: &'a str,
}

impl<'a> Answer<'a> {
	/// A state that Aidash never made belongs to an authorization that nobody began.
	fn of(req: &'a Request) -> Result<Self> {
		let state = req.query.get("state").ok_or(Error::Unauthorized)?;
		let mut parts = state.split('.');
		Ok(Self {
			state,
			tenant: parts
				.next()
				.and_then(|tenant| tenant.parse().ok())
				.ok_or(Error::Unauthorized)?,
			id: parts
				.next()
				.and_then(|id| id.parse().ok())
				.ok_or(Error::Unauthorized)?,
			code: req
				.query
				.get("code")
				.filter(|code| !code.is_empty())
				.ok_or(Error::Unauthorized)?,
		})
	}
}

/// End the sign-in that a browser comes back from: at a model provider, or at an MCP server.
pub(super) async fn callback(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	req: &Request,
) -> Result<()> {
	let Answer { tenant, id, .. } = Answer::of(req)?;
	let consents = store
		.tenant_tx(outside, tenant, async |tx| {
			access(tx, tenant, person, true).await?;
			Ok(consent::waits(&find_connection(tx, tenant, id).await?))
		})
		.await?;
	if consents {
		let exchange = consent::exchange()?;
		return consent::finish(store, outside, person, req, &exchange).await;
	}
	mcp::callback(store, outside, person, req, &McpOAuth::new()?).await
}

fn metadata(row: Resource) -> Result<Metadata> {
	Ok(Metadata {
		id: row.secret_id.ok_or_else(missing)?,
		tenant_id: row.tenant_id.into(),
		name: row.name.ok_or_else(missing)?,
		hosts: row.hosts.ok_or_else(missing)?,
		fingerprint: row.fingerprint.ok_or_else(missing)?,
		last4: row.last4.ok_or_else(missing)?,
		created_at: row.created_at,
		updated_at: row.updated_at,
		revision: row.revision,
	})
}

async fn manage_secret(
	store: &Store,
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	name: &str,
	req: &Request,
) -> Result<Reply> {
	#[derive(Deserialize)]
	#[serde(deny_unknown_fields)]
	struct Change {
		expected_revision: i64,
		value: Option<SecretString>,
		hosts: Option<Vec<String>>,
	}
	let input: Change = serde_json::from_slice(&req.body)?;
	let stored = named(tx, tenant, name).await?;
	if stored.as_ref().map_or(0, |r| r.revision) != input.expected_revision {
		return Err(Error::Conflict("Secret revision changed".into()));
	}
	if req.method == "DELETE" {
		purge(tx, tenant, &stored.ok_or_else(missing)?.resource).await?;
		return Ok(Reply::empty(StatusCode::NO_CONTENT));
	}
	let mut row = stored.unwrap_or_else(|| {
		let id = Uuid::now_v7();
		let mut row = resource(tenant, format!("aidash-store/workspace-secrets/{id}"));
		row.secret_id = Some(id);
		row.name = Some(name.into());
		row
	});
	// Rebinding a write-only secret without the original value would allow
	// a later administrator to retrieve a former one's credential.
	let value = input.value.ok_or_else(|| {
		Error::Invalid(
			"Supply the value when setting a Workspace Secret or changing its hosts".into(),
		)
	})?;
	let hosts = secrets::normalize_hosts(&input.hosts.or(row.hosts.take()).unwrap_or_default())?;
	let payload = bound(&hosts, &value)?;
	row.hosts = Some(hosts);
	row.fingerprint = Some(store.identity.fingerprint(tenant, &value)?);
	let clear = value.expose_secret();
	row.last4 = Some(if clear.len() <= 4 {
		"****".into()
	} else {
		clear[clear.len() - 4..].into()
	});
	Reply::json(metadata(write(store, tx, row, &payload).await?)?)
}

/// The Tenant routes of Connections, named Secrets and the ChatGPT plan.
pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if actor.run.is_some() || actor.script.is_some() {
		return Err(denied());
	}
	let mut reply = route(store, outside, actor.person, tenant, path, req).await?;
	reply
		.headers
		.insert("cache-control", HeaderValue::from_static("no-store"));
	Ok(reply)
}

async fn route(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let method = req.method.as_str();
	let reads = (method, path) == ("GET", &["connections"][..]);
	if let Some(broker) = &store.connection_broker
		&& matches!(path, ["connections" | "secrets", ..])
		&& !reads
	{
		let administers = async |tx: &mut AtomicTransaction| access(tx, tenant, person, true).await;
		if method == "GET" {
			store.tenant_tx(outside, tenant, administers).await?;
		} else {
			store.in_tenant(outside, tenant, administers).await?;
		}
		let reply = broker.manage(outside, person, tenant, path, req).await?;
		if method != "GET" {
			store.settle_tenant(outside, tenant).await?;
		}
		return Ok(reply);
	}
	match (method, path) {
		("DELETE", ["connections", id]) => {
			mcp::disconnect(store, outside, tenant, person, id.parse()?).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		("PATCH", ["connections", id]) => {
			let patch = serde_json::from_slice(&req.body)?;
			update(store, outside, tenant, person, id.parse()?, patch).await
		}
		("POST", ["connections", id, "secret"]) => {
			give_key(store, outside, tenant, person, id.parse()?, req).await
		}
		("POST", ["connections"]) => {
			let body: New = serde_json::from_slice(&req.body)?;
			if body.credential.is_some() || body.secret.is_some() {
				create(store, outside, tenant, person, body).await
			} else if app::registry::inference_host(body.provider.trim()).is_some() {
				consent::begin(store, outside, tenant, person, &body, req).await
			} else {
				mcp::begin(
					store,
					outside,
					tenant,
					person,
					&body,
					req,
					&McpOAuth::new()?,
				)
				.await
			}
		}
		("GET", ["connections"]) => Ok(store
			.tenant_tx(outside, tenant, async |tx| {
				access(tx, tenant, person, false).await?;
				Reply::json(
					Connection::rows(tx, tenant.get())
						.await?
						.into_iter()
						.filter(|row| row.revoked_at.is_none())
						.map(|row| Ok(summary(&crate::store::registry::connection(row)?)))
						.collect::<Result<Vec<_>>>()?,
				)
			})
			.await?),
		("GET", ["secrets"]) => Ok(store
			.tenant_tx(outside, tenant, async |tx| {
				access(tx, tenant, person, true).await?;
				Reply::json(
					Resource::rows(tx, tenant.get())
						.await?
						.into_iter()
						.filter(|r| r.secret_id.is_some() && r.retired_at.is_none())
						.map(metadata)
						.collect::<Result<Vec<_>>>()?,
				)
			})
			.await?),
		(_, ["plan-connections", "chatgpt"]) => {
			plan::handle(store, outside, tenant, person, req).await
		}
		_ => Ok(store
			.in_tenant(outside, tenant, async |tx| {
				access(tx, tenant, person, true).await?;
				match (method, path) {
					("PUT" | "DELETE", ["secrets", name]) => {
						manage_secret(store, tx, tenant, name, req).await
					}
					_ => Err(Error::NotFound("Connection route".into())),
				}
			})
			.await?),
	}
}
