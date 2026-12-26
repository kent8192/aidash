//! Current authority is rechecked over the complete admitted closure.
use super::*;
use crate::ports::authorization::guard::{RunGuardScope, UseRecheckScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, RunPhase, Task, TaskStatus,
	policy::{PolicyBundle, Resource},
	registry::{Entry, bindings::BindingSnapshot},
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::json;
use uuid::Uuid;
#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(3),
		home_node: "aidash://local/brave-otter-k3m9q2xa".into(),
		agent_id: "producer".into(),
		agent_version: "1.0.0".into(),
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
struct Scope {
	visible: bool,
	bundle: PolicyBundle,
	snapshot: BindingSnapshot,
	calls: Vec<String>,
	fail: Option<String>,
	deny: Option<String>,
	refusal: Option<crate::ports::authorization::guard::RunRefusal>,
	changed: Option<String>,
	/// The definition the Node serves now, where it is not the pinned one.
	served: Option<Entry>,
	reference_available: bool,
}
#[fixture]
fn scope() -> Scope {
	let node = "aidash://local";
	let subject =
		aidash_domain::agent_subject("aidash://local/brave-otter-k3m9q2xa", "producer", "1.0.0");
	let mut agent = crate::test_support::agent("producer");
	agent.config["remove_default"] = json!(
		aidash_domain::registry::bindings::DEFAULT_TOOLS
			.iter()
			.filter(|name| **name != "memory_read")
			.collect::<Vec<_>>()
	);
	agent.config["bindings"] = json!([
		{"kind":"tool","target":{"registry_deployment":node,"id":"other-tool","version":"1.0.0"},"alias":"other"},
		{"kind":"tool","target":{"registry_deployment":node,"id":"tool","version":"1.0.0"}}
	]);
	let tool = crate::test_support::entry(
		"tool",
		"tool",
		json!({"registry_deployment":node,"provider":"integration.http@1","operation":"invoke","default_alias":"lookup","tier":"integration","transport":{"transport":"http","endpoint":"https://fixture.invalid","replay":"unsafe"}}),
	);
	let other_tool = crate::test_support::http_tool(node, "other-tool", "other");
	Scope {
		visible: true,
		bundle: serde_json::from_value(
			json!({"tenant":"tenant","subjects":{subject:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"delegated_by":null}}}),
		)
		.unwrap(),
		snapshot: crate::test_support::resolve(node, &agent, false, vec![tool, other_tool]),
		calls: vec![],
		fail: None,
		deny: None,
		refusal: None,
		changed: None,
		served: None,
		reference_available: true,
	}
}
impl Scope {
	fn record(&mut self, name: impl Into<String>) -> Result<()> {
		let name = name.into();
		self.calls.push(name.clone());
		if self.fail.as_ref() == Some(&name) {
			return Err(Error::Port(Box::new(std::io::Error::other(name))));
		}
		if self.deny.as_ref() == Some(&name) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	fn current(&self, reference: &EntityRef) -> Entry {
		if let Some(served) = &self.served
			&& served.id == reference.id
		{
			return served.clone();
		}
		let mut entry = self
			.snapshot
			.definitions
			.iter()
			.find(|d| {
				d.identity.registry_deployment == self.node_id() && d.identity.local() == *reference
			})
			.map(|d| d.definition.clone())
			.unwrap_or_else(|| crate::test_support::entry(&reference.id, "agent", json!({})));
		if self.changed.as_deref() == Some(&reference.id) {
			entry.tags.push("changed".into());
		}
		entry
	}
}
#[async_trait]
impl UseRecheckScope for Scope {
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		self.record(format!("catalog:{}:{action}", reference.id))?;
		Ok(self.current(reference))
	}
	async fn reference_embedding_available(&mut self, _: &EntityRef) -> Result<bool> {
		self.record("reference-availability")?;
		Ok(self.reference_available)
	}
	async fn closure_catalog(
		&mut self,
		reference: &EntityRef,
		action: &str,
		users: &[EntityRef],
	) -> Result<Entry> {
		let users = users
			.iter()
			.map(|user| user.id.as_str())
			.collect::<Vec<_>>()
			.join(",");
		self.record(format!("closure:{}:{action}:{users}", reference.id))?;
		Ok(self.current(reference))
	}
	async fn metadata(&mut self, reference: &EntityRef) -> Result<Entry> {
		self.record(format!("metadata:{}:registry.read", reference.id))?;
		Ok(self.current(reference))
	}
	async fn binding_snapshot(&mut self, _: &RunMetadata) -> Result<BindingSnapshot> {
		self.record("snapshot")?;
		Ok(self.snapshot.clone())
	}
}
#[async_trait]
impl RunGuardScope for Scope {
	fn bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	async fn run_visible(&mut self, _: &RunMetadata) -> Result<bool> {
		self.record("visible")?;
		Ok(self.visible)
	}
	async fn run_refusal(
		&mut self,
		_: &RunMetadata,
	) -> Result<crate::ports::authorization::guard::RunRefusal> {
		self.record("refusal")?;
		Ok(self.refusal.clone().unwrap_or(
			crate::ports::authorization::guard::RunRefusal::Authority {
				check: "run.read".into(),
			},
		))
	}
	async fn task_read(&mut self, id: Uuid) -> Result<Task> {
		self.record("task_read")?;
		Ok(Task {
			id,
			thread_id: Uuid::from_u128(3),
			title: "Saved task".into(),
			description: String::new(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "creator".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 7,
			created_at: Utc::now(),
		})
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.record("task_resource")?;
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "task".into(),
			id: task.id.to_string(),
			attributes: json!({"creator":task.created_by,"revision":task.revision}),
		})
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		self.record(action)
	}
	async fn require_live(&mut self, _: Uuid, _: &EntityRef) -> Result<()> {
		self.record("live")
	}
	async fn check_pinned(&mut self, _: &Entry) -> Result<()> {
		self.record("pinned")
	}
	async fn context_authority(&mut self, _: &RunMetadata) -> Result<()> {
		self.record("context")
	}
}
#[rstest]
#[case(false, false)]
#[case(true, true)]
#[tokio::test]
async fn unavailable_reference_embedding_requires_new_version_but_policy_denial_stays_forbidden(
	mut scope: Scope,
	run: RunMetadata,
	#[case] available: bool,
	#[case] denied: bool,
) {
	with_reference_embedding(&mut scope, available);
	if denied {
		scope.deny = Some("catalog:reference-embedding:registry.read".into());
	}
	let error = authorize(&mut scope, &run, true).await.unwrap_err();
	if available {
		assert!(matches!(
			error,
			Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed)
		));
	} else {
		assert!(error.to_string().contains("register a new agent version"));
	}
}
/// Makes the Agent of `scope` pin a reference embedding, and sets whether it is still available.
fn with_reference_embedding(scope: &mut Scope, available: bool) {
	let mut agent = scope
		.snapshot
		.definitions
		.iter()
		.find(|d| d.identity == scope.snapshot.agent)
		.unwrap()
		.definition
		.clone();
	agent.config["reference_embedding"] = json!({"id":"reference-embedding","version":"1.0.0"});
	let mut definitions = scope
		.snapshot
		.definitions
		.iter()
		.map(|d| d.definition.clone())
		.collect::<Vec<_>>();
	definitions.push(crate::test_support::entry("reference-embedding", "embedding", json!({"provider":"openai_compatible","endpoint":"https://example.com","model":"fixture","model_version":"1","dimensions":2,"inputs":["text","image"]})));
	scope.snapshot = crate::test_support::resolve("aidash://local", &agent, false, definitions);
	scope.reference_available = available;
}
#[rstest]
#[tokio::test]
async fn use_recheck_blocks_a_run_whose_reference_embedding_is_no_longer_available(
	mut scope: Scope,
	run: RunMetadata,
) {
	// Unlike `authorize`, which asks for a new Agent version, the Use Recheck names the
	// definition: a worker boundary, a running operation and a resume all act on a block, and an
	// error would leave the operation running (#769).
	with_reference_embedding(&mut scope, false);
	let blocked = use_recheck(&mut scope, &run).await.unwrap().unwrap();
	assert_eq!(blocked.id, "reference-embedding");
	with_reference_embedding(&mut scope, true);
	assert_eq!(use_recheck(&mut scope, &run).await.unwrap(), None);
}
#[rstest]
#[tokio::test]
async fn builtin_memory_keeps_current_source_authority_without_a_native_area(
	mut scope: Scope,
	run: RunMetadata,
) {
	let config = authorize(&mut scope, &run, true).await.unwrap();
	assert_eq!(
		config.memory.as_ref().map(|memory| memory.id.as_str()),
		Some(aidash_domain::registry::bindings::memory_defaults::MEMORY_ID)
	);
	assert!(!config.core_capabilities.enabled());
	assert!(!scope.calls.contains(&"context".into()));
	for definition in &scope.snapshot.definitions {
		let path = "catalog";
		assert!(
			scope
				.calls
				.contains(&format!("{path}:{}:registry.read", definition.identity.id))
		);
	}
}
#[rstest]
#[case("fixture-model")]
#[case("other-tool")]
#[case("aidash.memory")]
#[case("tool")]
#[case("aidash.thread_read")]
#[case("aidash.human_request")]
#[tokio::test]
async fn revocation_of_any_admitted_dependency_prevents_accepting_output(
	mut scope: Scope,
	run: RunMetadata,
	#[case] dependency: &str,
) {
	let path = "catalog";
	scope.deny = Some(format!("{path}:{dependency}:registry.read"));
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed))
	));
}
#[rstest]
#[case("producer")]
#[case("fixture-model")]
#[case("other-tool")]
#[case("aidash.memory")]
#[case("tool")]
#[tokio::test]
async fn a_changed_immutable_definition_cannot_replace_the_admitted_one(
	mut scope: Scope,
	run: RunMetadata,
	#[case] dependency: &str,
) {
	scope.changed = Some(dependency.into());
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::Conflict(_))
	));
}
/// The Node serves the built-in Memory of its own release under the version an
/// earlier release used. A Run of that release resumes with the exact bytes it
/// pinned; an altered copy with a matching digest does not.
#[rstest]
#[case::retired_query_policy(false)]
#[case::per_call_caps(true)]
#[tokio::test]
async fn a_run_keeps_the_builtin_memory_of_an_earlier_release(
	mut scope: Scope,
	run: RunMetadata,
	#[case] per_call_caps: bool,
) {
	use aidash_domain::registry::bindings::memory_defaults::{MEMORY_ID, VERSION, definition};
	let served = definition(MEMORY_ID, VERSION).unwrap().unwrap();
	let mut pinned = served.clone();
	pinned.config["context_source"]["query"] = json!("task-inputs@1");
	if per_call_caps {
		pinned.config["policy"]["bounds"]["max_model_tokens"] = json!(65_536);
		pinned.config["policy"]["bounds"]["max_cost_micros"] = json!(1_000_000);
	}
	assert_ne!(pinned, served);
	scope.served = Some(served);
	let pin = |scope: &mut Scope, entry: &Entry| {
		let digest = aidash_domain::registry::rules::digest(&json!(entry));
		for saved in &mut scope.snapshot.definitions {
			if saved.identity.id == MEMORY_ID {
				saved.definition = entry.clone();
				saved.digest = digest.clone();
			}
		}
		for saved in &mut scope.snapshot.bindings {
			if saved.identity.id == MEMORY_ID {
				saved.definition = entry.clone();
				saved.digest = digest.clone();
			}
		}
	};

	pin(&mut scope, &pinned);
	authorize(&mut scope, &run, true).await.unwrap();
	assert_eq!(use_recheck(&mut scope, &run).await.unwrap(), None);

	pinned.config["policy"]["bounds"]["max_units"] = json!(63);
	pin(&mut scope, &pinned);
	assert!(authorize(&mut scope, &run, true).await.is_err());
	assert!(use_recheck(&mut scope, &run).await.is_err());
}
#[rstest]
#[case("visible")]
#[case("task_read")]
#[case("task.execute")]
#[case("live")]
#[case("pinned")]
#[case("snapshot")]
#[case("context")]
#[tokio::test]
async fn adapter_fault_stops_at_the_failing_boundary(
	mut scope: Scope,
	run: RunMetadata,
	#[case] boundary: &str,
) {
	if boundary == "context" {
		let mut root = scope
			.snapshot
			.definitions
			.iter()
			.find(|d| d.identity == scope.snapshot.agent)
			.unwrap()
			.definition
			.clone();
		root.binding_normalization = None;
		root.config["remove_default"]
			.as_array_mut()
			.unwrap()
			.retain(|name| name != "file_read");
		let extras = scope
			.snapshot
			.definitions
			.iter()
			.filter(|d| ["tool", "other-tool"].contains(&d.identity.id.as_str()))
			.map(|d| d.definition.clone())
			.collect();
		scope.snapshot = crate::test_support::resolve("aidash://local", &root, false, extras);
	}
	scope.fail = Some(boundary.into());
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::Port(_))
	));
	assert_eq!(scope.calls.last().unwrap(), boundary);
}
#[rstest]
#[tokio::test]
async fn hidden_run_stops_before_any_registry_disclosure(mut scope: Scope, run: RunMetadata) {
	scope.visible = false;
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::AuthorityRefused(_))
	));
	assert_eq!(scope.calls, ["visible", "refusal"]);
}
#[rstest]
#[tokio::test]
async fn a_missing_agent_subject_is_rejected(mut scope: Scope, run: RunMetadata) {
	scope.bundle.subjects.clear();
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CapabilityUnapproved
		))
	));
	// The Use Recheck reads the Binding first; nothing past the subject check runs.
	assert!(!scope.calls.contains(&"pinned".into()));
	assert!(!scope.calls.contains(&"context".into()));
}

#[rstest]
#[tokio::test]
async fn terminal_delivery_does_not_reopen_the_failed_inference_context(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.fail = Some("snapshot".into());
	authorize(&mut scope, &run, false).await.unwrap();
	assert!(!scope.calls.contains(&"snapshot".into()));
	assert!(!scope.calls.contains(&"context".into()));
	assert_eq!(scope.calls.last().unwrap(), "pinned");
	// The same broken context still prevents execution; delivery is not a
	// compatibility or reconstruction path for a new model/tool turn.
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::Port(_))
	));
}

#[rstest]
#[case("task.execute", ForbiddenReason::PolicyDenied)]
#[case("catalog:producer:agent.execute", ForbiddenReason::ReadRecheckFailed)]
#[case("pinned", ForbiddenReason::PolicyDenied)]
#[tokio::test]
async fn terminal_delivery_retains_current_task_agent_and_installation_authority(
	mut scope: Scope,
	run: RunMetadata,
	#[case] boundary: &str,
	#[case] expected: ForbiddenReason,
) {
	scope.deny = Some(boundary.into());
	assert!(matches!(
		authorize(&mut scope, &run, false).await,
		Err(Error::ForbiddenBecause(reason)) if reason == expected
	));
	assert!(!scope.calls.contains(&"snapshot".into()));
}

#[rstest]
#[tokio::test]
async fn a_delegated_agents_model_is_checked_against_that_agent(
	mut scope: Scope,
	run: RunMetadata,
) {
	// producer → agent tool → delegate → delegated-model (ADR 0095).
	let node = "aidash://local";
	let model = |id: &str| {
		crate::test_support::entry(
			id,
			"model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"https://fixture.invalid","context_window":200000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}),
		)
	};
	let mut producer = crate::test_support::agent("producer");
	producer.config["remove_default"] = json!(aidash_domain::registry::bindings::DEFAULT_TOOLS);
	producer.config["bindings"] = json!([
		{"kind":"tool","target":{"registry_deployment":node,"id":"delegation","version":"1.0.0"}}
	]);
	let mut delegate = crate::test_support::agent("delegate");
	delegate.config["model"] = json!({"id":"delegated-model","version":"1.0.0"});
	delegate.config["remove_default"] = json!(aidash_domain::registry::bindings::DEFAULT_TOOLS);
	let tool = crate::test_support::entry(
		"delegation",
		"tool",
		json!({"registry_deployment":node,"provider":"integration.agent@1","operation":"invoke","default_alias":"delegate","tier":"integration","transport":{"transport":"agent","node_id":node,"agent":{"id":"delegate","version":"1.0.0"}}}),
	);
	scope.snapshot = crate::test_support::resolve(
		node,
		&producer,
		false,
		vec![
			tool,
			delegate,
			model("fixture-model"),
			model("delegated-model"),
		],
	);
	authorize(&mut scope, &run, true).await.unwrap();
	assert!(
		scope
			.calls
			.contains(&"closure:delegated-model:registry.read:delegate".into()),
		"{:?}",
		scope.calls
	);
	for used in ["fixture-model", "delegation", "delegate"] {
		assert!(
			scope
				.calls
				.contains(&format!("catalog:{used}:registry.read")),
			"{used}: {:?}",
			scope.calls
		);
	}
}

#[rstest]
#[case("producer", "catalog:producer:agent.execute")]
#[case("fixture-model", "catalog:fixture-model:registry.read")]
#[case("aidash.memory", "catalog:aidash.memory:registry.read")]
#[case("tool", "catalog:tool:registry.read")]
#[tokio::test]
async fn use_recheck_names_the_first_definition_the_run_may_not_use(
	mut scope: Scope,
	run: RunMetadata,
	#[case] withdrawn: &str,
	#[case] call: &str,
) {
	scope.deny = Some(call.into());
	let blocked = use_recheck(&mut scope, &run).await.unwrap().unwrap();
	assert_eq!(blocked.id, withdrawn);
	// Only what the Run uses is looked at, not who may see it or its Task.
	for other in ["visible", "task_read", "task.execute", "live", "pinned"] {
		assert!(!scope.calls.contains(&other.into()), "{other}");
	}
}
#[rstest]
#[tokio::test]
async fn use_recheck_of_a_usable_run_finds_nothing(mut scope: Scope, run: RunMetadata) {
	assert_eq!(use_recheck(&mut scope, &run).await.unwrap(), None);
	for definition in &scope.snapshot.definitions {
		let path = "catalog";
		assert!(
			scope
				.calls
				.contains(&format!("{path}:{}:registry.read", definition.identity.id))
		);
	}
}
#[rstest]
#[tokio::test]
async fn use_recheck_keeps_digest_changes_and_adapter_faults_as_errors(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.changed = Some("aidash.memory".into());
	assert!(matches!(
		use_recheck(&mut scope, &run).await,
		Err(Error::Conflict(_))
	));
	scope.changed = None;
	scope.fail = Some("snapshot".into());
	assert!(matches!(
		use_recheck(&mut scope, &run).await,
		Err(Error::Port(_))
	));
}
#[rstest]
#[tokio::test]
async fn a_withdrawn_definition_refuses_authorize_as_forbidden(mut scope: Scope, run: RunMetadata) {
	scope.deny = Some("catalog:aidash.memory:registry.read".into());
	assert!(matches!(
		authorize(&mut scope, &run, true).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed))
	));
}

#[rstest]
#[case::run_policy(None, "run.read")]
#[case::read_policy(
	Some(crate::ports::authorization::guard::RunRefusal::Authority { check: "message read".into() }),
	"message read"
)]
#[tokio::test]
async fn a_refused_read_walk_pauses_the_run_naming_its_check(
	mut scope: Scope,
	run: RunMetadata,
	#[case] refusal: Option<crate::ports::authorization::guard::RunRefusal>,
	#[case] check: &str,
) {
	scope.visible = false;
	scope.refusal = refusal;
	let error = authorize(&mut scope, &run, true).await.unwrap_err();
	assert!(
		matches!(&error, Error::AuthorityRefused(refusal)
			if refusal.tool == "step admission" && refusal.action.as_deref() == Some(check)),
		"{error:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_read_that_is_gone_fails_the_step_naming_its_check_and_never_pauses(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.visible = false;
	scope.refusal = Some(crate::ports::authorization::guard::RunRefusal::Removed {
		check: "message read".into(),
	});
	let error = authorize(&mut scope, &run, true).await.unwrap_err();
	assert!(
		matches!(&error, Error::Conflict(message) if message.contains("step admission: message read refused")),
		"{error:?}"
	);
}

#[rstest]
#[tokio::test]
async fn failure_delivery_proceeds_past_a_read_that_is_gone(mut scope: Scope, run: RunMetadata) {
	// Delivering a failure only closes the Task, so a gone source must not strand it.
	scope.visible = false;
	scope.refusal = Some(crate::ports::authorization::guard::RunRefusal::Removed {
		check: "message read".into(),
	});
	authorize(&mut scope, &run, false).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn use_recheck_skips_retired_capability_unload_definition(
	mut scope: Scope,
	run: RunMetadata,
) {
	// Pre-0138 deferred Runs pin canonical `aidash.capability_unload@1.0.0` in their
	// immutable BindingSnapshot without an explicit Catalog Approval row.
	// Use Recheck must skip it so those Runs can resume while dispatch keeps it retired.
	let unload_entry =
		aidash_domain::registry::bindings::canonical_retired_capability_unload("aidash://local");
	let unload_digest =
		aidash_domain::registry::rules::digest(&serde_json::to_value(&unload_entry).unwrap());
	scope
		.snapshot
		.definitions
		.push(aidash_domain::registry::bindings::ResolvedDefinition {
			identity: aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: "aidash://local".into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			},
			digest: unload_digest,
			definition: unload_entry.clone(),
		});
	scope.deny = Some("catalog:aidash.capability_unload:registry.read".into());

	assert_eq!(use_recheck(&mut scope, &run).await.unwrap(), None);
	assert!(
		!scope
			.calls
			.iter()
			.any(|call| call.contains("aidash.capability_unload")),
		"retired capability_unload must not be queried in Catalog Approval: {:?}",
		scope.calls
	);

	// A tampered digest or altered metadata must NOT be treated as the retired builtin.
	let mut tampered = unload_entry;
	tampered.description.insert("en".into(), "Tampered".into());
	let tampered_digest =
		aidash_domain::registry::rules::digest(&serde_json::to_value(&tampered).unwrap());
	scope.snapshot.definitions.last_mut().unwrap().definition = tampered;
	scope.snapshot.definitions.last_mut().unwrap().digest = tampered_digest;
	assert!(use_recheck(&mut scope, &run).await.unwrap().is_some());
}
