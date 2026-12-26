//! A person's request opens a Thread with its Root Task: authorized
//! admission, the Root Task, and its delegation (#1008, ADR 0140).
use crate::{Error, Result, ports::threads::ConversationScope};
use aidash_domain::{NewTask, nodes::NodeName, registry::EntityRef, threads::ConversationResponse};
use serde_json::json;

pub struct ConversationRequest<'a> {
	pub task_model: Option<aidash_domain::TaskModel>,
	pub title: &'a str,
	/// The person's request: the first message and the Root Task's description.
	pub request: &'a str,
	pub goal: Option<&'a str>,
	pub target: &'a EntityRef,
	pub target_kind: &'a str,
	/// The Node the Thread goes to; the Tenant's default Node when absent.
	pub node: Option<&'a NodeName>,
	pub scratch_space_id: Option<uuid::Uuid>,
	/// Omit Personal L0 auto-injection so the Run stays clean for later sharing.
	pub share_intended: bool,
	/// Override Completion Review for this Thread (`None` inherits the Scratch Space).
	pub completion_review: Option<bool>,
}

pub async fn conversation(
	scope: &mut dyn ConversationScope,
	input: ConversationRequest<'_>,
) -> Result<ConversationResponse> {
	let target_node = match input.target_kind {
		"node" => Some(NodeName::parse(&input.target.id)?),
		_ => {
			return Err(Error::Invalid("Thread target must be a Node".into()));
		}
	};
	if let (Some(target), Some(node)) = (&target_node, input.node)
		&& target != node
	{
		return Err(Error::Invalid(
			"Thread Node differs from its target Node".into(),
		));
	}
	let thread = scope
		.create_thread(
			input.title,
			target_node.as_ref().or(input.node),
			input.scratch_space_id,
			input.completion_review,
		)
		.await?;
	scope.thread_context(thread.id).await?;
	scope.require_thread("thread.read").await?;
	let scratch_space_id = scope
		.select_scratch_space(&thread, input.title, input.scratch_space_id)
		.await?;
	let conversation = scope
		.create_conversation(thread.id, scratch_space_id, input.target, input.target_kind)
		.await?;
	scope
		.require_conversation(&conversation, "conversation.create")
		.await?;
	scope
		.require_conversation(&conversation, "conversation.read")
		.await?;
	scope.conversation_event(&conversation).await?;
	scope.require_thread("message.create").await?;
	scope.message(thread.id, input.request).await?;
	scope.require_thread("task.create").await?;
	let mut requirements = json!({});
	if input.share_intended {
		requirements[aidash_domain::memory::l0::SHARE_INTENDED_REQUIREMENT] = json!(true);
	}
	let task = scope
		.create_task(
			thread.id,
			&NewTask {
				task_model: input.task_model,
				title: input.title.into(),
				description: input.request.into(),
				goal: input.goal.map(str::to_owned),
				requirements,
				dependencies: vec![],
				parent_id: None,
			},
		)
		.await?;
	scope.require_task(&task, "task.read").await?;
	let task = scope.task(task.id).await?;
	Ok(ConversationResponse {
		conversation,
		thread,
		task,
		delegation: None,
	})
}

#[cfg(test)]
mod tests;

pub mod channels;

pub mod mutations;
