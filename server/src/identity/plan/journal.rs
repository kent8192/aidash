//! Rotations keep prior versions until the application reconciles the exact
//! intent. A retired resource remains a tombstone while the plan references it.
use super::super::*;
use crate::models::{CredentialStoreResources as Resource, CredentialStoreVersions as Version};
use app::Result as PortResult;
use app::{
	provider_access::KeyMaterialReader,
	provider_credentials::{self, Store as Journal},
};

pub(super) async fn find(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	resource: &str,
) -> Result<Option<Resource>> {
	Ok(Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_resource().eq(resource))
		.all_with_executor(tx)
		.await?
		.pop())
}

async fn versions(
	tx: &mut AtomicTransaction,
	ws: WorkspaceId,
	resource: &str,
) -> Result<Vec<Version>> {
	Ok(Version::objects()
		.filter(Version::field_workspace_id().eq(ws.get()))
		.filter(Version::field_resource().eq(resource))
		.all_with_executor(tx)
		.await?)
}

async fn reserve(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	resource: String,
) -> PortResult<()> {
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			crate::lock_workspace(tx, ws).await?;
			if let Some(row) = find(tx, ws, &resource).await? {
				if row.retired_at.is_some() {
					return Err(provider_credentials::retired().into());
				}
			} else {
				secret_resource(ws, resource).add(tx).await?;
			}
			Ok(())
		})
		.await
		.map_err(Into::into)
}

async fn retire(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	resource: &str,
	empty: bool,
) -> PortResult<()> {
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let Some(mut row) = find(tx, ws, resource).await? else {
				return Ok(());
			};
			let rows = versions(tx, ws, resource).await?;
			if empty && !rows.is_empty() {
				return Err(provider_credentials::not_empty().into());
			}
			for version in rows {
				version.remove(tx).await?;
			}
			row.retired_at.get_or_insert(now);
			row.pinned_version = None;
			row.put(tx).await
		})
		.await
		.map_err(Into::into)
}

async fn end_version(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	version: &str,
	delete: bool,
) -> PortResult<()> {
	let (key, n) = version
		.rsplit_once("/versions/")
		.ok_or_else(provider_credentials::retired)?;
	let number: i64 = n.parse().map_err(|_| provider_credentials::retired())?;
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			if let Some(mut row) = versions(tx, ws, key)
				.await?
				.into_iter()
				.find(|r| r.version == number)
			{
				if delete {
					row.remove(tx).await?;
				} else {
					row.state = "disabled".into();
					row.disabled_at.get_or_insert(now);
					row.put(tx).await?;
				}
			}
			Ok(())
		})
		.await
		.map_err(Into::into)
}

/// Kept private so a caller cannot use the generic reader to retrieve a
/// Workspace Secret without performing a destination check.
#[derive(Clone)]
pub(super) struct Vault(pub Store);

#[async_trait]
impl Journal for Vault {
	fn resource(&self, id: Uuid) -> String {
		format!("aidash-store/provider-credentials/{id}")
	}
	async fn create(&self, outside: &mut OutsideTx, ws: WorkspaceId, id: Uuid) -> PortResult<()> {
		reserve(&self.0, outside, ws, self.resource(id)).await
	}
	async fn create_plan(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, ws, self.plan_resource(id)).await
	}
	async fn create_connection(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, ws, self.connection_resource(id)).await
	}
	async fn create_oauth_client(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, ws, self.oauth_client_resource(id)).await
	}
	fn supports_oauth_client_secrets(&self) -> bool {
		true
	}
	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		resource: &str,
		key: &SecretString,
	) -> PortResult<String> {
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let mut row = find(tx, ws, resource)
					.await?
					.filter(|r| r.retired_at.is_none())
					.ok_or_else(provider_credentials::retired)?;
				let version = row.next_version;
				let sealed = seal(&self.0, ws, resource, version, key)?;
				row.next_version = version
					.checked_add(1)
					.ok_or_else(|| Error::Conflict("No more versions".into()))?;
				row.updated_at = now;
				row.put(tx).await?;
				sealed.add(tx).await?;
				Ok(format!("{resource}/versions/{version}"))
			})
			.await
			.map_err(Into::into)
	}
	async fn versions(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		resource: &str,
	) -> PortResult<Vec<String>> {
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let mut rows = versions(tx, ws, resource).await?;
				rows.sort_by_key(|v| v.version);
				Ok(rows
					.into_iter()
					.map(|v| format!("{resource}/versions/{}", v.version))
					.collect())
			})
			.await
			.map_err(Into::into)
	}
	async fn disable(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		version: &str,
	) -> PortResult<()> {
		end_version(&self.0, outside, ws, version, false).await
	}
	async fn destroy(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		version: &str,
	) -> PortResult<()> {
		end_version(&self.0, outside, ws, version, true).await
	}
	async fn delete(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		resource: &str,
	) -> PortResult<()> {
		retire(&self.0, outside, ws, resource, false).await
	}
	async fn delete_emptied(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		resource: &str,
	) -> PortResult<()> {
		retire(&self.0, outside, ws, resource, true).await
	}
}

#[async_trait]
impl KeyMaterialReader for Vault {
	async fn read(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		resource: &str,
		version: &str,
	) -> PortResult<SecretString> {
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				read_secret(&self.0, tx, ws, resource, Some(version))
					.await
					.map_err(|err| match err {
						Error::NotFound(_) => {
							Error::Invalid("Plan Connection version unavailable".into())
						}
						other => other,
					})
			})
			.await
			.map_err(Into::into)
	}
	async fn read_isolated(
		&self,
		ws: WorkspaceId,
		resource: &str,
		version: &str,
	) -> PortResult<SecretString> {
		let (vault, resource, version) = (self.clone(), resource.to_owned(), version.to_owned());
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { vault.read(outside, ws, &resource, &version).await })
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	}
}
