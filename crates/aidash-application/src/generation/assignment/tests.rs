use super::*;
use crate::{
	generation::test_support, ports::generation::assignment::GenerationAssignmentScope,
	ports::registry::CoreToolCatalog,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::generation::lifecycle::GenerationRequestStatus as GenerationStatus;
use aidash_domain::{
	approval_rules::{ApprovalKind, ApprovalMode, ApprovalRule, RuleEffect, RuleTarget, Settings},
	capabilities::CoreCapabilities,
	generation::requests::Request,
	policy::{PolicyBundle, Subject},
	provider::ToolSpec,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rstest::{fixture, rstest};
use serde_json::Value;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{Arc, Mutex},
	time::Duration,
};
struct CoreContracts;
impl CoreToolCatalog for CoreContracts {
	fn specifications(&self, _: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		BTreeMap::new()
	}
}
#[fixture]
fn validation() -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(CoreContracts))
}
#[derive(Default)]
struct State {
	calls: Vec<String>,
	effects: Vec<String>,
	failure: Option<String>,
	pause: Option<String>,
	denied: BTreeSet<String>,
	/// Every history reason, in order.
	reasons: Vec<String>,
	active: usize,
	commits: usize,
	rollbacks: usize,
	notifications: usize,
}
#[derive(Clone)]
struct Scope {
	task: Task,
	policy: Policy,
	chain: Vec<String>,
	bundle: PolicyBundle,
	context: Value,
	task_origin: Option<Vec<String>>,
	existing: Option<Request>,
	run: Option<(String, String, Vec<String>)>,
	catalog: Vec<Entry>,
	generated: BTreeSet<String>,
	/// Generated agents a chain of this scope's root person generated.
	reusable: BTreeSet<String>,
	/// The generated agent is retired after it was chosen.
	retired_meanwhile: bool,
	depth: Option<i32>,
	active: i64,
	visible: bool,
	state: Arc<Mutex<State>>,
	effects: Vec<String>,
	owned: bool,
	finished: bool,
	created: Option<Request>,
	foreign_clock: DateTime<Utc>,
	/// The rules and mode of the person the chain starts at.
	settings: Option<Settings>,
	/// What the Tenant's policy lets that person do alone, as `kind:action`.
	root_policy: BTreeSet<String>,
	/// The Node a delegation names; the Thread's own Node when unset.
	delegate_node: Option<String>,
}
impl Scope {
	fn new() -> Self {
		let now = DateTime::<Utc>::from_timestamp(1000, 0).unwrap();
		Self {
			task: Task {
				id: Uuid::from_u128(2),
				thread_id: Uuid::from_u128(3),
				title: "Task".into(),
				description: "Do work".into(),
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
				revision: 0,
				created_at: now,
			},
			policy: Policy {
				tenant: "tenant".into(),
				id: "policy".into(),
				revision: 7,
				spec: serde_json::from_value(test_support::specification()).unwrap(),
				generated_count: 0,
				allocated_embedding_calls: 0,
			},
			chain: vec!["alice".into()],
			bundle: serde_json::from_value(json!({"tenant":"tenant"})).unwrap(),
			context: json!({}),
			task_origin: None,
			existing: None,
			run: None,
			catalog: vec![],
			generated: BTreeSet::new(),
			reusable: BTreeSet::new(),
			retired_meanwhile: false,
			depth: None,
			active: 0,
			visible: true,
			state: Arc::new(Mutex::new(State::default())),
			effects: vec![],
			owned: false,
			finished: false,
			created: None,
			foreign_clock: now,
			settings: None,
			root_policy: BTreeSet::new(),
			delegate_node: None,
		}
	}
	async fn point(&self, name: impl Into<String>) -> Result<()> {
		let name = name.into();
		let (fail, pause) = {
			let mut state = self.state.lock().unwrap();
			state.calls.push(name.clone());
			(
				state.failure.as_ref() == Some(&name),
				state.pause.as_ref() == Some(&name),
			)
		};
		if fail {
			return Err(Error::Internal(format!("{name} failed")));
		}
		if pause {
			std::future::pending::<()>().await;
		}
		Ok(())
	}
	fn calls(&self) -> Vec<String> {
		self.state.lock().unwrap().calls.clone()
	}
	fn ordinary(&mut self, id: &str, enabled: bool, kind: SubjectKind) {
		let mut entry = self.policy.spec.template.clone();
		entry.id = id.into();
		self.catalog.push(entry);
		self.bundle.subjects.insert(
			qualified_agent(&node(), id, "1.0.0"),
			Subject {
				node: (kind != SubjectKind::User).then(|| node().node),
				kind,
				enabled,
				groups: BTreeSet::new(),
				roles: BTreeSet::new(),
				attributes: json!({}),
				delegated_by: Some("alice".into()),
			},
		);
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		if self.owned && !self.finished {
			let mut state = self.state.lock().unwrap();
			state.active -= 1;
			state.rollbacks += 1;
			state.calls.push("drop".into());
		}
	}
}
struct Repository {
	scope: Scope,
}
impl Repository {
	fn new() -> Self {
		Self {
			scope: Scope::new(),
		}
	}
}
#[async_trait]
impl GenerationAssignments for Repository {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationAssignmentScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let mut scope = self.scope.clone();
		Box::pin(async move {
			outside.assert_current_task("GenerationAssignments::with_scope");
			scope.owned = true;
			{
				let mut state = scope.state.lock().unwrap();
				state.active += 1;
				state.calls.push("begin".into());
			}
			let result = work(&mut scope, std::marker::PhantomData).await;
			scope.point("finish").await?;
			let mut state = scope.state.lock().unwrap();
			state.active -= 1;
			scope.finished = true;
			if result.is_ok() && state.failure.as_deref() == Some("commit") {
				state.rollbacks += 1;
				return Err(Error::Internal("commit failed".into()));
			}
			if result.is_ok() {
				state.commits += 1;
				state.effects.append(&mut scope.effects);
			} else {
				state.rollbacks += 1;
			}
			result
		})
	}
	fn notify(&self) {
		let mut state = self.scope.state.lock().unwrap();
		assert_eq!(state.active, 0);
		state.notifications += 1;
		state.calls.push("notify".into());
	}
}
#[async_trait]
impl GenerationCreationScope for Scope {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Ok(crate::test_support::resolve(
			"aidash://local",
			entry,
			false,
			vec![],
		))
	}

	fn tenant(&self) -> &str {
		"tenant"
	}
	fn subject(&self) -> &str {
		"alice"
	}
	fn subjects(&self) -> &[String] {
		&self.chain
	}
	fn bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	async fn thread_node(&mut self, _: Uuid) -> Result<aidash_domain::nodes::NodeAddress> {
		Ok(node())
	}
	fn now(&self) -> DateTime<Utc> {
		self.foreign_clock
	}
	fn request_id(&self) -> Uuid {
		Uuid::from_u128(1)
	}
	async fn catalog_entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		self.point(format!("catalog:{}:{action}", reference.id))
			.await?;
		let mut entry = self.policy.spec.template.clone();
		entry.id = reference.id.clone();
		entry.version = reference.version.clone();
		Ok(entry)
	}
	async fn previous_depth(&mut self) -> Result<Option<i32>> {
		self.point("depth").await?;
		Ok(self.depth)
	}
	async fn active(&mut self, policy_id: &str) -> Result<i64> {
		assert_eq!(policy_id, "policy");
		self.point("active").await?;
		Ok(self.active)
	}
	async fn insert(&mut self, input: &Creation<'_>) -> Result<Request> {
		self.point("insert").await?;
		self.effects.push("insert".into());
		let mut job = test_support::request(input.id.as_u128());
		job.policy_revision = input.policy.revision;
		job.agent_id = input.definition.id.clone();
		job.agent_version = input.definition.version.clone();
		job.definition = json!(input.definition);
		job.status = input.status;
		job.reason = input.reason.into();
		job.depth = input.depth;
		job.foreign_intent = input.foreign_intent.clone();
		if let Some(intent) = &input.foreign_intent {
			job.home_node = intent["home_node"].as_str().unwrap().into();
		}
		job.subject_chain = self.chain.clone();
		job.expires_at =
			self.foreign_clock + chrono::Duration::seconds(input.lifetime_seconds as i64);
		self.created = Some(job.clone());
		Ok(job)
	}
	async fn allocate(
		&mut self,
		_policy: &Policy,
		allowances: &aidash_domain::generation::policy::Allowances,
	) -> Result<()> {
		self.point("allocate").await?;
		self.effects
			.push(format!("allocate:{}", allowances.embedding_calls));
		Ok(())
	}
	async fn budget(
		&mut self,
		id: Uuid,
		allowances: &aidash_domain::generation::policy::Allowances,
	) -> Result<()> {
		assert_eq!(id, Uuid::from_u128(1));
		self.point("budget").await?;
		self.effects
			.push(format!("budget:{}", allowances.embedding_calls));
		Ok(())
	}
	async fn history(&mut self, id: Uuid, status: GenerationStatus, reason: &str) -> Result<()> {
		assert_eq!(id, Uuid::from_u128(1));
		self.point("history").await?;
		self.state.lock().unwrap().reasons.push(reason.into());
		self.effects.push(format!("history:{status}"));
		Ok(())
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		assert_eq!(thread, Uuid::from_u128(3));
		assert_eq!(kind, "generation.requested");
		assert_eq!(
			data,
			json!({"id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),"policy_id":"policy","status":self.created.as_ref().unwrap().status})
		);
		self.point("event").await?;
		self.effects.push("event".into());
		Ok(())
	}
	async fn visible(&mut self, _job: &Request) -> Result<bool> {
		self.point("visible").await?;
		Ok(self.visible)
	}
	async fn approval_settings(&mut self) -> Result<Option<Settings>> {
		Ok(self.settings.clone())
	}
	async fn root_allows(
		&mut self,
		kind: &str,
		_id: &str,
		_attributes: Value,
		action: &str,
	) -> Result<bool> {
		Ok(self.root_policy.contains(&format!("{kind}:{action}")))
	}
}
#[async_trait]
impl GenerationAssignmentScope for Scope {
	fn context(&mut self, value: Value) {
		self.context = value;
		self.state.lock().unwrap().calls.push("context".into());
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		self.chain = subjects;
		self.state
			.lock()
			.unwrap()
			.calls
			.push(format!("subjects:{}", self.chain.join("+")));
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			kind: kind.into(),
			id: id.into(),
			tenant: "tenant".into(),
			attributes,
		}
	}
	async fn task(&mut self, id: Uuid) -> Result<Task> {
		assert_eq!(id, self.task.id);
		self.point("task.lock").await?;
		Ok(self.task.clone())
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		assert_eq!(id, self.task.thread_id);
		self.point("thread").await?;
		Ok(self.resource(
			"thread",
			&id.to_string(),
			json!({"thread_id":id,"team":"research"}),
		))
	}
	async fn inherit_task_origin(&mut self, _id: Uuid) -> Result<bool> {
		self.point("origin").await?;
		let Some(chain) = &self.task_origin else {
			return Ok(false);
		};
		self.chain.clone_from(chain);
		Ok(true)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.point("task.resource").await?;
		Ok(self.resource(
			"task",
			&task.id.to_string(),
			json!({"created_by":task.created_by}),
		))
	}
	async fn decide(&mut self, _resource: &Resource, action: &str) -> Result<bool> {
		let point = format!("decide:{action}:{}", self.chain.join("+"));
		self.point(&point).await?;
		Ok(!self.state.lock().unwrap().denied.contains(&point))
	}
	async fn read_policy(&mut self, id: &str) -> Result<Policy> {
		assert_eq!(id, self.policy.id);
		self.point("policy.read").await?;
		Ok(self.policy.clone())
	}
	async fn policy(&mut self, id: &str) -> Result<Policy> {
		assert_eq!(id, self.policy.id);
		self.point("policy.lock").await?;
		Ok(self.policy.clone())
	}
	async fn existing(&mut self, _task_id: Uuid) -> Result<Option<Request>> {
		self.point("existing").await?;
		Ok(self.existing.clone())
	}
	async fn existing_run(
		&mut self,
		_task_id: Uuid,
	) -> Result<Option<(String, String, Vec<String>)>> {
		self.point("existing.run").await?;
		Ok(self.run.clone())
	}
	async fn catalog(&mut self, search: &Search) -> Result<Vec<Entry>> {
		assert_eq!(search.kind.as_deref(), Some("agent"));
		self.point("catalog.list").await?;
		Ok(self.catalog.clone())
	}
	async fn generated(&mut self, entry: &Entry) -> Result<bool> {
		self.point(format!("generated:{}", entry.id)).await?;
		Ok(self.generated.contains(&entry.id))
	}
	async fn reusable(&mut self, entry: &Entry) -> Result<bool> {
		self.point(format!("reusable:{}", entry.id)).await?;
		Ok(self.reusable.contains(&entry.id))
	}
	async fn hold_reusable(&mut self, entry: &Entry) -> Result<bool> {
		self.point(format!("reusable.lock:{}", entry.id)).await?;
		Ok(self.reusable.contains(&entry.id) && !self.retired_meanwhile)
	}
	async fn delegate(&mut self, task_id: Uuid, agent: &EntityRef) -> Result<Delegation> {
		self.point("delegate").await?;
		let root_chain = [self.subject().to_owned()];
		assert_eq!(
			self.chain,
			self.task_origin.as_deref().unwrap_or(&root_chain)
		);
		self.effects.push("delegate".into());
		Ok(Delegation {
			task_id,
			node_id: self
				.delegate_node
				.clone()
				.unwrap_or_else(|| self.node_id().into()),
			agent_id: agent.id.clone(),
			agent_version: agent.version.clone(),
		})
	}
}
fn generated(result: Assignment) -> Request {
	match result {
		Assignment::Generated { generation } => *generation,
		_ => panic!("generated assignment required"),
	}
}
#[rstest]
#[tokio::test]
async fn local_creation_locks_before_reservation_and_notifies_after_commit(
	validation: DefinitionValidation,
) {
	let repo = Repository::new();
	let job = generated(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				assign(
					outside,
					&repo,
					Uuid::from_u128(2),
					"policy",
					"work",
					&validation,
				)
				.await
			},
		))
		.await
		.unwrap(),
	);
	assert_eq!(job.status.as_str(), "PENDING_APPROVAL");
	assert_eq!(job.depth, 1);
	assert_eq!(job.agent_id, "generated-00000000000000000000000000000001");
	assert_eq!(job.definition["tags"], json!(["generated"]));
	let state = repo.scope.state.lock().unwrap();
	assert_eq!(
		(
			state.commits,
			state.rollbacks,
			state.notifications,
			state.active
		),
		(1, 0, 1, 0)
	);
	assert_eq!(
		state.effects,
		[
			"insert",
			"allocate:0",
			"budget:0",
			"history:PENDING_APPROVAL",
			"event"
		]
	);
	assert_eq!(
		&state.calls[..11],
		[
			"begin",
			"task.lock",
			"thread",
			"context",
			"origin",
			"decide:thread.read:alice",
			"task.resource",
			"decide:task.read:alice",
			"decide:task.delegate:alice",
			"decide:generation.request:alice",
			"decide:generation.read:alice"
		]
	);
	let position = |call: &str| state.calls.iter().position(|c| c == call).unwrap();
	assert!(position("policy.read") < position("existing"));
	assert!(position("existing") < position("policy.lock"));
	assert!(position("policy.lock") < position("insert"));
	assert_eq!(
		&state.calls[state.calls.len() - 3..],
		["visible", "finish", "notify"]
	);
}
#[rstest]
#[case(" ")]
#[case("")]
#[case(&"x".repeat(4097))]
#[tokio::test]
async fn invalid_reason_never_loads_a_task(validation: DefinitionValidation, #[case] reason: &str) {
	let mut scope = Scope::new();
	assert!(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			reason,
			&validation
		)
		.await
		.is_err()
	);
	assert!(scope.calls().is_empty());
}
#[rstest]
#[case(false, false)]
#[case(true, false)]
#[case(false, true)]
#[tokio::test]
async fn task_origin_rejects_wrong_creator_or_unproven_chain(
	validation: DefinitionValidation,
	#[case] wrong_creator: bool,
	#[case] narrowed: bool,
) {
	let mut scope = Scope::new();
	if wrong_creator {
		scope.task.created_by = "bob".into();
	}
	if narrowed {
		scope.chain.push("ancestor".into());
	}
	let result = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;
	if wrong_creator || narrowed {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		assert!(!scope.calls().iter().any(|c| c == "policy.lock"));
	} else {
		assert!(result.is_ok())
	}
}
#[rstest]
#[tokio::test]
async fn inherited_worker_origin_preserves_the_narrowed_chain(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.task_origin = Some(vec!["alice".into(), "ancestor".into()]);
	scope.task.created_by = "ancestor".into();
	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.subject_chain, ["alice", "ancestor"]);
	assert_eq!(scope.context["team"], "research");
}
#[rstest]
#[case("thread.read")]
#[case("task.read")]
#[case("task.delegate")]
#[case("generation.request")]
#[case("generation.read")]
#[tokio::test]
async fn current_admission_denials_prevent_policy_and_quota_access(
	validation: DefinitionValidation,
	#[case] action: &str,
) {
	let repo = Repository::new();
	repo.scope
		.state
		.lock()
		.unwrap()
		.denied
		.insert(format!("decide:{action}:alice"));
	assert!(matches!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				assign(
					outside,
					&repo,
					Uuid::from_u128(2),
					"policy",
					"work",
					&validation,
				)
				.await
			}
		))
		.await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = repo.scope.state.lock().unwrap();
	assert_eq!(
		(state.commits, state.rollbacks, state.notifications),
		(0, 1, 0)
	);
	assert!(!state.calls.iter().any(|c| c == "policy.lock"));
	assert!(state.effects.is_empty());
}
#[rstest]
#[case("tenant")]
#[case("subject")]
#[case("policy")]
#[case("reason")]
#[case("chain")]
#[tokio::test]
async fn mismatched_generation_retry_is_a_conflict(
	validation: DefinitionValidation,
	#[case] field: &str,
) {
	let mut scope = Scope::new();
	let mut request = test_support::request(1);
	match field {
		"tenant" => request.tenant = "other".into(),
		"subject" => request.root_subject = "bob".into(),
		"policy" => request.policy_id = "other".into(),
		"reason" => request.reason = "different".into(),
		"chain" => request.subject_chain.push("other".into()),
		_ => panic!("unknown field"),
	};
	scope.existing = Some(request);
	assert!(matches!(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation
		)
		.await,
		Err(Error::Conflict(_))
	));
	assert!(
		!scope
			.calls()
			.iter()
			.any(|c| c == "visible" || c == "insert")
	);
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn exact_generation_retry_checks_current_visibility_without_spending_quota(
	validation: DefinitionValidation,
	#[case] visible: bool,
) {
	let mut scope = Scope::new();
	scope.existing = Some(test_support::request(1));
	scope.visible = visible;
	let result = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;
	if visible {
		assert_eq!(generated(result.unwrap()).id, Uuid::from_u128(1));
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		));
	}
	assert_eq!(scope.calls().last().unwrap(), "visible");
	assert!(scope.effects.is_empty());
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn assigned_task_requires_the_exact_chain_and_live_agent_authorization(
	validation: DefinitionValidation,
	#[case] exact: bool,
) {
	let mut scope = Scope::new();
	scope.task.status = TaskStatus::Running;
	let mut chain = vec![
		"alice".into(),
		qualified_agent(&node(), "ordinary", "1.0.0"),
	];
	if !exact {
		chain[0] = "bob".into();
	}
	scope.run = Some(("ordinary".into(), "1.0.0".into(), chain.clone()));
	let result = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;
	if exact {
		let Assignment::Existing { .. } = result.unwrap() else {
			panic!("existing")
		};
		assert_eq!(scope.chain, chain);
		assert_eq!(
			scope.calls().last().unwrap(),
			"catalog:ordinary:agent.execute"
		);
	} else {
		assert!(matches!(result, Err(Error::Conflict(_))));
	}
	assert!(scope.effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn ordinary_agent_reuse_skips_generated_disabled_and_wrong_kind_candidates(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	scope.ordinary("generated", true, SubjectKind::Agent);
	scope.generated.insert("generated".into());
	scope.ordinary("disabled", false, SubjectKind::Agent);
	scope.ordinary("service", true, SubjectKind::Service);
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	let Assignment::Existing { delegation } = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await
	.unwrap() else {
		panic!("existing")
	};
	assert_eq!(delegation.agent_id, "ordinary");
	assert_eq!(scope.chain, ["alice"]);
	assert_eq!(scope.effects, ["delegate"]);
	assert!(!scope.calls().iter().any(|c| c == "insert"));
}
#[rstest]
#[case::same_person(true, "generated")]
#[case::another_person(false, "ordinary")]
#[tokio::test]
async fn a_generated_agent_is_reused_only_in_its_root_persons_chains(
	validation: DefinitionValidation,
	#[case] same_person: bool,
	#[case] expected: &str,
) {
	// Arrange: a generated agent matches before an ordinary one does.
	let mut scope = Scope::new();
	scope.ordinary("generated", true, SubjectKind::Agent);
	scope.generated.insert("generated".into());
	if same_person {
		scope.reusable.insert("generated".into());
	}
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	// Act
	let Assignment::Existing { delegation } = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await
	.unwrap() else {
		panic!("existing")
	};
	// Assert: no new generation request is made either way.
	assert_eq!(delegation.agent_id, expected);
	assert!(scope.calls().iter().any(|c| c == "reusable:generated"));
	assert!(!scope.calls().iter().any(|c| c == "insert"));
	// The delegation locks rows that rank before the policy and the request.
	assert!(!scope.calls().iter().any(|c| c == "policy.lock"));
	let position = |call: &str| scope.calls().iter().position(|c| c == call);
	let held = position("reusable.lock:generated");
	assert_eq!(held.is_some(), same_person);
	assert!(held.is_none_or(|held| position("delegate").unwrap() < held));
}
#[rstest]
#[tokio::test]
async fn an_agent_retired_during_the_assignment_is_a_conflict(validation: DefinitionValidation) {
	// Arrange
	let mut scope = Scope::new();
	scope.ordinary("generated", true, SubjectKind::Agent);
	scope.generated.insert("generated".into());
	scope.reusable.insert("generated".into());
	scope.retired_meanwhile = true;
	// Act
	let result = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;
	// Assert
	assert!(matches!(result, Err(Error::Conflict(_))));
}
#[rstest]
#[tokio::test]
async fn a_generated_agent_is_never_handed_a_task_by_its_own_chain(
	validation: DefinitionValidation,
) {
	// Arrange: the generated agent is reusable by this person, but it is the
	// agent asking (it is in the chain), so it must not get its own Task back.
	let mut scope = Scope::new();
	scope.ordinary("generated", true, SubjectKind::Agent);
	scope.generated.insert("generated".into());
	scope.reusable.insert("generated".into());
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	scope.task_origin = Some(vec![
		"alice".into(),
		qualified_agent(&node(), "generated", "1.0.0"),
	]);
	// Act
	let Assignment::Existing { delegation } = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await
	.unwrap() else {
		panic!("existing")
	};
	// Assert: the next matching agent takes the Task instead.
	assert_eq!(delegation.agent_id, "ordinary");
	assert!(!scope.calls().iter().any(|c| c == "insert"));
}
#[rstest]
#[case("thread.read")]
#[case("agent.execute")]
#[case("task.read")]
#[case("task.execute")]
#[tokio::test]
async fn narrowed_candidate_denial_restores_the_chain_and_continues_generation(
	validation: DefinitionValidation,
	#[case] action: &str,
) {
	let mut scope = Scope::new();
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	scope.state.lock().unwrap().denied.insert(format!(
		"decide:{action}:alice+aidash://local/brave-otter-k3m9q2xa/agents/ordinary@1.0.0"
	));
	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.subject_chain, ["alice"]);
	assert_eq!(scope.chain, ["alice"]);
	assert!(!scope.calls().iter().any(|c| c == "delegate"));
}
#[rstest]
#[tokio::test]
async fn candidate_cancellation_restores_a_borrowed_worker_chain(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	scope.state.lock().unwrap().pause = Some(
		"decide:task.execute:alice+aidash://local/brave-otter-k3m9q2xa/agents/ordinary@1.0.0"
			.into(),
	);
	assert!(
		tokio::time::timeout(
			Duration::from_millis(20),
			assign_in(
				&mut scope,
				Uuid::from_u128(2),
				"policy",
				"work",
				&validation
			)
		)
		.await
		.is_err()
	);
	assert_eq!(scope.chain, ["alice"]);
	assert_eq!(scope.calls().last().unwrap(), "subjects:alice");
	assert!(scope.effects.is_empty());
}
#[rstest]
#[case("insert")]
#[case("allocate")]
#[case("budget")]
#[case("history")]
#[case("event")]
#[case("visible")]
#[case("commit")]
#[tokio::test]
async fn reservation_failures_never_commit_or_notify(
	validation: DefinitionValidation,
	#[case] operation: &str,
) {
	let repo = Repository::new();
	repo.scope.state.lock().unwrap().failure = Some(operation.into());
	assert!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				assign(
					outside,
					&repo,
					Uuid::from_u128(2),
					"policy",
					"work",
					&validation,
				)
				.await
			}
		))
		.await
		.is_err()
	);
	let state = repo.scope.state.lock().unwrap();
	assert_eq!(
		(
			state.commits,
			state.rollbacks,
			state.notifications,
			state.active
		),
		(0, 1, 0, 0)
	);
	assert!(state.effects.is_empty());
}
#[rstest]
#[case("allocate")]
#[case("event")]
#[tokio::test]
async fn cancellation_rolls_back_the_entire_owned_reservation(
	validation: DefinitionValidation,
	#[case] operation: &str,
) {
	let repo = Repository::new();
	repo.scope.state.lock().unwrap().pause = Some(operation.into());
	assert!(
		tokio::time::timeout(
			Duration::from_millis(20),
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| {
					assign(
						outside,
						&repo,
						Uuid::from_u128(2),
						"policy",
						"work",
						&validation,
					)
					.await
				}
			)),
		)
		.await
		.is_err()
	);
	let state = repo.scope.state.lock().unwrap();
	assert_eq!(
		(
			state.commits,
			state.rollbacks,
			state.notifications,
			state.active
		),
		(0, 1, 0, 0)
	);
	assert!(state.effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn foreign_creation_inherits_depth_caps_expiry_and_omits_local_events(
	validation: DefinitionValidation,
) {
	use aidash_domain::generation::remote::Ancestor;
	let mut scope = Scope::new();
	scope.depth = Some(1);
	scope.policy.spec.limits.max_depth = Some(4);
	// Nobody's mode or rules cover a request that arrived through Federation.
	empowered(&mut scope);
	advising(&mut scope, ApprovalMode::Bypass, vec![]);
	let intent = Intent {
		id: Uuid::from_u128(6),
		home_node: "aidash://home".into(),
		source_tenant: "home".into(),
		source_subject: "alice".into(),
		task: scope.task.clone(),
		target_node: "aidash://local".into(),
		policy_id: "policy".into(),
		policy_revision: 7,
		lineage: vec![Ancestor {
			node_id: "aidash://home".into(),
			tenant: "home".into(),
			request_id: Uuid::from_u128(7),
			policy_id: "home-policy".into(),
			policy_revision: 3,
			depth: 3,
			expires_at: scope.foreign_clock + chrono::Duration::seconds(60),
		}],
		reason: "work".into(),
		ttl_seconds: 60,
		expires_at: scope.foreign_clock + chrono::Duration::seconds(60),
	};
	let task = scope.task.clone();
	let policy = scope.policy.clone();
	let job = generated(
		create_in(
			&mut scope,
			&task,
			policy,
			"work",
			Some(&intent),
			&validation,
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.depth, 4);
	assert_eq!(job.home_node, "aidash://home");
	assert_eq!(job.expires_at, intent.expires_at);
	assert_eq!(job.foreign_intent, Some(json!(intent)));
	assert!(!scope.calls().iter().any(|c| c == "event"));
	assert_eq!(scope.effects.last().unwrap(), "history:PENDING_APPROVAL");
}
#[rstest]
#[tokio::test]
async fn task_requirements_mismatch_fails_before_any_reservation(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.task.requirements = json!({"capability":"unavailable"});
	assert!(matches!(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation
		)
		.await,
		Err(Error::Invalid(_))
	));
	assert!(scope.effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn disabled_policy_cannot_create_after_live_checks(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.policy.spec.enabled = false;
	assert!(matches!(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(!scope.calls().iter().any(|c| c == "depth" || c == "insert"));
}
#[rstest]
#[tokio::test]
async fn approval_free_policy_is_queued_and_generated_tag_is_not_duplicated(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	scope.policy.spec.approval_required = false;
	scope.policy.spec.template.tags.push("generated".into());
	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.status.as_str(), "QUEUED");
	assert_eq!(job.definition["tags"], json!(["generated"]));
}
#[rstest]
#[case("count")]
#[case("concurrency")]
#[case("depth")]
#[case("embedding")]
#[case("embedding_overflow")]
#[tokio::test]
async fn each_quota_limit_is_independent_and_prevents_insert(
	validation: DefinitionValidation,
	#[case] limit: &str,
) {
	use aidash_domain::generation::policy::Embedding;
	let mut scope = Scope::new();
	let provider = EntityRef {
		id: "provider".into(),
		version: "1.0.0".into(),
	};
	match limit {
		"count" => scope.policy.generated_count = 4,
		"concurrency" => scope.active = 2,
		"depth" => scope.depth = Some(2),
		"embedding" | "embedding_overflow" => {
			scope.policy.spec.embedding = Some(Embedding {
				provider,
				calls_per_agent: 2,
				call_budget: 3,
			});
			scope.policy.allocated_embedding_calls = if limit.ends_with("overflow") {
				i64::MAX
			} else {
				2
			};
		}
		_ => panic!("unknown quota"),
	};
	assert!(matches!(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation
		)
		.await,
		Err(Error::Domain(aidash_domain::Error::Conflict(_)))
	));
	assert!(!scope.calls().iter().any(|c| c == "insert"));
	assert!(scope.effects.is_empty());
}

fn node() -> aidash_domain::nodes::NodeAddress {
	"aidash://local/brave-otter-k3m9q2xa".parse().unwrap()
}

/// Alice may approve generation and catalog requests and advance approvals,
/// and may use the Auto and Bypass modes.
fn empowered(scope: &mut Scope) {
	scope.root_policy.extend(
		[
			"generation:generation.approve",
			"registry:catalog.approve",
			"generation:approval.advance",
			"approval_mode:approval.mode.auto",
			"approval_mode:approval.mode.bypass",
		]
		.map(String::from),
	);
}
fn advising(scope: &mut Scope, mode: ApprovalMode, rules: Vec<ApprovalRule>) {
	scope.settings = Some(Settings {
		mode,
		rules,
		bypass_accepted: true,
		auto_available: true,
	});
}
fn policy_rule(effect: RuleEffect) -> ApprovalRule {
	ApprovalRule {
		id: Uuid::from_u128(21),
		kind: ApprovalKind::Generation,
		target: RuleTarget::Exact("policy".into()),
		effect,
	}
}
/// Neither an allow rule nor Bypass approves a generated definition: its
/// Catalog Approval is a person's decision (#1012, ADR 0143).
#[rstest]
#[case::allow_rule(ApprovalMode::Manual, vec![policy_rule(RuleEffect::Allow)])]
#[case::bypass(ApprovalMode::Bypass, vec![])]
#[tokio::test]
async fn a_rule_or_mode_never_approves_a_generated_definition(
	validation: DefinitionValidation,
	#[case] mode: ApprovalMode,
	#[case] rules: Vec<ApprovalRule>,
) {
	let mut scope = Scope::new();
	empowered(&mut scope);
	advising(&mut scope, mode, rules);

	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);

	assert_eq!(job.status.as_str(), "PENDING_APPROVAL");
	assert_eq!(scope.state.lock().unwrap().reasons, ["work".to_owned()]);
	assert_eq!(&scope.effects[3..], ["history:PENDING_APPROVAL", "event"]);
}
#[rstest]
#[case::no_catalog_approval("registry:catalog.approve")]
#[case::no_generation_approval("generation:generation.approve")]
#[case::advance_not_allowed("generation:approval.advance")]
#[tokio::test]
async fn an_allow_rule_beyond_the_ceiling_leaves_the_request_pending(
	validation: DefinitionValidation,
	#[case] missing: &str,
) {
	let mut scope = Scope::new();
	empowered(&mut scope);
	scope.root_policy.remove(missing);
	advising(
		&mut scope,
		ApprovalMode::Manual,
		vec![policy_rule(RuleEffect::Allow)],
	);

	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);

	assert_eq!(job.status.as_str(), "PENDING_APPROVAL");
}
#[rstest]
#[case::deny_rule(ApprovalMode::Bypass, vec![policy_rule(RuleEffect::Deny)])]
#[case::dont_ask(ApprovalMode::DontAsk, vec![])]
#[tokio::test]
async fn a_deny_rule_or_dont_ask_refuses_the_request_without_reserving_anything(
	validation: DefinitionValidation,
	#[case] mode: ApprovalMode,
	#[case] rules: Vec<ApprovalRule>,
) {
	let mut scope = Scope::new();
	empowered(&mut scope);
	advising(&mut scope, mode, rules);

	let result = assign_in(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;

	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(scope.effects.is_empty());
}
#[rstest]
#[tokio::test]
async fn auto_leaves_a_generation_request_to_a_person_as_it_has_no_step_to_judge(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	empowered(&mut scope);
	advising(&mut scope, ApprovalMode::Auto, vec![]);

	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);

	assert_eq!(job.status.as_str(), "PENDING_APPROVAL");
}
#[rstest]
#[tokio::test]
async fn a_request_without_a_person_of_the_tenant_is_never_covered(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	empowered(&mut scope);

	let job = generated(
		assign_in(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);

	assert_eq!(job.status.as_str(), "PENDING_APPROVAL");
}

#[rstest]
#[tokio::test]
async fn subnode_assignment_reuses_only_members_and_never_generates(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	scope.ordinary("outsider", true, SubjectKind::Agent);
	scope.ordinary("member", true, SubjectKind::Agent);
	let members = [EntityRef {
		id: "member".into(),
		version: "1.0.0".into(),
	}];
	let result = assign_in_restricted(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
		Some(&members),
	)
	.await
	.unwrap();
	let Assignment::Existing { delegation } = result else {
		panic!("expected member delegation")
	};
	assert_eq!(delegation.agent_id, "member");
	assert_eq!(scope.effects, ["delegate"]);

	// Until a generated agent can be checked against the Subnode's allowance
	// and join it, a Subnode does not generate one.
	let mut no_match = Scope::new();
	no_match.ordinary("outsider", true, SubjectKind::Agent);
	assert!(matches!(
		assign_in_restricted(
			&mut no_match,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
			Some(&members)
		)
		.await,
		Err(Error::ToolRefused(ref refusal)) if *refusal == aidash_domain::coordination::task::TaskRefusal::NoMemberMatches.refused()
	));
	assert!(no_match.effects.is_empty());
}

fn draft(components: Vec<EntityRef>) -> aidash_domain::generation::policy::Draft {
	aidash_domain::generation::policy::Draft {
		name: Some("SNS copywriter".into()),
		instructions: "Write short, friendly posts.".into(),
		model: None,
		components,
	}
}

/// A free-form policy lets the Agent write the generated agent's instructions
/// and name (#1012, ADR 0143); a policy without that mode refuses a draft.
#[rstest]
#[tokio::test]
async fn a_free_form_policy_takes_the_agents_draft_and_others_refuse_it(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	let refused = assign_in_drafted(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
		None,
		Some(&draft(vec![])),
	)
	.await;
	assert!(
		matches!(refused, Err(Error::Invalid(ref message)) if message.contains("does not accept a draft")),
		"{refused:?}"
	);

	let mut scope = Scope::new();
	scope.policy.spec.free_form = Some(aidash_domain::generation::policy::FreeForm::default());
	let job = generated(
		assign_in_drafted(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
			None,
			Some(&draft(vec![])),
		)
		.await
		.unwrap(),
	);
	assert_eq!(
		job.definition["config"]["instructions"],
		json!("Write short, friendly posts.")
	);
	assert_eq!(job.definition["name"]["en"], json!("SNS copywriter"));
}

/// A draft may pick only what the free-form mode allows.
#[rstest]
#[tokio::test]
async fn a_draft_cannot_pick_a_component_the_policy_does_not_allow(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	scope.policy.spec.free_form = Some(aidash_domain::generation::policy::FreeForm::default());
	let outside = EntityRef {
		id: "shell".into(),
		version: "1.0.0".into(),
	};
	assert!(matches!(
		assign_in_drafted(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
			None,
			Some(&draft(vec![outside])),
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(!scope.effects.contains(&"insert".to_owned()));
}

#[rstest]
#[tokio::test]
async fn a_remote_runs_assignment_names_only_an_agent_of_the_home_node(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::new();
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	let Assignment::Existing { delegation } = assign_in_home(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await
	.unwrap() else {
		panic!("existing")
	};
	assert_eq!(delegation.agent_id, "ordinary");
	assert!(aidash_domain::nodes::names_home(
		&delegation.node_id,
		&node().to_string()
	));
}

#[rstest]
#[case::another_deployment("aidash://elsewhere")]
#[case::another_node_of_the_deployment("aidash://local/other-node-abcdefgh")]
#[tokio::test]
async fn a_remote_runs_assignment_never_selects_another_node(
	validation: DefinitionValidation,
	#[case] other: &str,
) {
	let mut scope = Scope::new();
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	scope.delegate_node = Some(other.into());
	let result = assign_in_home(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"work",
		&validation,
	)
	.await;
	// `names_home` also accepts the bare Deployment of the Thread's Node, which is
	// still the Home's own Deployment.
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_remote_runs_assignment_may_generate_an_agent_there(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	let job = generated(
		assign_in_home(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"work",
			&validation,
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.agent_id, "generated-00000000000000000000000000000001");
}

#[rstest]
#[tokio::test]
async fn script_caller_refuses_policy_requiring_human_approval(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.policy.spec.approval_required = true;
	let result = assign_in_drafted_with_options(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"script call",
		&validation,
		AssignmentOptions {
			script: Some(ScriptCaller::default()),
			..Default::default()
		},
	)
	.await;
	assert!(matches!(result, Err(Error::Refused(_))), "{result:?}");
	assert!(scope.created.is_none());
}

#[rstest]
#[tokio::test]
async fn script_caller_allows_policy_without_human_approval(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.policy.spec.approval_required = false;
	let job = generated(
		assign_in_drafted_with_options(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"script call",
			&validation,
			AssignmentOptions {
				script: Some(ScriptCaller::default()),
				..Default::default()
			},
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.agent_id, "generated-00000000000000000000000000000001");
}

#[rstest]
#[tokio::test]
async fn a_script_never_gets_another_agent_of_the_catalog(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.policy.spec.approval_required = false;
	scope.ordinary("ordinary", true, SubjectKind::Agent);
	let job = generated(
		assign_in_drafted_with_options(
			&mut scope,
			Uuid::from_u128(2),
			"policy",
			"script call",
			&validation,
			AssignmentOptions {
				script: Some(ScriptCaller {
					reuse: None,
					depth_above: 1,
				}),
				..Default::default()
			},
		)
		.await
		.unwrap(),
	);
	assert_eq!(job.depth, 2);
}

#[rstest]
#[tokio::test]
async fn a_script_gets_the_agent_made_for_its_draft_again(validation: DefinitionValidation) {
	let mut scope = Scope::new();
	scope.policy.spec.approval_required = false;
	scope.ordinary("other", true, SubjectKind::Agent);
	scope.ordinary("drafted", true, SubjectKind::Agent);
	let drafted = EntityRef {
		id: "drafted".into(),
		version: "1.0.0".into(),
	};
	let Assignment::Existing { delegation } = assign_in_drafted_with_options(
		&mut scope,
		Uuid::from_u128(2),
		"policy",
		"script call",
		&validation,
		AssignmentOptions {
			script: Some(ScriptCaller {
				reuse: Some(&drafted),
				depth_above: 0,
			}),
			..Default::default()
		},
	)
	.await
	.unwrap() else {
		panic!("the drafted Agent is used again")
	};
	assert_eq!(delegation.agent_id, "drafted");
}
