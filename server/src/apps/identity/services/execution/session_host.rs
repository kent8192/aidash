//! A retained Runner session must never retain the step transaction. Discovery,
//! calls and teardown run with that lease released and check the Run afresh.
use super::{Access, ToolBatchLease, WorkerAuthority};
use crate::{Error, Result, domain::Run, federation::Federation, store::Store};
use aidash_application::{ports::capabilities::pod_operations::PodContext, tenancy::TenancyScope};

pub(super) struct SessionHost {
	pub(super) store: Store,
	pub(super) run: Run,
	pub(super) tenancy: TenancyScope,
	pub(super) remote: Option<Federation>,
}

impl SessionHost {
	pub(super) async fn access<'o>(
		&self,
		outside: &'o mut aidash_application::OutsideTx,
	) -> Result<crate::database::native::Open<'o, Access>> {
		if let Some(remote) = &self.remote {
			crate::authorization::peer::admission::worker_lease(
				outside,
				remote,
				&self.run.metadata(),
			)
			.await?
			.map(|(access, _)| access)
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
		} else {
			super::required_access_for_run(outside, &self.store, &self.run.metadata(), true).await
		}
	}

	/// A retained session can outlive the worker that admitted the call.
	/// Teardown still has to work after a stop, so only live calls check this.
	pub(super) async fn require_session_worker(&self, access: &mut Access) -> Result<()> {
		use crate::apps::execution::models::Run as RunRecord;
		let tx = access.tx.native_mut();
		if let Some(worker) = self.run.lease_owner
			&& !RunRecord::hold_worker_lease(tx, self.run.id, worker).await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if RunRecord::committed_control(tx, self.run.id).await? != aidash_domain::RunControl::Active
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}

	pub(super) fn tenant(&self) -> Result<&str> {
		self.tenancy
			.tenant_name()
			.map(|name| name.as_str())
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
	}

	/// Keep the Run-before-Space lock order of the forked registration.
	/// Placement releases and refreshes this short lease. End it on either
	/// outcome before the caller can contact the Runner.
	pub(super) async fn session_pod(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<PodContext>> {
		use crate::apps::execution::repositories::operations::{pod_sessions, pods};
		pods::require_app_writable_storage(outside, &self.store, self.tenant()?, self.run.task_id)
			.await?;
		let mut fresh = self.access(outside).await?;
		if let Err(error) = WorkerAuthority::remember_agent(&mut fresh, &self.run.metadata()).await
		{
			return fresh.finish(Err(error)).await;
		}
		let authority = WorkerAuthority::new(
			self.store.clone(),
			self.run.metadata(),
			self.remote.clone(),
			ToolBatchLease::of_calls(fresh.detach()),
		);
		let mut rounds = super::OutsideRounds::default();
		let attempted = loop {
			let placed = rounds.take();
			let attempt = async {
				let mut access = authority.under_lease(outside).await?;
				let result = async {
					// `register_stdio` writes the Run, which comes before its
					// Scratch Space (ADR 0256).
					crate::apps::execution::models::RunInput::hold_run(
						&mut **access.tx,
						self.run.id,
					)
					.await?;
					let context = pods::context_under_lease(
						&self.store,
						&mut access,
						&self.run.metadata(),
						placed.as_ref(),
						pods::space_refused,
					)
					.await?;
					if let Some(context) = &context {
						pod_sessions::register_stdio(
							&mut access,
							self.run.id,
							context.scratch_space_id(),
						)
						.await?;
					}
					Ok(context)
				}
				.await;
				access.finish(result).await
			}
			.await;
			if let std::ops::ControlFlow::Break(attempted) = authority
				.settle_outside(outside, &mut rounds, &self.store, &self.run, None, attempt)
				.await
			{
				break attempted;
			}
		};
		authority.finish(attempted).await
	}
}
