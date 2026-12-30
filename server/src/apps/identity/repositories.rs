//! Policy ports preserve the caller's transaction and policy/audit lock lifetime.
use super::models::{AuthorizationBundle, AuthorizationDecision};
use crate::database::native::Pool;
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	OutsideTx, Result,
	authorization::Snapshot,
	outside_tx::Within,
	ports::{AuthorizationScope, AuthorizationStore, AuthorizationTransaction},
};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reinhardt::db::backends::TransactionExecutor;
use std::marker::PhantomData;

pub struct PolicyRepository {
	pub pool: Pool,
}

pub struct NativePolicyScope<'a>(pub &'a mut dyn TransactionExecutor);

#[async_trait]
impl AuthorizationScope for NativePolicyScope<'_> {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot> {
		Ok(AuthorizationBundle::lock_snapshot(self.0, tenant, false).await?)
	}

	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		Ok(AuthorizationDecision::append(self.0, tenant, input, decision).await?)
	}
}

/// Compound SQL transactions keep their existing connection and isolation level.
pub struct SqlPolicyScope<'a>(pub &'a mut crate::database::native::Transaction);

#[async_trait]
impl AuthorizationScope for SqlPolicyScope<'_> {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot> {
		Ok(super::services::core::Authorization::load(self.0, tenant).await?)
	}

	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		Ok(super::services::core::Authorization::record(self.0, tenant, input, decision).await?)
	}
}

struct PolicyTransaction<'a>(&'a mut dyn TransactionExecutor);

#[async_trait]
impl AuthorizationScope for PolicyTransaction<'_> {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot> {
		NativePolicyScope(self.0).load(tenant).await
	}

	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		NativePolicyScope(self.0)
			.record_decision(tenant, input, decision)
			.await
	}
}

/// Waits for the policy row as an Authority Change. A first policy has no
/// running work to wait for, so only its Tenant is held. A transaction that
/// also locks its caller's identity calls this first (ADR 0256).
///
/// Returns the refusal when there is no row to hold. Give it only after the
/// caller is authorized, and do not call this again: a missing row is not
/// recorded as held, so a second attempt would break the lock order.
pub(crate) async fn lock_replaced_policy(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	expected_revision: i64,
) -> crate::Result<Option<crate::Error>> {
	if expected_revision == 0 {
		let exists = super::models::Tenant::exists(tx, tenant).await?;
		return Ok((!exists).then(|| crate::Error::NotFound("tenant".into())));
	}
	match AuthorizationBundle::lock_frozen(tx, tenant, true).await {
		Ok(_) => Ok(None),
		Err(crate::Error::NotFound(_)) => Ok(Some(crate::Error::Conflict(
			"authorization revision changed".into(),
		))),
		Err(error) => Err(error),
	}
}

pub(crate) async fn replace_policy_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	expected_revision: i64,
	bundle: &PolicyBundle,
	actor: &str,
) -> crate::Result<i64> {
	let document = serde_json::to_value(bundle)?;
	if let Some(refusal) = lock_replaced_policy(tx, tenant, expected_revision).await? {
		return Err(refusal);
	}
	AuthorizationBundle::replace(tx, tenant, expected_revision, document, actor, None).await
}

#[async_trait]
impl AuthorizationTransaction for PolicyTransaction<'_> {
	async fn replace(
		&mut self,
		tenant: &str,
		expected_revision: i64,
		bundle: &PolicyBundle,
		actor: &str,
	) -> Result<i64> {
		Ok(replace_policy_in(self.0, tenant, expected_revision, bundle, actor).await?)
	}
}

impl AuthorizationStore for PolicyRepository {
	fn with_transaction<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		scope: &'o TenancyScope,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn AuthorizationTransaction,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let pool = &self.pool;
		Box::pin(async move {
			pool.scoped_boxed(outside, scope, move |tx, _within| {
				Box::pin(async move {
					let mut transaction = PolicyTransaction(tx.as_mut());
					work(&mut transaction, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
}

pub(crate) mod catalog;

pub(crate) mod catalog_mutation;

pub(crate) mod catalog_approvals;
pub(crate) mod catalog_carry;
pub(crate) mod catalog_node_copy;
pub(crate) mod catalog_requests;
pub(crate) mod catalog_review;
pub(crate) mod catalog_withdrawal;

pub(crate) mod dependencies;

pub(crate) mod foreign_reads;

pub(crate) mod execution;

pub(crate) mod admission;

pub(crate) mod visibility;

pub(crate) mod worker_tasks;

pub(crate) mod tools;

pub(crate) mod remote_commands;

pub(crate) mod peer_admission;

pub(crate) mod peer_mappings;

pub mod remote_grants;

pub(crate) mod dashboard;

pub(crate) mod personal_tenant;

pub(crate) mod node_deletions;
pub(crate) mod node_registrations;
pub(crate) mod nodes;
pub(crate) mod receiving_keys;
pub(crate) mod tenant_deletions;
pub(crate) mod tenant_purge;
pub(crate) mod tenants;
pub(crate) mod time_zones;
pub(crate) mod tool_asks;

pub(crate) mod invitations;

pub(crate) mod home_execution;

pub(crate) mod desktop;
pub(crate) mod mcp_oauth;

pub(crate) mod approval_decider;
pub(crate) mod approval_preferences;
pub mod plan_connections;
pub mod provider_credentials;
pub mod retired_secrets;

pub mod secret_store;

pub mod tenant_secrets;

pub(crate) mod node_purge;

pub mod node_recovery;

pub(crate) mod budgets;
pub(crate) mod conductor_model;
pub(crate) mod data_protection;
pub(crate) mod execution_settings;
pub(crate) mod flows;
pub(crate) mod goal_judge;
pub(crate) mod manual_keys;
pub mod oauth_clients;
pub(crate) mod standing_instructions;
pub(crate) mod subnodes;

pub mod connection_policy;

pub mod oauth_connections;

pub(crate) mod embedding_settings;
pub mod site_signins;

async fn run_scoped<T: Send + 'static>(
	pool: &Pool,
	scope: TenancyScope,
	work: impl for<'t> FnOnce(
		&'t mut crate::database::native::Transaction,
	) -> BoxFuture<'t, crate::Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	let pool = pool.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			pool.scoped_boxed(outside, &scope, move |tx, _within| work(tx))
				.await
		})
	})
	.await
	.map_err(|error| crate::Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value.map_err(Into::into)
}
