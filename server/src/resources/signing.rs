//! The Duty pin is the publication fence. Staged rotations keep the previous
//! version available until the application wins its compare-and-swap.
use super::*;
use crate::{
	database::{provider_io::try_isolated_root, scope::DatabaseScope},
	identity,
	models::{CredentialStoreResources as Resource, CredentialStoreVersions as Version, Duties},
};
use aidash_application::{self as app, duties::ManagedWebhookSecrets};
use aidash_domain::ids::DutyId;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reinhardt::db::orm::Model;
use secrecy::{ExposeSecret, SecretString};

pub(super) struct Keys(pub Store);

pub(super) fn generate() -> Result<SecretString> {
	let mut bytes = zeroize::Zeroizing::new([0; 32]);
	getrandom::fill(bytes.as_mut())
		.map_err(|_| Error::Unavailable("Webhook signing key unavailable".into()))?;
	let secret = SecretString::from(URL_SAFE_NO_PAD.encode(bytes.as_slice()));
	Ok(secret)
}

fn number(version: &str) -> Result<i64> {
	if !aidash_capability::connection::version_valid(version) {
		return Err(Error::Invalid("Invalid webhook key version".into()));
	}
	Ok(version.parse().expect("validated version"))
}

async fn duty(tx: &mut Tx, ws: WorkspaceId, id: DutyId) -> Result<Duties> {
	Duties::objects()
		.filter(Duties::field_workspace_id().eq(ws.get()))
		.filter(Duties::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.filter(|d| d.trigger_kind == "webhook")
		.ok_or_else(|| Error::NotFound("Webhook".into()))
}

async fn resource(tx: &mut Tx, ws: WorkspaceId, key: &str) -> Result<Option<Resource>> {
	Ok(Resource::objects()
		.filter(Resource::field_workspace_id().eq(ws.get()))
		.filter(Resource::field_resource().eq(key))
		.all_with_executor(tx)
		.await?
		.pop())
}

async fn versions(tx: &mut Tx, ws: WorkspaceId, key: &str) -> Result<Vec<Version>> {
	Ok(Version::objects()
		.filter(Version::field_workspace_id().eq(ws.get()))
		.filter(Version::field_resource().eq(key))
		.all_with_executor(tx)
		.await?)
}

impl Keys {
	/// The first key and the exact reviewed definition are in one transaction.
	pub(super) async fn issue(
		&self,
		tx: &mut Tx,
		state: &mut WorkspaceState,
		id: DutyId,
	) -> Result<SecretString> {
		let ws = state.workspace.id;
		let key = self.resource(id);
		let row = resource(tx, ws, &key)
			.await?
			.unwrap_or_else(|| identity::secret_resource(ws, key));
		let version = row.next_version;
		let secret = generate()?;
		identity::write_secret(&self.0, tx, row, &secret).await?;
		state
			.duties
			.webhook_versions
			.insert(id, version.to_string());
		Ok(secret)
	}

	async fn end(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
		version: &str,
		destroy: bool,
	) -> app::Result<()> {
		let n = number(version)?;
		let key = self.resource(id);
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let mut d = duty(tx, ws, id).await?;
				if d.webhook_secret_version.as_deref() == Some(version) {
					if destroy {
						return Err(Error::Conflict("Webhook version is still active".into()));
					}
					d.webhook_secret_version = None;
					d.put(tx).await?;
				}
				if let Some(mut row) = versions(tx, ws, &key)
					.await?
					.into_iter()
					.find(|row| row.version == n)
				{
					if destroy {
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
}

#[async_trait]
impl ManagedWebhookSecrets for Keys {
	fn resource(&self, id: DutyId) -> String {
		format!("aidash-store/webhooks/{id}")
	}

	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
		secret: &SecretString,
	) -> app::Result<String> {
		let key = self.resource(id);
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				duty(tx, ws, id).await?;
				let mut row = resource(tx, ws, &key)
					.await?
					.unwrap_or_else(|| identity::secret_resource(ws, key));
				let n = row.next_version;
				let mut sealed = identity::seal(&self.0, ws, &row.resource, n, secret)?;
				sealed.created_at = now;
				row.next_version = n
					.checked_add(1)
					.ok_or_else(|| Error::Conflict("No more versions".into()))?;
				row.updated_at = now;
				if n == 1 {
					row.created_at = now;
					row.add(tx).await?
				} else {
					row.put(tx).await?
				}
				sealed.add(tx).await?;
				Ok(n.to_string())
			})
			.await
			.map_err(Into::into)
	}

	async fn disable(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
		version: &str,
	) -> app::Result<()> {
		self.end(outside, ws, id, version, false).await
	}

	async fn destroy(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
		version: &str,
	) -> app::Result<()> {
		self.end(outside, ws, id, version, true).await
	}

	async fn retire_older(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
		version: &str,
		_previous: Option<&str>,
	) -> app::Result<()> {
		let n = number(version)?;
		let key = self.resource(id);
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				if duty(tx, ws, id).await?.webhook_secret_version.as_deref() != Some(version) {
					return Ok(());
				}
				let mut row = resource(tx, ws, &key)
					.await?
					.ok_or_else(|| Error::NotFound("Webhook key".into()))?;
				row.pinned_version = Some(format!("{key}/versions/{n}"));
				row.updated_at = now;
				row.revision += 1;
				row.put(tx).await?;
				for older in versions(tx, ws, &key)
					.await?
					.into_iter()
					.filter(|v| v.version < n)
				{
					older.remove(tx).await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}

	async fn verify(
		&self,
		ws: WorkspaceId,
		id: DutyId,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> app::Result<bool> {
		let n = number(version)?;
		let key = self.resource(id);
		let store = self.0.clone();
		let secret = try_isolated_root(move |outside| {
			Box::pin(async move {
				store
					.pool
					.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
						let pin_version = duty(tx, ws, id).await?.webhook_secret_version;
						if pin_version.and_then(|v| v.parse::<i64>().ok()) != Some(n) {
							return Err(Error::NotFound("Webhook key".into()));
						}
						let pin = format!("{key}/versions/{n}");
						identity::read_secret(&store, tx, ws, &key, Some(&pin)).await
					})
					.await
			})
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?;
		match secret {
			Ok(secret) => Ok(aidash_capability::webhook::signature_valid(
				secret.expose_secret(),
				body,
				signature,
			)),
			Err(Error::NotFound(_)) => Ok(false),
			Err(error) => Err(error.into()),
		}
	}

	async fn delete(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		id: DutyId,
	) -> app::Result<()> {
		let key = self.resource(id);
		self.0
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				crate::lock_workspace(tx, ws).await?;
				let mut d = duty(tx, ws, id).await?;
				d.webhook_secret_version = None;
				d.put(tx).await?;
				if let Some(mut row) = resource(tx, ws, &key).await? {
					// Keep the sequence so a later key cannot reuse a retired pin.
					for prior in versions(tx, ws, &key).await? {
						prior.remove(tx).await?;
					}
					row.pinned_version = None;
					row.put(tx).await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
}
