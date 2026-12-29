// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Only the Owner's browser flow writes a provider Connection. A worker can
//! recheck a Run and read the single Connection assigned to the model. It
//! has no authority to enumerate, bind or change credentials or run cleanup.
use aidash_application::{
	Error, Result,
	ports::WorkspaceRepository,
	provider_credentials::{Claim, ClaimOutcome, Repository},
	task_group::{CleanupOwner, try_spawn_independent},
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, WorkspaceId,
	provider_credentials::{Binding, KeyOrigin, Provider, ProviderCredential, State},
	workspace_secrets::endpoint_host,
};
use aidash_server::{
	Store,
	database::{self, scope::DatabaseScope},
	lock_workspace,
	models::WorkspaceConnections,
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use uuid::Uuid;

pub(super) struct Worker(pub Store);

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

fn projection(row: WorkspaceConnections) -> Result<ProviderCredential> {
	let provider = Provider::credential(&row.kind)?;
	let host = endpoint_host(provider.base_url())?;
	if row.state != "active"
		|| row.revoked_at.is_some()
		|| row.allowed_destinations != [host]
		|| row.settings["oauth"] == true
	{
		return Err(denied());
	}
	Ok(ProviderCredential {
		id: row.id,
		workspace_id: row.workspace_id.into(),
		provider,
		base_url: provider.base_url().into(),
		secret_resource: row.secret_resource.ok_or_else(denied)?,
		pinned_version: row.pinned_version,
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
impl Repository for Worker {
	async fn check_run(&self, auth: RunAuthority) -> Result<()> {
		let store = self.0.clone();
		query(async move {
			database::run_root(async |outside| {
				store
					.transact(outside, auth.workspace_id, |state, now| {
						state.admit(auth, now)?;
						Ok(())
					})
					.await
			})
			.await
		})
		.await
	}
	async fn get(&self, ws: WorkspaceId, id: Uuid) -> Result<ProviderCredential> {
		let store = self.0.clone();
		query(async move {
			database::run_root(async |outside| {
				let row = store
					.pool
					.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
						let now = lock_workspace(tx, ws).await?;
						WorkspaceConnections::objects()
							.filter(WorkspaceConnections::field_workspace_id().eq(ws.get()))
							.filter(WorkspaceConnections::field_id().eq(id))
							.all_with_executor(tx)
							.await?
							.pop()
							.filter(|row| row.access_expires_at.is_none_or(|end| end > now))
							.ok_or_else(|| aidash_server::Error::from(denied()))
					})
					.await?;
				projection(row)
			})
			.await
		})
		.await
	}
	async fn list(&self, _: WorkspaceId, _: usize, _: usize) -> Result<Vec<ProviderCredential>> {
		Err(denied())
	}
	async fn count(&self, _: WorkspaceId) -> Result<usize> {
		Err(denied())
	}
	async fn bindings(&self, _: WorkspaceId) -> Result<Vec<Binding>> {
		Err(denied())
	}
	async fn acquire_claim(&self, _: WorkspaceId, _: i64) -> Result<ClaimOutcome> {
		Err(denied())
	}
	async fn release_claim(&self, _: WorkspaceId, _: Claim) -> Result<()> {
		Err(denied())
	}
	async fn get_fenced(&self, _: WorkspaceId, _: Claim, _: Uuid) -> Result<ProviderCredential> {
		Err(denied())
	}
	async fn bindings_fenced(&self, _: WorkspaceId, _: Claim) -> Result<Vec<Binding>> {
		Err(denied())
	}
	async fn insert_fenced(
		&self,
		_: WorkspaceId,
		_: Claim,
		_: usize,
		_: &ProviderCredential,
	) -> Result<()> {
		Err(denied())
	}
	async fn save_fenced(
		&self,
		_: WorkspaceId,
		_: Claim,
		_: i64,
		_: &ProviderCredential,
		_: &str,
		_: &str,
	) -> Result<()> {
		Err(denied())
	}
	async fn bind_fenced(
		&self,
		_: WorkspaceId,
		_: Claim,
		_: i64,
		_: &Binding,
		_: &str,
	) -> Result<()> {
		Err(denied())
	}
	async fn reconciliation_candidates(
		&self,
		_: WorkspaceId,
		_: Option<Uuid>,
		_: usize,
	) -> Result<Vec<ProviderCredential>> {
		Err(denied())
	}
}
