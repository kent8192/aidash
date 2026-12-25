//! The shared worker entry adapter owns exactly the existing native Access lease.
use crate::{
	apps::identity::services::{
		access::Access,
		execution::{access_for_run, authorize_guard},
		peer,
	},
	domain::{Run, RunMetadata},
	federation::Federation,
	registry::AgentConfig,
};
use aidash_application::{Result, ports::authorization::worker_entry::WorkerEntryRepository};
use async_trait::async_trait;
pub(crate) struct Entries<'a> {
	pub(crate) federation: &'a Federation,
}
#[async_trait]
impl WorkerEntryRepository<Access> for Entries<'_> {
	async fn receiver_lease(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<Option<(Access, AgentConfig)>> {
		Ok(peer::admission::worker_lease(outside, self.federation, run)
			.await?
			.map(|(access, agent)| (access.detach(), agent)))
	}
	async fn local_lease(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
		durable_audit: bool,
	) -> Result<Option<Access>> {
		Ok(
			access_for_run(outside, &self.federation.store, run, durable_audit)
				.await?
				.map(crate::database::native::Open::detach),
		)
	}
	async fn authorize(
		&self,
		scope: &mut Access,
		run: &RunMetadata,
		read_context: bool,
	) -> Result<aidash_application::authorization::execution::guard::AuthorizedRunTarget> {
		authorize_guard(self.federation, run, scope, read_context)
			.await
			.map_err(Into::into)
	}
	async fn scratch_space(&self, scope: &mut Access, run: &Run) -> Result<uuid::Uuid> {
		resolve_scratch_space(self.federation, scope, run).await
	}
	async fn initialize(&self, scope: &Access, run: &Run, agent: &AgentConfig) -> Result<()> {
		let mut initialization = Access::under_lease(scope).await?;
		let result = crate::capabilities::sessions::initialize(
			&self.federation.store,
			&mut initialization,
			run,
			agent,
		)
		.await;
		initialization.finish(result).await.map_err(Into::into)
	}
	async fn initialize_external(
		&self,
		scope: &Access,
		run: &Run,
		seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
	) -> Result<()> {
		let mut initialization = Access::under_lease(scope).await?;
		let result: crate::Result<()> = async {
			// `authorize` just checked this Task with the lease that is still open. The authority
			// here reaches only the Run's own Thread, so checking what the Task's creators read
			// once more would refuse a Task whose creator works for a Run of another Thread.
			let task = crate::apps::workspaces::repositories::goals::task(
				&mut **initialization.tx,
				run.task_id,
				false,
			)
			.await?;
			let thread = crate::capabilities::sessions::prepare_external_admission(
				&self.federation.store,
				&mut initialization,
				&task,
			)
			.await?;
			if thread.is_some()
				&& crate::apps::execution::repositories::sessions::run_area(
					&mut initialization,
					run.id,
				)
				.await?
				.is_none()
			{
				crate::capabilities::sessions::admit_external(
					&self.federation.store,
					&mut initialization,
					&task,
					run.id,
					thread,
					&seat.entry.id,
				)
				.await?;
			}
			Ok(())
		}
		.await;
		initialization.finish(result).await.map_err(Into::into)
	}
	async fn initialize_remote(
		&self,
		scope: &Access,
		run: &Run,
		agent: &AgentConfig,
	) -> Result<()> {
		let mut initialization = Access::under_lease(scope).await?;
		let result = crate::capabilities::sessions::initialize_remote(
			&self.federation.store,
			&mut initialization,
			run,
			agent,
		)
		.await;
		initialization.finish(result).await.map_err(Into::into)
	}
}

/// Resolve a Run's Scratch Space in its own short transaction. The space,
/// admission and Node rows it locks must not stay locked for the Run's whole
/// worker lease, which would block activation replays, Node updates and other
/// Runs sharing the space.
pub(crate) async fn resolve_scratch_space(
	federation: &Federation,
	lease: &Access,
	run: &Run,
) -> Result<uuid::Uuid> {
	let mut resolution = Access::under_lease(lease).await?;
	let mut services = crate::apps::workspaces::repositories::scratch::NativeScratchServices {
		policy: &federation.config.scratch_policy,
	};
	let mut adapter = crate::apps::workspaces::repositories::scratch::ScratchAdapter {
		access: &mut resolution,
		services: &mut services,
		person_override: None,
	};
	let result =
		aidash_application::scratch::scratch_space_for_run(&mut adapter, run, chrono::Utc::now())
			.await;
	resolution
		.finish(result.map_err(Into::into))
		.await
		.map_err(Into::into)
}
