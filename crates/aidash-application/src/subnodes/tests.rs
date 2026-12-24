use super::*;
use crate::{authorization::Snapshot, ports::authorization::lease::AuthorizationLease};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, RunPhase,
	identity::{tenancy, tenant_administration as admin},
	policy::{Decision, Effect, Policy, ResourceSelector, SubjectSelector},
	subnodes::{Member, State, SubnodeId},
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

fn run() -> RunMetadata {
	RunMetadata {
		id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(3),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		home_node: "aidash://local/brave-otter-k3m9q2xa".into(),
		agent_id: "creator".into(),
		agent_version: "1".into(),
		phase: RunPhase::Ready,
		control: RunControl::Active,
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: false,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: Utc::now(),
	}
}
fn agent() -> EntityRef {
	EntityRef {
		id: "leader".into(),
		version: "1".into(),
	}
}
fn input() -> Create {
	Create {
		leader: Some(agent()),
		members: vec![agent()],
		allowance: Allowance::default(),
		title: None,
	}
}
struct Scope {
	snapshot: Snapshot,
	subjects: Vec<String>,
	environment: Value,
	decisions: Vec<(Evaluation, Decision)>,
	inserted: usize,
	member_required: Allowance,
}
fn scope() -> Scope {
	let run = run();
	let creator = aidash_domain::agent_subject(&run.home_node, &run.agent_id, &run.agent_version);
	let mut bundle = tenancy::initial_policy("tenant", true).unwrap();
	admin::add_agent_subject(
		&mut bundle,
		&creator,
		&run.node,
		&[tenancy::MEMBERS.to_string()].into(),
	)
	.unwrap();
	Scope {
		snapshot: Snapshot {
			revision: 1,
			bundle,
		},
		subjects: vec![tenancy::OWNER.into(), creator],
		environment: json!({}),
		decisions: vec![],
		inserted: 0,
		member_required: Allowance::default(),
	}
}
impl Scope {
	fn grant(&mut self) {
		self.snapshot.bundle.policies.push(Policy {
			id: "grant-subnode".into(),
			effect: Effect::Allow,
			subjects: SubjectSelector {
				ids: [self.subjects[1].clone()].into(),
				..Default::default()
			},
			actions: [admin::SUBNODE_CREATE.into()].into(),
			resources: ResourceSelector {
				kinds: ["node".into()].into(),
				ids: Default::default(),
			},
			condition: None,
		});
	}
}
#[async_trait]
impl AuthorizationLease for Scope {
	fn snapshot(&self) -> &Snapshot {
		&self.snapshot
	}
	fn subjects(&self) -> &[String] {
		&self.subjects
	}
	fn environment(&self) -> &Value {
		&self.environment
	}
	async fn record(&mut self, records: &[(Evaluation, Decision)]) -> Result<()> {
		self.decisions.extend_from_slice(records);
		Ok(())
	}
}
#[async_trait]
impl CreateScope for Scope {
	fn execution_node(&self) -> &str {
		"aidash://local/brave-otter-k3m9q2xa"
	}
	async fn node_resource(
		&mut self,
		run: &RunMetadata,
	) -> Result<aidash_domain::policy::Resource> {
		Ok(aidash_domain::policy::Resource {
			tenant: "tenant".into(),
			kind: "node".into(),
			id: run.node.to_string(),
			attributes: json!({}),
		})
	}
	async fn replay(&mut self, _: &RunMetadata, _: &str, _: &Create) -> Result<Option<Subnode>> {
		Ok(None)
	}
	async fn creator_authority(&mut self, _: &RunMetadata) -> Result<Allowance> {
		Ok(Allowance::default())
	}
	async fn approved_member_authority(&mut self, _: &EntityRef) -> Result<Allowance> {
		Ok(self.member_required.clone())
	}
	async fn insert(&mut self, run: &RunMetadata, _: &str, input: &Create) -> Result<Subnode> {
		self.inserted += 1;
		let now = Utc::now();
		Ok(Subnode {
			id: SubnodeId(Uuid::from_u128(4)),
			tenant: "tenant".into(),
			node: run.home_node.clone(),
			creator_run_id: run.id,
			creator_task_id: run.task_id,
			creator_agent: EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			leader: input.leader.clone(),
			members: input
				.members
				.iter()
				.map(|a| Member {
					agent_id: a.id.clone(),
					agent_version: a.version.clone(),
					added_by_run_id: run.id,
					added_at: now,
				})
				.collect(),
			allowance: input.allowance.clone(),
			thread_id: Uuid::from_u128(5),
			title: input.title.clone(),
			state: State::Active,
			created_at: now,
			ended_at: None,
			ended_reason: None,
		})
	}
}

/// Creating a Subnode is an ordinary member action (#1012, ADR 0143): an
/// approved agent in the members group needs no named grant.
#[tokio::test]
async fn a_member_agent_creates_a_subnode_without_a_named_grant() {
	let mut scope = scope();
	let created = create(&mut scope, &run(), "key", &input()).await.unwrap();
	assert_eq!(created.creator_run_id, run().id);
	assert_eq!(scope.inserted, 1);
	assert_eq!(scope.decisions.len(), 1);
	assert!(
		scope
			.decisions
			.iter()
			.all(|(evaluation, _)| evaluation.subject == scope.subjects[1])
	);
}

#[tokio::test]
async fn receiving_conductor_needs_both_the_mapped_person_and_its_own_creation_authority() {
	let mut scope = scope();
	let mut run = run();
	run.agent_id = aidash_domain::tool::conductor::ID.into();
	run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let executor = run.executor_subject("aidash://local");
	scope.subjects = vec![tenancy::OWNER.into(), executor.clone()];
	assert!(
		create(&mut scope, &run, "local-extra-subject", &input())
			.await
			.is_err()
	);
	run.home_node = "aidash://other/brave-otter-k3m9q2xa".into();
	assert!(
		create(&mut scope, &run, "missing-authority", &input())
			.await
			.is_err()
	);
	assert_eq!(scope.inserted, 0);
	admin::add_agent_subject(
		&mut scope.snapshot.bundle,
		&executor,
		&run.node,
		&[tenancy::MEMBERS.to_string()].into(),
	)
	.unwrap();
	scope.grant();
	create(&mut scope, &run, "consenting", &input())
		.await
		.unwrap();
	assert_eq!(scope.inserted, 1);
	assert_eq!(scope.decisions.last().unwrap().0.subject, executor);
}

#[tokio::test]
async fn conductor_creates_a_team_only_while_the_requester_may_create_a_subnode() {
	let mut run = run();
	run.agent_id = aidash_domain::tool::conductor::ID.into();
	run.agent_version = aidash_domain::tool::conductor::VERSION.into();
	let mut scope = scope();
	scope.subjects.truncate(1);
	create(&mut scope, &run, "first", &input()).await.unwrap();
	assert_eq!(scope.decisions[0].0.subject, tenancy::OWNER);
	scope.snapshot.bundle.policies.push(Policy {
		id: "refuse-team".into(),
		effect: Effect::Deny,
		subjects: SubjectSelector {
			ids: [tenancy::OWNER.to_owned()].into(),
			..Default::default()
		},
		actions: [admin::SUBNODE_CREATE.into()].into(),
		resources: ResourceSelector {
			kinds: ["node".into()].into(),
			ids: Default::default(),
		},
		condition: None,
	});
	assert!(matches!(
		create(&mut scope, &run, "next", &input()).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(scope.inserted, 1);
}

#[tokio::test]
async fn creation_refuses_uncovered_members_but_admits_the_creator_agent() {
	// Nesting and the number of Subnodes are not limited (#1012, ADR 0143), and a
	// remote Run's consent comes from the Federation tool lists (ADR 0139).
	let mut scope = scope();
	scope.grant();
	scope.member_required.tools.insert("private@1".into());
	assert!(
		matches!(create(&mut scope, &run(), "key", &input()).await, Err(error) if error.to_string() == "A member needs the tool named here, which is outside the allowance.")
	);
	assert_eq!(scope.inserted, 0);
	scope.member_required = Allowance::default();
	let mut request = input();
	request.members.push(EntityRef {
		id: run().agent_id,
		version: "2".into(),
	});
	let created = create(&mut scope, &run(), "key", &request).await.unwrap();
	assert!(
		created
			.members
			.iter()
			.any(|member| member.agent_id == run().agent_id)
	);
}

fn list(patterns: &[&str]) -> aidash_domain::federation::tool_lists::ToolList {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	ToolList::new(patterns.iter().map(|p| ToolPattern::new(*p).unwrap())).unwrap()
}
fn keys(names: &[&str]) -> BTreeSet<String> {
	names.iter().map(|name| (*name).to_owned()).collect()
}
fn lists(
	request: &[&str],
	allowance: &[&str],
	block: &[&str],
) -> aidash_domain::federation::tool_lists::OwnedRemoteToolLists {
	aidash_domain::federation::tool_lists::OwnedRemoteToolLists {
		request: list(request),
		allowance: list(allowance),
		block: list(block),
		..Default::default()
	}
}

#[test]
fn a_member_needs_every_tool_to_pass_both_lists_of_the_creating_run() {
	let both = lists(
		&["file_read", "registry:github/*"],
		&["file_read", "registry:github/create_issue"],
		&[],
	);
	assert!(
		within_federation_lists(&both, &keys(&["file_read", "registry:github/create_issue"]))
			.is_ok()
	);
	// Listed by the Home only, by the receiver only, and by neither.
	for lacking in [
		"registry:github/list_issues",
		"file_search",
		"registry:gitlab/x",
	] {
		assert!(
			matches!(
				within_federation_lists(&both, &keys(&["file_read", lacking])),
				Err(Error::ToolRefused(refusal)) if matches!(
					refusal.as_ref(),
					aidash_domain::tool::ReceiptRefusal::Coordination(
						aidash_domain::coordination::Refusal::Subnode(
							aidash_domain::subnodes::Refusal::MemberToolOutsideFederationLists(key)
						)
					) if key == lacking
				)
			),
			"{lacking}"
		);
	}
}

#[test]
fn a_block_and_a_reach_that_never_refuse_the_member_whatever_the_lists_say() {
	let blocked = lists(&["*"], &["*"], &["file_read"]);
	assert!(within_federation_lists(&blocked, &keys(&["file_read"])).is_err());
	assert!(within_federation_lists(&blocked, &keys(&["file_search"])).is_ok());
	// `duty_list` is Reach never: no list makes it usable.
	assert!(within_federation_lists(&lists(&["*"], &["*"], &[]), &keys(&["duty_list"])).is_err());
}

#[test]
fn run_reach_and_coordination_tools_need_no_list_entry() {
	let empty = lists(&[], &[], &[]);
	assert!(
		within_federation_lists(
			&empty,
			&keys(&[
				"journal_read",
				"subnode_message",
				"task_create",
				"agent_discover"
			])
		)
		.is_ok()
	);
	// A run-only answer on either side counts, as it does for the creating Run's own calls.
	let mut answered = lists(&["shell"], &[], &[]);
	answered.run_allowance = list(&["shell"]);
	assert!(within_federation_lists(&answered, &keys(&["shell"])).is_ok());
}

struct Management {
	subnode: Subnode,
	member_required: Allowance,
	has_work: bool,
	effects: Vec<&'static str>,
	/// The Root Task of each Task the fake knows.
	flows: std::collections::BTreeMap<Uuid, Uuid>,
}
impl Management {
	fn new() -> Self {
		let run = run();
		let now = Utc::now();
		Self {
			subnode: Subnode {
				id: SubnodeId(Uuid::from_u128(4)),
				tenant: "tenant".into(),
				node: run.home_node.clone(),
				creator_run_id: run.id,
				creator_task_id: run.task_id,
				creator_agent: EntityRef {
					id: run.agent_id,
					version: run.agent_version,
				},
				leader: Some(agent()),
				members: vec![Member {
					agent_id: "leader".into(),
					agent_version: "1".into(),
					added_by_run_id: run.id,
					added_at: now,
				}],
				allowance: Allowance::default(),
				thread_id: Uuid::from_u128(5),
				title: None,
				state: State::Active,
				created_at: now,
				ended_at: None,
				ended_reason: None,
			},
			member_required: Allowance::default(),
			has_work: false,
			effects: vec![],
			flows: Default::default(),
		}
	}
}
#[async_trait]
impl crate::ports::subnodes::ManageScope for Management {
	async fn flow_roots(
		&mut self,
		tasks: &[Uuid],
	) -> Result<std::collections::BTreeMap<Uuid, Uuid>> {
		Ok(tasks
			.iter()
			.filter_map(|task| Some((*task, *self.flows.get(task)?)))
			.collect())
	}
	async fn lock(&mut self, id: SubnodeId) -> Result<Option<Subnode>> {
		Ok((id == self.subnode.id).then(|| self.subnode.clone()))
	}
	async fn creator_authority(&mut self, subnode: &Subnode) -> Result<Allowance> {
		Ok(subnode.allowance.clone())
	}
	async fn approved_member_authority(&mut self, _: &Subnode, _: &EntityRef) -> Result<Allowance> {
		Ok(self.member_required.clone())
	}
	async fn member_has_active_work(&mut self, _: &Subnode, _: &EntityRef) -> Result<bool> {
		Ok(self.has_work)
	}
	async fn add_member(&mut self, _: &Subnode, _: &EntityRef, _: Uuid) -> Result<()> {
		self.effects.push("add");
		Ok(())
	}
	async fn remove_member(&mut self, _: &Subnode, _: &EntityRef) -> Result<()> {
		self.effects.push("remove");
		Ok(())
	}
	async fn task(
		&mut self,
		_: &Subnode,
		_: &RunMetadata,
		_: &str,
		_: &str,
		_: &str,
		_: Option<subnodes::JournalRange>,
		_: Option<aidash_domain::TaskModel>,
	) -> Result<Uuid> {
		self.effects.push("task");
		Ok(Uuid::from_u128(6))
	}
	async fn dissolve(&mut self, _: &Subnode, _: subnodes::EndReason) -> Result<()> {
		self.effects.push("dissolve");
		Ok(())
	}
	async fn message_creator(
		&mut self,
		_: &Subnode,
		_: &RunMetadata,
		_: &str,
		_: &str,
	) -> Result<()> {
		self.effects.push("message");
		Ok(())
	}
}
#[tokio::test]
async fn management_requires_creator_or_member_and_preserves_leader() {
	let mut scope = Management::new();
	let id = scope.subnode.id;
	let mut member = run();
	member.id = Uuid::from_u128(9);
	member.thread_id = scope.subnode.thread_id;
	member.agent_id = "leader".into();
	let mut outsider = member.clone();
	outsider.agent_id = "outsider".into();
	assert!(matches!(
		task(
			&mut scope, &member, id, "key", "title", "request", None, None
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(matches!(
		message(&mut scope, &outsider, id, "key", "text").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(matches!(
		remove_member(&mut scope, &run(), id, &agent()).await,
		Err(Error::ToolRefused(_))
	));
	assert!(scope.effects.is_empty());
	task(
		&mut scope,
		&run(),
		id,
		"key",
		"title",
		"request",
		None,
		None,
	)
	.await
	.unwrap();
	message(&mut scope, &member, id, "key", "text")
		.await
		.unwrap();
	assert_eq!(scope.effects, ["task", "message"]);
}
#[tokio::test]
async fn addition_refuses_an_uncovered_binding_and_dissolution_requires_creator() {
	let mut scope = Management::new();
	let id = scope.subnode.id;
	let candidate = EntityRef {
		id: "worker".into(),
		version: "1".into(),
	};
	scope.member_required.tools.insert("outside@1".into());
	assert!(matches!(
		add_member(&mut scope, &run(), id, &candidate).await,
		Err(Error::ToolRefused(_))
	));
	let mut outsider = run();
	outsider.id = Uuid::from_u128(99);
	assert!(matches!(
		dissolve(&mut scope, &outsider, id).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.effects.is_empty());
	dissolve(&mut scope, &run(), id).await.unwrap();
	assert_eq!(scope.effects, ["dissolve"]);
}

/// The creating Agent deletes its Subnode from another Run of the same flow,
/// but not from a flow of the same person that did not create it (#1012
/// decision 46).
#[rstest::rstest]
#[case::same_flow(Uuid::from_u128(2), true)]
#[case::another_flow_of_the_same_person(Uuid::from_u128(77), false)]
#[tokio::test]
async fn only_the_creating_flow_deletes_a_subnode(#[case] flow: Uuid, #[case] allowed: bool) {
	// Arrange: a later Run of the creating Agent, on Task 21, whose flow is
	// `flow`; the creating Run's Task 2 is its own Root Task.
	let mut scope = Management::new();
	let id = scope.subnode.id;
	let mut later = run();
	later.id = Uuid::from_u128(20);
	later.task_id = Uuid::from_u128(21);
	scope.flows.insert(Uuid::from_u128(2), Uuid::from_u128(2));
	scope.flows.insert(later.task_id, flow);
	// Act
	let result = dissolve(&mut scope, &later, id).await;
	// Assert
	assert_eq!(result.is_ok(), allowed, "{result:?}");
	assert_eq!(scope.effects.len(), usize::from(allowed));
}

#[derive(Default)]
struct Ending {
	marks: Vec<subnodes::EndReason>,
	controls: Vec<(Uuid, aidash_domain::RunControlAction)>,
}
#[async_trait]
impl crate::ports::subnodes::EndScope for Ending {
	async fn active_subnodes(&mut self, creator: Uuid) -> Result<Vec<(SubnodeId, Uuid)>> {
		Ok(if creator == run().id {
			vec![(SubnodeId(Uuid::from_u128(4)), Uuid::from_u128(5))]
		} else {
			vec![]
		})
	}
	async fn mark_ended(
		&mut self,
		_: SubnodeId,
		_: Uuid,
		reason: subnodes::EndReason,
	) -> Result<()> {
		self.marks.push(reason);
		Ok(())
	}
	async fn member_runs(&mut self, _: Uuid, _: bool) -> Result<Vec<(Uuid, bool)>> {
		Ok(vec![(Uuid::from_u128(8), true), (Uuid::from_u128(9), true)])
	}
	async fn control_run(
		&mut self,
		run: Uuid,
		action: aidash_domain::RunControlAction,
		_: aidash_domain::ControlSource,
	) -> Result<()> {
		self.controls.push((run, action));
		Ok(())
	}
}
#[tokio::test]
async fn creator_pause_preserves_subnode_and_terminal_end_cancels_members() {
	use aidash_domain::{ControlSource, RunControlAction};
	let mut scope = Ending::default();
	control_for_creator(
		&mut scope,
		run().id,
		RunControlAction::Pause,
		ControlSource::DeploymentAdministrator,
		None,
	)
	.await
	.unwrap();
	assert!(scope.marks.is_empty());
	assert_eq!(
		scope.controls,
		[
			(Uuid::from_u128(8), RunControlAction::Pause),
			(Uuid::from_u128(9), RunControlAction::Pause)
		]
	);
	scope.controls.clear();
	control_for_creator(
		&mut scope,
		run().id,
		RunControlAction::Cancel,
		ControlSource::System,
		Some(subnodes::EndReason::CreatorFailed),
	)
	.await
	.unwrap();
	assert_eq!(scope.marks, [subnodes::EndReason::CreatorFailed]);
	assert_eq!(
		scope.controls,
		[
			(Uuid::from_u128(8), RunControlAction::Cancel),
			(Uuid::from_u128(9), RunControlAction::Cancel)
		]
	);
}

/// Records the order of calls, to show what an end locks before it appends.
#[derive(Default)]
struct Logged {
	calls: Vec<&'static str>,
}
#[async_trait]
impl crate::ports::subnodes::EndScope for Logged {
	async fn active_subnodes(&mut self, creator: Uuid) -> Result<Vec<(SubnodeId, Uuid)>> {
		self.calls.push("subnodes");
		let thread = if creator == run().id { 5 } else { 6 };
		Ok(vec![(
			SubnodeId(Uuid::from_u128(thread + 10)),
			Uuid::from_u128(thread),
		)])
	}
	async fn mark_ended(&mut self, _: SubnodeId, _: Uuid, _: subnodes::EndReason) -> Result<()> {
		self.calls.push("mark_ended");
		Ok(())
	}
	async fn member_runs(&mut self, thread: Uuid, _: bool) -> Result<Vec<(Uuid, bool)>> {
		self.calls.push("runs");
		Ok(if thread == Uuid::from_u128(5) {
			vec![(Uuid::from_u128(8), true)]
		} else {
			vec![(run().id, true)]
		})
	}
	async fn control_run(
		&mut self,
		_: Uuid,
		_: aidash_domain::RunControlAction,
		_: aidash_domain::ControlSource,
	) -> Result<()> {
		self.calls.push("control_run");
		Ok(())
	}
}
#[tokio::test]
async fn an_end_locks_nested_subnodes_before_any_effect_and_visits_a_cycle_once() {
	use aidash_domain::{ControlSource, RunControlAction};
	let mut scope = Logged::default();
	control_for_creator(
		&mut scope,
		run().id,
		RunControlAction::Cancel,
		ControlSource::System,
		Some(subnodes::EndReason::CreatorCancelled),
	)
	.await
	.unwrap();
	assert_eq!(
		scope.calls,
		[
			"subnodes",
			"runs",
			"subnodes",
			"runs",
			"mark_ended",
			"mark_ended",
			"control_run"
		]
	);
	let mut locking = Logged::default();
	lock_end(&mut locking, run().id).await.unwrap();
	assert_eq!(locking.calls, ["subnodes", "runs", "subnodes", "runs"]);
}

#[tokio::test]
async fn creator_agent_can_be_added_as_member() {
	let mut scope = Management::new();
	let id = scope.subnode.id;
	let creator = scope.subnode.creator_agent.clone();
	add_member(&mut scope, &run(), id, &creator).await.unwrap();
	assert_eq!(scope.effects, ["add"]);
}

/// A creating Run whose Agent version stands as the Tenant says (#1012).
struct Removal {
	ending: Ending,
	creator: Option<(EntityRef, String)>,
	catalog: Option<bool>,
	subject: Option<bool>,
	asked: Vec<String>,
}
impl Removal {
	fn new(catalog: Option<bool>, subject: Option<bool>) -> Self {
		Self {
			ending: Ending::default(),
			creator: Some((
				EntityRef {
					id: "creator".into(),
					version: "1".into(),
				},
				"aidash://local/brave-otter-k3m9q2xa".into(),
			)),
			catalog,
			subject,
			asked: vec![],
		}
	}
}
#[async_trait]
impl crate::ports::subnodes::EndScope for Removal {
	async fn active_subnodes(&mut self, creator: Uuid) -> Result<Vec<(SubnodeId, Uuid)>> {
		self.ending.active_subnodes(creator).await
	}
	async fn mark_ended(
		&mut self,
		id: SubnodeId,
		thread: Uuid,
		reason: subnodes::EndReason,
	) -> Result<()> {
		self.ending.mark_ended(id, thread, reason).await
	}
	async fn member_runs(&mut self, thread: Uuid, resuming: bool) -> Result<Vec<(Uuid, bool)>> {
		self.ending.member_runs(thread, resuming).await
	}
	async fn control_run(
		&mut self,
		run: Uuid,
		action: aidash_domain::RunControlAction,
		source: aidash_domain::ControlSource,
	) -> Result<()> {
		assert_eq!(source, aidash_domain::ControlSource::Tenant);
		self.ending.control_run(run, action, source).await
	}
}
#[async_trait]
impl crate::ports::subnodes::CreatorRemovalScope for Removal {
	async fn lock_creator(&mut self, creator: Uuid) -> Result<Option<(EntityRef, String)>> {
		assert_eq!(creator, run().id);
		Ok(self.creator.clone())
	}
	async fn catalog_enabled(&mut self, node: &str, agent: &EntityRef) -> Result<Option<bool>> {
		self.asked
			.push(format!("catalog {node} {}@{}", agent.id, agent.version));
		Ok(self.catalog)
	}
	async fn subject_enabled(&mut self, subject: &str) -> Result<Option<bool>> {
		self.asked.push(format!("subject {subject}"));
		Ok(self.subject)
	}
}

#[rstest::rstest]
#[case::approval_withdrawn(Some(false), Some(true), true)]
#[case::subject_disabled(Some(true), Some(false), true)]
#[case::still_usable(Some(true), Some(true), false)]
#[case::no_approval_row(None, Some(true), false)]
#[case::absent_from_policy_and_catalog(None, None, false)]
#[tokio::test]
async fn a_disabled_creator_deletes_its_subnodes_and_an_absent_one_does_not(
	#[case] catalog: Option<bool>,
	#[case] subject: Option<bool>,
	#[case] removed: bool,
) {
	use aidash_domain::RunControlAction;
	let mut scope = Removal::new(catalog, subject);
	let ended = end_if_creator_removed(&mut scope, run().id).await.unwrap();
	assert_eq!(ended, removed);
	// Both facts are read on the creator's own Node, for its exact version.
	assert_eq!(
		scope.asked,
		[
			"catalog aidash://local/brave-otter-k3m9q2xa creator@1",
			"subject aidash://local/brave-otter-k3m9q2xa/agents/creator@1"
		]
	);
	if removed {
		assert_eq!(
			scope.ending.marks,
			[subnodes::EndReason::CreatorAgentRemoved]
		);
		assert_eq!(
			scope.ending.controls,
			[
				(Uuid::from_u128(8), RunControlAction::Cancel),
				(Uuid::from_u128(9), RunControlAction::Cancel)
			]
		);
	} else {
		assert!(scope.ending.marks.is_empty());
		assert!(scope.ending.controls.is_empty());
	}
}

#[tokio::test]
async fn a_creator_without_active_subnodes_reads_nothing_more() {
	let mut scope = Removal::new(Some(false), Some(false));
	scope.creator = None;
	assert!(!end_if_creator_removed(&mut scope, run().id).await.unwrap());
	assert!(scope.asked.is_empty());
	assert!(scope.ending.marks.is_empty());
}
