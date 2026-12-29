#[path = "origin_checks.rs"]
mod origin_checks;
use super::{Authorization, Snapshot};
use crate::apps::identity::models::{
	AuthorizationBundle, AuthorizationCredential, DashboardSession,
};
use crate::apps::identity::services::{credential_cells, subject_credential_command::Host};
use crate::database::cells::{CellRole, CrossCellPlan, CrossCellPrepared};
use crate::database::native::{Opening, ended, with_disposal_fence};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::identity::credentials;
use aidash_domain::tenancy::TenantName;
use chrono::{DateTime, Utc};
pub(crate) use origin_checks::OriginChecks;
use reinhardt::DiError;
use reinhardt::DiResult;
use reinhardt::Injectable;
use reinhardt::InjectionContext;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{Alias, Condition, Expr, PostgresQueryBuilder, Query};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use sha2::{Digest, Sha256};

use uuid::Uuid;

pub(crate) type IdentityValidity = (String, Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// Constructed only after authenticating a bearer token. Never deserialize this
/// from a request body, query parameter or peer-provided identity claim.
#[derive(Clone)]
pub enum Actor {
	DeploymentAdministrator,
	Subject(SubjectIdentity),
}

#[derive(Clone)]
pub struct SubjectIdentity {
	// Request-only authority. Durable Run identities intentionally reconstruct
	// this as None: browser logout must not revoke already admitted work.
	pub(crate) http_session: Option<HttpSession>,
	pub(crate) credential_id: Uuid,
	pub(crate) tenant: String,
	pub(crate) subject: String,
}

#[derive(Clone)]
pub(crate) struct HttpSession {
	pub id: Uuid,
	pub recheck: aidash_application::ports::accounts::Recheck,
	pub provider_session: Option<Uuid>,
	pub common_authority:
		Option<std::sync::Arc<dyn aidash_application::ports::accounts::Authority>>,
	pub identity_id: Uuid,
	pub idle_seconds: i64,
	pub access_expires_at: Option<DateTime<Utc>>,
}

pub(crate) fn digest(token: &str) -> Vec<u8> {
	Sha256::digest(token.as_bytes()).to_vec()
}

pub(crate) fn enabled(snapshot: &Snapshot, subject: &str) -> bool {
	aidash_domain::identity::authority::enabled(&snapshot.bundle, subject)
}

/// Effect callers hold the policy lease that serializes Node closure with effects.
/// Idle stream snapshots also check closure before their next locked page.
/// Users are Tenant-wide; each non-user in the delegator chain has a live owner.
pub(crate) async fn require_live_subject(
	tx: &mut dyn TransactionExecutor,
	snapshot: &Snapshot,
	subject: &str,
) -> Result<()> {
	for node in subject_nodes(snapshot, subject)? {
		crate::apps::identity::repositories::nodes::require_live(tx, &snapshot.bundle.tenant, node)
			.await?;
	}
	Ok(())
}

/// What [`SubjectIdentity::check_home_binding`] found before the transaction on
/// a moved Node's copy, for [`SubjectIdentity::lock_on_copy`] to hold.
pub(crate) enum HomeBinding {
	/// A read by a bearer the Node owns. Its own copy is the authority.
	NodeOwned,
	/// Home was asked, with no transaction open.
	Checked(Option<std::sync::Arc<OriginChecks>>),
}

/// Validate the delegation chain before checking each Node's current state.
pub(crate) fn subject_nodes<'a>(snapshot: &'a Snapshot, subject: &str) -> Result<Vec<&'a str>> {
	if !enabled(snapshot, subject) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let mut nodes = Vec::new();
	let mut current = Some(subject);
	while let Some(id) = current {
		let subject = snapshot
			.bundle
			.subjects
			.get(id)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))?;
		if subject.kind != aidash_domain::policy::SubjectKind::User {
			nodes.push(
				subject
					.node
					.as_ref()
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?
					.as_str(),
			);
		}
		current = subject.delegated_by.as_deref();
	}
	Ok(nodes)
}

impl Authorization {
	pub async fn issue_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		subject: &str,
		lifetime: i64,
		actor: &str,
	) -> Result<IssuedCredential> {
		self.issue_host_credential(outside, tenant, subject, lifetime, actor, None)
			.await
	}

	pub(in crate::apps::identity::services) async fn issue_host_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		subject: &str,
		lifetime: i64,
		actor: &str,
		host: Option<&Host<'_>>,
	) -> Result<IssuedCredential> {
		let name = TenantName::new(tenant)?;
		super::policy::identifier(actor)?;
		credentials::validate_lifetime(lifetime)?;
		// The token names its Tenant, so presenting it never reads across
		// Tenants (ADR 0047).
		let token = credentials::subject_token(&name);
		let scope = TenancyScope::Tenant(name);
		let mut cells = match host {
			Some(host) => {
				self.open_owner(outside, host, &scope, tenant, subject)
					.await?
			}
			None => CrossCellPrepared::empty(),
		};
		let credential = cells
			.home()
			.atomic(outside, &self.pool, &scope, async |tx| {
				let snapshot = AuthorizationBundle::lock_snapshot(tx, tenant, false).await?;
				if !enabled(&snapshot, subject) {
					return Err(Error::Invalid(
						"credential subject must exist and be enabled, including its delegators"
							.into(),
					));
				}
				require_live_subject(tx, &snapshot, subject).await?;
				let issuance = credential_cells::Issuance {
					tenant,
					subject,
					token_hash: digest(&token),
					lifetime,
					actor,
					mapping: None,
				};
				let Some(host) = host else {
					return issuance.issue(tx).await;
				};
				if snapshot.bundle.subjects[subject].kind
					!= aidash_domain::policy::SubjectKind::User
				{
					let maximum = crate::apps::identity::models::Tenant::credential_maximum(
						tx,
						tenant,
						host.config.credential_max_seconds,
						false,
					)
					.await?;
					credentials::validate_tenant_lifetime(lifetime, maximum)?;
				}
				issuance
					.on_owner(&host.layout, tx, &snapshot, &mut cells)
					.await
			})
			.await?;
		Ok(IssuedCredential { credential, token })
	}

	/// Open the Cell that owns `subject` before the home policy is locked.
	async fn open_owner(
		&self,
		outside: &mut aidash_application::OutsideTx,
		host: &Host<'_>,
		scope: &TenancyScope,
		tenant: &str,
		subject: &str,
	) -> Result<CrossCellPrepared> {
		if host.layout.nodes.is_empty() {
			return Ok(CrossCellPrepared::empty());
		}
		let policy = self.snapshot(outside, tenant).await?;
		let mut plan = CrossCellPlan::at_home(&host.layout.home, &self.pool);
		if let Some(cell) = credential_cells::owner_away(&host.layout, &policy, subject) {
			plan = plan.with(cell, CellRole::NodeOwner, &host.connect(cell).await?);
		}
		plan.open(scope).await
	}

	pub async fn credentials(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
	) -> Result<Vec<Credential>> {
		self.credentials_page(outside, tenant, 0, false).await
	}
	pub async fn credentials_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		offset: u64,
		active: bool,
	) -> Result<Vec<Credential>> {
		self.pool
			.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				crate::authorization::remote::deployment_administrator::tenant(tx, tenant).await?;
				AuthorizationCredential::visible_page(tx, tenant, None, offset, active).await
			})
			.await
	}

	pub async fn revoke_credential(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<Credential> {
		AuthorizationCredential::revoke(outside, &self.pool, tenant, id).await
	}

	pub async fn authenticate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: &str,
	) -> Result<Actor> {
		let name = credentials::subject_tenant(token).ok_or(Error::Unauthorized)?;
		let (credential_id, tenant, subject) = self
			.pool
			.atomic_with(outside, &TenancyScope::Tenant(name.clone()), async |tx| {
				// A deleted Tenant's credentials look like an unknown Tenant's,
				// so nobody outside learns that it was deleted (ADR 0060).
				if crate::apps::identity::repositories::tenant_deletions::is_deleted(
					tx,
					name.as_str(),
				)
				.await?
				{
					return Err(Error::Unauthorized);
				}
				AuthorizationCredential::authenticate(tx, digest(token)).await
			})
			.await?;
		// The digest covers the Tenant name, so a credential found under another
		// Tenant means the token was not issued as presented.
		if tenant != name.as_str() {
			return Err(Error::Unauthorized);
		}
		Ok(Actor::Subject(SubjectIdentity {
			http_session: None,
			credential_id,
			tenant,
			subject,
		}))
	}
}

impl Actor {
	pub(crate) async fn checked_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
	) -> Result<Option<Uuid>> {
		match self {
			Self::Subject(identity) => identity.checked_source(outside, pool).await,
			Self::DeploymentAdministrator => Ok(None),
		}
	}

	/// The scope of work the actor does without naming a Thread: a
	/// Subject's own Tenant, or the Deployment Administrator's rows without a Tenant.
	pub(crate) fn tenancy(&self) -> Result<TenancyScope> {
		match self {
			Self::Subject(identity) => identity.tenancy(),
			Self::DeploymentAdministrator => Ok(TenancyScope::Deployment(
				aidash_application::tenancy::DeploymentScopeReason::DeploymentAdministration,
			)),
		}
	}

	/// The Subject behind the actor, who must belong to `tenant`. A Deployment
	/// Administrator is in no Tenant.
	pub(crate) fn in_tenant(&self, tenant: &str) -> Result<&SubjectIdentity> {
		match self {
			Self::Subject(identity) if identity.tenant == tenant => Ok(identity),
			_ => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			)),
		}
	}
}

impl SubjectIdentity {
	/// The scope of every transaction that acts for this subject.
	pub(crate) fn tenancy(&self) -> Result<TenancyScope> {
		Ok(TenancyScope::tenant(&self.tenant)?)
	}

	/// Persist missing-Binding disablement before taking any execution lease.
	pub(crate) async fn check_binding(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
	) -> Result<()> {
		self.checked_source(outside, pool).await.map(drop)
	}
	/// [`Self::check_binding`] for a function that opens a transaction, which its
	/// caller already runs on the token.
	pub(super) async fn check_binding_opening(
		&self,
		opening: &Opening,
		pool: &crate::database::native::Pool,
	) -> Result<()> {
		self.checked_source_opening(opening, pool).await.map(drop)
	}
	/// Check the Binding online and name the identity it was checked for, which
	/// the locked credential must still belong to.
	pub(crate) async fn checked_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
	) -> Result<Option<Uuid>> {
		with_disposal_fence(
			outside,
			"SubjectIdentity::checked_source",
			async |opening| ended(self.checked_source_opening(&opening, pool).await),
		)
		.await
	}
	async fn checked_source_opening(
		&self,
		opening: &Opening,
		pool: &crate::database::native::Pool,
	) -> Result<Option<Uuid>> {
		let (source, missing) = self.online_binding(opening, pool).await?;
		if let Some(id) = missing {
			Self::retire_binding_opening(opening, pool, id).await?;
		}
		Self::refuse_missing(missing)?;
		Ok(source)
	}
	/// Maintenance proofs deny a removed Binding without changing live Identity or Run state.
	pub(super) async fn check_binding_read_only_opening(
		&self,
		opening: &Opening,
		pool: &crate::database::native::Pool,
	) -> Result<()> {
		Self::refuse_missing(self.online_binding(opening, pool).await?.1)
	}
	fn refuse_missing(binding: Option<Uuid>) -> Result<()> {
		binding.map_or(Ok(()), |_| {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		})
	}
	/// The identity behind this credential, checked online with no transaction
	/// open, and the same identity again when its Binding was removed.
	async fn online_binding(
		&self,
		opening: &Opening,
		pool: &crate::database::native::Pool,
	) -> Result<(Option<Uuid>, Option<Uuid>)> {
		let row = pool
			.open_scoped(opening, &self.tenancy()?, async |tx| {
				self.binding(&mut **tx).await
			})
			.await?;
		if let Some(authority) = pool.dashboard_policy().and_then(|policy| policy.authority) {
			if let Some(session) = &self.http_session {
				crate::dashboard_auth::check_session_online(
					authority,
					session.identity_id,
					session.provider_session.ok_or(Error::Unauthorized)?,
					session.recheck,
				)
				.await?;
			} else if let Some((id, _)) = &row {
				check_origin_online(authority, *id).await?;
			}
		}
		let source = row.as_ref().map(|row| row.0);
		Ok((source, self.removed_binding(pool, row)?))
	}

	/// A Queue reader already holds a Tenant transaction. Retiring a missing
	/// Binding affects all Tenants and must wait until that owner releases it.
	pub(super) async fn removed_binding_in(
		&self,
		tx: &mut crate::database::native::Transaction,
	) -> Result<Option<Uuid>> {
		let row = self.binding(&mut **tx).await?;
		self.removed_binding(tx.pool(), row)
	}

	async fn binding(&self, tx: &mut dyn TransactionExecutor) -> Result<Option<(Uuid, String)>> {
		let col = |table: &str, name: &str| Expr::col((Alias::new(table), Alias::new(name)));
		let query = Query::select()
			.columns(
				["id", "issuer"].map(|name| (Alias::new("i"), Alias::new(name))),
			)
			.from_as(Alias::new("dashboard_identities"), Alias::new("i"))
			.join(
				reinhardt::query::JoinType::InnerJoin,
				reinhardt::query::TableRef::table_alias(
					Alias::new("dashboard_mappings"),
					Alias::new("m"),
				),
				col("m", "identity_id").equals((Alias::new("i"), Alias::new("id"))),
			)
			// A Mapping's own credential, or one its member issued through it.
			.and_where(
				Condition::any()
					.add(col("m", "credential_id").eq(Expr::value(self.credential_id)))
					.add(
						col("m", "id").in_subquery(
							Query::select()
								.column(Alias::new("mapping_id"))
								.from(Alias::new("authorization_credentials"))
								.and_where(Expr::col("id").eq(Expr::value(self.credential_id)))
								.to_owned(),
						),
					),
			)
			.to_string(PostgresQueryBuilder);
		crate::database::native::query_as(&query)
			.columns(&["id", "issuer"])
			.fetch_optional(tx)
			.await
	}

	fn removed_binding(
		&self,
		pool: &crate::database::native::Pool,
		row: Option<(Uuid, String)>,
	) -> Result<Option<Uuid>> {
		let Some((id, issuer)) = row else {
			return Ok(None);
		};
		if pool
			.dashboard_policy()
			.is_some_and(|p| p.authority.is_some())
			&& let Some(session) = &self.http_session
			&& session.identity_id != id
		{
			return Err(Error::Unauthorized);
		}
		Ok((!admits_identity(pool.dashboard_policy().as_ref(), &issuer)).then_some(id))
	}

	pub(super) async fn retire_binding(
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		id: Uuid,
	) -> Result<()> {
		with_disposal_fence(
			outside,
			"SubjectIdentity::retire_binding",
			async |opening| ended(Self::retire_binding_opening(&opening, pool, id).await),
		)
		.await
	}
	/// [`Self::retire_binding`] for a function that opens a transaction, which its
	/// caller already runs on the token.
	pub(super) async fn retire_binding_opening(
		opening: &Opening,
		pool: &crate::database::native::Pool,
		id: Uuid,
	) -> Result<()> {
		let disabled = pool
			.open_atomic(opening, &TenancyScope::NoTenant, async |tx| {
				crate::apps::identity::models::DashboardIdentity::disable_current_in(tx, id, None)
					.await
			})
			.await?;
		if disabled {
			// The identity's Runs may belong to any Tenant.
			let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityStatus);
			pool.open_atomic(opening, &scope, async |tx| {
				let runs =
					crate::apps::identity::models::DashboardExecutionOrigin::status_waiting(tx, id)
						.await?;
				crate::apps::execution::models::Run::mark_identity_disabled(tx, runs).await
			})
			.await?;
		}
		Ok(())
	}
	pub(crate) async fn lock_native(
		&self,
		expected: Option<Uuid>,
		tx: &mut dyn TransactionExecutor,
		exclusive: bool,
		policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Result<Snapshot> {
		super::policy::identifier(&self.tenant)?;
		let snapshot = AuthorizationBundle::lock_snapshot(tx, &self.tenant, exclusive).await?;
		self.lock_holder(expected, tx, snapshot, policy).await
	}

	/// Decide which copy authorizes this request on `serving`, and check the
	/// home Mapping before acquiring any locks there. A Node-owned bearer reads
	/// from its Node's own copy, so home may be offline.
	pub(crate) async fn check_home_binding(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &crate::store::Store,
		serving: &crate::database::native::Pool,
		home: &str,
		read: bool,
	) -> Result<HomeBinding> {
		let scope = self.tenancy()?;
		if read && self.http_session.is_none() {
			let local = serving
				.scoped_with(outside, &scope, async |tx| {
					AuthorizationBundle::lock_snapshot(&mut **tx, &self.tenant, false).await
				})
				.await?;
			if !subject_nodes(&local, &self.subject)?.is_empty() {
				return Ok(HomeBinding::NodeOwned);
			}
		}
		let pool = directory.cells.pool(&directory.pool, home).await?;
		self.check_binding(outside, &pool).await?;
		Ok(HomeBinding::Checked(
			OriginChecks::credentials(outside, &pool, &scope).await?,
		))
	}

	/// A moved Node owns its non-user credentials. Keep Tenant-wide
	/// credentials and browser sessions on the separate authority connection
	/// through the Node commit. Never trust an unrelated local user record.
	pub(crate) async fn lock_on_copy(
		&self,
		binding: HomeBinding,
		directory: &crate::store::Store,
		tx: &mut dyn TransactionExecutor,
		node: &str,
		home: &str,
	) -> Result<(Snapshot, Option<crate::database::native::Transaction>)> {
		let policy = directory.pool.dashboard_policy();
		let local = AuthorizationBundle::lock_snapshot(tx, &self.tenant, false).await?;
		let owners = subject_nodes(&local, &self.subject)?;
		if owners.iter().any(|owner| *owner != node)
			|| (!owners.is_empty() && self.http_session.is_some())
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let local_bearer = !owners.is_empty();
		let origins = match binding {
			HomeBinding::NodeOwned if local_bearer => {
				return Ok((
					self.lock_holder(None, tx, local, policy.as_ref()).await?,
					None,
				));
			}
			// The subject left its Node since the check, and nothing asked home.
			HomeBinding::NodeOwned => {
				return Err(Error::Unavailable("Node policy is catching up".into()));
			}
			HomeBinding::Checked(origins) => origins,
		};
		let pool = directory.cells.pool(&directory.pool, home).await?;
		let mut authority = pool.begin_in_cell(&self.tenancy()?).await?;
		authority.origins = origins;
		let snapshot = if local_bearer {
			match AuthorizationBundle::lock_snapshot(&mut *authority, &self.tenant, false).await {
				Ok(current) if current.revision != local.revision => {
					Err(Error::Unavailable("Node policy is catching up".into()))
				}
				Ok(current) => self.lock_holder(None, tx, current, policy.as_ref()).await,
				Err(error) => Err(error),
			}
		} else {
			self.lock_with_mode(&mut authority, false).await
		};
		match snapshot {
			Ok(snapshot) => Ok((snapshot, Some(authority))),
			Err(error) => Err(authority.abandon(error).await),
		}
	}

	/// Locks this subject's credential and session under an already-held policy.
	pub(crate) async fn lock_holder(
		&self,
		expected: Option<Uuid>,
		tx: &mut dyn TransactionExecutor,
		snapshot: Snapshot,
		policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Result<Snapshot> {
		let mapped = AuthorizationCredential::lock_valid(
			tx,
			self.credential_id,
			&self.tenant,
			&self.subject,
			policy,
		)
		.await?;
		if policy.is_some_and(|p| p.authority.is_some())
			&& (mapped.map(|m| m.0) != expected
				|| self.http_session.as_ref().is_some_and(|s| {
					Some(s.identity_id) != expected || s.provider_session.is_none()
				})) {
			return Err(Error::Unauthorized);
		}
		require_live_subject(tx, &snapshot, &self.subject).await?;
		if let Some(session) = &self.http_session {
			DashboardSession::require_current(
				tx,
				session.id,
				session.identity_id,
				session.provider_session,
				session.idle_seconds,
				session.access_expires_at,
			)
			.await?;
		}
		Ok(snapshot)
	}

	/// Kept through the protected transaction: a concurrent credential or policy
	/// revocation must wait for this boundary, and the next boundary reloads both.
	pub(crate) async fn lock_with_mode(
		&self,
		tx: &mut crate::database::native::Transaction,
		exclusive: bool,
	) -> Result<Snapshot> {
		let snapshot = Authorization::load_with_mode(tx, &self.tenant, exclusive).await?;
		self.lock_under_policy(tx, &snapshot).await?;
		Ok(snapshot)
	}

	/// [`Self::lock_with_mode`] for a saved authority that may hold no
	/// credential: a Node of the same Tenant acting for one of its subjects
	/// (ADR 0064). Its policy and its subject are what keeps it valid.
	pub(crate) async fn lock_saved(
		&self,
		tx: &mut crate::database::native::Transaction,
	) -> Result<Snapshot> {
		if !self.credential_id.is_nil() {
			return self.lock_with_mode(tx, false).await;
		}
		let snapshot = Authorization::load_with_mode(tx, &self.tenant, false).await?;
		require_live_subject(&mut **tx, &snapshot, &self.subject).await?;
		Ok(snapshot)
	}

	pub(super) async fn lock_under_policy(
		&self,
		tx: &mut crate::database::native::Transaction,
		snapshot: &Snapshot,
	) -> Result<()> {
		self.lock_credential(tx).await?;
		require_live_subject(&mut **tx, snapshot, &self.subject).await?;
		self.session_current(tx, true).await
	}

	/// Re-validates the policy/session checks for a borrowed recipient that uses
	/// the owner's already-locked Credential in the same transaction, avoiding
	/// a redundant late `DashboardMappings` (530) probe when no mapping row existed.
	pub(super) async fn recheck_same_credential(
		&self,
		tx: &mut crate::database::native::Transaction,
		snapshot: &Snapshot,
	) -> Result<()> {
		if tx
			.pool()
			.dashboard_policy()
			.is_some_and(|p| p.authority.is_some())
			&& let Some((id, _)) = self.binding(&mut **tx).await?
		{
			tx.origins
				.as_ref()
				.ok_or(Error::Unauthorized)?
				.require_source(id)?;
		}
		require_live_subject(&mut **tx, snapshot, &self.subject).await?;
		self.session_current(tx, true).await
	}

	/// Check another saved publisher on the already-held policy transaction.
	pub(crate) async fn lock_credential(
		&self,
		tx: &mut crate::database::native::Transaction,
	) -> Result<()> {
		let common_policy = tx.pool().dashboard_policy();
		let mapped = AuthorizationCredential::lock_valid(
			&mut **tx,
			self.credential_id,
			&self.tenant,
			&self.subject,
			common_policy.as_ref(),
		)
		.await?;
		if common_policy.is_some_and(|p| p.authority.is_some()) {
			if let Some(session) = &self.http_session {
				if session.provider_session.is_none()
					|| mapped.map(|m| m.0) != Some(session.identity_id)
				{
					return Err(Error::Unauthorized);
				}
			} else if tx.origins.is_none() {
				if mapped.map(|m| m.0) != tx.checked_actor {
					return Err(Error::Unauthorized);
				}
			} else if let Some((id, mapping, revision)) = mapped {
				tx.origins
					.as_ref()
					.ok_or(Error::IdentityStatusUnavailable)?
					.require_mapping(id, mapping, revision)?;
			} else if tx
				.origins
				.as_ref()
				.is_some_and(|checks| checks.was_mapped(self.credential_id))
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
		}
		Ok(())
	}

	/// Order logout with an HTTP boundary after credential, mapping and identity
	/// locks. Recheck clock expiry at disclosure without reacquiring a lock.
	pub(crate) async fn session_current(
		&self,
		tx: &mut crate::database::native::Transaction,
		lock: bool,
	) -> Result<()> {
		let Some(session) = &self.http_session else {
			return Ok(());
		};
		session.current(tx, lock).await
	}
}

pub(crate) async fn check_origin_online(
	authority: std::sync::Arc<dyn aidash_application::ports::accounts::Authority>,
	identity_id: Uuid,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("dashboard origin");
	crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move {
			outside
				.exclusive(async || authority.validate_origin(identity_id).await)
				.await
		})
	})
	.await
	.map_err(|error| Error::Unavailable(error.to_string()))??;
	Ok(())
}

impl HttpSession {
	pub(crate) async fn prepare_renewal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		authority: &dyn aidash_application::ports::accounts::Authority,
	) -> Result<aidash_domain::accounts::DurableOrigin> {
		crate::dashboard_auth::check_browser_session(
			outside,
			authority,
			self.identity_id,
			self.provider_session.ok_or(Error::Unauthorized)?,
			aidash_application::ports::accounts::Recheck::Online,
		)
		.await?;
		Ok(outside
			.exclusive(async || authority.origin_binding(self.identity_id).await)
			.await?)
	}

	/// Serialize with local logout and expiry after the upstream check.
	pub(crate) async fn current(&self, tx: &mut dyn TransactionExecutor, lock: bool) -> Result<()> {
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("dashboard_sessions"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.and_where(Expr::col("identity_id").eq(Expr::value(self.identity_id)))
			.and_where(Expr::col("revoked_at").is_null())
			.and_where(Expr::cust("expires_at > clock_timestamp()"))
			.and_where(Expr::cust_with_values(
				"last_activity_at > clock_timestamp() - ?::bigint * interval '1 second'",
				[Expr::value(self.idle_seconds)],
			));
		if let Some(sid) = self.provider_session {
			query.and_where(Expr::col("provider_sid").eq(Expr::value(sid.to_string())));
		}
		if let Some(expires) = self.access_expires_at {
			query.and_where(Expr::value(expires).gt(Expr::cust("clock_timestamp()")));
		}
		let valid: Option<Uuid> = if lock {
			crate::database::lock_order::scalar_optional(
				&mut *tx,
				crate::database::lock_order::LockResource::DashboardSessions,
				vec![crate::database::lock_order::LockKey::Uuid(self.id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query,
			)
			.await?
		} else {
			crate::database::native::query_scalar(&query.to_string(PostgresQueryBuilder))
				.scalar_optional(&mut *tx)
				.await?
		};
		if valid.is_none() {
			return Err(Error::Unauthorized);
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl Injectable for Actor {
	async fn inject(ctx: &InjectionContext) -> DiResult<Self> {
		ctx.get_http_request()
			.and_then(|request| request.extensions.get::<Self>())
			.ok_or_else(|| DiError::NotFound("authenticated actor".into()))
	}
}

pub use crate::apps::identity::serializers::identity::{Credential, IssuedCredential};
pub(crate) fn validate_dashboard_status(validity: Option<IdentityValidity>) -> Result<()> {
	use aidash_domain::identity::authority::DashboardStatusFailure;
	aidash_domain::identity::authority::dashboard_status(validity, Utc::now(), reports_status)
		.map_err(|reason| match reason {
			DashboardStatusFailure::Forbidden => {
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ActorNotAllowed)
			}
			DashboardStatusFailure::Unavailable => Error::IdentityStatusUnavailable,
		})
}

pub(crate) fn validate_local_status(
	policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	validity: Option<IdentityValidity>,
) -> Result<()> {
	if validity
		.as_ref()
		.is_some_and(|(_, _, disabled)| disabled.is_some())
	{
		return Err(Error::CredentialForbidden(
			crate::error::CredentialReason::IdentityDisabled,
		));
	}
	if policy.is_some_and(|policy| policy.authority.is_some()) {
		return match validity {
			Some((_, _, None)) => Ok(()),
			_ => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
		};
	}
	validate_dashboard_status(validity)
}

/// Whether `issuer` reports Account Status: only the sign-in a build adds
/// reads it, for the issuers it owns.
pub(crate) fn reports_status(issuer: &str) -> bool {
	crate::bootstrap::build::current()
		.extension
		.owns_issuer(issuer)
}

/// Whether External Identities of `issuer` may act at all. Without a
/// configured sign-in, only identities of an issuer that no build's sign-in
/// owns, such as fixtures', are unrestricted.
fn admits_identity(
	policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	issuer: &str,
) -> bool {
	match policy {
		Some(policy) => policy.require_identity(issuer).is_ok(),
		None => !crate::bootstrap::build::current()
			.extension
			.owns_issuer(issuer),
	}
}

/// [`admits_identity`], and a Mapping only into the Tenant an issuer's
/// restriction allows.
pub(crate) fn require_dashboard_mapping(
	policy: Option<&aidash_application::ports::authorization::dashboard::AccountPolicy>,
	issuer: &str,
	tenant: &str,
) -> Result<()> {
	match policy {
		Some(policy) => policy.require_mapping(issuer, tenant).map_err(Into::into),
		None if admits_identity(None, issuer) => Ok(()),
		None => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
	}
}
