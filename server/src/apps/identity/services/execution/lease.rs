//! The authority of a worker step, and the one lease a tool call keeps
//! (ADR 0010, ADR 0234).
//!
//! A step either thinks or calls tools. While it thinks it keeps no
//! transaction: every check and read opens a [`Phase`], which borrows the
//! task's [`OutsideTx`] until its transaction has ended. While it calls tools it
//! keeps a [`ToolBatchLease`] from its admission until the results are adopted,
//! so an Authority Change waits for the calls.
use super::{
	Access, Error, Federation, Result, RunMetadata, Store, SubjectIdentity,
	authority_gone_after_effect, catalog, memory_run_check, refresh_access_for_run,
};
use crate::apps::identity::services::access::Posture;
use crate::database::native::{Opening, ended, with_disposal_fence};
use aidash_application::{OutsideTx, task_group::LeaseUse, tenancy::TenancyScope};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::{
	ops::{Deref, DerefMut},
	sync::Arc,
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Whom a step acts for, without a transaction. It names the Tenant, subject,
/// Node and context, and opens the next phase; it authorizes nothing by itself.
#[derive(Clone)]
pub(crate) struct AuthorityMeta {
	pub(crate) identity: SubjectIdentity,
	pub(crate) subjects: Vec<String>,
	pub(crate) context: Value,
	pub(crate) node_id: String,
	pub(crate) node: Option<aidash_domain::nodes::NodeName>,
	pub(crate) home_corpus_digest: Option<String>,
	home_tool_request: Option<aidash_domain::federation::tool_lists::FederationToolRequest>,
	posture: Posture,
}

impl AuthorityMeta {
	pub(crate) fn from_access(access: &Access) -> Self {
		Self {
			identity: access.identity.clone(),
			subjects: access.subjects.clone(),
			context: access.context.clone(),
			node_id: access.node_id.clone(),
			node: access.node.clone(),
			home_corpus_digest: access.home_corpus_digest.clone(),
			home_tool_request: access.home_tool_request.clone(),
			posture: access.posture(),
		}
	}

	pub(crate) fn tenancy(&self) -> Result<TenancyScope> {
		self.identity.tenancy()
	}

	/// Let `fresh` act on the same Node, by its name and its address.
	pub(crate) fn restore_node(&self, fresh: &mut Access) {
		if let Some(node) = &self.node {
			fresh.set_node(node.clone());
		}
	}

	/// What the Home last told this Node about the Run. A phase does not ask the
	/// Home again.
	fn restore_home(&self, access: &mut Access) {
		access
			.home_corpus_digest
			.clone_from(&self.home_corpus_digest);
		access.home_tool_request.clone_from(&self.home_tool_request);
	}
}

/// The authority lease of a step's tool calls: one transaction that keeps the
/// policy, credential and grant locks from the step's admission until its
/// results are adopted (ADR 0010). It is empty while the step does no calls, and
/// while a call waits outside every transaction.
///
/// Children of the step work under it. Nothing ends it before their last
/// transaction has physically ended (ADR 0234).
pub(crate) struct ToolBatchLease {
	held: Option<Access>,
	meta: AuthorityMeta,
	shared_meta: Arc<std::sync::RwLock<AuthorityMeta>>,
	uses: LeaseUse,
	/// Whose the lease's transaction is, whichever child takes it again.
	owner: crate::database::provider_io::LeaseOwner,
	/// Whether the step is there to call tools. Only then does a resumed
	/// authority stay held.
	calls: bool,
	/// Optional session-level in-flight advisory hold carried across the brief
	/// release/visibility-recheck handoff after a Runner or web effect so an
	/// Authority Change cannot land before the step retakes the lease (ADR 0010).
	in_flight: Option<crate::database::authority_change::InFlightHoldGuard>,
}

impl ToolBatchLease {
	/// The lease of a step that calls tools, taken at its admission.
	pub(crate) fn of_calls(access: Access) -> Self {
		let meta = AuthorityMeta::from_access(&access);
		Self {
			shared_meta: Arc::new(std::sync::RwLock::new(meta.clone())),
			meta,
			held: Some(access),
			uses: Default::default(),
			owner: crate::database::provider_io::LeaseOwner::current(),
			calls: true,
			in_flight: None,
		}
	}

	/// No lease: the step works in phases.
	pub(crate) fn none(meta: AuthorityMeta) -> Self {
		Self {
			shared_meta: Arc::new(std::sync::RwLock::new(meta.clone())),
			held: None,
			meta,
			uses: Default::default(),
			owner: crate::database::provider_io::LeaseOwner::current(),
			calls: false,
			in_flight: None,
		}
	}

	pub(super) fn shared_meta(&self) -> Arc<std::sync::RwLock<AuthorityMeta>> {
		self.shared_meta.clone()
	}

	pub(crate) fn is_held(&self) -> bool {
		self.held.is_some()
	}

	pub(crate) fn access(&self) -> Result<&Access> {
		self.held.as_ref().ok_or_else(not_held)
	}

	pub(crate) fn access_mut(&mut self) -> Result<&mut Access> {
		self.held.as_mut().ok_or_else(not_held)
	}

	/// End a resume: a step that calls tools goes on holding what it took, any
	/// other step ends it here.
	pub(super) async fn resumed(&mut self) -> Result<()> {
		if !self.calls {
			self.release().await?;
		}
		Ok(())
	}

	pub(super) fn uses(&self) -> &LeaseUse {
		&self.uses
	}

	pub(crate) fn meta(&self) -> AuthorityMeta {
		match &self.held {
			Some(access) => AuthorityMeta::from_access(access),
			None => self.meta.clone(),
		}
	}

	pub(crate) fn identity(&self) -> &SubjectIdentity {
		match &self.held {
			Some(access) => &access.identity,
			None => &self.meta.identity,
		}
	}

	pub(crate) fn install(&mut self, access: Access) {
		debug_assert!(
			self.held.is_none(),
			"end the previous transaction before taking the lease again"
		);
		self.meta = AuthorityMeta::from_access(&access);
		*self
			.shared_meta
			.write()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = self.meta.clone();
		self.held = Some(access);
	}

	/// Every end of the lease passes here. A child that was joined can still be
	/// rolling back, and its rows must not outlive the locks that justify them.
	pub(in crate::apps::identity) async fn take(&mut self) -> Option<Access> {
		if self.held.is_some() {
			self.uses.ended().await;
		}
		let access = self.held.take()?;
		self.meta = AuthorityMeta::from_access(&access);
		*self
			.shared_meta
			.write()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = self.meta.clone();
		Some(access)
	}

	/// End the lease's transaction; whether it was held.
	pub(crate) async fn release(&mut self) -> Result<bool> {
		match self.take().await {
			Some(access) => {
				access.finish(Ok(())).await?;
				Ok(true)
			}
			None => Ok(false),
		}
	}

	/// Park a session in-flight advisory hold on the step's lease until the
	/// harness retakes the lease after checking visibility.
	pub(crate) async fn park_in_flight(
		&mut self,
		hold: crate::database::authority_change::InFlightHoldGuard,
	) {
		if let Some(previous) = self.in_flight.replace(hold) {
			previous.release().await;
		}
	}

	/// Release any parked session in-flight advisory hold.
	pub(crate) async fn release_in_flight(&mut self) {
		if let Some(hold) = self.in_flight.take() {
			hold.release().await;
		}
	}

	/// End a lease that failed with `cause`, writing nothing of it.
	pub(in crate::apps::identity) async fn discard(&mut self, cause: Error) -> Error {
		let error = match self.take().await {
			Some(access) => access.discard_failed_execution_refresh(cause).await,
			None => cause,
		};
		self.release_in_flight().await;
		error
	}

	/// End the lease with the outcome of what it was held for.
	pub(crate) async fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
		let result = match self.take().await {
			Some(access) => access.finish(result).await,
			None => result,
		};
		self.release_in_flight().await;
		result
	}
}

/// The authority of one Run's step. Clones share its lease.
#[derive(Clone)]
pub(crate) struct WorkerAuthority {
	lease: Arc<RwLock<ToolBatchLease>>,
	shared_meta: Arc<std::sync::RwLock<AuthorityMeta>>,
	store: Store,
	run: Arc<RunMetadata>,
	/// Set for a Run that executes here for another Home.
	remote: Option<Federation>,
}

impl WorkerAuthority {
	pub(crate) fn new(
		store: Store,
		run: RunMetadata,
		remote: Option<Federation>,
		lease: ToolBatchLease,
	) -> Self {
		let shared_meta = lease.shared_meta();
		Self {
			lease: Arc::new(RwLock::new(lease)),
			shared_meta,
			store,
			run: Arc::new(run),
			remote,
		}
	}

	/// The authority of a local Run that is not the step's own. It holds no lease.
	pub(crate) async fn of_run(
		outside: &mut OutsideTx,
		store: &Store,
		run: &RunMetadata,
	) -> Result<Self> {
		let meta = super::with_run_access_boxed(outside, store, run, |access, _| {
			let meta = AuthorityMeta::from_access(access);
			Box::pin(async move { Ok(meta) })
		})
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		))?;
		Ok(Self::new(
			store.clone(),
			run.clone(),
			None,
			ToolBatchLease::none(meta),
		))
	}

	/// The same authority with a lease of its own, which starts empty. `calls`
	/// says whether it stays held once resumed.
	pub(super) async fn apart(&self, calls: bool) -> Self {
		let mut lease = ToolBatchLease::none(self.meta().await);
		lease.calls = calls;
		let shared_meta = lease.shared_meta();
		Self {
			lease: Arc::new(RwLock::new(lease)),
			shared_meta,
			store: self.store.clone(),
			run: self.run.clone(),
			remote: self.remote.clone(),
		}
	}

	/// Like [`Self::apart`] with `calls = false`, without awaiting the lease lock:
	/// for process-cached session hosts (`StdioHost`, `browser::Host`) that outlive
	/// one step and must never retain the step's `Arc<RwLock<ToolBatchLease>>`.
	pub(crate) fn detached(&self) -> Self {
		let meta = self
			.shared_meta
			.read()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone();
		Self::new(
			self.store.clone(),
			(*self.run).clone(),
			self.remote.clone(),
			ToolBatchLease::none(meta),
		)
	}

	pub(crate) fn remote(&self) -> Option<&Federation> {
		self.remote.as_ref()
	}

	pub(crate) async fn meta(&self) -> AuthorityMeta {
		self.lease.read().await.meta()
	}

	/// The scope of every transaction this authority's Run opens.
	pub(crate) async fn tenancy(&self) -> Result<TenancyScope> {
		self.lease.read().await.identity().tenancy()
	}

	#[cfg(test)]
	pub(in crate::apps::identity) async fn is_held(&self) -> bool {
		self.lease.read().await.is_held()
	}

	/// Lend the lease to children that work under it. The lease itself is what a
	/// child keeps alive, so a cancelled step does not end it while a child's
	/// transaction is still rolling back.
	pub(crate) async fn lend(&self) -> aidash_application::task_group::LentLease {
		use aidash_application::task_group::{LentLease, SharedLease};
		let lease = self.lease.read().await;
		LentLease::new(
			SharedLease::new(lease.uses().clone(), self.lease.clone()),
			lease
				.is_held()
				.then(crate::database::provider_io::lend_lease),
		)
	}

	/// Work with the authority itself. A call that holds the lease works on it,
	/// exclusively. Otherwise the phase opens a transaction of its own and checks
	/// the Run's grant, sign-in and Thread again; it is gone when the phase ends.
	pub(crate) fn phase<'o>(&self, outside: &'o mut OutsideTx) -> BoxFuture<'o, Result<Phase<'o>>> {
		let authority = self.clone();
		Box::pin(async move {
			let lease = authority.lease.clone().write_owned().await;
			if lease.is_held() {
				return Ok(Phase {
					outside,
					work: Some(Work::OnLease(lease)),
				});
			}
			let meta = lease.meta.clone();
			drop(lease);
			authority.own_phase(outside, meta).await
		})
	}

	/// Work beside the other calls of a batch: under the lease in a transaction
	/// that commits by itself. Without a held lease this is [`Self::phase`].
	pub(crate) fn under_lease<'o>(
		&self,
		outside: &'o mut OutsideTx,
	) -> BoxFuture<'o, Result<Phase<'o>>> {
		let authority = self.clone();
		Box::pin(async move {
			let lease = authority.lease.clone().read_owned().await;
			if let Some(held) = lease.held.as_ref() {
				let access = Access::under_lease(held).await?;
				return Ok(Phase {
					outside,
					work: Some(Work::Under {
						access: Box::new(access),
						_lease: lease,
					}),
				});
			}
			let meta = lease.meta.clone();
			drop(lease);
			authority.own_phase(outside, meta).await
		})
	}

	async fn own_phase<'o>(
		&self,
		outside: &'o mut OutsideTx,
		meta: AuthorityMeta,
	) -> Result<Phase<'o>> {
		let authority = self.clone();
		let open = move |opening: Opening| -> BoxFuture<'static, _> {
			Box::pin(async move { ended(authority.open(&opening, &meta).await) })
		};
		// Until the phase ends, dropping it stops the task ([`Phase`]).
		let access = with_disposal_fence(outside, PHASE, open).await?;
		Ok(Phase {
			outside,
			work: Some(Work::Own(Box::new(access))),
		})
	}

	/// A transaction that proves this Run's authority again. For a Run of another
	/// Home it checks what this Node holds of it: the mapping, the admission and
	/// the chain's right to read the Home's Thread (ADR 0255 §4). The Home is
	/// asked only where the lease is taken again.
	fn open<'a>(
		&'a self,
		opening: &'a Opening,
		meta: &'a AuthorityMeta,
	) -> BoxFuture<'a, Result<Access>> {
		Box::pin(async move {
			if self.remote.is_none() {
				// The refresh takes every lock and rechecks the sign-in, once.
				let mut access =
					Access::open_unproven(opening, &self.store, &meta.identity).await?;
				access.conductor_requests = self.store.conductor_requests.clone();
				meta.restore_node(&mut access);
				return match refresh_access_for_run(&mut access, &self.store, &self.run).await {
					Ok(()) => Ok(access),
					Err(error) => Err(access.discard_failed_execution_refresh(error).await),
				};
			}
			let mut access = Access::open(opening, &self.store, &meta.identity).await?;
			access.conductor_requests = self.store.conductor_requests.clone();
			let held = async {
				meta.restore_node(&mut access);
				access.resume_posture(&meta.posture).await?;
				access.subjects.clone_from(&meta.subjects);
				crate::apps::identity::repositories::peer_admission::hold_admitted(
					&mut access,
					&self.run,
				)
				.await?;
				// The check describes the Task alone; a Conductor's context also
				// names the Card it received.
				access.context.clone_from(&meta.context);
				meta.restore_home(&mut access);
				Ok(())
			}
			.await;
			match held {
				Ok(()) => Ok(access),
				Err(error) => Err(access.abandon(error).await),
			}
		})
	}

	/// The lease for work that gives it up while it waits and takes it back. A
	/// caller that found no lease held gets one for this work only.
	pub(crate) async fn call(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<CallLease> {
		let mut lease = self.lease.clone().write_owned().await;
		let opened = !lease.is_held();
		if opened {
			crate::database::authority_change::enter(&self.store.pool, &lease.identity().tenant)
				.await;
			self.retake(outside, &mut lease).await?;
		}
		let mut call = CallLease { lease, opened };
		if opened {
			let remembered = Self::remember_agent(call.access_mut()?, &self.run).await;
			if let Err(error) = remembered {
				return call.end(Err(error)).await;
			}
		}
		Ok(call)
	}

	/// Like [`Self::call`], skipping the Authority Change entrance wait because
	/// the caller holds an in-flight lock that any waiting Authority Change is
	/// already serialized behind (ADR 0010, ADR 0121).
	pub(crate) async fn call_in_flight(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<CallLease> {
		let mut lease = self.lease.clone().write_owned().await;
		let opened = !lease.is_held();
		if opened {
			self.retake(outside, &mut lease).await?;
		}
		let mut call = CallLease { lease, opened };
		if opened {
			let remembered = Self::remember_agent(call.access_mut()?, &self.run).await;
			if let Err(error) = remembered {
				return call.end(Err(error)).await;
			}
		}
		Ok(call)
	}

	/// Take the step's authority again, or hold it for a short adoption window
	/// (such as semantic proof -> ModelCompleted save or completion authority ->
	/// Home::complete) without relying on `calls == true`.
	pub(crate) async fn hold_for_adoption(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<CallLease> {
		let mut lease = self.lease.clone().write_owned().await;
		let opened = !lease.is_held();
		if opened {
			crate::database::authority_change::enter(&self.store.pool, &lease.identity().tenant)
				.await;
			self.retake(outside, &mut lease).await?;
		}
		Ok(CallLease { lease, opened })
	}

	/// Acquire the Tenant's shared in-flight advisory lock for an admitted
	/// external call or Runner write before releasing the transaction lease.
	/// Returns `Ok(None)` when an Authority Change is already raised (ADR 0121).
	pub(crate) async fn begin_in_flight_call(
		&self,
	) -> Result<Option<crate::database::authority_change::InFlightHoldGuard>> {
		let tenant = self.meta().await.identity.tenant;
		self.store
			.pool
			.in_flight()
			.try_acquire_authority(&tenant)
			.await
	}

	/// Children under a lease may use only definitions the lease itself read. The
	/// Run's own Agent is always one.
	pub(super) async fn remember_agent(access: &mut Access, run: &RunMetadata) -> Result<()> {
		catalog::entry(
			access,
			&aidash_domain::registry::EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			"agent.execute",
		)
		.await
		.map(drop)
	}

	/// Let the transactions a call opens under the held lease use the Run's own
	/// Agent. A lease that was taken again has read nothing yet. A refusal is left
	/// to the call, because not every tool needs the Agent.
	pub(super) async fn lend_own_agent(&self) -> Result<()> {
		let mut lease = self.lease.write().await;
		let Some(access) = lease.held.as_mut() else {
			return Ok(());
		};
		match Self::remember_agent(access, &self.run).await {
			Err(Error::ForbiddenBecause(_)) => Ok(()),
			remembered => remembered,
		}
	}

	/// Take the lease again, or refresh one that is held: the Run's current grant
	/// for a local Run, a fresh description from its Home for any other.
	pub(in crate::apps::identity) async fn retake(
		&self,
		outside: &mut aidash_application::OutsideTx,
		lease: &mut ToolBatchLease,
	) -> Result<()> {
		if let Some(remote) = &self.remote {
			lease.release().await?;
			let (fresh, _) = lease
				.owner
				.open(
					crate::apps::identity::services::peer::admission::worker_lease(
						outside, remote, &self.run,
					),
				)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			lease.install(fresh.detach());
			return Ok(());
		}
		if !lease.is_held() {
			// The refresh below takes every lock and rechecks the sign-in, once.
			let mut fresh = lease
				.owner
				.open(crate::database::native::Open::with(
					outside,
					async |opening| {
						Access::open_unproven(&opening, &self.store, lease.identity()).await
					},
				))
				.await?;
			lease.meta.restore_node(&mut fresh);
			lease.install(fresh.detach());
		}
		let access = lease.held.as_mut().ok_or_else(not_held)?;
		match refresh_access_for_run(access, &self.store, &self.run).await {
			Ok(()) => Ok(()),
			Err(error) => Err(lease.discard(error).await),
		}
	}

	/// Ask the Home of a remote Run for its current description. Nothing for a
	/// local Run, whose every phase checks its grant.
	pub(crate) async fn refresh_remote(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		if self.remote.is_none() {
			return Ok(());
		}
		let mut lease = self.lease.write().await;
		self.retake(outside, &mut lease).await?;
		lease.resumed().await
	}

	/// The lease itself, exclusively, for a resume that installs what it took and
	/// ends with [`ToolBatchLease::resumed`].
	pub(in crate::apps::identity) async fn exclusive(
		&self,
	) -> OwnedRwLockWriteGuard<ToolBatchLease> {
		self.lease.clone().write_owned().await
	}

	/// End the authority with the outcome of its step.
	pub(super) async fn finish<T>(self, result: Result<T>) -> Result<T> {
		// A child that is still rolling back also holds the lease.
		let uses = self.lease.read().await.uses.clone();
		uses.ended().await;
		let mut lease = Arc::try_unwrap(self.lease)
			.map_err(|_| Error::Conflict("execution boundary still in use".into()))?
			.into_inner();
		lease.finish(result).await
	}

	/// End the step's lease before work that holds no transaction; whether it was
	/// held, for [`Self::rejoin`].
	pub(crate) async fn release(&self) -> Result<bool> {
		self.lease.write().await.release().await
	}

	/// Take the step's lease again, or refresh one that is held.
	pub(in crate::apps::identity) async fn take_back(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		let mut lease = self.lease.write().await;
		self.retake(outside, &mut lease).await
	}

	/// Take back the lease [`Self::release`] ended, after work that had effects.
	pub(in crate::apps::identity) async fn rejoin(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		let rejoined = async {
			self.take_back(outside).await?;
			self.lend_own_agent().await
		};
		rejoined.await.map_err(authority_gone_after_effect)
	}

	/// End the part of a call that ran with the lease given up: `held` is what
	/// [`Self::release`] answered. The authority is proven again on every path,
	/// and a caller that held no lease goes on without one.
	pub(in crate::apps::identity) async fn restored<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		held: bool,
		result: Result<T>,
	) -> Result<T> {
		let mut lease = self.lease.write().await;
		let result = self.restore(outside, &mut lease, result).await;
		if held {
			result
		} else {
			lease.finish(result).await
		}
	}

	pub(crate) async fn independent_page_origins(
		&self,
		f: &Federation,
		run: &crate::domain::Run,
	) -> Result<Option<Vec<(aidash_domain::media::MediaSourceRef, u32)>>> {
		let mut slot = self.lease.write().await;
		super::conductor::work_queues::judge::independent_page_origins(slot.access_mut()?, f, run)
			.await
	}

	/// Run `work`, which may call a model or embedding provider, with no
	/// transaction of this step open (ADR 0224). A call that held the lease holds
	/// it again afterwards. `work` does not run if the lease cannot be ended.
	pub(crate) async fn outside_transaction<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> T,
	) -> Result<T> {
		let held = self.release().await.map_err(authority_gone_after_effect)?;
		let output = work(&mut *outside).await;
		if held {
			self.rejoin(outside).await?;
		}
		Ok(output)
	}

	/// Take back the lease a tool ended, on every path: an early refusal of the
	/// tool's own authority can reach the model as a Rejected Call, and the Run
	/// then goes on with this lease. If it cannot be taken back the Run's
	/// authority is gone and it pauses, whatever `result` says. Memory reads also
	/// ask whether the Run is still valid.
	pub(in crate::apps::identity) async fn restore<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		lease: &mut ToolBatchLease,
		result: Result<T>,
	) -> Result<T> {
		self.retake(outside, lease)
			.await
			.map_err(authority_gone_after_effect)?;
		let access = lease.access_mut().map_err(authority_gone_after_effect)?;
		memory_run_check(access, &self.run)
			.await
			.map_err(authority_gone_after_effect)?;
		result
	}
}

fn not_held() -> Error {
	Error::Conflict("execution authority lease is not held".into())
}

/// The name a loan reports when a phase could not confirm its end.
const PHASE: &str = "worker step phase";

/// One short transaction of a step. It borrows the task's token, so nothing on
/// this task can reach a provider or open another transaction before it ends.
/// [`Phase::finish`] ends it; dropping it rolls it back and stops the task from
/// going on, as cancelling a scope does.
#[must_use = "a phase ends with `finish`"]
pub(crate) struct Phase<'o> {
	outside: &'o mut OutsideTx,
	work: Option<Work>,
}

enum Work {
	OnLease(OwnedRwLockWriteGuard<ToolBatchLease>),
	Under {
		// Before the guard: its transaction ends first.
		access: Box<Access>,
		_lease: OwnedRwLockReadGuard<ToolBatchLease>,
	},
	Own(Box<Access>),
}

impl Work {
	fn access(&self) -> &Access {
		match self {
			Self::OnLease(lease) => lease.held.as_ref().expect("a phase holds its lease"),
			Self::Under { access, .. } | Self::Own(access) => access,
		}
	}

	fn access_mut(&mut self) -> &mut Access {
		match self {
			Self::OnLease(lease) => lease.held.as_mut().expect("a phase holds its lease"),
			Self::Under { access, .. } | Self::Own(access) => access,
		}
	}
}

impl Deref for Phase<'_> {
	type Target = Access;
	fn deref(&self) -> &Access {
		self.work.as_ref().expect("a phase in use").access()
	}
}

impl DerefMut for Phase<'_> {
	fn deref_mut(&mut self) -> &mut Access {
		self.work.as_mut().expect("a phase in use").access_mut()
	}
}

impl Phase<'_> {
	/// End the phase with the outcome of its work: commit what succeeded, roll
	/// back what failed and keep its recorded refusals. On a held lease nothing
	/// ends here; the lease goes on to the end of the calls.
	pub(crate) async fn finish<T>(mut self, result: Result<T>) -> Result<T> {
		match self.work.take().expect("a phase ends once") {
			Work::OnLease(_) => result,
			Work::Under { access, _lease } => access.finish(result).await,
			Work::Own(access) => {
				// Keep the poison guard armed through commit/rollback and any
				// independent refusal audit so dropping this future mid-settle
				// poisons the token, matching `Access::scoped_boxed`.
				let mut guard = PoisonOnDrop {
					outside: self.outside,
					armed: true,
				};
				let (settled, disposed) = access.settle(result).await;
				if disposed {
					guard.armed = false;
				}
				drop(guard);
				let (value, starts) = settled?;
				if let Some(starts) = starts {
					starts.after_commit(self.outside).await;
				}
				Ok(value.expect("a phase that succeeded has a value"))
			}
		}
	}
}

struct PoisonOnDrop<'a> {
	outside: &'a mut OutsideTx,
	armed: bool,
}

impl Drop for PoisonOnDrop<'_> {
	fn drop(&mut self) {
		if self.armed {
			self.outside.poison(PHASE);
		}
	}
}

impl Drop for Phase<'_> {
	fn drop(&mut self) {
		if matches!(self.work, Some(Work::Own(_))) {
			self.outside.poison(PHASE);
		}
	}
}

/// The lease of a running call, held exclusively by work that gives it up while
/// it waits. [`CallLease::end`] ends one that was taken for this work only.
#[must_use = "a call's lease ends with `end`"]
pub(crate) struct CallLease {
	lease: OwnedRwLockWriteGuard<ToolBatchLease>,
	opened: bool,
}

impl CallLease {
	/// Whether this call found no lease and took one for itself.
	pub(crate) fn opened(&self) -> bool {
		self.opened
	}

	/// Leave the lease held for the step, which held one before this call.
	pub(crate) fn keep(&mut self) {
		self.opened = false;
	}

	pub(crate) async fn end<T>(mut self, result: Result<T>) -> Result<T> {
		if self.opened {
			self.lease.finish(result).await
		} else {
			result
		}
	}
}

impl Deref for CallLease {
	type Target = ToolBatchLease;
	fn deref(&self) -> &ToolBatchLease {
		&self.lease
	}
}

impl DerefMut for CallLease {
	fn deref_mut(&mut self) -> &mut ToolBatchLease {
		&mut self.lease
	}
}

impl Drop for CallLease {
	fn drop(&mut self) {
		if self.opened {
			drop(self.lease.held.take());
		}
	}
}
