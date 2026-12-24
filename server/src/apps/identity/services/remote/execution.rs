//! Source-side activation and command journal for subject-scoped remote work.
//! Receiver admissions never enter the legacy offer/thread authority path.
#[path = "execution/commands.rs"]
pub(crate) mod commands;
#[path = "execution/deliveries.rs"]
pub(crate) mod deliveries;
#[path = "execution/queue_deliveries.rs"]
pub(crate) mod queue_deliveries;
use super::*;
pub(crate) use crate::apps::identity::repositories::remote_grants::HomeBinding;
pub use aidash_domain::federation::execution::home::FollowUpInput;

pub(crate) async fn binding(access: &mut Access, grant: Uuid) -> Result<Option<HomeBinding>> {
	crate::apps::identity::repositories::home_execution::binding(access, grant).await
}

pub(crate) async fn message(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
	input: RemoteExecutionMessageInput,
) -> Result<RemoteExecutionMessageReceipt> {
	aidash_application::authorization::home::message(
		outside,
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
		input.into(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub(crate) async fn control(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
	input: RemoteExecutionControlInput,
) -> Result<RemoteExecutionActivation> {
	if matches!(
		input.action,
		RemoteExecutionControl::ResumeSettlement { .. }
	) {
		return Err(crate::Error::Invalid(
			"Resume the Task through its goal endpoint".into(),
		));
	}
	// Resuming waits behind an Authority Change before its Visibility Epoch begins.
	// Pausing and cancelling bypass that wait (ADR 0121).
	aidash_application::authorization::home::control(
		outside,
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
		input.action,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub(crate) async fn decline_call(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
	input: RemoteExecutionDeclineInput,
) -> Result<RemoteExecutionActivation> {
	aidash_application::authorization::home::decline_call(
		outside,
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
		&input.call,
		input.rest_of_run,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub(crate) async fn list(
	f: Federation,
	actor: Actor,
	task: Uuid,
) -> Result<Vec<RemoteExecutionStatus>> {
	let repository = std::sync::Arc::new(crate::bootstrap::home_execution_repository(&f, actor));
	crate::database::provider_io::try_isolated_root(move |child| {
		Box::pin(async move {
			aidash_application::authorization::home::list(child, repository, task).await
		})
	})
	.await
	.map_err(|_| crate::Error::Unavailable("remote status lookup draining".into()))?
	.map(|r| r.into_iter().map(Into::into).collect())
	.map_err(Into::into)
}

pub(crate) async fn delegate(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &super::super::identity::SubjectIdentity,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<crate::federation::Delegation> {
	aidash_application::authorization::home::delegate_with_model(
		outside,
		&crate::bootstrap::home_execution_repository(f, Actor::Subject(identity.clone())),
		task,
		node,
		agent,
		false,
		selection,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn activate(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
) -> Result<RemoteExecutionActivation> {
	aidash_application::authorization::home::activate(
		outside,
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

/// The destination must verify this binding before creating its local Run.
pub(crate) async fn activation_binding(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	input: VerifyInput,
) -> Result<Uuid> {
	let node = &admitted.sender.to_string();
	aidash_application::authorization::home::activation_binding(
		outside,
		&crate::bootstrap::peer_home_execution_repository(&f),
		node,
		input.grant_id,
	)
	.await
	.map_err(Into::into)
}

use aidash_application::federation::inbound::Admitted;

#[derive(Clone)]
pub struct RemoteExecutionManagement {
	pub(crate) runtime: Federation,
}
// Preserve a statement before the value until reinhardt-web#6441 is fixed.
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> RemoteExecutionManagement {
	tracing::trace!(
		service = "RemoteExecutionManagement",
		"creating injectable service"
	);
	RemoteExecutionManagement { runtime }
}

use reinhardt::injectable;

pub use crate::apps::identity::serializers::remote_execution::{
	RemoteExecutionActivation, RemoteExecutionControl, RemoteExecutionControlInput,
	RemoteExecutionDeclineInput, RemoteExecutionMessageInput, RemoteExecutionMessageReceipt,
	RemoteExecutionStatus,
};

pub(crate) async fn follow_up(
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
	input: FollowUpInput,
) -> Result<Task> {
	aidash_application::authorization::home::follow_up(
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
		input,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn provenance(
	f: Federation,
	actor: Actor,
	(task, id): (Uuid, Uuid),
) -> Result<Option<crate::semantic::remote::status::Provenance>> {
	aidash_application::authorization::home::provenance(
		&crate::bootstrap::home_execution_repository(&f, actor),
		task,
		id,
	)
	.await
	.map_err(Into::into)
}

pub use aidash_domain::federation::execution::admission::{
	RemoteExecutionControlState, RemoteExecutionPhase,
};
