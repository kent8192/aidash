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
	/// (ADR 0224). It must be reopened before its next statement.
	Released,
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
			Self::Released => {
				panic!(
					"a lease that left the database for a provider call was used before reopening"
				)
			}
		}
	}
	pub(crate) fn access(&mut self) -> Option<&mut Access> {
		match self {
			Self::WithoutSubject(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::ProofWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_)
			| Self::Released => None,
			Self::Scoped(a) => Some(a),
			Self::Inherited(a) => Some(a),
		}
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
		if matches!(self, Self::Released) {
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
