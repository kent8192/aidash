//! PostgreSQL authority scope shared by entry, retrieval, and indexing ports.
use crate::apps::knowledge::{
	serializers::service::SavedAuthority,
	services::core::{Entry, Source},
};
use crate::authorization::{
	access::Access,
	identity::{Actor, HttpSession, SubjectIdentity},
};
use crate::{Error, Result, store::Store};
use aidash_application::{
	OutsideTx,
	outside_tx::Within,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::marker::PhantomData;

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
}
impl Lease<'_> {
	/// Run `work` as `actor`. A Subject works in its own Tenant; a Deployment
	/// Administrator has no knowledge authority.
	pub(crate) async fn scoped<T>(
		outside: &mut OutsideTx,
		store: &Store,
		actor: &Actor,
		_thread: Uuid,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		match actor {
			// Knowledge is Tenant content: a Deployment Administrator has none (#484).
			Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
			Actor::Subject(identity) => {
				Access::scoped(outside, store, identity, async |access| {
					let mut lease = Lease::Inherited(access);
					work(&mut lease).await
				})
				.await
			}
		}
	}
	/// [`Self::scoped`] with a boxed `Send` future for higher-ranked trait callers.
	pub(crate) fn scoped_boxed<'o, T: Send + 'o>(
		outside: &'o mut OutsideTx,
		store: &'o Store,
		actor: &'o Actor,
		_thread: Uuid,
		work: impl for<'l, 'a> FnOnce(&'l mut Lease<'a>, Within<'a, 'o>) -> BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		Box::pin(async move {
			match actor {
				Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				)),
				Actor::Subject(identity) => {
					Access::scoped_boxed_mode(
						outside,
						store,
						identity,
						false,
						move |access, _within| {
							Box::pin(async move {
								let mut lease = Lease::Inherited(access);
								work(&mut lease, PhantomData).await
							})
						},
					)
					.await
				}
			}
		})
	}
	/// Run work in `scope` without a Subject's authority, such as a worker's
	/// work for its Run.
	pub(crate) async fn scoped_within<T>(
		outside: &mut OutsideTx,
		store: &Store,
		scope: &TenancyScope,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		store
			.pool
			.scoped_with(outside, scope, async |tx| {
				let mut lease = Lease::BorrowedWithoutSubject(tx);
				work(&mut lease).await
			})
			.await
	}
	/// [`Self::scoped_within`] with a boxed `Send` future.
	pub(crate) fn scoped_boxed_within<'o, T: Send + 'o>(
		outside: &'o mut OutsideTx,
		store: &'o Store,
		scope: &TenancyScope,
		work: impl for<'l, 'a> FnOnce(&'l mut Lease<'a>, Within<'a, 'o>) -> BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		store.pool.scoped_boxed(outside, scope, move |tx, _within| {
			Box::pin(async move {
				let mut lease = Lease::BorrowedWithoutSubject(tx);
				work(&mut lease, PhantomData).await
			})
		})
	}
	/// Run system work that reaches every Tenant's knowledge for `reason`.
	pub(crate) async fn scoped_deployment<T>(
		outside: &mut OutsideTx,
		store: &Store,
		reason: DeploymentScopeReason,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Self::scoped_within(outside, store, &TenancyScope::Deployment(reason), work).await
	}
	/// [`Self::scoped_deployment`] with a boxed `Send` future.
	pub(crate) fn scoped_boxed_deployment<'o, T: Send + 'o>(
		outside: &'o mut OutsideTx,
		store: &'o Store,
		reason: DeploymentScopeReason,
		work: impl for<'l, 'a> FnOnce(&'l mut Lease<'a>, Within<'a, 'o>) -> BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		Self::scoped_boxed_within(outside, store, &TenancyScope::Deployment(reason), work)
	}
	/// Run `work` under the authority saved with work on `thread`.
	pub(crate) async fn scoped_restore<T>(
		outside: &mut OutsideTx,
		store: &Store,
		authority: Value,
		thread: Uuid,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Self::scoped_resume(outside, store, authority, None, thread, false, work).await
	}
	pub(crate) async fn scoped_restore_proof<T>(
		outside: &mut OutsideTx,
		store: &Store,
		authority: Value,
		thread: Uuid,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		Self::scoped_resume(outside, store, authority, None, thread, true, work).await
	}
	/// Run `work` under `authority` as the caller that signed in with `session`.
	/// A sign-in that ended since then refuses to open. Durable work has no
	/// session: it outlives the sign-in that started it.
	pub(crate) async fn scoped_resume<T>(
		outside: &mut OutsideTx,
		store: &Store,
		authority: Value,
		session: Option<HttpSession>,
		thread: Uuid,
		proof: bool,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		let authority: SavedAuthority = serde_json::from_value(authority)?;
		match authority.credential {
			None if authority.subject == WITHOUT_SUBJECT
				&& authority.tenant.is_empty()
				&& authority.subjects.is_empty() =>
			{
				let scope = store.thread_tenancy(thread).await?;
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let mut lease = if proof {
							Lease::BorrowedProofWithoutSubject(tx)
						} else {
							Lease::BorrowedWithoutSubject(tx)
						};
						work(&mut lease).await
					})
					.await
			}
			Some(credential_id) => {
				let identity = SubjectIdentity {
					http_session: session,
					credential_id,
					tenant: authority.tenant,
					subject: authority.subject,
				};
				let subjects = authority.subjects;
				if proof {
					Access::scoped_proof(outside, store, &identity, async |access| {
						if subjects.is_empty() || !subjects.contains(&access.identity.subject) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						access.subjects = subjects;
						access.worker();
						let mut lease = Lease::Inherited(access);
						work(&mut lease).await
					})
					.await
				} else {
					Access::scoped(outside, store, &identity, async |access| {
						if subjects.is_empty() || !subjects.contains(&access.identity.subject) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						access.subjects = subjects;
						access.worker();
						let mut lease = Lease::Inherited(access);
						work(&mut lease).await
					})
					.await
				}
			}
			_ => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			)),
		}
	}
	/// Boxed `Send` counterpart of [`Self::scoped_restore`].
	pub(crate) fn scoped_restore_boxed<'o, T: Send + 'o>(
		outside: &'o mut OutsideTx,
		store: &'o Store,
		authority: Value,
		thread: Uuid,
		proof: bool,
		work: impl for<'l, 'a> FnOnce(&'l mut Lease<'a>, Within<'a, 'o>) -> BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		Self::scoped_resume_boxed(outside, store, authority, None, thread, proof, work)
	}
	/// Boxed `Send` counterpart of [`Self::scoped_resume`].
	pub(crate) fn scoped_resume_boxed<'o, T: Send + 'o>(
		outside: &'o mut OutsideTx,
		store: &'o Store,
		authority: Value,
		session: Option<HttpSession>,
		thread: Uuid,
		proof: bool,
		work: impl for<'l, 'a> FnOnce(&'l mut Lease<'a>, Within<'a, 'o>) -> BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> BoxFuture<'o, Result<T>> {
		Box::pin(async move {
			let authority: SavedAuthority = serde_json::from_value(authority)?;
			match authority.credential {
				None if authority.subject == WITHOUT_SUBJECT
					&& authority.tenant.is_empty()
					&& authority.subjects.is_empty() =>
				{
					let scope = store.thread_tenancy(thread).await?;
					store
						.pool
						.scoped_boxed(outside, &scope, move |tx, _within| {
							Box::pin(async move {
								let mut lease = if proof {
									Lease::BorrowedProofWithoutSubject(tx)
								} else {
									Lease::BorrowedWithoutSubject(tx)
								};
								work(&mut lease, PhantomData).await
							})
						})
						.await
				}
				Some(credential_id) => {
					let identity = SubjectIdentity {
						http_session: session,
						credential_id,
						tenant: authority.tenant,
						subject: authority.subject,
					};
					let subjects = authority.subjects;
					Access::scoped_boxed_mode(
						outside,
						store,
						&identity,
						proof,
						move |access, _within| {
							Box::pin(async move {
								if subjects.is_empty()
									|| !subjects.contains(&access.identity.subject)
								{
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::WrongScope,
									));
								}
								access.subjects = subjects;
								access.worker();
								let mut lease = Lease::Inherited(access);
								work(&mut lease, PhantomData).await
							})
						},
					)
					.await
				}
				_ => Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				)),
			}
		})
	}
	pub(crate) fn tx(&mut self) -> &mut crate::database::native::Transaction {
		match self {
			Self::WithoutSubject(tx) | Self::ProofWithoutSubject(tx) => tx,
			Self::BorrowedWithoutSubject(tx) | Self::BorrowedProofWithoutSubject(tx) => tx,
			Self::Scoped(a) => &mut a.tx,
			Self::Inherited(a) => &mut a.tx,
		}
	}
	pub(crate) fn access(&mut self) -> Option<&mut Access> {
		match self {
			Self::WithoutSubject(_)
			| Self::BorrowedWithoutSubject(_)
			| Self::ProofWithoutSubject(_)
			| Self::BorrowedProofWithoutSubject(_) => None,
			Self::Scoped(a) => Some(a),
			Self::Inherited(a) => Some(a),
		}
	}

	/// The subject that [`Self::saved`] records for this authority.
	pub(crate) fn principal(&mut self) -> String {
		match self.access() {
			None => WITHOUT_SUBJECT.into(),
			Some(access) => access.identity.subject.clone(),
		}
	}

	/// The Access of a person's or a peer's request. Work of the server itself has none, and
	/// what needs one is refused to it.
	pub(crate) fn require_access(&mut self) -> Result<&mut Access> {
		self.access().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))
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
			Self::WithoutSubject(_) | Self::BorrowedWithoutSubject(_) => false,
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
			| Self::BorrowedProofWithoutSubject(_) => result,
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
