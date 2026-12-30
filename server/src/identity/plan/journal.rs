//! Rotations keep prior versions until the application reconciles the exact
//! intent. A retired resource remains a tombstone while the plan references it.
use super::super::*;
use crate::models::CredentialStoreVersions as Version;
use app::Result as PortResult;
use app::{
	provider_access::KeyMaterialReader,
	provider_credentials::{self, Store as Journal},
};

async fn versions(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	resource: &str,
) -> Result<Vec<Version>> {
	Ok(Version::objects()
		.filter(Version::field_tenant_id().eq(tenant.get()))
		.filter(Version::field_resource().eq(resource))
		.all_with_executor(tx)
		.await?)
}

async fn reserve(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	resource: String,
) -> PortResult<()> {
	store
		.in_tenant(outside, tenant, async |tx| {
			if let Some(row) = find_secret(tx, tenant, &resource).await? {
				if row.retired_at.is_some() {
					return Err(provider_credentials::retired().into());
				}
			} else {
				secret_resource(tenant, resource).add(tx).await?;
			}
			Ok(())
		})
		.await
}

async fn retire(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	resource: &str,
	empty: bool,
) -> PortResult<()> {
	store
		.in_tenant(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let Some(mut row) = find_secret(tx, tenant, resource).await? else {
				return Ok(());
			};
			let rows = versions(tx, tenant, resource).await?;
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
}

fn number<'a>(resource: Option<&str>, version: &'a str) -> Option<(&'a str, i64)> {
	let (key, number) = version.rsplit_once("/versions/")?;
	(resource.is_none_or(|resource| resource == key)).then_some((key, number.parse().ok()?))
}

/// What must no longer work is deleted: a version has no other way to end.
async fn end_version(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	version: &str,
) -> PortResult<()> {
	let (key, number) = number(None, version).ok_or_else(provider_credentials::retired)?;
	store
		.in_tenant(outside, tenant, async |tx| {
			if let Some(row) = versions(tx, tenant, key)
				.await?
				.into_iter()
				.find(|row| row.version == number)
			{
				row.remove(tx).await?;
			}
			Ok(())
		})
		.await
}

/// Kept private so a caller cannot use the generic reader to retrieve a
/// named Secret without performing a destination check.
#[derive(Clone)]
pub(super) struct Vault(pub Store);

#[async_trait]
impl Journal for Vault {
	fn resource(&self, id: Uuid) -> String {
		format!("aidash-store/provider-credentials/{id}")
	}
	async fn create(&self, outside: &mut OutsideTx, tenant: TenantId, id: Uuid) -> PortResult<()> {
		reserve(&self.0, outside, tenant, self.resource(id)).await
	}
	async fn create_plan(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, tenant, self.plan_resource(id)).await
	}
	async fn create_connection(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, tenant, self.connection_resource(id)).await
	}
	async fn create_oauth_client(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: Uuid,
	) -> PortResult<()> {
		reserve(&self.0, outside, tenant, self.oauth_client_resource(id)).await
	}
	fn supports_oauth_client_secrets(&self) -> bool {
		true
	}
	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		resource: &str,
		key: &SecretString,
	) -> PortResult<String> {
		self.0
			.in_tenant(outside, tenant, async |tx| {
				let mut row = find_secret(tx, tenant, resource)
					.await?
					.filter(|r| r.retired_at.is_none())
					.ok_or_else(provider_credentials::retired)?;
				let version = add_secret_version(&self.0, tx, &mut row, key).await?;
				Ok(format!("{resource}/versions/{version}"))
			})
			.await
	}
	async fn versions(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		resource: &str,
	) -> PortResult<Vec<String>> {
		self.0
			.in_tenant(outside, tenant, async |tx| {
				let mut rows = versions(tx, tenant, resource).await?;
				rows.sort_by_key(|v| v.version);
				Ok(rows
					.into_iter()
					.map(|v| format!("{resource}/versions/{}", v.version))
					.collect())
			})
			.await
	}
	async fn disable(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		version: &str,
	) -> PortResult<()> {
		end_version(&self.0, outside, tenant, version).await
	}
	async fn destroy(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		version: &str,
	) -> PortResult<()> {
		end_version(&self.0, outside, tenant, version).await
	}
	async fn delete(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		resource: &str,
	) -> PortResult<()> {
		retire(&self.0, outside, tenant, resource, false).await
	}
	async fn delete_emptied(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		resource: &str,
	) -> PortResult<()> {
		retire(&self.0, outside, tenant, resource, true).await
	}
}

#[async_trait]
impl KeyMaterialReader for Vault {
	async fn read(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		resource: &str,
		version: &str,
	) -> PortResult<SecretString> {
		self.0
			.in_tenant(outside, tenant, async |tx| {
				let (_, number) =
					number(Some(resource), version).ok_or_else(provider_credentials::retired)?;
				read_secret_version(&self.0, tx, tenant, resource, number)
					.await
					.map_err(|err| match err {
						Error::NotFound(_) => {
							Error::Invalid("Plan Connection version unavailable".into())
						}
						other => other,
					})
			})
			.await
	}
	async fn read_isolated(
		&self,
		tenant: TenantId,
		resource: &str,
		version: &str,
	) -> PortResult<SecretString> {
		let (vault, resource, version) = (self.clone(), resource.to_owned(), version.to_owned());
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { vault.read(outside, tenant, &resource, &version).await })
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	}
}
