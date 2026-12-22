//! Account state and recovery keep native ORM transactions and original Subject leases.
use crate::database::native::Pool;
use crate::{
	apps::{
		execution::models::Run,
		identity::models::{
			BootstrapDeploymentAdministratorReservation, DashboardExecutionOrigin,
			DashboardIdentity, DemoReservation, Fulfilment,
		},
	},
	authorization::access::Access,
	federation::Federation,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Result,
	ports::authorization::dashboard::{AccountPolicy, Accounts, StatusRecovery},
};
use aidash_domain::identity::dashboard::Account;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

pub(crate) struct Repository(pub(crate) Federation);

/// External Identities and sessions are Deployment-wide, so these ports work
/// in the no-Tenant scope; a personal Tenant is provisioned in its own scope.
pub(crate) struct Login(
	pub(crate) Pool,
	pub(crate) String,
	pub(crate) Option<AccountPolicy>,
);
#[async_trait]
impl aidash_application::ports::authorization::dashboard::LoginAccounts for Login {
	async fn fulfil_demo_reservations(&mut self, identity: Uuid, email: &str) -> Result<()> {
		let policy = self.2.clone();
		// Reservations are Tenant-owned: this Deployment-scope read only finds
		// them, and each is spent in its own Tenant's scope and transaction, so
		// one that cannot be spent leaves the others to be.
		let email = email.to_lowercase();
		for reservation in DemoReservation::unspent(&self.0, &email).await? {
			if reservation.source != "host_access" && !policy.as_ref().is_some_and(|p| p.demo_data)
			{
				continue;
			}
			let outcome = reservation
				.fulfil(&self.0, policy.as_ref(), identity)
				.await?;
			if let Fulfilment::Skipped(reason) = outcome {
				tracing::debug!(%identity, tenant = %reservation.tenant, ?reason, "Demo Reservation not spent");
			}
		}
		// After the Tenant reservations, so the grant follows whichever
		// identity spent the address's Host Access Tenant reservation.
		BootstrapDeploymentAdministratorReservation::consume(
			&self.0,
			policy.as_ref(),
			&email,
			identity,
		)
		.await?;
		Ok(())
	}
	async fn provision_personal(&mut self, identity: Uuid) -> Result<()> {
		super::personal_tenant::provision(&self.0, &self.1, identity)
			.await
			.map_err(Into::into)
	}
	async fn find(
		&mut self,
		sign_in: &aidash_domain::identity::dashboard::SignIn,
	) -> Result<Option<Account>> {
		use reinhardt::db::orm::Model;
		let rows = self
			.0
			.atomic(&TenancyScope::NoTenant, async |tx| {
				Ok(DashboardIdentity::objects()
					.filter(DashboardIdentity::field_issuer().eq(sign_in.issuer.clone()))
					.filter(DashboardIdentity::field_subject().eq(sign_in.subject.clone()))
					.all_with_db(tx)
					.await?)
			})
			.await?;
		Ok(rows.into_iter().last().map(account))
	}

	async fn register(
		&mut self,
		sign_in: &aidash_domain::identity::dashboard::SignIn,
	) -> Result<Account> {
		Ok(account(
			DashboardIdentity::register(&self.0, sign_in).await?,
		))
	}
}
struct Recovery {
	federation: Federation,
}

/// Status recovery follows one External Identity's Runs into every Tenant.
fn identity_status() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::IdentityStatus)
}
pub(crate) fn account(row: DashboardIdentity) -> Account {
	Account {
		id: row.id,
		issuer: row.issuer,
		subject: row.subject,
		valid_since: row.valid_since,
		last_valid_at: row.last_valid_at,
		disabled_at: row.disabled_at,
	}
}

#[async_trait]
impl Accounts for Repository {
	fn policy(&self) -> Option<AccountPolicy> {
		self.0.config.dashboard_policy()
	}
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn identities(&self) -> Result<Vec<Account>> {
		use reinhardt::db::orm::Model;
		let rows = self
			.0
			.store
			.pool
			.atomic(&TenancyScope::NoTenant, async |tx| {
				Ok(DashboardIdentity::objects()
					.filter(DashboardIdentity::field_disabled_at().is_null())
					.all_with_db(tx)
					.await?)
			})
			.await?;
		Ok(rows.into_iter().map(account).collect())
	}
	async fn active(&self) -> Result<Vec<Account>> {
		let config = self.0.config.dashboard_session().ok_or_else(|| {
			aidash_application::Error::NotFound("dashboard sign-in is not configured".into())
		})?;
		let pool = &self.0.store.pool;
		DashboardIdentity::enforce_display_retention(pool, Some(config.session_idle_seconds))
			.await?;
		Ok(DashboardIdentity::active(pool, config.session_idle_seconds)
			.await?
			.into_iter()
			.map(account)
			.collect())
	}
	async fn record_valid(
		&self,
		identity: Uuid,
		started: DateTime<Utc>,
		valid_since: Option<DateTime<Utc>>,
	) -> Result<()> {
		DashboardIdentity::record_valid(&self.0.store.pool, identity, started, valid_since)
			.await
			.map_err(Into::into)
	}
	async fn disable_if_current(
		&self,
		identity: Uuid,
		started: Option<DateTime<Utc>>,
	) -> Result<bool> {
		DashboardIdentity::disable_if_current(&self.0.store.pool, identity, started)
			.await
			.map_err(Into::into)
	}
	async fn mark_waiting_disabled(&self, identity: Uuid) -> Result<()> {
		self.0
			.store
			.pool
			.atomic(&identity_status(), async |tx| {
				let ids = DashboardExecutionOrigin::status_waiting(tx, identity).await?;
				Run::mark_identity_disabled(tx, ids).await
			})
			.await
			.map_err(Into::into)
	}
	async fn recovery(&self) -> Result<Box<dyn StatusRecovery>> {
		Ok(Box::new(Recovery {
			federation: self.0.clone(),
		}))
	}
}

#[async_trait]
impl StatusRecovery for Recovery {
	async fn account(&mut self, identity: Uuid) -> Result<Account> {
		let row = self
			.federation
			.store
			.pool
			.atomic(&TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::find(tx, identity).await
			})
			.await?;
		Ok(account(row))
	}
	async fn waiting(&mut self, identity: Uuid) -> Result<Vec<Uuid>> {
		self.federation
			.store
			.pool
			.atomic(&identity_status(), async |tx| {
				DashboardExecutionOrigin::status_waiting(tx, identity).await
			})
			.await
			.map_err(Into::into)
	}
	async fn resume_original(&mut self, identity: Uuid, run: Uuid) -> Result<bool> {
		let pool = &self.federation.store.pool;
		let Some(subject) = pool
			.atomic(&identity_status(), async |tx| {
				DashboardExecutionOrigin::original_subject(tx, identity, run).await
			})
			.await?
		else {
			return Ok(false);
		};
		let Ok(mut access) = Access::begin(&self.federation.store, &subject).await else {
			return Ok(false);
		};
		let policy = pool.dashboard_policy();
		// A suspension requires a separate, explicit administrator authorization.
		// Recheck the owner before locking the paused Run, in the manual resume's lock order.
		{
			use crate::apps::execution::services::states::RunControl;
			use reinhardt::db::orm::Model;
			let suspended = || {
				Run::objects()
					.filter(Run::field_id().eq(run))
					.filter(Run::field_control().eq(RunControl::Paused))
			};
			let paused_run = suspended()
				.all_with_executor(access.tx.native_mut())
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)?
				.pop()
				.filter(|paused| {
					paused.paused_for(aidash_domain::run_state::WaitKind::AccountSuspended)
				});
			if let Some(paused_run) = paused_run {
				let Some(epoch) =
					paused_run.pending.0["recovery"]["account_suspension_epoch"].as_u64()
				else {
					return access.finish(Ok(false)).await.map_err(Into::into);
				};
				let revision = paused_run.revision;
				if !DashboardExecutionOrigin::suspension_resumable(
					&mut **access.tx,
					run,
					epoch,
					policy.as_ref(),
				)
				.await?
				{
					return access.finish(Ok(false)).await.map_err(Into::into);
				}
				let (returned, allowed) =
					super::execution::control::recheck_resume(&self.federation, access, run).await;
				access = returned;
				let refusal = match allowed {
					Ok(()) => None,
					Err(error) => match access.named(error.into()) {
						error @ (crate::Error::Forbidden
						| crate::Error::Unauthorized
						| crate::Error::CredentialForbidden(_)
						| crate::Error::AccountSuspended { .. }
						| crate::Error::ResumeBlocked(_)) => Some(error),
						error => {
							tracing::warn!(run_id = %run, %error, "automatic suspension resume could not recheck the owner");
							return access.finish(Ok(false)).await.map_err(Into::into);
						}
					},
				};
				// A concurrent control can change the pause while the owner is being
				// checked. Apply the decision only to the pause we just examined.
				let row = crate::database::lock_order::queries::query_optional_model::<Run>(
					access.tx.native_mut(),
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(run)],
					crate::database::lock_order::LockMode::Update,
					None,
					reinhardt::query::Query::select()
						.column(reinhardt::query::ColumnRef::Asterisk)
						.from(reinhardt::query::Alias::new("task_executions"))
						.and_where(reinhardt::query::ExprTrait::eq(
							reinhardt::query::Expr::col("id"),
							reinhardt::query::Expr::value(run),
						))
						.and_where(reinhardt::query::ExprTrait::eq(
							reinhardt::query::Expr::col("control"),
							reinhardt::query::Expr::value("PAUSED"),
						))
						.and_where(reinhardt::query::ExprTrait::eq(
							reinhardt::query::Expr::col("revision"),
							reinhardt::query::Expr::value(revision),
						))
						.to_owned(),
				)
				.await?;
				let Some(mut row) = row else {
					access.discard_pending_decisions();
					return access.finish(Ok(false)).await.map_err(Into::into);
				};
				if let Some(refusal) = refusal {
					let fingerprint = access.suspension_resume_refusal(epoch, &refusal);
					if !DashboardExecutionOrigin::record_suspension_resume_refusal(
						&mut **access.tx,
						run,
						&fingerprint,
					)
					.await?
					{
						access.discard_pending_decisions();
					}
					return access.finish(Ok(false)).await.map_err(Into::into);
				}
				if !DashboardExecutionOrigin::rebind_suspended(
					&mut **access.tx,
					run,
					epoch,
					policy.as_ref(),
				)
				.await?
				{
					return access.finish(Ok(false)).await.map_err(Into::into);
				}
				if let Some(recovery) = row
					.pending
					.0
					.get_mut("recovery")
					.and_then(|v| v.as_object_mut())
				{
					recovery.remove("account_suspension_epoch");
				}
				row.control = RunControl::Active;
				if let Some(causes) = row.causes.0.as_object_mut() {
					causes.remove("current_wait");
				}
				row.revision += 1;
				row.updated_at = Utc::now();
				Run::objects()
					.save_with_executor(access.tx.native_mut(), &row)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)?;
				return access.finish(Ok(true)).await.map_err(Into::into);
			}
		}
		match DashboardExecutionOrigin::require_current(
			&mut **access.tx,
			run,
			policy.as_ref(),
			aidash_application::ports::accounts::Recheck::Online,
		)
		.await
		{
			Ok(()) => {}
			Err(crate::Error::Forbidden | crate::Error::Unauthorized) => {
				use reinhardt::query::{Alias, Expr, ExprTrait};
				// A disabled identity does not come back by itself: a person decides (#1848).
				let wait = serde_json::to_value(aidash_domain::run_state::CurrentWait {
					kind: aidash_domain::run_state::WaitKind::Person,
					detail: "external identity disabled".to_owned(),
				})?;
				crate::database::lock_order::execute_update_for_mode(
					&mut **access.tx,
					crate::database::lock_order::LockResource::TaskExecutions,
					vec![crate::database::lock_order::LockKey::Uuid(run)],
					crate::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value_expr(
								Alias::new("causes"),
								reinhardt::query::SimpleExpr::CustomWithExpr(
									"jsonb_set(causes, '{current_wait}', ?::jsonb, true)"
										.to_owned(),
									vec![Expr::value(wait).into()],
								),
							)
							.and_where(Expr::col("id").eq(Expr::value(run)))
							.and_where(Expr::col("control").eq(Expr::value("PAUSED")))
							.and_where(Expr::cust(
								"causes->'current_wait'->>'kind' = 'identity_status'",
							));
					},
				)
				.await?;
				return access.finish(Ok(false)).await.map_err(Into::into);
			}
			// The Account was suspended after this Run paused for another reason.
			// Lifting the suspension leaves such work untouched (ADR 0132), and the
			// identity's other Runs still get their pass.
			Err(crate::Error::AccountSuspended { .. }) => {
				return access.finish(Ok(false)).await.map_err(Into::into);
			}
			Err(error) => return Err(error.into()),
		}
		let scope = TenancyScope::tenant(&subject.tenant)?;
		let changed = Run::resume_identity_pause(pool, &scope, run).await;
		access.finish(changed).await.map_err(Into::into)
	}
	async fn restore(&mut self, identity: Uuid, started: DateTime<Utc>) -> Result<()> {
		self.federation
			.store
			.pool
			.atomic(&TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::restore(tx, identity, started).await
			})
			.await
			.map_err(Into::into)
	}
	fn notify(&self) {
		self.federation.notify.notify_waiters();
	}
}

pub(crate) struct Logout<'a>(pub(crate) &'a Federation);
#[async_trait]
impl aidash_application::ports::authorization::dashboard::BackchannelLogout for Logout<'_> {
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn verified_claims(&self, token: &str) -> Result<serde_json::Value> {
		let config = self.0.config.oidc.as_ref().ok_or_else(|| {
			aidash_application::Error::NotFound("dashboard sign-in is not configured".into())
		})?;
		aidash_integrations::oidc::verified_logout(
			&self.0.client,
			&config.issuer,
			&config.client_id,
			token,
		)
		.await
	}
	async fn revoke(
		&self,
		claims: &aidash_domain::identity::dashboard::LogoutClaims,
	) -> Result<()> {
		use sha2::{Digest, Sha256};
		let config = self.0.config.oidc.as_ref().ok_or_else(|| {
			aidash_application::Error::NotFound("dashboard sign-in is not configured".into())
		})?;
		crate::apps::identity::models::DashboardLogoutToken::revoke_sessions(
			&self.0.store.pool,
			&config.issuer,
			claims.subject.as_deref(),
			claims.session.as_deref(),
			Sha256::digest(format!("{}:{}", config.issuer, claims.jti).as_bytes()).to_vec(),
			claims.expires_at,
		)
		.await
		.map_err(Into::into)
	}
}
