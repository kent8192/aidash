// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! How many Nodes a Tenant has, for the Tier's Node limit.
use aidash_application::OutsideTx;
use aidash_server::Result;
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use std::collections::BTreeMap;

#[async_trait]
pub trait NodeCount: Send + Sync {
	async fn nodes(&self, outside: &mut OutsideTx, tenant: &str) -> Result<u32>;

	/// The same count in the caller's transaction, which has `tenant`'s scope
	/// and holds its capacity lock.
	async fn nodes_in(&self, tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<u32>;
}

/// Current live Nodes, including the default, for attachment and Tier changes.
pub struct StoredNodes(pub aidash_server::database::native::Pool);

#[async_trait]
impl NodeCount for StoredNodes {
	async fn nodes(&self, outside: &mut OutsideTx, tenant: &str) -> Result<u32> {
		self.0
			.scoped_with(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(tenant)?,
				async |tx| {
					aidash_server::authorization::services::nodes::count_live(&mut **tx, tenant)
						.await
				},
			)
			.await
	}

	async fn nodes_in(&self, tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<u32> {
		aidash_server::authorization::services::nodes::count_live(tx, tenant).await
	}
}

/// Fixed counts for tests, one Node for a Tenant not listed.
#[derive(Default)]
pub struct FixedNodes(pub BTreeMap<String, u32>);

impl FixedNodes {
	fn fixed(&self, tenant: &str) -> u32 {
		self.0.get(tenant).copied().unwrap_or(1)
	}
}

#[async_trait]
impl NodeCount for FixedNodes {
	async fn nodes(&self, _: &mut OutsideTx, tenant: &str) -> Result<u32> {
		Ok(self.fixed(tenant))
	}

	async fn nodes_in(&self, _: &mut dyn TransactionExecutor, tenant: &str) -> Result<u32> {
		Ok(self.fixed(tenant))
	}
}
