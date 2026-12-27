use super::*;
use crate::ports::authorization::tools::{AgentToolRepository, AgentToolScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::coordination::{call::CallRefusal, task::TaskRefusal};
use aidash_domain::{
	HumanRequest, RunControl, RunPhase, Task, TaskStatus,
	policy::Resource,
	registry::{
		Entry,
		bindings::{
			BindingOrigin, BindingSnapshot, Narrowing, ResolvedBinding, ResolvedDefinition,
		},
	},
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// Run `work` as the root of a task, with its token.
async fn rooted<T>(work: impl AsyncFnOnce(&mut crate::OutsideTx) -> T) -> T {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(|_| {}, work)).await
}
async fn gate(
	repository: &Repository,
	run: &RunMetadata,
	agent: &AgentConfig,
	call: &ToolCall,
	contract: &ToolContract,
) -> Result<()> {
	rooted(async |outside| super::authorize(outside, repository, run, agent, call, contract).await)
		.await
}
async fn filter_tools<T: Send>(
	repository: &Repository,
	agent: &AgentConfig,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract + Send + Sync,
) -> Result<()> {
	rooted(async |outside| super::filter(outside, repository, agent, tools, contract).await).await
}
async fn filter_remote<T: Send>(
	repository: &Repository,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract,
) -> Result<()> {
	rooted(async |outside| super::filter_remote(outside, repository, tools, contract).await).await
}
async fn action(
	repository: &Repository,
	run: &RunMetadata,
	action: &str,
	kind: &str,
	id: &str,
) -> Result<()> {
	rooted(async |outside| super::action(outside, repository, run, action, kind, id).await).await
}
async fn human_read(repository: &Repository, run: &RunMetadata, id: Uuid) -> Result<()> {
	rooted(async |outside| super::human_read(outside, repository, run, id).await).await
}

#[rstest]
#[tokio::test]
async fn renamed_builtin_keeps_its_grant_resource_and_agent_flag(
	repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	let contract = aidash_domain::tool::builtin_contract("task_create").unwrap();
	let input = call("make_work", json!({}));
	gate(&repository, &run, &agent, &input, &contract)
		.await
		.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".to_owned(),
			"require:builtin:task_create:tool.invoke".to_owned(),
			format!("require:{}:task.create", run.thread_id),
			"release".to_owned()
		]
	);
	agent.operations.remove("task_create");
	let before = repository.calls();
	assert!(matches!(
		gate(&repository, &run, &agent, &input, &contract).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::AgentFlag
	));
	assert_eq!(repository.calls(), before);
}

#[rstest]
#[case::policy(Some(Error::Unauthorized), RefusalCheck::Policy)]
#[case::catalog(
	Some(Error::ForbiddenBecause(ForbiddenReason::NotVisible)),
	RefusalCheck::Catalog
)]
#[tokio::test]
async fn catalog_refusals_keep_policy_apart_from_catalog_approval(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] denial: Option<Error>,
	#[case] expected: RefusalCheck,
) {
	repository.catalog_denial = denial;
	let contract = ToolContract::registry(
		reference(),
		&ToolConfig::Native {
			operation: "echo".into(),
			allowed_hosts: vec![],
		},
	);
	let result = gate(
		&repository,
		&run,
		&agent,
		&call("no_index_here", json!({})),
		&contract,
	)
	.await;
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected an authority refusal, got {result:?}");
	};
	assert_eq!(refusal.check, expected);
	assert_eq!(refusal.tool, "no_index_here");
	assert_eq!(refusal.action.as_deref(), Some("tool.invoke"));
}

#[rstest]
#[tokio::test]
async fn renamed_registry_alias_uses_exact_reference(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	let contract = ToolContract::registry(
		reference(),
		&ToolConfig::Native {
			operation: "echo".into(),
			allowed_hosts: vec![],
		},
	);
	gate(
		&repository,
		&run,
		&agent,
		&call("no_index_here", json!({})),
		&contract,
	)
	.await
	.unwrap();
	assert_eq!(
		repository.calls(),
		["lease", "catalog:configured:tool.invoke", "release"]
	);
}

#[rstest]
#[tokio::test]
async fn descriptor_authorization_accepts_only_lowered_concurrency(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	use aidash_domain::{
		registry::bindings::QualifiedRef,
		tool::{Concurrency, DisclosureBoundary, providers::core_descriptor},
	};
	// Arrange: a shared-read core descriptor, narrowed to Sequential as a
	// Binding restriction or a Run pinned before the declaration leaves it.
	let node = "aidash://local";
	let identity = QualifiedRef {
		registry_deployment: node.into(),
		id: repository.catalog.id.clone(),
		version: repository.catalog.version.clone(),
	};
	let read = core_descriptor(node, "file_read").unwrap();
	repository.catalog.config = serde_json::to_value(&read).unwrap();
	let mut contract = read.declared_contract(identity.clone()).unwrap();
	assert_eq!(contract.behavior.concurrency, Concurrency::SharedRead);
	contract.behavior.concurrency = Concurrency::Sequential;
	let input = call("file_read", json!({"path":"notes.txt"}));
	// Act / Assert: the lowered contract is the admitted provider contract.
	gate(&repository, &run, &agent, &input, &contract)
		.await
		.unwrap();
	// Any other difference is still a changed contract.
	contract.disclosure = DisclosureBoundary::Home;
	assert!(matches!(
		gate(&repository, &run, &agent, &input, &contract).await,
		Err(Error::Conflict(_))
	));
	// Narrowing never raises a Sequential provider's declaration.
	let sequential = core_descriptor(node, "workspace_read").unwrap();
	repository.catalog.config = serde_json::to_value(&sequential).unwrap();
	let mut raised = sequential.declared_contract(identity).unwrap();
	raised.behavior.concurrency = Concurrency::SharedRead;
	assert!(matches!(
		gate(&repository, &run, &agent, &input, &raised).await,
		Err(Error::Conflict(_))
	));
}

#[rstest]
#[tokio::test]
async fn external_agent_alias_checks_its_admitted_source_before_dispatch(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	use aidash_domain::{external_agent::TOOL, tool::providers::core_descriptor};
	assert!(!agent.core_capabilities.external_agent);
	let descriptor = core_descriptor("aidash://local", TOOL).unwrap();
	let contract = descriptor
		.declared_contract(QualifiedRef {
			registry_deployment: descriptor.registry_deployment.clone(),
			id: repository.catalog.id.clone(),
			version: repository.catalog.version.clone(),
		})
		.unwrap();
	repository.catalog.config = serde_json::to_value(descriptor).unwrap();
	let message = Uuid::new_v4();
	let mut call = call(
		"delegate_slides",
		json!({
			"source": {"kind": "thread_message", "id": message},
			"direction": "Use Claude Code for the slides.",
			"harness": "claude_code",
			"selection_reason": "The requester named it.",
			"prompt": "Create an editable deck."
		}),
	);

	repository.direction = Some((Some(message), "Use Claude Code for the slides.".into()));
	// Descriptor availability comes from an admitted Binding. The standalone
	// builtin contract also checks the runtime capability flag on invocation.
	let builtin = aidash_domain::tool::builtin_contract(TOOL).unwrap();
	let disabled = gate(&repository, &run, &agent, &call, &builtin).await;
	assert!(
		matches!(&disabled, Err(Error::AuthorityRefused(refusal)) if refusal.check == RefusalCheck::CoreCapability),
		"{disabled:?}"
	);
	assert!(
		!repository
			.journal
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|call| call == "external_agent_direction")
	);

	agent.core_capabilities.external_agent = true;
	call.arguments["direction"] = json!("Create an editable deck.");
	repository.direction = Some((Some(message), "Create an editable deck.".into()));
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::ToolRefused(_))
	));
	call.arguments["direction"] = json!("Use Claude Code for the slides.");
	repository.direction = None;
	// An alias and a believable model-supplied quote grant nothing by themselves.
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::ToolRefused(_))
	));
	repository.direction = Some((Some(message), "> Use Claude Code for the slides.".into()));
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::ToolRefused(_))
	));
	repository.direction = Some((Some(message), "Use Claude Code for the slides.".into()));
	gate(&repository, &run, &agent, &call, &contract)
		.await
		.unwrap();

	call.arguments["direction"] = json!("Use ACP for the slides.");
	repository.direction = Some((Some(message), "Use ACP for the slides.".into()));
	gate(&repository, &run, &agent, &call, &contract)
		.await
		.unwrap();

	// The standing instruction must authorize the actual harness as well.
	call.arguments["source"] = json!({"kind":"agent_instruction"});
	call.arguments["direction"] = json!("For slides, use Claude Code.");
	repository.direction = Some((None, "For slides, use Claude Code.".into()));
	gate(&repository, &run, &agent, &call, &contract)
		.await
		.unwrap();
	call.arguments["harness"] = json!("codex");
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::ToolRefused(_))
	));
}

#[rstest]
#[tokio::test]
async fn filter_leaves_remote_tools_to_the_federation_tool_lists(
	mut repository: Repository,
	agent: AgentConfig,
) {
	repository.remote = true;
	let mut tools = BTreeMap::from([
		(
			"create_alias".into(),
			aidash_domain::tool::builtin_contract("task_create").unwrap(),
		),
		(
			"external_alias".into(),
			aidash_domain::tool::builtin_contract("outbound_get").unwrap(),
		),
		(
			"registered_alias".into(),
			ToolContract::registry(
				reference(),
				&ToolConfig::Native {
					operation: "echo".into(),
					allowed_hosts: vec![],
				},
			),
		),
	]);
	filter_tools(&repository, &agent, &mut tools, Clone::clone)
		.await
		.unwrap();
	// Remote use is decided per call from Tool Reach and the lists (ADR 0139).
	assert_eq!(
		tools.keys().map(String::as_str).collect::<Vec<_>>(),
		["create_alias", "external_alias", "registered_alias"]
	);
}

// Fixtures assemble contracts just as the native tool composition does.
async fn authorize(
	repository: &Repository,
	run: &RunMetadata,
	config: &AgentConfig,
	call: &ToolCall,
) -> Result<()> {
	let contract = aidash_domain::tool::builtin_contract(&call.name).or_else(|| {
		config
			.tools
			.iter()
			.enumerate()
			.find(|(index, _)| call.name == format!("plugin_{index}"))
			.map(|(_, reference)| {
				ToolContract::registry(
					reference.clone(),
					&ToolConfig::Native {
						operation: "echo".into(),
						allowed_hosts: vec![],
					},
				)
			})
	});
	let Some(contract) = contract else {
		crate::OutsideTx::test_root(async |outside| refresh(outside, repository).await).await?;
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	};
	gate(repository, run, config, call, &contract).await
}
async fn filter<T: Send + Clone>(
	repository: &Repository,
	config: &AgentConfig,
	tools: &mut BTreeMap<String, T>,
) -> Result<()> {
	let mut assembled = tools
		.iter()
		.map(|(name, value)| {
			let contract = aidash_domain::tool::builtin_contract(name).unwrap_or_else(|| {
				ToolContract::registry(
					reference(),
					&serde_json::from_value(repository.catalog.config.clone()).unwrap(),
				)
			});
			(name.clone(), (value.clone(), contract))
		})
		.collect();
	let result = filter_tools(repository, config, &mut assembled, |(_, contract)| {
		contract.clone()
	})
	.await;
	*tools = assembled
		.into_iter()
		.map(|(name, (value, _))| (name, value))
		.collect();
	result
}
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
fn reference() -> EntityRef {
	EntityRef {
		id: "configured".into(),
		version: "1".into(),
	}
}
#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: id(1),
		task_id: id(2),
		thread_id: id(3),
		home_node: "aidash://home".into(),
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
#[fixture]
fn agent() -> AgentConfig {
	let mut config: AgentConfig =
		serde_json::from_value(crate::test_support::agent("producer").config).unwrap();
	// Resource adapter flags are an internal view derived by native admission.
	config.memory = Some(reference());
	config.operations.insert("memory_amend".into());
	config.tools = vec![reference()];
	config.skills = vec![reference()];
	config
}
fn call(name: &str, arguments: Value) -> ToolCall {
	ToolCall {
		id: "call".into(),
		name: name.into(),
		arguments,
	}
}
fn entry() -> Entry {
	Entry {
		binding_normalization: None,
		installation: None,
		id: "configured".into(),
		version: "1".into(),
		kind: "tool".into(),
		name: Default::default(),
		description: Default::default(),
		capabilities: vec![],
		tags: vec![],
		languages: vec![],
		schema: json!({}),
		config: json!({"transport":"native","operation":"fixture"}),
	}
}
fn resource(kind: &str, key: &str, attributes: Value) -> Resource {
	Resource {
		tenant: "tenant".into(),
		kind: kind.into(),
		id: key.into(),
		attributes,
	}
}
#[derive(Default)]
struct Journal {
	calls: Vec<String>,
	decisions: Vec<(Resource, String)>,
}
#[derive(Clone, Copy)]
enum Outcome {
	Forbidden,
	Unauthorized,
	Missing,
	Fault,
}
struct Repository {
	missing_request: bool,
	unreadable_task: bool,
	remote: bool,
	replace: bool,
	fault: Option<&'static str>,
	stall: Option<String>,
	subjects: Vec<String>,
	context: Value,
	catalog: Entry,
	catalog_denial: Option<Error>,
	direction: Option<(Option<Uuid>, String)>,
	outcomes: BTreeMap<(String, String), Outcome>,
	journal: Arc<Mutex<Journal>>,
	snapshot: Option<BindingSnapshot>,
	plugin_tools: Option<aidash_domain::agent_plugin::PluginTools>,
	subnode_allowance: Option<aidash_domain::subnodes::Allowance>,
	conducted: bool,
	/// The Tasks the Home records as outputs of the Run's Remote Grant.
	outputs: Vec<Uuid>,
	/// What a remote Run's lists are; `None` is a Home of the receiver's own Tenant.
	lists: Option<aidash_domain::federation::tool_lists::OwnedRemoteToolLists>,
}
#[fixture]
fn repository() -> Repository {
	Repository {
		missing_request: false,
		unreadable_task: false,
		remote: false,
		replace: true,
		fault: None,
		stall: None,
		subjects: vec!["root".into(), "delegated".into()],
		context: json!({"current":"authority"}),
		catalog: entry(),
		catalog_denial: None,
		direction: None,
		outcomes: BTreeMap::new(),
		journal: Arc::new(Mutex::new(Journal::default())),
		snapshot: None,
		plugin_tools: None,
		subnode_allowance: None,
		conducted: false,
		outputs: vec![],
		lists: None,
	}
}
impl Repository {
	fn record(&self, name: impl Into<String>) {
		self.journal.lock().unwrap().calls.push(name.into());
	}
	fn calls(&self) -> Vec<String> {
		self.journal.lock().unwrap().calls.clone()
	}
	fn decisions(&self) -> Vec<(Resource, String)> {
		self.journal.lock().unwrap().decisions.clone()
	}
	fn check(&self, stage: &'static str) -> Result<()> {
		if self.fault == Some(stage) {
			Err(Error::Port(Box::new(std::io::Error::other(format!(
				"{stage} fault"
			)))))
		} else {
			Ok(())
		}
	}
}
struct Scope<'a>(&'a Repository);
impl Drop for Scope<'_> {
	fn drop(&mut self) {
		self.0.record("release");
	}
}
#[async_trait]
impl AgentToolRepository for Repository {
	fn is_remote(&self) -> bool {
		self.remote
	}
	fn binding_snapshot(&self) -> Option<&BindingSnapshot> {
		self.snapshot.as_ref()
	}
	fn plugin_tools(&self) -> Option<&aidash_domain::agent_plugin::PluginTools> {
		self.plugin_tools.as_ref()
	}
	async fn lease<'a>(
		&'a self,
		_outside: &'a mut crate::OutsideTx,
	) -> Result<Box<dyn AgentToolScope + 'a>> {
		self.record("lease");
		self.check("lease")?;
		Ok(Box::new(Scope(self)))
	}
	async fn replace_remote_authority(&self, _outside: &mut crate::OutsideTx) -> Result<bool> {
		self.record("replace");
		self.check("replace")?;
		Ok(self.replace)
	}
	async fn grant_output(&self, _outside: &mut crate::OutsideTx, task: Uuid) -> Result<bool> {
		self.record(format!("grant_output:{task}"));
		Ok(self.outputs.contains(&task))
	}
}
#[async_trait]
impl AgentToolScope for Scope<'_> {
	async fn external_agent_direction(
		&mut self,
		source: &aidash_domain::external_agent::DirectionSource,
	) -> Result<Option<String>> {
		use aidash_domain::external_agent::DirectionSource;
		self.0.record("external_agent_direction");
		let id = match source {
			DirectionSource::ThreadMessage { id } => Some(*id),
			DirectionSource::AgentInstruction | DirectionSource::CorrectionRequest => None,
		};
		Ok(self
			.0
			.direction
			.as_ref()
			.filter(|(expected, _)| *expected == id)
			.map(|(_, text)| text.clone()))
	}
	async fn subnode_allowance(
		&mut self,
	) -> Result<Option<crate::ports::authorization::tools::MemberAuthority>> {
		Ok(self.0.subnode_allowance.clone().map(|allowance| {
			crate::ports::authorization::tools::MemberAuthority {
				allowance,
				conducted: self.0.conducted,
				routed: None,
				tool_shape: None,
			}
		}))
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		result
	}
	async fn remote_tool_lists(
		&mut self,
	) -> Result<Option<aidash_domain::federation::tool_lists::OwnedRemoteToolLists>> {
		Ok(self.0.lists.clone())
	}
	async fn remote_tool_block(
		&mut self,
	) -> Result<Option<aidash_domain::federation::tool_lists::ToolList>> {
		Ok(self.0.lists.as_ref().map(|lists| lists.block.clone()))
	}
	fn context(&self) -> &Value {
		&self.0.context
	}
	fn subjects(&self) -> &[String] {
		&self.0.subjects
	}
	fn resource(&self, kind: &str, key: &str, attributes: Value) -> Resource {
		resource(kind, key, attributes)
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str, tool: &str) -> Result<Entry> {
		self.0.record(format!("catalog:{}:{action}", reference.id));
		self.0.check("catalog")?;
		match &self.0.catalog_denial {
			Some(Error::ForbiddenBecause(_)) => {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			// Any other denial stands for a Tenant policy denial met inside the Catalog check.
			Some(_) => return Err(crate::authorization::catalog::policy_refusal(tool, action)),
			None => {}
		}
		Ok(self.0.catalog.clone())
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.0.record(format!("require:{}:{action}", resource.id));
		self.0
			.journal
			.lock()
			.unwrap()
			.decisions
			.push((resource.clone(), action.into()));
		if self.0.stall.as_deref() == Some(action) {
			std::future::pending::<()>().await;
		}
		match self.0.outcomes.get(&(resource.id.clone(), action.into())) {
			Some(Outcome::Forbidden) => Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied)),
			Some(Outcome::Unauthorized) => Err(Error::Unauthorized),
			Some(Outcome::Missing) => Err(Error::NotFound("saved tool".into())),
			Some(Outcome::Fault) => Err(Error::Port(Box::new(std::io::Error::other(
				"require fault",
			)))),
			None => self.0.check("require"),
		}
	}
	async fn explicitly_denied(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.0.record(format!("denied:{}:{action}", resource.id));
		match self.0.outcomes.get(&(resource.id.clone(), action.into())) {
			Some(Outcome::Forbidden) => Ok(true),
			Some(Outcome::Unauthorized) => Err(Error::Unauthorized),
			Some(Outcome::Missing) => Err(Error::NotFound("saved tool".into())),
			Some(Outcome::Fault) => Err(Error::Port(Box::new(std::io::Error::other("deny fault")))),
			None => Ok(false),
		}
	}
	async fn task_read(&mut self, key: Uuid, _: Option<&RunMetadata>) -> Result<Task> {
		self.0.record(format!("task_read:{key}"));
		self.0.check("task_read")?;
		if self.0.unreadable_task {
			// A task that is missing or not visible answers alike.
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		Ok(Task {
			id: key,
			thread_id: id(3),
			title: "saved".into(),
			description: String::new(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "saved creator".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 7,
			created_at: Utc::now(),
		})
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.0.record("task_resource");
		self.0.check("task_resource")?;
		Ok(resource(
			"task",
			&task.id.to_string(),
			json!({"revision":task.revision,"creator":task.created_by}),
		))
	}
	async fn memory_resource(&mut self, run: &RunMetadata) -> Result<Resource> {
		self.0.record("memory");
		self.0.check("memory")?;
		Ok(resource(
			"memory",
			&run.agent_id,
			json!({"thread":run.thread_id,"run":run.id}),
		))
	}

	async fn human_request(&mut self, run: &RunMetadata, id: Uuid) -> Result<Option<HumanRequest>> {
		self.0
			.record(format!("human:{}:{}:{id}", run.id, run.thread_id));
		self.0.check("human")?;
		Ok((!self.0.missing_request).then(|| HumanRequest {
			id,
			run_id: run.id,
			thread_id: run.thread_id,
			kind: "approval".into(),
			prompt: "saved question".into(),
			response: None,
			answered_by: None,
			answer_by: None,
			created_at: Utc::now(),
		}))
	}
	async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource> {
		self.0.record("human_resource");
		self.0.check("human_resource")?;
		Ok(resource(
			"human_request",
			&request.id.to_string(),
			json!({"run":request.run_id,"thread":request.thread_id,"prompt":request.prompt}),
		))
	}
}
fn assert_fault(error: Error, message: &str) {
	let Error::Port(error) = error else {
		panic!("expected adapter fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		message
	);
}
#[rstest]
#[case::create("task_create")]
#[case::delegate("task_delegate")]
#[case::memory("memory_amend")]
#[case::retrieval("workspace_read")]
#[tokio::test]
async fn disabled_local_tool_flags_precede_acquiring_authority(
	repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] name: &str,
) {
	agent.operations.remove("task_create");
	agent.operations.remove("task_delegate");
	agent.operations.remove("task_assign");
	agent.operations.remove("memory_amend");
	agent.operations.remove("thread_read");
	assert!(matches!(
		authorize(&repository, &run, &agent, &call(name, json!({}))).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::AgentFlag
	));
	assert!(repository.calls().is_empty());
}
#[rstest]
#[tokio::test]
async fn remote_refresh_precedes_even_a_disabled_tool_flag(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	repository.remote = true;
	agent.operations.remove("task_create");
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("task_create", json!({}))).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::AgentFlag
	));
	assert_eq!(repository.calls(), vec!["replace"]);
	assert!(repository.decisions().is_empty());
}
#[rstest]
#[tokio::test]
async fn local_refresh_has_no_authority_io(repository: Repository) {
	crate::OutsideTx::test_root(async |outside| refresh(outside, &repository).await)
		.await
		.unwrap();
	assert!(repository.calls().is_empty());
}
#[rstest]
#[tokio::test]
async fn missing_remote_lease_denies_before_tool_authorization(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	repository.replace = false;
	assert!(matches!(
		authorize(
			&repository,
			&run,
			&agent,
			&call("workspace_read", json!({}))
		)
		.await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::RemoteAuthority
	));
	assert_eq!(repository.calls(), vec!["replace"]);
	assert!(repository.decisions().is_empty());
}
#[rstest]
#[case::replace("replace", vec!["replace"])]
#[tokio::test]
async fn refresh_failures_release_authority_and_keep_the_adapter_fault(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] fault: &'static str,
	#[case] expected: Vec<&str>,
) {
	repository.remote = true;
	repository.fault = Some(fault);
	assert_fault(
		authorize(
			&repository,
			&run,
			&agent,
			&call("workspace_read", json!({})),
		)
		.await
		.err()
		.unwrap(),
		&format!("{fault} fault"),
	);
	assert_eq!(repository.calls(), expected);
}
#[rstest]
#[tokio::test]
async fn remote_tool_evaluation_reacquires_after_releasing_its_refresh_lease(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	authorize(
		&repository,
		&run,
		&agent,
		&call("workspace_read", json!({})),
	)
	.await
	.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"replace",
			"lease",
			"require:builtin:workspace_read:tool.invoke",
			"release"
		]
	);
}
#[rstest]
#[tokio::test]
async fn unknown_builtin_is_denied_after_its_invoke_decision(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("unknown", json!({}))).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert_eq!(repository.calls(), Vec::<&str>::new());
}
#[rstest]
#[tokio::test]
async fn native_plugin_requires_the_pinned_catalog_without_a_builtin_decision(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	authorize(&repository, &run, &agent, &call("plugin_0", json!({})))
		.await
		.unwrap();
	assert_eq!(
		repository.calls(),
		vec!["lease", "catalog:configured:tool.invoke", "release"]
	);
	assert!(repository.decisions().is_empty());
}
#[rstest]
#[case::missing_index("plugin_9",vec![])]
#[case::malformed_index("plugin_bad",vec![])]
#[tokio::test]
async fn unavailable_aliases_are_rejected_before_tool_authorization(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
	#[case] expected: Vec<&str>,
) {
	assert!(matches!(
		authorize(&repository, &run, &agent, &call(name, json!({}))).await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(repository.calls(), expected);
}
#[rstest]
#[case::disabled(true)]
#[case::foreign_target(false)]
#[tokio::test]
async fn agent_plugins_check_delegation_flag_and_home_before_target_catalog(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] disabled: bool,
) {
	repository.catalog.config = json!({"transport":"agent","node_id":if disabled{run.home_node.as_str()}else{"aidash://other"},"agent":{"id":"target","version":"1"}});
	if disabled {
		agent.operations.remove("task_delegate");
		agent.operations.remove("task_assign");
	}
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("plugin_0", json!({}))).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::AgentExecution
	));
	assert_eq!(
		repository.calls(),
		vec!["lease", "catalog:configured:tool.invoke", "release"]
	);
}
#[rstest]
#[tokio::test]
async fn a_read_only_registry_tool_refuses_an_explicit_policy_deny(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	// A Read-only operation needs no approval, but an explicit
	// `tool.call_unapproved` deny still refuses it, also away from home.
	let config: ToolConfig = serde_json::from_value(json!({
		"transport": "http",
		"endpoint": "https://api.example.com",
		"replay": "read_only"
	}))
	.unwrap();
	repository.catalog.config = serde_json::to_value(&config).unwrap();
	let contract = ToolContract::registry(reference(), &config);
	let input = call("configured", json!({}));
	gate(&repository, &run, &agent, &input, &contract)
		.await
		.unwrap();
	repository
		.outcomes
		.insert((reference().id, CALL_UNAPPROVED.into()), Outcome::Forbidden);
	assert!(matches!(
		gate(&repository, &run, &agent, &input, &contract).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::CallUnapprovedDeny
	));
}

#[rstest]
#[tokio::test]
async fn an_agent_plugin_requires_target_execution_and_thread_creation(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.catalog.config =
		json!({"transport":"agent","node_id":run.home_node,"agent":{"id":"target","version":"1"}});
	authorize(&repository, &run, &agent, &call("plugin_0", json!({})))
		.await
		.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".into(),
			"catalog:configured:tool.invoke".into(),
			"catalog:target:agent.execute".into(),
			format!("require:{}:task.create", run.thread_id),
			"release".into()
		]
	);
	let decisions = repository.decisions();
	assert_eq!(decisions[0].0.attributes, json!({}));
	assert_eq!(decisions[0].0.kind, "thread");
}
#[rstest]
#[tokio::test]
async fn malformed_plugin_configuration_keeps_the_json_error(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.catalog.config = json!({"transport":"unsupported"});
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("plugin_0", json!({}))).await,
		Err(Error::Json(_))
	));
	assert_eq!(
		repository.calls(),
		vec!["lease", "catalog:configured:tool.invoke", "release"]
	);
}
#[rstest]
#[case::files("file_read")]
#[case::shell("shell_poll")]
#[case::python("python_poll")]
#[case::patch("apply_patch")]
#[case::sharing("file_share")]
#[case::outbound("outbound_get")]
#[tokio::test]
async fn core_tools_require_invoke_and_the_declared_capability(
	repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] name: &str,
) {
	agent.core_capabilities.files = true;
	agent.core_capabilities.shell = true;
	agent.core_capabilities.python = true;
	agent.core_capabilities.patch = true;
	agent.core_capabilities.sharing = true;
	authorize(&repository, &run, &agent, &call(name, json!({})))
		.await
		.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".into(),
			format!("require:builtin:{name}:tool.invoke"),
			"release".into()
		]
	);
}
#[rstest]
#[tokio::test]
async fn missing_core_capability_is_denied_after_the_invoke_check(
	repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	agent.core_capabilities.files = false;
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("file_read", json!({}))).await,
		Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::CoreCapability
	));
	assert_eq!(
		repository.calls(),
		vec!["lease", "require:builtin:file_read:tool.invoke", "release"]
	);
}
#[rstest]
#[case::list("skill_list",json!({}))]
#[case::load("skill_load",json!({}))]
#[case::read_id("skill_read",json!({"skill_id":null}))]
#[tokio::test]
async fn core_skill_operations_use_the_skill_flag_even_for_a_null_skill_id(
	repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] name: &str,
	#[case] arguments: Value,
) {
	agent.core_capabilities.skills = true;
	authorize(&repository, &run, &agent, &call(name, arguments))
		.await
		.unwrap();
	assert!(
		repository
			.calls()
			.iter()
			.all(|name| !name.starts_with("catalog:"))
	);
	assert_eq!(repository.decisions().len(), 1);
}
#[rstest]
#[tokio::test]
async fn a_remote_grant_run_discovers_through_its_home_without_a_hop_limit(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	// Multi-hop delegation (#654, ADR 0109): discovery is a Home command, so this
	// Node checks only that its policy lets the Run use the tool.
	repository.remote = true;
	authorize(
		&repository,
		&run,
		&agent,
		&call("agent_discover", json!({})),
	)
	.await
	.unwrap();
	assert_eq!(
		repository
			.decisions()
			.into_iter()
			.map(|(resource, action)| (resource.id, action))
			.collect::<Vec<_>>(),
		vec![("builtin:agent_discover".into(), "tool.invoke".into())]
	);
}
#[rstest]
#[tokio::test]
async fn a_remote_grant_runs_delegation_keeps_the_agent_flag(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	repository.remote = true;
	agent.operations.remove("task_delegate");
	agent.operations.remove("task_assign");
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent":reference()}),
		),
	)
	.await;
	assert!(
		matches!(result, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::AgentFlag),
		"{result:?}"
	);
}
#[rstest]
#[case::task("task_create", "thread", "task.create")]
#[case::message("workspace_message", "thread", "message.create")]
#[case::human("human_request", "run", "human.request")]
#[case::generation("task_assign", "generation_policy", "generation.request")]
#[case::memory("memory_amend", "memory", "memory.write")]
#[tokio::test]
async fn protected_builtins_use_the_saved_resource_and_exact_action(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
	#[case] kind: &str,
	#[case] action: &str,
) {
	authorize(
		&repository,
		&run,
		&agent,
		&call(name, json!({"policy_id":"saved-policy"})),
	)
	.await
	.unwrap();
	let decisions = repository.decisions();
	assert_eq!(decisions.len(), 2);
	assert_eq!(decisions[0].1, "tool.invoke");
	assert_eq!(decisions[1].1, action);
	assert_eq!(decisions[1].0.kind, kind);
	let expected = match kind {
		"thread" => run.thread_id.to_string(),
		"run" => run.id.to_string(),
		"generation_policy" => "saved-policy".into(),
		"memory" => run.agent_id.clone(),
		_ => panic!("unexpected fixture"),
	};
	assert_eq!(decisions[1].0.id, expected);
	if kind == "memory" {
		assert_eq!(
			decisions[1].0.attributes,
			json!({"thread":run.thread_id,"run":run.id})
		);
	} else {
		assert_eq!(decisions[1].0.attributes, json!({}));
	}
}
#[rstest]
#[tokio::test]
async fn task_delegation_checks_target_catalog_before_saved_task_visibility(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":run.home_node,"agent":reference()}),
		),
	)
	.await
	.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".into(),
			"require:builtin:task_delegate:tool.invoke".into(),
			"catalog:configured:agent.execute".into(),
			format!("task_read:{}", id(9)),
			"task_resource".into(),
			format!("require:{}:task.delegate", id(9)),
			"release".into()
		]
	);
	assert_eq!(
		repository.decisions()[1].0.attributes,
		json!({"revision":7,"creator":"saved creator"})
	);
}
#[rstest]
#[tokio::test]
async fn a_task_id_that_is_no_uuid_is_a_typed_refusal(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call("task_delegate", json!({"task_id":"invalid"})),
	)
	.await;

	assert!(
		matches!(result, Err(Error::ToolRefused(ref refusal)) if *refusal == CallRefusal::TaskIdInvalid.refused()),
		"{result:?}"
	);
}
#[rstest]
#[case::missing_policy("task_assign",json!({}),CallRefusal::GenerationPolicyMissing)]
#[tokio::test]
async fn invalid_builtin_arguments_keep_the_existing_error_after_invoke(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
	#[case] arguments: Value,
	#[case] expected: CallRefusal,
) {
	assert!(
		matches!(authorize(&repository,&run,&agent,&call(name,arguments)).await,Err(Error::ToolRefused(ref actual)) if *actual==expected.refused())
	);
	assert_eq!(repository.decisions().len(), 1);
}
#[rstest]
#[case::short_name(json!({"task_id":id(9),"node_id":"fancy-egret"}))]
#[case::missing(json!({"task_id":id(9)}))]
#[tokio::test]
async fn a_node_that_agent_discover_did_not_return_is_a_rejected_call(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] mut arguments: Value,
) {
	arguments["agent"] = json!(reference());
	let result = authorize(&repository, &run, &agent, &call("task_delegate", arguments)).await;
	assert!(result.is_err(), "{result:?}");
	assert!(!result.unwrap_err().to_string().contains(&run.home_node));
	assert!(
		!repository
			.calls()
			.iter()
			.any(|call| call.starts_with("catalog:"))
	);
}
#[rstest]
#[tokio::test]
async fn a_task_that_does_not_exist_is_a_rejected_call(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.unreadable_task = true;
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":run.home_node,"agent":reference()}),
		),
	)
	.await;
	assert!(
		matches!(result, Err(Error::ToolRefused(ref refusal)) if *refusal == TaskRefusal::NotVisible.refused()),
		"{result:?}"
	);
}
#[rstest]
#[tokio::test]
async fn an_existing_task_refused_by_policy_stays_an_authority_pause(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.outcomes.insert(
		(id(9).to_string(), "task.delegate".into()),
		Outcome::Forbidden,
	);
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":run.home_node,"agent":reference()}),
		),
	)
	.await;
	assert!(
		matches!(result, Err(Error::AuthorityRefused(ref refusal))
			if refusal.check == RefusalCheck::Policy
				&& refusal.tool == "task_delegate"
				&& refusal.action.as_deref() == Some("task.delegate")),
		"{result:?}"
	);
}
#[rstest]
#[tokio::test]
async fn an_unauthorized_policy_require_is_an_authority_pause_naming_the_tool(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.outcomes.insert(
		(id(9).to_string(), "task.delegate".into()),
		Outcome::Unauthorized,
	);
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":run.home_node,"agent":reference()}),
		),
	)
	.await;
	assert!(
		matches!(result, Err(Error::AuthorityRefused(ref refusal))
			if refusal.check == RefusalCheck::Policy
				&& refusal.tool == "task_delegate"
				&& refusal.action.as_deref() == Some("task.delegate")),
		"{result:?}"
	);
}
#[rstest]
#[tokio::test]
async fn malformed_delegate_agent_is_a_rejected_call(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	assert!(matches!(
		authorize(
			&repository,
			&run,
			&agent,
			&call(
				"task_delegate",
				json!({"task_id":id(9),"node_id":run.home_node,"agent":null})
			)
		)
		.await,
		Err(Error::ToolRefused(_))
	));
	assert_eq!(repository.decisions().len(), 1);
}
#[rstest]
#[tokio::test]
async fn outside_version_checks_the_task_resource(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	authorize(
		&repository,
		&run,
		&agent,
		&call("deliverable_note", json!({})),
	)
	.await
	.unwrap();
	assert_eq!(
		repository.decisions()[1].0.attributes,
		json!({"creator":"saved creator","revision":7})
	);
	assert_eq!(repository.decisions()[1].1, "task.complete");
}
#[rstest]
#[tokio::test]
async fn remote_outside_version_uses_the_qualified_task_and_current_context(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	repository.subjects.clear();
	authorize(
		&repository,
		&run,
		&agent,
		&call("deliverable_note", json!({})),
	)
	.await
	.unwrap();
	let decision = &repository.decisions()[1];
	assert_eq!(
		decision.0.id,
		format!("aidash://home/tasks/{}", run.task_id)
	);
	assert_eq!(decision.0.attributes, repository.context);
	assert!(!repository.calls().iter().any(|name| name == "task:local"));
}
#[rstest]
#[case::third_node("aidash://third/quiet-falcon-4f8k2m1z")]
#[case::the_receivers_own_node("aidash://receiver/brave-otter-k3m9q2xa")]
#[tokio::test]
async fn a_remote_grant_run_hands_a_home_task_on_to_any_node_its_home_decides(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] node: &str,
) {
	// Multi-hop delegation (#654): the child lives at the Home, which checks the
	// agent and the target Node by its own policy and prepares the next grant.
	// This Node consents to its Run using the tool and to `task.delegate` on the
	// Home's Task, and never checks its own catalog or `federation.execute`.
	repository.remote = true;
	repository.outputs = vec![id(9)];
	authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":node,"agent":reference()}),
		),
	)
	.await
	.unwrap();
	assert_eq!(
		repository
			.decisions()
			.into_iter()
			.map(|(resource, action)| (resource.id, action))
			.collect::<Vec<_>>(),
		vec![
			("builtin:task_delegate".into(), "tool.invoke".into()),
			(
				format!("aidash://home/tasks/{}", id(9)),
				"task.delegate".into()
			),
		]
	);
	assert!(
		!repository
			.calls()
			.iter()
			.any(|name| name.starts_with("catalog:") || name.starts_with("task_read:"))
	);
	// The Home's record was asked before this Node's authority lease was taken
	// (the earlier lease is the remote authority refresh, released before it).
	let calls = repository.calls();
	let asked = calls
		.iter()
		.position(|call| call == &format!("grant_output:{}", id(9)))
		.unwrap();
	assert!(asked < calls.iter().rposition(|call| call == "lease").unwrap());
	assert_eq!(
		calls[..asked]
			.iter()
			.filter(|call| *call == "lease")
			.count(),
		calls[..asked]
			.iter()
			.filter(|call| *call == "release")
			.count()
	);
	// The handed-on Task is judged as itself, not with the admitted Task's attributes.
	let decisions = repository.decisions();
	assert_ne!(decisions[1].0.attributes, repository.context);
	assert_eq!(
		decisions[1].0.attributes,
		json!({"source_thread_id":run.thread_id,"source_task_id":id(9),"source_parent_task_id":run.task_id})
	);
}
#[rstest]
#[tokio::test]
async fn a_remote_grant_run_hands_on_only_a_task_its_grant_created(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	// Any other id is answered like a Task that does not exist, before any
	// lease or decision here (#654).
	repository.remote = true;
	repository.outputs = vec![id(8)];
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":id(9),"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent":reference()}),
		),
	)
	.await;
	assert!(
		matches!(result, Err(Error::ToolRefused(ref refusal)) if *refusal == TaskRefusal::NotVisible.refused()),
		"{result:?}"
	);
	assert!(repository.decisions().is_empty());
	// No lease follows the Home's answer.
	let calls = repository.calls();
	let asked = calls
		.iter()
		.position(|call| call == &format!("grant_output:{}", id(9)))
		.unwrap();
	assert!(!calls[asked..].contains(&"lease".to_owned()));
}
#[rstest]
#[tokio::test]
async fn only_task_delegate_names_another_task_and_its_own_task_keeps_its_context(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	// The Run's own Task asks the Home nothing and keeps the admitted context.
	authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":run.task_id,"node_id":"aidash://third/quiet-falcon-4f8k2m1z","agent":reference()}),
		),
	)
	.await
	.unwrap();
	assert!(
		!repository
			.calls()
			.iter()
			.any(|call| call.starts_with("grant_output:"))
	);
	let decisions = repository.decisions();
	assert_eq!(
		decisions[1].0.id,
		format!("aidash://home/tasks/{}", run.task_id)
	);
	assert_eq!(decisions[1].0.attributes, repository.context);
	// No other tool asks the Home about a named Task.
	let contract = aidash_domain::tool::builtin_contract("task_create").unwrap();
	assert!(
		crate::OutsideTx::test_root(async |outside| delegated_output(
			outside,
			&repository,
			&run,
			&call("task_create", json!({"task_id":id(9)})),
			&contract
		)
		.await)
		.await
		.unwrap()
		.is_none()
	);
}
#[rstest]
#[tokio::test]
async fn a_remote_grant_run_names_a_home_task_only_by_its_id(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"task_delegate",
			json!({"task_id":"not-a-task","node_id":"aidash://third/node","agent":reference()}),
		),
	)
	.await;
	assert!(matches!(result, Err(Error::ToolRefused(_))), "{result:?}");
	assert!(
		!repository
			.decisions()
			.iter()
			.any(|(_, action)| action == "task.delegate")
	);
}
#[rstest]
#[case::memory("memory_amend")]
#[case::generation("task_assign")]
#[tokio::test]
/// Memory and Generation name Home resources a remote Run's tools are forwarded to (ADR 0139).
async fn remote_execution_names_home_resources_for_forwarded_tools(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
) {
	repository.remote = true;
	assert!(matches!(
		authorize(
			&repository,
			&run,
			&agent,
			&call(name, json!({"policy_id":"saved"}))
		)
		.await,
		Ok(())
	));
}
#[rstest]
#[tokio::test]
async fn a_configured_registry_skill_uses_catalog_authority_without_a_core_flag(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.catalog.kind = "skill".into();
	authorize(
		&repository,
		&run,
		&agent,
		&call("skill_read", json!({"skill":reference()})),
	)
	.await
	.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease",
			"require:builtin:skill_read:tool.invoke",
			"catalog:configured:skill.use",
			"release"
		]
	);
}
#[rstest]
#[case::not_configured(true)]
#[case::wrong_kind(false)]
#[tokio::test]
async fn registry_skill_requires_both_configuration_and_a_skill_entry(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] not_configured: bool,
) {
	if not_configured {
		agent.skills.clear();
	} else {
		repository.catalog.kind = "tool".into();
	}
	assert!(matches!(
		authorize(
			&repository,
			&run,
			&agent,
			&call("skill_read", json!({"skill":reference()}))
		)
		.await,
		Err(Error::Invalid(_))
	));
	assert_eq!(
		repository
			.calls()
			.iter()
			.filter(|name| name.starts_with("catalog:"))
			.count(),
		usize::from(!not_configured)
	);
}
#[rstest]
#[tokio::test]
async fn malformed_registry_skill_keeps_the_original_invalid_json_message(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	let expected = serde_json::from_value::<EntityRef>(Value::Null)
		.unwrap_err()
		.to_string();
	assert!(
		matches!(authorize(&repository,&run,&agent,&call("skill_read",json!({"skill":null}))).await,Err(Error::Invalid(ref message)) if message==&expected)
	);
}
/// A deferred snapshot binding the configured Registry Skill; returns its alias.
fn asset_snapshot(repository: &mut Repository, run: &RunMetadata) -> String {
	let node = run.home_node.as_str();
	let skill = QualifiedRef {
		registry_deployment: node.into(),
		id: reference().id,
		version: reference().version,
	};
	let agent = QualifiedRef {
		registry_deployment: node.into(),
		id: run.agent_id.clone(),
		version: run.agent_version.clone(),
	};
	let definition = |identity: &QualifiedRef, kind: &str, config: Value| -> Entry {
		serde_json::from_value(json!({
			"id": identity.id, "version": identity.version, "kind": kind,
			"name": {"en": identity.id}, "description": {"en": "Fixture"}, "config": config,
		}))
		.unwrap()
	};
	let skill_entry = definition(&skill, "skill", json!({"instructions":"Use it."}));
	let agent_entry = definition(
		&agent,
		"agent",
		json!({"model":{"id":"model","version":"1"},"instructions":"Work.","bindings":[],"exposure":{"version":"deferred@1"}}),
	);
	let snapshot = BindingSnapshot {
		task_model: None,
		schema_version: 1,
		agent: agent.clone(),
		remote: false,
		bindings: vec![ResolvedBinding {
			identity: skill.clone(),
			definition: skill_entry.clone(),
			digest: "skill-digest".into(),
			origin: BindingOrigin::Explicit,
			alias: None,
			narrow: Narrowing::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		}],
		definitions: [(skill, skill_entry), (agent, agent_entry)]
			.into_iter()
			.map(|(identity, definition)| ResolvedDefinition {
				identity,
				definition,
				digest: "digest".into(),
			})
			.collect(),
		agent_plugins: vec![],
	};
	let alias = aidash_domain::exposure::catalog(&snapshot, &BTreeMap::new(), &[], None)
		.unwrap()
		.remove(0)
		.alias;
	repository.snapshot = Some(snapshot);
	alias
}
#[rstest]
#[tokio::test]
async fn a_registry_skill_asset_read_uses_catalog_authority_without_a_core_flag(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	let alias = asset_snapshot(&mut repository, &run);
	repository.catalog.kind = "skill".into();
	agent.core_capabilities.skills = false;
	let read = call(
		"skill_asset_read",
		json!({"alias":alias,"digest":"d","path":"a"}),
	);
	authorize(&repository, &run, &agent, &read).await.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease",
			"require:builtin:skill_asset_read:tool.invoke",
			"catalog:configured:skill.use",
			"release"
		]
	);
	agent.skills.clear();
	assert!(matches!(
		authorize(&repository, &run, &agent, &read).await,
		Err(Error::Invalid(_))
	));
}
#[rstest]
#[case::skills_off(false)]
#[case::skills_on(true)]
#[tokio::test]
async fn a_direct_skill_asset_read_requires_the_core_skills_permission(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
	#[case] skills: bool,
) {
	asset_snapshot(&mut repository, &run);
	agent.skill_roots = vec!["skills".into()];
	agent.core_capabilities.skills = skills;
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"skill_asset_read",
			json!({"alias":"skill_direct_0000","digest":"d","path":"a"}),
		),
	)
	.await;
	assert_eq!(result.is_ok(), skills);
	assert!(
		!skills
			|| !repository
				.calls()
				.iter()
				.any(|call| call.starts_with("catalog:"))
	);
	if !skills {
		assert!(
			matches!(result, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::CoreCapability)
		);
	}
}
#[rstest]
#[tokio::test]
async fn an_unknown_asset_alias_without_direct_skills_reaches_the_recoverable_validator(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	// Arrange: Registry Skills only; the direct Skills capability is off.
	asset_snapshot(&mut repository, &run);
	agent.core_capabilities.skills = false;
	agent.skill_attachments.clear();
	agent.skill_roots.clear();
	// Act
	let result = authorize(
		&repository,
		&run,
		&agent,
		&call(
			"skill_asset_read",
			json!({"alias":"skill_mistyped_0000","digest":"d","path":"a"}),
		),
	)
	.await;
	// Assert: no Registry authority is consulted for a name that reaches no asset.
	result.unwrap();
	assert!(
		!repository
			.calls()
			.iter()
			.any(|call| call.starts_with("catalog:"))
	);
}
#[rstest]
#[case::discovery("agent_discover")]
#[case::observe("workspace_observe")]
#[case::read("workspace_read")]
#[case::wait("workspace_wait")]
#[tokio::test]
async fn discovery_and_workspace_retrieval_leave_resource_checks_to_their_use_case(
	repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
) {
	authorize(&repository, &run, &agent, &call(name, json!({})))
		.await
		.unwrap();
	assert_eq!(repository.decisions().len(), 1);
	assert_eq!(repository.decisions()[0].1, "tool.invoke");
}
#[rstest]
#[tokio::test]
async fn filtering_removes_denied_tools_immediately_before_a_later_adapter_fault(
	mut repository: Repository,
	mut agent: AgentConfig,
) {
	// Arrange: sorted names expose two denials before a later failure.
	agent.core_capabilities.files = true;
	agent.core_capabilities.python = true;
	let mut tools = BTreeMap::from([
		("apply_patch".into(), 1),
		("file_read".into(), 2),
		("file_search".into(), 3),
		("python_cancel".into(), 4),
		("python_poll".into(), 5),
	]);
	for (name, outcome) in [
		("file_read", Outcome::Forbidden),
		("file_search", Outcome::Missing),
		("python_cancel", Outcome::Fault),
	] {
		repository
			.outcomes
			.insert((format!("builtin:{name}"), "tool.invoke".into()), outcome);
	}
	// Act: a failure must preserve removals already applied by the use case.
	assert_fault(
		filter(&repository, &agent, &mut tools).await.err().unwrap(),
		"require fault",
	);
	// Assert: non-enabled capabilities and later tools retain their original values.
	assert_eq!(
		tools,
		BTreeMap::from([
			("apply_patch".into(), 1),
			("python_cancel".into(), 4),
			("python_poll".into(), 5)
		])
	);
	assert_eq!(
		repository.calls(),
		vec![
			"lease",
			"require:builtin:file_read:tool.invoke",
			"require:builtin:file_search:tool.invoke",
			"require:builtin:python_cancel:tool.invoke",
			"release"
		]
	);
}
#[rstest]
#[tokio::test]
async fn filter_keeps_remote_candidates_before_lease_failure_and_does_not_refresh(
	mut repository: Repository,
	agent: AgentConfig,
) {
	repository.remote = true;
	repository.fault = Some("lease");
	let mut tools = BTreeMap::from([
		("memory_amend".into(), 1),
		("task_create".into(), 2),
		("task_delegate".into(), 3),
		("plugin_bad".into(), 4),
		("skill_read".into(), 5),
		("human_request".into(), 6),
	]);
	assert_fault(
		filter(&repository, &agent, &mut tools).await.err().unwrap(),
		"lease fault",
	);
	assert_eq!(
		tools,
		BTreeMap::from([
			("memory_amend".into(), 1),
			("task_create".into(), 2),
			("task_delegate".into(), 3),
			("plugin_bad".into(), 4),
			("skill_read".into(), 5),
			("human_request".into(), 6),
		])
	);
	assert_eq!(repository.calls(), vec!["lease"]);
}
#[rstest]
#[tokio::test]
async fn cancellation_releases_the_lease_held_during_tool_authorization(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.stall = Some("tool.invoke".into());
	let input = call("workspace_read", json!({}));
	let mut pending = Box::pin(authorize(&repository, &run, &agent, &input));
	assert!(futures_util::poll!(pending.as_mut()).is_pending());
	assert_eq!(
		repository.calls(),
		vec!["lease", "require:builtin:workspace_read:tool.invoke"]
	);
	drop(pending);
	assert_eq!(repository.calls().last().unwrap(), "release");
}
#[rstest]
#[case::matching_task("task", 2, true)]
#[case::foreign_task("task", 9, false)]
#[case::matching_thread("thread", 3, true)]
#[case::foreign_thread("thread", 9, false)]
#[case::memory("memory", 1, true)]
#[case::run("run", 1, true)]
#[case::foreign_run("run", 9, false)]
#[case::generation("generation_policy", 1, true)]
fn remote_identifiers_enforce_the_admitted_scope(
	run: RunMetadata,
	#[case] kind: &str,
	#[case] key: u128,
	#[case] allowed: bool,
) {
	let result = remote_identifier(&run, kind, &id(key).to_string());
	if allowed {
		assert_eq!(
			result.unwrap(),
			format!("aidash://home/{kind}s/{}", id(key))
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
	}
}

#[rstest]
#[tokio::test]
async fn explicit_actions_require_saved_task_visibility_before_the_final_action(
	repository: Repository,
	run: RunMetadata,
) {
	action(&repository, &run, "task.update", "task", &id(9).to_string())
		.await
		.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".into(),
			format!("task_read:{}", id(9)),
			"task_resource".into(),
			format!("require:{}:task.update", id(9)),
			"release".into()
		]
	);
	assert_eq!(
		repository.decisions()[0].0.attributes,
		json!({"revision":7,"creator":"saved creator"})
	);
}
#[rstest]
#[tokio::test]
async fn invalid_explicit_task_id_is_forbidden_before_reading_a_task(
	repository: Repository,
	run: RunMetadata,
) {
	assert!(matches!(
		action(&repository, &run, "task.update", "task", "invalid").await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert_eq!(repository.calls(), vec!["lease", "release"]);
}
#[rstest]
#[tokio::test]
async fn explicit_remote_thread_actions_refresh_and_keep_current_context(
	mut repository: Repository,
	run: RunMetadata,
) {
	repository.remote = true;
	action(
		&repository,
		&run,
		"thread.read",
		"thread",
		&run.thread_id.to_string(),
	)
	.await
	.unwrap();
	let decision = &repository.decisions()[0];
	assert_eq!(
		decision.0.id,
		format!("aidash://home/threads/{}", run.thread_id)
	);
	assert_eq!(decision.0.attributes, repository.context);
	assert_eq!(decision.1, "thread.read");
	assert_eq!(
		repository.calls()[..3],
		vec![
			"replace".to_owned(),
			"lease".into(),
			format!(
				"require:aidash://home/threads/{}:thread.read",
				run.thread_id
			),
		]
	);
}
#[rstest]
#[case::thread("thread")]
#[case::task("task")]
#[case::run("run")]
#[tokio::test]
async fn explicit_remote_actions_cannot_escape_the_admitted_resource(
	mut repository: Repository,
	run: RunMetadata,
	#[case] kind: &str,
) {
	repository.remote = true;
	assert!(matches!(
		action(&repository, &run, "read", kind, &id(9).to_string()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert_eq!(repository.calls(), vec!["replace", "lease", "release"]);
	assert!(repository.decisions().is_empty());
}
#[rstest]
#[tokio::test]
async fn remote_human_reads_are_denied_before_acquiring_or_refreshing_authority(
	mut repository: Repository,
	run: RunMetadata,
) {
	repository.remote = true;
	assert!(matches!(
		human_read(&repository, &run, id(9)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::LocalRunOnly))
	));
	assert!(repository.calls().is_empty());
}
#[rstest]
#[tokio::test]
async fn a_saved_human_request_is_authorized_under_its_run_and_thread(
	repository: Repository,
	run: RunMetadata,
) {
	human_read(&repository, &run, id(9)).await.unwrap();
	assert_eq!(
		repository.calls(),
		vec![
			"lease".into(),
			format!("human:{}:{}:{}", run.id, run.thread_id, id(9)),
			"human_resource".into(),
			format!("require:{}:human.read", id(9)),
			"release".into()
		]
	);
	let decision = &repository.decisions()[0];
	assert_eq!(decision.0.kind, "human_request");
	assert_eq!(
		decision.0.attributes,
		json!({"run":run.id,"thread":run.thread_id,"prompt":"saved question"})
	);
	assert_eq!(decision.1, "human.read");
}
#[rstest]
#[tokio::test]
async fn a_missing_scoped_request_is_forbidden_without_constructing_a_resource(
	mut repository: Repository,
	run: RunMetadata,
) {
	repository.missing_request = true;
	assert!(matches!(
		human_read(&repository, &run, id(9)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	assert!(repository.decisions().is_empty());
	assert!(!repository.calls().contains(&"human_resource".into()));
	assert_eq!(repository.calls().last().unwrap(), "release");
}
#[rstest]
#[tokio::test]
async fn human_request_denial_releases_authority_after_the_exact_read_decision(
	mut repository: Repository,
	run: RunMetadata,
) {
	repository
		.outcomes
		.insert((id(9).to_string(), "human.read".into()), Outcome::Forbidden);
	assert!(matches!(
		human_read(&repository, &run, id(9)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(repository.decisions()[0].1, "human.read");
	assert_eq!(repository.calls().last().unwrap(), "release");
}
#[rstest]
#[case::query("human")]
#[case::resource("human_resource")]
#[tokio::test]
async fn human_read_adapter_failures_keep_their_identity_without_a_final_decision(
	mut repository: Repository,
	run: RunMetadata,
	#[case] stage: &'static str,
) {
	repository.fault = Some(stage);
	assert_fault(
		human_read(&repository, &run, id(9)).await.err().unwrap(),
		&format!("{stage} fault"),
	);
	assert!(repository.decisions().is_empty());
	assert_eq!(repository.calls().last().unwrap(), "release");
}
#[rstest]
#[tokio::test]
async fn cancelling_a_human_read_releases_the_held_authority(
	mut repository: Repository,
	run: RunMetadata,
) {
	repository.stall = Some("human.read".into());
	let mut pending = Box::pin(human_read(&repository, &run, id(9)));
	assert!(futures_util::poll!(pending.as_mut()).is_pending());
	assert_ne!(repository.calls().last().unwrap(), "release");
	drop(pending);
	assert_eq!(repository.calls().last().unwrap(), "release");
}

#[rstest]
#[tokio::test]
async fn remote_human_request_authorizes_the_exact_home_run(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	authorize(
		&repository,
		&run,
		&agent,
		&call(
			"human_request",
			json!({"kind":"question","prompt":"Continue?"}),
		),
	)
	.await
	.unwrap();
	assert!(repository.calls().contains(&format!(
		"require:aidash://home/runs/{}:human.request",
		run.id
	)));
}

mod agent_plugin_tools {
	use super::*;
	use crate::test_support::{listed_tool, plugin_reference, stored_plugin};
	use aidash_domain::{
		agent_plugin::{
			AgentPluginRef, Listing, PluginSettings, PluginTools, ReadOnlyTool, ServerName,
			ServerSettings, pin, schema_digest,
		},
		tool::{AgentPluginTool, ToolIdentity},
	};
	use std::collections::{BTreeMap, BTreeSet};

	fn server() -> ServerName {
		ServerName::try_from("docs".to_owned()).unwrap()
	}

	fn pinned(read_only: bool) -> (AgentPluginRef, PluginTools) {
		let reference = plugin_reference(&stored_plugin("acme", &[]));
		let listed = BTreeMap::from([(
			(reference.name.clone(), server()),
			Listing::Listed(vec![listed_tool("search")]),
		)]);
		let mut settings = PluginSettings::new();
		if read_only {
			settings.insert(
				reference.name.clone(),
				BTreeMap::from([(
					server(),
					ServerSettings {
						read_only: vec![ReadOnlyTool {
							name: "search".into(),
							schema_digest: schema_digest(&listed_tool("search").input_schema),
						}],
						..Default::default()
					},
				)]),
			);
		}
		let tools = pin(
			std::slice::from_ref(&reference),
			&settings,
			&listed,
			&BTreeSet::new(),
		);
		(reference, tools)
	}

	fn identity(reference: &AgentPluginRef) -> AgentPluginTool {
		AgentPluginTool {
			plugin: reference.name.clone(),
			digest: reference.digest.clone(),
			server: server(),
			tool: "search".into(),
		}
	}

	fn setup(
		repository: &mut Repository,
		agent: &mut AgentConfig,
		read_only: bool,
	) -> (AgentPluginRef, ToolCall) {
		let (reference, tools) = pinned(read_only);
		agent.agent_plugins = vec![reference.clone()];
		repository.plugin_tools = Some(tools);
		(reference, call("acme__docs__search", json!({"q": "rust"})))
	}

	#[rstest]
	#[case::asking(false)]
	#[case::read_only(true)]
	#[tokio::test]
	async fn a_pinned_tool_of_a_referenced_plugin_is_authorized_without_a_registry_entry(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
		#[case] read_only: bool,
	) {
		let (reference, input) = setup(&mut repository, &mut agent, read_only);
		let contract = ToolContract::agent_plugin(identity(&reference), read_only);

		super::gate(&repository, &run, &agent, &input, &contract)
			.await
			.unwrap();

		let mut expected = vec!["lease".to_owned()];
		if read_only {
			expected.push(format!(
				"denied:agent-plugin:{}/{}/{}:{CALL_UNAPPROVED}",
				reference.name,
				server(),
				"search",
			));
		}
		expected.push("release".to_owned());
		assert_eq!(repository.calls(), expected);
	}

	#[rstest]
	#[tokio::test]
	async fn the_contract_must_be_the_one_the_pin_declares(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (reference, input) = setup(&mut repository, &mut agent, false);
		let lenient = ToolContract::agent_plugin(identity(&reference), true);

		let result = super::gate(&repository, &run, &agent, &input, &lenient).await;

		assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
	}

	#[rstest]
	#[tokio::test]
	async fn a_tool_the_run_did_not_pin_is_refused(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (reference, input) = setup(&mut repository, &mut agent, false);
		let mut unpinned = identity(&reference);
		unpinned.tool = "delete".into();
		let contract = ToolContract::agent_plugin(unpinned, false);

		let result = super::gate(&repository, &run, &agent, &input, &contract).await;

		assert!(
			matches!(result, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::PluginTool),
			"{result:?}"
		);
	}

	#[rstest]
	#[tokio::test]
	async fn a_run_that_pinned_nothing_authorizes_no_plugin_tool(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (reference, input) = setup(&mut repository, &mut agent, false);
		repository.plugin_tools = None;
		let contract = ToolContract::agent_plugin(identity(&reference), false);

		let result = super::gate(&repository, &run, &agent, &input, &contract).await;

		assert!(
			matches!(result, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::PluginTool),
			"{result:?}"
		);
	}

	#[rstest]
	#[tokio::test]
	async fn a_plugin_copy_the_agent_does_not_reference_is_refused(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (reference, input) = setup(&mut repository, &mut agent, false);
		let mut foreign = identity(&reference);
		foreign.digest = format!("sha256:{}", "0".repeat(64));
		let foreign = ToolContract::agent_plugin(foreign, false);
		let own = ToolContract::agent_plugin(identity(&reference), false);

		let digest = super::gate(&repository, &run, &agent, &input, &foreign).await;
		agent.agent_plugins.clear();
		let removed = super::gate(&repository, &run, &agent, &input, &own).await;

		assert!(
			matches!(digest, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::PluginTool),
			"{digest:?}"
		);
		assert!(
			matches!(removed, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::PluginTool),
			"{removed:?}"
		);
		assert!(matches!(own.identity, ToolIdentity::AgentPlugin(_)));
	}

	/// A Run that pinned `search` from the stdio server `docs`.
	fn stdio_setup(
		repository: &mut Repository,
		agent: &mut AgentConfig,
	) -> (ToolContract, ToolCall) {
		let stored = crate::test_support::stored_plugin_with_servers(
			"acme",
			json!({"docs": {"type": "stdio", "command": "node"}}),
			&[],
		);
		let reference = plugin_reference(&stored);
		let listed = BTreeMap::from([(
			(reference.name.clone(), server()),
			Listing::Listed(vec![listed_tool("search")]),
		)]);
		let tools = pin(
			std::slice::from_ref(&reference),
			&PluginSettings::new(),
			&listed,
			&BTreeSet::new(),
		);
		agent.agent_plugins = vec![reference.clone()];
		repository.plugin_tools = Some(tools);
		(
			ToolContract::agent_plugin_stdio(identity(&reference)),
			call("acme__docs__search", json!({"q": "rust"})),
		)
	}

	#[rstest]
	#[tokio::test]
	async fn a_stdio_tool_needs_no_approval_but_checks_the_unapproved_call_deny(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (contract, input) = stdio_setup(&mut repository, &mut agent);
		// `core_capabilities.shell` is derived from a shell Binding (agent_settings.rs
		// `operation`). An Agent that attaches a plugin without binding the shell keeps it off,
		// so requiring it would refuse every stdio call of such an Agent.
		agent.core_capabilities.shell = false;

		super::gate(&repository, &run, &agent, &input, &contract)
			.await
			.unwrap();

		assert!(!contract.behavior.tool_call_approval);
		assert!(contract.authorization.core.is_none());
		let calls = repository.calls();
		assert_eq!(calls.len(), 3, "{calls:?}");
		assert!(calls[1].starts_with("denied:agent-plugin:acme/docs/search:"));
		assert!(calls[1].ends_with(CALL_UNAPPROVED));
	}

	#[rstest]
	#[tokio::test]
	async fn a_tenant_deny_of_unapproved_calls_stops_a_stdio_call(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (contract, input) = stdio_setup(&mut repository, &mut agent);
		let id = "agent-plugin:acme/docs/search".to_owned();
		repository
			.outcomes
			.insert((id, CALL_UNAPPROVED.into()), Outcome::Forbidden);

		let result = super::gate(&repository, &run, &agent, &input, &contract).await;

		assert!(
			matches!(result, Err(Error::AuthorityRefused(ref refusal)) if refusal.check == RefusalCheck::CallUnapprovedDeny),
			"{result:?}"
		);
	}

	#[rstest]
	#[tokio::test]
	async fn a_stdio_tool_does_not_take_the_remote_contract(
		mut repository: Repository,
		run: RunMetadata,
		mut agent: AgentConfig,
	) {
		let (contract, input) = stdio_setup(&mut repository, &mut agent);
		let ToolIdentity::AgentPlugin(identity) = contract.identity else {
			unreachable!()
		};
		let remote = ToolContract::agent_plugin(identity, false);

		let result = super::gate(&repository, &run, &agent, &input, &remote).await;

		assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
	}
}

#[rstest]
#[tokio::test]
async fn subnode_tool_allowance_is_enforced_for_advertising_and_calls(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.subnode_allowance = Some(aidash_domain::subnodes::Allowance::default());
	let coordinate = aidash_domain::tool::builtin_contract("task_create").unwrap();
	let restricted = aidash_domain::tool::builtin_contract("human_request").unwrap();
	gate(
		&repository,
		&run,
		&agent,
		&call("task_create", json!({})),
		&coordinate,
	)
	.await
	.unwrap();
	assert!(matches!(
		gate(
			&repository,
			&run,
			&agent,
			&call("human_request", json!({})),
			&restricted
		)
		.await,
		Err(Error::AuthorityRefused(_))
	));
	let mut tools = BTreeMap::from([
		("coordinate".into(), coordinate),
		("restricted".into(), restricted),
	]);
	filter_tools(&repository, &agent, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert!(tools.contains_key("coordinate"));
	assert!(!tools.contains_key("restricted"));
	repository.conducted = true;
	let create = aidash_domain::tool::builtin_contract("task_create").unwrap();
	assert!(matches!(
		gate(
			&repository,
			&run,
			&agent,
			&call("task_create", json!({})),
			&create
		)
		.await,
		Err(Error::AuthorityRefused(_))
	));
	filter_tools(&repository, &agent, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert!(tools.is_empty());
}

#[rstest]
#[tokio::test]
async fn journal_tools_are_offered_to_a_subnode_member_only_when_not_conducted(
	mut repository: Repository,
	agent: AgentConfig,
) {
	// #1379: the server inserts the journal tools before this filter, so what a conducted
	// member is offered matches what `authorize` admits.
	repository.subnode_allowance = Some(aidash_domain::subnodes::Allowance::default());
	let journal = || {
		["journal_query", "journal_search", "journal_read"]
			.map(|name| {
				(
					name.to_owned(),
					aidash_domain::tool::builtin_contract(name).unwrap(),
				)
			})
			.into_iter()
			.collect::<BTreeMap<_, _>>()
	};
	let mut tools = journal();
	filter_tools(&repository, &agent, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert_eq!(tools.len(), 3);
	repository.conducted = true;
	let mut tools = journal();
	filter_tools(&repository, &agent, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert!(tools.is_empty(), "{:?}", tools.keys().collect::<Vec<_>>());
}

#[rstest]
#[tokio::test]
async fn subnode_enforces_pinned_tool_and_secret_even_with_a_renamed_alias(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	let mut definition = entry();
	definition.config = json!({"transport":"http","endpoint":"https://example.com","replay":"idempotent","secret":"named-secret"});
	repository.catalog = definition.clone();
	let identity = QualifiedRef {
		registry_deployment: run.home_node.clone(),
		id: definition.id.clone(),
		version: definition.version.clone(),
	};
	let mut snapshot = crate::test_support::snapshot("aidash://home", "producer");
	snapshot.bindings.push(ResolvedBinding {
		identity: identity.clone(),
		definition,
		digest: "fixture".into(),
		origin: BindingOrigin::Explicit,
		alias: Some("renamed".into()),
		narrow: Narrowing::default(),
		installation: None,
		provider_contract_digest: None,
		provider_implementation: None,
		excluded_reason: None,
	});
	repository.snapshot = Some(snapshot);
	repository.subnode_allowance = Some(aidash_domain::subnodes::Allowance {
		tools: [identity.resource_id()].into(),
		secrets: Default::default(),
	});
	let config = ToolConfig::Http {
		oauth_connection: None,
		endpoint: "https://example.com".into(),
		replay: "idempotent".into(),
		secret: Some("named-secret".into()),
		secret_owner: Default::default(),
	};
	let contract = ToolContract::registry(reference(), &config);
	let call = call("renamed", json!({}));
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::AuthorityRefused(_))
	));
	repository
		.subnode_allowance
		.as_mut()
		.unwrap()
		.secrets
		.insert("named-secret".into());
	gate(&repository, &run, &agent, &call, &contract)
		.await
		.unwrap();
	let other = QualifiedRef {
		registry_deployment: "aidash://other".into(),
		..identity.clone()
	};
	repository.subnode_allowance.as_mut().unwrap().tools = [other.resource_id()].into();
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::AuthorityRefused(_))
	));
	repository.subnode_allowance.as_mut().unwrap().tools.clear();
	assert!(matches!(
		gate(&repository, &run, &agent, &call, &contract).await,
		Err(Error::AuthorityRefused(_))
	));
}

fn lists(
	request: &[&str],
	allowance: &[&str],
	block: &[&str],
) -> aidash_domain::federation::tool_lists::OwnedRemoteToolLists {
	use aidash_domain::federation::tool_lists::{OwnedRemoteToolLists, ToolList, ToolPattern};
	let list = |names: &[&str]| {
		ToolList::new(names.iter().map(|name| ToolPattern::new(*name).unwrap())).unwrap()
	};
	OwnedRemoteToolLists {
		request: list(request),
		allowance: list(allowance),
		block: list(block),
		..Default::default()
	}
}

#[rstest]
#[case::both_list_it(lists(&["shell"], &["shell"], &[]), "shell", false)]
#[case::block_added(lists(&["shell"], &["shell"], &["shell"]), "shell", true)]
#[case::allowance_removed(lists(&["shell"], &[], &[]), "shell", true)]
#[case::request_no_longer_names_it(lists(&[], &["shell"], &[]), "shell", true)]
#[case::pattern_still_covers(lists(&["*"], &["shell*"], &[]), "shell_poll", false)]
#[case::block_pattern_wins(lists(&["*"], &["*"], &["live_*"]), "live_preview_start", true)]
#[case::run_reach_needs_no_list(lists(&[], &[], &[]), "journal_read", false)]
#[case::never_reach(lists(&["*"], &["*"], &[]), "duty_list", true)]
#[case::unknown_tool_fails_closed(lists(&["*"], &["*"], &[]), "no_such_tool", true)]
fn a_list_change_withdraws_the_work_that_depends_on_the_tool(
	#[case] lists: aidash_domain::federation::tool_lists::OwnedRemoteToolLists,
	#[case] tool: &str,
	#[case] withdrawn: bool,
) {
	assert_eq!(tool_withdrawn(Some(&lists), tool), withdrawn);
}

#[test]
fn a_run_without_lists_is_never_withdrawn_by_them() {
	assert!(!tool_withdrawn(None, "shell"));
}

#[test]
fn a_run_only_answer_keeps_the_work_until_it_is_gone() {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	let only = |name: &str| ToolList::new([ToolPattern::new(name).unwrap()]).unwrap();
	let mut owned = lists(&[], &[], &[]);
	owned.run_request = only("shell");
	owned.run_allowance = only("shell");
	assert!(!tool_withdrawn(Some(&owned), "shell"));
	owned.run_allowance = ToolList::default();
	assert!(tool_withdrawn(Some(&owned), "shell"));
}

#[rstest]
#[tokio::test]
async fn a_block_pattern_leaves_run_reach_tools_in_the_remote_tool_map(mut repository: Repository) {
	// A Block of `*` names every listable tool, but a tool of Reach Run is usable whatever the
	// lists say (`RemoteToolLists::decide`), so the tool map must keep it as well.
	repository.remote = true;
	repository.lists = Some(lists(&["*"], &["*"], &["*"]));
	let mut tools: BTreeMap<String, ToolContract> = ["journal_read", "thread_read", "duty_list"]
		.into_iter()
		.map(|name| {
			(
				name.to_owned(),
				aidash_domain::tool::builtin_contract(name).unwrap(),
			)
		})
		.collect();
	filter_remote(&repository, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert_eq!(
		tools.keys().map(String::as_str).collect::<Vec<_>>(),
		["journal_read"]
	);
}

#[rstest]
#[tokio::test]
async fn a_listed_tool_runs_in_a_remote_run(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	repository.lists = Some(lists(&["thread_read"], &["thread_*"], &[]));
	authorize(&repository, &run, &agent, &call("thread_read", json!({})))
		.await
		.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_subnode_member_answers_to_the_lists_of_its_remote_creating_run(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	// The member is a local Run, so the repository finds the creating Run's lists for it.
	repository.subnode_allowance = Some(aidash_domain::subnodes::Allowance {
		tools: ["thread_read".to_owned(), "thread_search".to_owned()].into(),
		secrets: Default::default(),
	});
	repository.lists = Some(lists(
		&["thread_read", "thread_search"],
		&["thread_read"],
		&[],
	));
	authorize(&repository, &run, &agent, &call("thread_read", json!({})))
		.await
		.unwrap();
	// The allowance names the tool but the receiver's list does not: refused, never a pause
	// nobody could answer for the member.
	assert!(matches!(
		authorize(&repository, &run, &agent, &call("thread_search", json!({})),).await,
		Err(Error::Refused(_))
	));
	// A Subnode member of a Run of the receiver's own Tenant has no lists.
	repository.lists = None;
	authorize(&repository, &run, &agent, &call("thread_read", json!({})))
		.await
		.unwrap();
}

#[rstest]
#[case::blocked("thread_read", lists(&["thread_read"], &["thread_read"], &["thread_*"]))]
#[case::never_reach("duty_list", lists(&["*"], &["*"], &[]))]
#[tokio::test]
async fn a_blocked_or_never_tool_answers_with_the_shared_text(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] name: &str,
	#[case] owned: aidash_domain::federation::tool_lists::OwnedRemoteToolLists,
) {
	repository.remote = true;
	repository.lists = Some(owned);
	let result = authorize(&repository, &run, &agent, &call(name, json!({}))).await;
	assert!(
		matches!(result, Err(Error::Invalid(ref message))
			if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL),
		"{result:?}"
	);
}

#[rstest]
#[case::home_lacks(lists(&[], &["thread_read"], &[]), true, false)]
#[case::receiver_lacks(lists(&["thread_read"], &[], &[]), false, true)]
#[case::both_lack(lists(&[], &[], &[]), true, true)]
#[tokio::test]
async fn a_tool_a_side_lacks_pauses_the_run_naming_that_side(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
	#[case] owned: aidash_domain::federation::tool_lists::OwnedRemoteToolLists,
	#[case] home: bool,
	#[case] receiver: bool,
) {
	repository.remote = true;
	repository.lists = Some(owned);
	let result = authorize(&repository, &run, &agent, &call("thread_read", json!({}))).await;
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected an authority pause, got {result:?}");
	};
	assert_eq!(
		refusal.check,
		RefusalCheck::FederationTools { home, receiver }
	);
	// The pause is answered by the key the lists matched.
	assert_eq!(refusal.action.as_deref(), Some("thread_read"));
}

/// The defaults hold `thread_message` without files (decision 6): a message that sends files
/// is decided, and asked about, on its own key, and is never more permitted than a plain one.
#[rstest]
#[tokio::test]
async fn a_message_with_files_is_decided_on_its_own_key(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	use aidash_domain::federation::tool_lists::{DEFAULT_TOOLS, THREAD_MESSAGE_FILES};
	repository.remote = true;
	repository.lists = Some(lists(DEFAULT_TOOLS, DEFAULT_TOOLS, &[]));
	let plain = call("thread_message", json!({"content":"done"}));
	authorize(&repository, &run, &agent, &plain).await.unwrap();
	let empty = call("thread_message", json!({"content":"done","files":[]}));
	authorize(&repository, &run, &agent, &empty).await.unwrap();
	let with_files = call(
		"thread_message",
		json!({"content":"done","files":["out/report.pdf"]}),
	);
	let result = authorize(&repository, &run, &agent, &with_files).await;
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected an authority pause, got {result:?}");
	};
	assert_eq!(
		refusal.check,
		RefusalCheck::FederationTools {
			home: true,
			receiver: true
		}
	);
	assert_eq!(refusal.action.as_deref(), Some(THREAD_MESSAGE_FILES));
	// `thread_message*` names both forms.
	repository.lists = Some(lists(&["thread_message*"], &["thread_message*"], &[]));
	authorize(&repository, &run, &agent, &with_files)
		.await
		.unwrap();
	let unavailable = |result: Result<()>| {
		matches!(result, Err(Error::Invalid(message))
			if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL)
	};
	// A Block of the files form stops only messages with files.
	repository.lists = Some(lists(
		&["thread_message*"],
		&["thread_message*"],
		&[THREAD_MESSAGE_FILES],
	));
	authorize(&repository, &run, &agent, &plain).await.unwrap();
	assert!(unavailable(
		authorize(&repository, &run, &agent, &with_files).await
	));
	// A Block of the plain message stops both: files never make a message more permitted.
	repository.lists = Some(lists(
		&["thread_message*"],
		&["thread_message*"],
		&["thread_message"],
	));
	assert!(unavailable(
		authorize(&repository, &run, &agent, &with_files).await
	));
	// Lacking the plain message, the pause asks about it first.
	repository.lists = Some(lists(&[THREAD_MESSAGE_FILES], &[THREAD_MESSAGE_FILES], &[]));
	let Err(Error::AuthorityRefused(refusal)) =
		authorize(&repository, &run, &agent, &with_files).await
	else {
		panic!("expected an authority pause");
	};
	assert_eq!(refusal.action.as_deref(), Some("thread_message"));
}

#[rstest]
#[tokio::test]
async fn a_run_only_answer_of_each_side_lets_the_call_through(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	use aidash_domain::federation::tool_lists::{ToolList, ToolPattern};
	let only = ToolList::new([ToolPattern::new("thread_read").unwrap()]).unwrap();
	repository.remote = true;
	repository.lists = Some(
		aidash_domain::federation::tool_lists::OwnedRemoteToolLists {
			run_request: only.clone(),
			run_allowance: only,
			..Default::default()
		},
	);
	authorize(&repository, &run, &agent, &call("thread_read", json!({})))
		.await
		.unwrap();
}

#[rstest]
#[tokio::test]
async fn without_lists_only_reach_never_is_refused(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	authorize(&repository, &run, &agent, &call("thread_read", json!({})))
		.await
		.unwrap();
	let result = authorize(&repository, &run, &agent, &call("duty_list", json!({}))).await;
	assert!(
		matches!(result, Err(Error::Invalid(ref message))
			if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL),
		"{result:?}"
	);
}

#[rstest]
#[tokio::test]
async fn conducted_participant_skill_support_requires_bound_skills(
	mut repository: Repository,
	run: RunMetadata,
	mut agent: AgentConfig,
) {
	use aidash_domain::registry::Entry;
	use aidash_domain::registry::bindings::{
		EXPOSURE_TOOLS, ResolvedBinding, SKILL_ASSET_READ, SKILL_TOOLS,
	};

	repository.conducted = true;
	repository.subnode_allowance = Some(aidash_domain::subnodes::Allowance::default());
	agent.core_capabilities.skills = true;
	let empty_snapshot = crate::test_support::snapshot("aidash://home", "producer");
	repository.snapshot = Some(empty_snapshot.clone());

	// Without any bound Skill, plugin Skill, or skill root, skill support tools are refused.
	for name in SKILL_TOOLS
		.iter()
		.chain(EXPOSURE_TOOLS)
		.copied()
		.chain([SKILL_ASSET_READ])
	{
		assert!(
			matches!(
				authorize(&repository, &run, &agent, &call(name, json!({}))).await,
				Err(Error::AuthorityRefused(_))
			),
			"{name} must be refused without bound skills"
		);
	}

	// Binding a Skill grants skill_support tools for the conducted Participant.
	let mut with_skill = empty_snapshot;
	with_skill.bindings.push(ResolvedBinding {
		identity: QualifiedRef {
			registry_deployment: run.home_node.clone(),
			id: "aidash.skill-creator".into(),
			version: "1.0.0".into(),
		},
		definition: Entry {
			binding_normalization: None,
			installation: None,
			id: "aidash.skill-creator".into(),
			version: "1.0.0".into(),
			kind: "skill".into(),
			name: [("en".into(), "Skill creator".into())].into(),
			description: [("en".into(), "Skill".into())].into(),
			capabilities: vec![],
			tags: vec![],
			languages: vec![],
			schema: json!({}),
			config: json!({"instructions":"Follow steps"}),
		},
		digest: "digest".into(),
		origin: BindingOrigin::Explicit,
		alias: None,
		narrow: Narrowing::default(),
		installation: None,
		provider_contract_digest: None,
		provider_implementation: None,
		excluded_reason: None,
	});
	repository.snapshot = Some(with_skill);
	for name in SKILL_TOOLS
		.iter()
		.chain(EXPOSURE_TOOLS)
		.copied()
		.chain([SKILL_ASSET_READ])
	{
		// A legacy skill read names no skill_id, and an asset read needs the
		// alias a Discoverable capability would supply.
		let arguments = match name {
			"skill_read" => json!({"skill_id": null}),
			SKILL_ASSET_READ => json!({"alias": "skill-creator"}),
			_ => json!({}),
		};
		authorize(&repository, &run, &agent, &call(name, arguments))
			.await
			.unwrap_or_else(|err| panic!("{name} should be permitted via skill_support: {err:?}"));
	}
}

#[rstest]
#[tokio::test]
async fn a_named_topology_participant_cannot_discover_or_delegate(
	mut repository: Repository,
	run: RunMetadata,
	agent: AgentConfig,
) {
	repository.remote = true;
	repository.context["named_topology_participant"] = json!(true);
	let blocked = ["agent_discover", "task_delegate"];
	let mut tools = blocked
		.into_iter()
		.chain(["thread_read"])
		.map(|name| {
			(
				name.to_owned(),
				aidash_domain::tool::builtin_contract(name).unwrap(),
			)
		})
		.collect();
	filter_remote(&repository, &mut tools, Clone::clone)
		.await
		.unwrap();
	assert_eq!(
		tools.keys().map(String::as_str).collect::<Vec<_>>(),
		["thread_read"]
	);
	for name in blocked {
		let result = authorize(&repository, &run, &agent, &call(name, json!({}))).await;
		assert!(matches!(
			result,
			Err(Error::AuthorityRefused(refusal)) if refusal.check == RefusalCheck::Policy
		));
	}
}
