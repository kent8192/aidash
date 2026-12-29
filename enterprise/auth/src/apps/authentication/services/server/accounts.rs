// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Account changes and their proofs commit together in the authentication schema.
use super::Authentication;
use crate::{Result, store::AuthScope};
use aidash_domain::accounts::*;
use chrono::{DateTime, Utc};
use uuid::Uuid;

impl Authentication {
	/// A verified source can choose its first Account only once.
	pub(crate) async fn register(&self, proof: Uuid) -> Result<()> {
		let mut tx = self.store.scope().await?;
		let account = Uuid::new_v4();
		if tx.account(account).await?.is_some() {
			return Err(AccountError::AlreadyAssigned.into());
		}
		let now = Utc::now();
		let mut identity = proven_identity(&mut tx, proof, now).await?;
		if identity.first_account.is_some() {
			return Err(AccountError::AlreadyAssigned.into());
		}
		identity.attach(account)?;
		tx.save_account(&Account {
			id: account,
			status: AccountStatus::Active,
			session_epoch: 0,
			suspension_epoch: 0,
			resumable_suspension_epochs: Vec::new(),
		})
		.await?;
		tx.save_identity(&identity).await?;
		tx.commit().await?;
		Ok(())
	}

	/// Both proofs come from explicit reauthentication and are consumed together.
	pub(crate) async fn link(
		&self,
		account: Uuid,
		account_proof: Uuid,
		target_proof: Uuid,
	) -> Result<()> {
		let mut tx = self.store.scope().await?;
		let now = Utc::now();
		let source = proven_account(&mut tx, account, account_proof, now).await?;
		let mut target = proven_identity(&mut tx, target_proof, now).await?;
		if source.id == target.id {
			return Err(AccountError::FreshProofRequired.into());
		}
		target.attach(account)?;
		tx.save_identity(&target).await?;
		tx.commit().await?;
		Ok(())
	}

	/// Prove a different usable login method. Its successful fresh proof also
	/// establishes that removing the target cannot remove the last usable one.
	pub(crate) async fn unlink(
		&self,
		account: Uuid,
		target: Uuid,
		other_proof: Uuid,
	) -> Result<()> {
		let mut tx = self.store.scope().await?;
		let now = Utc::now();
		let other = proven_account(&mut tx, account, other_proof, now).await?;
		if other.id == target {
			return Err(AccountError::LastLoginMethod.into());
		}
		let mut target = tx.identity(target).await?.ok_or(AccountError::NotFound)?;
		if target.first_account != Some(account) || !target.linked {
			return Err(AccountError::ProvenanceMismatch.into());
		}
		target.linked = false;
		tx.save_identity(&target).await?;
		tx.revoke_identity_sessions(target.id, now).await?;
		tx.commit().await?;
		Ok(())
	}

	pub(crate) async fn suspend(&self, administrator: Administrator, account: Uuid) -> Result<()> {
		require_administrator(administrator)?;
		let mut tx = self.store.scope().await?;
		let mut account = tx.account(account).await?.ok_or(AccountError::NotFound)?;
		account.status = AccountStatus::Suspended;
		account.suspension_epoch = account
			.suspension_epoch
			.checked_add(1)
			.ok_or(AccountError::EpochExhausted)?;
		account.session_epoch = account
			.session_epoch
			.checked_add(1)
			.ok_or(AccountError::EpochExhausted)?;
		tx.save_account(&account).await?;
		tx.revoke_account_sessions(account.id, Utc::now()).await?;
		tx.commit().await?;
		Ok(())
	}

	/// Restores eligibility without reviving sessions. An administrator can also
	/// authorize recovery of work paused under this suspension's epoch.
	pub(crate) async fn restore(
		&self,
		administrator: Administrator,
		account: Uuid,
		resume_paused_work: bool,
	) -> Result<()> {
		require_administrator(administrator)?;
		let mut tx = self.store.scope().await?;
		let mut account = tx.account(account).await?.ok_or(AccountError::NotFound)?;
		if resume_paused_work
			&& account.status == AccountStatus::Suspended
			&& !account
				.resumable_suspension_epochs
				.contains(&account.suspension_epoch)
		{
			account
				.resumable_suspension_epochs
				.push(account.suspension_epoch);
		}
		account.status = AccountStatus::Active;
		tx.save_account(&account).await?;
		tx.commit().await?;
		Ok(())
	}

	/// Caller must already authenticate ownership of this product/device's
	/// opaque session. This revokes only that session, never durable work.
	pub(crate) async fn logout(&self, session: Uuid) -> Result<()> {
		let mut tx = self.store.scope().await?;
		let mut session = tx.session(session).await?.ok_or(AccountError::NotFound)?;
		session.revoked_at = Some(Utc::now());
		tx.save_session(&session).await?;
		tx.commit().await?;
		Ok(())
	}

	/// The caller verifies service/client ownership of the opaque Session first.
	pub(crate) async fn logout_all_authenticated(&self, session: Uuid) -> Result<()> {
		let mut tx = self.store.scope().await?;
		let session = tx.session(session).await?.ok_or(AccountError::NotFound)?;
		let mut account = tx
			.account(session.account_id)
			.await?
			.ok_or(AccountError::NotFound)?;
		let identity = tx
			.identity(session.identity_id)
			.await?
			.ok_or(AccountError::NotFound)?;
		if interactive_validity(&session, &account, &identity, Utc::now()) != Validity::Active {
			return Err(AccountError::InvalidAuthentication.into());
		}
		account.session_epoch = account
			.session_epoch
			.checked_add(1)
			.ok_or(AccountError::EpochExhausted)?;
		tx.save_account(&account).await?;
		tx.revoke_account_sessions(account.id, Utc::now()).await?;
		tx.commit().await?;
		Ok(())
	}
}

async fn proven_identity(
	tx: &mut AuthScope,
	proof: Uuid,
	now: DateTime<Utc>,
) -> Result<ExternalIdentity> {
	let proof_record = tx
		.consume_proof(proof)
		.await?
		.ok_or(AccountError::FreshProofRequired)?;
	if proof_record.id != proof || !proof_record.valid_at(now) {
		return Err(AccountError::FreshProofRequired.into());
	}
	let identity = tx
		.identity(proof_record.identity_id)
		.await?
		.ok_or(AccountError::NotFound)?;
	if identity.validity(now) != Validity::Active {
		return Err(AccountError::InvalidAuthentication.into());
	}
	Ok(identity)
}
async fn proven_account(
	tx: &mut AuthScope,
	account: Uuid,
	proof: Uuid,
	now: DateTime<Utc>,
) -> Result<ExternalIdentity> {
	let source = proven_identity(tx, proof, now).await?;
	let account_record = tx.account(account).await?.ok_or(AccountError::NotFound)?;
	if account_record.status != AccountStatus::Active
		|| !source.linked
		|| source.first_account != Some(account)
	{
		return Err(AccountError::InvalidAuthentication.into());
	}
	Ok(source)
}
fn require_administrator(administrator: Administrator) -> Result<()> {
	if administrator != Administrator::Authentication {
		return Err(AccountError::AdministratorRequired.into());
	}
	Ok(())
}
