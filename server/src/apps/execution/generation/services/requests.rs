use crate::apps::execution::generation::{
	Assignment, Request,
	policy::{Policy, Spec},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use reinhardt::injectable;

use uuid::Uuid;

use crate::apps::execution::generation::serializers::requests::{AssignInput, PolicyUpdate, Usage};

#[derive(Clone)]
pub struct GenerationRequests {
	runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> GenerationRequests {
	GenerationRequests { runtime }
}

impl GenerationRequests {
	pub async fn set_policy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, String),
		input: PolicyUpdate,
	) -> Result<Policy> {
		aidash_application::generation::policy::set(
			outside,
			&crate::bootstrap::generation_policy_repository(&self.runtime.store, actor),
			&tenant,
			&id,
			input.expected_revision,
			&input.spec,
			&crate::bootstrap::registry_validation_for(&self.runtime.store),
		)
		.await
		.map_err(Into::into)
	}
	pub async fn policies(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<Vec<Policy>> {
		aidash_application::generation::policy::list(
			outside,
			&crate::bootstrap::generation_policy_repository(&self.runtime.store, actor),
			&tenant,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, Uuid),
		input: AssignInput,
	) -> Result<Assignment> {
		let f = self.runtime.clone();
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		if tenant != identity.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if let Some(selection) = &input.task_model {
			use aidash_application::generation::assignment;
			use aidash_application::ports::generation::assignment::GenerationAssignmentScope;

			assignment::validate_reason(&input.reason)?;
			let assigned = Access::scoped(outside, &f.store, &identity, async |access| {
				// Acquire the admission locks in assignment order. The selection
				// and reservation must commit together, including on policy refusal.
				let mut task = crate::bootstrap::generation_assignment_scope(&f, access)
					.task(id)
					.await?;
				let resource = access.task_resource(&task).await?;
				access.require(&resource, "task.delegate").await?;
				if task.task_model.is_none() && task.status == aidash_domain::TaskStatus::Open {
					crate::authorization::execution::select_generation_model(
						access, &task, selection,
					)
					.await?;
					task.task_model = Some(selection.clone());
				}
				assignment::assign_locked(
					&mut crate::bootstrap::generation_assignment_scope(&f, access),
					task,
					&input.policy_id,
					&input.reason,
					&crate::bootstrap::registry_validation_for(&f.store),
					None,
					None,
				)
				.await
				.map_err(Error::from)
			})
			.await?;
			f.notify.notify_waiters();
			return Ok(assigned);
		}
		crate::apps::execution::generation::assign(
			outside,
			&f,
			&identity,
			id,
			&input.policy_id,
			&input.reason,
		)
		.await
	}
	pub async fn requests(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<Vec<Request>> {
		aidash_application::generation::reads::list(
			outside,
			&crate::bootstrap::generation_read_repository(&self.runtime.store, actor),
			&tenant,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn control(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, Uuid),
		input: crate::generation::lifecycle::Control,
	) -> Result<Request> {
		aidash_application::generation::lifecycle::control(
			outside,
			&crate::bootstrap::generation_control_repository(&self.runtime, actor),
			&tenant,
			id,
			&input,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn history(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, Uuid),
	) -> Result<Vec<crate::generation::lifecycle::History>> {
		aidash_application::generation::reads::history(
			outside,
			&crate::bootstrap::generation_read_repository(&self.runtime.store, actor),
			&tenant,
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn usage(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, Uuid),
	) -> Result<Usage> {
		aidash_application::generation::reads::usage(
			outside,
			&crate::bootstrap::generation_read_repository(&self.runtime.store, actor),
			&tenant,
			id,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn spec(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(tenant, id): (String, Uuid),
	) -> Result<Spec> {
		aidash_application::generation::reads::specification(
			outside,
			&crate::bootstrap::generation_read_repository(&self.runtime.store, actor),
			&tenant,
			id,
		)
		.await
		.map_err(Into::into)
	}
}
