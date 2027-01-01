//! The desktop listener and browser paste use the same, one-use PKCE attempt.
//! Reserve, inspect and consume it under the lock of the Personal Tenant. Only then may an
//! exchange contact the provider. No adapter lock survives an HTTP request.
use super::*;
use crate::store::tenants;
use aidash_domain::{
	Tenant,
	plan_connections::{self as domain, Scope},
};
use aidash_integrations::chatgpt::ChatgptAuthorization;
use app::plan_connections::{self as plans, Repository};

mod journal;
mod repository;

pub(super) fn service(store: &Store) -> Result<plans::Service> {
	let vault = Arc::new(journal::Vault(store.clone()));
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.connect_timeout(std::time::Duration::from_secs(5))
		.timeout(std::time::Duration::from_secs(30))
		.build()
		.map_err(|_| Error::Unavailable("ChatGPT client".into()))?;
	Ok(plans::Service {
		repository: Arc::new(store.clone()),
		store: vault.clone(),
		reader: vault,
		authorization: Arc::new(ChatgptAuthorization::new(client)),
	})
}

pub(crate) async fn retire_plan(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: &Tenant,
	owner: IdentityId,
) -> Result<()> {
	let scope = Scope::of(tenant, owner).map_err(|_| connections::denied())?;
	Box::pin(service(store)?.retire(outside, &scope, &owner.to_string())).await?;
	Ok(())
}

/// The connection that a call may use now. The pair of a refresh that was given up can be stored
/// later, and only a recovery finds it, so nobody is asked to reconnect before one was tried.
async fn usable_row(
	store: &Store,
	outside: &mut OutsideTx,
	scope: &Scope,
) -> app::Result<domain::PlanConnection> {
	let absent = || app::Error::Plan(domain::Failure::NotConnected);
	let snapshot = store.read_snapshot(outside, scope).await?;
	let mut row = snapshot.row.ok_or_else(absent)?;
	if row.require_usable(*scope, Utc::now()) == Err(domain::Failure::NeedsReconnection) {
		match Box::pin(service(store)?.status(outside, scope)).await {
			// A version that cannot be read proves nothing.
			Ok(_) | Err(app::Error::Invalid(_)) => {}
			Err(error) => return Err(error),
		}
		let snapshot = store.read_snapshot(outside, scope).await?;
		row = snapshot.row.ok_or_else(absent)?;
	}
	row.require_usable(*scope, Utc::now())
		.map_err(app::Error::Plan)?;
	Ok(row)
}

/// Bind the Run to one durable registration. Reconnection preserves its id and
/// verified account. A disconnect followed by a new grant cannot redirect the
/// same Run, including after a worker restart.
pub(crate) async fn plan_access(
	store: &Store,
	outside: &mut OutsideTx,
	authority: aidash_domain::RunAuthority,
) -> app::Result<app::provider_access::PlanAccess> {
	use app::{
		coordination::WorkspaceState, ports::WorkspaceRepository, provider_access::PlanAccess,
	};
	let ws = authority.workspace_id;
	let tenant = store
		.workspace_tx(outside, ws, async |tx| {
			let id = tenants::workspace_tenant(tx, ws).await?;
			tenants::read_tenant(tx, id).await
		})
		.await?;
	let scope = Scope::of(&tenant, tenant.owner_identity_id)?;
	let absent = || app::Error::Plan(domain::Failure::NotConnected);
	let pin = usable_row(store, outside, &scope).await?.pin();
	let id = json!(pin.connection);
	let admit = |state: &WorkspaceState, now| {
		state.admit(authority, now)?;
		let requester = state.task(authority.task_id)?.task.requester_identity_id;
		if Scope::of(&state.tenant, requester)? != scope {
			return Err(absent());
		}
		Ok(())
	};
	// Only the first turn writes the pin. Every later one finds it, and does not stop the Tenant.
	let is_pinned = store
		.read_workspace(outside, ws, |state, now| {
			admit(state, now)?;
			let Some(context) = state
				.task(authority.task_id)?
				.contexts
				.get(&authority.run_id)
			else {
				return Ok(false);
			};
			match context.as_object().ok_or_else(absent)?.get("personal_plan") {
				None => Ok(false),
				Some(pinned) if *pinned == id => Ok(true),
				Some(_) => Err(absent()),
			}
		})
		.await?;
	if !is_pinned {
		store
			.transact(outside, ws, |state, now| {
				admit(state, now)?;
				let context = state
					.task_mut(authority.task_id)?
					.contexts
					.entry(authority.run_id)
					.or_insert_with(|| json!({}));
				if context
					.as_object_mut()
					.ok_or_else(absent)?
					.entry("personal_plan")
					.or_insert_with(|| id.clone())
					!= &id
				{
					return Err(absent());
				}
				Ok(())
			})
			.await?;
	}
	Ok(PlanAccess {
		service: Arc::new(service(store)?),
		scope,
		pin,
		authority: Some(authority),
	})
}

/// The plan as the Tenant Configurator uses it, for the one person whose Tenant this is.
pub(crate) async fn configurator_plan(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
) -> app::Result<app::provider_access::PlanAccess> {
	let tenant = store
		.tenant_tx(outside, tenant, async |tx| {
			connections::access(tx, tenant, person, true).await
		})
		.await?;
	let scope = Scope::of(&tenant, person)?;
	let pin = usable_row(store, outside, &scope).await?.pin();
	Ok(app::provider_access::PlanAccess {
		service: Arc::new(service(store)?),
		pin,
		scope,
		authority: None,
	})
}

fn attempt_key(tenant: TenantId) -> String {
	format!("{LOCAL_CREDENTIAL}plan-attempts/{tenant}")
}

/// Keep the next version counter even after consumption. A future
/// authorization uses fresh associated data for this Tenant.
async fn cancel_attempt(tx: &mut AtomicTransaction, tenant: TenantId) -> Result<()> {
	let key = attempt_key(tenant);
	if let Some(mut row) = find_secret(tx, tenant, &key).await?
		&& row.pinned_version.take().is_some()
	{
		crate::models::CredentialStoreVersions::objects()
			.filter(crate::models::CredentialStoreVersions::field_tenant_id().eq(tenant.get()))
			.filter(crate::models::CredentialStoreVersions::field_resource().eq(key))
			.delete_with_conn(tx)
			.await?;
		row.put(tx).await?;
	}
	Ok(())
}

#[derive(Deserialize)]
struct Held {
	attempt_id: Uuid,
	expires_at: DateTime<Utc>,
	owner: IdentityId,
	state: SecretString,
	nonce: SecretString,
	verifier: SecretString,
	redirect_uri: String,
	saved_client: Option<String>,
}

fn ended() -> Error {
	Error::Conflict("ChatGPT authorization attempt ended".into())
}

// The first key check has a random nonce, persistent across restarts, replicas
// and rotations. Derive a stable deployment ID without exposing any key bytes.
async fn host_id(store: &Store, outside: &mut OutsideTx) -> Result<String> {
	use app::provider_credentials::KeyCheckRepository;
	use sha2::{Digest, Sha256};
	let initial = store
		.registered(outside)
		.await?
		.into_iter()
		.min_by_key(|r| r.created_at)
		.ok_or(app::Error::ConnectionStoreUnavailable)?;
	let bytes = Sha256::new()
		.chain_update(b"aidash-chatgpt-host/v1")
		.chain_update(initial.check_nonce)
		.chain_update(initial.check_ciphertext)
		.finalize();
	let id = uuid::Builder::from_random_bytes(bytes[..16].try_into().expect("SHA-256 prefix"))
		.into_uuid();
	Ok(domain::host_id(id)?)
}

async fn start(
	store: &Store,
	outside: &mut OutsideTx,
	scope: Scope,
	port: Option<u16>,
) -> Result<Reply> {
	let tenant = scope.tenant_id();
	let owner = scope.owner_identity_id();
	let saved_client = service(store)?.check(outside, &scope).await?;
	let challenge = plans::begin(
		scope,
		&host_id(store, outside).await?,
		port.unwrap_or(domain::PASTE_PORT),
		saved_client.as_deref(),
	)?;
	Ok(store
		.in_tenant(outside, tenant, async |tx| {
			connections::access(tx, tenant, owner, true).await?;
			let key = attempt_key(tenant);
			let row = find_secret(tx, tenant, &key)
				.await?
				.unwrap_or_else(|| secret_resource(tenant, key));
			let attempt_id = Uuid::now_v7();
			let expires_at = Utc::now() + Duration::minutes(plans::LIFETIME_MINUTES);
			let sealed = SecretString::from(
				json!({
					"attempt_id": attempt_id,
					"expires_at": expires_at,
					"owner": owner,
					"state": challenge.state.expose_secret(),
					"nonce": challenge.nonce.expose_secret(),
					"verifier": challenge.verifier.expose_secret(),
					"redirect_uri": challenge.redirect_uri,
					"saved_client": saved_client,
				})
				.to_string(),
			);
			write_secret(store, tx, row, &sealed).await?;
			Reply::json(json!({
				"attempt_id": attempt_id,
				"expires_at": expires_at,
				"authorization_url": challenge.url,
				"redirect_uri": challenge.redirect_uri,
				"listening": false,
			}))
		})
		.await?)
}

async fn finish(
	store: &Store,
	outside: &mut OutsideTx,
	scope: Scope,
	attempt: Option<Uuid>,
	url: Option<SecretString>,
) -> Result<Reply> {
	let tenant = scope.tenant_id();
	let owner = scope.owner_identity_id();
	let consumed = store
		.in_tenant(outside, tenant, async |tx| {
			connections::access(tx, tenant, owner, true).await?;
			let key = attempt_key(tenant);
			find_secret(tx, tenant, &key)
				.await?
				.filter(|r| r.pinned_version.is_some())
				.ok_or_else(ended)?;
			let secret = read_secret(store, tx, tenant, &key).await?;
			let held: Held = serde_json::from_str(secret.expose_secret())?;
			if held.owner != owner
				|| held.expires_at <= Utc::now()
				|| attempt.is_some_and(|id| id != held.attempt_id)
			{
				return Err(ended());
			}
			let Some(url) = url else { return Ok(None) };
			let callback = domain::parse_callback(url.expose_secret(), &held.redirect_uri)?;
			if callback.state != held.state.expose_secret() {
				return Err(ended());
			}
			cancel_attempt(tx, tenant).await?;
			Ok(Some((held, callback)))
		})
		.await?;
	let Some((held, callback)) = consumed else {
		return Reply::json(json!({"completed":null}));
	};
	let pending = plans::Pending {
		scope,
		state: held.state.expose_secret(),
		nonce: held.nonce.expose_secret(),
		verifier: &held.verifier,
		redirect_uri: &held.redirect_uri,
		saved_client: held.saved_client.as_deref(),
	};
	let service = service(store)?;
	let outcome =
		Box::pin(service.complete(outside, &scope, pending, &callback, &owner.to_string())).await?;
	let connection = Box::pin(service.status(outside, &scope)).await?;
	Reply::json(json!({"outcome":outcome,"connection":connection}))
}

#[derive(Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
	Authorize {
		port: Option<u16>,
	},
	Complete {
		attempt_id: Option<Uuid>,
		callback_url: SecretString,
	},
	Receive {
		attempt_id: Uuid,
		receipt: Option<SecretString>,
	},
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	req: &Request,
) -> Result<Reply> {
	let access =
		async |tx: &mut AtomicTransaction| connections::access(tx, tenant, person, true).await;
	let owned = if req.method == "GET" {
		store.tenant_tx(outside, tenant, access).await?
	} else {
		store.in_tenant(outside, tenant, access).await?
	};
	let scope = Scope::of(&owned, person).map_err(|_| connections::denied())?;
	let enabled = !store.identity.keys.is_empty();
	let mut reply = match req.method.as_str() {
		"GET" => {
			let connection = if enabled {
				Box::pin(service(store)?.status(outside, &scope)).await?
			} else {
				None
			};
			Reply::json(json!({
				"enabled": enabled,
				"unavailable": (!enabled).then_some("needs_postgres_secret_store"),
				"connection": connection,
			}))?
		}
		_ if !enabled => return Err(app::Error::ConnectionStoreUnavailable.into()),
		"PUT" => match serde_json::from_slice(&req.body)? {
			Step::Authorize { port } => start(store, outside, scope, port).await?,
			Step::Complete {
				attempt_id,
				callback_url,
			} => finish(store, outside, scope, attempt_id, Some(callback_url)).await?,
			// This server never listens on a user's loopback address.
			Step::Receive {
				attempt_id,
				receipt: None,
			} => finish(store, outside, scope, Some(attempt_id), None).await?,
			Step::Receive {
				receipt: Some(_), ..
			} => return Err(ended()),
		},
		"DELETE" => {
			#[derive(Deserialize)]
			struct Disconnect {
				expected_revision: i64,
			}
			let input: Disconnect = serde_json::from_slice(&req.body)?;
			let result = Box::pin(service(store)?.disconnect(
				outside,
				&scope,
				input.expected_revision,
				&person.to_string(),
			))
			.await?;
			Reply::json(result)?
		}
		_ => return Err(Error::NotFound("Plan Connection route".into())),
	};
	reply
		.headers
		.insert("cache-control", HeaderValue::from_static("no-store"));
	Ok(reply)
}
