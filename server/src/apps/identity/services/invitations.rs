//! Invitations. Tenant Administrators issue them for their Tenant under
//! `invitation.*`, and Deployment Administrators for any Tenant, as people
//! administration that does not reach into Tenant content. Opening a link
//! spends nothing; requesting to join with it does.
use crate::apps::identity::models::{
	AdministrationActor, AuthorizationBundle, AuthorizationDecision,
	DashboardDeploymentAdministratorGrant, DashboardIdentity, DashboardMapping,
	DashboardRegistrationRequest, Tenant, TenantAdministrator, TenantInvitation, database_time,
	deferred,
};
use crate::apps::identity::oidc::{
	BrowserOrigin, csrf_allowed, digest, random_secret, required_config, session_from_headers,
};
use crate::apps::identity::repositories::invitations::{self, invalid_link};
use crate::apps::identity::serializers::invitations::{
	InvitationLink, InvitationPreview, InvitationRequest, InvitationView, IssuedInvitation,
};
use crate::apps::identity::serializers::oidc::{Approval, Registration};
use crate::authorization::identity::{Actor, SubjectIdentity};
use crate::database::lock_order::{GatewayLock, LockMode, gateway_found_late};
use crate::federation::Federation;
use crate::http::validate;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::identity::tenancy::invitation;
use aidash_domain::identity::tenant_administration::{
	COLLECTION, INVITATION_CREATE, INVITATION_READ, INVITATION_REVOKE, REGISTRATION_APPROVE,
};
use aidash_domain::policy::{Decision, Evaluation};
use http::{HeaderMap, Method};
use reinhardt::db::orm::{AtomicTransaction, Model};
use reinhardt::injectable;
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone)]
pub struct Invitations {
	pub runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> Invitations {
	Invitations { runtime }
}

/// Who administers a Tenant's Invitations.
enum Issuer {
	DeploymentAdministrator(BrowserOrigin),
	TenantAdministrator(Arc<TenantAdministrator>),
}

impl Issuer {
	fn actor(&self) -> AdministrationActor {
		match self {
			Self::DeploymentAdministrator(origin) => AdministrationActor::DeploymentAdministrator {
				identity: origin.identity_id,
			},
			Self::TenantAdministrator(administrator) => {
				AdministrationActor::TenantAdministrator(administrator.clone())
			}
		}
	}

	/// Locks the policy and checks the issuer's current authority. The
	/// decisions returned are audited with [`append`] after the last lock.
	async fn authorize(
		&self,
		tx: &mut AtomicTransaction,
		tenant: &str,
		action: &str,
		id: &str,
	) -> Result<(crate::authorization::Snapshot, Vec<Audit>)> {
		match self {
			Self::DeploymentAdministrator(origin) => {
				let snapshot =
					deferred(AuthorizationBundle::lock_snapshot(tx, tenant, false).await)?;
				if !Tenant::exists(tx, tenant).await? {
					return Err(Error::NotFound("tenant".into()));
				}
				let snapshot = snapshot?;
				if matches!(action, INVITATION_CREATE | INVITATION_REVOKE) {
					origin.require_deployment_administrator(tx, true).await?;
				}
				Ok((snapshot, Vec::new()))
			}
			Self::TenantAdministrator(administrator) => {
				let snapshot = administrator.lock(tx, false).await?;
				let audit = administrator.authorize(&snapshot, action, id, json!({}))?;
				Ok((snapshot, vec![audit]))
			}
		}
	}
}

/// A decision to audit.
type Audit = (Evaluation, Decision);

/// Audits `decisions` about `tenant`. The audit cursor ranks after every other
/// lock, so this comes last (ADR 0256).
async fn append(tx: &mut AtomicTransaction, tenant: &str, decisions: Vec<Audit>) -> Result<()> {
	for (evaluation, decision) in decisions {
		AuthorizationDecision::append(tx, tenant, &evaluation, &decision).await?;
	}
	Ok(())
}

struct JoinDecision<'a> {
	registration: Uuid,
	identity: Uuid,
	subject: &'a str,
	groups: &'a BTreeSet<String>,
}

impl Invitations {
	async fn issuer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: &str,
	) -> Result<Issuer> {
		aidash_domain::policy::identifier(tenant)?;
		match (actor, origin) {
			(Actor::DeploymentAdministrator, Some(origin)) => {
				Ok(Issuer::DeploymentAdministrator(origin))
			}
			(Actor::DeploymentAdministrator, None) => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
			(Actor::Subject(identity), origin) => {
				let (identity_id, mapping) =
					super::configurator::mapping(&identity, origin.as_ref())?;
				if identity.tenant != tenant {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				identity
					.check_binding(outside, &self.runtime.store.pool)
					.await?;
				Ok(Issuer::TenantAdministrator(Arc::new(
					TenantAdministrator::new(
						identity,
						identity_id,
						mapping,
						self.runtime.config.deployment.to_string(),
						self.runtime.config.dashboard_policy(),
					)?,
				)))
			}
		}
	}

	/// Audits a Tenant Administrator's denial after its transaction rolled back.
	async fn finish<T>(&self, issuer: &Issuer, result: Result<T>) -> Result<T> {
		if let (Issuer::TenantAdministrator(administrator), Err(Error::ForbiddenBecause(_))) =
			(issuer, &result)
		{
			administrator
				.record_denial(&self.runtime.store.pool)
				.await?;
		}
		result
	}

	fn require_enabled(&self) -> Result<()> {
		if self.runtime.config.tenancy.invitations {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
		}
	}

	pub(crate) async fn issue(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: InvitationRequest,
	) -> Result<IssuedInvitation> {
		validate(&input)?;
		self.require_enabled()?;
		let lifetime = invitation::lifetime(input.expires_in_seconds)?;
		let public_origin = required_config(&self.runtime)?.public_origin.to_owned();
		let issuer = self.issuer(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
				let (snapshot, mut audits) = issuer
					.authorize(tx, &tenant, INVITATION_CREATE, COLLECTION)
					.await?;
				let join_directly = match (&issuer, input.join_directly) {
					(_, Some(false)) => false,
					(Issuer::TenantAdministrator(administrator), Some(true)) => {
						audits.push(administrator.authorize(
							&snapshot,
							REGISTRATION_APPROVE,
							COLLECTION,
							json!({}),
						)?);
						true
					}
					(Issuer::TenantAdministrator(administrator), None) => {
						let audit = administrator.evaluate(
							&snapshot,
							REGISTRATION_APPROVE,
							COLLECTION,
							json!({}),
						);
						let allowed = audit.1.allowed;
						audits.push(audit);
						allowed
					}
					(Issuer::DeploymentAdministrator(_), _) => true,
				};
				let groups = invitations::proposed_groups(&snapshot.bundle, input.groups.clone())?;
				let issued = invitations::issue(
					tx,
					&tenant,
					groups,
					lifetime,
					&issuer.actor(),
					join_directly,
				)
				.await?;
				append(tx, &tenant, audits).await?;
				Ok(issued)
			})
			.await;
		let issued = self.finish(&issuer, result).await?;
		Ok(IssuedInvitation {
			id: issued.invitation.id,
			link: invitation_link(&public_origin, &tenant, &issued.secret),
			tenant,
			secret: issued.secret,
			groups: issued.groups,
			expires_at: issued.invitation.expires_at,
		})
	}

	pub(crate) async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
	) -> Result<Vec<InvitationView>> {
		let issuer = self.issuer(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
				let (_, audits) = issuer
					.authorize(tx, &tenant, INVITATION_READ, COLLECTION)
					.await?;
				append(tx, &tenant, audits).await?;
				let now = database_time(tx).await?;
				Ok(invitations::list(tx, &tenant)
					.await?
					.into_iter()
					.map(|row| view(row, now))
					.collect())
			})
			.await;
		self.finish(&issuer, result).await
	}

	pub(crate) async fn revoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		id: Uuid,
	) -> Result<InvitationView> {
		let issuer = self.issuer(outside, actor, origin, &tenant).await?;
		let result = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
				let (_, audits) = issuer
					.authorize(tx, &tenant, INVITATION_REVOKE, &id.to_string())
					.await?;
				let revoked = invitations::revoke(tx, &tenant, id, &issuer.actor()).await?;
				append(tx, &tenant, audits).await?;
				Ok(view(revoked, database_time(tx).await?))
			})
			.await;
		self.finish(&issuer, result).await
	}

	/// The browser session of the External Identity presenting a link.
	/// Tenancy Rules do not cover identities with a Tenant Binding, so they
	/// cannot redeem. Redemption rechecks the session under lock.
	async fn holder(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: &HeaderMap,
	) -> Result<BrowserOrigin> {
		self.require_enabled()?;
		let f = &self.runtime;
		let config = required_config(f)?;
		let session = session_from_headers(outside, f, headers).await?;
		if !csrf_allowed(config, headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let identity = f
			.store
			.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::find(tx, session.identity_id()).await
			})
			.await?;
		if identity.disabled_at.is_some()
			|| !f
				.config
				.dashboard_policy()
				.is_some_and(|policy| policy.unrestricted(&identity.issuer))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		Ok(BrowserOrigin::unmapped(config, &session))
	}

	/// Shows the inviting Tenant's label without spending the link.
	pub(crate) async fn inspect(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
		input: InvitationLink,
	) -> Result<InvitationPreview> {
		validate(&input)?;
		self.holder(outside, &headers).await?;
		self.runtime
			.store
			.pool
			.atomic_with(outside, &link_scope(&input.tenant)?, async |tx| {
				invitations::usable(tx, &input.tenant, &input.secret, false)
					.await?
					.ok_or_else(invalid_link)?;
				let label =
					crate::apps::identity::repositories::tenants::label(tx, &input.tenant).await?;
				Ok(InvitationPreview {
					tenant: input.tenant.clone(),
					label,
				})
			})
			.await
	}

	/// Reconstruct and lock the saved issuer's current authority, not its old
	/// session. The holder's identity is locked with the issuer's, because
	/// spending the link needs it and it ranks before the issuer's credentials
	/// (ADR 0256). Every decision made goes to `audits`.
	async fn invitation_approver(
		&self,
		tx: &mut AtomicTransaction,
		invitation: &TenantInvitation,
		exclusive: bool,
		decision: &JoinDecision<'_>,
		audits: &mut Vec<Audit>,
	) -> Result<Option<(AdministrationActor, crate::authorization::Snapshot)>> {
		let tenant = &invitation.tenant;
		if invitation.issued_by_identity == Some(decision.identity) {
			return Ok(None);
		}
		if invitation.issued_by_kind == "deployment_administrator" {
			let Some(identity) = invitation.issued_by_identity else {
				return Ok(None);
			};
			// A revoked grant cannot approve and need not contend for a policy
			// change lock. A positive read is checked again under the grant lock.
			if !DashboardDeploymentAdministratorGrant::enabled_for_identity(tx, identity).await? {
				return Ok(None);
			}
			let snapshot = AuthorizationBundle::lock_snapshot(tx, tenant, true).await?;
			DashboardIdentity::lock_each(
				tx,
				[
					(identity, LockMode::Share),
					(decision.identity, LockMode::Update),
				],
			)
			.await?;
			let Some((issuer, last_valid_at, disabled_at)) =
				lock_deployment_grant(tx, identity).await?
			else {
				return Ok(None);
			};
			let policy = self.runtime.config.dashboard_policy();
			if policy
				.as_ref()
				.is_none_or(|p| p.require_identity(&issuer).is_err())
				|| crate::authorization::identity::validate_local_status(
					policy.as_ref(),
					Some((issuer, last_valid_at, disabled_at)),
				)
				.is_err()
			{
				return Ok(None);
			}
			let actor = AdministrationActor::DeploymentAdministrator { identity };
			return Ok(Some((actor, snapshot)));
		}
		if invitation.issued_by_kind != "tenant_administrator" {
			return Ok(None);
		}
		let Some(identity) = invitation.issued_by_identity else {
			return Ok(None);
		};
		let mappings = DashboardMapping::objects()
			.filter(DashboardMapping::field_identity_id().eq(identity))
			.filter(DashboardMapping::field_tenant().eq(tenant.clone()))
			.filter(DashboardMapping::field_enabled().eq(true))
			// The order their credentials, and Mappings by credential, are
			// locked in, even if links were issued from different Mappings; only
			// the same External Identity can supply authority.
			.order_by(&["credential_id"])
			.all_with_db(tx)
			.await?;
		let mut administrators = Vec::new();
		for mapping in mappings {
			let mapping_id = mapping.id;
			let credential_id = mapping.credential_id();
			let subject = SubjectIdentity {
				http_session: None,
				credential_id,
				tenant: tenant.clone(),
				subject: mapping.subject,
			};
			match TenantAdministrator::new(
				subject,
				identity,
				mapping_id,
				self.runtime.config.deployment.to_string(),
				self.runtime.config.dashboard_policy(),
			) {
				Ok(administrator) => administrators.push(Arc::new(administrator)),
				Err(Error::ForbiddenBecause(_) | Error::Unauthorized) => {}
				Err(error) => return Err(error),
			}
		}
		let Some(first) = administrators.first() else {
			return Ok(None);
		};
		let policy = first.lock_policy(tx, exclusive).await?;
		DashboardIdentity::lock_each(
			tx,
			[
				(identity, LockMode::KeyShare),
				(decision.identity, LockMode::Update),
			],
		)
		.await?;
		// Every credential ranks before the first Mapping (ADR 0256). Whether each
		// still acts is decided under `hold_change` below.
		for administrator in &administrators {
			gateway_found_late(
				tx,
				GatewayLock::Credential {
					id: administrator.identity.credential_id,
					subject: administrator.identity.subject.clone(),
					parent: false,
				},
			)
			.await?;
		}
		let mut candidates = Vec::new();
		for administrator in administrators {
			let mapping_id = administrator.mapping_id;
			let credential_id = administrator.identity.credential_id;
			let snapshot = match administrator
				.hold_change(tx, policy.clone(), exclusive, REGISTRATION_APPROVE)
				.await
			{
				Ok(snapshot) => snapshot,
				Err(
					Error::ForbiddenBecause(_)
					| Error::Unauthorized
					| Error::CredentialForbidden(_)
					| Error::AccountSuspended { .. },
				) => continue,
				Err(error) => return Err(error),
			};
			// A credential can also exist without a Mapping. Recheck this exact
			// Mapping under the share lock held by hold_change, even if it
			// disappeared before that lock was acquired.
			let current = DashboardMapping::objects()
				.filter(DashboardMapping::field_id().eq(mapping_id))
				.filter(DashboardMapping::field_identity_id().eq(identity))
				.filter(DashboardMapping::field_credential_id().eq(credential_id))
				.filter(DashboardMapping::field_tenant().eq(tenant.clone()))
				.filter(
					DashboardMapping::field_subject().eq(administrator.identity.subject.clone()),
				)
				.filter(DashboardMapping::field_enabled().eq(true))
				.all_with_db(tx)
				.await?;
			if current.is_empty() {
				continue;
			}
			candidates.push((administrator, snapshot));
		}
		candidates.sort_by_key(|(administrator, _)| {
			(
				Some(administrator.mapping_id) != invitation.issued_by_mapping,
				administrator.mapping_id,
			)
		});
		for (administrator, snapshot) in candidates {
			let audit = administrator.evaluate(
				&snapshot,
				REGISTRATION_APPROVE,
				&decision.registration.to_string(),
				json!({
					"identity_id": decision.identity,
					"subject": decision.subject,
					"groups": decision.groups,
				}),
			);
			let allowed = audit.1.allowed;
			audits.push(audit);
			if allowed {
				return Ok(Some((
					AdministrationActor::TenantAdministrator(administrator),
					snapshot,
				)));
			}
		}
		Ok(None)
	}

	/// Spends the link on a Registration Request addressed to its Tenant.
	pub(crate) async fn redeem(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
		input: InvitationLink,
	) -> Result<Registration> {
		validate(&input)?;
		let holder = self.holder(outside, &headers).await?;
		// Admission may use another database connection. Evaluate it before the
		// write transaction, as the ordinary approval route does, but only apply
		// its verdict if the issuer still authorizes a direct join.
		let (needs_admission, issuer_subjects, direct_issuer) = self
			.runtime
			.store
			.pool
			.atomic_with(outside, &link_scope(&input.tenant)?, async |tx| {
				let Some(row) =
					invitations::usable(tx, &input.tenant, &input.secret, false).await?
				else {
					return Ok((false, Vec::new(), None));
				};
				if row.join_directly && row.issued_by_kind == "deployment_administrator" {
					return Ok((false, Vec::new(), row.issued_by_identity));
				}
				if !row.join_directly || row.issued_by_kind != "tenant_administrator" {
					return Ok((false, Vec::new(), None));
				}
				let subjects = if let Some(identity) = row.issued_by_identity {
					DashboardMapping::objects()
						.filter(DashboardMapping::field_identity_id().eq(identity))
						.filter(DashboardMapping::field_tenant().eq(input.tenant.clone()))
						.filter(DashboardMapping::field_enabled().eq(true))
						.all_with_db(tx)
						.await?
						.into_iter()
						.map(|mapping| mapping.subject)
						.collect()
				} else {
					Vec::new()
				};
				Ok((true, subjects, row.issued_by_identity))
			})
			.await?;
		// The write checks the same immutable issuer under its grant lock.
		// As before, a refused or unavailable issuer leaves the request pending.
		let approved_issuer = match (
			direct_issuer,
			self.runtime
				.config
				.dashboard_policy()
				.and_then(|p| p.authority),
		) {
			(Some(id), Some(authority)) => super::identity::check_origin_online(authority, id)
				.await
				.ok()
				.map(|()| id),
			(id, _) => id,
		};
		// Like the ordinary approval path, avoid raising an authority-change
		// flag for an issuer no policy can allow. The locked check detects a
		// policy that began allowing the action after this read.
		let exclusive = if issuer_subjects.is_empty() {
			false
		} else {
			let snapshot = crate::authorization::Authorization {
				pool: self.runtime.store.pool.clone(),
			}
			.snapshot(outside, &input.tenant)
			.await?;
			issuer_subjects
				.iter()
				.any(|subject| snapshot.bundle.may_allow(subject, REGISTRATION_APPROVE))
		};
		let admission: Option<Result<()>> = if needs_admission {
			Some(
				aidash_application::usage::require(
					self.runtime.store.admission.as_ref(),
					&input.tenant,
					aidash_application::usage::Work::Member,
				)
				.await
				.map_err(Into::into),
			)
		} else {
			None
		};
		// Admission gates only the optional direct join, and it ran outside the
		// write transaction, so any failure leaves the request pending (ADR 0127)
		// instead of failing the redemption.
		let admission_allowed = match admission {
			Some(Ok(())) | None => true,
			Some(Err(error)) if approval_refusal(&error) => false,
			Some(Err(error)) => {
				tracing::warn!(%error, tenant = %input.tenant, "member admission failed; the Invitation request waits for approval");
				false
			}
		};
		let registration =
			self.runtime
				.store
				.pool
				.atomic_with(outside, &link_scope(&input.tenant)?, async |tx| {
					// Read the immutable issuer first. Approval takes policy and issuer
					// authority locks before the Invitation, holder identity and request,
					// matching the ordinary approval path and avoiding inverted locks.
					let preview = invitations::usable(tx, &input.tenant, &input.secret, false)
						.await?
						.ok_or_else(invalid_link)?;
					let identity = holder.identity_id;
					let registration_id = Uuid::new_v4();
					let groups = invitations::proposed(&preview);
					// Reuse the one previously mapped subject, just as manual Rejoin
					// does. Ambiguous historical subjects require a manual decision.
					let previous = DashboardMapping::objects()
						.filter(DashboardMapping::field_identity_id().eq(identity))
						.filter(DashboardMapping::field_tenant().eq(input.tenant.clone()))
						.filter(DashboardMapping::field_enabled().eq(false))
						.order_by(&["id"])
						.all_with_db(tx)
						.await?;
					let subject = previous
						.first()
						.map(|m| m.subject.clone())
						.unwrap_or_else(|| format!("user-{registration_id}"));
					// Decisions of a refused direct join, audited after the last lock.
					let mut audits = Vec::new();
					let issuer_checked =
						approved_issuer.is_some() && approved_issuer == preview.issued_by_identity;
					if preview.join_directly
						&& issuer_checked && previous.len() <= 1
						&& admission_allowed
					{
						// The issuer's check, the spent link, the request and the approval
						// share one savepoint: a refusal anywhere in it rolls all of them
						// back and drops the decisions, so no allowed decision outlives an
						// approval that did not happen. The request is then opened pending
						// below.
						let direct = tx
							.atomic(async |tx| {
								self.join_directly(
									tx,
									&input,
									&holder,
									&preview,
									&previous,
									exclusive,
									registration_id,
									subject.clone(),
									groups.clone(),
								)
								.await
							})
							.await;
						match direct {
							Ok((Some(registration), decisions)) => {
								append(tx, &input.tenant, decisions).await?;
								return Ok(registration);
							}
							Ok((None, decisions)) => audits = decisions,
							Err(error) if approval_refusal(&error) => {}
							Err(error) => return Err(error),
						}
					}
					let registration = invitations::redeem(
						tx,
						&input.tenant,
						&input.secret,
						holder.session()?,
						registration_id,
					)
					.await?;
					append(tx, &input.tenant, audits).await?;
					Ok(registration)
				})
				.await?;
		Ok(registration.contract())
	}

	/// Spends the link on an approved request when its issuer still may approve
	/// it. `None` leaves the link unspent for the pending path; refusals are
	/// errors so the caller's savepoint rolls back every effect. The caller
	/// audits the decisions returned with either answer.
	#[allow(clippy::too_many_arguments)]
	async fn join_directly(
		&self,
		tx: &mut AtomicTransaction,
		input: &InvitationLink,
		holder: &BrowserOrigin,
		preview: &TenantInvitation,
		previous: &[DashboardMapping],
		exclusive: bool,
		registration_id: Uuid,
		subject: String,
		groups: BTreeSet<String>,
	) -> Result<(Option<DashboardRegistrationRequest>, Vec<Audit>)> {
		let identity = holder.identity_id;
		let decision = JoinDecision {
			registration: registration_id,
			identity,
			subject: &subject,
			groups: &groups,
		};
		let mut audits = Vec::new();
		let Some((actor, snapshot)) = self
			.invitation_approver(tx, preview, exclusive, &decision, &mut audits)
			.await?
		else {
			return Ok((None, audits));
		};
		let registration = invitations::redeem(
			tx,
			&input.tenant,
			&input.secret,
			holder.session()?,
			registration_id,
		)
		.await?;
		// A direct join is bound by the current Assignable Groups for every
		// issuer, including Deployment Administrators.
		let assignable =
			aidash_domain::identity::tenant_administration::assignable_groups(&snapshot.bundle);
		let current_previous = DashboardMapping::objects()
			.filter(DashboardMapping::field_identity_id().eq(identity))
			.filter(DashboardMapping::field_tenant().eq(input.tenant.clone()))
			.filter(DashboardMapping::field_enabled().eq(false))
			.order_by(&["id"])
			.all_with_db(tx)
			.await?;
		if !groups.is_subset(&assignable)
			|| current_previous.len() != previous.len()
			|| current_previous.first().map(|m| m.subject.as_str())
				!= previous.first().map(|m| m.subject.as_str())
		{
			return Err(Error::Conflict(
				"the Invitation can no longer join directly".into(),
			));
		}
		let person = DashboardIdentity::find(tx, identity).await?;
		DashboardRegistrationRequest::approve_in(
			tx,
			registration,
			&person,
			Approval {
				tenant: input.tenant.clone(),
				subject,
				groups: Some(groups.clone()),
			},
			groups,
			&actor,
			digest(&random_secret()),
			self.runtime.config.dashboard_policy().as_ref(),
			snapshot,
			true,
		)
		.await?;
		let approved = DashboardRegistrationRequest::objects()
			.filter(DashboardRegistrationRequest::field_id().eq(registration_id))
			.all_with_db(tx)
			.await?
			.pop()
			.ok_or_else(invalid_link)?;
		Ok((Some(approved), audits))
	}
}

/// Only expected approval refusals fall back; database and transaction
/// failures must remain visible so a broken savepoint cannot commit partial work.
fn approval_refusal(error: &Error) -> bool {
	matches!(
		error,
		Error::Invalid(_)
			| Error::Conflict(_)
			| Error::NotFound(_)
			| Error::Unauthorized
			| Error::ForbiddenBecause(_)
			| Error::Unprocessable(_)
			| Error::Refused(_)
			| Error::ToolRefused(_)
			| Error::TenantDeleted
			| Error::NodeLimitReached
			| Error::PolicyBusy { .. }
			| Error::IdentityStatusUnavailable
	)
}

/// Grant mutations take exclusive locks in this same identity-then-grant
/// order. Shared leases also coexist with a browser administrator's boundary.
async fn lock_deployment_grant(
	tx: &mut AtomicTransaction,
	identity: Uuid,
) -> Result<
	Option<(
		String,
		Option<chrono::DateTime<chrono::Utc>>,
		Option<chrono::DateTime<chrono::Utc>>,
	)>,
> {
	let person = crate::database::lock_order::queries::query_optional_columns(
		tx,
		crate::database::lock_order::LockResource::DashboardIdentities,
		vec![crate::database::lock_order::LockKey::Uuid(identity)],
		crate::database::lock_order::LockMode::Share,
		None,
		Query::select()
			.columns(["issuer", "last_valid_at", "disabled_at"].map(Alias::new))
			.from(Alias::new("dashboard_identities"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(identity)))
			.to_owned(),
		&["issuer", "last_valid_at", "disabled_at"],
	)
	.await?;
	let enabled: Option<bool> = crate::database::lock_order::scalar_optional(
		tx,
		crate::database::lock_order::LockResource::DashboardDeploymentAdministratorGrants,
		vec![crate::database::lock_order::LockKey::Uuid(identity)],
		crate::database::lock_order::LockMode::Share,
		None,
		Query::select()
			.column(Alias::new("enabled"))
			.from(Alias::new("dashboard_deployment_administrator_grants"))
			.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(identity)))
			.to_owned(),
	)
	.await?;
	Ok(if enabled == Some(true) { person } else { None })
}

/// A link names its Tenant, so it is read and spent in that Tenant's scope.
/// A name no Tenant could have is as unusable as any other link.
fn link_scope(tenant: &str) -> Result<TenancyScope> {
	TenancyScope::tenant(tenant).map_err(|_| invalid_link())
}

fn view(row: TenantInvitation, now: chrono::DateTime<chrono::Utc>) -> InvitationView {
	InvitationView {
		state: invitations::state(&row, now).to_owned(),
		groups: invitations::proposed(&row),
		id: row.id,
		created_at: row.created_at,
		expires_at: row.expires_at,
		registration_id: row.registration_id,
	}
}

/// What a Tenant name keeps verbatim in a link's path segment: RFC 3986's
/// unreserved characters. A valid name may still hold `#`, `?` or `/`.
const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
	.remove(b'-')
	.remove(b'.')
	.remove(b'_')
	.remove(b'~');

/// The dashboard link of an Invitation; its secret travels in the fragment.
fn invitation_link(public_origin: &str, tenant: &str, secret: &str) -> String {
	let tenant = percent_encoding::utf8_percent_encode(tenant, PATH_SEGMENT);
	format!("{public_origin}/invitations/{tenant}#{secret}")
}

#[cfg(test)]
mod tests {
	use super::invitation_link;

	#[test]
	fn an_invitation_link_encodes_its_tenant_as_one_path_segment() {
		assert_eq!(
			invitation_link("https://aidash.example", "acme-east_1.x~y", "s3cret"),
			"https://aidash.example/invitations/acme-east_1.x~y#s3cret"
		);
		assert_eq!(
			invitation_link("https://aidash.example", "customer#east?a/b%", "s3cret"),
			"https://aidash.example/invitations/customer%23east%3Fa%2Fb%25#s3cret"
		);
	}
}
