use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	generation::remote::Ancestor,
	identity::execution::ExecutionPrincipal,
	policy::{PolicyBundle, Resource},
};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

struct Scope {
	bundle: PolicyBundle,
	subjects: Vec<String>,
	context: Value,
	calls: Vec<(String, Vec<String>)>,
	queried_refs: Vec<EntityRef>,
	active: bool,
	model_kind: String,
	denied_action: Option<String>,
	/// The action whose definition this Node's Registry lacks.
	missing_action: Option<String>,
}
impl Scope {
	fn new() -> Self {
		let executor = aidash_domain::agent_subject(&receiver_address(), "agent", "1.0.0");
		Self {
			bundle: serde_json::from_value(
				json!({"tenant":"local","subjects":{executor:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"delegated_by":null}}}),
			)
			.unwrap(),
			subjects: vec!["mapped".into()],
			context: json!({"source_subject":"human"}),
			calls: vec![],
			queried_refs: vec![],
			active: true,
			model_kind: "model".into(),
			denied_action: None,
			missing_action: None,
		}
	}
	fn call(&mut self, name: &str) {
		self.calls.push((name.into(), self.subjects.clone()));
	}
}
fn receiver_address() -> String {
	aidash_domain::nodes::NodeAddress::derived("aidash://receiver", "receiver").to_string()
}
#[async_trait]
impl PeerInspectionScope for Scope {
	fn node_id(&self) -> &str {
		"aidash://receiver"
	}
	fn receiver_address(&self) -> String {
		receiver_address()
	}
	async fn receiver_resource(&mut self) -> Result<Resource> {
		Ok(self.resource(
			"node",
			aidash_domain::nodes::NodeName::derived("receiver").as_str(),
			json!({"label":"Receiver","default":true}),
		))
	}
	fn identity(&self) -> ExecutionPrincipal {
		ExecutionPrincipal {
			tenant: "local".into(),
			subject: "mapped".into(),
			credential_id: Uuid::from_u128(1),
		}
	}
	fn bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	fn subjects(&self) -> &[String] {
		&self.subjects
	}
	fn push_subject(&mut self, subject: String) {
		self.subjects.push(subject);
	}
	async fn record_binding_refusal(&mut self, _: &Resource, _: &str) -> Result<()> {
		Ok(())
	}
	async fn federation_tool_lists(
		&mut self,
		_: &str,
	) -> Result<
		Option<(
			aidash_domain::federation::tool_lists::ToolList,
			aidash_domain::federation::tool_lists::ToolList,
		)>,
	> {
		Ok(None)
	}
	async fn invalid_executor(&mut self, _: &Resource) -> Result<()> {
		Ok(())
	}
	fn context(&mut self) -> &mut Value {
		&mut self.context
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "local".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	async fn require(&mut self, _: &Resource, action: &str) -> Result<()> {
		self.call(action);
		// Like the native scope, an unknown pushed executor is not an explicit
		// deny, so it surfaces as an authority-approval refusal.
		if self.subjects.len() > 1
			&& self
				.subjects
				.last()
				.is_some_and(|subject| !self.bundle.subjects.contains_key(subject))
		{
			return Err(Error::RemoteExecutionRefused(
				aidash_domain::federation::execution::Refusal::PolicyAsk,
			));
		}
		Ok(())
	}
	async fn generation(&mut self, _: &str, _: &InspectInput) -> Result<Option<Value>> {
		self.call("generation");
		Ok(None)
	}
	async fn closure_entry(
		&mut self,
		reference: &EntityRef,
		action: &str,
		_users: &[EntityRef],
	) -> Result<Entry> {
		self.entry(reference, action).await
	}
	async fn entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		self.call(action);
		self.queried_refs.push(reference.clone());
		let missing = || {
			Error::NotFound(format!(
				"registry entry {}@{} was not found",
				reference.id, reference.version
			))
		};
		if self.missing_action.as_deref() == Some(action) {
			return Err(missing());
		}
		if self.denied_action.as_deref() == Some(action) {
			if action == "decision.invoke" {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			return Err(crate::authorization::catalog::policy_refusal(
				"task_delegate",
				action,
			));
		}
		let snapshot = crate::test_support::snapshot("aidash://receiver", "agent");
		let mut entry = snapshot
			.definitions
			.iter()
			.find(|d| d.identity.local() == *reference)
			.ok_or_else(missing)?
			.definition
			.clone();
		if entry.kind == "model" {
			entry.kind = self.model_kind.clone();
		}
		Ok(entry)
	}
	async fn bindings(
		&mut self,
		_: &Entry,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Ok(crate::test_support::snapshot("aidash://receiver", "agent"))
	}
	fn entry_resource(&self, entry: &Entry) -> Resource {
		self.resource("registry", &entry.id, json!({}))
	}
	async fn active_installation(&mut self, _: &Entry) -> Result<bool> {
		self.call("active");
		Ok(self.active)
	}
	async fn pinned_installation(&mut self, _: &Entry) -> Result<()> {
		self.call("pinned");
		Ok(())
	}
	async fn lineage(&mut self) -> Result<Vec<Ancestor>> {
		self.call("lineage");
		Ok(vec![])
	}
}
fn input() -> InspectInput {
	serde_json::from_value(json!({"agent":{"id":"agent","version":"1.0.0"},"requirements":{}}))
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn preflight_checks_receiver_and_delegated_executor_before_pinning_definitions() {
	let mut scope = Scope::new();
	let inspection = inspect(&mut scope, "aidash://home", &input())
		.await
		.unwrap();
	let executor = aidash_domain::agent_subject(&receiver_address(), "agent", "1.0.0");
	assert_eq!(
		scope.calls[0],
		("federation.execute".into(), vec!["mapped".into()])
	);
	assert_eq!(
		scope.calls[2],
		(
			"federation.execute".into(),
			vec!["mapped".into(), executor.clone()]
		)
	);
	assert_eq!(
		inspection.definitions.len(),
		inspection.binding_snapshot.definitions.len()
	);
	assert!(inspection.definitions.iter().any(|d| d.kind == "agent"));
	assert!(inspection.definitions.iter().any(|d| d.kind == "model"));
	assert!(inspection.definitions.iter().any(|d| d.kind == "tool"));
	assert_eq!(
		inspection.authority_digest,
		digest(
			&json!({"source_node":"aidash://home","source_subject":"human","tenant":"local","credential_id":Uuid::from_u128(1),"subjects":["mapped",executor]})
		)
	);
}

#[rstest]
#[tokio::test]
async fn missing_executor_authority_stops_before_catalog_access() {
	let mut scope = Scope::new();
	scope.bundle.subjects.clear();
	assert!(matches!(
		inspect(&mut scope, "aidash://home", &input()).await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::CatalogApproval
		))
	));
	assert_eq!(scope.calls.len(), 3);
	assert_eq!(scope.calls[0].0, "federation.execute");
}

#[rstest]
#[tokio::test]
async fn inactive_installation_stops_before_model_or_pinned_dependency_use() {
	let mut scope = Scope::new();
	scope.active = false;
	assert!(matches!(
		inspect(&mut scope, "aidash://home", &input()).await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::InstallationInactive
		))
	));
	assert_eq!(scope.calls.last().unwrap().0, "active");
	assert!(
		!scope
			.calls
			.iter()
			.any(|(name, _)| name == "pinned" || name == "model.infer")
	);
}

#[rstest]
#[tokio::test]
async fn wrong_dependency_kind_cannot_become_an_admitted_definition() {
	let mut scope = Scope::new();
	scope.model_kind = "tool".into();
	let result = inspect(&mut scope, "aidash://home", &input()).await;
	assert!(
		matches!(result, Err(Error::Invalid(ref message)) if message=="executor dependency has the wrong kind")
	);
	assert!(!scope.calls.iter().any(|(name, _)| name == "lineage"));
}

#[rstest]
#[tokio::test]
async fn denied_bound_tool_invocation_prevents_remote_preflight() {
	let mut scope = Scope::new();
	scope.denied_action = Some("tool.invoke".into());
	assert!(matches!(
		inspect(&mut scope, "aidash://home", &input()).await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::Policy
		))
	));
	let (action, subjects) = scope.calls.last().unwrap();
	assert_eq!(action, "tool.invoke");
	assert_eq!(
		subjects,
		&[
			"mapped".to_owned(),
			aidash_domain::agent_subject(&receiver_address(), "agent", "1.0.0")
		]
	);
	assert!(!scope.calls.iter().any(|(name, _)| name == "lineage"));
}

/// A dependency this Node lacks is refused like an unapproved one, so a peer cannot
/// tell a missing definition from an unapproved one (#813).
#[rstest]
#[tokio::test]
async fn a_missing_dependency_is_refused_like_an_unapproved_one() {
	let mut scope = Scope::new();
	scope.missing_action = Some("tool.invoke".into());
	let result = inspect(&mut scope, "aidash://home", &input()).await;
	assert!(
		matches!(
			result,
			Err(Error::RemoteExecutionRefused(
				aidash_domain::federation::execution::Refusal::CatalogApproval
			))
		),
		"{result:?}"
	);
	assert!(!scope.calls.iter().any(|(name, _)| name == "lineage"));
}

/// The receiver re-authorizes a Run admitted before the built-in Memory changed
/// under its version with the Run's own canonical bytes (#2135, ADR 0202).
#[rstest]
#[case::retired_query(false)]
#[case::with_per_call_caps(true)]
#[tokio::test]
async fn a_retained_run_keeps_the_builtin_memory_of_an_earlier_release(
	#[case] per_call_caps: bool,
) {
	use aidash_domain::registry::bindings::memory_defaults::MEMORY_ID;
	let admitted = inspect(&mut Scope::new(), "aidash://home", &input())
		.await
		.unwrap();
	let mut memory = admitted
		.binding_snapshot
		.definitions
		.iter()
		.find(|saved| saved.identity.id == MEMORY_ID)
		.expect("a remote Run pins the built-in Memory")
		.definition
		.clone();
	let pin = |entry: &Entry| {
		let mut pinned = admitted.clone();
		let digest = digest(&json!(entry));
		for saved in &mut pinned.binding_snapshot.definitions {
			if saved.identity.id == MEMORY_ID {
				saved.definition = entry.clone();
				saved.digest = digest.clone();
			}
		}
		for saved in &mut pinned.binding_snapshot.bindings {
			if saved.identity.id == MEMORY_ID {
				saved.definition = entry.clone();
				saved.digest = digest.clone();
			}
		}
		for saved in &mut pinned.definitions {
			if saved.entry.id == MEMORY_ID {
				saved.metadata = entry.clone();
				saved.digest = digest.clone();
			}
		}
		pinned
	};
	memory.config["context_source"]["query"] = json!("task-inputs@1");
	if per_call_caps {
		memory.config["policy"]["bounds"]["max_model_tokens"] = json!(65_536);
		memory.config["policy"]["bounds"]["max_cost_micros"] = json!(1_000_000);
	}
	let pinned = pin(&memory);
	assert_ne!(pinned.definitions, admitted.definitions);
	let inspection = inspect_retained(&mut Scope::new(), "aidash://home", &input(), &pinned)
		.await
		.unwrap();
	// The Home compares this metadata with the snapshot it saved.
	assert_eq!(inspection.definitions, pinned.definitions);

	memory.config["policy"]["bounds"]["max_units"] = json!(63);
	assert!(
		inspect_retained(&mut Scope::new(), "aidash://home", &input(), &pin(&memory))
			.await
			.is_err()
	);
}

#[tokio::test]
async fn configurator_is_refused_before_remote_admission_or_catalog_access() {
	let mut scope = Scope::new();
	let mut input = input();
	input.agent.id = crate::registry::system::configurator::ID.into();
	let error = inspect(&mut scope, "aidash://home", &input)
		.await
		.unwrap_err();
	assert!(matches!(
		error,
		Error::RemoteExecutionRefused(Refusal::InvalidExecutor)
	));
	assert!(scope.calls.is_empty());
}

#[tokio::test]
async fn inspect_retained_preserves_retired_capability_unload_without_catalog_approval() {
	let admitted = inspect(&mut Scope::new(), "aidash://home", &input())
		.await
		.unwrap();
	let unload =
		aidash_domain::registry::bindings::canonical_retired_capability_unload("aidash://receiver");
	let unload_digest = digest(&json!(unload));
	let mut pinned = admitted;
	pinned.binding_snapshot.definitions.push(
		aidash_domain::registry::bindings::ResolvedDefinition {
			identity: aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: "aidash://receiver".into(),
				id: unload.id.clone(),
				version: unload.version.clone(),
			},
			digest: unload_digest.clone(),
			definition: unload.clone(),
		},
	);
	pinned.definitions.push(Definition {
		entry: EntityRef {
			id: unload.id.clone(),
			version: unload.version.clone(),
		},
		kind: "tool".into(),
		digest: unload_digest,
		metadata: unload.clone(),
	});
	// Inspection definitions are ordered by the canonical (id, version) key.
	pinned
		.definitions
		.sort_by(|a, b| (&a.entry.id, &a.entry.version).cmp(&(&b.entry.id, &b.entry.version)));

	// Receiver Scope does NOT seed `aidash.capability_unload` in its catalog,
	// yet inspect_retained succeeds without querying the catalog for it and
	// preserves the historical definition entry so federation admission counts
	// match while Home/foreign_reads skip it.
	let mut positive_scope = Scope::new();
	let inspection = inspect_retained(&mut positive_scope, "aidash://home", &input(), &pinned)
		.await
		.unwrap();
	assert_eq!(inspection.definitions, pinned.definitions);
	assert!(
		!positive_scope
			.queried_refs
			.iter()
			.any(|r| r.id == "aidash.capability_unload"),
		"canonical retired capability_unload must not trigger catalog lookup"
	);

	// Tampered metadata claiming `operation: "capability_unload"` must NOT bypass catalog checks.
	let mut spoofed = pinned;
	let spoof = spoofed
		.binding_snapshot
		.definitions
		.iter_mut()
		.find(|d| d.identity.id == "aidash.capability_unload")
		.unwrap();
	spoof
		.definition
		.description
		.insert("en".into(), "Tampered".into());
	spoof.digest = digest(&json!(spoof.definition));
	let mut spoofed_scope = Scope::new();
	assert!(matches!(
		inspect_retained(&mut spoofed_scope, "aidash://home", &input(), &spoofed).await,
		Err(Error::RemoteExecutionRefused(Refusal::CatalogApproval))
	));
	assert!(
		spoofed_scope
			.queried_refs
			.iter()
			.any(|r| r.id == "aidash.capability_unload"),
		"spoofed capability_unload must reach catalog lookup instead of bypassing it: {:?}",
		spoofed_scope.queried_refs
	);
}
