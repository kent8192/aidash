//! Transactional dashboard registration and authority changes.

use super::tenant_administration::AdministrationEvent;
use super::{
	AdministrationActor, AuthorizationBundle, AuthorizationCredential,
	DashboardDeploymentAdministratorGrant, DashboardIdentity, DashboardMapping,
	DashboardRegistrationRequest, DashboardSession, PersonalTenantLink, TenantAdministrator,
	TenantInvitation, deferred,
};
use crate::apps::identity::serializers::oidc::{
	AdminMapping, Approval, ApprovedMapping, DeploymentAdministratorGrant, IdentityView,
	PendingRegistration, Registration,
};
use crate::apps::identity::services::dashboard_rules;
use crate::authorization::Snapshot;
use crate::database::lock_order::LockMode;
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::identity::tenant_administration;
use aidash_domain::tenancy::TenantName;
use chrono::{DateTime, Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::query::FieldAssignment;
use reinhardt::db::orm::{AtomicTransaction, Model, OrmExecutor};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// A sign-in retains its Display Attributes while its session is being started.
const RECENT_SIGN_IN: Duration = Duration::minutes(10);

pub(crate) async fn database_time<E: TransactionExecutor + ?Sized>(
	tx: &mut E,
) -> Result<DateTime<Utc>> {
	let (sql, values) = Query::select()
		.expr_as(Expr::cust("clock_timestamp()"), Alias::new("now"))
		.build(PostgresQueryBuilder);
	let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(values)).await?;
	Ok(row.get("now").map_err(FrameworkError::from)?)
}

impl DashboardRegistrationRequest {
	pub(crate) fn contract(self) -> Registration {
		Registration {
			id: self.id,
			identity_id: self.identity_id(),
			status: self.status,
			created_at: self.created_at,
			expires_at: self.expires_at,
			decided_at: self.decided_at,
			tenant: self.tenant,
		}
	}

	/// The identity's latest request not made with an Invitation.
	pub(crate) async fn latest<E: OrmExecutor>(
		db: &mut E,
		identity: Uuid,
	) -> Result<Option<Registration>> {
		Ok(Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter(Self::field_invitation_id().is_null())
			.order_by(&["-created_at", "-id"])
			.limit(1)
			.all_with_db(db)
			.await?
			.pop()
			.map(Self::contract))
	}

	/// When the identity's last Registration Request to end ended: at its
	/// decision, or at its deadline when it is pending or expired. Invitations
	/// let one identity hold requests to several Tenants at once, so the
	/// request created last need not be the last to end.
	async fn latest_end_of_any<E: TransactionExecutor + ?Sized>(
		db: &mut E,
		identity: Uuid,
	) -> Result<Option<DateTime<Utc>>> {
		let ended = Expr::case()
			.when(
				Expr::col(Alias::new("status")).is_in(["pending", "expired"]),
				Expr::col(Alias::new("expires_at")),
			)
			.else_result(Func::coalesce(vec![
				Expr::col(Alias::new("decided_at")).into(),
				Expr::col(Alias::new("created_at")).into(),
			]));
		let (sql, values) = Query::select()
			.expr_as(ended, Alias::new("ended"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(identity)))
			.order_by(Alias::new("ended"), Order::Desc)
			.limit(1)
			.build(PostgresQueryBuilder);
		let Some(row) =
			TransactionExecutor::fetch_optional(db, &sql, convert_values(values)).await?
		else {
			return Ok(None);
		};
		Ok(Some(row.get("ended").map_err(FrameworkError::from)?))
	}

	/// Whether the identity has any unexpired pending request.
	async fn pending_of_any<E: OrmExecutor>(
		db: &mut E,
		identity: Uuid,
		now: DateTime<Utc>,
	) -> Result<bool> {
		Ok(Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter(Self::field_status().eq("pending"))
			.filter(Self::field_expires_at().gt(now))
			.exists_with_db(db)
			.await?)
	}

	/// The External Identity a Registration Request belongs to; it never changes.
	pub(crate) async fn identity_of<E: OrmExecutor>(db: &mut E, id: Uuid) -> Result<Option<Uuid>> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_db(db)
			.await?
			.pop()
			.map(|registration| registration.identity_id()))
	}

	/// Opens a Registration Request addressed to `tenant` through an
	/// Invitation. An identity has at most one pending request per Tenant, so a
	/// second one fails without spending the Invitation.
	pub(crate) async fn open_addressed(
		tx: &mut AtomicTransaction,
		identity: Uuid,
		tenant: &str,
		invitation: Option<Uuid>,
		registration_id: Uuid,
	) -> Result<Self> {
		// The identity lock serializes requests, as `submit` does. A
		// disablement that committed since the holder was checked is seen
		// here, before the Invitation is spent.
		let account =
			crate::database::lock_order::queries::query_optional_model::<DashboardIdentity>(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::Uuid(identity)],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(DashboardIdentity::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(identity)))
					.to_owned(),
			)
			.await?
			.ok_or(Error::Unauthorized)?;
		if account.disabled_at.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let now = database_time(tx).await?;
		if Self::objects()
			.filter(Self::field_identity_id().eq(identity))
			.filter(Self::field_tenant().eq(Some(tenant.to_owned())))
			.filter(Self::field_status().eq("pending"))
			.filter(Self::field_expires_at().gt(now))
			.exists_with_db(tx)
			.await?
		{
			return Err(Error::Conflict(
				"a request to this Tenant is already pending".into(),
			));
		}
		let registration = Self::build()
			.id(registration_id)
			.identity(identity)
			.status("pending".to_owned())
			.created_at(now)
			.expires_at(now + Duration::days(7))
			.decided_at(None)
			.decided_by(None)
			.decision_actor(None)
			.tenant(Some(tenant.to_owned()))
			.invitation_id(invitation)
			.finish();
		Ok(Self::objects().create_with_conn(tx, &registration).await?)
	}

	/// Opens or returns the identity's own request, made without an
	/// Invitation. A Tenant Binding addresses it to the bound Tenant; otherwise
	/// it is addressed to no Tenant and only Deployment Administrators decide it.
	/// Reads the identity's Mappings in every Tenant to decide whether an
	/// approved request is still in force.
	pub(crate) async fn submit(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		identity: Uuid,
		tenant: Option<String>,
	) -> Result<Registration> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityTenants);
		db.atomic_with(outside, &scope, async |tx| {
			// One identity lock serializes duplicate submissions without extending
			// the original seven-day deadline.
			let identities = crate::database::lock_order::query_optional(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::Uuid(identity)],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new(DashboardIdentity::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(identity)))
					.to_owned(),
				None,
			)
			.await?;
			if identities.is_none() {
				return Err(Error::Unauthorized);
			}
			let now = database_time(tx).await?;
			Self::objects()
				.filter(Self::field_identity_id().eq(identity))
				.filter(Self::field_status().eq("pending"))
				.filter(Self::field_expires_at().lte(now))
				.update_fields_with_conn(tx, [(Self::field_status(), "expired".to_owned())])
				.await?;
			// A replacement request retains the latest authenticated display
			// attributes. Expiry without resubmission is erased by the sweeper.
			let previous = Self::latest(tx, identity).await?;
			if let Some(previous) = &previous
				&& previous.status == "pending"
				&& previous.tenant != tenant
			{
				// A pending request addressed elsewhere, as when the identity's
				// issuer was restricted to another Tenant since, can no longer be
				// approved: it ends now, and a request to the current address
				// opens. Display retention reads an expired request's end from
				// `expires_at`, so the deadline it never reached is not kept.
				let ended: Vec<FieldAssignment> = vec![
					(Self::field_status(), "expired".to_owned()).into(),
					(Self::field_expires_at(), now).into(),
				];
				Self::objects()
					.filter(Self::field_id().eq(previous.id))
					.update_fields_with_conn(tx, ended)
					.await?;
			} else if let Some(previous) = previous {
				// A Personal Tenant's owner keeps that authority while requesting
				// additional shared membership. Each approval remains immutable and
				// a new request still requires an explicit approval.
				let personal = PersonalTenantLink::objects()
					.filter(PersonalTenantLink::field_identity_id().eq(identity))
					.exists_with_db(tx)
					.await?;
				let active_mapping = !personal
					&& previous.status == "approved"
					&& DashboardMapping::objects()
						.filter(DashboardMapping::field_identity_id().eq(identity))
						.filter(DashboardMapping::field_enabled().eq(true))
						.exists_with_db(tx)
						.await?;
				if dashboard_rules::reuse_registration(&previous, now, active_mapping)? {
					return Ok(previous);
				}
			}
			let registration = Self::build()
				.id(Uuid::new_v4())
				.identity(identity)
				.status("pending".to_owned())
				.created_at(now)
				.expires_at(now + Duration::days(7))
				.decided_at(None)
				.decided_by(None)
				.decision_actor(None)
				.tenant(tenant.clone())
				.invitation_id(None)
				.finish();
			Ok(Self::objects()
				.create_with_conn(tx, &registration)
				.await?
				.contract())
		})
		.await
	}

	/// One page of pending requests, newest first, with the groups each
	/// Invitation proposed, which may be in any Tenant. An identity may wait
	/// on every Tenant at once, so the queue is never loaded whole.
	pub(crate) async fn pending(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		offset: u64,
	) -> Result<Vec<PendingRegistration>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministratorList);
		db.atomic_with(outside, &scope, async |tx| {
			let now = database_time(tx).await?;
			let pending = Self::objects()
				.filter(Self::field_status().eq("pending"))
				.filter(Self::field_expires_at().gt(now))
				.order_by(&["-created_at", "-id"])
				.limit(200)
				.offset(offset as usize)
				.all_with_db(tx)
				.await?;
			let invitations: BTreeMap<Uuid, TenantInvitation> = TenantInvitation::objects()
				.filter(
					TenantInvitation::field_id().is_in(
						pending
							.iter()
							.filter_map(|row| row.invitation_id)
							.collect::<Vec<_>>(),
					),
				)
				.all_with_db(tx)
				.await?
				.into_iter()
				.map(|invitation| (invitation.id, invitation))
				.collect();
			Ok(pending
				.into_iter()
				.map(|row| PendingRegistration {
					invitation_id: row.invitation_id,
					proposed_groups: row
						.invitation_id
						.and_then(|id| invitations.get(&id))
						.map(crate::apps::identity::repositories::invitations::proposed)
						.unwrap_or_default(),
					registration: row.contract(),
				})
				.collect())
		})
		.await
	}

	/// Approves into `input.tenant` and `input.subject`. A Tenant Administrator
	/// approves only into its own Tenant, and only a Registration Request it may
	/// see; it creates the subject with `groups` or re-approves
	/// the subject that External Identity was previously mapped to.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn approve(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		input: Approval,
		groups: BTreeSet<String>,
		actor: &AdministrationActor,
		origin: Option<&crate::dashboard_auth::BrowserOrigin>,
		token_hash: Vec<u8>,
		policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Result<ApprovedMapping> {
		let scope = TenancyScope::Tenant(TenantName::new(input.tenant.clone())?);
		let exclusive = match actor.tenant_administrator() {
			Some(administrator) => {
				administrator
					.may_change(outside, db, tenant_administration::REGISTRATION_APPROVE)
					.await?
			}
			None => true,
		};
		db.atomic_with(outside, &scope, async |tx| {
			let administrator = actor.tenant_administrator();
			// This read only names the rows to lock, which every check below
			// needs before the administrator's own rows (ADR 0256).
			let request = Self::objects()
				.filter(Self::field_id().eq(id))
				.all_with_db(tx)
				.await?
				.pop();
			let snapshot = deferred(match administrator {
				Some(administrator) => administrator.lock_policy(tx, exclusive).await,
				None => {
					// An invited person who was mapped before may rejoin, which
					// rewrites the policy too.
					let invited = request
						.as_ref()
						.is_some_and(|request| request.invitation_id.is_some());
					let lock = if input.groups.is_some() || invited {
						LockMode::Update
					} else {
						LockMode::Share
					};
					lock_policy(tx, &input.tenant, lock).await
				}
			})?;
			// Without `exclusive` the decision below is a refusal.
			let applicant = request
				.as_ref()
				.filter(|_| exclusive)
				.map(|request| (request.identity_id(), LockMode::Update));
			DashboardIdentity::lock_each(
				tx,
				applicant
					.into_iter()
					.chain(actor_identity(administrator, origin)),
			)
			.await?;
			let missing = || Error::NotFound("registration".into());
			let (identity, snapshot, audit) = match administrator {
				Some(administrator) => {
					let snapshot = administrator
						.hold_change(
							tx,
							snapshot?,
							exclusive,
							tenant_administration::REGISTRATION_APPROVE,
						)
						.await?;
					let request = request.ok_or_else(missing)?;
					let identity = DashboardIdentity::find(tx, request.identity_id()).await?;
					visible_to(administrator, &request, &identity)?;
					let audit = administrator.authorize(
						&snapshot,
						tenant_administration::REGISTRATION_APPROVE,
						&id.to_string(),
						json!({
							"identity_id": identity.id,
							"subject": input.subject,
							"groups": groups,
						}),
					)?;
					(identity, Ok(snapshot), Some((administrator, audit)))
				}
				None => {
					if let Some(origin) = origin {
						origin.require_deployment_administrator(tx, true).await?;
					}
					let request = request.ok_or_else(missing)?;
					let identity = DashboardIdentity::find(tx, request.identity_id()).await?;
					(identity, snapshot, None)
				}
			};
			crate::authorization::identity::require_dashboard_mapping(
				policy.as_ref(),
				&identity.issuer,
				&input.tenant,
			)?;
			let snapshot = snapshot?;
			// Nobody joins a deleted Tenant, a Deployment Administrator included.
			if crate::apps::identity::repositories::tenant_deletions::is_deleted(tx, &input.tenant)
				.await?
			{
				return Err(Error::TenantDeleted);
			}
			let registration = Self::lock(tx, id).await?.ok_or_else(missing)?;
			let mapped = Self::approve_in(
				tx,
				registration,
				&identity,
				input,
				groups,
				actor,
				token_hash,
				policy.as_ref(),
				snapshot,
				false,
			)
			.await?;
			if let Some((administrator, audit)) = audit {
				administrator.append(tx, vec![audit]).await?;
			}
			Ok(mapped)
		})
		.await
	}

	/// The request `id`, locked for its decision.
	async fn lock(tx: &mut AtomicTransaction, id: Uuid) -> Result<Option<Self>> {
		crate::database::lock_order::queries::query_optional_model::<Self>(
			tx,
			crate::database::lock_order::LockResource::DashboardRegistrationRequests,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await
	}

	/// Approves `registration` of `identity` in the caller's transaction, which
	/// authorized the exact action, holds the policy in `snapshot`, and holds the
	/// identity for update. It also holds the request, or has just created it, as
	/// a direct join through an Invitation (`direct_join`) does.
	#[allow(clippy::too_many_arguments)] // The existing inputs and the caller's locked rows stay explicit.
	pub(crate) async fn approve_in(
		tx: &mut AtomicTransaction,
		mut registration: Self,
		identity: &DashboardIdentity,
		input: Approval,
		groups: BTreeSet<String>,
		actor: &AdministrationActor,
		token_hash: Vec<u8>,
		policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
		mut snapshot: Snapshot,
		direct_join: bool,
	) -> Result<ApprovedMapping> {
		let administrator = actor.tenant_administrator();
		if direct_join && registration.invitation_id.is_none() {
			return Err(Error::Invalid(
				"direct approval requires an Invitation".into(),
			));
		}
		if let Some(administrator) = administrator {
			visible_to(administrator, &registration, identity)?;
		}
		let now = database_time(tx).await?;
		dashboard_rules::require_pending(&registration.status, registration.expires_at, now)?;
		if identity.disabled_at.is_some() {
			return Err(Error::Conflict(
				"the identity of this registration is disabled".into(),
			));
		}
		if registration
			.tenant
			.as_ref()
			.is_some_and(|addressed| addressed != &input.tenant)
		{
			return Err(Error::Invalid(
				"the request is addressed to another Tenant".into(),
			));
		}
		if administrator.is_none()
			&& !snapshot.bundle.subjects.contains_key(&input.subject)
			&& let Some(groups) = &input.groups
		{
			// A Deployment Administrator may already replace the whole
			// policy, so its new subject is not limited to Assignable Groups.
			if let Some(group) = groups
				.iter()
				.find(|group| !snapshot.bundle.groups.contains_key(*group))
			{
				return Err(Error::Invalid(format!(
					"Tenant {} has no group {group} in its policy. Replace the Tenant's policy to add the group and a policy that grants it, then approve again. See docs/authorization.md, \"Replacing a Tenant's policy\".",
					input.tenant
				)));
			}
			aidash_domain::policy::identifier(&input.subject)?;
			snapshot.bundle.subjects.insert(
				input.subject.clone(),
				aidash_domain::policy::Subject {
					kind: aidash_domain::policy::SubjectKind::User,
					node: None,
					groups: groups.clone(),
					roles: Default::default(),
					attributes: json!({}),
					enabled: true,
					delegated_by: None,
				},
			);
			snapshot.bundle.validate()?;
			snapshot.revision = AuthorizationBundle::replace(
				tx,
				&input.tenant,
				snapshot.revision,
				serde_json::to_value(&snapshot.bundle)?,
				"deployment_administrator",
				None,
			)
			.await?;
		}
		crate::authorization::identity::require_dashboard_mapping(
			policy,
			&identity.issuer,
			&input.tenant,
		)?;
		let previously_mapped = DashboardMapping::objects()
			.filter(DashboardMapping::field_identity_id().eq(identity.id))
			.filter(DashboardMapping::field_tenant().eq(input.tenant.clone()))
			.filter(DashboardMapping::field_subject().eq(input.subject.clone()))
			.exists_with_db(tx)
			.await?;
		if let Some(administrator) = administrator {
			if !snapshot.bundle.subjects.contains_key(&input.subject)
				&& DashboardMapping::objects()
					.filter(DashboardMapping::field_tenant().eq(input.tenant.clone()))
					.filter(DashboardMapping::field_subject().eq(input.subject.clone()))
					.exists_with_db(tx)
					.await?
			{
				return Err(Error::Conflict("subject was previously assigned".into()));
			}
			match tenant_administration::approval_target(
				&snapshot.bundle,
				&input.subject,
				previously_mapped,
				&groups,
				registration.invitation_id.is_some(),
			)? {
				tenant_administration::ApprovalTarget::NewSubject => {
					tenant_administration::add_user_subject(
						&mut snapshot.bundle,
						&input.subject,
						&groups,
					)?;
					snapshot.revision = administrator.save_policy(tx, &snapshot).await?;
				}
				tenant_administration::ApprovalTarget::Rejoin => {
					tenant_administration::rejoin(&mut snapshot.bundle, &input.subject, &groups)?;
					snapshot.revision = administrator.save_policy(tx, &snapshot).await?;
				}
				tenant_administration::ApprovalTarget::Reapproval => {}
			}
		} else if let Some(invitation) = registration.invitation_id
			&& previously_mapped
			&& snapshot.bundle.subjects.contains_key(&input.subject)
		{
			// An invited person who left rejoins with the groups the
			// approval names, or else the Invitation proposed, as with a
			// Tenant Administrator; the old Assignable Groups do not return.
			let rejoining = match &input.groups {
				Some(groups) => groups.clone(),
				None => TenantInvitation::objects()
					.filter(TenantInvitation::field_id().eq(invitation))
					.all_with_db(tx)
					.await?
					.pop()
					.map(|invitation| {
						crate::apps::identity::repositories::invitations::proposed(&invitation)
					})
					.unwrap_or_default(),
			};
			tenant_administration::rejoin(&mut snapshot.bundle, &input.subject, &rejoining)?;
			snapshot.revision = AuthorizationBundle::replace(
				tx,
				&input.tenant,
				snapshot.revision,
				serde_json::to_value(&snapshot.bundle)?,
				"deployment_administrator",
				None,
			)
			.await?;
		}
		let identity_id = registration.identity_id();
		let mapping_id = issue_mapping(
			tx,
			&snapshot,
			&input.tenant,
			&input.subject,
			identity_id,
			token_hash,
			now,
		)
		.await?;
		registration.status = "approved".into();
		registration.decided_at = Some(now);
		registration.decision_actor = Some(actor.decision_actor());
		Self::objects().update_with_conn(tx, &registration).await?;
		let event = AdministrationEvent {
			action: tenant_administration::REGISTRATION_APPROVE,
			identity: Some(identity_id),
			registration: Some(registration.id),
			mapping: Some(mapping_id),
			tenant: Some(&input.tenant),
			subject: Some(&input.subject),
			// Correlates the decision with the Invitation it came from.
			invitation: registration.invitation_id,
		};
		if direct_join {
			actor.record_invitation_approval(tx, event, &groups).await?;
			// A distinct immutable event feeds the Tenant notification center;
			// ordinary manual approvals may also record groups in future.
			actor
				.record(
					tx,
					AdministrationEvent {
						action: "invitation.direct_join",
						identity: Some(identity_id),
						registration: Some(registration.id),
						mapping: Some(mapping_id),
						tenant: Some(&input.tenant),
						subject: Some(&input.subject),
						invitation: registration.invitation_id,
					},
				)
				.await?;
		} else {
			actor.record(tx, event).await?;
		}
		Ok(ApprovedMapping {
			id: mapping_id,
			identity_id,
			tenant: input.tenant,
			subject: input.subject,
		})
	}

	/// A Tenant Administrator rejects in its Tenant's scope. A Deployment
	/// Administrator's decision records no Tenant, so it writes in Deployment
	/// Scope. Display retention, which depends on every Tenant's Mappings, runs
	/// after the decision commits.
	pub(crate) async fn reject(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		actor: &AdministrationActor,
		origin: Option<&crate::dashboard_auth::BrowserOrigin>,
		idle_seconds: Option<i64>,
	) -> Result<Registration> {
		let scope = match actor.tenant_administrator() {
			Some(administrator) => TenancyScope::tenant(administrator.tenant())?,
			None => TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministration),
		};
		let (registration, identity) = db
			.atomic_with(outside, &scope, async |tx| {
				let administrator = actor.tenant_administrator();
				let policy = match administrator {
					Some(administrator) => Some(administrator.lock_policy(tx, false).await?),
					None => None,
				};
				// This read only names the identity to lock, which ranks before
				// the administrator's own rows (ADR 0256).
				let request = Self::objects()
					.filter(Self::field_id().eq(id))
					.all_with_db(tx)
					.await?
					.pop();
				let applicant = request
					.as_ref()
					.map(|request| (request.identity_id(), LockMode::Update));
				DashboardIdentity::lock_each(
					tx,
					applicant
						.into_iter()
						.chain(actor_identity(administrator, origin)),
				)
				.await?;
				if let Some(origin) = origin {
					origin.require_deployment_administrator(tx, true).await?;
				}
				let held = match (administrator, policy) {
					(Some(administrator), Some(policy)) => {
						Some((administrator, administrator.hold(tx, policy).await?))
					}
					_ => None,
				};
				let missing = || Error::Conflict("registration is no longer pending".into());
				let request = request.ok_or_else(missing)?;
				let audit = match held {
					Some((administrator, snapshot)) => {
						let candidate = DashboardIdentity::find(tx, request.identity_id()).await?;
						visible_to(administrator, &request, &candidate)?;
						Some((
							administrator,
							administrator.authorize(
								&snapshot,
								tenant_administration::REGISTRATION_REJECT,
								&id.to_string(),
								json!({"identity_id": candidate.id}),
							)?,
						))
					}
					None => None,
				};
				let mut row = Self::lock(tx, id).await?.ok_or_else(missing)?;
				let now = database_time(tx).await?;
				dashboard_rules::require_pending(&row.status, row.expires_at, now)?;
				row.status = "rejected".into();
				row.decided_at = Some(now);
				row.decision_actor = Some(actor.decision_actor());
				Self::objects().update_with_conn(tx, &row).await?;
				actor
					.record(
						tx,
						AdministrationEvent {
							action: tenant_administration::REGISTRATION_REJECT,
							identity: Some(row.identity_id()),
							registration: Some(id),
							mapping: None,
							// A Deployment Administrator's rejection still names the
							// Tenant an addressed request was for.
							tenant: administrator
								.map(TenantAdministrator::tenant)
								.or(row.tenant.as_deref()),
							subject: None,
							invitation: row.invitation_id,
						},
					)
					.await?;
				if let Some((administrator, audit)) = audit {
					administrator.append(tx, vec![audit]).await?;
				}
				let identity = row.identity_id();
				Ok((row.contract(), identity))
			})
			.await?;
		DashboardIdentity::enforce_identity_retention(outside, db, identity, idle_seconds).await?;
		Ok(registration)
	}
}

/// Locks `tenant`'s policy and reads it. A shared lock admits other Mappings
/// while excluding a policy replacement. (QuerySet currently exposes FOR UPDATE
/// only.)
pub(super) async fn lock_policy(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	lock: LockMode,
) -> Result<Snapshot> {
	let exclusive = matches!(lock, LockMode::Update);
	let query = Query::select()
		.column(Alias::new("revision"))
		.expr_as(
			Expr::col(Alias::new("document")).cast_as("text"),
			Alias::new("document"),
		)
		.from(Alias::new(AuthorizationBundle::table_name()))
		.and_where(
			Expr::col(Alias::new("tenant")).eq(reinhardt::query::Expr::value(tenant.to_owned())),
		)
		.to_owned();
	let waiting = if exclusive {
		Some(crate::database::authority_change::raise(tx, tenant).await?)
	} else {
		None
	};
	let row = crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::AuthorizationBundles,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		if exclusive {
			crate::database::lock_order::LockMode::Update
		} else {
			crate::database::lock_order::LockMode::Share
		},
		None,
		query,
		None,
	)
	.await;
	let row = match waiting {
		Some(waiting) => waiting.settle(tx, row).await?,
		None => row?,
	}
	.ok_or_else(|| Error::NotFound("authorization policy".into()))?;
	Ok(Snapshot {
		revision: row.try_get("revision")?,
		bundle: serde_json::from_str(&row.try_get::<String>("document")?)?,
	})
}

/// Maps `identity_id` to the user `subject` of `tenant`: it issues the
/// credential that anchors a policy lease and inserts the Mapping, or
/// re-enables the identity's disabled one. Approval and Demo Reservations
/// share it, each after its own authority checks, in the Tenant's scope and
/// under the policy and identity locks.
pub(super) async fn issue_mapping(
	tx: &mut AtomicTransaction,
	snapshot: &Snapshot,
	tenant: &str,
	subject: &str,
	identity_id: Uuid,
	token_hash: Vec<u8>,
	now: DateTime<Utc>,
) -> Result<Uuid> {
	dashboard_rules::require_user_mapping(snapshot, subject)?;
	crate::apps::identity::repositories::plan_connections::refuse_shared_holder(
		tx, tenant, subject,
	)
	.await?;
	// The secret never leaves the service; this record anchors a policy
	// lease and cannot be used as a bearer credential.
	let credential = AuthorizationCredential::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.subject(subject.to_owned())
		.token_hash(token_hash)
		.created_at(now)
		.expires_at(now + Duration::days(3650))
		.revoked_at(None)
		.issued_by("dashboard-oidc".to_owned())
		.mapping_id(None)
		.end_reason(None)
		.parent_id(None)
		.finish();
	AuthorizationCredential::objects()
		.create_with_conn(tx, &credential)
		.await?;
	let existing = DashboardMapping::objects()
		.filter(DashboardMapping::field_identity_id().eq(identity_id))
		.filter(DashboardMapping::field_tenant().eq(tenant.to_owned()))
		.filter(DashboardMapping::field_subject().eq(subject.to_owned()))
		.all_with_db(tx)
		.await?
		.pop();
	let mapping_id = if let Some(mapping) = existing {
		if mapping.enabled {
			return Err(Error::Conflict("identity already has this mapping".into()));
		}
		let assignments: Vec<FieldAssignment> = vec![
			(DashboardMapping::field_credential_id(), credential.id).into(),
			(DashboardMapping::field_enabled(), true).into(),
			(
				DashboardMapping::field_revision(),
				dashboard_rules::next_revision(mapping.revision)?,
			)
				.into(),
		];
		DashboardMapping::objects()
			.filter(DashboardMapping::field_id().eq(mapping.id))
			.update_fields_with_conn(tx, assignments)
			.await?;
		mapping.id
	} else {
		// Preserve a conflict result for concurrent approvals for the same
		// identity, including approvals of different registration records.
		let id = Uuid::new_v4();
		let (sql, values) = Query::insert()
			.into_table(Alias::new(DashboardMapping::table_name()))
			.columns(["id", "identity_id", "tenant", "subject", "credential_id"].map(Alias::new))
			.values_panic([
				IntoValue::into_value(id),
				IntoValue::into_value(identity_id),
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(subject.to_owned()),
				IntoValue::into_value(credential.id),
			])
			.on_conflict(
				OnConflict::columns(["identity_id", "tenant", "subject"])
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		if TransactionExecutor::execute(tx, &sql, convert_values(values))
			.await?
			.rows_affected
			!= 1
		{
			return Err(Error::Conflict("identity already has this mapping".into()));
		}
		id
	};
	Ok(mapping_id)
}

/// The External Identity an administrator acts as, and the mode in which the
/// check of its authority holds it.
fn actor_identity(
	administrator: Option<&TenantAdministrator>,
	origin: Option<&crate::dashboard_auth::BrowserOrigin>,
) -> Option<(Uuid, LockMode)> {
	administrator
		.map(|administrator| (administrator.identity_id, LockMode::KeyShare))
		.or_else(|| origin.map(|origin| (origin.identity_id, LockMode::Share)))
}

/// A Tenant Administrator sees only Registration Requests addressed to its
/// Tenant from identities that may be mapped into it, and never acts on its own
/// External Identity.
pub(super) fn visible_to(
	administrator: &TenantAdministrator,
	registration: &DashboardRegistrationRequest,
	identity: &DashboardIdentity,
) -> Result<()> {
	if !administrator.sees(registration, identity) || identity.id == administrator.identity_id {
		return Err(Error::NotFound("registration".into()));
	}
	Ok(())
}

impl DashboardIdentity {
	/// Locks several identities in the one order that cannot deadlock, each in
	/// the strongest mode asked for it, and returns those that exist. A caller
	/// locks the administrator with the person it decides about, because the
	/// administrator's own check locks its identity again (ADR 0256).
	pub(crate) async fn lock_each(
		tx: &mut AtomicTransaction,
		wanted: impl IntoIterator<Item = (Uuid, LockMode)>,
	) -> Result<BTreeMap<Uuid, Self>> {
		let mut modes = BTreeMap::new();
		for (id, mode) in wanted {
			let strongest = modes.entry(id).or_insert(mode);
			*strongest = mode.max(*strongest);
		}
		let mut locked = BTreeMap::new();
		for (id, mode) in modes {
			let row = crate::database::lock_order::queries::query_optional_model::<Self>(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				mode,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Self::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_owned(),
			)
			.await?;
			if let Some(row) = row {
				locked.insert(id, row);
			}
		}
		Ok(locked)
	}

	/// Clears Display Attributes once the External Identity has no retention basis.
	///
	/// Authority (an enabled Mapping or Deployment Administrator grant) or an unexpired pending
	/// Registration Request retains them. A live session or a sign-in within
	/// [`RECENT_SIGN_IN`] retains them only when it began after the latest
	/// Registration Request ended, so rejection and expiry still clear the
	/// attributes the request showed, while a fresh sign-in keeps its newly
	/// verified claims. `idle_seconds` is the browser session idle limit, or
	/// `None` when dashboard sign-in is not configured: then no session is usable
	/// or still starting, so neither sessions nor recent sign-ins retain them.
	/// Callers hold no other identity lock, or only this one.
	pub(crate) async fn clear_display_without_basis<E: OrmExecutor + TransactionExecutor>(
		db: &mut E,
		identity: Uuid,
		idle_seconds: Option<i64>,
	) -> Result<()> {
		let Some(row) = crate::database::lock_order::queries::query_optional_model::<Self>(
			db,
			crate::database::lock_order::LockResource::DashboardIdentities,
			vec![crate::database::lock_order::LockKey::Uuid(identity)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(identity)))
				.to_owned(),
		)
		.await?
		else {
			return Ok(());
		};
		if row.verified_email.is_none() && row.display_name.is_none() {
			return Ok(());
		}
		if row.disabled_at.is_none() && Self::retains_display(db, &row, idle_seconds).await? {
			return Ok(());
		}
		let assignments: Vec<FieldAssignment> = vec![
			(Self::field_verified_email(), None::<String>).into(),
			(Self::field_display_name(), None::<String>).into(),
		];
		Self::objects()
			.filter(Self::field_id().eq(identity))
			.update_fields_with_conn(db, assignments)
			.await?;
		Ok(())
	}

	async fn retains_display<E: OrmExecutor + TransactionExecutor>(
		db: &mut E,
		row: &Self,
		idle_seconds: Option<i64>,
	) -> Result<bool> {
		if DashboardMapping::objects()
			.filter(DashboardMapping::field_identity_id().eq(row.id))
			.filter(DashboardMapping::field_enabled().eq(true))
			.exists_with_db(db)
			.await? || DashboardDeploymentAdministratorGrant::objects()
			.filter(DashboardDeploymentAdministratorGrant::field_identity_id().eq(row.id))
			.filter(DashboardDeploymentAdministratorGrant::field_enabled().eq(true))
			.exists_with_db(db)
			.await?
		{
			return Ok(true);
		}
		let now = database_time(db).await?;
		// Every pending request retains them, including one made with an
		// Invitation, which its Tenant's administrators recognize the person by.
		if DashboardRegistrationRequest::pending_of_any(db, row.id, now).await? {
			return Ok(true);
		}
		let ended = DashboardRegistrationRequest::latest_end_of_any(db, row.id).await?;
		let after_request = |at: DateTime<Utc>| ended.is_none_or(|ended| at >= ended);
		// Without dashboard sign-in no session is usable, and none can still be starting.
		let Some(idle_seconds) = idle_seconds else {
			return Ok(false);
		};
		if row
			.display_observed_at
			.is_some_and(|observed| observed > now - RECENT_SIGN_IN && after_request(observed))
		{
			return Ok(true);
		}
		// Evaluate the complete retention predicate in PostgreSQL. An identity can
		// have arbitrarily many expired or idle sessions, so loading them all here
		// would let a sign-in consume unbounded memory before finding a live one.
		let mut sessions = Query::select();
		sessions
			.expr(Expr::value(1_i32))
			.from(Alias::new(DashboardSession::table_name()))
			.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(row.id)))
			.and_where(Expr::col(Alias::new("revoked_at")).is_null())
			.and_where(Expr::col(Alias::new("expires_at")).gt(Expr::value(now)))
			.and_where(Expr::col(Alias::new("last_activity_at")).gt(
				SimpleExpr::CustomWithExpr(
					"?::timestamptz - make_interval(secs => coalesce(desktop_idle_seconds::double precision, ?))".into(),
					vec![Expr::value(now).into(), Expr::value(idle_seconds as f64).into()],
				),
			))
			.limit(1);
		if let Some(ended) = ended {
			sessions.and_where(Expr::col(Alias::new("created_at")).gte(Expr::value(ended)));
		}
		let (sql, values) = sessions.build(PostgresQueryBuilder);
		Ok(
			TransactionExecutor::fetch_optional(db, &sql, convert_values(values))
				.await?
				.is_some(),
		)
	}

	/// Expires overdue Registration Requests and enforces display retention.
	///
	/// Each External Identity is handled in its own transaction, locked in id order,
	/// and rechecked under that lock, so a concurrent sign-in either commits first
	/// and is seen, or waits and overwrites the cleared attributes afterwards.
	/// Enabled authority is rechecked there too; skipping it here only avoids
	/// locking every mapped External Identity on each pass. `idle_seconds` follows
	/// [`Self::clear_display_without_basis`].
	pub(crate) async fn enforce_display_retention(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		idle_seconds: Option<i64>,
	) -> Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		let candidates = db
			.atomic_with(outside, &scope, async |tx| {
				let now = database_time(tx).await?;
				let mut authorized: BTreeSet<Uuid> = DashboardMapping::objects()
					.filter(DashboardMapping::field_enabled().eq(true))
					.all_with_db(tx)
					.await?
					.into_iter()
					.map(|row| row.identity_id)
					.collect();
				authorized.extend(
					DashboardDeploymentAdministratorGrant::objects()
						.filter(DashboardDeploymentAdministratorGrant::field_enabled().eq(true))
						.all_with_db(tx)
						.await?
						.into_iter()
						.map(|row| row.identity_id()),
				);
				let mut ids = BTreeSet::new();
				for shown in [
					Self::field_verified_email().is_not_null(),
					Self::field_display_name().is_not_null(),
				] {
					ids.extend(
						Self::objects()
							.filter(shown)
							.all_with_db(tx)
							.await?
							.into_iter()
							.filter(|row| {
								row.disabled_at.is_some() || !authorized.contains(&row.id)
							})
							.map(|row| row.id),
					);
				}
				ids.extend(
					DashboardRegistrationRequest::objects()
						.filter(DashboardRegistrationRequest::field_status().eq("pending"))
						.filter(DashboardRegistrationRequest::field_expires_at().lte(now))
						.all_with_db(tx)
						.await?
						.into_iter()
						.map(|row| row.identity_id()),
				);
				Ok::<_, Error>(ids)
			})
			.await?;
		for identity in candidates {
			Self::enforce_identity_retention(outside, db, identity, idle_seconds).await?;
		}
		Ok(())
	}

	/// Applies [`Self::enforce_display_retention`] to one External Identity.
	/// Retention reads the identity's Mappings in every Tenant.
	#[tracing::instrument(skip_all)]
	pub(crate) async fn enforce_identity_retention(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		identity: Uuid,
		idle_seconds: Option<i64>,
	) -> Result<()> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		db.atomic_with(outside, &scope, async |tx| {
			let row = Self::objects()
				.filter(Self::field_id().eq(identity))
				.all_with_db(tx)
				.await?
				.pop();
			let Some(row) = row else { return Ok(()) };
			let now = database_time(tx).await?;
			let overdue = DashboardRegistrationRequest::objects()
				.filter(DashboardRegistrationRequest::field_identity_id().eq(identity))
				.filter(DashboardRegistrationRequest::field_status().eq("pending"))
				.filter(DashboardRegistrationRequest::field_expires_at().lte(now))
				.exists_with_db(tx)
				.await?;
			let display_absent = row.verified_email.is_none() && row.display_name.is_none();
			if !overdue
				&& (display_absent
					|| (row.disabled_at.is_none()
						&& Self::retains_display(tx, &row, idle_seconds).await?))
			{
				return Ok(());
			}
			// Expiry and erasure are rechecked under the existing exclusive lock.
			let lock_started = std::time::Instant::now();
			crate::database::lock_order::query_optional(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::Uuid(identity)],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new(Self::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(identity)))
					.to_owned(),
				None,
			)
			.await?;
			tracing::debug!(
				wait_ms = lock_started.elapsed().as_millis() as u64,
				"dashboard identity retention lock acquired"
			);
			let now = database_time(tx).await?;
			DashboardRegistrationRequest::objects()
				.filter(DashboardRegistrationRequest::field_identity_id().eq(identity))
				.filter(DashboardRegistrationRequest::field_status().eq("pending"))
				.filter(DashboardRegistrationRequest::field_expires_at().lte(now))
				.update_fields_with_conn(
					tx,
					[(
						DashboardRegistrationRequest::field_status(),
						"expired".to_owned(),
					)],
				)
				.await?;
			Self::clear_display_without_basis(tx, identity, idle_seconds).await
		})
		.await
	}

	/// Performs a Deployment Administrator's Display Erasure, keeping the first erasure's trace.
	pub(crate) async fn erase_display(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		origin: Option<&crate::dashboard_auth::BrowserOrigin>,
		actor: String,
	) -> Result<IdentityView> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let mut locked = Self::lock_each(
				tx,
				std::iter::once((id, LockMode::Update)).chain(actor_identity(None, origin)),
			)
			.await?;
			if let Some(origin) = origin {
				origin.require_deployment_administrator(tx, true).await?;
			}
			let mut row = locked
				.remove(&id)
				.ok_or_else(|| Error::NotFound("identity".into()))?;
			if row.display_erased_at.is_none() {
				row.display_erased_at = Some(database_time(tx).await?);
				row.display_erased_by = Some(actor);
			}
			row.verified_email = None;
			row.display_name = None;
			Self::objects().update_with_conn(tx, &row).await?;
			Ok(row.contract())
		})
		.await
	}
	pub(crate) fn contract(self) -> IdentityView {
		IdentityView {
			id: self.id,
			issuer: self.issuer,
			subject: self.subject,
			verified_email: self.verified_email,
			display_name: self.display_name,
			disabled_at: self.disabled_at,
			display_erased_at: self.display_erased_at,
			display_erased_by: self.display_erased_by,
		}
	}

	pub(crate) async fn find<E: OrmExecutor>(db: &mut E, id: Uuid) -> Result<Self> {
		Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_db(db)
			.await?
			.pop()
			.ok_or_else(|| Error::NotFound("identity".into()))
	}

	pub(crate) async fn page<E: OrmExecutor>(db: &mut E, offset: u64) -> Result<Vec<IdentityView>> {
		Ok(Self::objects()
			.all()
			.order_by(&["subject", "id"])
			.limit(200)
			.offset(offset as usize)
			.all_with_db(db)
			.await?
			.into_iter()
			.map(Self::contract)
			.collect())
	}

	pub(crate) async fn restore<E: OrmExecutor>(
		db: &mut E,
		id: Uuid,
		checked_at: DateTime<Utc>,
	) -> Result<()> {
		let checked_at = crate::database::postgres_timestamp(checked_at);
		let assignments: Vec<FieldAssignment> = vec![
			(Self::field_disabled_at(), None::<DateTime<Utc>>).into(),
			(Self::field_last_valid_at(), Some(checked_at)).into(),
		];
		let changed = Self::objects()
			.filter(Self::field_id().eq(id))
			.filter(Self::field_disabled_at().is_not_null())
			.update_fields_with_conn(db, assignments)
			.await?;
		if changed != 1 {
			return Err(Error::Conflict("identity status changed".into()));
		}
		Ok(())
	}

	pub(crate) async fn restore_common<E: OrmExecutor + TransactionExecutor>(
		db: &mut E,
		id: Uuid,
		checked_at: DateTime<Utc>,
	) -> Result<()> {
		// Lock/update Runs before the Identity, matching worker control order.
		// Local disabled_at still refuses new admissions. The conditional
		// restore rolls the transaction back if another restore won meanwhile.
		super::DashboardExecutionOrigin::pause_local_retirement(db, id).await?;
		Self::restore(db, id, checked_at).await
	}
}

#[cfg(test)]
#[path = "../tests/database_timestamps.rs"]
mod timestamp_tests;

impl DashboardMapping {
	pub(crate) async fn find<E: OrmExecutor>(db: &mut E, id: Uuid) -> Result<Option<Self>> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_db(db)
			.await?
			.pop())
	}

	/// The Tenant of a Mapping, found in a read-only Deployment Scope.
	pub(crate) async fn tenant_of(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
	) -> Result<Option<String>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministratorList);
		db.atomic_with(outside, &scope, async |tx| {
			Ok(Self::find(tx, id).await?.map(|mapping| mapping.tenant))
		})
		.await
	}

	pub(crate) async fn page<E: OrmExecutor>(db: &mut E, offset: u64) -> Result<Vec<AdminMapping>> {
		Ok(Self::objects()
			.all()
			.order_by(&["tenant", "subject", "id"])
			.limit(200)
			.offset(offset as usize)
			.all_with_db(db)
			.await?
			.into_iter()
			.map(|row| AdminMapping {
				id: row.id,
				identity_id: row.identity_id(),
				tenant: row.tenant,
				subject: row.subject,
				enabled: row.enabled,
				revision: row.revision,
			})
			.collect())
	}

	/// A Tenant Administrator disables only another External Identity's Mapping
	/// in its own Tenant.
	///
	/// The change runs in the Mapping's Tenant scope. A Deployment
	/// Administrator names only the Mapping, so a read-only lookup finds its
	/// Tenant first, and the change rechecks it.
	pub(crate) async fn disable(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		revision: i64,
		actor: &AdministrationActor,
		origin: Option<&crate::dashboard_auth::BrowserOrigin>,
	) -> Result<()> {
		let tenant = match actor.tenant_administrator() {
			Some(administrator) => administrator.tenant().to_owned(),
			None => Self::tenant_of(outside, db, id)
				.await?
				.ok_or_else(|| Error::Conflict("mapping revision changed".into()))?,
		};
		let scope = TenancyScope::tenant(&tenant)?;
		let exclusive = match actor.tenant_administrator() {
			Some(administrator) => {
				administrator
					.may_change(outside, db, tenant_administration::MAPPING_DISABLE)
					.await?
			}
			None => true,
		};
		db.atomic_with(outside, &scope, async |tx| {
			let administrator = actor.tenant_administrator();
			// A Tenant Administrator raises the flag of an Authority Change with
			// its exclusive policy lock, which also serializes two administrators
			// disabling each other's Mappings. A Deployment Administrator takes no
			// policy lock, but the credentials it waits for are held by running
			// work all the same (Subject Credential revocation is an Authority
			// Change, ADR 0121).
			let (policy, waiting) = match administrator {
				Some(administrator) => {
					(Some(administrator.lock_policy(tx, exclusive).await?), None)
				}
				None => (
					None,
					Some(crate::database::authority_change::raise(tx, &tenant).await?),
				),
			};
			let target = Self::find(tx, id)
				.await?
				.filter(|mapping| mapping.tenant == tenant);
			// The rows to change come before the administrator's own, and its
			// own credential in one ascending set with theirs (ADR 0256).
			let locked = async {
				DashboardIdentity::lock_each(tx, actor_identity(administrator, origin)).await?;
				match &target {
					// Without `exclusive` the decision below is a refusal.
					Some(target) if exclusive && target.enabled && target.revision == revision => {
						let own =
							administrator.map(|administrator| administrator.identity.credential_id);
						target.lock_credentials(tx, own).await.map(Some)
					}
					_ => Ok(None),
				}
			}
			.await;
			let credentials = match waiting {
				Some(waiting) => waiting.settle(tx, locked).await?,
				None => locked?,
			};
			if let Some(origin) = origin {
				origin.require_deployment_administrator(tx, true).await?;
			}
			let mut audit = None;
			if let (Some(administrator), Some(policy)) = (administrator, policy) {
				let snapshot = administrator
					.hold_change(
						tx,
						policy,
						exclusive,
						tenant_administration::MAPPING_DISABLE,
					)
					.await?;
				let target = target
					.as_ref()
					.ok_or_else(|| Error::NotFound("mapping".into()))?;
				if target.identity_id() == administrator.identity_id {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
				let decided = administrator.authorize(
					&snapshot,
					tenant_administration::MAPPING_DISABLE,
					&id.to_string(),
					json!({"identity_id": target.identity_id(), "subject": target.subject}),
				)?;
				administrator
					.require_remaining_administrator(tx, &snapshot.bundle, Some(id))
					.await?;
				audit = Some((administrator, decided));
			}
			let (Some(mapping), Some(credentials)) = (target, credentials) else {
				return Err(Error::Conflict("mapping revision changed".into()));
			};
			mapping
				.disable_in(
					tx,
					credentials,
					tenant_administration::MAPPING_DISABLE,
					actor,
				)
				.await?;
			if let Some((administrator, audit)) = audit {
				administrator.append(tx, vec![audit]).await?;
			}
			Ok(())
		})
		.await
	}

	/// Locks this Mapping's credential, the ones issued through it and `own`,
	/// the credential of whoever disables it. Execution leases always lock the
	/// credential before the Mapping, and credentials lock in ascending order,
	/// so they are collected unlocked first.
	pub(crate) async fn lock_credentials(
		&self,
		tx: &mut AtomicTransaction,
		own: Option<Uuid>,
	) -> Result<Vec<AuthorizationCredential>> {
		let issued: Vec<Uuid> = AuthorizationCredential::objects()
			.filter(AuthorizationCredential::field_mapping_id().eq(Some(self.id)))
			.filter(AuthorizationCredential::field_revoked_at().is_null())
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|row| row.id)
			.collect();
		let ids = crate::database::lock_order::SortedIds::new(
			std::iter::once(self.credential_id())
				.chain(issued)
				.chain(own),
		);
		crate::database::lock_order::queries::query_all_models::<AuthorizationCredential>(
			tx,
			crate::database::lock_order::LockResource::AuthorizationCredentials,
			ids.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::Update,
			None,
			// orm-query-exception: locks the rows in key order
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(AuthorizationCredential::table_name()))
				.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
				.order_by(Alias::new("id"), Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await
	}

	/// Disables this enabled Mapping, revokes its `credentials`, which the
	/// caller took with [`Self::lock_credentials`], and records `action`, in the
	/// caller's transaction, which has checked the authority.
	pub(crate) async fn disable_in(
		self,
		tx: &mut AtomicTransaction,
		credentials: Vec<AuthorizationCredential>,
		action: &str,
		actor: &AdministrationActor,
	) -> Result<()> {
		let (id, revision) = (self.id, self.revision);
		let own_id = self.credential_id();
		let mut credential = None;
		let mut issued = Vec::new();
		for row in credentials {
			if row.id == own_id {
				credential = Some(row);
			} else if row.mapping_id == Some(id) && row.revoked_at.is_none() {
				issued.push(row);
			}
		}
		let credential = credential.ok_or_else(|| Error::NotFound("credential".into()))?;
		let assignments: Vec<FieldAssignment> = vec![
			(Self::field_enabled(), false).into(),
			(
				Self::field_revision(),
				dashboard_rules::next_revision(revision)?,
			)
				.into(),
		];
		let changed = Self::objects()
			.filter(Self::field_id().eq(id))
			.filter(Self::field_enabled().eq(true))
			.filter(Self::field_revision().eq(revision))
			.filter(Self::field_credential_id().eq(credential.id))
			.update_fields_with_conn(tx, assignments)
			.await?;
		if changed != 1 {
			return Err(Error::Conflict("mapping revision changed".into()));
		}
		let revoked_at = database_time(tx).await?;
		let own = credential.revoked_at.is_none().then_some(credential);
		for mut credential in own.into_iter().chain(issued) {
			credential.revoked_at = Some(revoked_at);
			credential.end_reason = Some("mapping_disabled".into());
			AuthorizationCredential::objects()
				.update_with_conn(tx, &credential)
				.await?;
		}
		// The person's Schedules stop with their Mapping and wait for a
		// successor; nobody runs them in their name (#557, ADR 0134).
		crate::apps::workspaces::services::duties::stop_for_requester(
			tx,
			&self.tenant,
			&self.subject,
		)
		.await?;
		actor
			.record(
				tx,
				AdministrationEvent {
					action,
					identity: Some(self.identity_id()),
					registration: None,
					mapping: Some(id),
					tenant: Some(&self.tenant),
					subject: Some(&self.subject),
					invitation: None,
				},
			)
			.await
	}
}

impl DashboardDeploymentAdministratorGrant {
	pub(crate) fn contract(self) -> DeploymentAdministratorGrant {
		DeploymentAdministratorGrant {
			identity_id: self.identity_id(),
			enabled: self.enabled,
			revision: self.revision,
		}
	}

	pub(crate) async fn list<E: OrmExecutor>(
		db: &mut E,
	) -> Result<Vec<DeploymentAdministratorGrant>> {
		Ok(Self::objects()
			.all()
			.order_by(&["identity_id"])
			.all_with_db(db)
			.await?
			.into_iter()
			.map(Self::contract)
			.collect())
	}

	pub(crate) async fn change_enabled(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		identity: Uuid,
		origin: Option<&crate::dashboard_auth::BrowserOrigin>,
		enabled: bool,
		revision: i64,
	) -> Result<DeploymentAdministratorGrant> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let mut locked = DashboardIdentity::lock_each(
				tx,
				std::iter::once((identity, LockMode::Update)).chain(actor_identity(None, origin)),
			)
			.await?;
			if let Some(origin) = origin {
				origin.require_deployment_administrator(tx, true).await?;
			}
			let identity = locked
				.remove(&identity)
				.ok_or_else(|| Error::NotFound("identity".into()))?;
			Self::apply_enabled(tx, identity, enabled, revision).await
		})
		.await
	}

	/// [`Self::change_enabled`] for Host Access, in the caller's transaction.
	pub(crate) async fn change_enabled_in(
		tx: &mut AtomicTransaction,
		identity: Uuid,
		enabled: bool,
		revision: i64,
	) -> Result<DeploymentAdministratorGrant> {
		let identity = DashboardIdentity::lock_each(tx, [(identity, LockMode::Update)])
			.await?
			.remove(&identity)
			.ok_or_else(|| Error::NotFound("identity".into()))?;
		Self::apply_enabled(tx, identity, enabled, revision).await
	}

	/// Changes the grant of an identity the caller holds for update.
	async fn apply_enabled(
		tx: &mut AtomicTransaction,
		identity: DashboardIdentity,
		enabled: bool,
		revision: i64,
	) -> Result<DeploymentAdministratorGrant> {
		if enabled && identity.disabled_at.is_some() {
			return Err(Error::Conflict(
				"the identity of this grant is disabled".into(),
			));
		}
		let existing = Self::objects()
			.filter(Self::field_identity_id().eq(identity.id))
			.all_with_db(tx)
			.await?
			.pop();
		let grant = if let Some(mut grant) = existing {
			if grant.revision != revision {
				return Err(Error::Conflict(
					"Deployment Administrator grant revision changed".into(),
				));
			}
			grant.enabled = enabled;
			grant.revision = dashboard_rules::next_revision(grant.revision)?;
			Self::objects().update_with_conn(tx, &grant).await?
		} else {
			if revision != 0 {
				return Err(Error::Conflict(
					"Deployment Administrator grant revision changed".into(),
				));
			}
			let grant = Self::build()
				.identity_id(identity.id)
				.enabled(enabled)
				.revision(1)
				.finish();
			Self::objects().create_with_conn(tx, &grant).await?
		};
		Ok(grant.contract())
	}
}

use reinhardt::query::IntoValue;
