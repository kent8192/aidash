//! Webhook identity and event bytes are checked against one pinned secret.
//! A changed version, requester or Duty state invalidates a delayed check.
use super::*;
use crate::{OutsideTx, ports::WorkspaceRepository};
use aidash_domain::{TenantId, WorkspaceId};
use async_trait::async_trait;
use secrecy::SecretString;

/// Whose signing secret it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DutyWebhook {
	pub tenant_id: TenantId,
	pub workspace_id: WorkspaceId,
	pub duty_id: DutyId,
}

/// A managed Secret Store writes webhook secrets and delegates verification to
/// the Workspace Secret broker. The application never reads the payload back.
#[async_trait]
pub trait ManagedWebhookSecrets: Send + Sync {
	/// The Secret Store resource that holds one trigger's signing secret.
	fn resource(&self, webhook: DutyWebhook) -> String;
	async fn add_version(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		secret: &SecretString,
	) -> Result<String>;
	async fn disable(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
	) -> Result<()>;
	/// Destroys one version for good, whose publication was refused.
	async fn destroy(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
	) -> Result<()>;
	async fn retire_older(
		&self,
		outside: &mut OutsideTx,
		webhook: DutyWebhook,
		version: &str,
		previous: Option<&str>,
	) -> Result<()>;
	async fn verify(
		&self,
		webhook: DutyWebhook,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool>;
	async fn delete(&self, outside: &mut OutsideTx, webhook: DutyWebhook) -> Result<()>;
}

pub struct Webhooks<'a, R> {
	pub repository: &'a R,
	pub secrets: &'a dyn ManagedWebhookSecrets,
}

impl WorkspaceState {
	/// The webhook of a Duty and the version of its secret, for the `administrator` who sets it or
	/// for a call that wants to start the Duty.
	fn webhook(
		&self,
		id: DutyId,
		administrator: Option<IdentityId>,
	) -> Result<(DutyWebhook, Option<String>)> {
		if let Some(person) = administrator {
			self.access(person)?
				.require_administrator(self.workspace.id)?;
		} else {
			self.duty_requester(id)?;
		}
		self.duties
			.duties
			.get(&id)
			.filter(|d| {
				d.workspace_id == self.workspace.id
					&& matches!(d.definition.trigger, Trigger::Webhook {})
			})
			.ok_or_else(|| Error::NotFound("webhook".into()))?;
		let webhook = DutyWebhook {
			tenant_id: self.tenant.id,
			workspace_id: self.workspace.id,
			duty_id: id,
		};
		Ok((webhook, self.duties.webhook_versions.get(&id).cloned()))
	}
}

impl<R: WorkspaceRepository> Webhooks<'_, R> {
	pub async fn rotate(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		id: DutyId,
		administrator: IdentityId,
		secret: &SecretString,
	) -> Result<()> {
		let (webhook, prior) = self
			.repository
			.read_workspace(outside, workspace, |state, _| {
				state.webhook(id, Some(administrator))
			})
			.await?;
		let version = self.secrets.add_version(outside, webhook, secret).await?;
		if !aidash_capability::connection::version_valid(&version) {
			return Err(Error::Invalid("invalid webhook secret version".into()));
		}
		let accepted = self
			.repository
			.transact(outside, workspace, |state, _| {
				if state.webhook(id, Some(administrator))?.1 != prior {
					return Ok(false);
				}
				state.duties.webhook_versions.insert(id, version.clone());
				Ok(true)
			})
			.await?;
		if !accepted {
			self.secrets.destroy(outside, webhook, &version).await?;
			return Err(Error::Conflict("webhook secret changed".into()));
		}
		self.secrets
			.retire_older(outside, webhook, &version, prior.as_deref())
			.await
	}

	pub async fn accept(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		id: DutyId,
		body: &[u8],
		signature: &str,
	) -> Result<Intake> {
		if body.len() > aidash_domain::duties::events::MAX_EVENT_BYTES {
			return Err(Error::Invalid("webhook payload too large".into()));
		}
		let (webhook, version, enabled, requester) = self
			.repository
			.read_workspace(outside, workspace, |state, _| {
				let (webhook, version) = state.webhook(id, None)?;
				let version = version.ok_or(Error::Unauthorized)?;
				let duty = &state.duties.duties[&id];
				Ok((
					webhook,
					version,
					duty.enabled_at,
					duty.requester_identity_id,
				))
			})
			.await?;
		outside.require_disposed("verify Duty webhook")?;
		outside.assert_current_task("verify Duty webhook");
		if !self
			.secrets
			.verify(webhook, &version, body, Some(signature))
			.await?
		{
			return Err(Error::Unauthorized);
		}
		// The signature covers both the idempotency key and the payload.
		let input: EventInput = serde_json::from_slice(body)?;
		self.repository
			.transact(outside, workspace, move |state, now| {
				if state.webhook(id, None)?.1 != Some(version) {
					return Err(Error::Unauthorized);
				}
				let duty = &state.duties.duties[&id];
				if duty.enabled_at != enabled || duty.requester_identity_id != requester {
					return Err(Error::Unauthorized);
				}
				state.record_event(id, input, None, now)
			})
			.await
	}
}
