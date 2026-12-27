//! HTTP conversion and DI composition call the shared receiver use cases.
pub(crate) use crate::apps::identity::serializers::peer_admission::{
	Admission, Input, MessageInput, PeerDeclineCallInput, RemoteExecutionControlInput,
};
use crate::database::native::Open;
use crate::{
	Result,
	authorization::{access::Access, remote::Description},
	domain::RunMetadata,
	federation::Federation,
	registry::AgentConfig,
	store::Store,
};
use aidash_application::authorization::peer::admission as app;
use aidash_application::federation::inbound::Admitted;
use aidash_domain::federation::execution::admission::Activation;
use uuid::Uuid;
#[derive(Clone)]
pub struct PeerAdmissions {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide_admissions(#[inject] runtime: Federation) -> PeerAdmissions {
	PeerAdmissions { runtime }
}
#[derive(Clone)]
pub struct PeerExecutionManagement {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> PeerExecutionManagement {
	tracing::trace!(
		service = "PeerExecutionManagement",
		"creating injectable service"
	);
	PeerExecutionManagement { runtime }
}
use reinhardt::injectable;
fn source(admitted: &Admitted) -> String {
	admitted.sender.to_string()
}
impl PeerAdmissions {
	pub(crate) async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		input: Input,
	) -> Result<Admission> {
		app::admit(
			outside,
			&crate::bootstrap::peer_admission_repository(&self.runtime),
			&admitted.receiver.node,
			&source(&admitted),
			input.grant_id,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	pub(crate) async fn verify(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		id: Uuid,
	) -> Result<bool> {
		app::verify(
			outside,
			&crate::bootstrap::peer_admission_repository(&self.runtime),
			&admitted.receiver.node,
			&source(&admitted),
			id,
		)
		.await
		.map_err(Into::into)
	}
}
pub(crate) async fn message(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	id: Uuid,
	input: MessageInput,
) -> Result<crate::authorization::remote::execution::RemoteExecutionMessageReceipt> {
	let message = aidash_domain::federation::execution::admission::Message {
		id: input.message.id,
		content: input.message.content,
	};
	app::message(
		outside,
		&crate::bootstrap::peer_admission_repository(&f),
		&source(&admitted),
		id,
		input.grant_id,
		message,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub(crate) async fn control(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	id: Uuid,
	input: RemoteExecutionControlInput,
	request: &aidash_application::federation::inbound::RequestDigest<'_>,
) -> Result<Activation> {
	app::control(
		outside,
		&crate::bootstrap::peer_admission_repository(&f),
		&admitted,
		request,
		id,
		input.grant_id,
		input.action,
		input.tool_ask.as_ref(),
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn decline_call(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	id: Uuid,
	input: PeerDeclineCallInput,
) -> Result<aidash_domain::federation::execution::admission::Declined> {
	app::decline_call(
		outside,
		&crate::bootstrap::peer_admission_repository(&f),
		&admitted,
		id,
		input.grant_id,
		&input.call,
		input.rest_of_run,
		input.tool_ask_key.as_deref(),
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn status(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	input: Input,
) -> Result<Option<Activation>> {
	app::status(
		outside,
		&crate::bootstrap::peer_admission_repository(&f),
		&source(&admitted),
		input.grant_id,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn activate(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	id: Uuid,
	input: Input,
) -> Result<Activation> {
	app::activate(
		outside,
		&crate::bootstrap::peer_admission_repository(&f),
		&admitted.receiver.node,
		&source(&admitted),
		id,
		input.grant_id,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn run_grant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &RunMetadata,
) -> Result<Option<Uuid>> {
	app::run_grant(
		outside,
		&crate::bootstrap::peer_admission_records(store),
		run,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn worker_lease<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	f: &Federation,
	run: &RunMetadata,
) -> Result<Option<(Open<'o, Access>, AgentConfig)>> {
	let lease = Open::lending_some(outside, async |outside| {
		app::worker_lease(
			outside,
			&crate::bootstrap::peer_admission_repository(f),
			run,
		)
		.await
		.map(|lease| lease.map(|(scope, agent)| (*scope.into_unheld().access, agent)))
		.map_err(crate::Error::from)
	})
	.await?;
	let Some((mut access, agent)) = lease.map(Open::split) else {
		return Ok(None);
	};
	if run.agent_id == aidash_domain::tool::conductor::ID {
		let root =
			crate::apps::workspaces::repositories::conducted::received_root(&mut access, run.id)
				.await?
				.ok_or(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
		access.context["thread_id"] = serde_json::json!(root.thread_id);
	}
	Ok(Some((access, agent)))
}
pub(crate) async fn card_replay_lease<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	f: &Federation,
	run: &RunMetadata,
) -> Result<Open<'o, Access>> {
	let mut access = Open::lending(outside, async |outside| {
		app::card_replay_lease(
			outside,
			&crate::bootstrap::peer_admission_repository(f),
			run,
		)
		.await
		.map(|scope| *scope.into_unheld().access)
		.map_err(crate::Error::from)
	})
	.await?;
	let root = crate::apps::workspaces::repositories::conducted::received_root(&mut access, run.id)
		.await?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	access.context["thread_id"] = serde_json::json!(root.thread_id);
	Ok(access)
}

pub(crate) async fn leaf_lease<'o>(
	outside: &'o mut aidash_application::OutsideTx,
	f: &Federation,
	receiver: &aidash_domain::nodes::NodeName,
	source: &str,
	grant: Uuid,
	admission: Uuid,
) -> Result<(Open<'o, Access>, Description)> {
	Ok(Open::lending(outside, async |outside| {
		app::leaf_lease(
			outside,
			&crate::bootstrap::peer_admission_repository(f),
			receiver,
			source,
			grant,
			admission,
		)
		.await
		.map(|(scope, description)| (*scope.into_unheld().access, description))
		.map_err(crate::Error::from)
	})
	.await?
	.split())
}
