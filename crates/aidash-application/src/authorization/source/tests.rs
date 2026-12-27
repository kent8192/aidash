use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	federation::execution::Definition,
	policy::{PolicyBundle, Resource},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;
struct Scope {
	subjects: Vec<String>,
	bundle: PolicyBundle,
	calls: Vec<(String, Resource, Value)>,
	context: Value,
	denied: Option<&'static str>,
	generation_checked: bool,
	reject_unknown: bool,
}
fn entry(kind: &str) -> Entry {
	serde_json::from_value(
		json!({"id":kind,"version":"1.0.0","kind":kind,"name":{},"description":{},"config":{}}),
	)
	.unwrap()
}
fn inspection(kind: &str) -> Inspection {
	let agent = entry("agent");
	let metadata = entry(kind);
	Inspection {
		task_model: None,
		binding_snapshot: crate::test_support::snapshot("aidash://receiver", "agent"),
		node_id: "aidash://receiver".into(),
		authority_digest: "sha256:pinned".into(),
		generation: None,
		lineage: vec![],
		agent,
		definitions: vec![Definition {
			entry: EntityRef {
				id: metadata.id.clone(),
				version: metadata.version.clone(),
			},
			kind: kind.into(),
			digest: "sha256:definition".into(),
			metadata,
		}],
		semantic_memory: 0,
	}
}
fn task() -> Task {
	serde_json::from_value(json!({"id":Uuid::from_u128(1),"thread_id":Uuid::from_u128(2),"title":"title","description":"intent","status":"OPEN","requirements":{},"owner":null,"created_by":"requester","dependencies":[],"parent_id":null,"revision":1,"created_at":"2026-10-04T00:00:00Z"})).unwrap()
}
impl Scope {
	fn new() -> Self {
		let executor = aidash_domain::agent_subject("aidash://receiver", "agent", "1.0.0");
		Self {
			subjects: vec!["requester".into(), executor.clone()],
			bundle: serde_json::from_value(
				json!({"tenant":"tenant","subjects":{executor:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"delegated_by":null}}}),
			)
			.unwrap(),
			calls: vec![],
			context: json!({}),
			denied: None,
			generation_checked: false,
			reject_unknown: false,
		}
	}
}
#[async_trait]
impl SourceAuthorityScope for Scope {
	fn source_subjects(&self) -> &[String] {
		&self.subjects
	}
	fn source_replace_subjects(&mut self, subjects: Vec<String>) {
		self.subjects = subjects;
	}
	fn source_bundle(&self) -> &PolicyBundle {
		&self.bundle
	}
	fn source_context(&mut self, attributes: Value) {
		self.context = attributes;
	}
	fn source_resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		Resource {
			tenant: "tenant".into(),
			kind: kind.into(),
			id: id.into(),
			attributes,
		}
	}
	async fn generation_home(
		&mut self,
		_: &Task,
		_: &str,
		generation: Option<&Value>,
	) -> Result<()> {
		self.generation_checked = true;
		if generation.is_some()
			&& self.reject_unknown
			&& self
				.subjects
				.iter()
				.skip(1)
				.any(|s| !self.bundle.subjects.contains_key(s))
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		Ok(())
	}
	async fn source_thread(&mut self, id: Uuid) -> Result<Resource> {
		Ok(self.source_resource("thread", &id.to_string(), json!({"thread_id":id})))
	}
	async fn source_task_resource(&mut self, task: &Task) -> Result<Resource> {
		Ok(self.source_resource("task", &task.id.to_string(), self.context.clone()))
	}
	async fn source_require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		if self.reject_unknown
			&& self
				.subjects
				.iter()
				.skip(1)
				.any(|s| !self.bundle.subjects.contains_key(s))
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		self.calls
			.push((action.into(), resource.clone(), self.context.clone()));
		if self.denied == Some(action) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
}
#[rstest]
#[case("agent", "agent.execute")]
#[case("model", "model.infer")]
#[case("tool", "tool.invoke")]
#[case("skill", "skill.use")]
#[tokio::test]
async fn exact_receiver_dependencies_require_read_and_execution_authority(
	#[case] kind: &str,
	#[case] action: &str,
) {
	let mut scope = Scope::new();
	authorize(&mut scope, &task(), "aidash://receiver", &inspection(kind))
		.await
		.unwrap();
	assert_eq!(
		scope
			.calls
			.iter()
			.map(|(action, _, _)| action.as_str())
			.collect::<Vec<_>>(),
		vec![
			"thread.read",
			"task.read",
			"task.delegate",
			"task.execute",
			"federation.execute",
			"registry.read",
			action
		]
	);
	let (_, resource, context) = scope.calls.last().unwrap();
	assert_eq!(
		resource.id,
		format!("aidash://receiver/{kind}s/{kind}@1.0.0")
	);
	assert_eq!(
		resource.attributes["remote_node"],
		json!("aidash://receiver")
	);
	assert_eq!(resource.attributes["digest"], json!("sha256:definition"));
	assert_eq!(*context, json!({"thread_id":task().thread_id}));
	assert!(scope.generation_checked);
}

#[rstest]
#[case("cluster")]
#[case("decider")]
#[tokio::test]
async fn a_retired_definition_cannot_authorize_federated_execution(#[case] kind: &str) {
	let mut scope = Scope::new();
	assert!(matches!(
		authorize(&mut scope, &task(), "aidash://receiver", &inspection(kind)).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}
#[rstest]
#[case("thread.read")]
#[case("task.read")]
#[case("task.delegate")]
#[case("task.execute")]
#[case("federation.execute")]
#[case("registry.read")]
#[case("model.infer")]
#[tokio::test]
async fn source_denial_stops_the_remaining_dependency_checks(#[case] denied: &'static str) {
	let mut scope = Scope::new();
	scope.denied = Some(denied);
	assert!(matches!(
		authorize(
			&mut scope,
			&task(),
			"aidash://receiver",
			&inspection("model")
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(scope.calls.last().unwrap().0, denied);
}
#[rstest]
#[tokio::test]
async fn executor_must_be_the_last_subject_in_the_grant_chain() {
	let mut scope = Scope::new();
	scope.subjects.reverse();
	assert!(matches!(
		authorize(
			&mut scope,
			&task(),
			"aidash://receiver",
			&inspection("model")
		)
		.await,
		Err(Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::InvalidExecutor
		))
	));
	assert!(scope.calls.is_empty());
	assert!(!scope.generation_checked);
}
#[rstest]
#[tokio::test]
async fn unsupported_receiver_kind_cannot_gain_execution_authority() {
	let mut scope = Scope::new();
	assert!(matches!(
		authorize(
			&mut scope,
			&task(),
			"aidash://receiver",
			&inspection("future-provider")
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	assert_eq!(scope.calls.last().unwrap().0, "registry.read");
}

#[rstest]
#[case("memory")]
#[case("source")]
#[case("bundle")]
#[case("embedding")]
#[case("reranker")]
#[case("tokenizer")]
#[tokio::test]
async fn pinned_context_dependencies_preserve_source_registry_authority(
	#[case] kind: &str,
	#[values(false, true)] denied: bool,
) {
	let mut scope = Scope::new();
	if denied {
		scope.denied = Some("registry.read");
	}
	let result = authorize(&mut scope, &task(), "aidash://receiver", &inspection(kind)).await;
	if denied {
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	} else {
		result.unwrap();
	}
	assert_eq!(scope.calls.last().unwrap().0, "registry.read");
	assert_eq!(scope.calls.last().unwrap().1.kind, kind);
}

mod semantic;

mod reads;

#[tokio::test]
async fn receiver_only_executor_is_excluded_from_generation_authority() {
	let mut scope = Scope::new();
	scope.bundle.subjects.clear();
	scope.reject_unknown = true;
	let original = scope.subjects.clone();
	let mut inspection = inspection("model");
	inspection.generation = Some(json!({"intent":"generation"}));
	authorize(&mut scope, &task(), "aidash://receiver", &inspection)
		.await
		.unwrap();
	assert!(scope.generation_checked);
	assert_eq!(scope.subjects, original);
}

#[tokio::test]
async fn retired_capability_unload_definition_is_skipped_by_home_source_authorization() {
	let mut scope = Scope::new();
	let mut inspection = inspection("model");
	let unload =
		aidash_domain::registry::bindings::canonical_retired_capability_unload("aidash://receiver");
	let unload_digest =
		aidash_domain::registry::rules::digest(&serde_json::to_value(&unload).unwrap());
	inspection.definitions.push(Definition {
		entry: EntityRef {
			id: unload.id.clone(),
			version: unload.version.clone(),
		},
		kind: "tool".into(),
		digest: unload_digest,
		metadata: unload.clone(),
	});
	// Even if tool.invoke were denied on the Home, the exact canonical retired unload
	// tool is never dispatched and must not block remote continuation.
	scope.denied = Some("tool.invoke");
	authorize(&mut scope, &task(), "aidash://receiver", &inspection)
		.await
		.unwrap();
	assert!(
		!scope
			.calls
			.iter()
			.any(|(_, resource, _)| resource.id.contains("aidash.capability_unload")),
		"retired capability_unload must not be checked by Home source authorization: {:?}",
		scope.calls
	);

	// Tampered metadata or digest must NOT bypass Home source tool.invoke authorization.
	let mut spoof = unload;
	spoof.description.insert("en".into(), "Tampered".into());
	let spoof_digest =
		aidash_domain::registry::rules::digest(&serde_json::to_value(&spoof).unwrap());
	let mut spoofed_inspection = inspection;
	let last = spoofed_inspection.definitions.last_mut().unwrap();
	last.metadata = spoof;
	last.digest = spoof_digest;
	assert!(
		authorize(
			&mut scope,
			&task(),
			"aidash://receiver",
			&spoofed_inspection
		)
		.await
		.is_err()
	);
}
