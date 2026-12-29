//! Native boundary adapters for sandbox admission, session management and background execution.
use super::*;
use crate::apps::registry::workbench::models::AgentTestSession;
use reinhardt::injectable;

/// Remove ordinary test payloads. The metadata and expiry marker remain.
pub async fn purge_expired(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
) -> Result<u64> {
	let scope = aidash_application::tenancy::TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::Retention,
	);
	pool.atomic_with(outside, &scope, async |tx| {
		AgentTestSession::purge(tx).await
	})
	.await
}

pub use crate::apps::registry::workbench::serializers::test::{TestInput, TestLimits, TestSession};
use aidash_domain::registry::workbench::sandbox::TenantTestLimits;

#[derive(Clone)]
pub struct BehavioralTests {
	pub(crate) runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide_test(#[inject] runtime: Federation) -> BehavioralTests {
	BehavioralTests { runtime }
}

impl BehavioralTests {
	pub(crate) async fn answer_approval(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		input: crate::apps::registry::workbench::serializers::test::TestApprovalAnswer,
	) -> Result<TestSession> {
		use crate::apps::registry::workbench::serializers::test::TestApprovalChoice;
		use aidash_application::registry::workbench::sandbox::approval;
		approval::answer(
			&crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor),
			outside,
			id,
			input.approval_id,
			match input.choice {
				TestApprovalChoice::AllowOnce => approval::Choice::AllowOnce,
				TestApprovalChoice::Deny => approval::Choice::Deny,
			},
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn get_limits(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<TestLimits> {
		Ok(
			aidash_application::registry::workbench::sandbox::get_limits(
				&crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor),
				outside,
				id,
			)
			.await?
			.into(),
		)
	}
	pub(crate) async fn set_limits(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		input: TestLimits,
	) -> Result<TenantTestLimits> {
		let repository = crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor);
		let result = aidash_application::registry::workbench::sandbox::set_limits(
			&repository,
			outside,
			tenant,
			input.into(),
		)
		.await;
		repository
			.tenant_actions
			.record_denial(&self.runtime.store.pool)
			.await?;
		Ok(result?)
	}
	/// A Tenant's limits and the Deployment's ceilings (#361).
	pub(crate) async fn tenant_limits(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<TenantTestLimits> {
		aidash_domain::policy::identifier(&tenant)?;
		let repository = crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor);
		let result = aidash_application::registry::workbench::sandbox::tenant_limits(
			&repository,
			outside,
			tenant,
		)
		.await;
		repository
			.tenant_actions
			.record_denial(&self.runtime.store.pool)
			.await?;
		Ok(result?)
	}
	pub(crate) async fn sessions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<Vec<TestSession>> {
		aidash_application::registry::workbench::sandbox::sessions(
			&crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor),
			outside,
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<TestSession> {
		aidash_application::registry::workbench::sandbox::stop(
			&crate::bootstrap::workbench_sandbox_repository(&self.runtime, actor),
			outside,
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn start(
		&self,
		actor: Actor,
		id: Uuid,
		input: TestInput,
	) -> Result<TestSession> {
		let runtime = &self.runtime;
		let permit = runtime.sandbox.permit()?;
		let repository = crate::bootstrap::workbench_sandbox_repository(runtime, actor.clone());
		let models = crate::bootstrap::workbench_sandbox_models(runtime);
		let execution = crate::bootstrap::workbench_sandbox_execution(runtime, actor)?;
		let plugin_sessions = std::sync::Arc::new(
			crate::apps::execution::repositories::mcp_connections::session_manager(&runtime.store),
		);
		let admitted = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async move |outside| {
				aidash_application::registry::workbench::sandbox::admission::admit(
					outside,
					&aidash_application::registry::workbench::sandbox::admission::Admission {
						repository: &repository,
						models: &models,
						plugin_sessions: Some(plugin_sessions),
					},
					id,
					input,
				)
				.await
			}),
		)
		.await?;
		let session_id = admitted.session.id;
		let repository = execution.repository.clone();
		let message = admitted.job.input.message.clone();
		let job = admitted.job;
		if let Err(error) = permit.spawn(
			session_id,
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async move |outside| {
					aidash_runtime::sandbox::complete(outside, execution, session_id, job).await
				},
			)),
		) {
			// No job was launched, so persist a known failure and release the admitted active slot.
			crate::database::run_owner(crate::database::run_root(async |outside| {
				aidash_application::registry::workbench::sandbox::execution::settle(
				outside,
				repository.as_ref(),
				session_id,
				&message,
				Err(
					aidash_application::registry::workbench::sandbox::execution::Failure::Execution(
						aidash_application::Error::Conflict(error.to_string()),
					),
				),
			)
			.await
			}))
			.await?;
			return Err(error.into());
		}
		let mut session = admitted.session;
		aidash_application::registry::workbench::sandbox::approval::conceal(&mut session);
		Ok(session)
	}
}
