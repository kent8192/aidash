//! Policy ports preserve the caller's transaction and policy/audit lock lifetime.
use super::models::{AuthorizationBundle, AuthorizationDecision};
use crate::database::native::Pool;
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	authorization::Snapshot,
	ports::{AuthorizationScope, AuthorizationStore, AuthorizationTransaction},
};
use aidash_domain::policy::{Decision, Evaluation, PolicyBundle};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;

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

struct PolicyTransaction(Box<dyn TransactionExecutor>);

#[async_trait]
impl AuthorizationScope for PolicyTransaction {
	async fn load(&mut self, tenant: &str) -> Result<Snapshot> {
		NativePolicyScope(self.0.as_mut()).load(tenant).await
	}

	async fn record_decision(
		&mut self,
		tenant: &str,
		input: &Evaluation,
		decision: &Decision,
	) -> Result<()> {
		NativePolicyScope(self.0.as_mut())
			.record_decision(tenant, input, decision)
			.await
	}
}

#[async_trait]
impl AuthorizationTransaction for PolicyTransaction {
	async fn replace(
		&mut self,
		tenant: &str,
		expected_revision: i64,
		bundle: &PolicyBundle,
		actor: &str,
	) -> Result<i64> {
		let document = serde_json::to_value(bundle).map_err(crate::Error::from)?;
		// Nothing has locked the policy yet, so this replacement waits for its
		// row as an Authority Change. A first policy has no running work to wait for.
		if expected_revision != 0 {
			match AuthorizationBundle::lock_frozen(self.0.as_mut(), tenant, true).await {
				// `replace` answers a missing policy as it always has.
				Ok(_) | Err(crate::Error::NotFound(_)) => {}
				Err(error) => return Err(error.into()),
			}
		}
		Ok(AuthorizationBundle::replace(
			self.0.as_mut(),
			tenant,
			expected_revision,
			document,
			actor,
			None,
		)
		.await?)
	}

	async fn commit(self: Box<Self>) -> Result<()> {
		self.0.commit().await.map_err(crate::Error::from)?;
		Ok(())
	}
}

#[async_trait]
impl AuthorizationStore for PolicyRepository {
	async fn begin(&self, scope: &TenancyScope) -> Result<Box<dyn AuthorizationTransaction>> {
		let transaction = self.pool.begin(scope).await?.into_executor().await?;
		Ok(Box::new(PolicyTransaction(transaction)))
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
