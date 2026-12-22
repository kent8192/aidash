//! PostgreSQL authority scope shared by entry, retrieval, and indexing ports.
use crate::apps::knowledge::{
	serializers::service::SavedAuthority,
	services::core::{Entry, Source},
};
use crate::authorization::{
	access::Access,
	identity::{Actor, SubjectIdentity},
};
use crate::{Error, Result, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use serde_json::Value;

use uuid::Uuid;

/// The `subject` a saved authority records for a lease without a Subject.
pub(crate) const WITHOUT_SUBJECT: &str = "without_subject";

pub(crate) enum Lease<'a> {
	/// A transaction that no Subject's authority limits, for Aidash's own work.
	WithoutSubject(crate::database::native::Transaction),
	BorrowedWithoutSubject(&'a mut crate::database::native::Transaction),
	/// Recovery revalidation retains this mode through credentialless lineage.
	ProofWithoutSubject(crate::database::native::Transaction),
	BorrowedProofWithoutSubject(&'a mut crate::database::native::Transaction),
	Scoped(Box<Access>),
	Inherited(&'a mut Access),
	/// The work committed and left the database for a provider call
	/// (ADR 0224). Its owner replaces it before the next statement.
	Released,
	/// A transaction without a Subject committed for a provider call (ADR
	/// 0224). [`Lease::rejoin`] opens the next one in the same Tenancy Scope.
	Away {
		pool: crate::database::native::Pool,
		scope: Box<TenancyScope>,
		proof: bool,
	},
}
impl Lease<'_> {
	/// Begin as `actor`. A Subject works in its own Tenant; a Deployment
	/// Administrator has no knowledge authority.
	pub(crate) async fn begin(store: &Store, actor: &Actor, _thread: Uuid) -> Result<Self> {
		match actor {
			// Knowledge is Tenant content: a Deployment Administrator has none (#484).
			Actor::DeploymentAdministrator => Err(Error::Forbidden),
			Actor::Subject(identity) => Ok(Self::Scoped(Box::new(
				Access::begin(store, identity).await?,
			))),
		}
	}
	/// Begin work in `scope` without a Subject's authority, such as a worker's
	/// work for its Run.
	pub(crate) async fn within(store: &Store, scope: &TenancyScope) -> Result<Self> {
		Ok(Self::WithoutSubject(store.pool.begin(scope).await?))
	}
	/// Begin system work that reaches every Tenant's knowledge for `reason`.
	pub(crate) async fn deployment(store: &Store, reason: DeploymentScopeReason) -> Result<Self> {
		Self::within(store, &TenancyScope::Deployment(reason)).await
	}
	/// Restore the authority saved with work on `thread`.
	pub(crate) async fn restore(store: &Store, authority: Value, thread: Uuid) -> Result<Self> {
		Self::restore_with_mode(store, authority, thread, false).await
	}
	pub(crate) async fn restore_proof(
		store: &Store,
		authority: Value,
		thread: Uuid,
	) -> Result<Self> {
		Self::restore_with_mode(store, authority, thread, true).await
	}
	async fn restore_with_mode(
		store: &Store,
		authority: Value,
		thread: Uuid,
		proof: bool,
	) -> Result<Self> {
		let authority: SavedAuthority = serde_json::from_value(authority)?;
		match authority.credential {
			None if authority.subject == WITHOUT_SUBJECT
				&& authority.tenant.is_empty()
				&& authority.subjects.is_empty() =>
			{
				let tx = store
					.pool
					.begin(&store.thread_tenancy(thread).await?)
					.await?;
				Ok(if proof {
					Self::ProofWithoutSubject(tx)
				} else {
					Self::WithoutSubject(tx)
				})
			}
			Some(credential_id) => {
				let identity = SubjectIdentity {
					http_session: None,
					credential_id,
					tenant: authority.tenant,
					subject: authority.subject,
				};
				let mut access = if proof {
					Access::begin_proof(store, &identity).await?
				} else {
					Access::begin(store, &identity).await?
				};
				if authority.subjects.is_empty()
					|| !authority.subjects.contains(&access.identity.subject)
				{
					return Err(Error::Forbidden);
				}
				access.subjects = authority.subjects;
				access.worker();
				Ok(Self::Scoped(Box::new(access)))
			}
			_ => Err(Error::Forbidden),
		}
	}
	pub(crate) fn tx(&mut self) -> &mut crate::database::native::Transaction {
		match self {
			Self::WithoutSubject(tx) | Self::ProofWithoutSubject(tx) => tx,
			Self::BorrowedWithoutSubject(tx) | Self::BorrowedProofWithoutSubject(tx) => tx,
			Self::Scoped(a) => &mut a.tx,
			Self::Inherited(a) => &mut a.tx,
			Self::Released | Self::Away { .. } => {
				panic!(
					"a lease that left the database for a provider call was used before reopening"
				)
			}
		}
	}
	/// Commit and hold no transaction during a provider call (ADR 0224). An
	/// authority keeps its state, suspended, so [`Self::rejoin`] checks it
	/// again in place: what it read and left out stays with it. A borrowed
	/// transaction belongs to its lender and cannot leave.
	pub(crate) async fn leave(&mut self) -> Result<()> {
		match self {
			Self::Scoped(access) => access.suspend().await,
			Self::Inherited(access) => access.suspend().await,
			Self::WithoutSubject(_) | Self::ProofWithoutSubject(_) => {
				let proof = self.proof();
				let (Self::WithoutSubject(tx) | Self::ProofWithoutSubject(tx)) =
					std::mem::replace(self, Self::Released)
				else {
					unreachable!("matched a transaction without a Subject");
				};
				let pool = tx.pool().clone();
				let scope = Box::new(tx.scope().cloned().ok_or_else(|| {
					Error::Conflict("a transaction without a Tenancy Scope cannot leave".into())
				})?);
				tx.commit().await?;
				*self = Self::Away { pool, scope, proof };
				Ok(())
			}
			Self::BorrowedWithoutSubject(_) | Self::BorrowedProofWithoutSubject(_) => Err(
				Error::Conflict("a borrowed transaction cannot leave the database".into()),
			),
			Self::Released | Self::Away { .. } => Ok(()),
		}
	}
	/// Whether the lease holds no transaction: it left for a provider call
	/// and did not come back, or its owner released it.
	pub(crate) fn is_away(&self) -> bool {
		match self {
			Self::Released | Self::Away { .. } => true,
			Self::Scoped(access) => !access.tx.is_active(),
			Self::Inherited(access) => !access.tx.is_active(),
			Self::WithoutSubject(_)
			| Self::ProofWithoutSubject(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_) => false,
		}
	}
	/// Come back after [`Self::leave`] in a new transaction. A Run's worker
	/// authority is refreshed as a tool's return refreshes it; a Subject's
	/// binding and policy snapshot are checked again; a transaction without
	/// a Subject reopens in its Tenancy Scope. The caller then rechecks the
	/// rows it read before, which nothing held in between.
	pub(crate) async fn rejoin(&mut self, store: &Store) -> Result<()> {
		match self {
			Self::Scoped(access) => access.rejoin(store).await,
			Self::Inherited(access) => access.rejoin(store).await,
			Self::Away { pool, scope, proof } => {
				let tx = pool.begin(scope).await?;
				*self = if *proof {
					Self::ProofWithoutSubject(tx)
				} else {
					Self::WithoutSubject(tx)
				};
				Ok(())
			}
			Self::Released => Err(Error::Conflict(
				"a lease its owner released cannot come back".into(),
			)),
			Self::WithoutSubject(_)
			| Self::ProofWithoutSubject(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_) => Ok(()),
		}
	}
	pub(crate) fn access(&mut self) -> Option<&mut Access> {
		match self {
			Self::WithoutSubject(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::ProofWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_)
			| Self::Released
			| Self::Away { .. } => None,
			Self::Scoped(a) => Some(a),
			Self::Inherited(a) => Some(a),
		}
	}

	/// The Access of a person's or a peer's request. Work of the server itself has none, and
	/// what needs one is refused to it.
	pub(crate) fn require_access(&mut self) -> Result<&mut Access> {
		self.access().ok_or(Error::Forbidden)
	}
	/// This lease serves a list or a search, which leaves a silent Node alone for
	/// a while (#770).
	pub(crate) fn lists(&mut self) {
		if let Some(access) = self.access() {
			access.lists = true;
		}
	}
	pub(crate) fn begin_row(&mut self) {
		if let Some(access) = self.access() {
			access.begin_row();
		}
	}
	pub(crate) fn row_silence(&self) -> Option<String> {
		match self {
			Self::Scoped(access) => access.row_silence(),
			Self::Inherited(access) => access.row_silence(),
			_ => None,
		}
	}
	pub(crate) fn set_row_silence(&mut self, node: Option<String>) {
		if let Some(access) = self.access() {
			access.set_row_silence(node);
		}
	}
	pub(crate) fn take_row_silence(&mut self) -> Option<String> {
		self.access().and_then(|access| access.take_row_silence())
	}
	/// A native read loop leaves one item out because a Node did not answer.
	pub(crate) fn leave_out(
		&mut self,
		node: &str,
		kind: aidash_domain::unconfirmed::Kind,
		thread: Uuid,
	) {
		if let Some(access) = self.access() {
			access.leave_out(node, kind, thread);
		}
	}
	/// What native read loops left out since the last call.
	pub(crate) fn take_unconfirmed(&mut self) -> aidash_domain::unconfirmed::Tally {
		self.access()
			.map(|access| access.take_unconfirmed())
			.unwrap_or_default()
	}
	pub(crate) fn proof(&self) -> bool {
		match self {
			Self::ProofWithoutSubject(_) | Self::BorrowedProofWithoutSubject(_) => true,
			Self::Away { proof, .. } => *proof,
			Self::WithoutSubject(_) | Self::BorrowedWithoutSubject(_) | Self::Released => false,
			Self::Scoped(access) => !access.audit,
			Self::Inherited(access) => !access.audit,
		}
	}
	pub(crate) fn durable(&mut self) {
		if let Some(access) = self.access() {
			access.durable_audit = true;
		}
	}
	pub(crate) fn saved(&mut self) -> Result<Value> {
		if matches!(self, Self::Released | Self::Away { .. }) {
			return Err(Error::Conflict(
				"a lease that left the database has no authority to save".into(),
			));
		}
		let saved = match self.access() {
			None => SavedAuthority {
				credential: None,
				tenant: String::new(),
				subject: WITHOUT_SUBJECT.into(),
				subjects: vec![],
			},
			Some(a) => SavedAuthority {
				credential: Some(a.identity.credential_id),
				tenant: a.identity.tenant.clone(),
				subject: a.identity.subject.clone(),
				subjects: a.subjects.clone(),
			},
		};
		Ok(serde_json::to_value(saved)?)
	}
	pub(crate) async fn finish<T>(self, result: Result<T>) -> Result<T> {
		match self {
			Self::WithoutSubject(tx) | Self::ProofWithoutSubject(tx) => {
				if result.is_ok() {
					tx.commit().await?;
				} else {
					tx.rollback().await?;
				}
				result
			}
			Self::Scoped(a) => a.finish(result).await,
			Self::Inherited(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_)
			| Self::Released => result,
			// Nothing open to commit; the work ended away from the database.
			Self::Away { .. } => result,
		}
	}
	pub(crate) async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		if self.access().is_none() {
			if action == super::mutations::SEMANTIC_INDEX_MANAGE {
				crate::authorization::remote::deployment_administrator::thread_tenant(
					self.tx(),
					thread,
				)
				.await?;
			} else {
				crate::authorization::remote::deployment_administrator::require(self.tx(), thread)
					.await?;
			}
		}
		if let Some(a) = self.access() {
			if crate::apps::identity::services::access::subnode_thread_write(action)
				&& a.read_run.is_none()
			{
				crate::apps::workspaces::models::Thread::lock_for_authorization(
					&mut **a.tx,
					thread,
				)
				.await?;
			}
			let resource = a.thread(thread).await?;
			a.require(&resource, "thread.read").await?;
			a.require(&resource, action).await?;
		}
		Ok(())
	}
	pub(crate) async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool> {
		aidash_application::semantic::visibility::permits(
			&mut crate::bootstrap::semantic_disclosure_scope(self),
			&entry.clone().into(),
			action,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>> {
		aidash_application::semantic::visibility::source(
			&mut crate::bootstrap::semantic_disclosure_scope(self),
			thread,
			source,
		)
		.await
		.map_err(Into::into)
	}
}
