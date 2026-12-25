use super::tenant_administration::TenantAdministrations;
use crate::apps::knowledge::repositories::paid;
use crate::{
	Result,
	apps::identity::{
		models::{AdministrationActor, AdministrationEvent},
		oidc::BrowserOrigin,
		repositories::embedding_settings::{self as repository, Response, Update},
	},
	authorization::identity::Actor,
};
use aidash_domain::identity::tenancy::TENANT_UPDATE;

impl TenantAdministrations {
	pub(crate) async fn embedding_settings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<Update>,
	) -> Result<Response> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				// The decision uses current authority without changing policy.
				// The Tenant row serializes it with admission and activation.
				// An exclusive policy lock would wait for in-flight source reads.
				let (_, (evaluation, decision)) = if update.is_some() {
					administrator
						.locked_settings(tx, TENANT_UPDATE, false)
						.await?
				} else {
					administrator
						.locked_authorized(tx, TENANT_UPDATE, false)
						.await?
				};
				let estimate = if let Some(update) = update {
					let confirmed = update.confirm || update.retry.is_some();
					let estimate = if let Some(answer) = &update.retry {
						repository::decide_retry(
							tx,
							&tenant,
							&administrator.identity.subject,
							&update,
							answer,
						)
						.await?;
						None
					} else {
						repository::change(tx, &tenant, update).await?
					};
					if confirmed {
						AdministrationActor::TenantAdministrator(administrator.clone())
							.record(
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
					estimate
				} else {
					None
				};
				let settings = repository::read(tx, &tenant).await?;
				let retry = if settings.pending.is_some() {
					paid::pending(tx, &tenant, paid::Build::Switch(settings.revision)).await?
				} else {
					None
				};
				crate::apps::identity::models::AuthorizationDecision::append(
					tx,
					administrator.tenant(),
					&evaluation,
					&decision,
				)
				.await?;
				Ok(Response {
					settings,
					retry,
					embeddings: repository::embeddings(tx, &tenant).await?,
					estimate,
				})
			})
			.await;
		self.finish(&administrator, result).await
	}
}
