// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Cloud Tenant connections own metadata and version pins only. Each write
//! checks the Administrator again after remote I/O, under the same Tenant lock.
mod cleanup;
mod oauth;
mod route;
mod secrets;

use aidash_application::{
	self as app, OutsideTx,
	oauth_connections::ConnectionCalls,
	ports::TenantRepository,
	provider_credentials::Store as SecretStore,
	registry::TenantConnection,
	workspace_secrets::{SecretCall, SecretCallGrant, SecretCalls, SecretRoute},
};
use aidash_domain::{
	ConnectionScope, ConnectionWorkspaceScope, ForbiddenReason, TenantId,
	ids::{ConnectionId, IdentityId},
	provider_credentials::Provider,
	tenant::TenantRole,
	workspace_secrets as domain,
};
use aidash_server::{
	Error, Result, Store,
	database::scope::DatabaseScope,
	http::{Reply, Request},
	identity::{ConnectionBroker, connection_destination},
	lock_tenant,
	models::{
		CredentialStoreResources as Resource, TenantConnections as Connection, TenantMembers,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::StatusCode;
use reinhardt::db::orm::{AtomicTransaction as Tx, Model};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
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

/// An Owner or Administrator manages what the Tenant shares (ADR 0289).
async fn administrator(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> Result<()> {
	lock_tenant(tx, tenant).await?;
	administers(tx, tenant, person).await
}

/// [`administrator`] without the Tenant's lock, for whoever only looks.
async fn administers(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> Result<()> {
	member(tx, tenant, person)
		.await?
		.administrates()
		.then_some(())
		.ok_or_else(denied)
}

async fn member(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> Result<TenantRole> {
	let member = TenantMembers::rows(tx, tenant.get())
		.await?
		.into_iter()
		.find(|member| member.identity_id == person.get())
		.ok_or_else(denied)?;
	Ok(member.role.parse()?)
}

/// Only an Owner deletes a Tenant.
async fn owner(tx: &mut Tx, tenant: TenantId, person: IdentityId) -> Result<()> {
	lock_tenant(tx, tenant).await?;
	match member(tx, tenant, person).await? {
		TenantRole::Owner => Ok(()),
		TenantRole::Administrator | TenantRole::Member => Err(denied()),
	}
}

async fn connection(tx: &mut Tx, tenant: TenantId, id: ConnectionId) -> Result<Connection> {
	Connection::objects()
		.filter(Connection::field_tenant_id().eq(tenant.get()))
		.filter(Connection::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(missing)
}

fn hosts(row: &Connection) -> Result<BTreeSet<String>> {
	Ok(serde_json::from_value(row.destinations.clone())?)
}

pub(super) fn workspaces(row: &Connection) -> app::Result<ConnectionWorkspaceScope> {
	Ok(serde_json::from_value(row.workspace_scope.clone())?)
}

fn summary(row: &Connection) -> Value {
	json!({"id":row.id,"name":row.name,"provider":row.provider,"account":row.account,
		"destinations":row.destinations,"operations":row.operations,
		"workspace_scope":row.workspace_scope,"state":row.state,"created_at":row.created_at})
}

/// The Connection as the shared rules see it.
fn domain_connection(row: &Connection) -> Result<TenantConnection> {
	Ok(TenantConnection {
		scope: ConnectionScope {
			connection_id: row.id.into(),
			tenant_id: row.tenant_id.into(),
			workspace_scope: workspaces(row)?,
			destinations: hosts(row)?,
			operations: serde_json::from_value(row.operations.clone())?,
			revoked_at: row.revoked_at,
		},
		name: row.name.clone(),
		provider: row.provider.clone(),
		account: row.account.clone(),
		state: serde_json::from_value(json!(row.state))?,
		created_by: row.created_by.map(Into::into),
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

/// The number of a version that the store names by its whole resource.
fn number(pin: &str, resource: &str) -> Result<i64> {
	pin.strip_prefix(resource)
		.and_then(|v| v.strip_prefix("/versions/"))
		.filter(|n| aidash_capability::connection::version_valid(n))
		.and_then(|n| n.parse().ok())
		.ok_or_else(missing)
}

fn pinned(stored: &Resource) -> Result<i64> {
	stored
		.pinned_version
		.filter(|_| stored.retired_at.is_none())
		.ok_or_else(missing)
}

fn pin_name(resource: &str, version: i64) -> String {
	format!("{resource}/versions/{version}")
}

fn check_name(name: &str) -> Result<()> {
	if name.is_empty()
		|| name.len() > 80
		|| name.contains(['/', '?', '#'])
		|| name.chars().any(char::is_whitespace)
	{
		return Err(Error::Invalid("Invalid Connection".into()));
	}
	Ok(())
}

/// A destination may name a port, and another port is another destination.
fn normalize(hosts: &[String]) -> Result<BTreeSet<String>> {
	hosts
		.iter()
		.map(|host| connection_destination(host))
		.collect()
}

fn provider_needs_authorization() -> Error {
	Error::Invalid(
		"Provider credentials require provider authorization at the catalog endpoint".into(),
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
	name: String,
	provider: String,
	account: Option<String>,
	destinations: Vec<String>,
	operations: BTreeSet<String>,
	/// Absent means that of the draft it takes over, and every Workspace without one.
	workspace_scope: Option<ConnectionWorkspaceScope>,
	credential: Option<SecretString>,
	secret: Option<String>,
}

impl New {
	fn prepare(&self, tenant: TenantId, person: IdentityId) -> Result<Connection> {
		check_name(&self.name)?;
		if self.provider.trim().is_empty() || self.credential.is_some() && self.secret.is_some() {
			return Err(Error::Invalid("Invalid Connection".into()));
		}
		let destinations = normalize(&self.destinations)?;
		if let Some(provider) = Provider::authorized(&self.provider) {
			let endpoint = domain::endpoint_host(provider.require_credential()?.base_url())?;
			if self.credential.is_some()
				|| self.secret.is_some()
				|| destinations != BTreeSet::from([endpoint])
			{
				return Err(provider_needs_authorization());
			}
		}
		let now = Utc::now();
		Ok(Connection {
			id: Uuid::now_v7(),
			tenant_id: tenant.get(),
			name: self.name.clone(),
			provider: self.provider.clone(),
			account: self.account.clone(),
			destinations: json!(destinations),
			operations: json!(self.operations),
			workspace_scope: json!(self.workspace_scope.clone().unwrap_or_default()),
			credential_resource: None,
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
			created_by: Some(person.get()),
			created_at: now,
			updated_at: now,
			revoked_at: None,
		})
	}
}

/// Absent means unchanged. The credential has a route of its own.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	name: Option<String>,
	destinations: Option<Vec<String>>,
	operations: Option<BTreeSet<String>>,
	workspace_scope: Option<ConnectionWorkspaceScope>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenSecret {
	credential: SecretString,
	destinations: Option<Vec<String>>,
}

/// A Connection that the Tenant Configurator wrote down waits for its credential under this row.
fn is_draft(row: &Connection) -> bool {
	row.state == "pending" && row.credential_resource.is_none() && row.settings == json!({})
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

	/// Ask the shared rules whether `row` may be stored: who administers the Tenant, and that it
	/// has every Workspace the Connection names. This stores nothing; the write that follows
	/// checks the person again.
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		row: &Connection,
	) -> Result<()> {
		let candidate = domain_connection(row)?;
		TenantRepository::read_tenant(
			&self.store,
			outside,
			row.tenant_id.into(),
			move |state, _| {
				let mut trial = state.clone();
				trial.registry.connections.remove(&candidate.id());
				trial.add_connection(person, candidate)
			},
		)
		.await?;
		Ok(())
	}

	/// Store a new Connection, or take over the draft of the same name and service. A draft that
	/// changed since it was read, such as to fewer Workspaces, is not overwritten.
	async fn insert(&self, tx: &mut Tx, row: &Connection) -> Result<()> {
		let drafted = Connection::rows(tx, row.tenant_id)
			.await?
			.into_iter()
			.find(|saved| saved.id == row.id);
		match drafted {
			Some(saved) if is_draft(&saved) && row.revision == saved.revision + 1 => {
				row.put(tx).await
			}
			Some(_) => Err(conflict()),
			None => row.add(tx).await,
		}
	}

	async fn begin(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		req: &Request,
	) -> Result<Reply> {
		let body: New = serde_json::from_slice(&req.body)?;
		let mut row = body.prepare(tenant, person)?;
		let scope = DatabaseScope::Tenant(tenant.get());
		let draft = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administers(tx, tenant, person).await?;
				Ok(Connection::rows(tx, tenant.get())
					.await?
					.into_iter()
					.find(|saved| {
						saved.name == row.name && saved.provider == row.provider && is_draft(saved)
					}))
			})
			.await?;
		if let Some(draft) = draft {
			row.id = draft.id;
			row.revision = draft.revision + 1;
			row.created_at = draft.created_at;
			if body.workspace_scope.is_none() {
				row.workspace_scope = draft.workspace_scope;
			}
		}
		self.admit(outside, person, &row).await?;
		if let Some(name) = &body.secret {
			self.calls()?;
			self.store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					administrator(tx, tenant, person).await?;
					let secret = secrets::named(tx, tenant, name)
						.await?
						.ok_or_else(missing)?;
					for host in &hosts(&row)? {
						app::workspace_secrets::admit(
							name,
							&format!("https://{host}/"),
							secret.hosts.as_deref(),
						)?;
					}
					row.settings =
						json!({"secret":name,"secret_id":secret.secret_id.ok_or_else(missing)?});
					row.state = "active".into();
					self.insert(tx, &row).await
				})
				.await?;
			return Reply::json(summary(&row));
		}
		if let Some(value) = body.credential {
			self.store_inline(outside, person, &mut row, None, &value)
				.await?;
			return Reply::json(summary(&row));
		}
		self.authorize(outside, person, row, req).await
	}

	async fn current(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		id: ConnectionId,
	) -> Result<Connection> {
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				administers(tx, tenant, person).await?;
				let row = connection(tx, tenant, id).await?;
				if row.revoked_at.is_some() {
					return Err(Error::Conflict("the Connection was revoked".into()));
				}
				Ok(row)
			})
			.await
	}

	async fn change(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		id: ConnectionId,
		req: &Request,
	) -> Result<Reply> {
		let patch: Patch = serde_json::from_slice(&req.body)?;
		let mut row = self.current(outside, person, tenant, id).await?;
		let revision = row.revision;
		if let Some(name) = patch.name {
			check_name(&name)?;
			row.name = name;
		}
		if let Some(destinations) = patch.destinations {
			let destinations = normalize(&destinations)?;
			// The hosts decide who gets the credential, so they change only with it.
			if destinations != hosts(&row)? && !is_draft(&row) {
				return Err(Error::Conflict(
					"Give the credential again to change where it goes".into(),
				));
			}
			row.destinations = json!(destinations);
		}
		if let Some(operations) = patch.operations {
			row.operations = json!(operations);
		}
		if let Some(workspaces) = patch.workspace_scope {
			row.workspace_scope = json!(workspaces);
		}
		self.admit(outside, person, &row).await?;
		row.updated_at = Utc::now();
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				administrator(tx, tenant, person).await?;
				let current = connection(tx, tenant, id).await?;
				// A refresh in flight compares the revision, so none is overwritten here.
				if current.revision != revision
					|| current.revoked_at.is_some()
					|| current.refresh_state == "dispatched"
				{
					return Err(conflict());
				}
				row.revision += 1;
				row.refresh_state = current.refresh_state;
				row.refresh_generation = current.refresh_generation;
				row.put(tx).await
			})
			.await?;
		Reply::json(summary(&row))
	}

	async fn give_secret(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		id: ConnectionId,
		req: &Request,
	) -> Result<Reply> {
		let given: GivenSecret = serde_json::from_slice(&req.body)?;
		let mut row = self.current(outside, person, tenant, id).await?;
		if Provider::authorized(&row.provider).is_some() {
			return Err(provider_needs_authorization());
		}
		let inline = self.manager.secret_resource(row.id);
		if !is_draft(&row) && row.credential_resource.as_ref() != Some(&inline) {
			return Err(Error::Conflict(
				"This Connection takes its credential from a sign-in or a named secret".into(),
			));
		}
		if let Some(destinations) = &given.destinations {
			row.destinations = json!(normalize(destinations)?);
		}
		self.admit(outside, person, &row).await?;
		let revision = row.revision;
		self.store_inline(outside, person, &mut row, Some(revision), &given.credential)
			.await?;
		Reply::json(summary(&row))
	}
}

#[async_trait]
impl ConnectionBroker for Managed {
	async fn manage(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		path: &[&str],
		req: &Request,
	) -> Result<Reply> {
		match (req.method.as_str(), path) {
			("POST", ["connections"]) => self.begin(outside, person, tenant, req).await,
			("DELETE", ["connections", id]) => {
				if let Some(error) = self
					.disconnect(outside, tenant, person, id.parse()?)
					.await?
				{
					return Err(error);
				}
				Ok(Reply::empty(StatusCode::NO_CONTENT))
			}
			("PATCH", ["connections", id]) => {
				self.change(outside, person, tenant, id.parse()?, req).await
			}
			("POST", ["connections", id, "secret"]) => {
				self.give_secret(outside, person, tenant, id.parse()?, req)
					.await
			}
			("GET", ["connections"]) => {
				self.store
					.pool
					.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
						member(tx, tenant, person).await?;
						Reply::json(
							Connection::rows(tx, tenant.get())
								.await?
								.iter()
								.filter(|row| row.revoked_at.is_none())
								.map(summary)
								.collect::<Vec<_>>(),
						)
					})
					.await
			}
			("GET", ["secrets"]) => self.list_secrets(outside, tenant, person).await,
			("PUT" | "DELETE", ["secrets", name]) => {
				self.change_secret(outside, tenant, person, name, req).await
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
		_: TenantId,
		_: ConnectionId,
		_: &str,
	) -> app::Result<SecretString> {
		Err(app::Error::ConnectionStoreUnavailable)
	}
	async fn forward(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute> {
		self.resolve_route(outside, tenant, id, call).await
	}
	async fn retire(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
	) -> Result<()> {
		let scope = DatabaseScope::Tenant(tenant.get());
		let rows = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, tenant, person).await?;
				Connection::rows(tx, tenant.get()).await
			})
			.await?;
		let mut failure = None;
		for row in rows {
			if let Some(error) = self
				.disconnect(outside, tenant, person, row.id.into())
				.await?
			{
				failure.get_or_insert(error);
			}
		}
		let resources = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				owner(tx, tenant, person).await?;
				let mut resources = Resource::rows(tx, tenant.get()).await?;
				resources.retain(|row| row.secret_id.is_some());
				for row in &mut resources {
					row.retired_at = Some(Utc::now());
					row.put(tx).await?;
				}
				Ok(resources)
			})
			.await?;
		for row in resources {
			self.erase_secret(outside, tenant, person, &row).await?;
		}
		failure.map_or(Ok(()), Err)
	}
}
