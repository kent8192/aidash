//! Ongoing runs and browser sessions share the same account validity deadline.
use crate::{
	Error, Result,
	ports::{
		accounts::Recheck,
		authorization::dashboard::{AccountStatus, Accounts},
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::identity::dashboard::{Account, SignIn, session_revoked};
use chrono::{DateTime, Duration, Utc};
use std::sync::Arc;
use uuid::Uuid;

pub const STATUS_FRESH_SECONDS: i64 = 300;
pub const STATUS_LIMIT_SECONDS: i64 = 900;

pub struct DashboardAuthority {
	pub accounts: Arc<dyn Accounts>,
	/// Where the issuer reports Account Status. Generic OIDC, including direct
	/// Google, has none: a valid token is the whole admission.
	pub status: Option<Arc<dyn AccountStatus>>,
}
impl DashboardAuthority {
	pub fn configured(&self) -> bool {
		self.accounts.policy().is_some()
	}
	/// Install a restricting policy durably before admitting requests or
	/// refreshing status.
	pub async fn reconcile_policy(&self, outside: &mut crate::OutsideTx) -> Result<()> {
		let Some(policy) = self
			.accounts
			.policy()
			.filter(|policy| policy.issuers.retires_refused())
		else {
			return Ok(());
		};
		for account in self.accounts.identities(outside).await? {
			if policy.require_identity(&account.issuer).is_err() {
				self.disable(outside, account.id, None).await?;
			}
		}
		Ok(())
	}
	pub async fn admit_login(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &mut dyn crate::ports::authorization::dashboard::LoginAccounts,
		sign_in: &SignIn,
	) -> Result<Account> {
		let policy = self
			.accounts
			.policy()
			.ok_or_else(|| Error::NotFound("dashboard sign-in is not configured".into()))?;
		if let Err(error) = policy.require_identity(&sign_in.issuer) {
			// A verified login reaches inactive identities that the background
			// refresh cannot see. Retire their authority before rejecting it.
			if policy.issuers.retires_refused()
				&& let Some(account) = scope.find(outside, sign_in).await?
			{
				self.disable(outside, account.id, None).await?;
			}
			return Err(error);
		}
		let started = self.accounts.now();
		let status = match &self.status {
			Some(status) => Some(status.lookup(&sign_in.issuer, &sign_in.subject).await?),
			None => None,
		};
		if status.is_some_and(|status| {
			status.disabled || session_revoked(sign_in.auth_time, status.valid_since)
		}) {
			if let Some(account) = scope.find(outside, sign_in).await?
				&& let Some(status) = status
			{
				if status.disabled {
					self.disable(outside, account.id, Some(started)).await?;
				} else if account.disabled_at.is_none() {
					self.accounts
						.record_valid(outside, account.id, started, status.valid_since)
						.await?;
				}
			}
			let reason = if status.is_some_and(|status| status.disabled) {
				ForbiddenReason::AccountSuspended
			} else {
				// The session was revoked after it signed in.
				ForbiddenReason::AuthorityChanged
			};
			return Err(Error::ForbiddenBecause(reason));
		}
		let account = scope.register(outside, sign_in).await?;
		if account.disabled_at.is_some() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended));
		}
		if let Some(authority) = &policy.authority {
			authority.validate_origin(account.id).await?;
		}
		// The repository distinguishes Demo and Host Access reservations and
		// checks each Tenant's issuer restrictions before making a Mapping.
		if let Some(email) = &sign_in.verified_email {
			scope
				.fulfil_demo_reservations(outside, account.id, email)
				.await?;
		}
		if policy.provisions_personal(&sign_in.issuer) {
			scope.provision_personal(outside, account.id).await?;
		}
		if let Some(status) = status {
			self.accounts
				.record_valid(outside, account.id, started, status.valid_since)
				.await?;
		}
		Ok(account)
	}
	pub async fn account_valid(
		&self,
		outside: &mut crate::OutsideTx,
		account: &Account,
	) -> Result<()> {
		self.account_valid_with(outside, account, Recheck::Online)
			.await
	}
	/// [`Self::account_valid`] for an already admitted stream frame, whose caller
	/// has just made the interactive check with the same `recheck`. With common
	/// authentication and [`Recheck::WithinT`], that check's answer, reused within
	/// T, stands for the Authentication Server's, so the origin is not asked again
	/// on every frame (#876 decisions 2, 4 and 5). The local checks still run.
	pub async fn account_valid_with(
		&self,
		outside: &mut crate::OutsideTx,
		account: &Account,
		recheck: Recheck,
	) -> Result<()> {
		if account.disabled_at.is_some() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended));
		}
		let policy = self
			.accounts
			.policy()
			.ok_or_else(|| Error::NotFound("dashboard sign-in is not configured".into()))?;
		if policy.require_identity(&account.issuer).is_err() {
			// Removing a restriction takes effect durably at this boundary. Keep
			// generic OIDC's request rejection and background issuer retirement.
			if policy.issuers.retires_refused() {
				self.disable(outside, account.id, None).await?;
			}
			return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
		}
		if let Some(authority) = &policy.authority {
			if matches!(recheck, Recheck::WithinT) {
				return Ok(());
			}
			authority.validate_origin(account.id).await?;
			return self
				.accounts
				.record_valid(outside, account.id, self.accounts.now(), None)
				.await;
		}
		let Some(status) = &self.status else {
			return Ok(());
		};
		let now = self.accounts.now();
		if account
			.last_valid_at
			.is_some_and(|last| last > now - Duration::seconds(STATUS_FRESH_SECONDS))
		{
			return Ok(());
		}
		// The deadline begins before provider IO, including a slow response body.
		match status.lookup(&account.issuer, &account.subject).await {
			Ok(status) if !status.disabled => {
				self.accounts
					.record_valid(outside, account.id, now, status.valid_since)
					.await
			}
			Ok(_) => {
				self.disable(outside, account.id, Some(now)).await?;
				Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended))
			}
			Err(_)
				if account
					.last_valid_at
					.is_some_and(|last| last > now - Duration::seconds(STATUS_LIMIT_SECONDS)) =>
			{
				Ok(())
			}
			Err(_) => Err(Error::IdentityStatusUnavailable),
		}
	}
	pub async fn disable(
		&self,
		outside: &mut crate::OutsideTx,
		identity: Uuid,
		started: Option<DateTime<Utc>>,
	) -> Result<()> {
		if self
			.accounts
			.disable_if_current(outside, identity, started)
			.await?
		{
			self.accounts
				.mark_waiting_disabled(outside, identity)
				.await?;
		}
		Ok(())
	}
	pub async fn resume(&self, outside: &mut crate::OutsideTx, identity: Uuid) -> Result<()> {
		let mut scope = self.accounts.recovery().await?;
		let account = scope.account(outside, identity).await?;
		if account.disabled_at.is_some()
			|| account.last_valid_at.is_none_or(|last| {
				last <= self.accounts.now() - Duration::seconds(STATUS_FRESH_SECONDS)
			}) {
			return Ok(());
		}
		for run in scope.waiting(outside, identity).await? {
			if scope.resume_original(identity, run).await? {
				scope.notify();
			}
		}
		Ok(())
	}
	pub async fn active(&self, outside: &mut crate::OutsideTx) -> Result<Vec<Account>> {
		self.reconcile_policy(outside).await?;
		self.accounts.active(outside).await
	}
	pub async fn restore(&self, outside: &mut crate::OutsideTx, identity: Uuid) -> Result<()> {
		let policy = self
			.accounts
			.policy()
			.ok_or_else(|| Error::NotFound("dashboard sign-in is not configured".into()))?;
		let mut scope = self.accounts.recovery().await?;
		let account = scope.account(outside, identity).await?;
		if policy.require_identity(&account.issuer).is_err() || account.disabled_at.is_none() {
			return Err(Error::Conflict(
				"identity is not disabled for the configured issuer".into(),
			));
		}
		let started = self.accounts.now();
		if let Some(status) = &self.status
			&& status
				.lookup(&account.issuer, &account.subject)
				.await?
				.disabled
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::AccountSuspended));
		}
		scope.restore(outside, identity, started).await
	}
	pub async fn refresh(&self, outside: &mut crate::OutsideTx, account: Account) {
		let policy = self.accounts.policy();
		if policy
			.as_ref()
			.is_some_and(|policy| policy.require_identity(&account.issuer).is_err())
		{
			if let Err(error) = self.disable(outside, account.id, None).await {
				tracing::warn!(identity_id=%account.id, %error, "old-issuer identity could not be disabled");
			}
			return;
		}
		if self.status.is_none()
			&& policy
				.as_ref()
				.is_none_or(|policy| policy.authority.is_none())
		{
			return;
		}
		match self.account_valid(outside, &account).await {
			Ok(()) => {
				if let Err(error) = self.resume(outside, account.id).await {
					tracing::warn!(identity_id=%account.id, %error, "status recovery check failed");
				}
			}
			Err(error)
				if !matches!(
					error,
					Error::ForbiddenBecause(_)
						| Error::IdentityDisabled
						| Error::AccountSuspended { .. }
						| Error::IdentityStatusUnavailable
				) =>
			{
				tracing::warn!(identity_id=%account.id, "issuer status refresh did not establish validity");
			}
			Err(_) => {}
		}
	}
}

pub async fn backchannel_logout(
	outside: &mut crate::OutsideTx,
	scope: &dyn crate::ports::authorization::dashboard::BackchannelLogout,
	token: &str,
) -> Result<()> {
	let verified = scope.verified_claims(token).await?;
	let claims =
		aidash_domain::identity::dashboard::logout_claims(&verified, scope.now().timestamp())?;
	scope.revoke(outside, &claims).await
}

#[cfg(test)]
mod tests;
