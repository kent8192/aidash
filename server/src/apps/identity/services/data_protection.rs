//! Browser-mapped Tenant Administrators manage the policy in their authorization transaction.
use super::tenant_administration::TenantAdministrations;
use crate::apps::identity::{
	models::{AdministrationActor, AdministrationEvent},
	oidc::BrowserOrigin,
	repositories::data_protection as repository,
	serializers::data_protection::{Impact, Settings, Update},
};
use crate::{Error, Result, authorization::identity::Actor};
use aidash_domain::{
	data_protection::DataProtection,
	identity::tenant_administration::{POLICY_READ, POLICY_UPDATE},
};

impl TenantAdministrations {
	pub(crate) async fn data_protection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<Update>,
	) -> Result<Settings> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let floor = self.runtime.store.data_protection_floor;
		if let Some(Update { policy, .. }) = &update {
			policy.validate()?;
			if policy.level < floor.level {
				return Err(Error::Invalid(format!(
					"Data Protection Level {:?} is below the Deployment floor {:?}",
					policy.level, floor.level
				)));
			}
		}
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let (_, (evaluation, decision)) = administrator
					.locked_authorized(
						tx,
						if update.is_some() {
							POLICY_UPDATE
						} else {
							POLICY_READ
						},
						update.is_some(),
					)
					.await?;
				let revision = repository::revision(tx, &tenant).await?;
				let writing = update.is_some();
				if let Some(Update {
					policy,
					expected_revision,
				}) = update
				{
					if expected_revision.is_some_and(|expected| expected != revision) {
						return Err(Error::Conflict("data_protection_revision_changed".into()));
					}
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					repository::save(tx, &tenant, policy, &by.decision_actor()).await?;
					by.record(
						tx,
						AdministrationEvent {
							action: "tenant.data_protection.update",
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
				let policy = repository::stored(tx, &tenant).await?;
				crate::apps::identity::models::AuthorizationDecision::append(
					tx,
					administrator.tenant(),
					&evaluation,
					&decision,
				)
				.await?;
				Ok(Settings {
					revision: revision + u64::from(writing),
					policy,
					effective: policy.with_floor(floor),
					deployment_floor: floor.level,
					deployment_forbids_plan_connections: floor.forbid_plan_connections,
				})
			})
			.await;
		self.finish(&administrator, result).await
	}
	pub(crate) async fn data_protection_impact(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		policy: DataProtection,
	) -> Result<Impact> {
		policy.validate()?;
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let effective = policy.with_floor(self.runtime.store.data_protection_floor);
		// Read outside the transaction: which models OpenRouter's ZDR list can
		// serve at the previewed level (#963). Unknown when it is unavailable.
		let zero_data_retention = if effective.requirement().checks_routes() {
			crate::apps::execution::services::management::OPENROUTER_CATALOG
				.get(
					crate::bootstrap::model_catalog(self.runtime.client.clone()).as_ref(),
					chrono::Utc::now,
				)
				.await
				.map(|snapshot| snapshot.zero_data_retention)
				.unwrap_or_default()
		} else {
			Default::default()
		};
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				administrator.locked_for(tx, POLICY_READ, false).await?;
				repository::impact(
					tx,
					&self.runtime.store,
					&tenant,
					effective,
					&zero_data_retention,
				)
				.await
			})
			.await;
		self.finish(&administrator, result).await
	}
}
