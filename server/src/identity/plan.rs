//! The desktop listener and browser paste use the same, one-use PKCE attempt.
//! Reserve, inspect and consume it under the Workspace lock. Only then may an
//! exchange contact the provider. No adapter lock survives an HTTP request.
use super::*;
use crate::models::Workspaces;
use aidash_domain::{
	Workspace,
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
	workspace: &Workspace,
	owner: IdentityId,
) -> Result<()> {
	let scope = Scope::of(workspace, owner).map_err(|_| connections::denied())?;
	Box::pin(service(store)?.retire(outside, &scope, &owner.to_string())).await?;
	Ok(())
}

/// Bind the Run to one durable registration. Reconnection preserves its id and
/// verified account. A disconnect followed by a new grant cannot redirect the
/// same Run, including after a worker restart.
pub(crate) async fn plan_access(
	store: &Store,
	outside: &mut OutsideTx,
	authority: aidash_domain::RunAuthority,
) -> app::Result<app::provider_access::PlanAccess> {
	use app::{ports::WorkspaceRepository, provider_access::PlanAccess};
	let ws = authority.workspace_id;
	let workspace: Workspace = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let row = Workspaces::rows(tx, ws.get())
				.await?
				.pop()
				.ok_or_else(connections::denied)?;
			Ok(serde_json::from_value(serde_json::to_value(row)?)?)
		})
		.await?;
	let scope = Scope::of(&workspace, workspace.owner_identity_id).map_err(app::Error::Plan)?;
	let absent = || app::Error::Plan(domain::Failure::NotConnected);
	let row = store
		.read_snapshot(outside, &scope)
		.await?
		.row
		.ok_or_else(absent)?;
	let pin = row.pin();
	row.require_usable(scope, Utc::now())
		.map_err(app::Error::Plan)?;
	store
		.transact(outside, ws, |state, now| {
			state.admit(authority, now)?;
			let requester = state.task(authority.task_id)?.task.requester_identity_id;
			if Scope::of(&state.workspace, requester).map_err(app::Error::Plan)? != scope {
				return Err(absent());
			}
			let context = state
				.task_mut(authority.task_id)?
				.contexts
				.entry(authority.run_id)
				.or_insert_with(|| json!({}));
			let id = json!(pin.connection);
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
	Ok(PlanAccess {
		service: Arc::new(service(store)?),
		scope,
		pin,
		authority,
	})
}

fn attempt_key(ws: WorkspaceId) -> String {
	format!("aidash-store/plan-attempts/{ws}")
}

/// Keep the next version counter even after consumption. A future
/// authorization uses fresh associated data for this Workspace.
async fn cancel_attempt(tx: &mut AtomicTransaction, ws: WorkspaceId) -> Result<()> {
	let key = attempt_key(ws);
	if let Some(mut row) = journal::find(tx, ws, &key).await?
		&& row.pinned_version.take().is_some()
	{
		crate::models::CredentialStoreVersions::objects()
			.filter(crate::models::CredentialStoreVersions::field_workspace_id().eq(ws.get()))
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
	let ws = scope.workspace_id();
	let owner = scope.owner_identity_id();
	let saved_client = service(store)?.check(outside, &scope).await?;
	let challenge = plans::begin(
		scope,
		&host_id(store, outside).await?,
		port.unwrap_or(domain::PASTE_PORT),
		saved_client.as_deref(),
	)?;
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			connections::access(tx, ws, owner, true).await?;
			let key = attempt_key(ws);
			let row = journal::find(tx, ws, &key)
				.await?
				.unwrap_or_else(|| secret_resource(ws, key));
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
		.await
}

async fn finish(
	store: &Store,
	outside: &mut OutsideTx,
	scope: Scope,
	attempt: Option<Uuid>,
	url: Option<SecretString>,
) -> Result<Reply> {
	let ws = scope.workspace_id();
	let owner = scope.owner_identity_id();
	let consumed = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			connections::access(tx, ws, owner, true).await?;
			let key = attempt_key(ws);
			let row = journal::find(tx, ws, &key)
				.await?
				.filter(|r| r.pinned_version.is_some())
				.ok_or_else(ended)?;
			let secret = read_secret(store, tx, ws, &key, row.pinned_version.as_deref()).await?;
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
			cancel_attempt(tx, ws).await?;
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
	ws: WorkspaceId,
	person: IdentityId,
	req: &Request,
) -> Result<Reply> {
	let workspace = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			connections::access(tx, ws, person, true).await
		})
		.await?;
	let scope = Scope::of(&workspace, person).map_err(|_| connections::denied())?;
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
