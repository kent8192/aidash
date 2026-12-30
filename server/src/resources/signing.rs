//! The Duty pin is the publication fence. Staged rotations keep the previous
//! version available until the application wins its compare-and-swap.
use super::*;
use crate::{
	database::provider_io::try_isolated_root,
	identity,
	models::{CredentialStoreVersions as Version, Duties},
};
use aidash_application::{
	self as app,
	duties::{DutyWebhook, ManagedWebhookSecrets},
};
use aidash_domain::{TenantId, ids::DutyId};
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

async fn versions(tx: &mut Tx, tenant: TenantId, key: &str) -> Result<Vec<Version>> {
	Ok(Version::objects()
		.filter(Version::field_tenant_id().eq(tenant.get()))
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
		let webhook = DutyWebhook {
			tenant_id: state.tenant.id,
			workspace_id: state.workspace.id,
			duty_id: id,
		};
		let key = self.resource(webhook);
		let row = identity::find_secret(tx, webhook.tenant_id, &key)
			.await?
			.unwrap_or_else(|| identity::secret_resource(webhook.tenant_id, key));
		let secret = generate()?;
		let version = identity::write_secret(&self.0, tx, row, &secret)
			.await?
			.pinned_version
			.ok_or_else(|| Error::Internal("Webhook key was not pinned".into()))?;
		state
			.duties
			.webhook_versions
			.insert(id, version.to_string());
		Ok(secret)
	}

	/// A key that must no longer work is deleted. `active` says whether that may be the one that
	/// the Duty uses, which then has none.
	async fn end(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
		active: bool,
	) -> app::Result<()> {
		let n = number(version)?;
		let key = self.resource(webhook);
		let DutyWebhook {
			tenant_id,
			workspace_id: ws,
			duty_id: id,
		} = webhook;
		Ok(self
			.0
			.workspace_tx(outside, ws, async |tx| {
				crate::lock_workspace(tx, ws).await?;
				let mut d = duty(tx, ws, id).await?;
				if d.webhook_secret_version.as_deref() == Some(version) {
					if !active {
						return Err(Error::Conflict("Webhook version is still active".into()));
					}
					d.webhook_secret_version = None;
					d.put(tx).await?;
				}
				for row in versions(tx, tenant_id, &key).await? {
					if row.version == n {
						row.remove(tx).await?;
					}
				}
				Ok(())
			})
			.await?)
	}
}

#[async_trait]
impl ManagedWebhookSecrets for Keys {
	fn resource(&self, webhook: DutyWebhook) -> String {
		format!("{}webhooks/{}", identity::LOCAL_CREDENTIAL, webhook.duty_id)
	}

	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		secret: &SecretString,
	) -> app::Result<String> {
		let key = self.resource(webhook);
		let DutyWebhook {
			tenant_id,
			workspace_id: ws,
			duty_id: id,
		} = webhook;
		Ok(self
			.0
			.workspace_tx(outside, ws, async |tx| {
				crate::lock_workspace(tx, ws).await?;
				duty(tx, ws, id).await?;
				let mut row = identity::find_secret(tx, tenant_id, &key)
					.await?
					.unwrap_or_else(|| identity::secret_resource(tenant_id, key));
				let version = identity::add_secret_version(&self.0, tx, &mut row, secret).await?;
				Ok(version.to_string())
			})
			.await?)
	}

	async fn disable(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
	) -> app::Result<()> {
		self.end(outside, webhook, version, true).await
	}

	async fn destroy(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
	) -> app::Result<()> {
		self.end(outside, webhook, version, false).await
	}

	async fn retire_older(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
		_previous: Option<&str>,
	) -> app::Result<()> {
		let n = number(version)?;
		let key = self.resource(webhook);
		let DutyWebhook {
			tenant_id,
			workspace_id: ws,
			duty_id: id,
		} = webhook;
		Ok(self
			.0
			.workspace_tx(outside, ws, async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				if duty(tx, ws, id).await?.webhook_secret_version.as_deref() != Some(version) {
					return Ok(());
				}
				let mut row = identity::find_secret(tx, tenant_id, &key)
					.await?
					.ok_or_else(|| Error::NotFound("Webhook key".into()))?;
				row.pinned_version = Some(n);
				row.updated_at = now;
				row.revision += 1;
				row.put(tx).await?;
				for older in versions(tx, tenant_id, &key)
					.await?
					.into_iter()
					.filter(|v| v.version < n)
				{
					older.remove(tx).await?;
				}
				Ok(())
			})
			.await?)
	}

	async fn verify(
		&self,
		webhook: DutyWebhook,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> app::Result<bool> {
		let n = number(version)?;
		let key = self.resource(webhook);
		let DutyWebhook {
			tenant_id,
			workspace_id: ws,
			duty_id: id,
		} = webhook;
		let store = self.0.clone();
		let secret = try_isolated_root(move |outside| {
			Box::pin(async move {
				store
					.workspace_tx(outside, ws, async |tx| {
						let pinned = duty(tx, ws, id).await?.webhook_secret_version;
						if pinned.and_then(|v| v.parse::<i64>().ok()) != Some(n) {
							return Err(Error::NotFound("Webhook key".into()));
						}
						identity::read_secret_version(&store, tx, tenant_id, &key, n).await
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

	async fn delete(&self, outside: &mut OutsideTx, webhook: DutyWebhook) -> app::Result<()> {
		let key = self.resource(webhook);
		let DutyWebhook {
			tenant_id,
			workspace_id: ws,
			duty_id: id,
		} = webhook;
		Ok(self
			.0
			.workspace_tx(outside, ws, async |tx| {
				crate::lock_workspace(tx, ws).await?;
				let mut d = duty(tx, ws, id).await?;
				d.webhook_secret_version = None;
				d.put(tx).await?;
				if let Some(mut row) = identity::find_secret(tx, tenant_id, &key).await? {
					// Keep the sequence so a later key cannot reuse a retired pin.
					row.pinned_version = None;
					row.put(tx).await?;
					for prior in versions(tx, tenant_id, &key).await? {
						prior.remove(tx).await?;
					}
				}
				Ok(())
			})
			.await?)
	}
}
