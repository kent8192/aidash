use super::*;
use crate::ports::authorization::ExecutionGrantSession;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::execution::{ExecutionPrincipal, TaskOrigin},
	policy::{PolicyBundle, Resource},
	registry::Entry,
};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::{Value, json};
struct Scope {
	task: Option<Task>,
	entry: Entry,
	bundle: PolicyBundle,
	identity: ExecutionPrincipal,
	subjects: Vec<String>,
	context: Value,
	calls: Vec<String>,
	fail: Option<&'static str>,
	deny: Option<&'static str>,
	active: bool,
	origin: Option<TaskOrigin>,
	remote: Option<TaskOrigin>,
	federated: bool,
	plan_admissions: Vec<bool>,
	mapping: bool,
	grants: Vec<ExecutionGrant>,
	claim_args: Option<(i64, String)>,
	bound_origin: Option<(Uuid, Uuid, Uuid)>,
}
impl Scope {
	fn new() -> Self {
		let subject = qualified_agent(&node(), "agent", "1.0.0");
		let task = Task {
			id: Uuid::from_u128(1),
			thread_id: Uuid::from_u128(2),
			title: "task".into(),
			description: String::new(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "root".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 7,
			created_at: chrono::Utc::now(),
		};
		Self{task:Some(task),entry:serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{},"description":{},"config":{"exposure":{"version":"deferred@1"},"instructions":"Fixture","bindings":[],"remove_default":[],"model":{"id":"model","version":"1.0.0"}}})).unwrap(),bundle:serde_json::from_value(json!({"tenant":"tenant","subjects":{subject:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"delegated_by":null}}})).unwrap(),identity:ExecutionPrincipal{tenant:"tenant".into(),subject:"root".into(),credential_id:Uuid::from_u128(4)},subjects:vec!["root".into()],context:json!({}),calls:vec![],fail:None,deny:None,active:true,origin:None,remote:None,federated:false,plan_admissions:vec![],mapping:false,grants:vec![],claim_args:None,bound_origin:None}
	}
	fn call(&mut self, name: &str) -> Result<()> {
		self.calls.push(name.into());
		if self.fail == Some(name) {
			return Err(Error::Port(Box::new(std::io::Error::other(
				"admission adapter fault",
			))));
		}
		if self.deny == Some(name) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
}
#[async_trait]
impl ExecutionGrantSession for Scope {
	fn identity(&self) -> ExecutionPrincipal {
		self.identity.clone()
	}
	fn subjects(&self) -> &[String] {
		&self.subjects
	}
	fn set_subjects(&mut self, s: Vec<String>) {
		self.subjects = s;
	}
	fn select_worker(&mut self, _: Uuid, _: Option<bool>) {
		panic!("admission does not select a running worker");
	}
	async fn refresh(&mut self, _: Uuid) -> Result<()> {
		panic!("admission does not refresh a running worker");
	}
	async fn required_grant(&mut self, _: Uuid) -> Result<ExecutionGrant> {
		panic!("admission does not read a grant before claim");
	}
	async fn optional_grant(&mut self, _: Uuid) -> Result<Option<ExecutionGrant>> {
		panic!("admission does not read a grant before claim");
	}
	async fn local_origin(&mut self, _: Uuid) -> Result<Option<TaskOrigin>> {
		self.call("local_origin")?;
		Ok(self.origin.clone())
	}
	async fn remote_origin(&mut self, _: Uuid) -> Result<Option<TaskOrigin>> {
		self.call("remote_origin")?;
		Ok(self.remote.clone())
	}
	async fn federated_origin(&mut self, _: Uuid) -> Result<bool> {
		self.call("federated_origin")?;
		Ok(self.federated)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.call("thread")?;
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: id.to_string(),
			attributes: json!({"thread":"context"}),
		})
	}
	fn set_context(&mut self, c: Value) {
		self.context = c;
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		self.call(action)
	}
}
#[async_trait]
impl ExecutionAdmissionSession for Scope {
	async fn subnode_admission(&mut self, _: &Task, _: &EntityRef) -> Result<()> {
		Ok(())
	}
	async fn bindings(
		&mut self,
		_task_model: Option<&aidash_domain::TaskModel>,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let _: aidash_domain::registry::bindings::AgentBindings =
			serde_json::from_value(entry.config.clone())?;
		Ok(crate::test_support::resolve(
			self.node_id(),
			entry,
			false,
			vec![],
		))
	}
	fn node_id(&self) -> &str {
		"aidash://node"
	}
	async fn thread_node(&mut self, _: Uuid) -> Result<aidash_domain::nodes::NodeAddress> {
		Ok(node())
	}
	fn bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	async fn task(&mut self, _: Uuid) -> Result<Option<Task>> {
		self.call("task")?;
		Ok(self.task.clone())
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.call("task_resource")?;
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "task".into(),
			id: task.id.to_string(),
			attributes: json!({}),
		})
	}
	async fn require_live_agent(&mut self, _: Uuid, _: &EntityRef) -> Result<()> {
		self.call("live_agent")
	}
	async fn executable_entry(&mut self, _: &EntityRef) -> Result<Entry> {
		self.call("entry")?;
		Ok(self.entry.clone())
	}
	async fn active_installation(&mut self, _: &Entry) -> Result<bool> {
		self.call("active")?;
		Ok(self.active)
	}
	async fn check_pinned_installation(&mut self, _: &Entry) -> Result<()> {
		self.call("pinned")
	}
	async fn prepare_thread(&mut self, _: &Task, _: &AgentConfig, _: &str) -> Result<Option<Uuid>> {
		self.call("prepare_thread")?;
		Ok(Some(Uuid::from_u128(8)))
	}
	async fn claim(
		&mut self,
		task: &Task,
		revision: i64,
		subject: &str,
		_: &Entry,
		_: &aidash_domain::registry::bindings::BindingSnapshot,
	) -> Result<Task> {
		self.call("claim")?;
		self.claim_args = Some((revision, subject.into()));
		let mut task = task.clone();
		task.status = TaskStatus::Claimed;
		task.owner = Some(subject.into());
		Ok(task)
	}
	async fn claim_external(
		&mut self,
		task: &Task,
		revision: i64,
		owner: &str,
		_: &Entry,
		_: &ExternalAgentSnapshot,
	) -> Result<Task> {
		self.call("claim_external")?;
		self.claim_args = Some((revision, owner.into()));
		let mut task = task.clone();
		task.status = TaskStatus::Claimed;
		task.owner = Some(owner.into());
		Ok(task)
	}
	async fn claimed_run(&mut self, _: Uuid) -> Result<Uuid> {
		self.call("run")?;
		Ok(Uuid::from_u128(3))
	}
	async fn persist_grant(&mut self, g: &ExecutionGrant) -> Result<()> {
		self.call("grant")?;
		self.grants.push(g.clone());
		Ok(())
	}
	async fn admit_plan_connections(
		&mut self,
		g: &ExecutionGrant,
		_: &aidash_domain::registry::bindings::BindingSnapshot,
		federated: bool,
	) -> Result<()> {
		assert_eq!(self.grants.last(), Some(g));
		self.call("plan")?;
		self.plan_admissions.push(federated);
		Ok(())
	}
	async fn dashboard_origin(&mut self, credential: Uuid) -> Result<Option<(Uuid, Uuid)>> {
		assert_eq!(credential, self.identity.credential_id);
		self.call("mapping")?;
		Ok(self
			.mapping
			.then_some((Uuid::from_u128(5), Uuid::from_u128(6))))
	}
	async fn persist_dashboard_origin(
		&mut self,
		run: Uuid,
		identity: Uuid,
		mapping: Uuid,
	) -> Result<()> {
		self.call("dashboard_origin")?;
		self.bound_origin = Some((run, identity, mapping));
		Ok(())
	}
	async fn admit_thread(
		&mut self,
		_: &Task,
		run: Uuid,
		thread: Option<Uuid>,
		_: &AgentConfig,
		_: &str,
	) -> Result<()> {
		assert_eq!(run, Uuid::from_u128(3));
		assert_eq!(thread, Some(Uuid::from_u128(8)));
		self.call("admit_thread")
	}
	async fn local_delegation(&mut self, task: Uuid, agent: &EntityRef) -> Result<Delegation> {
		self.call("delegation")?;
		Ok(Delegation {
			task_id: task,
			node_id: node().to_string(),
			agent_id: agent.id.clone(),
			agent_version: agent.version.clone(),
		})
	}
	async fn delegation_event(&mut self, thread: Uuid, _: &Delegation) -> Result<()> {
		assert_eq!(thread, Uuid::from_u128(2));
		self.call("event")
	}
}
fn agent() -> EntityRef {
	EntityRef {
		id: "agent".into(),
		version: "1.0.0".into(),
	}
}
#[rstest]
#[case(None, false)]
#[case(Some(3), true)]
#[tokio::test]
async fn admitted_task_retains_credential_chain_revision_and_browser_origin(
	#[case] revision: Option<i64>,
	#[case] browser: bool,
) {
	let mut s = Scope::new();
	s.mapping = browser;
	s.origin = Some(TaskOrigin {
		tenant: "tenant".into(),
		root_subject: "root".into(),
		subject_chain: vec!["root".into(), "delegator".into()],
	});
	let task = admit(&mut s, Uuid::from_u128(1), revision, &agent(), false)
		.await
		.unwrap();
	let qualified = qualified_agent(&node(), "agent", "1.0.0");
	assert_eq!(task.status, TaskStatus::Claimed);
	assert_eq!(
		s.claim_args,
		Some((revision.unwrap_or(7), qualified.clone()))
	);
	assert_eq!(
		s.grants,
		vec![ExecutionGrant {
			run_id: Uuid::from_u128(3),
			task_id: Uuid::from_u128(1),
			thread_id: Uuid::from_u128(2),
			tenant: "tenant".into(),
			credential_id: Uuid::from_u128(4),
			root_subject: "root".into(),
			subject_chain: vec!["root".into(), "delegator".into(), qualified]
		}]
	);
	assert_eq!(s.context, json!({"thread":"context"}));
	assert_eq!(
		s.bound_origin,
		browser.then_some((Uuid::from_u128(3), Uuid::from_u128(5), Uuid::from_u128(6)))
	);
	let position = |name: &str| s.calls.iter().position(|call| call == name).unwrap();
	assert!(position("prepare_thread") < position("claim"));
	assert!(position("grant") < position("plan"));
	assert!(position("plan") < position("admit_thread"));
	assert_eq!(s.plan_admissions, [false]);
	assert_eq!(
		s.calls
			.iter()
			.filter(|c| c.as_str() == "thread.read")
			.count(),
		2
	);
}
/// The Task must name the seat as its executor, because the Run's Home compares
/// every later claim, transition and completion with `executor_subject`. The
/// grant still carries only the requester's chain (ADR 0252 §1).
#[tokio::test]
async fn an_external_seat_owns_its_task_without_joining_the_subject_chain() {
	let mut s = Scope::new();
	s.entry = serde_json::from_value(json!({
		"id":"claude-ext","version":"1.0.0","kind":"external_agent","name":{},"description":{},
		"config":{"harness":"claude_code"}
	}))
	.unwrap();
	s.subjects = vec!["root".into(), "delegator".into()];
	let seat = ExternalAgentSnapshot {
		entry: EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		},
		harness: aidash_domain::external_agent::Harness::ClaudeCode,
		model: None,
		guidance: None,
		auth_mode: aidash_domain::external_agent::ExternalAgentAuthMode::SubscriptionOAuth,
		authorization: aidash_domain::external_agent::ExternalAgentAuthorizationBasis::DirectSeat {
			seat_id: "worker".into(),
			topology_revision: 1,
		},
	};
	let (task, exact) = admit_external_pinned(&mut s, Uuid::from_u128(1), None, &seat, false)
		.await
		.unwrap();
	assert_eq!(exact, seat.entry);
	let executor = qualified_agent(&node(), "claude-ext", "1.0.0");
	assert_eq!(task.owner.as_deref(), Some(executor.as_str()));
	assert_eq!(s.claim_args, Some((7, executor)));
	assert_eq!(s.grants[0].subject_chain, ["root", "delegator"]);
}
#[rstest]
#[case(TaskStatus::Claimed)]
#[case(TaskStatus::Running)]
#[case(TaskStatus::Completed)]
#[case(TaskStatus::Failed)]
#[case(TaskStatus::Blocked)]
#[case(TaskStatus::Cancelled)]
#[case(TaskStatus::Abandoned)]
#[tokio::test]
async fn assignment_conflict_is_checked_after_content_authorization(#[case] status: TaskStatus) {
	let mut s = Scope::new();
	s.task.as_mut().unwrap().status = status;
	let e = admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap_err();
	assert!(matches!(e,Error::Conflict(ref m) if m=="task is already assigned"));
	assert!(s.calls.contains(&"task.read".into()));
	assert!(s.calls.contains(&"thread.read".into()));
	assert!(!s.calls.contains(&"claim".into()));
}
#[rstest]
#[case("task.read")]
#[case("thread.read")]
#[case("task.delegate")]
#[case("task.execute")]
#[case("prepare_thread")]
#[tokio::test]
async fn denied_admission_never_claims_or_binds_a_run(#[case] denial: &'static str) {
	let mut s = Scope::new();
	s.deny = Some(denial);
	assert!(matches!(
		admit(&mut s, Uuid::from_u128(1), None, &agent(), true).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(s.claim_args.is_none());
	assert!(s.grants.is_empty());
	assert!(!s.calls.contains(&"delegation".into()));
}
#[rstest]
#[case("task")]
#[case("local_origin")]
#[case("remote_origin")]
#[case("thread")]
#[case("task_resource")]
#[case("live_agent")]
#[case("entry")]
#[case("active")]
#[case("pinned")]
#[case("prepare_thread")]
#[case("claim")]
#[case("run")]
#[case("grant")]
#[case("plan")]
#[case("mapping")]
#[case("admit_thread")]
#[tokio::test]
async fn adapter_failure_is_preserved_and_stops_following_effects(#[case] boundary: &'static str) {
	let mut s = Scope::new();
	s.fail = Some(boundary);
	let e = admit(&mut s, Uuid::from_u128(1), None, &agent(), true)
		.await
		.unwrap_err();
	assert!(matches!(e,Error::Port(ref error) if error.to_string()=="admission adapter fault"));
	assert_eq!(s.calls.last().map(String::as_str), Some(boundary));
}
#[rstest]
#[case("missing_task", ForbiddenReason::ThreadVisibilityDenied)]
#[case("agent_subject", ForbiddenReason::CapabilityUnapproved)]
#[case("inactive", ForbiddenReason::CapabilityUnapproved)]
#[tokio::test]
async fn missing_authority_cannot_allocate_work(
	#[case] kind: &str,
	#[case] expected: ForbiddenReason,
) {
	let mut s = Scope::new();
	match kind {
		"missing_task" => s.task = None,
		"agent_subject" => s.bundle.subjects.clear(),
		"inactive" => s.active = false,
		_ => panic!("invalid case"),
	};
	assert!(matches!(
		admit(&mut s, Uuid::from_u128(1), None, &agent(), false).await,
		Err(Error::ForbiddenBecause(reason)) if reason == expected
	));
	assert!(s.grants.is_empty());
	assert!(s.claim_args.is_none());
}
/// Delegation chains are not capped (#1012, ADR 0143): a chain longer than
/// the former 32-link limit is admitted like any other.
#[tokio::test]
async fn a_long_delegation_chain_is_admitted() {
	let mut s = Scope::new();
	s.subjects = vec!["root".into(); 64];
	admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap();
	assert!(s.claim_args.is_some());
}
#[tokio::test]
async fn persisted_agent_configuration_errors_keep_the_json_error_kind() {
	let mut s = Scope::new();
	s.entry.config = json!({"model":false});
	assert!(matches!(
		admit(&mut s, Uuid::from_u128(1), None, &agent(), false).await,
		Err(Error::Json(_))
	));
	assert!(s.claim_args.is_none());
}
#[tokio::test]
async fn wrong_catalog_kind_keeps_the_existing_invalid_executor_error() {
	let mut s = Scope::new();
	s.entry.kind = "tool".into();
	let e = admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap_err();
	assert!(matches!(e,Error::Invalid(ref m) if m=="executor must be an agent"));
	assert!(!s.calls.contains(&"pinned".into()));
}
#[tokio::test]
async fn local_delegation_is_audited_only_after_admission_and_grant_binding() {
	let mut s = Scope::new();
	let d = delegate(&mut s, Uuid::from_u128(1), &agent())
		.await
		.unwrap();
	assert_eq!(d.task_id, Uuid::from_u128(1));
	assert_eq!(s.calls[s.calls.len() - 2..], ["delegation", "event"]);
	assert_eq!(s.grants.len(), 1);
	assert!(s.calls.contains(&"task.delegate".into()));
}

/// A task that is the output of a remote grant arrived through Federation, so
/// its Run never uses a Plan Connection (ADR 0007).
#[tokio::test]
async fn remote_origins_are_reported_to_plan_admission() {
	let mut s = Scope::new();
	s.remote = Some(TaskOrigin {
		tenant: "tenant".into(),
		root_subject: "root".into(),
		subject_chain: vec!["root".into()],
	});
	admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap();
	assert_eq!(s.plan_admissions, [true]);
}

/// A Run admitted on a remote grant's output that creates a task locally
/// passes that provenance on: the child's Run is still federated.
#[tokio::test]
async fn local_descendants_of_remote_origins_stay_federated() {
	let mut s = Scope::new();
	s.origin = Some(TaskOrigin {
		tenant: "tenant".into(),
		root_subject: "root".into(),
		subject_chain: vec!["root".into()],
	});
	s.federated = true;
	admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap();
	assert_eq!(s.plan_admissions, [true]);
}

#[tokio::test]
async fn an_agent_without_the_default_never_looks_up_a_compaction_decider() {
	let mut s = Scope::new();
	admit(&mut s, Uuid::from_u128(1), None, &agent(), false)
		.await
		.unwrap();
	assert!(!s.calls.contains(&"decider".into()));
}

fn node() -> aidash_domain::nodes::NodeAddress {
	"aidash://node/brave-otter-k3m9q2xa".parse().unwrap()
}

#[tokio::test]
async fn configurator_rejects_a_mapped_member_before_claiming_the_task() {
	use aidash_domain::identity::{tenancy, tenant_administration};
	let mut scope = Scope::new();
	scope.mapping = true;
	scope.bundle = tenancy::initial_policy("tenant", true).unwrap();
	tenant_administration::add_user_subject(
		&mut scope.bundle,
		"root",
		&[tenancy::MEMBERS.to_owned()].into(),
	)
	.unwrap();
	let mut agent = agent();
	agent.id = crate::registry::system::configurator::ID.into();
	let error = admit(&mut scope, Uuid::from_u128(1), None, &agent, false)
		.await
		.unwrap_err();
	assert!(
		matches!(error,Error::Invalid(ref code) if code=="tenant_configurator_administrator_required")
	);
	assert!(scope.grants.is_empty());
	assert!(scope.claim_args.is_none());
}
