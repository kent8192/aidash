use super::*;
use crate::ports::authorization::worker_tasks::WorkerTaskScope;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, RunPhase, TaskStatus,
	generation::requests::Request,
	identity::execution::{ExecutionGrant, ExecutionPrincipal},
	policy::Resource,
};
use aidash_domain::{
	coordination::{self, task::TaskRefusal},
	tool::ReceiptRefusal,
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::json;
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
/// The Task refusal of a call that ran nothing.
fn refusal(error: &Error) -> &TaskRefusal {
	let Error::ToolRefused(refusal) = error else {
		panic!("not a tool refusal: {error:?}");
	};
	let ReceiptRefusal::Coordination(coordination::Refusal::Task(refusal)) = refusal.as_ref()
	else {
		panic!("not a Task refusal: {refusal:?}");
	};
	refusal
}

#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: id(1),
		task_id: id(2),
		thread_id: id(3),
		home_node: "aidash://local/brave-otter-k3m9q2xa".into(),
		agent_id: "producer".into(),
		agent_version: "1".into(),
		phase: RunPhase::Ready,
		control: RunControl::Active,
		step: 0,
		revision: 5,
		observed_input_seq: 0,
		ledger_worker_ready: false,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: Utc::now(),
	}
}
fn input() -> NewTask {
	NewTask {
		task_model: None,
		title: "child".into(),
		description: "delegated work".into(),
		goal: None,
		requirements: json!({"preserved":true}),
		dependencies: vec![id(2)],
		parent_id: Some(id(2)),
	}
}
fn agent() -> EntityRef {
	EntityRef {
		id: "coordinator".into(),
		version: "1".into(),
	}
}
fn delegated() -> Delegation {
	Delegation {
		task_id: id(4),
		node_id: "aidash://local/brave-otter-k3m9q2xa".into(),
		agent_id: "coordinator".into(),
		agent_version: "1".into(),
	}
}
fn generated() -> Request {
	Request {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: id(9),
		tenant: "tenant".into(),
		policy_id: "policy".into(),
		policy_revision: 3,
		task_id: id(4),
		home_node: "aidash://local/brave-otter-k3m9q2xa".into(),
		foreign_intent: None,
		prepared: false,
		grant_id: None,
		admission_id: None,
		thread_id: id(3),
		credential_id: id(8),
		root_subject: "root".into(),
		subject_chain: vec!["root".into(), "producer".into()],
		agent_id: "generated".into(),
		agent_version: "1".into(),
		definition: json!({}),
		status: aidash_domain::generation::lifecycle::GenerationRequestStatus::PendingApproval,
		reason: "reason".into(),
		depth: 1,
		quota_released: false,
		expires_at: Utc::now(),
		created_at: Utc::now(),
	}
}
struct Scope {
	node: String,
	principal: ExecutionPrincipal,
	subjects: Vec<String>,
	thread: Option<Uuid>,
	subnode_members: Option<Vec<EntityRef>>,
	task: Task,
	origin: CreatedTaskOrigin,
	grant: Option<ExecutionGrant>,
	assignment: Assignment,
	calls: Vec<&'static str>,
	outputs: Vec<(Uuid, Uuid, String, Uuid)>,
	creations: Vec<(Uuid, serde_json::Value, String, String)>,
	origin_writes: Vec<(Uuid, Uuid)>,
	decisions: Vec<(Resource, String)>,
	denied: Option<&'static str>,
	fail: Option<&'static str>,
	/// The Run that created the Task, as `authorization_task_origins` says.
	source_run: Option<Uuid>,
	/// What reading the Run's own Task answers in place of the Task.
	own_read: Option<Result<OwnTaskRefusal>>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		node: "aidash://local".into(),
		principal: ExecutionPrincipal {
			tenant: "tenant".into(),
			subject: "root".into(),
			credential_id: id(8),
		},
		subjects: vec!["root".into(), "producer".into()],
		thread: Some(id(3)),
		subnode_members: None,
		task: Task {
			id: id(4),
			thread_id: id(3),
			title: "saved child".into(),
			description: "saved description".into(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "producer".into(),
			dependencies: vec![],
			parent_id: Some(id(2)),
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: Utc::now(),
		},
		origin: CreatedTaskOrigin {
			source_run_id: id(1),
			authority: TaskOrigin {
				tenant: "tenant".into(),
				root_subject: "root".into(),
				subject_chain: vec!["root".into(), "producer".into()],
			},
		},
		grant: None,
		assignment: Assignment::Existing {
			delegation: delegated(),
		},
		calls: vec![],
		outputs: vec![],
		creations: vec![],
		origin_writes: vec![],
		decisions: vec![],
		denied: None,
		fail: None,
		source_run: None,
		own_read: None,
	}
}
impl Scope {
	fn touch(&mut self, call: &'static str) -> Result<()> {
		self.calls.push(call);
		if self.fail == Some(call) {
			return Err(Error::Port(Box::new(std::io::Error::other(call))));
		}
		if self.denied == Some(call) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	fn resource(&self, kind: &str, value: Uuid, attributes: serde_json::Value) -> Resource {
		Resource {
			tenant: self.principal.tenant.clone(),
			kind: kind.into(),
			id: value.to_string(),
			attributes,
		}
	}
	fn grant(&self) -> ExecutionGrant {
		ExecutionGrant {
			run_id: id(7),
			task_id: id(4),
			thread_id: id(3),
			tenant: "tenant".into(),
			credential_id: id(8),
			root_subject: "root".into(),
			subject_chain: vec![
				"root".into(),
				"producer".into(),
				aidash_domain::agent_subject(
					"aidash://local/brave-otter-k3m9q2xa",
					"coordinator",
					"1",
				),
			],
		}
	}
}
#[async_trait]
impl WorkerTaskScope for Scope {
	async fn subnode_members(&mut self, _: Uuid) -> Result<Option<Vec<EntityRef>>> {
		Ok(self.subnode_members.clone())
	}
	fn node_id(&self) -> &str {
		&self.node
	}
	fn identity(&self) -> ExecutionPrincipal {
		self.principal.clone()
	}
	fn subjects(&self) -> &[String] {
		&self.subjects
	}
	async fn task_thread(&mut self, task: Uuid) -> Result<Option<Uuid>> {
		assert_eq!(task, self.task.id);
		self.touch("task_thread")?;
		Ok(self.thread)
	}
	async fn assign(
		&mut self,
		task: Uuid,
		policy: &str,
		reason: &str,
		_: Option<&[EntityRef]>,
		_: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<Assignment> {
		assert_eq!(task, self.task.id);
		assert_eq!(policy, "policy");
		assert_eq!(reason, "reason");
		self.touch("assign")?;
		Ok(self.assignment.clone())
	}
	async fn record_output(&mut self, source: &RunMetadata, kind: &str, value: Uuid) -> Result<()> {
		self.touch(match kind {
			"task" => "output.task",
			"delegated_task" => "output.delegated_task",
			"generation" => "output.generation",
			_ => panic!("unknown output"),
		})?;
		self.outputs
			.push((source.id, source.thread_id, kind.into(), value));
		Ok(())
	}
	async fn thread(&mut self, value: Uuid) -> Result<Resource> {
		assert_eq!(value, id(3));
		self.touch("thread")?;
		Ok(self.resource("thread", value, json!({"owner":"saved-owner"})))
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		assert_eq!(resource.tenant, "tenant");
		self.decisions.push((resource.clone(), action.into()));
		self.touch(match action {
			"task.create" => "task.create",
			"task.read" => "task.read",
			"task.delegate" => "task.delegate",
			_ => panic!("unexpected policy action"),
		})
	}
	async fn related_tasks(&mut self, thread: Uuid, input: &NewTask) -> Result<()> {
		assert_eq!(thread, id(3));
		assert_eq!(input.dependencies, vec![id(2)]);
		assert_eq!(input.parent_id, Some(id(2)));
		self.touch("related")
	}
	async fn create_task(
		&mut self,
		thread: Uuid,
		input: &NewTask,
		creator: &str,
		key: &str,
	) -> Result<Task> {
		self.touch("create")?;
		self.creations.push((
			thread,
			serde_json::to_value(input).unwrap(),
			creator.into(),
			key.into(),
		));
		Ok(self.task.clone())
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.touch("task_resource")?;
		Ok(self.resource(
			"task",
			task.id,
			json!({"created_by":task.created_by,"thread_id":task.thread_id}),
		))
	}
	async fn insert_origin(&mut self, task: Uuid, source: Uuid) -> Result<()> {
		self.touch("insert_origin")?;
		self.origin_writes.push((task, source));
		Ok(())
	}
	async fn created_origin(&mut self, task: Uuid) -> Result<CreatedTaskOrigin> {
		assert_eq!(task, self.task.id);
		self.touch("origin")?;
		Ok(self.origin.clone())
	}
	async fn task_read(&mut self, task: Uuid) -> Result<Task> {
		assert_eq!(task, self.task.id);
		self.touch("task_read")?;
		Ok(self.task.clone())
	}
	async fn task_source_run(&mut self, task: Uuid) -> Result<Option<Uuid>> {
		assert_eq!(task, self.task.id);
		Ok(self.source_run)
	}
	async fn own_task_read(
		&mut self,
		task: Uuid,
	) -> Result<std::result::Result<Task, OwnTaskRefusal>> {
		assert_eq!(task, self.task.id);
		self.touch("task_read")?;
		match self.own_read.take() {
			Some(refusal) => refusal.map(Err),
			None => Ok(Ok(self.task.clone())),
		}
	}
	async fn execution_grant(&mut self, task: Uuid) -> Result<Option<ExecutionGrant>> {
		assert_eq!(task, self.task.id);
		self.touch("grant")?;
		Ok(self.grant.clone())
	}
	async fn delegate(&mut self, task: Uuid, reference: &EntityRef) -> Result<Delegation> {
		assert_eq!(task, self.task.id);
		assert_eq!(*reference, agent());
		self.touch("delegate")?;
		Ok(delegated())
	}
}
#[rstest]
#[case::existing(false)]
#[case::generated(true)]
#[tokio::test]
async fn assignment_records_every_output_before_returning_it(
	mut scope: Scope,
	run: RunMetadata,
	#[case] generate: bool,
) {
	if generate {
		scope.assignment = Assignment::Generated {
			generation: Box::new(generated()),
		};
	}
	let expected = serde_json::to_value(&scope.assignment).unwrap();
	let output = assign(&mut scope, &run, id(4), "policy", "reason", None)
		.await
		.unwrap();
	assert_eq!(serde_json::to_value(output).unwrap(), expected);
	let mut expected = vec![(id(1), id(3), "task".into(), id(4))];
	if generate {
		expected.push((id(1), id(3), "generation".into(), id(9)));
	}
	assert_eq!(scope.outputs, expected);
	assert_eq!(
		scope.calls.last(),
		Some(&if generate {
			"output.generation"
		} else {
			"output.task"
		})
	);
}
#[rstest]
#[case::missing_assign(None, false)]
#[case::foreign_assign(Some(id(99)), false)]
#[case::missing_delegate(None, true)]
#[case::foreign_delegate(Some(id(99)), true)]
#[tokio::test]
async fn worker_effects_cannot_target_tasks_outside_the_source_thread(
	mut scope: Scope,
	run: RunMetadata,
	#[case] thread: Option<Uuid>,
	#[case] delegation: bool,
) {
	scope.thread = thread;
	let denied = if delegation {
		matches!(
			delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await,
			Err(error) if *refusal(&error) == TaskRefusal::NotVisible
		)
	} else {
		matches!(
			assign(&mut scope, &run, id(4), "policy", "reason", None).await,
			Err(error) if *refusal(&error) == TaskRefusal::NotVisible
		)
	};
	assert!(denied);
	assert_eq!(scope.calls, vec!["task_thread"]);
	assert!(scope.outputs.is_empty());
}
#[rstest]
#[case::thread("task_thread")]
#[case::assignment("assign")]
#[case::task_journal("output.task")]
#[case::generation_journal("output.generation")]
#[tokio::test]
async fn assignment_faults_do_not_disclose_a_partial_assignment(
	mut scope: Scope,
	run: RunMetadata,
	#[case] fail: &'static str,
) {
	scope.assignment = Assignment::Generated {
		generation: Box::new(generated()),
	};
	scope.fail = Some(fail);
	let Error::Port(error) = assign(&mut scope, &run, id(4), "policy", "reason", None)
		.await
		.err()
		.unwrap()
	else {
		panic!("expected adapter fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		fail
	);
	assert_eq!(scope.calls.last(), Some(&fail));
}
#[rstest]
#[tokio::test]
async fn a_child_task_retains_the_final_delegated_creator_key_and_producer(
	mut scope: Scope,
	run: RunMetadata,
) {
	let output = create_task(&mut scope, &run, "run:1:call:original", &input())
		.await
		.unwrap();
	assert_eq!(output.id, id(4));
	assert_eq!(
		scope.creations,
		vec![(
			id(3),
			serde_json::to_value(input()).unwrap(),
			"producer".into(),
			"run:1:call:original".into()
		)]
	);
	assert_eq!(scope.outputs, vec![(id(1), id(3), "task".into(), id(4))]);
	assert_eq!(scope.origin_writes, vec![(id(4), id(1))]);
	assert_eq!(scope.decisions[0].0.attributes["owner"], "saved-owner");
	assert_eq!(scope.decisions[1].0.attributes["created_by"], "producer");
	assert_eq!(
		scope.calls,
		vec![
			"thread",
			"task.create",
			"related",
			"create",
			"task_resource",
			"task.read",
			"output.task",
			"insert_origin",
			"origin"
		]
	);
}
#[rstest]
#[tokio::test]
async fn an_empty_delegated_chain_is_rejected_after_related_task_authority(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.subjects.clear();
	assert!(matches!(
		create_task(&mut scope, &run, "key", &input()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(scope.calls, vec!["thread", "task.create", "related"]);
	assert!(scope.creations.is_empty());
	assert!(scope.origin_writes.is_empty());
}
#[rstest]
#[case::producer("producer")]
#[case::tenant("tenant")]
#[case::root("root")]
#[case::chain("chain")]
#[tokio::test]
async fn retries_cannot_rebind_an_existing_child_task_origin(
	mut scope: Scope,
	run: RunMetadata,
	#[case] different: &str,
) {
	match different {
		"producer" => scope.origin.source_run_id = id(99),
		"tenant" => scope.origin.authority.tenant = "other".into(),
		"root" => scope.origin.authority.root_subject = "other".into(),
		"chain" => scope.origin.authority.subject_chain.push("other".into()),
		_ => panic!("unknown fence"),
	};
	let error = create_task(&mut scope, &run, "key", &input())
		.await
		.err()
		.unwrap();
	assert_eq!(*refusal(&error), TaskRefusal::OriginDiffers);
	assert_eq!(scope.calls.last(), Some(&"origin"));
	assert_eq!(scope.origin_writes, vec![(id(4), id(1))]);
}
#[rstest]
#[case::creation("task.create",vec!["thread","task.create"])]
#[case::disclosure("task.read",vec!["thread","task.create","related","create","task_resource","task.read"])]
#[tokio::test]
async fn child_task_creation_and_returned_record_are_both_authorized(
	mut scope: Scope,
	run: RunMetadata,
	#[case] denied: &'static str,
	#[case] calls: Vec<&'static str>,
) {
	scope.denied = Some(denied);
	assert!(matches!(
		create_task(&mut scope, &run, "key", &input()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(scope.calls, calls);
	assert!(scope.outputs.is_empty());
	assert!(scope.origin_writes.is_empty());
}
#[rstest]
#[case::thread("thread")]
#[case::creation_policy("task.create")]
#[case::related("related")]
#[case::insert("create")]
#[case::resource("task_resource")]
#[case::disclosure_policy("task.read")]
#[case::output("output.task")]
#[case::origin_write("insert_origin")]
#[case::origin_read("origin")]
#[tokio::test]
async fn child_task_faults_keep_their_identity_and_stop_before_disclosure(
	mut scope: Scope,
	run: RunMetadata,
	#[case] fail: &'static str,
) {
	scope.fail = Some(fail);
	let Error::Port(error) = create_task(&mut scope, &run, "key", &input())
		.await
		.err()
		.unwrap()
	else {
		panic!("expected adapter fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		fail
	);
	assert_eq!(scope.calls.last(), Some(&fail));
}
#[rstest]
#[tokio::test]
async fn worker_delegation_remains_local_and_denies_foreign_nodes_before_task_io(
	mut scope: Scope,
	run: RunMetadata,
) {
	assert!(matches!(
		delegate(&mut scope, &run, id(4), "aidash://other", &agent()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.calls.is_empty());
	assert!(scope.decisions.is_empty());
}
#[rstest]
#[tokio::test]
async fn a_matching_existing_grant_returns_the_original_delegation_without_readmitting(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.grant = Some(scope.grant());
	let result = delegate(&mut scope, &run, id(4), &run.home_node, &agent())
		.await
		.unwrap();
	assert_eq!(result.task_id, id(4));
	assert_eq!(result.agent_id, "coordinator");
	assert_eq!(result.agent_version, "1");
	assert_eq!(result.node_id, "aidash://local/brave-otter-k3m9q2xa");
	assert!(!scope.calls.contains(&"delegate"));
	assert_eq!(
		scope.outputs,
		vec![(id(1), id(3), "delegated_task".into(), id(4))]
	);
	assert_eq!(
		scope.calls,
		vec![
			"task_thread",
			"task_read",
			"task_resource",
			"task.delegate",
			"grant",
			"output.delegated_task"
		]
	);
}
#[rstest]
#[case::chain(true)]
#[case::credential(false)]
#[tokio::test]
async fn an_existing_grant_cannot_hide_changed_delegation_authority(
	mut scope: Scope,
	run: RunMetadata,
	#[case] chain: bool,
) {
	let mut grant = scope.grant();
	if chain {
		grant.subject_chain.push("other".into());
	} else {
		grant.credential_id = id(99);
	}
	scope.grant = Some(grant);
	let error = delegate(&mut scope, &run, id(4), &run.home_node, &agent())
		.await
		.err()
		.unwrap();
	assert_eq!(*refusal(&error), TaskRefusal::DelegatedUnderOtherAuthority);
	assert_eq!(scope.calls.last(), Some(&"grant"));
	assert!(!scope.calls.contains(&"delegate"));
}
#[rstest]
#[tokio::test]
async fn fresh_delegation_reuses_local_admission_only_after_task_authority(
	mut scope: Scope,
	run: RunMetadata,
) {
	let result = delegate(&mut scope, &run, id(4), &run.home_node, &agent())
		.await
		.unwrap();
	assert_eq!(result.task_id, id(4));
	assert_eq!(
		scope.outputs,
		vec![(id(1), id(3), "delegated_task".into(), id(4))]
	);
	assert_eq!(
		scope.calls,
		vec![
			"task_thread",
			"task_read",
			"task_resource",
			"task.delegate",
			"grant",
			"delegate",
			"output.delegated_task"
		]
	);
	assert_eq!(scope.decisions[0].0.attributes["created_by"], "producer");
}
#[rstest]
#[tokio::test]
async fn delegation_denial_precedes_grant_presence_or_any_external_effect(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.grant = Some(scope.grant());
	scope.denied = Some("task.delegate");
	assert!(matches!(
		delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		scope.calls,
		vec!["task_thread", "task_read", "task_resource", "task.delegate"]
	);
	assert!(!scope.calls.contains(&"grant"));
}
#[rstest]
#[case::thread("task_thread")]
#[case::task("task_read")]
#[case::resource("task_resource")]
#[case::policy("task.delegate")]
#[case::grant("grant")]
#[case::admission("delegate")]
#[tokio::test]
async fn delegation_faults_do_not_become_successful_retry_replies(
	mut scope: Scope,
	run: RunMetadata,
	#[case] fail: &'static str,
) {
	scope.fail = Some(fail);
	let Error::Port(error) = delegate(&mut scope, &run, id(4), &run.home_node, &agent())
		.await
		.err()
		.unwrap()
	else {
		panic!("expected adapter fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		fail
	);
	assert_eq!(scope.calls.last(), Some(&fail));
}

#[rstest]
#[tokio::test]
async fn subnode_delegation_stays_within_current_members(mut scope: Scope, run: RunMetadata) {
	let caller = EntityRef {
		id: run.agent_id.clone(),
		version: run.agent_version.clone(),
	};
	scope.subnode_members = Some(vec![caller.clone()]);
	assert!(matches!(
		delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await,
		Err(error) if *refusal(&error) == TaskRefusal::DelegationTargetNotMember
	));
	assert!(scope.calls.is_empty());
	scope.subnode_members = Some(vec![caller, agent()]);
	assert!(
		delegate(&mut scope, &run, id(4), &run.home_node, &agent())
			.await
			.is_ok()
	);
	scope.subnode_members = Some(vec![]);
	assert!(matches!(
		create_task(&mut scope, &run, "key", &input()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}

/// #1058 decisions 1 and 7: a refusal of the Run's own Task names what refused
/// and says retrying will not change it.
#[rstest]
#[case::policy(
	OwnTaskRefusal::Policy,
	"the task.read policy refuses task 00000000-0000-0000-0000-000000000004"
)]
#[case::read(
	OwnTaskRefusal::Read(Some(ReadBlock::Source { kind: "message".into(), id: id(42) })),
	"a read it depends on is refused: message 00000000-0000-0000-0000-00000000002a"
)]
#[case::definition(
	OwnTaskRefusal::Read(Some(ReadBlock::Definition(agent()))),
	"a read it depends on is refused: definition coordinator@1"
)]
#[tokio::test]
async fn a_refusal_of_the_runs_own_task_names_what_refused(
	mut scope: Scope,
	run: RunMetadata,
	#[case] own: OwnTaskRefusal,
	#[case] reason: &str,
) {
	scope.source_run = Some(run.id);
	scope.own_read = Some(Ok(own));
	let Err(error) = delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await else {
		panic!("the Run's own Task must be refused with its reason");
	};
	let TaskRefusal::OwnTaskUnreadable { task, words } = refusal(&error) else {
		panic!("{error:?}");
	};
	assert_eq!(*task, id(4));
	assert!(words.contains(reason), "{words}");
	assert_eq!(scope.calls, vec!["task_thread", "task_read"]);
}
/// #1058 decision 7: another Node that did not answer is not a refusal; the
/// Run hears that it could not be confirmed and may try again.
#[rstest]
#[tokio::test]
async fn a_silent_node_leaves_the_runs_own_task_unconfirmed(mut scope: Scope, run: RunMetadata) {
	scope.source_run = Some(run.id);
	scope.own_read = Some(Err(Error::NodeUnreachable {
		node: "aidash://peer".into(),
		after_effect: false,
	}));
	let error = delegate(&mut scope, &run, id(4), &run.home_node, &agent())
		.await
		.unwrap_err();
	let text = error.to_string();
	assert!(
		matches!(error, Error::NodeUnreachable { ref node, after_effect: false } if node == "aidash://peer")
	);
	assert!(text.contains("could not be reached to confirm"), "{text}");
	assert!(text.contains("Try again"), "{text}");
}
/// #1058 decision 1: a Task another Run created keeps the single text, so the
/// model cannot probe for it.
#[rstest]
#[case::other_run(Some(id(99)))]
#[case::no_origin(None)]
#[tokio::test]
async fn a_task_of_another_run_keeps_the_single_text(
	mut scope: Scope,
	run: RunMetadata,
	#[case] source: Option<Uuid>,
) {
	scope.source_run = source;
	scope.denied = Some("task_read");
	let Err(error) = delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await else {
		panic!("another Run's Task must be refused");
	};
	assert_eq!(*refusal(&error), TaskRefusal::NotVisible);
}

/// #1058: a refused read another Run recorded is named by kind only; its id is
/// not the calling Run's to learn.
#[rstest]
#[case::source(
	ReadBlock::Source { kind: "message".into(), id: id(42) },
	"a message read by another Run this task depends on is refused"
)]
#[case::definition(
	ReadBlock::Definition(agent()),
	"a definition read by another Run this task depends on is refused"
)]
#[tokio::test]
async fn a_refused_read_of_another_run_names_no_id(
	mut scope: Scope,
	run: RunMetadata,
	#[case] block: ReadBlock,
	#[case] reason: &str,
) {
	scope.source_run = Some(run.id);
	scope.own_read = Some(Ok(OwnTaskRefusal::OtherRunRead(Some(block))));
	let Err(error) = delegate(&mut scope, &run, id(4), &run.home_node, &agent()).await else {
		panic!("the Run's own Task must be refused with its reason");
	};
	let TaskRefusal::OwnTaskUnreadable { words, .. } = refusal(&error) else {
		panic!("{error:?}");
	};
	assert!(words.contains(reason), "{words}");
	assert!(!words.contains(&id(42).to_string()), "{words}");
	assert!(!words.contains("coordinator"), "{words}");
}
