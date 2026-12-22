//! An authority kept between transactions, for work that waits on a provider.
use super::{Access, Pool, Within};
use crate::Result;
use crate::apps::{
	federation::remote::services::wire::Wire, identity::services::identity::SubjectIdentity,
};
use aidash_application::{OutsideTx, tenancy::TenancyScope};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Who an admitted [`Access`] acts for, kept after its transaction ends.
///
/// It holds no transaction, policy snapshot or earlier decision, so having one
/// permits nothing (ADR 0234). Every [`Self::scoped`] call checks the credential
/// binding, locks the current policy and credential, and decides again.
pub(crate) struct PinnedAuthority {
	pool: Pool,
	wire: Option<Wire>,
	node_id: String,
	node: Option<aidash_domain::nodes::NodeName>,
	node_address: Option<String>,
	identity: SubjectIdentity,
	subjects: Vec<String>,
	context: Value,
	environment: Value,
	/// The catalog entries admitted before pinning. A pinned authority admits
	/// no other version that needs an approval.
	approved_catalog: BTreeSet<(String, String)>,
	read_run: Option<Uuid>,
	read_grant: Option<Uuid>,
}

impl Access {
	/// Keep this authority for later transactions on `pool`. Pinning itself
	/// opens none, so a caller may do it while its own transaction is open.
	pub(crate) fn pinned(&self, pool: &Pool) -> Result<PinnedAuthority> {
		self.tx.ensure_usable()?;
		Ok(PinnedAuthority {
			pool: pool.clone(),
			wire: self.wire.clone(),
			node_id: self.node_id.clone(),
			node: self.node.clone(),
			node_address: self.node_address.clone(),
			identity: self.identity.clone(),
			subjects: self.subjects.clone(),
			context: self.context.clone(),
			environment: self.environment.clone(),
			approved_catalog: self.approved_catalog.clone(),
			read_run: self.read_run,
			read_grant: self.read_grant,
		})
	}
}

impl PinnedAuthority {
	/// The scope of every transaction this authority opens: its subject's Tenant.
	pub(crate) fn tenancy(&self) -> Result<TenancyScope> {
		self.identity.tenancy()
	}

	/// Run `work` under this authority in one transaction of its own. It
	/// commits, or rolls back and keeps the denials, before this returns.
	pub(crate) fn scoped<'o, T: Send + 'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: impl for<'a> FnOnce(&'a mut Access, Within<'a, 'o>) -> BoxFuture<'a, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		let setup = Box::pin(async move {
			let mut access = Access::begin_on(
				&self.pool,
				&self.node_id,
				self.wire.clone(),
				&self.identity,
				super::Proof::Now { exclusive: false },
			)
			.await?;
			access.node = self.node.clone();
			access.node_address = self.node_address.clone();
			access.subjects = self.subjects.clone();
			access.context = self.context.clone();
			access.environment = self.environment.clone();
			access.read_run = self.read_run;
			access.read_grant = self.read_grant;
			access.approved_catalog = self.approved_catalog.clone();
			// Confines the catalog to `approved_catalog`. The lease it was admitted
			// under has ended, so every admission takes its own locks.
			access.inherited_lease = true;
			access.lease_ended = true;
			Ok(Some(access))
		});
		let scoped = Access::scoped_boxed(outside, setup, work);
		Box::pin(async move {
			scoped
				.await
				.map(|value| value.expect("a pinned authority always opens"))
		})
	}
}
