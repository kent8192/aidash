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
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<TenantExecutionSettingsUpdate>,
	) -> Result<TenantExecutionSettings> {
		let policy = &self.runtime.config.scratch_policy.task_pods;
		let store = &self.runtime.store;
		if matches!(actor, Actor::DeploymentAdministrator) && update.is_none() {
			use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
			let scope =
				TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministratorList);
			return store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					read_execution_settings(
						tx,
						&tenant,
						&store.capacity,
						policy,
						store.deployment.as_str(),
					)
					.await
				})
				.await;
		}
		let home = self.home_for(outside, &actor, &tenant).await?;
		let administrator = home.administrator(outside, actor, origin, &tenant).await?;
		let result = home
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let audit = if let Some(mut update) = update {
					let (_, audit) = administrator
						.locked_settings(tx, TENANT_UPDATE, true)
						.await?;
					if !home.runtime.store.cells.is_directory() {
						crate::database::cells::Cells::require_local_tenant_home(tx, &tenant)
							.await?;
					}
					update.disabled_preinstalled_tools = update
						.disabled_preinstalled_tools
						.map(|ids| {
							crate::bootstrap::validate_disabled_preinstalled_tools(
								home.runtime.store.deployment.as_str(),
								ids,
							)
						})
						.transpose()?;
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					repository::set(tx, &tenant, update, policy, &by.decision_actor()).await?;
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
					Some(audit)
				} else {
					None
				};
				let settings = read_execution_settings(
					tx,
					&tenant,
					&home.runtime.store.capacity,
					policy,
					home.runtime.store.deployment.as_str(),
				)
				.await?;
				if let Some((evaluation, decision)) = audit {
					crate::apps::identity::models::AuthorizationDecision::append(
						tx,
						administrator.tenant(),
						&evaluation,
						&decision,
					)
					.await?;
				}
				Ok(settings)
			})
			.await;
		home.finish(&administrator, result).await
	}
}

async fn read_execution_settings(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	file: &aidash_domain::capacity::DeploymentCapacity,
	policy: &aidash_domain::scratch::execution_pod::PodCapacityPolicy,
	deployment: &str,
) -> Result<TenantExecutionSettings> {
	let settings = repository::get(tx, tenant).await?;
	let limits =
		crate::apps::execution::repositories::capacity_limits::effective(tx, tenant, file).await?;
	let preinstalled_tools = crate::bootstrap::preinstalled_tool_options(deployment)?;
	Ok(TenantExecutionSettings::from_stored(
		settings,
		limits,
		file,
		policy,
		preinstalled_tools,
	))
}

impl TenantAdministrations {
	pub(crate) async fn goal_judge_model(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<super::super::serializers::execution_settings::GoalJudgeModel>,
	) -> Result<super::super::serializers::execution_settings::GoalJudgeModel> {
		use super::super::repositories::goal_judge;
		use super::super::serializers::execution_settings::GoalJudgeModel;
		let (policy_update, investigation_update) = match update {
			Some(update) => {
				let investigation = update.investigation.clone();
				(Some(update.into_policy()?), investigation)
			}
			None => (None, None),
		};
		let home = self.home_for(outside, &actor, &tenant).await?;
		let administrator = home.administrator(outside, actor, origin, &tenant).await?;
		let result = home
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let audit = if let Some(policy) = policy_update {
					let (_, audit) = administrator
						.locked_authorized(tx, TENANT_UPDATE, true)
						.await?;
					if !home.runtime.store.cells.is_directory() {
						crate::database::cells::Cells::require_local_tenant_home(tx, &tenant)
							.await?;
					}
					if let Some(settings) = &investigation_update {
						goal_judge::set_settings(tx, &tenant, settings).await?;
					}
					goal_judge::set(tx, &tenant, &policy).await?;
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
					Some(audit)
				} else {
					None
				};
				let policy = goal_judge::read_policy(tx, &tenant).await?;
				if let Some((evaluation, decision)) = audit {
					crate::apps::identity::models::AuthorizationDecision::append(
						tx,
						administrator.tenant(),
						&evaluation,
						&decision,
					)
					.await?;
				}
				Ok(GoalJudgeModel::from_policy(policy)
					.with_investigation(goal_judge::settings(tx, &tenant).await?))
			})
			.await;
		home.finish(&administrator, result).await
	}
}
impl TenantAdministrations {
	pub(crate) async fn conductor_model(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<super::super::serializers::execution_settings::ConductorModel>,
	) -> Result<super::super::serializers::execution_settings::ConductorModel> {
		use super::super::repositories::conductor_model;
		let home = self.home_for(outside, &actor, &tenant).await?;
		let administrator = home.administrator(outside, actor, origin, &tenant).await?;
		let result = home
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let audit = if let Some(update) = update {
					let (_, audit) = administrator
						.locked_authorized(tx, TENANT_UPDATE, true)
						.await?;
					if !home.runtime.store.cells.is_directory() {
						crate::database::cells::Cells::require_local_tenant_home(tx, &tenant)
							.await?;
					}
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
					Some(audit)
				} else {
					None
				};
				let task_model = conductor_model::read(tx, &tenant).await?;
				if let Some((evaluation, decision)) = audit {
					crate::apps::identity::models::AuthorizationDecision::append(
						tx,
						administrator.tenant(),
						&evaluation,
						&decision,
					)
					.await?;
				}
				Ok(super::super::serializers::execution_settings::ConductorModel { task_model })
			})
			.await;
		home.finish(&administrator, result).await
	}
}
