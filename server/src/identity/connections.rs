pub(super) mod mcp;
use super::*;
use crate::models::{
	CredentialStoreResources as Resource, CredentialStoreVersions as Version,
	WorkspaceConnections as Connection, WorkspaceMembers, Workspaces,
};
use aidash_domain::{ConnectionScope, ForbiddenReason, Workspace, workspace_secrets as secrets};
use aidash_integrations::oauth::McpOAuth;
use app::{coordination::WorkspaceState, ports::WorkspaceRepository, workspace_secrets::Metadata};

fn missing() -> Error {
	Error::NotFound(secrets::UNAVAILABLE.into())
}
pub(super) fn denied() -> Error {
	app::Error::ForbiddenBecause(ForbiddenReason::WrongScope).into()
}

pub(super) async fn access(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	person: IdentityId,
	owner: bool,
) -> Result<Workspace> {
	crate::lock_workspace(tx, ws).await?;
	let row = Workspaces::rows(tx, ws.get())
		.await?
		.pop()
		.ok_or_else(denied)?;
	let member = WorkspaceMembers::objects()
		.filter(WorkspaceMembers::field_workspace_id().eq(ws.get()))
		.filter(WorkspaceMembers::field_identity_id().eq(person.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(denied)?;
	if owner && (row.owner_identity_id != person.get() || member.role != "owner") {
		return Err(denied());
	}
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}

fn scope(row: &Connection) -> ConnectionScope {
	ConnectionScope {
		connection_id: row.id.into(),
		workspace_id: row.workspace_id.into(),
		destinations: row.allowed_destinations.iter().cloned().collect(),
		operations: row.allowed_operations.iter().cloned().collect(),
		revoked_at: row.revoked_at,
	}
}

pub(crate) async fn load(tx: &mut AtomicTransaction, state: &mut WorkspaceState) -> Result<()> {
	state.connections = Connection::rows(tx, state.workspace.id.get())
		.await?
		.iter()
		.filter(|c| matches!(c.state.as_str(), "active" | "revoked"))
		.map(scope)
		.collect();
	Ok(())
}

fn new_connection(scope: &ConnectionScope, owner: IdentityId, now: DateTime<Utc>) -> Connection {
	let id = scope.connection_id.get();
	Connection {
		id,
		workspace_id: scope.workspace_id.get(),
		name: id.to_string(),
		kind: "http".into(),
		account: None,
		allowed_destinations: scope.destinations.iter().cloned().collect(),
		allowed_operations: scope.operations.iter().cloned().collect(),
		secret_resource: None,
		pinned_version: None,
		settings: json!({}),
		state: "active".into(),
		revision: 1,
		access_expires_at: None,
		refresh_expires_at: None,
		refresh_state: "idle".into(),
		refresh_generation: 1,
		refresh_owner: None,
		refresh_lease_until: None,
		refresh_base_revision: None,
		refresh_intent_version: None,
		created_by: owner.get(),
		created_at: now,
		updated_at: now,
		revoked_at: None,
	}
}

pub(crate) async fn save(
	tx: &mut AtomicTransaction,
	before: &WorkspaceState,
	state: &WorkspaceState,
) -> Result<()> {
	if state.connections == before.connections {
		return Ok(());
	}
	let ws = state.workspace.id;
	let stored = Connection::rows(tx, ws.get()).await?;
	for connection in &state.connections {
		if connection.workspace_id != ws {
			return Err(denied());
		}
		let Some(previous) = stored
			.iter()
			.find(|r| r.id == connection.connection_id.get())
		else {
			new_connection(connection, state.workspace.owner_identity_id, Utc::now())
				.add(tx)
				.await?;
			continue;
		};
		if scope(previous) == *connection {
			continue;
		}
		let mut row = previous.clone();
		let revoked = connection.revoked_at.ok_or_else(denied)?;
		row.revoked_at = Some(revoked);
		row.updated_at = revoked;
		row.state = "revoked".into();
		row.revision += 1;
		row.pinned_version = None;
		let resource = row.secret_resource.take();
		row.put(tx).await?;
		if let Some(resource) = resource {
			purge(tx, ws, &resource).await?;
		}
	}
	Ok(())
}

pub(super) async fn purge(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	resource: &str,
) -> Result<()> {
	Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_resource().eq(resource))
		.delete_with_conn(tx)
		.await?;
	Ok(())
}

pub(crate) fn resource(ws: WorkspaceId, key: String) -> Resource {
	let now = Utc::now();
	Resource {
		resource: key,
		workspace_id: ws.get(),
		next_version: 1,
		secret_id: None,
		name: None,
		hosts: None,
		fingerprint: None,
		last4: None,
		pinned_version: None,
		revision: 1,
		created_at: now,
		updated_at: now,
		retired_at: None,
	}
}

pub(crate) async fn write(
	store: &Store,
	tx: &mut AtomicTransaction,
	mut row: Resource,
	value: &SecretString,
) -> Result<Resource> {
	let version = row.next_version;
	let ws = row.workspace_id.into();
	let encrypted = seal(store, ws, &row.resource, version, value)?;
	row.next_version = version
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Secret versions exhausted".into()))?;
	row.pinned_version = Some(format!("{}/versions/{version}", row.resource));
	if version == 1 {
		row.add(tx).await?
	} else {
		row.revision += 1;
		row.updated_at = Utc::now();
		row.put(tx).await?;
		Version::objects()
			.filter(Version::field_workspace_id().eq(row.workspace_id))
			.filter(Version::field_resource().eq(&row.resource))
			.delete_with_conn(tx)
			.await?;
	}
	encrypted.add(tx).await?;
	Ok(row)
}

pub(crate) async fn read(
	store: &Store,
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	key: &str,
	pin: Option<&str>,
) -> Result<SecretString> {
	let number = pin
		.and_then(|v| v.strip_prefix(&format!("{key}/versions/")))
		.and_then(|n| n.parse::<i64>().ok())
		.ok_or_else(missing)?;
	let row = Version::objects()
		.filter(Version::field_workspace_id().eq(ws.get()))
		.filter(Version::field_resource().eq(key))
		.filter(Version::field_version().eq(number))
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
	ws: WorkspaceId,
	name: &str,
) -> Result<Option<Resource>> {
	secrets::validate_name(name)?;
	Ok(Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_name().eq(Some(name.to_owned())))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|row| row.retired_at.is_none() && row.secret_id.is_some()))
}

pub(super) async fn resolve(
	store: &Store,
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	name: &str,
	url: &str,
) -> Result<SecretString> {
	let row = named(tx, ws, name).await?.ok_or_else(missing)?;
	let hosts = row.hosts.as_deref().ok_or_else(missing)?;
	if !secrets::permits(hosts, url)? {
		return Err(missing());
	}
	unbind(
		read(store, tx, ws, &row.resource, row.pinned_version.as_deref()).await?,
		hosts,
	)
}

async fn find_connection(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	id: ConnectionId,
) -> Result<Connection> {
	Connection::objects()
		.filter(Connection::field_workspace_id().eq(ws.get()))
		.filter(Connection::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)
}

/// Resolve for an already authorized dispatch. No HTTP response exposes this projection.
pub(crate) async fn credential(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: ConnectionId,
	destination: &str,
) -> app::Result<(String, SecretString)> {
	let result = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let row = find_connection(tx, ws, id).await?;
			if row.revoked_at.is_some()
				|| row.state != "active"
				|| !row
					.allowed_destinations
					.iter()
					.any(|host| host == destination)
			{
				return Err(missing());
			}
			if store.connection_broker.is_some() {
				return Ok(mcp::Resolution::Broker);
			}
			if row.settings["oauth"] == true {
				return mcp::reserve(store, tx, row, now).await;
			}
			if row.access_expires_at.is_some_and(|until| until <= now) {
				return Err(missing());
			}
			let value = if let Some(name) = row.settings.get("secret").and_then(Value::as_str) {
				resolve(store, tx, ws, name, &format!("https://{destination}/")).await?
			} else {
				let key = row.secret_resource.as_deref().ok_or_else(missing)?;
				if key != format!("aidash-store/connections/{id}") {
					return Err(missing());
				}
				unbind(
					read(store, tx, ws, key, row.pinned_version.as_deref()).await?,
					&row.allowed_destinations,
				)?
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

fn summary(row: &Connection) -> Value {
	json!({"id":row.id,"name":row.name,"provider":row.kind,"account":row.account,"destinations":row.allowed_destinations,
        "operations":row.allowed_operations,"state":row.state,"created_at":row.created_at})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
	name: String,
	#[serde(alias = "kind")]
	provider: String,
	account: Option<String>,
	#[serde(alias = "allowed_destinations")]
	destinations: Vec<String>,
	#[serde(alias = "allowed_operations")]
	operations: Vec<String>,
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

fn prepare(ws: &Workspace, body: &New) -> Result<Connection> {
	if body.name.is_empty()
		|| body.name.len() > 80
		|| body.name.contains(['/', '?', '#'])
		|| body.name.chars().any(char::is_whitespace)
		|| body.provider.trim().is_empty()
		|| body.credential.is_some() && body.secret.is_some()
	{
		return Err(Error::Invalid("Invalid Connection".into()));
	}
	let requested = ConnectionScope {
		workspace_id: ws.id,
		connection_id: Uuid::now_v7().into(),
		destinations: body
			.destinations
			.iter()
			.map(|d| destination(d))
			.collect::<Result<_>>()?,
		operations: body.operations.iter().cloned().collect(),
		revoked_at: None,
	};
	WorkspaceState::new(ws.clone()).add_connection(ws.owner_identity_id, requested.clone())?;
	let mut row = new_connection(&requested, ws.owner_identity_id, Utc::now());
	row.name = body.name.clone();
	row.kind = body.provider.clone();
	row.account = body.account.clone();
	Ok(row)
}

async fn create(
	store: &Store,
	tx: &mut AtomicTransaction,
	ws: &Workspace,
	body: New,
) -> Result<Reply> {
	let mut row = prepare(ws, &body)?;
	if let Some(value) = body.credential {
		let sealed = bound(&row.allowed_destinations, &value)?;
		let key = resource(ws.id, format!("aidash-store/connections/{}", row.id));
		let stored = write(store, tx, key, &sealed).await?;
		row.secret_resource = Some(stored.resource);
		row.pinned_version = stored.pinned_version;
	}
	if let Some(secret) = body.secret {
		let stored = named(tx, ws.id, &secret).await?.ok_or_else(missing)?;
		for host in &row.allowed_destinations {
			app::workspace_secrets::admit(
				&secret,
				&format!("https://{host}/"),
				stored.hosts.as_deref(),
			)?;
		}
		row.settings = json!({"secret":secret});
	}
	row.add(tx).await?;
	let mut reply = Reply::json(summary(&row))?;
	reply
		.headers
		.insert("cache-control", HeaderValue::from_static("no-store"));
	Ok(reply)
}

fn metadata(row: Resource) -> Result<Metadata> {
	Ok(Metadata {
		id: row.secret_id.ok_or_else(missing)?,
		workspace_id: row.workspace_id.into(),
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
	ws: WorkspaceId,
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
	let stored = named(tx, ws, name).await?;
	if stored.as_ref().map_or(0, |r| r.revision) != input.expected_revision {
		return Err(Error::Conflict("Secret revision changed".into()));
	}
	if req.method == "DELETE" {
		purge(tx, ws, &stored.ok_or_else(missing)?.resource).await?;
		return Ok(Reply::empty(StatusCode::NO_CONTENT));
	}
	let mut row = stored.unwrap_or_else(|| {
		let id = Uuid::now_v7();
		let mut row = resource(ws, format!("aidash-store/workspace-secrets/{id}"));
		row.secret_id = Some(id);
		row.name = Some(name.into());
		row
	});
	// Rebinding a write-only secret without the original value would allow
	// a later Workspace owner to retrieve a former owner's credential.
	let value = input.value.ok_or_else(|| {
		Error::Invalid(
			"Supply the value when setting a Workspace Secret or changing its hosts".into(),
		)
	})?;
	let hosts = secrets::normalize_hosts(&input.hosts.or(row.hosts.take()).unwrap_or_default())?;
	let payload = bound(&hosts, &value)?;
	row.hosts = Some(hosts);
	row.fingerprint = Some(store.identity.fingerprint(ws, &value)?);
	let clear = value.expose_secret();
	row.last4 = Some(if clear.len() <= 4 {
		"****".into()
	} else {
		clear[clear.len() - 4..].into()
	});
	Reply::json(metadata(write(store, tx, row, &payload).await?)?)
}

pub(crate) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if actor.run.is_some() || actor.script.is_some() {
		return Err(denied());
	}
	let person = actor.person;
	let method = req.method.as_str();
	if let Some(broker) = &store.connection_broker
		&& matches!(path, ["connections" | "secrets", ..])
	{
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				access(
					tx,
					ws,
					person,
					(method, path) != ("GET", &["connections"][..]),
				)
				.await?;
				Ok(())
			})
			.await?;
		let mut reply = broker.manage(outside, person, ws, path, req).await?;
		reply
			.headers
			.insert("cache-control", HeaderValue::from_static("no-store"));
		return Ok(reply);
	}
	if let ("DELETE", ["connections", id]) = (method, path) {
		mcp::disconnect(store, outside, ws, person, id.parse()?).await?;
		return Ok(Reply::empty(StatusCode::NO_CONTENT));
	}
	if method == "POST" && path == ["connections"] {
		let body: New = serde_json::from_slice(&req.body)?;
		if body.credential.is_none() && body.secret.is_none() {
			let row = store
				.pool
				.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
					prepare(&access(tx, ws, person, true).await?, &body)
				})
				.await?;
			return mcp::begin(store, outside, row, req, &McpOAuth::new()?).await;
		}
		return store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let workspace = access(tx, ws, person, true).await?;
				create(store, tx, &workspace, body).await
			})
			.await;
	}
	if path == ["plan-connections", "chatgpt"] {
		return plan::handle(store, outside, ws, person, req).await;
	}
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			access(
				tx,
				ws,
				person,
				(method, path) != ("GET", &["connections"][..]),
			)
			.await?;
			let mut reply = match (method, path) {
				("GET", ["connections"]) => Reply::json(
					Connection::rows(tx, ws.get())
						.await?
						.iter()
						.filter(|c| c.revoked_at.is_none())
						.map(summary)
						.collect::<Vec<_>>(),
				)?,
				("GET", ["secrets"]) => Reply::json(
					Resource::rows(tx, ws.get())
						.await?
						.into_iter()
						.filter(|r| r.secret_id.is_some() && r.retired_at.is_none())
						.map(metadata)
						.collect::<Result<Vec<_>>>()?,
				)?,
				("PUT" | "DELETE", ["secrets", name]) => {
					manage_secret(store, tx, ws, name, req).await?
				}
				_ => return Err(Error::NotFound("Connection route".into())),
			};
			reply
				.headers
				.insert("cache-control", HeaderValue::from_static("no-store"));
			Ok(reply)
		})
		.await
}
