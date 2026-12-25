//! The Tenant's own policy, which a Tenant Administrator reads and replaces
//! through its Mapping (#356, #357; ADR 0021 and ADR 0026 amended).
use super::{AdministrationActor, AdministrationEvent, TenantAdministrator, rules};
use crate::apps::identity::models::{
	AuthorizationDecision, AuthorizationDecisionCount, AuthorizationRevision,
};
use crate::authorization::Snapshot;
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use reinhardt::db::orm::AtomicTransaction;
use serde_json::{Value, json};

impl TenantAdministrator {
	pub(crate) async fn locked_for(
		&self,
		tx: &mut AtomicTransaction,
		action: &str,
		exclusive: bool,
	) -> Result<Snapshot> {
		let snapshot = self.lock(tx, exclusive).await?;
		self.require(tx, &snapshot, action, rules::COLLECTION, json!({}))
			.await?;
		Ok(snapshot)
	}

	/// Evaluates under the locked policy without taking the audit cursor yet.
	/// Callers that lock more tables append the returned decision at the end.
	pub(crate) async fn locked_authorized(
		&self,
		tx: &mut AtomicTransaction,
		action: &str,
		exclusive: bool,
	) -> Result<(Snapshot, (Evaluation, Decision))> {
		let snapshot = self.lock(tx, exclusive).await?;
		let decision = self.authorize(&snapshot, action, rules::COLLECTION, json!({}))?;
		Ok((snapshot, decision))
	}

	/// [`Self::locked_authorized`] for a change of the Tenant's own settings.
	/// The Tenant row serializes such changes and ranks between the policy and
	/// this administrator's credential, so it is taken between them.
	pub(crate) async fn locked_settings(
		&self,
		tx: &mut AtomicTransaction,
		action: &str,
		exclusive: bool,
	) -> Result<(Snapshot, (Evaluation, Decision))> {
		let snapshot = self.lock_settings(tx, exclusive).await?;
		let decision = self.authorize(&snapshot, action, rules::COLLECTION, json!({}))?;
		Ok((snapshot, decision))
	}

	/// [`Self::locked_for`] for an Authority Change decided by [`Self::may_change`].
	pub(crate) async fn locked_change_authorized(
		&self,
		tx: &mut AtomicTransaction,
		action: &str,
		exclusive: bool,
	) -> Result<(Snapshot, (Evaluation, Decision))> {
		let snapshot = self.lock_change(tx, exclusive, action).await?;
		let decision = self.authorize(&snapshot, action, rules::COLLECTION, json!({}))?;
		Ok((snapshot, decision))
	}

	pub(crate) async fn policy_snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
	) -> Result<Snapshot> {
		db.atomic_with(outside, &self.scope()?, async |tx| {
			self.locked_for(tx, rules::POLICY_READ, false).await
		})
		.await
	}

	pub(crate) async fn policy_revisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		after: i64,
		limit: i64,
	) -> Result<Vec<Value>> {
		db.atomic_with(outside, &self.scope()?, async |tx| {
			self.locked_for(tx, rules::POLICY_READ, false).await?;
			AuthorizationRevision::page(tx, self.tenant(), after, limit).await
		})
		.await
	}

	/// Evaluates a scenario on the current policy without writing it to the
	/// decision log, where it could not be told apart from a real decision.
	pub(crate) async fn simulate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		input: &Evaluation,
	) -> Result<Decision> {
		input.validate()?;
		db.atomic_with(outside, &self.scope()?, async |tx| {
			let snapshot = self.locked_for(tx, rules::POLICY_READ, false).await?;
			let mut decision = snapshot.bundle.evaluate(input);
			decision.revision = snapshot.revision;
			Ok(decision)
		})
		.await
	}

	pub(crate) async fn decisions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		after: i64,
		limit: i64,
		include_counts: bool,
	) -> Result<Vec<Value>> {
		db.atomic_with(outside, &self.scope()?, async |tx| {
			self.locked_for(tx, rules::DECISION_READ, false).await?;
			if include_counts {
				AuthorizationDecisionCount::page(tx, self.tenant(), after, limit).await
			} else {
				AuthorizationDecision::page(tx, self.tenant(), after, limit).await
			}
		})
		.await
	}

	/// The Tenant's Safety Stop records, under the same authority as its
	/// decisions. The Tenant's lock refuses a deleted or purged Tenant first.
	pub(crate) async fn safety_stops(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		offset: u64,
		limit: u32,
	) -> Result<Vec<aidash_domain::safety_stop::Record>> {
		db.atomic_with(outside, &self.scope()?, async |tx| {
			self.locked_for(tx, rules::DECISION_READ, false).await?;
			crate::apps::execution::models::safety_stops::RunSafetyStop::list(
				tx,
				self.tenant(),
				offset,
				limit.min(200),
			)
			.await
		})
		.await
	}

	/// Replaces the whole policy. Holding `policy.update` is every authority
	/// within the Tenant, so the replacement may change this administrator's
	/// own subject; it still has to leave someone who can repair the policy.
	pub(crate) async fn replace_policy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		actor: &AdministrationActor,
		expected_revision: i64,
		bundle: &PolicyBundle,
	) -> Result<Snapshot> {
		aidash_application::authorization::validate_replacement(
			self.tenant(),
			expected_revision,
			bundle,
			&self.revision_actor(),
		)?;
		let exclusive = self.may_change(outside, db, rules::POLICY_UPDATE).await?;
		db.atomic_with(outside, &self.scope()?, async |tx| {
			let (mut snapshot, (evaluation, decision)) = self
				.locked_change_authorized(tx, rules::POLICY_UPDATE, exclusive)
				.await?;
			if snapshot.revision != expected_revision {
				return Err(Error::Conflict("authorization revision changed".into()));
			}
			snapshot.bundle = bundle.clone();
			self.require_remaining_administrator(tx, &snapshot.bundle, None)
				.await?;
			snapshot.revision = self.save_policy(tx, &snapshot).await?;
			actor
				.record(
					tx,
					AdministrationEvent {
						action: rules::POLICY_UPDATE,
						identity: None,
						registration: None,
						mapping: None,
						tenant: Some(self.tenant()),
						subject: None,
						invitation: None,
					},
				)
				.await?;
			AuthorizationDecision::append(tx, self.tenant(), &evaluation, &decision).await?;
			Ok(snapshot)
		})
		.await
	}
}
