//! Tenant Administrator use cases. Only an External Identity acting through a
//! Mapping can be a Tenant Administrator; it needs no Tenant Binding.
use crate::apps::identity::models::{
	AdministrationActor, DashboardMapping, DashboardRegistrationRequest, TenantAdministrator,
};
use crate::apps::identity::oidc::{BrowserOrigin, digest, random_secret};
use crate::apps::identity::serializers::oidc::{
	Approval, ApprovedMapping, MappingRevision, Registration,
};
use crate::apps::identity::serializers::tenant_administration::{
	InvitationApprovalNotice, Membership, MembershipUpdate, TenantAdministration, TenantApproval,
	TenantMapping, TenantRegistration,
};
use crate::authorization::identity::Actor;
use crate::federation::Federation;
use crate::http::validate;
use crate::{Error, Result};
use reinhardt::injectable;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct TenantAdministrations {
	pub runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> TenantAdministrations {
	TenantAdministrations { runtime }
}

impl TenantAdministrations {
	pub(crate) async fn configurator_thread(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: super::super::serializers::execution_settings::ConfiguratorThread,
	) -> Result<aidash_domain::threads::ThreadOpened> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		if identity.tenant != tenant || origin.and_then(|o| o.mapping_id).is_none() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		super::interaction::conducted(
			outside,
			&self.runtime,
			&identity,
			super::interaction::ConductedStart {
				title: "Tenant configuration",
				request: &input.request,
				node: input.node.as_ref(),
				task_model: input.task_model,
				playbooks: super::interaction::StartPlaybooks::Configurator,
				scratch_space_id: None,
				correction: None,
				share_intended: false,
				completion_review: None,
			},
		)
		.await
	}

	pub(crate) async fn credential_maximum(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<crate::apps::identity::serializers::tenant_administration::CredentialMaximum> {
		let routes =
			super::credential_cells::Routes::load(outside, &self.runtime, &actor, &tenant).await?;
		let maximum = routes.home.config.credential_max_seconds;
		let home = Self {
			runtime: routes.home,
		};
		home.run(
			outside,
			actor,
			origin,
			&tenant,
			async |outside, administrator| {
				home.runtime
					.store
					.pool
					.atomic_with(outside, &administrator.scope()?, async |tx| {
						let snapshot = administrator.lock_policy(tx, false).await?;
						let seconds = crate::apps::identity::models::Tenant::credential_maximum(
							tx, &tenant, maximum, false,
						)
						.await?;
						administrator.hold(tx, snapshot).await?;
						Ok(crate::apps::identity::serializers::tenant_administration::CredentialMaximum { seconds })
					})
					.await
			},
		)
		.await
	}

	pub(crate) async fn set_credential_maximum(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: crate::apps::identity::serializers::tenant_administration::CredentialMaximum,
	) -> Result<crate::apps::identity::serializers::tenant_administration::CredentialMaximum> {
		let deployment = self.runtime.config.credential_max_seconds;
		aidash_domain::identity::credentials::validate_tenant_maximum(input.seconds, deployment)?;
		let routes =
			super::credential_cells::Routes::load(outside, &self.runtime, &actor, &tenant).await?;
		Self {
			runtime: routes.home.clone(),
		}
		.run(
			outside,
			actor,
			origin,
			&tenant,
			async |outside, administrator| {
				administrator
					.set_credential_maximum(outside, &routes, input.seconds, deployment)
					.await
			},
		)
		.await?;
		Ok(input)
	}
	/// Bearer Subject Credentials and Deployment Administrators are never Tenant Administrators.
	pub(crate) async fn home_for(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
	) -> Result<Self> {
		aidash_domain::policy::identifier(tenant)?;
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		if identity.tenant != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(Self {
			runtime: self.runtime.tenant_home(outside, tenant).await?,
		})
	}

	pub(crate) async fn administrator(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: &str,
	) -> Result<Arc<TenantAdministrator>> {
		aidash_domain::policy::identifier(tenant)?;
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let (identity_id, mapping) = super::configurator::mapping(&identity, origin.as_ref())?;
		if identity.tenant != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		// Persist a removed Tenant Binding's disablement before any lease.
		identity
			.check_binding(outside, &self.runtime.store.pool)
			.await?;
		Ok(Arc::new(TenantAdministrator::new(
			identity,
			identity_id,
			mapping,
			self.runtime.config.deployment.to_string(),
			self.runtime.config.dashboard_policy(),
		)?))
	}

	/// A denial is audited after its rolled-back transaction.
	pub(crate) async fn finish<T>(
		&self,
		administrator: &TenantAdministrator,
		result: Result<T>,
	) -> Result<T> {
		if matches!(result, Err(Error::ForbiddenBecause(_))) {
			administrator
				.record_denial(&self.runtime.store.pool)
				.await?;
		}
		result
	}

	/// Runs one operation as the External Identity acting through its Mapping
	/// of `tenant`, and audits a denial.
	pub(crate) async fn run<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: &str,
		operation: impl AsyncFnOnce(
			&mut aidash_application::OutsideTx,
			&Arc<TenantAdministrator>,
		) -> Result<T>,
	) -> Result<T> {
		let administrator = self.administrator(outside, actor, origin, tenant).await?;
		let result = operation(&mut *outside, &administrator).await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn cache_diagnostics(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		filters: crate::apps::execution::repositories::cache_report::Filters,
	) -> Result<aidash_domain::provider::cache::report::Report> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = administrator
			.cache_diagnostics(outside, &self.runtime.store.pool, &filters)
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn overview(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<TenantAdministration> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let mut overview = administrator
			.overview(outside, &self.runtime.store.pool)
			.await?;
		// With Invitations turned off for the Deployment nobody may issue one,
		// whatever the policy allows, so the page offers no issue form;
		// existing links stay listed and revocable.
		if !self.runtime.config.tenancy.invitations {
			overview.actions.retain(|action| {
				action != aidash_domain::identity::tenant_administration::INVITATION_CREATE
			});
		}
		Ok(overview)
	}

	pub(crate) async fn invitation_approvals(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<Vec<InvitationApprovalNotice>> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = administrator
			.invitation_approvals(outside, &self.runtime.store.pool)
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn subnode_limits(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<aidash_domain::subnodes::SubnodeLimits> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				use crate::apps::execution::models::subnodes::SubnodeLimitRecord;
				let snapshot = administrator.lock_policy(tx, false).await?;
				// The Tenant ranks between the policy and the identity (ADR 0256).
				SubnodeLimitRecord::lock_tenant(tx, &tenant, false).await?;
				administrator.hold(tx, snapshot).await?;
				SubnodeLimitRecord::get(tx, &tenant).await
			})
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn set_subnode_limits(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: aidash_domain::subnodes::SubnodeLimits,
	) -> Result<aidash_domain::subnodes::SubnodeLimits> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				use crate::apps::execution::models::subnodes::SubnodeLimitRecord;
				let snapshot = administrator.lock_policy(tx, false).await?;
				// The Tenant ranks between the policy and the identity, and the
				// audit cursor after every row (ADR 0256).
				SubnodeLimitRecord::lock_tenant(tx, &tenant, true).await?;
				let snapshot = administrator.hold(tx, snapshot).await?;
				let audit = administrator.authorize(
					&snapshot,
					aidash_domain::identity::tenant_administration::SUBNODE_LIMITS_UPDATE,
					&tenant,
					serde_json::json!({}),
				)?;
				let limits =
					SubnodeLimitRecord::put(tx, &tenant, &administrator.identity.subject, input)
						.await?;
				administrator.append(tx, vec![audit]).await?;
				Ok(limits)
			})
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn registrations(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		offset: u64,
	) -> Result<Vec<TenantRegistration>> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = administrator
			.registrations(outside, &self.runtime.store.pool, offset)
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn approve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		id: Uuid,
		input: TenantApproval,
	) -> Result<ApprovedMapping> {
		validate(&input)?;
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		aidash_application::usage::require(
			self.runtime.store.admission.as_ref(),
			&tenant,
			aidash_application::usage::Work::Member,
		)
		.await?;
		let policy = Some(administrator.policy().clone());
		let actor = AdministrationActor::TenantAdministrator(administrator.clone());
		// A previous owner's connection must be gone before the subject is
		// mapped again; approval refuses while one remains (ADR 0007). It is
		// retired only for an approval refused for that alone, so an invalid
		// or stale decision changes nothing, and the approval is then retried.
		let mut retired = false;
		let result = loop {
			let result = DashboardRegistrationRequest::approve(
				outside,
				&self.runtime.store.pool,
				id,
				Approval {
					tenant: tenant.clone(),
					subject: input.subject.clone(),
					groups: None,
				},
				input.groups.clone(),
				&actor,
				None,
				digest(&random_secret()),
				policy.clone(),
			)
			.await;
			if retired
				|| !result.as_ref().is_err_and(
					crate::apps::identity::repositories::plan_connections::refused_shared_holder,
				) {
				break result;
			}
			super::plan_connections::retire_unmapped(
				outside,
				&self.runtime,
				&tenant,
				&input.subject,
				&actor.decision_actor(),
			)
			.await?;
			retired = true;
		};
		self.finish(&administrator, result).await
	}

	pub(crate) async fn reject(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		id: Uuid,
	) -> Result<Registration> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let idle_seconds = self
			.runtime
			.config
			.dashboard_session()
			.map(|config| config.session_idle_seconds);
		let result = DashboardRegistrationRequest::reject(
			outside,
			&self.runtime.store.pool,
			id,
			&AdministrationActor::TenantAdministrator(administrator.clone()),
			None,
			idle_seconds,
		)
		.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn mappings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		offset: u64,
	) -> Result<Vec<TenantMapping>> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = administrator
			.mappings(outside, &self.runtime.store.pool, offset)
			.await;
		self.finish(&administrator, result).await
	}

	pub(crate) async fn disable_mapping(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		id: Uuid,
		input: MappingRevision,
	) -> Result<http::StatusCode> {
		validate(&input)?;
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let actor = AdministrationActor::TenantAdministrator(administrator.clone());
		let result = DashboardMapping::disable(
			outside,
			&self.runtime.store.pool,
			id,
			input.expected_revision,
			&actor,
			None,
		)
		.await;
		self.finish(&administrator, result).await?;
		super::plan_connections::retire_disabled_mapping(
			outside,
			&self.runtime,
			id,
			&actor.decision_actor(),
		)
		.await;
		Ok(http::StatusCode::NO_CONTENT)
	}

	/// Leaves the Tenant: the caller's own Mapping is disabled, unless that
	/// leaves the Tenant without a Tenant Administrator. A member mapped
	/// through the Tenant's Binding cannot leave, since signing in maps it again.
	pub(crate) async fn leave(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<http::StatusCode> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let actor = AdministrationActor::Identity {
			identity: administrator.identity_id,
			mapping: Some(administrator.mapping_id),
		};
		let pool = &self.runtime.store.pool;
		let result = pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let policy = administrator.lock_policy(tx, true).await?;
				crate::apps::identity::models::DashboardIdentity::lock_each(
					tx,
					[(
						administrator.identity_id,
						crate::database::lock_order::LockMode::KeyShare,
					)],
				)
				.await?;
				let mapping = DashboardMapping::find(tx, administrator.mapping_id)
					.await?
					.filter(|mapping| mapping.enabled);
				// The credentials to revoke include the caller's own, which its
				// check below holds in a weaker mode (ADR 0256).
				let credentials = match &mapping {
					Some(mapping) => {
						mapping
							.lock_credentials(tx, Some(administrator.identity.credential_id))
							.await?
					}
					None => Vec::new(),
				};
				let snapshot = administrator.hold(tx, policy).await?;
				let member = crate::apps::identity::models::DashboardIdentity::find(
					tx,
					administrator.identity_id,
				)
				.await?;
				if administrator
					.restricted_issuer()
					.is_some_and(|issuer| issuer == member.issuer)
				{
					return Err(Error::Conflict(
						"a member mapped through the Tenant Binding cannot leave".into(),
					));
				}
				administrator
					.require_remaining_administrator(
						tx,
						&snapshot.bundle,
						Some(administrator.mapping_id),
					)
					.await
					.map_err(|_| {
						Error::Conflict(
							"appoint another Tenant Administrator or delete the Tenant before leaving"
								.into(),
						)
					})?;
				mapping
					.ok_or_else(|| Error::Conflict("mapping revision changed".into()))?
					.disable_in(tx, credentials, "tenant.leave", &actor)
					.await
			})
			.await;
		self.finish(&administrator, result).await?;
		super::plan_connections::retire_disabled_mapping(
			outside,
			&self.runtime,
			administrator.mapping_id,
			&actor.decision_actor(),
		)
		.await;
		Ok(http::StatusCode::NO_CONTENT)
	}

	pub(crate) async fn update_memberships(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		subject: String,
		input: MembershipUpdate,
	) -> Result<Membership> {
		validate(&input)?;
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let result = administrator
			.update_memberships(
				outside,
				&self.runtime.store.pool,
				&AdministrationActor::TenantAdministrator(administrator.clone()),
				subject,
				input,
			)
			.await;
		self.finish(&administrator, result).await
	}
}
