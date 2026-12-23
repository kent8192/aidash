//! Adapt native contracts to the portable channel use cases.
use super::{ChannelMessage, ChannelMessageInput, access::Lease};
use crate::{Result, store::Store};
use uuid::Uuid;
pub(crate) async fn post<'a>(
	store: &'a Store,
	federation: Option<&'a crate::federation::Federation>,
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	input: ChannelMessageInput,
) -> Result<(ChannelMessage, bool)> {
	let mut scope = crate::bootstrap::channel_scope(store, lease);
	scope.federation = federation;
	let message = aidash_application::threads::channels::post(
		&mut scope,
		thread,
		aidash_application::threads::channels::MessageSubmission {
			content: &input.content,
			idempotency_key: input.idempotency_key,
			attachment_ids: &input.attachment_ids,
			citations: &input.file_versions,
		},
	)
	.await?;
	Ok((message, scope.inserted))
}

/// Deliver a new composer submission while the message and the selected
/// execution still share the caller's transaction. Returns whether the message
/// was delivered.
///
/// A Root Task that has not ended but whose Run is closing (cancelled, a tool
/// call finalizing, or a failure being delivered) can take no input and must
/// not get a successor while it is still settling. The message then stays in
/// the Thread undelivered instead of failing the whole post.
pub(crate) async fn deliver(
	f: &crate::federation::Federation,
	lease: &mut Lease<'_>,
	(current, task): (aidash_domain::Run, aidash_domain::Task),
	message: &ChannelMessage,
) -> Result<bool> {
	use crate::apps::execution::{capabilities::services::endpoints, models::RunInput};
	use aidash_domain::{NewTask, registry::EntityRef};
	use serde_json::json;

	let thread = task.thread_id;
	// A failed conducted Thread stays writable. Only a separate Goal retry
	// can restart its sole Root Task (ADR 0173).
	if task.status == aidash_domain::TaskStatus::Failed
		&& crate::apps::workspaces::models::Thread::lock_for_task(&mut **lease.tx(), thread).await?
	{
		return Ok(false);
	}
	let continuation = task.status.is_terminal();
	if !continuation && crate::apps::execution::services::input_ledger::closing(&current) {
		return Ok(false);
	}
	let run = if continuation {
		endpoints::readable_thread(lease.access_mut(), thread).await?;
		// A direct Thread continues with the current Run's Agent.
		let agent = EntityRef {
			id: current.agent_id,
			version: current.agent_version,
		};
		endpoints::start_root_execution(
			f,
			lease.access_mut(),
			thread,
			&agent,
			&NewTask {
				task_model: task.task_model,
				title: task.title,
				description: if message.message.content.trim().is_empty() {
					"Review the attachments in the latest Thread message.".into()
				} else {
					message.message.content.clone()
				},
				// A follow-up Root Task states no Goal of its own.
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			None,
		)
		.await?
	} else {
		let access = lease.access_mut();
		let run = access.run_for_interaction(current.id).await?;
		access
			.require(&access.resource("run", run.id, json!({})), "run.message")
			.await?;
		run
	};
	let limit = if continuation {
		let tenant =
			aidash_domain::tenancy::TenantName::new(lease.access_mut().identity.tenant.as_str())?;
		f.new_run_message_limit(&run, &tenant).await?
	} else {
		f.run_message_limit(&run).await?
	};
	RunInput::admit_channel_message(
		&mut **lease.tx(),
		f.config.deployment.as_str(),
		&run,
		&message.message,
		(!message.attachments.is_empty(), continuation),
		limit,
	)
	.await?;
	Ok(true)
}
