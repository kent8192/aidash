//! Registered OAuth Clients and per-resource scope ceilings. Client secrets
//! are write-only and live in the Secret Store, never in response metadata.
use crate::{
	Error, OutsideTx, Result,
	outside_tx::Within,
	provider_credentials::{ClientBinding, Store},
	tenant_secrets::Ownership,
};
use aidash_domain::oauth_connections::{OAuthClient, admissible_scopes, canonical_resource};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Validate the transport boundary without changing the issuer's exact identity.
pub fn normalize_issuer(issuer: &str) -> Result<String> {
	canonical_resource(issuer).map_err(|error| Error::Invalid(error.to_string()))?;
	Ok(issuer.to_owned())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionScopeCeiling")]
pub struct ScopeCeiling {
	pub tenant: String,
	pub resource: String,
	pub scopes: Vec<String>,
	pub updated_at: DateTime<Utc>,
	pub revision: i64,
}
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "OAuthClientMetadata")]
pub struct Metadata {
	pub provider: Option<aidash_domain::oauth_connections::OAuthProvider>,
	pub id: Uuid,
	pub tenant: String,
	pub owner: Ownership,
	pub issuer: String,
	pub client_id: String,
	pub has_secret: bool,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	pub revision: i64,
}
impl From<OAuthClient> for Metadata {
	fn from(row: OAuthClient) -> Self {
		Self {
			provider: row.provider,
			id: row.id,
			tenant: row.tenant,
			owner: if row.owner.is_some() {
				Ownership::Me
			} else {
				Ownership::Tenant
			},
			issuer: row.issuer,
			client_id: row.client_id,
			has_secret: row.pinned_version.is_some(),
			created_at: row.created_at,
			updated_at: row.updated_at,
			revision: row.revision,
		}
	}
}
pub struct Put {
	pub provider: Option<aidash_domain::oauth_connections::OAuthProvider>,
	pub owner: Ownership,
	pub issuer: String,
	pub client_id: String,
	pub client_secret: Option<SecretString>,
	pub expected_revision: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStart {
	Started,
	/// Another change holds the client.
	Busy,
	/// The client is being deleted.
	Retiring,
}
impl ChangeStart {
	fn require(self) -> Result<()> {
		match self {
			Self::Started => Ok(()),
			Self::Busy => Err(Error::Conflict(
				"another change of this OAuth Client is in progress".into(),
			)),
			Self::Retiring => Err(Error::Conflict("OAuth Client is being deleted".into())),
		}
	}
}

/// How long a change keeps the client reserved without renewing it. A change
/// that died leaves the client to the next one after this time.
pub const CHANGE_LEASE_SECONDS: i64 = 120;
/// How often, and how many times, a retirement looks for the end of another change.
const RETIRE_POLL: std::time::Duration = std::time::Duration::from_millis(100);
const RETIRE_POLLS: usize = 50;

/// A serialized Tenant scope protects ownership, uniqueness and revision checks.
#[async_trait]
pub trait Scope: Send {
	async fn clients(&mut self) -> Result<Vec<OAuthClient>>;
	async fn save_client(&mut self, row: &OAuthClient, new: bool) -> Result<()>;
	async fn remove_client(&mut self, id: Uuid) -> Result<()>;
	/// Reserves the client and its secret for `change`, so that no other change
	/// touches them while the caller talks to the Secret Store without a
	/// transaction. `retire` also refuses every later change but a retirement,
	/// and unpins the secret.
	async fn begin_change(&mut self, id: Uuid, change: Uuid, retire: bool) -> Result<ChangeStart>;
	/// Renews the reservation; `false` once it lapsed or another change has it.
	async fn extend_change(&mut self, id: Uuid, change: Uuid) -> Result<bool>;
	async fn end_change(&mut self, id: Uuid, change: Uuid) -> Result<()>;
	async fn ceiling(&mut self, resource: &str) -> Result<Option<ScopeCeiling>>;
	async fn save_ceiling(&mut self, row: &ScopeCeiling, new: bool) -> Result<()>;
	async fn remove_ceiling(&mut self, resource: &str) -> Result<()>;
	async fn answer_setting(&mut self, request: Uuid, client: Uuid, subject: &str) -> Result<()>;
}
/// Work that borrows one [`Scope`] and leaves the transaction with its scope.
pub type ScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn Scope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>> + Send + 'o,
>;

pub trait Repository: Send + Sync {
	/// Every scope decides anew whether the caller may do this work, when the
	/// repository was given an authority to check.
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		tenant: &'o str,
		work: ScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}
/// What a new secret version changes on the client once the Store holds it.
struct SecretUpdate {
	change: Uuid,
	expected_revision: i64,
	client_id: String,
	subject: String,
	setting: Option<Uuid>,
	now: DateTime<Utc>,
}
pub struct Service {
	pub repository: Arc<dyn Repository>,
	pub store: Option<Arc<dyn Store>>,
}
fn visible(row: &OAuthClient, subject: &str) -> bool {
	row.owner.is_none() || row.owner.as_deref() == Some(subject)
}
impl Service {
	async fn with_tenant_scope<'o, T: Send + 'static>(
		&'o self,
		outside: &'o mut OutsideTx,
		tenant: &'o str,
		work: impl for<'s> FnOnce(&'s mut dyn Scope) -> BoxFuture<'s, Result<T>> + Send + 'o,
	) -> Result<T> {
		let slot = Arc::new(Mutex::new(None::<T>));
		let slot_for_work = Arc::clone(&slot);
		self.repository
			.with_scope(
				outside,
				tenant,
				Box::new(move |scope, _within| {
					Box::pin(async move {
						let value = work(scope).await?;
						*slot_for_work.lock().expect("oauth clients scope slot") = Some(value);
						Ok(())
					})
				}),
			)
			.await?;
		slot.lock()
			.expect("oauth clients scope slot")
			.take()
			.ok_or_else(|| Error::Internal("oauth clients scope lost its value".into()))
	}

	pub async fn list(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: &str,
	) -> Result<Vec<Metadata>> {
		let rows = self
			.with_tenant_scope(outside, tenant, |tx| Box::pin(tx.clients()))
			.await?;
		Ok(rows
			.into_iter()
			.filter(|row| visible(row, subject))
			.map(Into::into)
			.collect())
	}
	pub async fn get(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: &str,
		id: Uuid,
	) -> Result<OAuthClient> {
		let subject = subject.to_owned();
		let row = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					Ok(tx
						.clients()
						.await?
						.into_iter()
						.find(|row| row.id == id && visible(row, &subject)))
				})
			})
			.await?;
		row.ok_or_else(|| Error::NotFound("OAuth Client".into()))
	}
	pub async fn put(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: &str,
		id: Option<Uuid>,
		input: Put,
	) -> Result<Metadata> {
		self.put_with_setting(outside, tenant, subject, id, input, None)
			.await
	}
	pub async fn put_with_setting(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: &str,
		id: Option<Uuid>,
		input: Put,
		setting: Option<Uuid>,
	) -> Result<Metadata> {
		let issuer = normalize_issuer(&input.issuer)?;
		if input.client_id.is_empty()
			|| input.client_id.len() > 4096
			|| input.client_id.chars().any(char::is_control)
		{
			return Err(Error::Invalid("invalid OAuth client_id".into()));
		}
		if let Some(secret) = &input.client_secret
			&& (secret.expose_secret().is_empty()
				|| secret.expose_secret().len() > 4096
				|| secret.expose_secret().chars().any(char::is_control))
		{
			return Err(Error::Invalid("invalid OAuth client_secret".into()));
		}
		if let Some(provider) = &input.provider {
			provider.validate()?;
		}
		let owner = input.owner.subject(subject).map(str::to_owned);
		let has_secret = input.client_secret.is_some();
		let has_secret_store = self
			.store
			.as_ref()
			.is_some_and(|store| store.supports_oauth_client_secrets());
		let store_ref = self.store.clone();
		let issuer_check = issuer.clone();
		let client_id_check = input.client_id.clone();
		let provider_check = input.provider.clone();
		let subject_owned = subject.to_owned();
		let expected_revision = input.expected_revision;
		let now = Utc::now();
		let change = Uuid::now_v7();
		let tenant_owned = tenant.to_owned();
		let prepared = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					let rows = tx.clients().await?;
					let current = match id {
						Some(id) => Some(
							rows.iter()
								.find(|row| row.id == id && row.owner == owner)
								.ok_or_else(|| Error::NotFound("OAuth Client".into()))?
								.clone(),
						),
						None => rows
							.iter()
							.find(|row| row.owner == owner && row.issuer == issuer_check)
							.cloned(),
					};
					// A registration's issuer also binds its write-only secret and policy
					// scope. Retargeting requires a new registration, never an update.
					if current
						.as_ref()
						.is_some_and(|row| row.issuer != issuer_check)
					{
						return Err(Error::Conflict("oauth_client_issuer_immutable".into()));
					}
					if has_secret && !has_secret_store {
						return Err(Error::OAuthClientSecretsUnavailable);
					}
					if current.as_ref().map_or(0, |row| row.revision) != expected_revision {
						return Err(Error::Conflict("stale OAuth Client revision".into()));
					}
					if rows.iter().any(|row| {
						row.owner == owner
							&& row.issuer == issuer_check
							&& current.as_ref().is_none_or(|current| current.id != row.id)
					}) {
						return Err(Error::Conflict(
							"an OAuth Client for this issuer exists".into(),
						));
					}
					if current.as_ref().is_some_and(|row| {
						row.secret_resource.is_some() && row.pinned_version.is_none()
					}) && !has_secret
					{
						return Err(Error::Conflict(
							"OAuth Client secret write is pending; supply its secret again".into(),
						));
					}
					// The stored secret version is sealed with its client_id; keeping it under a new
					// ID would save a registration whose token exchanges the broker always refuses.
					if current.as_ref().is_some_and(|row| {
						row.secret_resource.is_some() && row.client_id != client_id_check
					}) && !has_secret
					{
						return Err(Error::Conflict(
							"oauth_client_secret_required: changing the client ID requires its secret".into(),
						));
					}
					if let Some(current) = &current
						&& provider_check.is_some()
						&& current.provider != provider_check
					{
						return Err(Error::Conflict(
							"OAuth provider endpoints are immutable. Register a new client to change them.".into(),
						));
					}
					let new = current.is_none();
					let mut row = current.unwrap_or_else(|| OAuthClient {
						provider: provider_check,
						id: Uuid::now_v7(),
						tenant: tenant_owned,
						owner,
						issuer: issuer_check.clone(),
						client_id: client_id_check.clone(),
						secret_resource: None,
						pinned_version: None,
						created_at: now,
						updated_at: now,
						revision: 0,
					});
					// Persist the resource inventory before the external Store write. An
					// interrupted write remains discoverable by retirement and purge.
					if has_secret && row.secret_resource.is_none() {
						row.secret_resource = Some(
							store_ref
								.as_ref()
								.ok_or(Error::OAuthClientSecretsUnavailable)?
								.oauth_client_resource(row.id),
						);
					}
					if !has_secret {
						if !new {
							tx.begin_change(row.id, change, false).await?.require()?;
						}
						row.client_id = client_id_check;
						row.updated_at = now;
						row.revision += 1;
						tx.save_client(&row, new).await?;
						tx.end_change(row.id, change).await?;
						if let Some(request) = setting {
							tx.answer_setting(request, row.id, &subject_owned).await?;
						}
						return Ok((row, true));
					}
					if new || row.pinned_version.is_none() {
						tx.save_client(&row, new).await?;
					}
					tx.begin_change(row.id, change, false).await?.require()?;
					Ok((row, false))
				})
			})
			.await?;
		let (row, committed) = prepared;
		if committed {
			return Ok(row.into());
		}

		let secret = input
			.client_secret
			.expect("uncommitted path always carries a secret");
		let update = SecretUpdate {
			change,
			expected_revision,
			client_id: input.client_id,
			subject: subject.to_owned(),
			setting,
			now,
		};
		let saved = self.pin_secret(outside, &row, update, &secret).await;
		if outside.is_usable() {
			if saved.is_ok() && self.cleanup_unpinned(outside, &row, change).await.is_err() {
				tracing::warn!("OAuth Client updated; old secret version cleanup is pending");
			}
			self.release(outside, &row, change).await;
		}
		saved.map(Into::into)
	}

	/// Writes the secret as a new version and makes it the client's.
	async fn pin_secret(
		&self,
		outside: &mut OutsideTx,
		row: &OAuthClient,
		update: SecretUpdate,
		secret: &SecretString,
	) -> Result<OAuthClient> {
		let store = self
			.store
			.as_ref()
			.ok_or(Error::OAuthClientSecretsUnavailable)?;
		let resource = store.oauth_client_resource(row.id);
		let binding = ClientBinding {
			configured_resource: row
				.provider
				.as_ref()
				.map(|p| canonical_resource(&p.resource))
				.transpose()?,
			issuer: row
				.provider
				.as_ref()
				.map(|p| &p.token_endpoint)
				.unwrap_or(&row.issuer)
				.clone(),
			client_id: update.client_id.clone(),
			redirect_uri: None,
		};
		let pin = outside
			.exclusive(async || {
				store
					.create_oauth_client(outside, &row.tenant, row.id)
					.await?;
				store
					.add_client_version(outside, &row.tenant, &resource, binding, secret)
					.await
			})
			.await?;
		let id = row.id;
		let version = pin.clone();
		let saved = self
			.with_tenant_scope(outside, &row.tenant, move |tx| {
				Box::pin(async move {
					let mut current = tx
						.clients()
						.await?
						.into_iter()
						.find(|candidate| candidate.id == id)
						.ok_or_else(|| Error::Conflict("OAuth Client retired".into()))?;
					if !tx.extend_change(id, update.change).await?
						|| current.revision != update.expected_revision
					{
						return Err(Error::Conflict("OAuth Client changed".into()));
					}
					current.secret_resource = Some(resource);
					current.pinned_version = Some(version);
					current.client_id = update.client_id;
					current.updated_at = update.now;
					current.revision += 1;
					tx.save_client(&current, false).await?;
					if let Some(request) = update.setting {
						tx.answer_setting(request, id, &update.subject).await?;
					}
					Ok(current)
				})
			})
			.await;
		// An unconfirmed commit may have pinned the version: keep it for the next
		// change of this client, which destroys whatever is not pinned.
		if saved.is_err() && outside.is_usable() {
			let _ = outside
				.exclusive(async || store.destroy(&row.tenant, &pin).await)
				.await;
		}
		saved
	}

	/// Ends `change` early. If this fails, the reservation lapses on its own.
	async fn release(&self, outside: &mut OutsideTx, row: &OAuthClient, change: Uuid) {
		let id = row.id;
		let ended = self
			.with_tenant_scope(outside, &row.tenant, move |tx| {
				Box::pin(async move { tx.end_change(id, change).await })
			})
			.await;
		if ended.is_err() {
			tracing::warn!("an OAuth Client stays reserved until its last change lapses");
		}
	}
	/// Ownership was selected by the authenticated management service. A UUID
	/// alone cannot address another person's registration.
	pub async fn delete(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		owner: Option<&str>,
		id: Uuid,
	) -> Result<()> {
		let owner = owner.map(str::to_owned);
		let change = Uuid::now_v7();
		let row = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					let row = tx
						.clients()
						.await?
						.into_iter()
						.find(|row| row.id == id && row.owner.as_deref() == owner.as_deref())
						.ok_or_else(|| Error::NotFound("OAuth Client".into()))?;
					tx.begin_change(id, change, true).await?.require()?;
					Ok(row)
				})
			})
			.await?;
		self.remove(outside, &row, change).await
	}

	/// Destroys every version of a client reserved by `change` but the pinned one.
	async fn cleanup_unpinned(
		&self,
		outside: &mut OutsideTx,
		row: &OAuthClient,
		change: Uuid,
	) -> Result<()> {
		let store = self
			.store
			.as_ref()
			.ok_or(Error::OAuthClientSecretsUnavailable)?;
		let resource = store.oauth_client_resource(row.id);
		let versions = outside
			.exclusive(async || store.versions(&row.tenant, &resource).await)
			.await?;
		// Still reserved after the listing: nobody else added any of these, and
		// the pin read here is the one that stays.
		let id = row.id;
		let pinned = self
			.with_tenant_scope(outside, &row.tenant, move |tx| {
				Box::pin(async move {
					if !tx.extend_change(id, change).await? {
						return Err(Error::Conflict("OAuth Client changed".into()));
					}
					Ok(tx
						.clients()
						.await?
						.into_iter()
						.find(|row| row.id == id)
						.and_then(|row| row.pinned_version))
				})
			})
			.await?;
		outside
			.exclusive(async || {
				for version in versions {
					if Some(&version) != pinned.as_ref() {
						store.destroy(&row.tenant, &version).await?;
					}
				}
				Ok(())
			})
			.await
	}

	/// Removes a client that `change` retires: first every trace of its secret,
	/// then its row, which is what finds the secret again after a failure.
	async fn remove(&self, outside: &mut OutsideTx, row: &OAuthClient, change: Uuid) -> Result<()> {
		let result = self.destroy(outside, row).await;
		if result.is_err() {
			if outside.is_usable() {
				self.release(outside, row, change).await;
			}
			return result;
		}
		let id = row.id;
		self.with_tenant_scope(outside, &row.tenant, move |tx| {
			Box::pin(async move { tx.remove_client(id).await })
		})
		.await
	}

	async fn destroy(&self, outside: &mut OutsideTx, row: &OAuthClient) -> Result<()> {
		let store = match &self.store {
			Some(store) if store.supports_oauth_client_secrets() => store,
			_ if row.secret_resource.is_none() => return Ok(()),
			_ => return Err(Error::OAuthClientSecretsUnavailable),
		};
		// The name is retired also when the row holds no secret: a change whose
		// reservation lapsed may still be writing the first one, and no row
		// would lead to it afterwards.
		let resource = row
			.secret_resource
			.clone()
			.unwrap_or_else(|| store.oauth_client_resource(row.id));
		outside
			.exclusive(async || {
				for version in store.versions(&row.tenant, &resource).await? {
					store.destroy(&row.tenant, &version).await?;
				}
				store.delete(&row.tenant, &resource).await
			})
			.await
	}
	/// Finishes what a change or a retirement of `row` left when it stopped: a
	/// version it wrote and did not pin, or a secret it was deleting. `row` was
	/// read without a reservation, so the client is reserved before anything is
	/// removed, and one that is in use is left to its change. Returns whether
	/// something was cleaned.
	pub async fn settle(
		&self,
		outside: &mut OutsideTx,
		row: &OAuthClient,
		retiring: bool,
	) -> Result<bool> {
		if !retiring {
			let (Some(resource), Some(store)) = (&row.secret_resource, &self.store) else {
				return Ok(false);
			};
			let versions = outside
				.exclusive(async || store.versions(&row.tenant, resource).await)
				.await?;
			if versions
				.iter()
				.all(|version| Some(version) == row.pinned_version.as_ref())
			{
				return Ok(false);
			}
		}
		let (id, change) = (row.id, Uuid::now_v7());
		let current = self
			.with_tenant_scope(outside, &row.tenant, move |tx| {
				Box::pin(async move {
					let row = tx.clients().await?.into_iter().find(|row| row.id == id);
					Ok(match row {
						Some(row)
							if tx.begin_change(id, change, retiring).await?
								== ChangeStart::Started =>
						{
							Some(row)
						}
						_ => None,
					})
				})
			})
			.await?;
		let Some(current) = current else {
			return Ok(false);
		};
		if retiring {
			self.remove(outside, &current, change).await?;
			return Ok(true);
		}
		let cleaned = self.cleanup_unpinned(outside, &current, change).await;
		if outside.is_usable() {
			self.release(outside, &current, change).await;
		}
		cleaned.map(|()| true)
	}
	pub async fn retire_subject(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: &str,
	) -> Result<()> {
		self.retire(outside, tenant, Some(subject)).await
	}
	pub async fn retire_tenant(&self, outside: &mut OutsideTx, tenant: &str) -> Result<()> {
		self.retire(outside, tenant, None).await
	}
	async fn retire(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		subject: Option<&str>,
	) -> Result<()> {
		let subject = subject.map(str::to_owned);
		let ids = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					Ok(tx
						.clients()
						.await?
						.into_iter()
						.filter(|row| {
							subject.is_none() || row.owner.as_deref() == subject.as_deref()
						})
						.map(|row| row.id)
						.collect::<Vec<_>>())
				})
			})
			.await?;
		for id in ids {
			let change = Uuid::now_v7();
			let mut polls = 0;
			let row = loop {
				// Read with the reservation: a change that just ended may have
				// given the client its first secret.
				let started = self
					.with_tenant_scope(outside, tenant, move |tx| {
						Box::pin(async move {
							let Some(row) =
								tx.clients().await?.into_iter().find(|row| row.id == id)
							else {
								return Ok(None);
							};
							Ok(Some((tx.begin_change(id, change, true).await?, row)))
						})
					})
					.await?;
				match started {
					None => break None,
					Some((ChangeStart::Busy, _)) if polls < RETIRE_POLLS => {
						polls += 1;
						tokio::time::sleep(RETIRE_POLL).await;
					}
					Some((start, row)) => {
						start.require()?;
						break Some(row);
					}
				}
			};
			if let Some(row) = row {
				self.remove(outside, &row, change).await?;
			}
		}
		Ok(())
	}
	pub async fn ceiling(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Option<ScopeCeiling>> {
		let resource =
			canonical_resource(resource).map_err(|error| Error::Invalid(error.to_string()))?;
		self.with_tenant_scope(outside, tenant, move |tx| {
			Box::pin(async move { tx.ceiling(&resource).await })
		})
		.await
	}
	pub async fn put_ceiling(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
		scopes: Vec<String>,
		expected: i64,
	) -> Result<ScopeCeiling> {
		let resource =
			canonical_resource(resource).map_err(|error| Error::Invalid(error.to_string()))?;
		let scopes = admissible_scopes(&scopes, None, None, None)
			.map_err(|error| Error::Invalid(error.to_string()))?;
		let tenant_owned = tenant.to_owned();
		self.with_tenant_scope(outside, tenant, move |tx| {
			Box::pin(async move {
				let current = tx.ceiling(&resource).await?;
				if current.as_ref().map_or(0, |row| row.revision) != expected {
					return Err(Error::Conflict("stale scope ceiling revision".into()));
				}
				let row = ScopeCeiling {
					tenant: tenant_owned,
					resource,
					scopes,
					updated_at: Utc::now(),
					revision: expected + 1,
				};
				tx.save_ceiling(&row, current.is_none()).await?;
				Ok(row)
			})
		})
		.await
	}
	pub async fn delete_ceiling(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		let resource =
			canonical_resource(resource).map_err(|error| Error::Invalid(error.to_string()))?;
		self.with_tenant_scope(outside, tenant, move |tx| {
			Box::pin(async move { tx.remove_ceiling(&resource).await })
		})
		.await
	}
}

#[cfg(test)]
mod issuer_tests {
	#[rstest::rstest]
	#[case("https://auth.example/")]
	#[case("https://auth.example/realm/")]
	fn registered_client_preserves_advertised_issuer(#[case] issuer: &str) {
		let stored = super::normalize_issuer(issuer).unwrap();
		assert_eq!(stored, issuer);
	}
}
