//! Source use cases reuse audited fake Home transactions while exercising independent actor state.
use super::*;
use crate::{
	authorization::source::grants as use_case,
	ports::authorization::source::{
		SourceAuthorityScope, SourcePeerScope,
		grants::{GrantRepository, GrantScope},
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::policy::{PolicyBundle, SubjectKind};
use std::sync::atomic::{AtomicUsize, Ordering};
struct SourceRepository {
	repository: Repository,
	task: Task,
	subjects: Vec<String>,
	bundle: PolicyBundle,
	current: Option<Grant>,
	cache: Arc<use_case::GrantPeerCache>,
	live: bool,
	races: Arc<AtomicUsize>,
	saved_unauthorized: bool,
	hidden_reads: bool,
	subnode_thread: bool,
	/// The Home holds no admission for the grant.
	unadmitted: bool,
	/// What the receiver answers when the Home inspects; unreachable without one.
	inspected: Option<Inspection>,
}
struct SourceSession {
	repository: Repository,
	task: Task,
	subjects: Vec<String>,
	bundle: PolicyBundle,
	current: Option<Grant>,
	live: bool,
	races: Arc<AtomicUsize>,
	hidden_reads: bool,
	subnode_thread: bool,
	unadmitted: bool,
}
impl Drop for SourceSession {
	fn drop(&mut self) {
		self.repository.state.lock().unwrap().scopes -= 1;
	}
}
impl SourceRepository {
	fn new() -> Self {
		let executor = aidash_domain::agent_subject(&receiver(), "agent", "1.0.0");
		let mut current = grant(false);
		current.node_id = receiver();
		current.subject_chain.push(executor.clone());
		Self {
			repository: Repository::default(),
			task: task(),
			subjects: vec!["requester".into()],
			bundle: serde_json::from_value(
				json!({"tenant":"tenant","subjects":{executor:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"delegated_by":null}}}),
			)
			.unwrap(),
			current: Some(current),
			cache: Default::default(),
			live: true,
			races: Arc::new(AtomicUsize::new(0)),
			saved_unauthorized: false,
			hidden_reads: false,
			subnode_thread: false,
			unadmitted: false,
			inspected: None,
		}
	}
	fn scope(&self) -> SourceSession {
		self.repository.state.lock().unwrap().scopes += 1;
		SourceSession {
			repository: self.repository.clone(),
			task: self.task.clone(),
			subjects: self.subjects.clone(),
			bundle: self.bundle.clone(),
			current: self.current.clone(),
			live: self.live,
			races: self.races.clone(),
			hidden_reads: self.hidden_reads,
			subnode_thread: self.subnode_thread,
			unadmitted: self.unadmitted,
		}
	}
}
#[async_trait]
impl GrantRepository for SourceRepository {
	type Scope = SourceSession;
	type SourceScope<'o> = SourceSession;
	fn peer_cache(&self) -> Arc<use_case::GrantPeerCache> {
		self.cache.clone()
	}
	async fn check_dependency(
		&self,
		_: &aidash_domain::federation::route::Route,
		_: &aidash_domain::federation::dependencies::Input,
		_: std::time::Duration,
	) -> crate::ports::federation::dependencies::Check {
		panic!("no dependency edges in this fixture")
	}
	fn source_identity(&self) -> Option<ExecutionPrincipal> {
		HomeRepository::identity(&self.repository)
	}
	fn validation(&self) -> crate::registry::DefinitionValidation {
		assert!(
			self.inspected.is_some(),
			"early authority regressions must not reach inspection validation"
		);
		crate::marketplace::installations::tests::validation()
	}
	async fn source_begin<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
	) -> Result<SourceSession> {
		self.repository.call("source_begin");
		Ok(self.scope())
	}
	async fn source_grant(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		_: &str,
	) -> Result<Option<Grant>> {
		self.repository.call("source_grant");
		Ok(self.current.clone())
	}
	async fn begin_grant(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Grant,
	) -> Result<SourceSession> {
		self.repository.call("begin_saved");
		if self.saved_unauthorized {
			Err(Error::Unauthorized)
		} else {
			Ok(self.scope())
		}
	}
	async fn source_request<T: DeserializeOwned + Send>(
		&self,
		_: &str,
		_: &str,
		path: &str,
		input: &Value,
		_: &ExecutionPrincipal,
	) -> Result<T> {
		self.repository.call("source_rpc");
		self.repository
			.state
			.lock()
			.unwrap()
			.requests
			.push((path.into(), input.clone()));
		if let Some(inspected) = &self.inspected {
			return Ok(serde_json::from_value(json!(inspected))?);
		}
		Err(Error::upstream(
			crate::upstream::Service::Federation,
			"call receiver",
			"receiver unavailable",
		))
	}
}
#[async_trait]
impl HomeScope for SourceSession {
	async fn human_requests(
		&mut self,
		_: Uuid,
		_: Uuid,
	) -> Result<Vec<aidash_domain::HumanRequest>> {
		Ok(vec![])
	}
	async fn close_human_requests(&mut self, _: Uuid, _: Uuid) -> Result<()> {
		Ok(())
	}
	async fn answer_human(
		&mut self,
		_: Uuid,
		_: Uuid,
		_: Uuid,
		_: Value,
	) -> Result<aidash_domain::HumanRequest> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}

	fn identity(&self) -> ExecutionPrincipal {
		principal()
	}
	fn is_human(&self) -> bool {
		true
	}
	fn resource(&self, kind: &str, id: Uuid, attributes: Value) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.to_string(),
			attributes,
		}
	}
	async fn hold_task(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("task.hold");
		Ok(())
	}
	async fn task_read(&mut self, _: Uuid) -> Result<Task> {
		self.repository.call("task.read");
		Ok(self.task.clone())
	}
	async fn control_task(&mut self, _: Uuid, _: bool) -> Result<Option<Task>> {
		self.repository.call("task.control_projection");
		let mut task = self.task.clone();
		if self
			.races
			.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
			.is_ok()
		{
			task.revision += 1;
		}
		Ok(Some(task))
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		Ok(self.resource("task", task.id, json!({})))
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		Ok(self.resource("thread", id, json!({})))
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		self.repository.call(action);
		if self.repository.state.lock().unwrap().denied == Some(action) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn task_grant(&mut self, _: Uuid, _: Uuid) -> Result<Option<Grant>> {
		self.repository.call("grant.by_task");
		Ok(Some(grant(self.repository.state.lock().unwrap().semantic)))
	}
	async fn may(&mut self, _: &Resource, _: &str) -> Result<bool> {
		Ok(true)
	}
	async fn call_declined(&mut self, _: Uuid, _: Value) -> Result<()> {
		Ok(())
	}
	async fn requester_grant(&mut self, _: Uuid, _: Uuid) -> Result<Option<Grant>> {
		Ok(Some(grant(self.repository.state.lock().unwrap().semantic)))
	}
	async fn binding_for_update(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		self.repository.call("binding_for_update");
		self.binding(grant).await
	}
	async fn binding(&mut self, _: Uuid) -> Result<Option<HomeBinding>> {
		if self.unadmitted {
			return Ok(None);
		}
		let changed = self.repository.state.lock().unwrap().binding_changed;
		Ok(Some(HomeBinding {
			grant_id: Uuid::from_u128(4),
			admission_id: Uuid::from_u128(5),
			task_id: task().id,
			task_revision: 7,
			initial_task: if changed { json!({}) } else { json!(task()) },
			activated: true,
		}))
	}
	async fn grants(&mut self, _: Uuid) -> Result<Vec<Grant>> {
		let state = self.repository.state.lock().unwrap();
		Ok((0..state.grants.max(1))
			.map(|n| {
				let mut g = grant(state.semantic);
				g.id = Uuid::from_u128(4 + n as u128);
				g
			})
			.collect())
	}
	async fn holder_grants(&mut self, _: Uuid) -> Result<Vec<Grant>> {
		Ok(vec![])
	}
	async fn delegation_grants(&mut self, _: &Task, _: &str) -> Result<Vec<Grant>> {
		Ok(vec![grant(false)])
	}
	async fn insert_binding(
		&mut self,
		_: Uuid,
		_: Uuid,
		_: &Admission,
		_: &Description,
	) -> Result<()> {
		self.repository.call("insert_binding");
		Ok(())
	}
	async fn revoke(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("revoke");
		Ok(())
	}
	async fn delivered_inputs(&mut self, _: Uuid, _: Uuid) -> Result<Vec<String>> {
		self.repository.call("delivered_inputs");
		Ok(vec!["delivered-key".into()])
	}
	async fn cancel_task(
		&mut self,
		_: Uuid,
		revision: i64,
		owner: &str,
		_: Uuid,
		keys: &[String],
	) -> Result<Task> {
		self.repository.call("cancel_task");
		self.repository.state.lock().unwrap().cancelled =
			Some((revision, owner.into(), keys.to_vec()));
		let mut task = task();
		task.revision += 1;
		task.status = TaskStatus::Cancelled;
		Ok(task)
	}
	async fn binding_revision(&mut self, _: Uuid, revision: i64) -> Result<()> {
		self.repository.state.lock().unwrap().revision = Some(revision);
		Ok(())
	}
	async fn mark_activated(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("mark_activated");
		Ok(())
	}
	async fn resume_semantic(&mut self, _: Uuid, _: Uuid, _: Uuid, _: &str) -> Result<()> {
		self.repository.call("resume_semantic");
		Ok(())
	}
	async fn remote_semantic_sources(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("semantic_sources");
		Ok(())
	}
	async fn grant_output_visible(&mut self, _: Uuid) -> Result<bool> {
		Ok(!self.repository.state.lock().unwrap().output_hidden)
	}
	async fn receipt(&mut self, _: Uuid) -> Result<Option<Value>> {
		self.repository.call("receipt");
		Ok(None)
	}
	async fn provenance(&mut self, _: Option<Value>) -> Result<Option<Provenance>> {
		self.repository.call("provenance");
		Ok(None)
	}
	async fn create_task(
		&mut self,
		_: Uuid,
		input: &NewTask,
		subject: &str,
		key: &str,
	) -> Result<Task> {
		self.repository.state.lock().unwrap().created =
			Some((input.clone(), subject.into(), key.into()));
		Ok(task())
	}
}
#[async_trait]
impl SourceAuthorityScope for SourceSession {
	fn source_subjects(&self) -> &[String] {
		&self.subjects
	}
	fn source_replace_subjects(&mut self, subjects: Vec<String>) {
		self.subjects = subjects;
	}
	fn source_bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	fn source_context(&mut self, _: Value) {}
	fn source_resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	async fn generation_home(&mut self, _: &Task, _: &str, _: Option<&Value>) -> Result<()> {
		Ok(())
	}
	async fn source_thread(&mut self, id: Uuid) -> Result<Resource> {
		HomeScope::thread(self, id).await
	}
	async fn source_task_resource(&mut self, task: &Task) -> Result<Resource> {
		HomeScope::task_resource(self, task).await
	}
	async fn source_require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		HomeScope::require(self, resource, action).await
	}
}
#[async_trait]
impl SourcePeerScope for SourceSession {
	async fn route(
		&mut self,
		node: &str,
	) -> Result<Option<aidash_domain::federation::route::Route>> {
		Ok(Some(crate::test_support::foreign_route(node)))
	}
}
#[async_trait]
impl GrantScope for SourceSession {
	async fn require_discoverable_agent(
		&mut self,
		_: &aidash_domain::nodes::NodeAddress,
		_: &aidash_domain::registry::EntityRef,
	) -> Result<()> {
		self.repository.call("require_discoverable_agent");
		Ok(())
	}
	async fn registered_tool_request(
		&mut self,
		_: &str,
	) -> Result<Option<aidash_domain::federation::tool_lists::FederationToolRequest>> {
		Ok(None)
	}
	fn home_address(&self) -> String {
		aidash_domain::nodes::NodeAddress::derived("aidash://home", "home").to_string()
	}
	fn replace_subjects(&mut self, subjects: Vec<String>) {
		self.subjects = subjects;
	}
	fn append_subject(&mut self, subject: String) {
		self.subjects.push(subject);
	}
	async fn record_refusal(&mut self, _: &aidash_domain::policy::Resource, _: &str) -> Result<()> {
		self.repository.call("record_refusal");
		Ok(())
	}
	async fn inherit_task_origin(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("inherit_origin");
		Ok(())
	}
	async fn is_subnode_thread(&mut self, _: Uuid) -> Result<bool> {
		Ok(self.subnode_thread)
	}
	async fn command_lock(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("command_lock");
		Ok(())
	}
	async fn current_grant(&mut self, _: Uuid) -> Result<Grant> {
		self.repository.call("current_grant");
		self.current
			.clone()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	}
	async fn live(&mut self, _: Uuid) -> Result<bool> {
		self.repository.call("live");
		Ok(self.live)
	}
	async fn locked_task(&mut self, _: Uuid, _: bool) -> Result<Task> {
		self.repository.call("locked_task");
		Ok(self.task.clone())
	}
	fn set_dependency_checks(&mut self, _: Option<use_case::DependencyChecks>) {}
	async fn release_probe(self) -> Result<()> {
		Ok(())
	}
	async fn grant_reads_visible(&mut self, _: Uuid) -> Result<bool> {
		self.repository.call("grant_reads_visible");
		Ok(!self.hidden_reads)
	}
	async fn semantic_binding(
		&mut self,
		_: &Task,
		_: &str,
		_: &Inspection,
		_: &Request,
	) -> Result<Binding> {
		self.repository.call("semantic_binding");
		Ok(Binding::Disabled {})
	}
	async fn insert_grant(&mut self, _: &PrepareInput, _: &Task, _: &Value) -> Result<u64> {
		panic!("rejected preparation must not persist")
	}
	async fn persist_semantic(&mut self, _: Uuid, _: &Value) -> Result<()> {
		panic!("rejected preparation must not persist semantic binding")
	}
	async fn revocation_grant(&mut self, _: Uuid, _: Uuid) -> Result<Option<Grant>> {
		self.repository.call("revocation_grant");
		Ok(self.current.clone())
	}
	async fn revoke_locked(&mut self, _: Uuid) -> Result<()> {
		self.repository.call("revoke_locked");
		Ok(())
	}
	async fn event(&mut self, _: Uuid, kind: &str, _: Value) -> Result<()> {
		self.repository.call(kind);
		Ok(())
	}
	async fn finish(self, result: Result<()>) -> Result<()> {
		self.repository.call(if result.is_ok() {
			"commit"
		} else {
			"rollback_with_denial_audit"
		});
		result
	}
}
/// The receiving Node's address.
fn receiver() -> String {
	aidash_domain::nodes::NodeAddress::derived("aidash://receiver", "receiver").to_string()
}
fn input() -> PrepareInput {
	PrepareInput {
		task_model: None,
		id: Uuid::from_u128(4),
		node_id: receiver(),
		agent: EntityRef {
			id: "agent".into(),
			version: "1.0.0".into(),
		},
		ttl_seconds: 3600,
		semantic: Request::Disabled {},
	}
}
#[rstest]
#[case("nil")]
#[case("short")]
#[case("long")]
#[tokio::test]
async fn invalid_preparation_never_opens_authority_or_persists(#[case] invalid: &str) {
	let repository = SourceRepository::new();
	let mut input = input();
	match invalid {
		"nil" => input.id = Uuid::nil(),
		"short" => input.ttl_seconds = 0,
		"long" => input.ttl_seconds = 3601,
		_ => panic!("unknown invalid input"),
	}
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|use_case::prepare(outside,&repository,task().id,input).await).await,Err(Error::Invalid(ref text)) if text=="invalid remote grant destination or lifetime")
	);
	assert!(repository.repository.calls().is_empty());
}
#[rstest]
#[tokio::test]
async fn preparation_inherits_original_authority_before_checking_assignment() {
	let repository = SourceRepository::new();
	assert!(
		matches!(crate::OutsideTx::test_root(async |outside|use_case::prepare(outside,&repository,task().id,input()).await).await,Err(Error::Conflict(ref text)) if text=="task is already assigned")
	);
	assert_eq!(
		repository.repository.calls(),
		vec![
			"source_begin",
			"inherit_origin",
			"task.read",
			"rollback_with_denial_audit"
		]
	);
}

#[tokio::test]
async fn subnode_tasks_cannot_prepare_a_remote_grant() {
	let mut repository = SourceRepository::new();
	repository.task.status = TaskStatus::Open;
	repository.subnode_thread = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::prepare(
			outside,
			&repository,
			task().id,
			input()
		)
		.await)
		.await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::SubnodeDelegation
		))
	));
	assert!(!repository.repository.calls().contains(&"source_rpc".into()));
}
#[rstest]
#[tokio::test]
async fn a_long_delegation_chain_is_not_refused_for_its_length() {
	let mut repository = SourceRepository::new();
	repository.task.status = TaskStatus::Open;
	repository.subjects = (0..64).map(|n| format!("subject-{n}")).collect();
	// #1012, ADR 0143: chains are not capped; any refusal comes from authority.
	assert!(!matches!(
		crate::OutsideTx::test_root(async |outside|
		use_case::prepare(outside,&repository, task().id, input()).await).await,
		Err(Error::Invalid(ref text)) if text.contains("depth")
	));
}
#[rstest]
#[tokio::test]
async fn non_agent_executor_is_rejected_before_disclosure() {
	let mut repository = SourceRepository::new();
	repository.task.status = TaskStatus::Open;
	repository.bundle.subjects.values_mut().next().unwrap().kind = SubjectKind::User;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::prepare(
			outside,
			&repository,
			task().id,
			input()
		)
		.await)
		.await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::InvalidExecutor
		))
	));
	assert!(
		repository
			.repository
			.calls()
			.contains(&"record_refusal".into())
	);
	assert!(!repository.repository.calls().contains(&"source_rpc".into()));
}
#[rstest]
#[tokio::test]
async fn already_revoked_grant_has_no_second_revocation_event() {
	let mut repository = SourceRepository::new();
	repository.current.as_mut().unwrap().revoked = true;
	let prepared = crate::OutsideTx::test_root(async |outside| {
		use_case::revoke(outside, &repository, task().id, Uuid::from_u128(4)).await
	})
	.await
	.unwrap();
	assert!(prepared.revoked);
	assert!(
		!repository
			.repository
			.calls()
			.contains(&"revoke_locked".into())
	);
	assert!(
		!repository
			.repository
			.calls()
			.contains(&"task.remote_grant_revoked".into())
	);
	assert_eq!(repository.repository.calls().last().unwrap(), "commit");
}
#[rstest]
#[tokio::test]
async fn first_revocation_writes_under_its_lock_before_event_and_commit() {
	let repository = SourceRepository::new();
	assert!(
		crate::OutsideTx::test_root(async |outside| use_case::revoke(
			outside,
			&repository,
			task().id,
			Uuid::from_u128(4)
		)
		.await)
		.await
		.unwrap()
		.revoked
	);
	let calls = repository.repository.calls();
	let write = calls.iter().position(|c| c == "revoke_locked").unwrap();
	assert_eq!(
		&calls[write..],
		&["revoke_locked", "task.remote_grant_revoked", "commit"]
	);
}
#[rstest]
#[tokio::test]
async fn revoked_live_authority_is_not_retried_as_a_revision_race() {
	let mut repository = SourceRepository::new();
	repository.live = false;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::description(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4)
		)
		.await
		.map(|(_, description)| description))
		.await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
	assert_eq!(
		repository
			.repository
			.calls()
			.iter()
			.filter(|c| c.as_str() == "begin_saved")
			.count(),
		1
	);
	assert!(!repository.repository.calls().contains(&"task.read".into()));
	assert_eq!(repository.repository.state.lock().unwrap().scopes, 0);
}
#[rstest]
#[case::description(false)]
#[case::commands(true)]
#[tokio::test(start_paused = true)]
async fn grant_revision_race_is_retried_at_most_three_times(#[case] command: bool) {
	let repository = SourceRepository::new();
	repository.races.store(3, Ordering::SeqCst);
	let start = tokio::time::Instant::now();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::description_mode(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4),
			command
		)
		.await
		.map(|(_, description)| description))
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
	assert_eq!(
		repository
			.repository
			.calls()
			.iter()
			.filter(|c| c.as_str() == "begin_saved")
			.count(),
		3
	);
	assert_eq!(start.elapsed(), std::time::Duration::from_millis(20));
	assert_eq!(repository.repository.state.lock().unwrap().scopes, 0);
}
#[rstest]
#[tokio::test]
async fn unavailable_saved_credentials_are_forbidden_without_retries() {
	let mut repository = SourceRepository::new();
	repository.saved_unauthorized = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::description(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4)
		)
		.await
		.map(|(_, description)| description))
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert_eq!(
		repository.repository.calls(),
		vec!["source_grant", "begin_saved"]
	);
}
#[rstest]
#[tokio::test]
async fn hidden_source_reads_are_rejected_before_receiver_callback() {
	let mut repository = SourceRepository::new();
	repository.hidden_reads = true;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::description(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4)
		)
		.await
		.map(|(_, description)| description))
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed))
	));
	assert!(
		repository
			.repository
			.calls()
			.contains(&"grant_reads_visible".into())
	);
	assert!(!repository.repository.calls().contains(&"source_rpc".into()));
}

/// What the receiver answers for the fixture's Agent, with its built-in Memory changed.
fn inspection_with_memory(change: impl Fn(&mut Value)) -> Inspection {
	use aidash_domain::registry::{bindings::memory_defaults::MEMORY_ID, rules::digest};
	let mut snapshot = crate::test_support::snapshot("aidash://receiver", "agent");
	for saved in &mut snapshot.definitions {
		if saved.identity.id == MEMORY_ID {
			change(&mut saved.definition.config);
			saved.digest = digest(&json!(saved.definition));
		}
	}
	for saved in &mut snapshot.bindings {
		if saved.identity.id == MEMORY_ID {
			change(&mut saved.definition.config);
			saved.digest = digest(&json!(saved.definition));
		}
	}
	let agent = snapshot
		.definitions
		.iter()
		.find(|saved| saved.identity == snapshot.agent)
		.unwrap()
		.definition
		.clone();
	let definitions = snapshot
		.definitions
		.iter()
		.map(|saved| aidash_domain::federation::execution::Definition {
			entry: saved.identity.local(),
			kind: saved.definition.kind.clone(),
			digest: saved.digest.clone(),
			metadata: saved.definition.clone(),
		})
		.collect();
	Inspection {
		task_model: None,
		binding_snapshot: snapshot,
		generation: None,
		lineage: vec![],
		node_id: receiver(),
		authority_digest: format!("sha256:{}", "a".repeat(64)),
		agent,
		definitions,
		semantic_memory: 0,
	}
}
fn retired_query(config: &mut Value) {
	config["context_source"]["query"] = json!("task-inputs@1");
}
fn inspections(repository: &SourceRepository) -> usize {
	let calls = repository.repository.calls();
	calls.iter().filter(|call| *call == "source_rpc").count()
}
/// The Home's evidence expires while an earlier release's Remote Run continues, and the
/// receiver now serves this release's built-in Memory (#2135, ADR 0202).
#[rstest]
#[case::retired_query(false)]
#[case::with_per_call_caps(true)]
#[tokio::test(start_paused = true)]
async fn a_continuing_grant_keeps_its_builtin_memory_after_the_inspection_expires(
	#[case] per_call_caps: bool,
) {
	let served = inspection_with_memory(|_| {});
	let saved = inspection_with_memory(|config| {
		retired_query(config);
		if per_call_caps {
			config["policy"]["bounds"]["max_model_tokens"] = json!(65_536);
			config["policy"]["bounds"]["max_cost_micros"] = json!(1_000_000);
		}
	});
	assert!(!served.satisfies(&saved));
	let mut repository = SourceRepository::new();
	repository.current.as_mut().unwrap().inspection = json!(saved);
	repository.inspected = Some(saved.clone());
	crate::OutsideTx::test_root(async |outside| {
		// The server runs the lease on a `Send` future.
		fn send<F: Future + Send>(future: F) -> F {
			future
		}
		let node = receiver();
		send(async {
			let (scope, description) =
				use_case::description(&mut *outside, &repository, &node, Uuid::from_u128(4))
					.await?;
			tokio::task::yield_now().await;
			drop(scope);
			Ok::<_, Error>(description)
		})
		.await
	})
	.await
	.unwrap();
	repository.inspected = Some(served);
	tokio::time::advance(std::time::Duration::from_secs(31)).await;
	let description = crate::OutsideTx::test_root(async |outside| {
		use_case::description(outside, &repository, &receiver(), Uuid::from_u128(4))
			.await
			.map(|(_, description)| description)
	})
	.await
	.unwrap();
	assert_eq!(inspections(&repository), 2);
	// The receiver matches these bytes with the ones its Run pinned.
	assert_eq!(json!(description.inspection), json!(saved));
}
#[rstest]
#[case::altered_memory(true, false)]
#[case::never_admitted(false, true)]
#[tokio::test]
async fn a_fresh_inspection_refuses_other_builtin_memory_pins(
	#[case] altered: bool,
	#[case] unadmitted: bool,
) {
	let saved = inspection_with_memory(|config| {
		retired_query(config);
		if altered {
			config["policy"]["bounds"]["max_units"] = json!(63);
		}
	});
	let mut repository = SourceRepository::new();
	repository.task.status = TaskStatus::Open;
	repository.current.as_mut().unwrap().inspection = json!(saved);
	repository.unadmitted = unadmitted;
	repository.inspected = Some(inspection_with_memory(|_| {}));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::description(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4)
		)
		.await
		.map(|(_, description)| description))
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
	));
	assert_eq!(inspections(&repository), 1);
}

#[rstest]
#[tokio::test]
async fn selection_inspection_checks_assignment_authority_without_creating_a_grant() {
	let repository = SourceRepository::new();
	let input = input();
	let preview = aidash_domain::federation::execution::AgentInspectionInput {
		task_model: None,
		node_id: input.node_id,
		agent: input.agent,
	};
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| use_case::agent_inspection(
			outside,
			&repository,
			task().id,
			preview
		)
		.await)
		.await,
		Err(Error::Conflict(_))
	));
	assert_eq!(
		repository.repository.calls(),
		vec![
			"source_begin",
			"inherit_origin",
			"task.read",
			"rollback_with_denial_audit"
		]
	);
}

#[test]
fn a_receiver_reads_the_request_a_description_carries() {
	use crate::authorization::peer::tool_request::{authorization_details, requested_tools};
	use aidash_domain::federation::tool_lists::FederationToolRequest;
	// Without an entry the lists do not apply (a receiver of the Home's own Tenant).
	let mut description = description();
	assert_eq!(requested_tools(&description).unwrap(), None);
	let request = FederationToolRequest::defaults();
	description.authorization_details = authorization_details(Some(&request));
	assert_eq!(requested_tools(&description).unwrap(), Some(request));
	// Several entries are refused, not read as "no lists".
	let twice = [
		description.authorization_details.clone(),
		description.authorization_details.clone(),
	]
	.concat();
	description.authorization_details = twice;
	assert!(requested_tools(&description).is_err());
}

#[rstest]
#[tokio::test]
async fn prepare_inherited_yields_to_existing_task_model() {
	let chosen = aidash_domain::TaskModel {
		model: EntityRef {
			id: "chosen-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	};
	let inherited = aidash_domain::TaskModel {
		model: EntityRef {
			id: "parent-model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	};
	let mut repository = SourceRepository::new();
	repository.task.status = TaskStatus::Open;
	repository.task.task_model = Some(chosen.clone());
	let mut request_input = input();
	request_input.task_model = Some(inherited);
	// Inspection stops at receiver unavailable after recording the outgoing inspect request.
	assert!(
		crate::OutsideTx::test_root(async |outside| {
			use_case::prepare_inherited(outside, &repository, task().id, request_input).await
		})
		.await
		.is_err()
	);
	let requests = repository.repository.state.lock().unwrap().requests.clone();
	let (_, inspect_body) = requests
		.iter()
		.find(|(path, _)| path == "/scoped/execution/inspect")
		.expect("prepare_inherited must send inspection request");
	assert_eq!(inspect_body["task_model"], json!(chosen));
}

#[rstest]
#[tokio::test]
async fn terminal_replay_lease_admits_ended_activated_grant_without_peer_inspection() {
	let mut repository = SourceRepository::new();
	repository.live = false;
	repository.task.status = TaskStatus::Completed;
	repository.task.owner = Some(aidash_domain::agent_subject(&receiver(), "agent", "1.0.0"));
	let (_scope, handoff) = crate::OutsideTx::test_root(async |outside| {
		use_case::terminal_replay_lease(
			outside,
			&repository,
			&receiver(),
			Uuid::from_u128(4),
			Uuid::from_u128(5),
		)
		.await
	})
	.await
	.unwrap();
	assert!(handoff.is_none());
	assert_eq!(inspections(&repository), 0);
}

mod terminal_replay_lease_cases {
	// rstest 0.26.1 drops function-level allows from tests with cases.
	#![allow(clippy::too_many_arguments)]
	use super::*;

	#[rstest]
	#[case::revoked(
		true,
		TaskStatus::Completed,
		false,
		Uuid::from_u128(5),
		None,
		false,
		None,
		ForbiddenReason::CrossNodeGrantRevoked
	)]
	#[case::non_terminal(
		false,
		TaskStatus::Running,
		false,
		Uuid::from_u128(5),
		None,
		false,
		None,
		ForbiddenReason::CrossNodeGrantRevoked
	)]
	#[case::unadmitted(
		false,
		TaskStatus::Completed,
		true,
		Uuid::from_u128(5),
		None,
		false,
		None,
		ForbiddenReason::CrossNodeGrantRevoked
	)]
	#[case::wrong_admission(
		false,
		TaskStatus::Completed,
		false,
		Uuid::from_u128(99),
		None,
		false,
		None,
		ForbiddenReason::WrongScope
	)]
	#[case::other_owner(
		false,
		TaskStatus::Completed,
		false,
		Uuid::from_u128(5),
		Some("other/agents/agent@1.0.0"),
		false,
		None,
		ForbiddenReason::WrongScope
	)]
	#[case::hidden_reads(
		false,
		TaskStatus::Completed,
		false,
		Uuid::from_u128(5),
		None,
		true,
		None,
		ForbiddenReason::ReadRecheckFailed
	)]
	#[case::policy_denied(
		false,
		TaskStatus::Completed,
		false,
		Uuid::from_u128(5),
		None,
		false,
		Some("task.execute"),
		ForbiddenReason::PolicyDenied
	)]
	#[tokio::test]
	async fn terminal_replay_lease_refuses_revoked_non_terminal_wrong_scope_or_unauthorized_grants(
		#[case] revoked: bool,
		#[case] status: TaskStatus,
		#[case] unadmitted: bool,
		#[case] admission_id: Uuid,
		#[case] other_owner: Option<&str>,
		#[case] hidden_reads: bool,
		#[case] denied_action: Option<&'static str>,
		#[case] expected: ForbiddenReason,
	) {
		let mut repository = SourceRepository::new();
		repository.live = false;
		repository.current.as_mut().unwrap().revoked = revoked;
		repository.task.status = status;
		repository.unadmitted = unadmitted;
		repository.hidden_reads = hidden_reads;
		repository.task.owner = Some(
			other_owner
				.map(str::to_owned)
				.unwrap_or_else(|| aidash_domain::agent_subject(&receiver(), "agent", "1.0.0")),
		);
		repository.repository.state.lock().unwrap().denied = denied_action;
		let result = crate::OutsideTx::test_root(async |outside| {
			use_case::terminal_replay_lease(
				outside,
				&repository,
				&receiver(),
				Uuid::from_u128(4),
				admission_id,
			)
			.await
		})
		.await;
		assert!(
			matches!(result, Err(Error::ForbiddenBecause(reason)) if reason == expected),
			"expected {expected:?}, got {:?}",
			result.err()
		);
	}
}
