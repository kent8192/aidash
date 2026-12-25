//! Inference bound to the payer of a currently authorized memory Duty.
use super::AuthorizedDuty;
use crate::{
	Result, apps::identity::repositories::provider_credentials::AdmittedAccess, store::Store,
};
use aidash_application::{
	Error,
	ports::ModelProvider,
	provider_access::{Access, Context, MaintenancePurpose, ProviderAccess, Source},
};
use aidash_domain::{
	data_protection::{DataProtection, Destination},
	memory::enrollment::Payer,
	model::ModelConfig,
	plan_connections::{Disposition, Failure, Pin},
	provider_credentials::Provider,
};
use std::sync::Arc;

/// Constructed only after the job's Duty, enrollment, sources and budget are
/// checked. The provider adapters still reload live credential and policy state.
pub(in crate::apps::knowledge::services) fn provider(
	store: &Store,
	config: ModelConfig,
	duty: &AuthorizedDuty,
) -> Result<Arc<dyn ModelProvider>> {
	let access = DutyAccess {
		tenant: duty.charge.tenant.clone(),
		payer: duty.payer.clone(),
		inner: AdmittedAccess {
			store: store.clone(),
		},
	};
	let context = Context {
		tenant: access.tenant.clone(),
		maintenance: Some(MaintenancePurpose::MemoryRetention),
		..Context::default()
	};
	Ok(aidash_integrations::inference::provider(
		store.provider_clients.clone(),
		config,
		Arc::new(access),
		context,
	)?)
}

struct DutyAccess {
	tenant: String,
	payer: Payer,
	inner: AdmittedAccess,
}

impl DutyAccess {
	fn authorize_context(&self, context: &Context) -> aidash_application::Result<()> {
		if context.tenant != self.tenant
			|| context.run.is_some()
			|| context.observation.is_some()
			|| context.is_decision()
			|| context.maintenance != Some(MaintenancePurpose::MemoryRetention)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(())
	}

	fn plan(
		&self,
	) -> aidash_application::Result<(&aidash_application::plan_connections::Service, Pin)> {
		let Payer::ChatGptPlan {
			connection,
			identity,
		} = self.payer
		else {
			return Err(Error::Internal(
				"memory provider payer is not a plan connection".into(),
			));
		};
		let service = self.inner.store.plan_service().map_err(Failure::from)?;
		Ok((
			service,
			Pin {
				connection,
				identity,
			},
		))
	}

	async fn routed_context(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> aidash_application::Result<Context> {
		self.authorize_context(context)?;
		let mut pinned = context.clone();
		match (&self.payer, source) {
			(Payer::ChatGptPlan { .. }, Source::Plan { provider })
				if provider == Provider::Chatgpt.id()
					&& endpoint == Provider::Chatgpt.base_url() =>
			{
				self.inner
					.data_protection(outside, context)
					.await?
					.permits(Destination::PlanConnection)?;
			}
			(Payer::OpenRouter { credential }, Source::Tenant { provider })
				if provider == Provider::Openrouter.id()
					&& endpoint == Provider::Openrouter.base_url() =>
			{
				pinned.provider_credential_id = Some(*credential);
			}
			(Payer::DeploymentHosted, Source::Keyless)
				if self
					.inner
					.store
					.keyless
					.data_protection_destination(endpoint)?
					== Destination::DeploymentHosted => {}
			_ => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
		}
		Ok(pinned)
	}
}

#[async_trait::async_trait]
impl ProviderAccess for DutyAccess {
	async fn data_protection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
	) -> aidash_application::Result<DataProtection> {
		self.authorize_context(context)?;
		self.inner.data_protection(outside, context).await
	}

	async fn check(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> aidash_application::Result<()> {
		let pinned = self
			.routed_context(outside, context, endpoint, source)
			.await?;
		if matches!(source, Source::Plan { .. }) {
			let (service, pin) = self.plan()?;
			return service.usable_with(outside, pin).await;
		}
		self.inner.check(outside, &pinned, endpoint, source).await
	}

	async fn resolve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> aidash_application::Result<Access> {
		let pinned = self
			.routed_context(outside, context, endpoint, source)
			.await?;
		if matches!(source, Source::Plan { .. }) {
			let (service, pin) = self.plan()?;
			return Ok(Access {
				endpoint: endpoint.to_owned(),
				bearer: service.bearer_with(outside, pin).await?,
				keyless: None,
			});
		}
		self.inner.resolve(outside, &pinned, endpoint, source).await
	}

	async fn plan_rejected(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		disposition: Disposition,
	) -> aidash_application::Result<bool> {
		self.authorize_context(context)?;
		self.inner
			.data_protection(outside, context)
			.await?
			.permits(Destination::PlanConnection)?;
		let (service, pin) = self.plan()?;
		match disposition {
			Disposition::RefreshThenReconnect => service.refresh_rejected_with(outside, pin).await,
			Disposition::MarkIneligible => service
				.mark_ineligible_with(outside, pin)
				.await
				.map(|()| false),
			Disposition::Fail(_) | Disposition::Transient => Ok(false),
		}
	}
}
