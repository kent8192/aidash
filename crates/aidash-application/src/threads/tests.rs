use super::*;
use crate::Error;
use aidash_domain::ForbiddenReason;
use aidash_domain::{Conversation, Task, TaskStatus, Thread};
use async_trait::async_trait;
use uuid::Uuid;

struct Fixture {
	operations: Vec<String>,
	denied: Option<&'static str>,
	task: Task,
	thread_scratch: Option<Uuid>,
}
impl Fixture {
	fn new() -> Self {
		Self {
			operations: vec![],
			denied: None,
			thread_scratch: None,
			task: Task {
				goal: None,
				outcome: None,
				outcome_reason: None,
				id: Uuid::from_u128(3),
				thread_id: Uuid::from_u128(1),
				title: "Title".into(),
				description: "Goal".into(),
				status: TaskStatus::Open,
				requirements: json!({}),
				owner: None,
				created_by: "subject:fixture".into(),
				dependencies: vec![],
				parent_id: None,
				task_model: None,
				started_by_duty: None,
				revision: 0,
				created_at: chrono::Utc::now(),
			},
		}
	}
	fn require(&mut self, action: &str) -> Result<()> {
		self.operations.push(action.into());
		if self.denied == Some(action) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
}
#[async_trait]
impl ConversationScope for Fixture {
	async fn create_thread(
		&mut self,
		title: &str,
		node: Option<&NodeName>,
		scratch_space_id: Option<Uuid>,
		completion_review: Option<bool>,
	) -> Result<Thread> {
		self.thread_scratch = scratch_space_id;
		self.operations.push("thread.create".into());
		Ok(Thread {
			scratch_space_id: uuid::Uuid::nil(),
			node: node.unwrap().clone(),
			id: Uuid::from_u128(1),
			title: title.into(),
			created_by: "subject".into(),
			completion_review,
			revision: 0,
			created_at: chrono::Utc::now(),
		})
	}
	async fn thread_context(&mut self, _thread: Uuid) -> Result<()> {
		self.operations.push("context".into());
		Ok(())
	}
	async fn require_thread(&mut self, action: &str) -> Result<()> {
		self.require(action)
	}
	async fn select_scratch_space(
		&mut self,
		_thread: &Thread,
		_name: &str,
		requested: Option<Uuid>,
	) -> Result<Uuid> {
		Ok(requested.unwrap_or(Uuid::nil()))
	}
	async fn create_conversation(
		&mut self,
		thread_id: Uuid,
		scratch_space_id: Uuid,
		target: &EntityRef,
		target_kind: &str,
	) -> Result<Conversation> {
		self.operations.push("insert.conversation".into());
		Ok(Conversation {
			scratch_space_id,
			id: Uuid::from_u128(2),
			thread_id,
			target: format!("{}@{}", target.id, target.version),
			target_kind: target_kind.into(),
			created_at: chrono::Utc::now(),
			created_by: "subject:fixture".into(),
		})
	}
	async fn require_conversation(
		&mut self,
		_conversation: &Conversation,
		action: &str,
	) -> Result<()> {
		self.require(action)
	}
	async fn conversation_event(&mut self, _conversation: &Conversation) -> Result<()> {
		self.operations.push("event.conversation".into());
		Ok(())
	}
	async fn message(&mut self, _thread: Uuid, content: &str) -> Result<()> {
		assert_eq!(content, "Goal");
		self.operations.push("insert.message".into());
		Ok(())
	}
	async fn create_task(&mut self, thread: Uuid, input: &NewTask) -> Result<Task> {
		assert_eq!(thread, self.task.thread_id);
		assert_eq!(input.title, "Title");
		assert_eq!(input.description, "Goal");
		assert_eq!(input.requirements, json!({}));
		assert!(input.dependencies.is_empty());
		assert!(input.parent_id.is_none());
		self.operations.push("insert.task".into());
		Ok(self.task.clone())
	}
	async fn require_task(&mut self, _task: &Task, action: &str) -> Result<()> {
		self.require(action)
	}
	async fn task(&mut self, task: Uuid) -> Result<Task> {
		assert_eq!(task, self.task.id);
		self.operations.push("reload.task".into());
		Ok(self.task.clone())
	}
}
fn request<'a>(reference: &'a EntityRef, kind: &'a str) -> ConversationRequest<'a> {
	ConversationRequest {
		task_model: None,
		title: "Title",
		request: "Goal",
		goal: None,
		target: reference,
		target_kind: kind,
		node: None,
		scratch_space_id: None,
		share_intended: false,
		completion_review: None,
	}
}

#[rstest::rstest]
#[tokio::test]
async fn authorized_admission_binds_the_session_and_returns_the_root_task() {
	// Arrange / Act: the same borrowed scope receives all policy and write operations.
	let reference = EntityRef {
		id: "brave-otter-k3m9q2xa".into(),
		version: String::new(),
	};
	let mut scope = Fixture::new();
	let result = conversation(&mut scope, request(&reference, "node"))
		.await
		.unwrap();
	// Assert: admission retains the selected Node and leaves its Root Task open.
	assert_eq!(result.thread.node.as_str(), reference.id);
	assert_eq!(result.conversation.target, "brave-otter-k3m9q2xa@");
	assert_eq!(result.conversation.target_kind, "node");
	assert_eq!(result.conversation.created_by, "subject:fixture");
	assert_eq!(result.task.revision, 0);
	assert_eq!(result.task.status, TaskStatus::Open);
	assert!(result.delegation.is_none());
	let before = |a: &str, b: &str| {
		scope.operations.iter().position(|op| op == a).unwrap()
			< scope.operations.iter().position(|op| op == b).unwrap()
	};
	assert!(before("conversation.read", "event.conversation"));
	assert!(before("message.create", "insert.message"));
	assert!(before("task.create", "insert.task"));
	assert!(before("task.read", "reload.task"));
	assert!(
		!scope
			.operations
			.iter()
			.any(|op| matches!(op.as_str(), "registry.read" | "cluster.execute"))
	);
}

#[tokio::test]
async fn conversation_retains_the_selected_scratch_space() {
	let reference = EntityRef {
		id: "brave-otter-k3m9q2xa".into(),
		version: String::new(),
	};
	let mut scope = Fixture::new();
	let mut input = request(&reference, "node");
	let selected = Uuid::new_v4();
	input.scratch_space_id = Some(selected);
	let result = conversation(&mut scope, input).await.unwrap();
	assert_eq!(result.conversation.scratch_space_id, selected);
	assert_eq!(scope.thread_scratch, Some(selected));
}

#[rstest::rstest]
#[case("conversation.read", "event.conversation")]
#[case("message.create", "insert.message")]
#[case("task.read", "reload.task")]
#[tokio::test]
async fn denial_stops_before_the_protected_effect(
	#[case] denied: &'static str,
	#[case] effect: &str,
) {
	let reference = EntityRef {
		id: "brave-otter-k3m9q2xa".into(),
		version: String::new(),
	};
	let mut scope = Fixture::new();
	scope.denied = Some(denied);
	let result = conversation(&mut scope, request(&reference, "node")).await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(!scope.operations.iter().any(|op| op == effect));
}

#[rstest::rstest]
#[case("cluster")]
#[case("agent")]
#[tokio::test]
async fn non_node_target_is_rejected_before_any_effect(#[case] kind: &str) {
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new();
	let result = conversation(&mut scope, request(&reference, kind)).await;
	assert!(
		matches!(result, Err(Error::Invalid(ref message)) if message=="Thread target must be a Node")
	);
	assert!(scope.operations.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn a_node_target_does_not_require_agent_index_authority() {
	let reference = EntityRef {
		id: "brave-otter-k3m9q2xa".into(),
		version: String::new(),
	};
	let mut scope = Fixture::new();
	scope.denied = Some("semantic.index.manage");
	let result = conversation(&mut scope, request(&reference, "node"))
		.await
		.unwrap();
	assert_eq!(result.task.status, TaskStatus::Open);
	assert!(result.delegation.is_none());
	assert!(
		!scope
			.operations
			.iter()
			.any(|op| op == "semantic.index.manage")
	);
}
