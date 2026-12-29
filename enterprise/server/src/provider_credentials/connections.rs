// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Cloud Workspace connections own metadata and version pins only. Each write
//! checks the Owner again after remote I/O, under the same Workspace lock.
mod cleanup;
mod oauth;
mod route;
mod secrets;

use aidash_application::{
	self as app, OutsideTx,
	coordination::WorkspaceState,
	oauth_connections::ConnectionCalls,
	provider_credentials::Store as SecretStore,
	workspace_secrets::{SecretCall, SecretCallGrant, SecretCalls, SecretRoute},
};
use aidash_domain::{
	ConnectionScope, ForbiddenReason, Workspace, WorkspaceId,
	ids::{ConnectionId, IdentityId},
	provider_credentials::Provider,
	workspace_secrets as domain,
};
use aidash_server::{
	Error, Result, Store,
	database::scope::DatabaseScope,
	http::{Reply, Request},
	identity::{ConnectionBroker, connection_destination},
	lock_workspace,
	models::{
		CredentialStoreResources as Resource, WorkspaceConnections as Connection, WorkspaceMembers,
		Workspaces,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::StatusCode;
use reinhardt::db::orm::{AtomicTransaction as Tx, Model};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

pub struct Calls {
	pub secrets: Arc<dyn SecretCalls>,
	pub oauth: Arc<dyn ConnectionCalls>,
}

pub struct Managed {
	store: Store,
	manager: Arc<dyn SecretStore>,
	calls: Option<Calls>,
	key: Option<SecretString>,
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}
fn missing() -> Error {
	Error::NotFound(domain::UNAVAILABLE.into())
}
fn conflict() -> Error {
	Error::Conflict("Credential revision changed".into())
}

async fn owner(tx: &mut Tx, ws: WorkspaceId, person: IdentityId) -> Result<Workspace> {
	lock_workspace(tx, ws).await?;
	let row = Workspaces::rows(tx, ws.get())
		.await?
		.pop()
		.filter(|row| row.owner_identity_id == person.get())
		.ok_or_else(denied)?;
	if !WorkspaceMembers::rows(tx, ws.get())
		.await?
		.iter()
		.any(|m| m.identity_id == person.get() && m.role == "owner")
	{
		return Err(denied());
	}
	Ok(serde_json::from_value(serde_json::to_value(row)?)?)
}

async fn connection(tx: &mut Tx, ws: WorkspaceId, id: ConnectionId) -> Result<Connection> {
	Connection::objects()
		.filter(Connection::field_workspace_id().eq(ws.get()))
		.filter(Connection::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)
}

fn summary(row: &Connection) -> Value {
	json!({"id":row.id,"name":row.name,"provider":row.kind,"account":row.account,
		"destinations":row.allowed_destinations,"operations":row.allowed_operations,
		"state":row.state,"created_at":row.created_at})
}

fn version<'a>(pin: Option<&'a str>, resource: &str) -> Result<&'a str> {
	pin.and_then(|v| v.strip_prefix(&format!("{resource}/versions/")))
		.filter(|n| aidash_capability::connection::version_valid(n))
		.ok_or_else(missing)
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

impl New {
	fn prepare(&self, workspace: Workspace) -> Result<Connection> {
		if self.name.is_empty()
			|| self.name.len() > 80
			|| self.name.contains(['/', '?', '#'])
			|| self.name.chars().any(char::is_whitespace)
			|| self.provider.trim().is_empty()
			|| self.credential.is_some() && self.secret.is_some()
		{
			return Err(Error::Invalid("Invalid Connection".into()));
		}
		let scope = ConnectionScope {
			workspace_id: workspace.id,
			connection_id: Uuid::now_v7().into(),
			destinations: self
				.destinations
				.iter()
				.map(|host| connection_destination(host))
				.collect::<Result<_>>()?,
			operations: self.operations.iter().cloned().collect(),
			revoked_at: None,
		};
		let owner = workspace.owner_identity_id;
		WorkspaceState::new(workspace).add_connection(owner, scope.clone())?;
		if let Ok(provider) = Provider::parse(&self.provider) {
			let endpoint = domain::endpoint_host(provider.require_credential()?.base_url())?;
			if self.credential.is_some()
				|| self.secret.is_some()
				|| scope.destinations.len() != 1
				|| !scope.destinations.contains(&endpoint)
			{
				return Err(Error::Invalid(
					"Provider credentials require provider authorization at the catalog endpoint"
						.into(),
				));
			}
		}
		let now = Utc::now();
		Ok(Connection {
			id: scope.connection_id.get(),
			workspace_id: scope.workspace_id.get(),
			name: self.name.clone(),
			kind: self.provider.clone(),
			account: self.account.clone(),
			allowed_destinations: scope.destinations.into_iter().collect(),
			allowed_operations: scope.operations.into_iter().collect(),
			secret_resource: None,
			pinned_version: None,
			settings: json!({}),
			state: "pending".into(),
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
		})
	}
}

impl Managed {
	pub fn new(
		store: &Store,
		manager: Arc<dyn SecretStore>,
		calls: Option<Calls>,
		key: Option<SecretString>,
	) -> Result<Self> {
		if !manager.seals_secret_hosts()
			|| key.as_ref().is_some_and(|v| v.expose_secret().len() < 32)
		{
			return Err(Error::Invalid(
				"Managed credentials require host sealing and a valid fingerprint key".into(),
			));
		}
		Ok(Self {
			store: store.clone(),
			manager,
			calls,
			key,
		})
	}

	fn calls(&self) -> app::Result<&Calls> {
		self.calls
			.as_ref()
			.ok_or(app::Error::ConnectionStoreUnavailable)
	}

	async fn begin(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		ws: WorkspaceId,
		req: &Request,
	) -> Result<Reply> {
		let body: New = serde_json::from_slice(&req.body)?;
		let scope = DatabaseScope::of(ws);
		let mut row =
			self.store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					let mut row = body.prepare(owner(tx, ws, person).await?)?;
					if let Some(name) = &body.secret {
						self.calls()?;
						let secret = secrets::named(tx, ws, name).await?.ok_or_else(missing)?;
						for host in &row.allowed_destinations {
							app::workspace_secrets::admit(
								name,
								&format!("https://{host}/"),
								secret.hosts.as_deref(),
							)?;
						}
						row.settings = json!({"secret":name,"secret_id":secret.secret_id.ok_or_else(missing)?});
						row.state = "active".into();
						row.add(tx).await?;
					}
					Ok(row)
				})
				.await?;
		if body.secret.is_some() {
			return Reply::json(summary(&row));
		}
		if let Some(value) = body.credential {
			self.calls()?;
			self.store_inline(outside, &mut row, &value).await?;
			return Reply::json(summary(&row));
		}
		self.authorize(outside, row, req).await
	}
}

#[async_trait]
impl ConnectionBroker for Managed {
	async fn manage(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		ws: WorkspaceId,
		path: &[&str],
		req: &Request,
	) -> Result<Reply> {
		match (req.method.as_str(), path) {
			("POST", ["connections"]) => self.begin(outside, person, ws, req).await,
			("DELETE", ["connections", id]) => {
				if let Some(error) = self.disconnect(outside, ws, person, id.parse()?).await? {
					return Err(error);
				}
				Ok(Reply::empty(StatusCode::NO_CONTENT))
			}
			("GET", ["connections"]) => {
				self.store
					.pool
					.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
						lock_workspace(tx, ws).await?;
						if !WorkspaceMembers::rows(tx, ws.get())
							.await?
							.iter()
							.any(|m| m.identity_id == person.get())
						{
							return Err(denied());
						}
						Reply::json(
							Connection::rows(tx, ws.get())
								.await?
								.iter()
								.filter(|row| row.revoked_at.is_none())
								.map(summary)
								.collect::<Vec<_>>(),
						)
					})
					.await
			}
			("GET", ["secrets"]) => self.list_secrets(outside, ws, person).await,
			("PUT" | "DELETE", ["secrets", name]) => {
				self.change_secret(outside, ws, person, name, req).await
			}
			_ => Err(Error::NotFound("Connection route".into())),
		}
	}
	async fn callback(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		request: &Request,
	) -> Result<Reply> {
		self.complete(outside, person, request).await
	}
	// Secret Manager credentials cannot be read from an application host.
	async fn credential(
		&self,
		_: &mut OutsideTx,
		_: WorkspaceId,
		_: ConnectionId,
		_: &str,
	) -> app::Result<SecretString> {
		Err(app::Error::ConnectionStoreUnavailable)
	}
	async fn forward(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute> {
		self.resolve_route(outside, ws, id, call).await
	}
	async fn retire(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
	) -> Result<()> {
		let scope = DatabaseScope::of(ws);
		let rows = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				Connection::rows(tx, ws.get()).await
			})
			.await?;
		let mut failure = None;
		for row in rows {
			if let Some(error) = self.disconnect(outside, ws, person, row.id.into()).await? {
				failure.get_or_insert(error);
			}
		}
		let resources = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, ws, person).await?;
				let mut resources = Resource::rows(tx, ws.get()).await?;
				resources.retain(|row| row.secret_id.is_some());
				for row in &mut resources {
					row.retired_at = Some(Utc::now());
					row.put(tx).await?;
				}
				Ok(resources)
			})
			.await?;
		for row in resources {
			self.erase_secret(outside, ws, person, &row).await?;
		}
		failure.map_or(Ok(()), Err)
	}
}
