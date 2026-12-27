//! Deleting and restoring Tenants (ADR 0060). A subject that its Tenant's own
//! policy allows `tenant.delete` deletes through its Mapping, and so may
//! restore; Deployment Administrators may always do both, and only they
//! restore a Tenant one of them deleted. Restoring cannot authenticate the
//! usual way, because every boundary of a deleted Tenant refuses: it uses only
//! the caller's Mapping in that Tenant and that Tenant's own frozen policy.
use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, AuthorizationBundle, DashboardMapping, Tenant,
	TenantAdministrator, TenantDeletion, database_time, deferred,
};
use crate::apps::identity::oidc::{
	BrowserOrigin, csrf_allowed, required_config, session_from_headers,
};
use crate::apps::identity::repositories::tenant_deletions::{self, DeletionActor};
use crate::apps::identity::repositories::{nodes, tenant_purge};
use crate::apps::identity::serializers::tenants::{TenantDeletionRequest, TenantDeletionView};
use crate::apps::identity::services::http_auth::bearer;
use crate::authorization::identity::{Actor, SubjectIdentity};
use crate::federation::Federation;
use crate::http::validate;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::identity::tenancy::{TENANT_DELETE, deletion};
use aidash_domain::policy::{Decision, Evaluation};
use http::{HeaderMap, Method};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::injectable;
use serde_json::json;
use std::sync::Arc;

#[derive(Clone)]
pub struct TenantDeletions {
	pub runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> TenantDeletions {
	TenantDeletions { runtime }
}

impl From<TenantDeletion> for TenantDeletionView {
	fn from(deletion: TenantDeletion) -> Self {
		Self {
			tenant: deletion.tenant,
			deleted_at: deletion.deleted_at,
			deleted_by_kind: deletion.deleted_by_kind,
			purge_after: deletion.purge_after,
			purged_at: deletion.purged_at,
		}
	}
}

/// Who deletes or restores a Tenant.
enum Steward {
	/// A named Deployment Administrator.
	DeploymentAdministrator(BrowserOrigin),
	/// A subject of the Tenant acting through its Mapping.
	TenantAdministrator(Arc<TenantAdministrator>),
}

/// What an allowed deletion, restore or purge continues with.
struct Authorized {
	/// The Tenant's open deletion, when it was asked for as deleted.
	deletion: Option<TenantDeletion>,
	/// The decision [`Steward::append`] audits.
	audit: Option<(Evaluation, Decision)>,
}

impl Authorized {
	fn deletion(&self) -> Result<&TenantDeletion> {
		self.deletion
			.as_ref()
			.ok_or_else(|| Error::Conflict("the Tenant is not deleted".into()))
	}
}

impl Steward {
	fn actor(&self) -> DeletionActor {
		match self {
			Self::DeploymentAdministrator(origin) => DeletionActor {
				kind: deletion::Actor::DeploymentAdministrator,
				identity: Some(origin.identity_id),
			},
			Self::TenantAdministrator(administrator) => DeletionActor {
				kind: deletion::Actor::TenantAdministrator,
				identity: Some(administrator.identity_id),
			},
		}
	}

	fn administration_actor(&self) -> AdministrationActor {
		match self {
			Self::DeploymentAdministrator(origin) => AdministrationActor::DeploymentAdministrator {
				identity: origin.identity_id,
			},
			Self::TenantAdministrator(administrator) => {
				AdministrationActor::TenantAdministrator(administrator.clone())
			}
		}
	}

	/// Whether this steward could be allowed to delete the Tenant, read before
	/// the deletion waits for the Tenant's running work.
	async fn may_delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
	) -> Result<bool> {
		match self {
			Self::DeploymentAdministrator(_) => Ok(true),
			Self::TenantAdministrator(administrator) => {
				administrator.may_change(outside, pool, TENANT_DELETE).await
			}
		}
	}

	/// [`Self::may_delete`] for a restore, under the policy the Tenant was
	/// deleted with, before a restore holds anything another one waits for. A
	/// Deployment Administrator without the grant is refused here, so nobody
	/// else learns from the answer how far the deletion went.
	async fn may_restore(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		tenant: &str,
	) -> Result<bool> {
		pool.atomic_with(
			outside,
			&TenancyScope::tenant(tenant)?,
			async |tx| match self {
				Self::DeploymentAdministrator(origin) => {
					origin.require_deployment_administrator(tx, false).await?;
					Ok(true)
				}
				Self::TenantAdministrator(administrator) => {
					match AuthorizationBundle::lock_frozen(tx, tenant, false).await {
						Ok(snapshot) => Ok(snapshot
							.bundle
							.may_allow(&administrator.identity.subject, TENANT_DELETE)),
						// A purge already took the policy, which `refuse_purged` answers.
						Err(Error::NotFound(_)) => Ok(false),
						Err(error) => Err(error),
					}
				}
			},
		)
		.await
	}

	/// Locks the Tenant's policy exclusively, so no boundary interleaves, and
	/// checks this steward's authority over it. `deleted` reads the policy the
	/// Tenant was deleted with and locks what a restore or a purge changes: the
	/// Tenant's Nodes, which a restore may give new definitions, and its
	/// deletion. Both rank before the rows of whoever asks (ADR 0256). Without
	/// `exclusive` nothing waits for this steward, who is about to be refused.
	async fn authorize(
		&self,
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		deleted: bool,
		exclusive: bool,
	) -> Result<Authorized> {
		// The policy lock makes the Tenant's work wait, so somebody without the
		// grant is refused before it. The locked check below decides.
		if let Self::DeploymentAdministrator(origin) = self {
			origin.require_deployment_administrator(tx, false).await?;
		}
		let policy = deferred(match self {
			_ if deleted => AuthorizationBundle::lock_frozen(tx, tenant, exclusive).await,
			Self::DeploymentAdministrator(_) => {
				AuthorizationBundle::lock_snapshot(tx, tenant, true).await
			}
			Self::TenantAdministrator(administrator) => {
				administrator.lock_policy(tx, exclusive).await
			}
		})?;
		if deleted && exclusive {
			nodes::lock_tenant(tx, tenant).await?;
		}
		let exists = match self {
			Self::DeploymentAdministrator(_) => Tenant::exists(tx, tenant).await?,
			Self::TenantAdministrator(_) => true,
		};
		let deletion = if deleted && exclusive {
			tenant_deletions::current_locked(tx, tenant).await?
		} else {
			None
		};
		let audit = match self {
			Self::DeploymentAdministrator(origin) => {
				origin.require_deployment_administrator(tx, true).await?;
				if !exists {
					return Err(Error::NotFound("tenant".into()));
				}
				policy?;
				None
			}
			Self::TenantAdministrator(administrator) => {
				let snapshot = administrator
					.hold_change(tx, policy?, exclusive, TENANT_DELETE)
					.await?;
				Some(administrator.authorize(&snapshot, TENANT_DELETE, tenant, json!({}))?)
			}
		};
		Ok(Authorized { deletion, audit })
	}

	/// Audits what [`Self::authorize`] allowed, after the last lock.
	async fn append(
		&self,
		tx: &mut dyn TransactionExecutor,
		audit: Option<(Evaluation, Decision)>,
	) -> Result<()> {
		if let (Self::TenantAdministrator(administrator), Some(audit)) = (self, audit) {
			administrator.append(tx, vec![audit]).await?;
		}
		Ok(())
	}

	/// A Tenant Administrator's denial is audited after its transaction rolled back.
	async fn finish<T>(&self, f: &Federation, result: Result<T>) -> Result<T> {
		if let (Self::TenantAdministrator(administrator), Err(Error::ForbiddenBecause(_))) =
			(self, &result)
		{
			administrator.record_denial(&f.store.pool).await?;
		}
		result
	}
}

impl TenantDeletions {
	fn tenant_administrator(
		&self,
		identity: SubjectIdentity,
		origin: &BrowserOrigin,
		tenant: &str,
	) -> Result<Arc<TenantAdministrator>> {
		let mapping = origin.mapping_id.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))?;
		// A Mapping acts only in its own Tenant (ADR 0060).
		if identity.tenant != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(Arc::new(TenantAdministrator::new(
			identity,
			origin.identity_id,
			mapping,
			self.runtime.config.deployment.to_string(),
			self.runtime.config.dashboard_policy(),
		)?))
	}

	/// Records a Tenant Deletion. The Tenant stops at once: every boundary
	/// refuses it, its unfinished Runs stop and its pending Invitations are
	/// revoked. Its Plan Connections are then retired at OpenAI.
	pub(crate) async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: TenantDeletionRequest,
	) -> Result<TenantDeletionView> {
		validate(&input)?;
		aidash_domain::policy::identifier(&tenant)?;
		deletion::confirm(&tenant, &input.confirmation)?;
		let steward = match (actor, origin) {
			(Actor::DeploymentAdministrator, Some(origin)) => {
				Steward::DeploymentAdministrator(origin)
			}
			(Actor::Subject(identity), Some(origin)) => {
				identity
					.check_binding(outside, &self.runtime.store.pool)
					.await?;
				Steward::TenantAdministrator(self.tenant_administrator(identity, &origin, &tenant)?)
			}
			_ => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
		};
		let f = &self.runtime;
		let grace_days = f.config.tenancy.deletion_grace_days;
		let exclusive = steward.may_delete(outside, &f.store.pool).await?;
		let result = f
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
				let authorized = steward.authorize(tx, &tenant, false, exclusive).await?;
				let deletion =
					tenant_deletions::record(tx, &tenant, steward.actor(), grace_days).await?;
				steward
					.administration_actor()
					.record(tx, event(TENANT_DELETE, &tenant))
					.await?;
				steward.append(tx, authorized.audit).await?;
				Ok(deletion)
			})
			.await;
		let deletion = steward.finish(f, result).await?;
		retire_plan_connections(outside, f, &tenant, &steward.administration_actor()).await;
		Ok(deletion.into())
	}

	/// Restores a deleted Tenant within its grace period. A Tenant
	/// Administrator names its Mapping in the deleted Tenant through the usual
	/// context selector; it is checked against that Tenant's frozen policy.
	pub(crate) async fn restore(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
		tenant: String,
	) -> Result<TenantDeletionView> {
		aidash_domain::policy::identifier(&tenant)?;
		let steward = self.restorer(outside, &headers, &tenant).await?;
		let f = &self.runtime;
		let scope = TenancyScope::tenant(&tenant)?;
		let exclusive = steward.may_restore(outside, &f.store.pool, &tenant).await?;
		// The serialization claim borrows Work capacity. Retirement keeps its
		// separate Control capacity while the claim is held.
		// Each inner `f.store.pool` operation runs on an isolated root so it
		// never shares the caller task holding the restoration_pool claim (ADR 0234).
		let mut serialization = f.store.restoration_pool.begin_with(outside, &scope).await?;
		tenant_deletions::lock_restore(&mut **serialization, &tenant).await?;
		let result = async {
			let scope = TenancyScope::tenant(&tenant)?;
			// Retiring at OpenAI cannot be undone, so it waits until this caller
			// is known to restore a deleted Tenant. The check rolls back; the
			// restore below decides again under its locks and keeps that
			// decision, and a denial here is audited as one there would be.
			let checked = {
				let pool = f.store.pool.clone();
				let scope = scope.clone();
				let tenant = tenant.clone();
				let steward_check = match &steward {
					Steward::DeploymentAdministrator(origin) => {
						Steward::DeploymentAdministrator(origin.clone())
					}
					Steward::TenantAdministrator(administrator) => {
						Steward::TenantAdministrator(administrator.clone())
					}
				};
				let output =
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move {
							let mut restorable = false;
							let ended: Result<()> = pool
								.scoped_with(outside, &scope, async |check| {
									refuse_purged(check, &tenant).await?;
									let authorized = steward_check
										.authorize(check, &tenant, true, exclusive)
										.await?;
									deletion::check_restore(
										&authorized.deletion()?.rule()?,
										steward_check.actor().kind,
										database_time(check).await?,
									)?;
									restorable = true;
									// An error is what rolls the check back.
									Err(Error::Conflict("the restore check ends here".into()))
								})
								.await;
							if restorable { Ok(()) } else { ended }
						})
					})
					.await
					.map_err(|error| Error::Conflict(error.to_string()))?;
				output.apply_refusal_note();
				output.value
			};
			steward.finish(f, checked).await?;
			// A retirement that failed at deletion is retried before the Tenant
			// works again: no Plan Connection outlives its Tenant's deletion, and
			// a failure leaves the Tenant deleted (ADR 0007).
			if let Some(service) = &f.store.oauth_connections {
				let (service, tenant) = (service.clone(), tenant.clone());
				crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move { service.retire_tenant(outside, &tenant).await })
				})
				.await
				.map_err(|error| Error::Conflict(error.to_string()))??;
			}
			if let Some(service) = &f.store.plan_connections {
				let (service, tenant) = (service.clone(), tenant.clone());
				let actor = steward.administration_actor().decision_actor();
				crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move { service.retire_tenant(outside, &tenant, &actor).await })
				})
				.await
				.map_err(|error| Error::Conflict(error.to_string()))??;
			}
			let result = {
				let f = f.clone();
				let scope = scope.clone();
				let tenant = tenant.clone();
				let steward_restore = match &steward {
					Steward::DeploymentAdministrator(origin) => {
						Steward::DeploymentAdministrator(origin.clone())
					}
					Steward::TenantAdministrator(administrator) => {
						Steward::TenantAdministrator(administrator.clone())
					}
				};
				let output =
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move {
							f.store
								.pool
								.scoped_with(outside, &scope, async |tx| {
									refuse_purged(&mut **tx, &tenant).await?;
									let authorized = steward_restore
										.authorize(&mut **tx, &tenant, true, exclusive)
										.await?;
									let deletion = authorized.deletion()?.clone();
									tenant_deletions::restore(
										&mut **tx,
										&deletion,
										steward_restore.actor(),
									)
									.await?;
									let mut snapshot =
										AuthorizationBundle::lock_frozen_for_maintenance(
											&mut **tx, &tenant,
										)
										.await?;
									crate::apps::registry::repositories::seed_with_carry(
										tx,
										&mut snapshot,
										&tenant,
										&f.config.deployment,
									)
									.await?;
									steward_restore
										.administration_actor()
										.record(&mut **tx, event("tenant.restore", &tenant))
										.await?;
									steward_restore.append(&mut **tx, authorized.audit).await?;
									Ok(deletion)
								})
								.await
						})
					})
					.await
					.map_err(|error| Error::Conflict(error.to_string()))?;
				output.apply_refusal_note();
				output.value
			};
			let deletion = steward.finish(f, result).await?;
			Ok(deletion.into())
		}
		.await;
		serialization.rollback().await?;
		result
	}

	/// Ends the grace period of a deleted Tenant now, so its data is purged at
	/// once instead of at the deadline (ADR 0061). Only a Deployment
	/// Administrator may: a Tenant Administrator who could skip the grace
	/// period could not be undone by anyone. The purge itself runs on the
	/// retention loop, and is started here without waiting for the next sweep.
	pub(crate) async fn purge_now(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<TenantDeletionView> {
		aidash_domain::policy::identifier(&tenant)?;
		if !matches!(actor, Actor::DeploymentAdministrator) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let steward =
			Steward::DeploymentAdministrator(crate::dashboard_auth::required_origin(origin)?);
		let f = &self.runtime;
		let result = f
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
				// A purge that already started, or a deadline already past, is
				// what this asks for; only a finished purge is refused.
				if tenant_deletions::ended(tx, &tenant).await? == Some("tenant_purged") {
					return Err(Error::Conflict("tenant_purged".into()));
				}
				let authorized = steward.authorize(tx, &tenant, true, true).await?;
				let deletion = tenant_purge::purge_now(tx, authorized.deletion()?).await?;
				steward
					.administration_actor()
					.record(tx, event("tenant.purge", &tenant))
					.await?;
				Ok(deletion)
			})
			.await;
		let deletion = steward.finish(f, result).await?;
		let store = f.store.clone();
		let audit_days = f.config.tenancy.audit_retention_days;
		let _ = crate::database::provider_io::spawn_detached_root_under(
			store.run_drains.service_slot("tenant_purge"),
			move |outside| {
				Box::pin(async move {
					if let Err(error) = crate::apps::identity::services::tenant_purge::sweep(
						outside, &store, audit_days,
					)
					.await
					{
						tracing::warn!(%error, "the purge started by a Deployment Administrator failed");
					}
				})
			},
		);
		Ok(deletion.into())
	}

	/// The Deployment Administrator bearer token, a browser session in the
	/// `deployment_administrator` context, or a browser session naming its
	/// Mapping in the deleted Tenant. Subject Credentials never restore.
	async fn restorer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: &HeaderMap,
		tenant: &str,
	) -> Result<Steward> {
		let f = &self.runtime;
		let desktop = crate::apps::identity::repositories::desktop::access_token(headers).is_some();
		if !desktop && let Some(token) = bearer(headers) {
			let origin = super::deployment_administrator_token::origin(outside, f, token).await?;
			return Ok(Steward::DeploymentAdministrator(origin));
		}
		let config = required_config(f)?;
		let session = session_from_headers(outside, f, headers).await?;
		if !csrf_allowed(config, headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let selector = headers
			.get("x-aidash-context")
			.and_then(|value| value.to_str().ok())
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			))?;
		if selector == "deployment_administrator" {
			return Ok(Steward::DeploymentAdministrator(BrowserOrigin::unmapped(
				config, &session,
			)));
		}
		let (named, id) = aidash_domain::identity::credentials::parse_mapping_selector(selector)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			))?;
		if named.as_str() != tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let mapping =
			f.store
				.pool
				.atomic_with(outside, &TenancyScope::Tenant(named), async |tx| {
					DashboardMapping::find(tx, id).await
				})
				.await?
				.filter(|mapping| {
					mapping.identity_id() == session.identity_id()
						&& mapping.enabled && mapping.tenant == tenant
				})
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
		let origin = BrowserOrigin::unmapped(config, &session);
		let origin = BrowserOrigin {
			mapping_id: Some(id),
			..origin
		};
		let identity = SubjectIdentity {
			http_session: Some(origin.session()?.clone()),
			credential_id: mapping.credential_id(),
			tenant: mapping.tenant,
			subject: mapping.subject,
		};
		identity.check_binding(outside, &f.store.pool).await?;
		Ok(Steward::TenantAdministrator(
			self.tenant_administrator(identity, &origin, tenant)?,
		))
	}
}

/// Refuses a Tenant whose purge is under way or done, before taking any lock.
/// A purge deletes the Tenant's policy, so every later check of the Tenant would
/// fail for that reason alone, and a purge step holds the deletion row while it
/// works, so waiting for it behind the policy lock could deadlock.
async fn refuse_purged(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	match tenant_deletions::ended(tx, tenant).await? {
		Some(reason) => Err(Error::Conflict(reason.into())),
		None => Ok(()),
	}
}

fn event<'a>(action: &'a str, tenant: &'a str) -> AdministrationEvent<'a> {
	AdministrationEvent {
		action,
		identity: None,
		registration: None,
		mapping: None,
		tenant: Some(tenant),
		// The event concerns the Tenant; who acted is in the actor.
		subject: None,
		invitation: None,
	}
}

/// Ends every Plan Connection of a deleted Tenant at OpenAI, which needs the
/// refresh tokens still held, so it happens now rather than at purge (ADR
/// 0007). The deletion already committed, so a failure is logged rather than
/// reported; a connection left behind cannot serve calls while the Tenant is
/// deleted, and a restore retires it before the Tenant works again.
async fn retire_plan_connections(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	actor: &AdministrationActor,
) {
	if let Some(service) = &f.store.oauth_connections
		&& service.retire_tenant(outside, tenant).await.is_err()
	{
		tracing::warn!("OAuth Connections of a deleted Tenant were not all retired");
		if !outside.is_usable() {
			return;
		}
	}
	let Some(service) = &f.store.plan_connections else {
		return;
	};
	if service
		.retire_tenant(outside, tenant, &actor.decision_actor())
		.await
		.is_err()
	{
		tracing::warn!("the Plan Connections of a deleted Tenant were not all retired");
	}
}
