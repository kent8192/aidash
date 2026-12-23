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
/// A serialized Tenant scope protects ownership, uniqueness and revision checks.
#[async_trait]
pub trait Scope: Send {
	async fn clients(&mut self) -> Result<Vec<OAuthClient>>;
	async fn save_client(&mut self, row: &OAuthClient, new: bool) -> Result<()>;
	async fn remove_client(&mut self, id: Uuid) -> Result<()>;
	async fn ceiling(&mut self, resource: &str) -> Result<Option<ScopeCeiling>>;
	async fn save_ceiling(&mut self, row: &ScopeCeiling, new: bool) -> Result<()>;
	async fn remove_ceiling(&mut self, resource: &str) -> Result<()>;
	async fn answer_setting(&mut self, request: Uuid, client: Uuid, subject: &str) -> Result<()>;
}
pub trait Repository: Send + Sync {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		tenant: &'o str,
		work: Box<
			dyn for<'s> FnOnce(&'s mut dyn Scope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>>;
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
		let tenant_owned = tenant.to_owned();
		let expected_revision = input.expected_revision;
		let now = Utc::now();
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
						row.client_id = client_id_check;
						row.updated_at = now;
						row.revision += 1;
						tx.save_client(&row, new).await?;
						if let Some(request) = setting {
							tx.answer_setting(request, row.id, &subject_owned).await?;
						}
						return Ok((row, true));
					}
					if new || row.pinned_version.is_none() {
						tx.save_client(&row, new).await?;
					}
					Ok((row, false))
				})
			})
			.await?;
		let (mut row, committed) = prepared;
		if committed {
			return Ok(row.into());
		}

		let secret = input
			.client_secret
			.expect("uncommitted path always carries a secret");
		let store = self
			.store
			.as_ref()
			.ok_or(Error::OAuthClientSecretsUnavailable)?;
		store.create_oauth_client(tenant, row.id).await?;
		let resource = store.oauth_client_resource(row.id);
		let pin = store
			.add_client_version(
				tenant,
				&resource,
				ClientBinding {
					configured_resource: row
						.provider
						.as_ref()
						.map(|p| canonical_resource(&p.resource))
						.transpose()?,
					issuer: row
						.provider
						.as_ref()
						.map(|p| &p.token_endpoint)
						.unwrap_or(&issuer)
						.clone(),
					client_id: input.client_id.clone(),
					redirect_uri: None,
				},
				&secret,
			)
			.await?;
		let row_id = row.id;
		let client_id_save = input.client_id;
		let subject_save = subject.to_owned();
		let pin_save = pin.clone();
		let resource_save = resource.clone();
		let saved = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					let mut current = tx
						.clients()
						.await?
						.into_iter()
						.find(|candidate| candidate.id == row_id)
						.ok_or_else(|| Error::Conflict("OAuth Client retired".into()))?;
					if current.revision != expected_revision {
						return Err(Error::Conflict("OAuth Client changed".into()));
					}
					current.secret_resource = Some(resource_save);
					current.pinned_version = Some(pin_save);
					current.client_id = client_id_save;
					current.updated_at = now;
					current.revision += 1;
					tx.save_client(&current, false).await?;
					if let Some(request) = setting {
						tx.answer_setting(request, current.id, &subject_save)
							.await?;
					}
					Ok(current)
				})
			})
			.await;
		row = match saved {
			Ok(row) => row,
			Err(error) => {
				if let Some(store) = &self.store {
					let _ = store.destroy(tenant, &pin).await;
				}
				return Err(error);
			}
		};
		if self.cleanup_unpinned(outside, &row).await.is_err() {
			tracing::warn!("OAuth Client updated; old secret version cleanup is pending");
		}

		Ok(row.into())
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
		let row = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					tx.clients()
						.await?
						.into_iter()
						.find(|row| row.id == id && row.owner.as_deref() == owner.as_deref())
						.ok_or_else(|| Error::NotFound("OAuth Client".into()))
				})
			})
			.await?;
		self.destroy(&row).await?;
		self.with_tenant_scope(outside, tenant, move |tx| {
			Box::pin(async move { tx.remove_client(id).await })
		})
		.await
	}
	async fn cleanup_unpinned(&self, outside: &mut OutsideTx, saved: &OAuthClient) -> Result<()> {
		// Re-read the current pin under the same mutation lock: another
		// replacement may already have committed since this write finished.
		let saved_id = saved.id;
		let row = self
			.with_tenant_scope(outside, &saved.tenant, move |tx| {
				Box::pin(async move {
					Ok(tx
						.clients()
						.await?
						.into_iter()
						.find(|row| row.id == saved_id))
				})
			})
			.await?;
		if let Some(row) = row
			&& let Some(resource) = &row.secret_resource
		{
			let store = self
				.store
				.as_ref()
				.ok_or(Error::OAuthClientSecretsUnavailable)?;
			for version in store.versions(&row.tenant, resource).await? {
				if Some(&version) != row.pinned_version.as_ref() {
					store.destroy(&row.tenant, &version).await?;
				}
			}
		}
		Ok(())
	}

	async fn destroy(&self, row: &OAuthClient) -> Result<()> {
		if let Some(resource) = &row.secret_resource {
			let store = self
				.store
				.as_ref()
				.ok_or(Error::OAuthClientSecretsUnavailable)?;
			for version in store.versions(&row.tenant, resource).await? {
				store.destroy(&row.tenant, &version).await?;
			}
			store.delete(&row.tenant, resource).await?;
		}
		Ok(())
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
		let rows = self
			.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move {
					Ok(tx
						.clients()
						.await?
						.into_iter()
						.filter(|row| {
							subject.is_none() || row.owner.as_deref() == subject.as_deref()
						})
						.collect::<Vec<_>>())
				})
			})
			.await?;
		for row in rows {
			self.destroy(&row).await?;
			let id = row.id;
			self.with_tenant_scope(outside, tenant, move |tx| {
				Box::pin(async move { tx.remove_client(id).await })
			})
			.await?;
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
