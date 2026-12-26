use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{identity::commands::Binding, policy::Resource};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use serde_json::{Value, json};

struct Scope {
	binding: Option<Binding>,
	task: Task,
	calls: Vec<String>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		binding: Some(Binding {
			admission_id: Uuid::from_u128(1),
			task_id: Uuid::from_u128(2),
		}),
		task: Task {
			id: Uuid::from_u128(2),
			thread_id: Uuid::from_u128(3),
			title: String::new(),
			description: String::new(),
			status: TaskStatus::Claimed,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: Some(aidash_domain::agent_subject("aidash://peer", "agent", "1")),
			created_by: "root".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 8,
			created_at: chrono::Utc::now(),
		},
		calls: vec![],
	}
}
#[async_trait]
impl RemoteCommandScope for Scope {
	async fn binding(&mut self, _: Uuid) -> Result<Option<Binding>> {
		self.calls.push("binding".into());
		Ok(self.binding.as_ref().map(|bound| Binding {
			admission_id: bound.admission_id,
			task_id: bound.task_id,
		}))
	}
	async fn task(&mut self, _: Uuid) -> Result<Task> {
		self.calls.push("task".into());
		Ok(self.task.clone())
	}
	async fn previous(&mut self, _: Uuid, _: &str) -> Result<Option<(String, Value)>> {
		panic!("a delivery has its own replay: the delivery id")
	}
	async fn task_resource(&mut self, _: &Task) -> Result<Resource> {
		panic!("the Thread is the destination")
	}
	async fn require_builtin(&mut self, tool: &str) -> Result<()> {
		self.calls.push(format!("builtin:{tool}"));
		Ok(())
	}
}
fn who(admission: u128) -> Identity<'static> {
	Identity {
		grant_id: Uuid::from_u128(4),
		admission_id: Uuid::from_u128(admission),
		node: "aidash://peer",
		agent: "agent",
		version: "1",
		request: None,
	}
}
fn message() -> Purpose {
	Purpose::Message {
		content: "done".into(),
		descriptions: Default::default(),
	}
}

#[rstest]
#[tokio::test]
async fn an_admitted_delivery_checks_the_binding_then_the_tool_then_the_task(mut scope: Scope) {
	let task = verify(&mut scope, &who(1), "thread_message").await.unwrap();
	assert_eq!(task.id, Uuid::from_u128(2));
	assert_eq!(scope.calls, ["binding", "builtin:thread_message", "task"]);
}
#[rstest]
#[tokio::test]
async fn a_grant_without_a_live_binding_is_refused_before_anything_else(mut scope: Scope) {
	scope.binding = None;
	assert!(matches!(
		verify(&mut scope, &who(1), "thread_message").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(scope.calls, ["binding"]);
}
#[rstest]
#[tokio::test]
async fn another_runs_admission_is_refused(mut scope: Scope) {
	assert!(matches!(
		verify(&mut scope, &who(9), "thread_message").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(
		scope.calls,
		["binding"],
		"no tool or task is read for a stranger"
	);
}
#[rstest]
#[tokio::test]
async fn a_task_another_agent_owns_is_refused(mut scope: Scope) {
	scope.task.owner = Some(aidash_domain::agent_subject("aidash://peer", "other", "1"));
	assert!(matches!(
		verify(&mut scope, &who(1), "thread_message").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}
#[rstest]
#[case::completed(TaskStatus::Completed)]
#[case::failed(TaskStatus::Failed)]
#[case::cancelled(TaskStatus::Cancelled)]
#[case::abandoned(TaskStatus::Abandoned)]
#[tokio::test]
async fn a_finished_task_takes_no_delivery(mut scope: Scope, #[case] status: TaskStatus) {
	scope.task.status = status;
	assert!(matches!(
		verify(&mut scope, &who(1), "thread_message").await,
		Err(Error::Conflict(_))
	));
}
#[rstest]
fn a_message_manifest_is_bounded_by_storage_not_by_a_share_cap() {
	let file = |path: &str, size| File {
		path: path.into(),
		digest: "b".repeat(64),
		size,
		media_type: "text/plain".into(),
	};
	let large = 300 * 1024 * 1024;
	assert_eq!(
		check_manifest(&message(), &[file("a", large), file("b", 5)]).unwrap(),
		large + 5
	);
	assert!(check_manifest(&message(), &[file("a", 1), file("a", 1)]).is_err());
}
#[rstest]
fn only_the_home_may_receive() {
	assert!(require_home("aidash://home/node", "aidash://home/node").is_ok());
	assert!(matches!(
		require_home("aidash://home/node", "aidash://other/node"),
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(matches!(
		require_home("aidash://home/node", "aidash://home/another"),
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}
fn requesting(tools: &[&str]) -> FederationToolRequest {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	FederationToolRequest {
		tools: ToolList::new(tools.iter().map(|tool| ToolPattern::new(*tool).unwrap())).unwrap(),
		hosts: vec![],
	}
}
#[rstest]
#[tokio::test]
async fn a_delivery_the_homes_own_request_does_not_name_is_refused_before_the_binding(
	mut scope: Scope,
) {
	let request = requesting(&["task_create"]);
	let mut identity = who(1);
	identity.request = Some(&request);
	assert!(matches!(
		verify(&mut scope, &identity, "thread_message").await,
		Err(Error::Invalid(message)) if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL
	));
	assert_eq!(scope.calls, ["binding"], "neither Binding nor task is read");
}
#[rstest]
#[tokio::test]
async fn a_delivery_a_run_only_answer_allows_is_admitted(mut scope: Scope) {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	let run_only = ToolList::new([
		ToolPattern::new("thread_message").unwrap(),
		ToolPattern::new("thread_message:files").unwrap(),
	])
	.unwrap();
	let request = requesting(&["task_create"])
		.with_run_tools(&run_only)
		.unwrap();
	let mut identity = who(1);
	identity.request = Some(&request);
	verify(&mut scope, &identity, "thread_message")
		.await
		.unwrap();
	assert_eq!(scope.calls, ["binding", "builtin:thread_message", "task"]);
}
#[rstest]
#[case::plain_key_only(&["thread_message"], false)]
#[case::files_key_too(&["thread_message", "thread_message:files"], true)]
#[case::pattern(&["thread_message*"], true)]
#[case::pinned_name(&["workspace_message", "workspace_message:files"], true)]
#[tokio::test]
async fn a_message_delivery_needs_the_files_key_in_the_homes_request(
	mut scope: Scope,
	#[case] tools: &[&str],
	#[case] admitted: bool,
) {
	let request = requesting(tools);
	let mut identity = who(1);
	identity.request = Some(&request);
	let result = verify(&mut scope, &identity, message().tool()).await;
	assert_eq!(result.is_ok(), admitted, "{result:?}");
}
#[rstest]
#[tokio::test]
async fn a_delivery_named_by_a_pinned_workspace_tool_is_checked_as_its_thread_tool(
	mut scope: Scope,
) {
	// A receiving Node whose Agent pins `workspace_message` (#1008).
	let request = requesting(&["thread_message"]);
	let mut identity = who(1);
	identity.request = Some(&request);
	// The plain key alone does not admit a message with files under either name.
	assert!(
		verify(&mut scope, &identity, "workspace_message")
			.await
			.is_err()
	);
	let request = requesting(&["thread_message*"]);
	identity.request = Some(&request);
	scope.calls.clear();
	verify(&mut scope, &identity, "workspace_message")
		.await
		.unwrap();
	assert_eq!(scope.calls, ["binding", "builtin:thread_message", "task"]);
}

#[rstest]
#[tokio::test]
async fn a_retired_file_share_cannot_stage_a_delivery(mut scope: Scope) {
	assert!(matches!(
		verify(&mut scope, &who(1), "file_share").await,
		Err(Error::Invalid(_))
	));
	assert!(scope.calls.is_empty());
}
#[rstest]
#[tokio::test]
async fn completion_attachments_are_admitted_without_a_requested_tool(mut scope: Scope) {
	// The Home's request names no delivery tool, but a Completion Message needs none (#1019).
	let request = requesting(&["task_create"]);
	let mut identity = who(1);
	identity.request = Some(&request);
	let task = verify(&mut scope, &identity, "completion_attachments")
		.await
		.unwrap();
	assert_eq!(task.id, Uuid::from_u128(2));
	assert_eq!(scope.calls, ["binding", "task"]);
}
#[rstest]
#[tokio::test]
async fn an_unknown_delivery_tool_is_refused_before_the_binding(mut scope: Scope) {
	assert!(matches!(
		verify(&mut scope, &who(1), "task_create").await,
		Err(Error::Invalid(message)) if message == "unknown delivery tool"
	));
	assert!(scope.calls.is_empty());
}
#[rstest]
#[tokio::test]
async fn completion_attachments_need_the_runs_live_binding(mut scope: Scope) {
	scope.binding = None;
	assert!(matches!(
		verify(&mut scope, &who(1), "completion_attachments").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(scope.calls, ["binding"]);
}
#[rstest]
#[tokio::test]
async fn completion_attachments_from_another_admission_are_refused(mut scope: Scope) {
	assert!(matches!(
		verify(&mut scope, &who(9), "completion_attachments").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(scope.calls, ["binding"], "the Task is never read");
}
#[rstest]
#[tokio::test]
async fn completion_attachments_for_another_agents_task_are_refused(mut scope: Scope) {
	scope.task.owner = Some(aidash_domain::agent_subject("aidash://peer", "other", "1"));
	assert!(matches!(
		verify(&mut scope, &who(1), "completion_attachments").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}
#[rstest]
#[tokio::test]
async fn completion_attachments_for_a_finished_task_are_refused(mut scope: Scope) {
	scope.task.status = TaskStatus::Completed;
	assert!(matches!(
		verify(&mut scope, &who(1), "completion_attachments").await,
		Err(Error::Conflict(_))
	));
}
