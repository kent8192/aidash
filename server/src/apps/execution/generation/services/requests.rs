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
			// The person may delegate this Task, so they may also pick the model
			// of a Task that has none; a Task's existing model stays.
			Access::scoped(outside, &f.store, &identity, async |access| {
				let task =
					crate::apps::workspaces::models::Task::read_many_in(&mut **access.tx, &[id])
						.await?
						.pop()
						.ok_or_else(|| Error::NotFound("task".into()))?;
				let resource = access.task_resource(&task).await?;
				access.require(&resource, "task.delegate").await?;
				if task.task_model.is_none() {
					let fallback =
						aidash_application::ports::authorization::commands::effects::TaskModelSelection::Inherited(
							selection.clone(),
						);
					crate::authorization::execution::set_task_model(access, id, Some(&fallback))
						.await?;
				}
				Ok(())
			})
			.await?;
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
