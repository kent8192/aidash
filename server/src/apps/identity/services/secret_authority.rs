//! The authority behind a person's change of a stored secret (ADR 0234).
//!
//! A change writes to the Secret Store between the decision that allowed it and
//! the record that makes the new value usable. An Authority Change can commit
//! in that time, so the decision is taken again in the transaction that commits
//! the record. Nothing external runs after it, and its locks last to the commit.
use crate::{
	Error, Result,
	apps::federation::remote::services::wire::Wire,
	authorization::{access::Access, identity::SubjectIdentity},
	database::native::Transaction,
};
use aidash_application::OutsideTx;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::Arc;

/// What the caller must still be allowed to do, checked in the transaction
/// that acts on it.
pub(crate) type Check =
	Arc<dyn for<'a> Fn(&'a mut Access) -> BoxFuture<'a, Result<()>> + Send + Sync>;

/// Requires `action` on one resource again.
pub(crate) fn still_allowed(
	kind: &'static str,
	key: &str,
	attributes: Value,
	action: impl Into<String>,
) -> Check {
	let (key, action) = (key.to_owned(), action.into());
	Arc::new(move |access: &mut Access| -> BoxFuture<'_, Result<()>> {
		let resource = access.resource(kind, &key, attributes.clone());
		let action = action.clone();
		Box::pin(async move { access.recheck(&resource, &action).await })
	})
}

/// Requires the caller to be a person of the Tenant, as for their own
/// connections and sign-ins.
pub(crate) fn still_a_person() -> Check {
	Arc::new(|access: &mut Access| -> BoxFuture<'_, Result<()>> {
		let person = access.require_user();
		Box::pin(async move { person })
	})
}

/// Locks the rows a change writes. See [`Authority::require_with`].
pub(crate) type Hold =
	Box<dyn for<'a> FnOnce(&'a mut Transaction) -> BoxFuture<'a, Result<()>> + Send>;

#[derive(Clone)]
pub(crate) struct Authority {
	store: crate::store::Store,
	identity: SubjectIdentity,
	check: Check,
}
impl Authority {
	/// Check the Binding online before the repository opens its transaction, on
	/// a root of its own as that transaction has.
	pub(crate) async fn preflight(authority: Option<&Self>) -> Result<Option<uuid::Uuid>> {
		let Some(authority) = authority.cloned() else {
			return Ok(None);
		};
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				authority
					.identity
					.checked_source(outside, &authority.store.pool)
					.await
			})
		})
		.await
		.map_err(|error| crate::Error::Unavailable(error.to_string()))?
	}

	pub(crate) fn new(
		store: &crate::store::Store,
		identity: &SubjectIdentity,
		check: Check,
	) -> Self {
		Self {
			store: store.clone(),
			identity: identity.clone(),
			check,
		}
	}

	/// Decides again in `tx`, on the policy, credential and session as they are
	/// now. They stay locked until `tx` ends. After a refusal `tx` can only be
	/// rolled back.
	pub(crate) async fn require(&self, tx: &mut Transaction) -> Result<()> {
		self.require_with(tx, None).await
	}

	/// [`Self::require`] for a change whose rows rank before what the check may
	/// read: an answer to a Setting Request reads its Run and Thread. `hold`
	/// locks those rows once the caller's own are locked, and decides nothing
	/// itself (ADR 0256).
	pub(crate) async fn require_with(
		&self,
		tx: &mut Transaction,
		hold: Option<Hold>,
	) -> Result<()> {
		if tx
			.scope()
			.and_then(|scope| scope.tenant_name())
			.is_none_or(|tenant| tenant.as_str() != self.identity.tenant)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let snapshot = self.identity.lock_with_mode(tx, false).await?;
		if let Some(hold) = hold {
			hold(tx).await?;
		}
		let mut access = Access::borrow(
			tx,
			self.store.deployment.as_str(),
			Some(Wire::of_store(&self.store)),
			&self.identity,
			snapshot,
		);
		(self.check)(&mut access).await?;
		access.finish_borrow().await
	}

	/// The refusal of [`Self::require`] was rolled back with the change it
	/// stopped. Decide once more on its own, so that the denial stays on record.
	pub(crate) async fn record_refusal<T>(
		&self,
		outside: &mut OutsideTx,
		result: Result<T>,
	) -> Result<T> {
		if result.as_ref().is_err_and(Error::is_forbidden) && outside.is_usable() {
			let recorded = Access::scoped(outside, &self.store, &self.identity, async |access| {
				(self.check)(access).await
			})
			.await;
			if let Err(error) = recorded
				&& !error.is_forbidden()
			{
				tracing::warn!(%error, "a refused secret change was not recorded");
			}
		}
		result
	}
}
