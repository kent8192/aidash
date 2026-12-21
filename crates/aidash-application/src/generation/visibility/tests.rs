use super::*;
use aidash_domain::entities::{Task, TaskStatus};
use async_trait::async_trait;
use chrono::DateTime;
use rstest::{fixture, rstest};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

#[fixture]
fn job() -> Request {
	crate::generation::test_support::request(1)
}
struct Scope {
	inherited: bool,
	context: Value,
	missing_task: bool,
	task_visible: bool,
	denied: BTreeSet<&'static str>,
	thread_failure: bool,
	calls: Vec<String>,
	decisions: Vec<Resource>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		inherited: false,
		context: json!({"stale":"previous thread"}),
		missing_task: false,
		task_visible: true,
		denied: BTreeSet::new(),
		thread_failure: false,
		calls: vec![],
		decisions: vec![],
	}
}
#[async_trait]
impl GenerationVisibility for Scope {
	fn inherited_lease(&self) -> bool {
		self.inherited
	}
	fn context(&mut self, value: Value) {
		self.calls.push("context".into());
		self.context = value;
	}
	fn resource(&self, kind: &str, id: &str, mut attributes: Value) -> Resource {
		for (key, value) in self.context.as_object().unwrap() {
			attributes
				.as_object_mut()
				.unwrap()
				.entry(key.clone())
				.or_insert_with(|| value.clone());
		}
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.calls.push(format!("thread:{id}"));
		if self.thread_failure {
			return Err(crate::Error::Internal("authority unavailable".into()));
		}
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: id.to_string(),
			attributes: json!({"team":"research","policy_id":"untrusted context"}),
		})
	}
	async fn task(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Task>> {
		self.calls.push(format!("task:{id}:{thread}"));
		Ok((!self.missing_task).then(|| Task {
			id,
			thread_id: thread,
			title: "Task".into(),
			description: String::new(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "alice".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: DateTime::from_timestamp(1000, 0).unwrap(),
		}))
	}
	async fn person_visible_task(&mut self, task: &Task) -> Result<bool> {
		self.calls.push(format!("task_visible:{}", task.id));
		Ok(self.task_visible)
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.calls.push(format!("decide:{action}:{}", resource.id));
		self.decisions.push(resource.clone());
		Ok(!self.denied.contains(action))
	}
}
#[rstest]
#[tokio::test]
async fn local_request_rechecks_task_and_thread_before_generation_disclosure(
	job: Request,
	mut scope: Scope,
) {
	assert!(visible(&mut scope, &job).await.unwrap());
	assert_eq!(
		scope.calls,
		vec![
			"context".into(),
			format!("thread:{}", job.thread_id),
			format!("task:{}:{}", job.task_id, job.thread_id),
			format!("task_visible:{}", job.task_id),
			"context".into(),
			format!("decide:thread.read:{}", job.thread_id),
			format!("decide:generation.read:{}", job.id)
		]
	);
	assert_eq!(
		scope.decisions[1].attributes,
		json!({"policy_id":"policy","root_subject":"alice","task_id":job.task_id,"team":"research"})
	);
	assert!(
		scope
			.decisions
			.iter()
			.all(|resource| resource.attributes.get("stale").is_none())
	);
}
#[rstest]
#[case("missing_task", false)]
#[case("task_visibility", false)]
#[case("thread.read", true)]
#[case("generation.read", true)]
#[tokio::test]
async fn every_current_local_visibility_gate_can_block_a_saved_request(
	job: Request,
	mut scope: Scope,
	#[case] gate: &'static str,
	#[case] thread_decided: bool,
) {
	match gate {
		"missing_task" => scope.missing_task = true,
		"task_visibility" => scope.task_visible = false,
		action => {
			scope.denied.insert(action);
		}
	}
	assert!(!visible(&mut scope, &job).await.unwrap());
	assert_eq!(
		scope
			.calls
			.iter()
			.any(|call| call.starts_with("decide:thread.read:")),
		thread_decided
	);
	if gate != "generation.read" {
		assert!(
			!scope
				.calls
				.iter()
				.any(|call| call.starts_with("decide:generation.read:"))
		);
	}
}
/// The row-only check under the exclusive lock decides everything locally
/// again, because the policy may have changed after the shared lease, and
/// leaves only the walk to other Nodes (`task_visible`) to the earlier check.
#[rstest]
#[case::task("task.read", 1)]
#[case::thread("thread.read", 2)]
#[case::generation("generation.read", 3)]
#[tokio::test]
async fn the_row_check_decides_locally_again_and_never_walks_other_nodes(
	job: Request,
	mut scope: Scope,
	#[case] denied: &'static str,
	#[case] decisions: usize,
) {
	scope.denied.insert(denied);
	assert!(!visible_row(&mut scope, &job).await.unwrap());
	assert_eq!(scope.decisions.len(), decisions);
	assert!(
		!scope
			.calls
			.iter()
			.any(|call| call.starts_with("task_visible:")),
		"{:?}",
		scope.calls
	);
	assert_eq!(scope.decisions[0].kind, "task");
	assert_eq!(scope.decisions[0].attributes["created_by"], "alice");
	scope.denied.clear();
	scope.decisions.clear();
	assert!(visible_row(&mut scope, &job).await.unwrap());
	assert_eq!(scope.decisions.len(), 3);
	scope.missing_task = true;
	assert!(!visible_row(&mut scope, &job).await.unwrap());
}
#[rstest]
#[case::task("task.read", 1)]
#[case::generation("generation.read", 2)]
#[tokio::test]
async fn foreign_request_requires_remote_task_and_generation_read_without_local_rows(
	mut job: Request,
	mut scope: Scope,
	#[case] denied: &'static str,
	#[case] decisions: usize,
) {
	job.home_node = "aidash://home".into();
	job.foreign_intent = Some(serde_json::json!({}));
	scope.denied.insert(denied);
	assert!(!visible(&mut scope, &job).await.unwrap());
	assert_eq!(scope.decisions.len(), decisions);
	assert_eq!(
		scope.decisions[0].id,
		format!("aidash://home/tasks/{}", job.task_id)
	);
	assert_eq!(scope.decisions[0].attributes, json!({}));
	assert!(
		!scope
			.calls
			.iter()
			.any(|call| call.starts_with("thread:") || call.starts_with("task:"))
	);
}
#[rstest]
#[tokio::test]
async fn inherited_worker_context_survives_foreign_generation_visibility(
	mut job: Request,
	mut scope: Scope,
) {
	job.home_node = "aidash://home".into();
	job.foreign_intent = Some(serde_json::json!({}));
	scope.inherited = true;
	scope.context = json!({"thread_id":job.thread_id,"team":"leased"});
	assert!(visible(&mut scope, &job).await.unwrap());
	assert_eq!(
		scope.calls,
		vec![
			format!("decide:task.read:aidash://home/tasks/{}", job.task_id),
			format!("decide:generation.read:{}", job.id)
		]
	);
	assert_eq!(scope.decisions[1].attributes["team"], "leased");
}
#[rstest]
#[tokio::test]
async fn authority_lookup_failure_keeps_its_error_and_never_discloses_request(
	job: Request,
	mut scope: Scope,
) {
	scope.thread_failure = true;
	assert!(
		matches!(visible(&mut scope,&job).await,Err(crate::Error::Internal(message)) if message=="authority unavailable")
	);
	assert!(scope.decisions.is_empty());
}
#[rstest]
fn portable_request_omits_internal_foreign_intent_and_credential_from_json(mut job: Request) {
	job.foreign_intent = Some(json!({"internal":"private"}));
	let json = serde_json::to_value(&job).unwrap();
	assert!(json.get("foreign_intent").is_none());
	assert!(json.get("credential_id").is_none());
	assert_eq!(json["policy_revision"], 7);
	assert_eq!(json["status"], "ACTIVE");
}

#[rstest]
#[case("missing_task")]
#[case("task_visibility")]
#[case("thread.read")]
#[case("generation.read")]
#[tokio::test]
async fn native_local_reader_keeps_local_task_authority_even_with_a_home_marker(
	mut job: Request,
	mut scope: Scope,
	#[case] gate: &'static str,
) {
	job.home_node = "aidash://peer".into();
	job.foreign_intent = Some(serde_json::json!({}));
	match gate {
		"missing_task" => scope.missing_task = true,
		"task_visibility" => scope.task_visible = false,
		action => {
			scope.denied.insert(action);
		}
	}
	assert!(!local_visible(&mut scope, &job).await.unwrap());
	assert!(scope.calls.contains(&format!("thread:{}", job.thread_id)));
	assert!(
		scope
			.calls
			.contains(&format!("task:{}:{}", job.task_id, job.thread_id))
	);
}
