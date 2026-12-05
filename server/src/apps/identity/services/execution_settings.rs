//! A Tenant's execution settings (#1009). Every member reads them; writing
//! needs `tenant.update` from a person's browser session, so an Agent's chain
//! never changes them.
use super::tenant_administration::TenantAdministrations;
use crate::apps::identity::{
	models::{AdministrationActor, AdministrationEvent},
	oidc::BrowserOrigin,
	repositories::execution_settings as repository,
	serializers::execution_settings::{TenantExecutionSettings, TenantExecutionSettingsUpdate},
};
use crate::{Result, authorization::identity::Actor};
use aidash_domain::identity::tenancy::TENANT_UPDATE;

impl TenantAdministrations {
	pub(crate) async fn execution_settings(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<TenantExecutionSettingsUpdate>,
	) -> Result<TenantExecutionSettings> {
		let administrator = self.administrator(actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic(&administrator.scope()?, async |tx| {
				if let Some(update) = update {
					administrator.locked_for(tx, TENANT_UPDATE, true).await?;
					let disabled = update
						.disabled_preinstalled_tools
						.map(|ids| {
							crate::bootstrap::validate_disabled_preinstalled_tools(
								self.runtime.store.deployment.as_str(),
								ids,
							)
						})
						.transpose()?;
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					repository::set(
						tx,
						&tenant,
						update.lease_recovery_limit,
						update.archived_thread_retention_days,
						disabled,
						update.expected_revision,
						&by.decision_actor(),
					)
					.await?;
					by.record(
						tx,
						AdministrationEvent {
							action: TENANT_UPDATE,
							identity: None,
							registration: None,
							mapping: None,
							tenant: Some(&tenant),
							subject: None,
							invitation: None,
						},
					)
					.await?;
				}
				let settings = repository::get(tx, &tenant).await?;
				let file = &self.runtime.store.capacity;
				let limits = crate::apps::execution::repositories::capacity_limits::effective(
					tx, &tenant, file,
				)
				.await?;
				Ok(TenantExecutionSettings::from_stored(settings, limits, file))
			})
			.await;
		self.finish(&administrator, result).await
	}
}

impl TenantAdministrations {
	pub(crate) async fn goal_judge_model(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<super::super::serializers::execution_settings::GoalJudgeModel>,
	) -> Result<super::super::serializers::execution_settings::GoalJudgeModel> {
		use super::super::repositories::goal_judge;
		let administrator = self.administrator(actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic(&administrator.scope()?, async |tx| {
				if let Some(update) = update {
					administrator.locked_for(tx, TENANT_UPDATE, true).await?;
					goal_judge::set(tx, &tenant, update.model.as_ref()).await?;
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					by.record(
						tx,
						AdministrationEvent {
							action: TENANT_UPDATE,
							identity: None,
							registration: None,
							mapping: None,
							tenant: Some(&tenant),
							subject: None,
							invitation: None,
						},
					)
					.await?;
				}
				Ok(
					super::super::serializers::execution_settings::GoalJudgeModel {
						model: goal_judge::read(tx, &tenant).await?,
					},
				)
			})
			.await;
		self.finish(&administrator, result).await
	}
}
impl TenantAdministrations {
	pub(crate) async fn conductor_model(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<super::super::serializers::execution_settings::ConductorModel>,
	) -> Result<super::super::serializers::execution_settings::ConductorModel> {
		use super::super::repositories::conductor_model;
		let administrator = self.administrator(actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic(&administrator.scope()?, async |tx| {
				if let Some(update) = update {
					administrator.locked_for(tx, TENANT_UPDATE, true).await?;
					conductor_model::set(tx, &tenant, update.task_model.as_ref()).await?;
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					by.record(
						tx,
						AdministrationEvent {
							action: TENANT_UPDATE,
							identity: None,
							registration: None,
							mapping: None,
							tenant: Some(&tenant),
							subject: None,
							invitation: None,
						},
					)
					.await?;
				}
				Ok(
					super::super::serializers::execution_settings::ConductorModel {
						task_model: conductor_model::read(tx, &tenant).await?,
					},
				)
			})
			.await;
		self.finish(&administrator, result).await
	}
}
