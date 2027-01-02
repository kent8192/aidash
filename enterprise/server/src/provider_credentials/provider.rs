// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Only an Administrator's browser flow writes a provider Connection. Whoever calls a model can
//! recheck a Run and read the single Connection assigned to the model. It
//! has no authority to enumerate, bind or change credentials or run cleanup.
use aidash_application::{
	Error, Result,
	ports::WorkspaceRepository,
	provider_credentials::{Claim, ClaimOutcome, Repository},
	task_group::{CleanupOwner, try_spawn_independent},
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TenantId,
	provider_credentials::{Binding, KeyOrigin, Provider, ProviderCredential, State},
	workspace_secrets::endpoint_host,
};
use aidash_server::{
	Store,
	database::{self, scope::DatabaseScope},
	models::{CredentialStoreResources, TenantConnections},
	store::clock,
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use uuid::Uuid;

pub(super) struct Connections(pub Store);

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::NotGranted)
}

// The application lends the caller's token to its exclusive credential
// resolution. A nested query uses its own supervised transaction scope.
async fn query<T: Send + 'static>(
	work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
	try_spawn_independent(CleanupOwner::None, None, database::run_owner(work))
		.map_err(|_| Error::ConnectionStoreUnavailable)?
		.try_join()
		.await
		.map_err(|_| Error::ConnectionStoreUnavailable)?
		.into_fresh()
		.map_err(|_| denied())?
}

fn projection(
	row: TenantConnections,
	stored: CredentialStoreResources,
) -> Result<ProviderCredential> {
	let provider = Provider::credential(&row.provider)?;
	let host = endpoint_host(provider.base_url())?;
	if row.state != "active"
		|| row.revoked_at.is_some()
		|| row.destinations != serde_json::json!([host])
		|| row.settings["oauth"] == true
	{
		return Err(denied());
	}
	Ok(ProviderCredential {
		id: row.id,
		tenant_id: row.tenant_id.into(),
		provider,
		base_url: provider.base_url().into(),
		pinned_version: stored
			.pinned_version
			.filter(|_| stored.retired_at.is_none())
			.map(|version| format!("{}/versions/{version}", stored.resource)),
		secret_resource: stored.resource,
		fingerprint: row.settings["fingerprint"]
			.as_str()
			.ok_or_else(denied)?
			.into(),
		last4: row.settings["last4"].as_str().ok_or_else(denied)?.into(),
		key_digest: row.settings["key_digest"].as_str().map(str::to_owned),
		key_origin: KeyOrigin::Authorization,
		state: State::Active,
		created_at: row.created_at,
		rotated_at: None,
		revoked_at: None,
		revision: row.revision,
	})
}

#[async_trait]
impl Repository for Connections {
	async fn check_run(&self, auth: RunAuthority) -> Result<()> {
		let store = self.0.clone();
		query(async move {
			database::run_root(async |outside| {
				WorkspaceRepository::read_workspace(
					&store,
					outside,
					auth.workspace_id,
					|state, now| state.admit(auth, now).map(drop),
				)
				.await
			})
			.await
		})
		.await
	}
	async fn get(&self, tenant: TenantId, id: Uuid) -> Result<ProviderCredential> {
		let store = self.0.clone();
		query(async move {
			database::run_root(async |outside| {
				let (row, stored) = store
					.pool
					.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
						// A key that is replaced between the two rows gives its new version with the
						// old fingerprint, which only labels it. A revoked one has no version left.
						let now = clock(tx).await?;
						let row = TenantConnections::objects()
							.filter(TenantConnections::field_tenant_id().eq(tenant.get()))
							.filter(TenantConnections::field_id().eq(id))
							.all_with_executor(tx)
							.await?
							.pop()
							.filter(|row| row.access_expires_at.is_none_or(|end| end > now))
							.ok_or_else(|| aidash_server::Error::from(denied()))?;
						let resource = row
							.credential_resource
							.clone()
							.ok_or_else(|| aidash_server::Error::from(denied()))?;
						let stored = CredentialStoreResources::objects()
							.filter(CredentialStoreResources::field_tenant_id().eq(tenant.get()))
							.filter(CredentialStoreResources::field_resource().eq(resource))
							.all_with_executor(tx)
							.await?
							.pop()
							.ok_or_else(|| aidash_server::Error::from(denied()))?;
						Ok((row, stored))
					})
					.await?;
				projection(row, stored)
			})
			.await
		})
		.await
	}
	async fn list(&self, _: TenantId, _: usize, _: usize) -> Result<Vec<ProviderCredential>> {
		Err(denied())
	}
	async fn count(&self, _: TenantId) -> Result<usize> {
		Err(denied())
	}
	async fn bindings(&self, _: TenantId) -> Result<Vec<Binding>> {
		Err(denied())
	}
	async fn acquire_claim(&self, _: TenantId, _: i64) -> Result<ClaimOutcome> {
		Err(denied())
	}
	async fn release_claim(&self, _: TenantId, _: Claim) -> Result<()> {
		Err(denied())
	}
	async fn get_fenced(&self, _: TenantId, _: Claim, _: Uuid) -> Result<ProviderCredential> {
		Err(denied())
	}
	async fn bindings_fenced(&self, _: TenantId, _: Claim) -> Result<Vec<Binding>> {
		Err(denied())
	}
	async fn insert_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: usize,
		_: &ProviderCredential,
	) -> Result<()> {
		Err(denied())
	}
	async fn save_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: i64,
		_: &ProviderCredential,
		_: &str,
		_: &str,
	) -> Result<()> {
		Err(denied())
	}
	async fn bind_fenced(&self, _: TenantId, _: Claim, _: i64, _: &Binding, _: &str) -> Result<()> {
		Err(denied())
	}
	async fn reconciliation_candidates(
		&self,
		_: TenantId,
		_: Option<Uuid>,
		_: usize,
	) -> Result<Vec<ProviderCredential>> {
		Err(denied())
	}
}
