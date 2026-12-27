//! One caller-owned authorization transaction covers conversation admission.
use crate::Result;
use aidash_domain::{Conversation, NewTask, Task, Thread, nodes::NodeName, registry::EntityRef};
use async_trait::async_trait;
use uuid::Uuid;

/// The owner must finish the scope once: success commits writes and audit;
/// failure rolls back writes and persists denial audit under the existing policy.
#[async_trait]
pub trait ConversationScope: Send {
	async fn create_thread(
		&mut self,
		title: &str,
		node: Option<&NodeName>,
		scratch_space_id: Option<Uuid>,
		completion_review: Option<bool>,
	) -> Result<Thread>;
	async fn thread_context(&mut self, thread: Uuid) -> Result<()>;
	async fn require_thread(&mut self, action: &str) -> Result<()>;
	async fn select_scratch_space(
		&mut self,
		thread: &Thread,
		name: &str,
		requested: Option<Uuid>,
	) -> Result<Uuid>;
	async fn create_conversation(
		&mut self,
		thread: Uuid,
		scratch_space_id: Uuid,
		target: &EntityRef,
		target_kind: &str,
	) -> Result<Conversation>;
	async fn require_conversation(
		&mut self,
		conversation: &Conversation,
		action: &str,
	) -> Result<()>;
	async fn conversation_event(&mut self, conversation: &Conversation) -> Result<()>;
	async fn message(&mut self, thread: Uuid, content: &str) -> Result<()>;
	async fn create_task(&mut self, thread: Uuid, input: &NewTask) -> Result<Task>;
	async fn require_task(&mut self, task: &Task, action: &str) -> Result<()>;
	async fn task(&mut self, task: Uuid) -> Result<Task>;
}

pub mod mutations;
