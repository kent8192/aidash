//! The Queue owns the transaction, but each receiving Run owns its authority.
use super::{Access, BTreeSet, Error, Result, Run, Store, Uuid, native};
use crate::apps::federation::remote::services::wire::Wire;
use crate::apps::identity::repositories::execution::{Grant, QueueGrantScope};
use crate::authorization::{Authorization, access::BorrowedAccess, identity::SubjectIdentity};
use aidash_application::authorization::execution::bind_worker;
use aidash_domain::identity::execution::ExecutionGrant;

pub(super) enum Recipient<'a> {
	/// Outbox recovery must not write a decision or retire an Identity.
	Proof(&'a mut native::Transaction),
	Recheck(&'a mut Access, &'a mut BTreeSet<Uuid>),
}

impl<'a> Recipient<'a> {
	pub(super) async fn bind(self, store: &Store, run: &Run) -> Result<Option<BorrowedAccess<'a>>> {
		self.bind_with_threads(store, run, &BTreeSet::new()).await
	}

	pub(super) async fn bind_with_threads(
		mut self,
		store: &Store,
		run: &Run,
		proof_threads: &BTreeSet<Uuid>,
	) -> Result<Option<BorrowedAccess<'a>>> {
		let tx = match &mut self {
			Self::Proof(tx) => &mut **tx,
			Self::Recheck(owner, _) => owner.tx.native_mut(),
		};
		let Some(grant) = Grant::lookup(&mut **tx, run.id).await? else {
			return Ok(None);
		};
		let identity = grant.identity();
		let initial = ExecutionGrant::from(grant);
		let metadata = run.metadata();
		let grant_matched = initial.matches_worker(store.deployment.as_str(), &metadata)
			|| (run.context.is_external_agent_seat()
				&& initial.matches_external_worker(store.deployment.as_str(), &metadata));
		if tx.scope() != Some(&identity.tenancy()?) || !grant_matched {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}

		// The owner already checked upstream. A cancelled local recheck must
		// restore the executor and prevent the owner from committing a prefix.
		let snapshot = Authorization::load(tx, &identity.tenant).await?;
		let (mut reader, retire, same_credential) = match self {
			Self::Proof(tx) => {
				let mut reader = Access::borrow(
					tx,
					store.deployment.as_str(),
					Some(Wire::of_store(store)),
					&identity,
					snapshot,
				);
				reader.audit = false;
				(reader, None, false)
			}
			Self::Recheck(owner, retire) => {
				let same_credential = owner.identity.credential_id == identity.credential_id
					&& owner.identity.tenant == identity.tenant
					&& owner.identity.subject == identity.subject;
				(
					owner.borrow_recipient(&identity, snapshot)?,
					Some(retire),
					same_credential,
				)
			}
		};
		let bound: Result<()> = async {
			let access = &mut *reader;
			if let Some(id) = identity.removed_binding_in(&mut access.tx).await? {
				if let Some(retire) = retire {
					retire.insert(id);
				}
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			if same_credential {
				identity
					.recheck_same_credential(&mut access.tx, &access.snapshot)
					.await?;
			} else {
				identity
					.lock_under_policy(&mut access.tx, &access.snapshot)
					.await?;
			}
			// Pre-lock proof source Threads in ascending UUID order after
			// AuthorizationBundles (140) and AuthorizationCredentials (520) and
			// before bind_worker locks AuthorizationThreads(run.thread_id) (ADR 0256).
			if !proof_threads.is_empty() {
				super::deliveries::lock_authorization_threads(
					&mut **access.tx,
					proof_threads.clone(),
				)
				.await?;
			}
			// Re-read the grant under SHARE NOWAIT, validate the saved online
			// origin, then check thread.read with the recipient's subject chain.
			bind_worker(&mut QueueGrantScope { access }, &metadata, &initial, false).await?;
			Ok(())
		}
		.await;
		if let Err(error) = bound {
			reader.finish_borrow().await?;
			return Err(error);
		}
		Ok(Some(reader))
	}
}

/// Disablement also touches Runs in other Tenants. Never start that work
/// while the pass can still hold the Identity or a recipient Run.
pub(super) async fn retire_bindings<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	retire: BTreeSet<Uuid>,
	mut result: Result<T>,
) -> Result<T> {
	for id in retire {
		if let Err(error) = SubjectIdentity::retire_binding(outside, &store.pool, id).await {
			if result.is_ok() {
				result = Err(error);
			} else {
				tracing::warn!(%error, "retiring a Queue recipient's removed Binding failed");
			}
		}
	}
	result
}
