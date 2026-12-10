use super::*;
use crate::Error;
use crate::ports::threads::MemoryEmbedding;
use aidash_domain::semantic::{EmbeddingConfig, indexing::IndexingSpec};
use aidash_domain::{
	Conversation, Task, TaskStatus, Thread, federation::Delegation, registry::Entry,
};
use async_trait::async_trait;
use uuid::Uuid;

struct Fixture {
	target: Entry,
	operations: Vec<String>,
	denied: Option<&'static str>,
	delegated_agent: Option<EntityRef>,
	task: Task,
	memory: Option<MemoryEmbedding>,
	index: Option<(EntityRef, EntityRef, IndexingSpec)>,
	thread_scratch: Option<Uuid>,
}
impl Fixture {
	fn new(kind: &str) -> Self {
		Self {
            target: serde_json::from_value(json!({
                "id":"target", "version":"1", "kind":kind, "name":{"en":"Target"}, "description":{"en":"Fixture"},
                "config":{"coordinator":{"id":"coordinator", "version":"2"}},
            })).unwrap(),
            operations: vec![], denied: None, delegated_agent: None, memory: None, index: None, thread_scratch: None,
            task: Task {
				goal: None,
				outcome: None,
				outcome_reason: None,
                id: Uuid::from_u128(3), thread_id: Uuid::from_u128(1), title:"Title".into(), description:"Goal".into(),
                status:TaskStatus::Open, requirements:json!({}), owner:None, created_by:"subject:fixture".into(),
                dependencies:vec![], parent_id:None, task_model: None, started_by_duty:None, revision:0, created_at:chrono::Utc::now(),
            },
        }
	}
	fn require(&mut self, action: &str) -> Result<()> {
		self.operations.push(action.into());
		if self.denied == Some(action) {
			Err(Error::Forbidden)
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
		_: Option<&aidash_domain::nodes::NodeName>,
		scratch_space_id: Option<Uuid>,
	) -> Result<Thread> {
		self.thread_scratch = scratch_space_id;
		self.operations.push("thread.create".into());
		Ok(Thread {
			scratch_space_id: uuid::Uuid::nil(),
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::from_u128(1),
			title: title.into(),
			created_by: "subject".into(),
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
	async fn registry_entry(&mut self, _reference: &EntityRef, action: &str) -> Result<Entry> {
		self.require(action)?;
		Ok(self.target.clone())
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
	async fn memory_embedding(&mut self, agent: &EntityRef) -> Result<Option<MemoryEmbedding>> {
		self.operations.push(format!("memory.{}", agent.id));
		Ok(self.memory.clone())
	}
	async fn create_memory_index(
		&mut self,
		conversation: &Conversation,
		agent: &EntityRef,
		provider: &EntityRef,
		spec: &IndexingSpec,
	) -> Result<()> {
		assert_eq!(conversation.thread_id, self.task.thread_id);
		self.operations.push("insert.index".into());
		self.index = Some((agent.clone(), provider.clone(), spec.clone()));
		Ok(())
	}
	async fn delegate(&mut self, task: Uuid, agent: &EntityRef) -> Result<Delegation> {
		self.operations.push("delegate".into());
		self.delegated_agent = Some(agent.clone());
		self.task.revision = 7;
		self.task.status = TaskStatus::Claimed;
		Ok(Delegation {
			task_id: task,
			node_id: "aidash://fixture".into(),
			agent_id: agent.id.clone(),
			agent_version: agent.version.clone(),
		})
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
	}
}

#[rstest::rstest]
#[case("agent", "target", "1")]
#[tokio::test]
async fn authorized_admission_binds_the_session_and_returns_the_delegated_revision(
	#[case] kind: &str,
	#[case] executor: &str,
	#[case] version: &str,
) {
	// Arrange / Act: the same borrowed scope receives all policy and write operations.
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new(kind);
	let result = conversation(&mut scope, request(&reference, kind))
		.await
		.unwrap();
	// Assert: the conversation and its delegation retain the selected Agent identity.
	assert_eq!(result.conversation.target, "target@1");
	assert_eq!(result.conversation.created_by, "subject:fixture");
	assert_eq!(result.task.revision, 7);
	assert_eq!(result.task.status, TaskStatus::Claimed);
	assert_eq!(result.delegation.as_ref().unwrap().agent_id, executor);
	assert_eq!(result.delegation.unwrap().agent_version, version);
	let before = |a: &str, b: &str| {
		scope.operations.iter().position(|op| op == a).unwrap()
			< scope.operations.iter().position(|op| op == b).unwrap()
	};
	assert!(before("conversation.read", "event.conversation"));
	assert!(before("message.create", "insert.message"));
	assert!(before("task.create", "insert.task"));
	assert!(before("task.read", "delegate"));
	assert!(before("delegate", "reload.task"));
	assert_eq!(
		scope
			.operations
			.iter()
			.filter(|op| op.as_str() == "cluster.execute")
			.count(),
		0
	);
}

#[tokio::test]
async fn conversation_retains_the_selected_scratch_space() {
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new("agent");
	let mut input = request(&reference, "agent");
	let selected = Uuid::new_v4();
	input.scratch_space_id = Some(selected);
	let result = conversation(&mut scope, input).await.unwrap();
	assert_eq!(result.conversation.scratch_space_id, selected);
	assert_eq!(scope.thread_scratch, Some(selected));
}

#[rstest::rstest]
#[case("conversation.read", "event.conversation")]
#[case("message.create", "insert.message")]
#[case("task.read", "delegate")]
#[tokio::test]
async fn denial_stops_before_the_protected_effect_and_delegation(
	#[case] denied: &'static str,
	#[case] effect: &str,
) {
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new("agent");
	scope.denied = Some(denied);
	let result = conversation(&mut scope, request(&reference, "agent")).await;
	assert!(matches!(result, Err(Error::Forbidden)));
	assert!(!scope.operations.iter().any(|op| op == effect));
	assert!(!scope.operations.iter().any(|op| op == "delegate"));
}

#[rstest::rstest]
#[tokio::test]
async fn cluster_target_cannot_publish_a_conversation_or_task() {
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new("cluster");
	scope.target.config = json!({});
	let result = conversation(&mut scope, request(&reference, "cluster")).await;
	assert!(
		matches!(result, Err(Error::Invalid(ref message)) if message=="Thread target must be an Agent or Node")
	);
	assert!(scope.operations.is_empty());
	assert!(
		!scope
			.operations
			.iter()
			.any(|op| op == "insert.conversation" || op == "insert.task")
	);
}

fn memory() -> MemoryEmbedding {
	MemoryEmbedding {
		provider: EntityRef {
			id: "memory".into(),
			version: "3".into(),
		},
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: "https://embeddings.example/v1".into(),
			provider_credential: None,
			model: "fixture-embedding".into(),
			model_version: "1".into(),
			dimensions: 3,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
	}
}

#[rstest::rstest]
#[case("agent", "target")]
#[tokio::test]
async fn a_target_that_binds_memory_gets_its_index_before_delegation(
	#[case] kind: &str,
	#[case] executor: &str,
) {
	// Arrange: the executing agent binds a memory provider.
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new(kind);
	scope.memory = Some(memory());
	// Act
	conversation(&mut scope, request(&reference, kind))
		.await
		.unwrap();
	// Assert: the executing agent's policy embedding, with only what memory needs.
	let (agent, provider, spec) = scope.index.clone().unwrap();
	assert_eq!(agent.id, executor);
	assert_eq!(provider, memory().provider);
	assert_eq!(spec.embedding, memory().embedding);
	assert!(spec.enabled);
	assert!(!spec.auto_context);
	assert_eq!(
		(
			spec.max_sources,
			spec.max_results,
			spec.max_result_tokens,
			spec.max_input_bytes
		),
		(256, 10, 4096, 8192)
	);
	assert_eq!(
		(spec.vector.provider.as_str(), spec.vector.endpoint.as_str()),
		("postgres", "local")
	);
	let at = |op: &str| scope.operations.iter().position(|o| o == op).unwrap();
	assert!(at("semantic.index.manage") < at("insert.index"));
	assert!(at("insert.index") < at("delegate"));
}

#[rstest::rstest]
#[tokio::test]
async fn a_target_without_memory_gets_no_index() {
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new("agent");
	conversation(&mut scope, request(&reference, "agent"))
		.await
		.unwrap();
	assert!(scope.index.is_none());
	assert!(
		!scope
			.operations
			.iter()
			.any(|op| op == "semantic.index.manage")
	);
	assert!(scope.operations.iter().any(|op| op == "delegate"));
}

#[rstest::rstest]
#[tokio::test]
async fn starting_a_memory_target_without_index_authority_is_forbidden() {
	// Arrange: the person may create the conversation but not configure an index.
	let reference = EntityRef {
		id: "target".into(),
		version: "1".into(),
	};
	let mut scope = Fixture::new("agent");
	scope.memory = Some(memory());
	scope.denied = Some("semantic.index.manage");
	// Act
	let result = conversation(&mut scope, request(&reference, "agent")).await;
	// Assert
	assert!(matches!(result, Err(Error::Forbidden)));
	assert!(scope.index.is_none());
	assert!(!scope.operations.iter().any(|op| op == "delegate"));
}

#[tokio::test]
async fn a_node_target_creates_a_root_task_without_delegation() {
	let target = EntityRef {
		id: "brave-otter-k3m9q2xa".into(),
		version: String::new(),
	};
	let mut scope = Fixture::new("node");
	let response = conversation(&mut scope, request(&target, "node"))
		.await
		.unwrap();
	assert_eq!(response.conversation.target_kind, "node");
	assert_eq!(response.task.status, TaskStatus::Open);
	assert!(response.delegation.is_none());
	assert!(
		scope
			.operations
			.iter()
			.all(|op| op != "registry.read" && op != "delegate")
	);
}
