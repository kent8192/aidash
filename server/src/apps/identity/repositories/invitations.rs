//! Invitations: single-use, expiring links that let whoever opens them make a
//! Registration Request addressed to the inviting Tenant. Only a digest of the
//! secret is stored; the secret is shown once, when the Invitation is issued.
use crate::apps::identity::models::{
	AdministrationActor, AdministrationEvent, DashboardIdentity, DashboardMapping,
	DashboardRegistrationRequest, TenantInvitation, database_time,
};
use crate::apps::identity::services::identity::HttpSession;
use crate::apps::identity::services::oidc::{digest, random_secret};
use crate::{Error, Result};
use aidash_domain::identity::tenancy::invitation::MAX_ACTIVE;
use aidash_domain::identity::tenant_administration::{
	INVITATION_CREATE, INVITATION_REVOKE, assignable_groups,
};
use aidash_domain::policy::PolicyBundle;
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::orm::{AtomicTransaction, Json, Model};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The groups an Invitation proposes: those the issuer named, which must be
/// Assignable Groups, or `members` when it is one.
pub(crate) fn proposed_groups(
	bundle: &PolicyBundle,
	requested: Option<BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
	let assignable = assignable_groups(bundle);
	match requested {
		Some(groups) => {
			if let Some(group) = groups.iter().find(|group| !assignable.contains(*group)) {
				return Err(Error::Invalid(format!("not an Assignable Group: {group}")));
			}
			Ok(groups)
		}
		None => Ok(assignable
			.into_iter()
			.filter(|group| group == aidash_domain::identity::tenancy::MEMBERS)
			.collect()),
	}
}

fn groups_of(invitation: &TenantInvitation) -> BTreeSet<String> {
	serde_json::from_value(invitation.groups.0.clone()).unwrap_or_default()
}

/// What an issued Invitation shows its issuer once.
pub(crate) struct Issued {
	pub invitation: TenantInvitation,
	pub groups: BTreeSet<String>,
	pub secret: String,
}

pub(crate) async fn issue(
	tx: &mut AtomicTransaction,
	tenant: &str,
	groups: BTreeSet<String>,
	lifetime: Duration,
	issuer: &AdministrationActor,
	join_directly: bool,
) -> Result<Issued> {
	// Serializes this Tenant's issues, so concurrent ones at the limit cannot
	// all pass the count below.
	lock_issues(tx, tenant).await?;
	let now = database_time(tx).await?;
	let active = TenantInvitation::objects()
		.filter(TenantInvitation::field_tenant().eq(tenant.to_owned()))
		.filter(TenantInvitation::field_revoked_at().is_null())
		.filter(TenantInvitation::field_redeemed_at().is_null())
		.filter(TenantInvitation::field_expires_at().gt(now))
		.count_with_db(tx)
		.await?;
	if active >= MAX_ACTIVE {
		return Err(Error::Conflict(format!(
			"a Tenant may have at most {MAX_ACTIVE} active Invitations"
		)));
	}
	let secret = random_secret();
	let (kind, identity) = issuer.kind_and_identity();
	let invitation = TenantInvitation::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.token_hash(digest(&secret))
		.groups(Json(serde_json::to_value(&groups)?))
		.created_at(now)
		.expires_at(now + lifetime)
		.issued_by_kind(kind.to_owned())
		.issued_by_identity(identity)
		.issued_by_mapping(
			issuer
				.tenant_administrator()
				.map(|administrator| administrator.mapping_id),
		)
		.join_directly(join_directly)
		.revoked_at(None)
		.redeemed_at(None)
		.redeemed_by(None)
		.registration_id(None)
		.finish();
	TenantInvitation::objects()
		.create_with_conn(tx, &invitation)
		.await?;
	issuer
		.record(
			tx,
			AdministrationEvent {
				action: INVITATION_CREATE,
				identity: None,
				registration: None,
				mapping: None,
				tenant: Some(tenant),
				subject: None,
				invitation: Some(invitation.id),
			},
		)
		.await?;
	Ok(Issued {
		invitation,
		groups,
		secret,
	})
}

/// The Tenant's Invitations, newest first: every one still active, which is
/// at most [`MAX_ACTIVE`], and the newest 200 of its history, so a long
/// history never hides a link that can still be redeemed or revoked.
pub(crate) async fn list(
	tx: &mut AtomicTransaction,
	tenant: &str,
) -> Result<Vec<TenantInvitation>> {
	let now = database_time(tx).await?;
	let mut invitations = TenantInvitation::objects()
		.filter(TenantInvitation::field_tenant().eq(tenant.to_owned()))
		.filter(TenantInvitation::field_revoked_at().is_null())
		.filter(TenantInvitation::field_redeemed_at().is_null())
		.filter(TenantInvitation::field_expires_at().gt(now))
		.all_with_db(tx)
		.await?;
	let history = TenantInvitation::objects()
		.filter(TenantInvitation::field_tenant().eq(tenant.to_owned()))
		.order_by(&["-created_at", "id"])
		.limit(200)
		.all_with_db(tx)
		.await?;
	let active: BTreeSet<Uuid> = invitations.iter().map(|invitation| invitation.id).collect();
	invitations.extend(
		history
			.into_iter()
			.filter(|invitation| !active.contains(&invitation.id)),
	);
	invitations.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
	Ok(invitations)
}

/// Advisory lock namespace serializing one Tenant's Invitation issues.
const ISSUE_LOCK: i64 = 23_800_239;

async fn lock_issues(tx: &mut AtomicTransaction, tenant: &str) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockResource};
	use reinhardt::query::{Expr, IntoIden, SimpleExpr};
	lock_order::advisory_xact(
		tx,
		LockResource::AdvisoryInvitation,
		LockKey::Text(tenant.to_owned()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(tenant).into(), Expr::value(ISSUE_LOCK).into()],
		)],
	)
	.await
}

pub(crate) async fn revoke(
	tx: &mut AtomicTransaction,
	tenant: &str,
	id: Uuid,
	actor: &AdministrationActor,
) -> Result<TenantInvitation> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Query};
	let mut invitation = lock_order::queries::query_optional_model::<TenantInvitation>(
		tx,
		LockResource::TenantInvitations,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		None,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(TenantInvitation::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.to_owned(),
	)
	.await?
	.ok_or_else(|| Error::NotFound("invitation".into()))?;
	if invitation.redeemed_at.is_some() || invitation.revoked_at.is_some() {
		return Err(Error::Conflict(
			"the Invitation was already used or revoked".into(),
		));
	}
	invitation.revoked_at = Some(database_time(tx).await?);
	TenantInvitation::objects()
		.update_with_conn(tx, &invitation)
		.await?;
	actor
		.record(
			tx,
			AdministrationEvent {
				action: INVITATION_REVOKE,
				identity: None,
				registration: None,
				mapping: None,
				tenant: Some(tenant),
				subject: None,
				invitation: Some(id),
			},
		)
		.await?;
	Ok(invitation)
}

/// The usable Invitation of `tenant` with this secret, locked when `lock`.
/// Expired, revoked and spent links are all simply absent.
pub(crate) async fn usable(
	tx: &mut AtomicTransaction,
	tenant: &str,
	secret: &str,
	lock: bool,
) -> Result<Option<TenantInvitation>> {
	let now = database_time(tx).await?;
	let query = TenantInvitation::objects()
		.filter(TenantInvitation::field_tenant().eq(tenant.to_owned()))
		.filter(TenantInvitation::field_token_hash().eq(digest(secret)))
		.filter(TenantInvitation::field_revoked_at().is_null())
		.filter(TenantInvitation::field_redeemed_at().is_null())
		.filter(TenantInvitation::field_expires_at().gt(now));
	if lock {
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Query};
		let token_hash = digest(secret);
		return lock_order::queries::query_optional_model::<TenantInvitation>(
			tx,
			LockResource::TenantInvitations,
			vec![LockKey::Text(
				token_hash
					.iter()
					.map(|byte| format!("{byte:02x}"))
					.collect::<String>(),
			)],
			LockMode::Update,
			None,
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new(TenantInvitation::table_name()))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
				.and_where(Expr::col("token_hash").eq(Expr::value(token_hash)))
				.and_where(Expr::col("revoked_at").is_null())
				.and_where(Expr::col("redeemed_at").is_null())
				.and_where(Expr::col("expires_at").gt(Expr::value(now)))
				.to_owned(),
		)
		.await;
	}
	let rows = query.all_with_db(tx).await?;
	Ok(rows.into_iter().next())
}

/// Spends `invitation` on a new Registration Request addressed to its Tenant,
/// for the identity signed in to `session`. An identity already mapped into
/// the Tenant, or already waiting for it, leaves the link unspent.
pub(crate) async fn redeem(
	tx: &mut AtomicTransaction,
	mut invitation: TenantInvitation,
	session: &HttpSession,
	registration_id: Uuid,
) -> Result<DashboardRegistrationRequest> {
	let identity = session.identity_id;
	// An approval maps the identity under this row lock, so taking it before
	// the membership check means one committing meanwhile is seen here and
	// the link stays unspent. `open_addressed` takes the same lock again.
	{
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::query::{Alias, Expr, ExprTrait, Query};
		lock_order::query_optional(
			tx,
			LockResource::DashboardIdentities,
			vec![LockKey::Uuid(identity)],
			LockMode::Update,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(DashboardIdentity::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(identity)))
				.to_owned(),
			None,
		)
		.await?;
	}
	// The session, after the identity as at the write boundary: a logout
	// committing meanwhile waits, or is seen here and spends nothing.
	session.current(tx, true).await?;
	if DashboardMapping::objects()
		.filter(DashboardMapping::field_identity_id().eq(identity))
		.filter(DashboardMapping::field_tenant().eq(invitation.tenant.clone()))
		.filter(DashboardMapping::field_enabled().eq(true))
		.exists_with_db(tx)
		.await?
	{
		return Err(Error::Conflict("already a member of this Tenant".into()));
	}
	let registration = DashboardRegistrationRequest::open_addressed(
		tx,
		identity,
		&invitation.tenant,
		Some(invitation.id),
		registration_id,
	)
	.await?;
	invitation.redeemed_at = Some(registration.created_at);
	invitation.redeemed_by = Some(identity);
	invitation.registration_id = Some(registration.id);
	TenantInvitation::objects()
		.update_with_conn(tx, &invitation)
		.await?;
	AdministrationActor::Identity {
		identity,
		mapping: None,
	}
	.record(
		tx,
		AdministrationEvent {
			action: "invitation.redeem",
			identity: Some(identity),
			registration: Some(registration.id),
			mapping: None,
			tenant: Some(&invitation.tenant),
			subject: None,
			invitation: Some(invitation.id),
		},
	)
	.await?;
	Ok(registration)
}

/// The groups `invitation` proposed, for pre-filling its approval.
pub(crate) fn proposed(invitation: &TenantInvitation) -> BTreeSet<String> {
	groups_of(invitation)
}

/// The state an issuer sees for each Invitation.
pub(crate) fn state(invitation: &TenantInvitation, now: DateTime<Utc>) -> &'static str {
	if invitation.redeemed_at.is_some() {
		"redeemed"
	} else if invitation.revoked_at.is_some() {
		"revoked"
	} else if invitation.expires_at <= now {
		"expired"
	} else {
		"active"
	}
}
