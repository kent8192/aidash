//! Policy evaluation is shared by HTTP, worker, and recovery callers.
use crate::tenancy::TenancyScope;
use crate::{
	Error, OutsideTx, Result,
	ports::{AuthorizationScope, AuthorizationStore},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle, identifier};
use serde::Serialize;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Snapshot {
	pub revision: i64,
	pub bundle: PolicyBundle,
}

pub struct Authorization {
	store: Arc<dyn AuthorizationStore>,
}

impl Authorization {
	pub fn new(store: Arc<dyn AuthorizationStore>) -> Self {
		Self { store }
	}

	pub async fn replace(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		expected_revision: i64,
		bundle: PolicyBundle,
		actor: &str,
	) -> Result<Snapshot> {
		validate_replacement(tenant, expected_revision, &bundle, actor)?;
		let scope = TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let actor = actor.to_owned();
		let bundle_for_work = bundle.clone();
		let slot = Arc::new(Mutex::new(None::<i64>));
		let slot_for_work = Arc::clone(&slot);
		self.store
			.with_transaction(
				outside,
				&scope,
				Box::new(move |transaction, _within| {
					Box::pin(async move {
						let revision = transaction
							.replace(&tenant, expected_revision, &bundle_for_work, &actor)
							.await?;
						*slot_for_work.lock().expect("authorization replace slot") = Some(revision);
						Ok(())
					})
				}),
			)
			.await?;
		let revision = slot
			.lock()
			.expect("authorization replace slot")
			.take()
			.ok_or_else(|| Error::Internal("authorization replace lost its revision".into()))?;
		Ok(Snapshot { revision, bundle })
	}

	pub async fn evaluate(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		input: &Evaluation,
	) -> Result<Decision> {
		let scope = TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let input = input.clone();
		let slot = Arc::new(Mutex::new(None::<Decision>));
		let slot_for_work = Arc::clone(&slot);
		self.store
			.with_transaction(
				outside,
				&scope,
				Box::new(move |transaction, _within| {
					Box::pin(async move {
						let decision = Self::evaluate_in(transaction, &tenant, &input).await?;
						*slot_for_work.lock().expect("authorization evaluate slot") =
							Some(decision);
						Ok(())
					})
				}),
			)
			.await?;
		slot.lock()
			.expect("authorization evaluate slot")
			.take()
			.ok_or_else(|| Error::Internal("authorization evaluate lost its decision".into()))
	}

	/// Callers keep this same transaction for any protected effect and its audit.
	pub async fn evaluate_in(
		transaction: &mut dyn AuthorizationScope,
		tenant: &str,
		input: &Evaluation,
	) -> Result<Decision> {
		input.validate()?;
		identifier(tenant)?;
		let snapshot = transaction.load(tenant).await?;
		let mut decision = snapshot.bundle.evaluate(input);
		decision.revision = snapshot.revision;
		transaction
			.record_decision(tenant, input, &decision)
			.await?;
		Ok(decision)
	}

	pub async fn simulate(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		input: &Evaluation,
	) -> Result<Decision> {
		input.validate()?;
		let scope = TenancyScope::tenant(tenant)?;
		let tenant = tenant.to_owned();
		let input = input.clone();
		let slot = Arc::new(Mutex::new(None::<Decision>));
		let slot_for_work = Arc::clone(&slot);
		self.store
			.with_transaction(
				outside,
				&scope,
				Box::new(move |transaction, _within| {
					Box::pin(async move {
						let snapshot = transaction.load(&tenant).await?;
						let mut decision = snapshot.bundle.evaluate(&input);
						decision.revision = snapshot.revision;
						*slot_for_work.lock().expect("authorization simulate slot") =
							Some(decision);
						Ok(())
					})
				}),
			)
			.await?;
		slot.lock()
			.expect("authorization simulate slot")
			.take()
			.ok_or_else(|| Error::Internal("authorization simulate lost its decision".into()))
	}
}

/// Native compound effects use the same validation before opening their transaction.
pub fn validate_replacement(
	tenant: &str,
	expected_revision: i64,
	bundle: &PolicyBundle,
	actor: &str,
) -> Result<()> {
	bundle.validate()?;
	identifier(actor)?;
	if bundle.tenant != tenant || expected_revision < 0 || expected_revision == i64::MAX {
		return Err(Error::Invalid(
			"tenant mismatch or invalid expected revision".into(),
		));
	}
	Ok(())
}

pub mod catalog;
pub mod refusal_note;

pub fn require_deployment_administrator(
	principal: &aidash_domain::identity::Principal,
) -> Result<()> {
	if matches!(
		principal,
		aidash_domain::identity::Principal::DeploymentAdministrator
	) {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	}
}

pub mod execution;

pub mod visibility;

pub mod visits;

pub mod lease;
pub mod threads;

pub mod projection;

pub mod journals;

pub mod stream;

pub mod records;

pub mod bounded_reads;
pub mod state;

pub mod worker_tasks;

pub mod tools;

pub mod runs;

pub mod run_details;

pub mod inference;

pub mod resume;

pub mod worker_entry;

pub mod commands;

pub mod peer;

pub mod home;

pub mod source;

pub mod dashboard;

pub mod desktop;
