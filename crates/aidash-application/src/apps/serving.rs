//! Serving Version switch, rollback, and withdrawal use cases (#1658 d12, d13, d14).
use crate::{Error, Result};
use aidash_domain::apps::{
	AppSource, ServingVersionDecision, decide_serving_switch, decide_serving_withdrawal,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Persisted metadata for one Tenant App version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppVersionRecord {
	pub version_id: Uuid,
	pub tenant: String,
	pub app_id: String,
	pub source: AppSource,
	pub version: String,
	pub approved: bool,
	pub withdrawn: bool,
}

/// Inputs for switching forward or manually rolling back an app's Serving Version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchServingVersionInput {
	pub tenant: String,
	pub app_id: String,
	pub target_version_id: Uuid,
	pub actor: String,
}

/// Inputs for withdrawing approval of an app version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawVersionInput {
	pub tenant: String,
	pub app_id: String,
	pub version_id: Uuid,
	pub reason: String,
	pub actor: String,
}

/// Lifecycle action recorded in a Serving Version audit event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServingAuditAction {
	Switched,
	RolledBack,
	Withdrawn,
}

/// Audit event emitted whenever a Serving Version changes or is withdrawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServingAuditEvent {
	pub tenant: String,
	pub app_id: String,
	pub action: ServingAuditAction,
	pub actor: String,
	pub at: DateTime<Utc>,
	pub previous_version_id: Option<Uuid>,
	pub decision: ServingVersionDecision,
}

/// Storage and authorization port for Serving Version state.
#[async_trait]
pub trait ServingVersionRepository: Send {
	/// Verify `actor` may approve or withdraw versions of `app_id`.
	async fn require_approver(&self, tenant: &str, app_id: &str, actor: &str) -> Result<()>;

	/// Return the currently serving version, or `None` if unavailable.
	async fn current_serving(&self, tenant: &str, app_id: &str)
	-> Result<Option<AppVersionRecord>>;

	/// Return one stored version of `app_id` in `tenant`.
	async fn get_version(
		&self,
		tenant: &str,
		app_id: &str,
		version_id: Uuid,
	) -> Result<Option<AppVersionRecord>>;

	/// Atomically switch the Serving Version pointer and persist its audit event.
	async fn set_serving(
		&mut self,
		tenant: &str,
		app_id: &str,
		version_id: Option<Uuid>,
		decision: &ServingVersionDecision,
		audit: &ServingAuditEvent,
	) -> Result<()>;

	/// Atomically mark `version_id` withdrawn. When `decision` is `Some(Unavailable)`,
	/// clear the Serving Version pointer with no automatic fallback.
	async fn mark_withdrawn(
		&mut self,
		tenant: &str,
		app_id: &str,
		version_id: Uuid,
		reason: &str,
		decision: Option<&ServingVersionDecision>,
		audit: Option<&ServingAuditEvent>,
	) -> Result<()>;
}

/// Switch or manually roll back a Marketplace app's Serving Version to an approved,
/// non-withdrawn version. Built-in apps follow the Deployment release directly.
pub async fn switch_serving_version(
	repo: &mut dyn ServingVersionRepository,
	input: SwitchServingVersionInput,
	now: DateTime<Utc>,
) -> Result<(ServingVersionDecision, ServingAuditEvent)> {
	if input.actor.trim().is_empty() {
		return Err(Error::Unauthorized);
	}
	repo.require_approver(&input.tenant, &input.app_id, &input.actor)
		.await?;
	let target = repo
		.get_version(&input.tenant, &input.app_id, input.target_version_id)
		.await?
		.ok_or_else(|| Error::NotFound("app version not found".into()))?;
	if target.source == AppSource::Builtin {
		return Err(Error::Invalid(
			"built-in app serving version follows the Deployment release".into(),
		));
	}
	let decision = decide_serving_switch(
		target.version_id,
		&target.version,
		target.approved,
		target.withdrawn,
	)?;
	let current = repo.current_serving(&input.tenant, &input.app_id).await?;
	let action = match current.as_ref() {
		Some(active) => match (
			semver::Version::parse(&target.version),
			semver::Version::parse(&active.version),
		) {
			(Ok(target_ver), Ok(active_ver)) if target_ver < active_ver => {
				ServingAuditAction::RolledBack
			}
			_ => ServingAuditAction::Switched,
		},
		None => ServingAuditAction::Switched,
	};
	let audit = ServingAuditEvent {
		tenant: input.tenant.clone(),
		app_id: input.app_id.clone(),
		action,
		actor: input.actor,
		at: now,
		previous_version_id: current.map(|active| active.version_id),
		decision: decision.clone(),
	};
	repo.set_serving(
		&input.tenant,
		&input.app_id,
		Some(target.version_id),
		&decision,
		&audit,
	)
	.await?;
	Ok((decision, audit))
}

/// Withdraw approval of `input.version_id`.
///
/// If it is the current Serving Version, the app becomes unavailable with a 60 s
/// drain window and never falls back automatically; durable data is untouched.
/// Returns `Ok(None)` when withdrawing a non-serving version.
pub async fn withdraw_version(
	repo: &mut dyn ServingVersionRepository,
	input: WithdrawVersionInput,
	now: DateTime<Utc>,
) -> Result<Option<(ServingVersionDecision, ServingAuditEvent)>> {
	if input.actor.trim().is_empty() {
		return Err(Error::Unauthorized);
	}
	let reason = input.reason.trim();
	if reason.is_empty() {
		return Err(Error::Invalid("withdrawal reason must not be empty".into()));
	}
	repo.require_approver(&input.tenant, &input.app_id, &input.actor)
		.await?;
	let target = repo
		.get_version(&input.tenant, &input.app_id, input.version_id)
		.await?
		.ok_or_else(|| Error::NotFound("app version not found".into()))?;
	let current = repo.current_serving(&input.tenant, &input.app_id).await?;
	let decision = decide_serving_withdrawal(
		current.as_ref().map(|active| active.version_id),
		target.version_id,
		reason,
	);
	if let Some(decision) = decision {
		let audit = ServingAuditEvent {
			tenant: input.tenant.clone(),
			app_id: input.app_id.clone(),
			action: ServingAuditAction::Withdrawn,
			actor: input.actor,
			at: now,
			previous_version_id: Some(target.version_id),
			decision: decision.clone(),
		};
		repo.mark_withdrawn(
			&input.tenant,
			&input.app_id,
			target.version_id,
			reason,
			Some(&decision),
			Some(&audit),
		)
		.await?;
		Ok(Some((decision, audit)))
	} else {
		repo.mark_withdrawn(
			&input.tenant,
			&input.app_id,
			target.version_id,
			reason,
			None,
			None,
		)
		.await?;
		Ok(None)
	}
}
