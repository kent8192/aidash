use super::*;
use crate::{
	Error,
	ports::{Credentials, registry::CoreToolCatalog},
	registry::DefinitionValidation,
};
use aidash_domain::{RunPhase, registry::Entry};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

struct Contracts;
impl Credentials for Contracts {
	fn resolve(&self, _: &str) -> Result<String> {
		panic!("prompt budgeting cannot disclose credentials")
	}
}
impl CoreToolCatalog for Contracts {
	fn specifications(
		&self,
		_: &aidash_domain::capabilities::CoreCapabilities,
	) -> BTreeMap<String, aidash_domain::provider::ToolSpec> {
		BTreeMap::new()
	}
}
struct Scope {
	trace: Mutex<Vec<String>>,
	seat: bool,
	skills: bool,
	knowledge: bool,
	private_sources: usize,
	document_error: bool,
	deferred: bool,
	standing: aidash_domain::standing_instructions::StandingInstructions,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		trace: Mutex::new(vec![]),
		seat: false,
		skills: true,
		knowledge: true,
		private_sources: 1,
		document_error: false,
		deferred: false,
		standing: Default::default(),
	}
}
#[fixture]
fn run() -> RunMetadata {
	RunMetadata {
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		home_node: "local/brave-otter-k3m9q2xa".into(),
		agent_id: "agent".into(),
		agent_version: "1".into(),
		phase: RunPhase::Thinking,
		revision: 1,
		ledger_worker_ready: true,
		..crate::test_support::ready_run_metadata(chrono::Utc::now())
	}
}
#[async_trait]
impl Definitions for Scope {
	fn node(&self) -> &str {
		"local"
	}
	async fn definition(&self, _: &RunMetadata, _: &str, _: &str) -> Result<Entry> {
		panic!("headroom reads only the admitted closure")
	}
}
#[async_trait]
impl PromptSources for Scope {
	async fn external_agent_seat(&self, _: &RunMetadata) -> Result<bool> {
		Ok(self.seat)
	}
	async fn standing_instructions(
		&self,
		_run: &RunMetadata,
	) -> Result<aidash_domain::standing_instructions::StandingInstructions> {
		Ok(self.standing.clone())
	}

	async fn snapshot(
		&self,
		_: &RunMetadata,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		self.trace.lock().unwrap().push("snapshot".into());
		let node = "aidash://local";
		let mut root = crate::test_support::agent("agent");
		root.config["exposure"] = json!({"version":"deferred@1"});
		if !self.skills {
			root.config["remove_default"] = json!(["skill_asset_read"]);
		}
		let mut extras = vec![];
		if self.knowledge {
			for n in 0..self.private_sources {
				let id = format!("references-{n}");
				root.config["bindings"].as_array_mut().unwrap().push(
					json!({"kind":"source","target":{"registry_deployment":node,"id":id,"version":"1.0.0"}}),
				);
				extras.push(crate::test_support::entry(&id, "source", json!({"schema_version":1,"source":{"adapter":"private_references","digest":format!("{n:064x}")}})));
			}
		}

		if self.skills {
			root.config["bindings"].as_array_mut().unwrap().push(json!({"kind":"source","target":{"registry_deployment":node,"id":"mounted-skills","version":"1.0.0"}}));
			extras.push(crate::test_support::entry(
				"mounted-skills",
				"source",
				json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
			));
		}
		Ok(crate::test_support::resolve(node, &root, false, extras))
	}
	async fn documents(
		&self,
		_: &RunMetadata,
		sources: &[Entry],
		_: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value> {
		self.trace.lock().unwrap().push("documents".into());
		if self.document_error {
			Err(Error::Internal("private contents unavailable".into()))
		} else {
			Ok(json!(
				sources
					.iter()
					.map(|entry| format!("private instruction from {}", entry.id))
					.collect::<Vec<_>>()
			))
		}
	}
	fn validation(&self) -> DefinitionValidation {
		self.trace.lock().unwrap().push("contracts".into());
		DefinitionValidation::new(Arc::new(Contracts))
	}
}

#[rstest]
#[tokio::test]
async fn deferred_budgets_reserve_headroom_after_definition_and_knowledge_reads(
	scope: Scope,
	run: RunMetadata,
) {
	assert!(request(&scope, &run).await.unwrap() > 0);
	assert_eq!(
		*scope.trace.lock().unwrap(),
		["snapshot", "documents", "contracts"]
	);
}

#[rstest]
#[tokio::test]
async fn disabled_skills_skip_pinned_contents_and_cap_corrections(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.skills = false;
	assert_eq!(message_limit(&scope, &run).await.unwrap(), 16_384);
	assert_eq!(
		*scope.trace.lock().unwrap(),
		["snapshot", "documents", "contracts"]
	);
}

#[rstest]
#[tokio::test]
async fn deferred_runs_do_not_subtract_the_pinned_skill_reserve(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.deferred = true;
	assert!(request(&scope, &run).await.unwrap() > 0);
	assert_eq!(
		*scope.trace.lock().unwrap(),
		["snapshot", "documents", "contracts"]
	);
}

#[rstest]
#[tokio::test]
async fn failed_private_read_precedes_capability_profile_resolution(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.document_error = true;
	match request(&scope, &run).await {
		Err(Error::Internal(message)) => assert_eq!(message, "private contents unavailable"),
		other => panic!("unexpected private read outcome: {other:?}"),
	}
	assert_eq!(*scope.trace.lock().unwrap(), ["snapshot", "documents"]);
}

#[rstest]
#[tokio::test]
async fn remote_media_routes_do_not_read_local_definitions(scope: Scope, mut run: RunMetadata) {
	run.home_node = "remote".into();
	assert_eq!(
		media_routes(&scope, &run).await.unwrap(),
		Vec::<Vec<String>>::new()
	);
	assert_eq!(*scope.trace.lock().unwrap(), Vec::<String>::new());
}

/// Script Runner calls no model, so its Run has no window and no media route.
#[rstest]
#[tokio::test]
async fn a_script_runner_run_is_sized_without_a_model(scope: Scope, mut run: RunMetadata) {
	run.agent_id = "aidash.script-runner".into();
	run.agent_version = "1.0.0".into();
	assert_eq!(message_limit(&scope, &run).await.unwrap(), 16_384);
	assert_eq!(
		media_routes(&scope, &run).await.unwrap(),
		Vec::<Vec<String>>::new()
	);
	assert_eq!(*scope.trace.lock().unwrap(), Vec::<String>::new());
}

/// A seat has no Binding snapshot (ADR 0252), so nothing may ask for one.
#[rstest]
#[tokio::test]
async fn an_external_agent_seat_is_sized_without_a_binding_snapshot(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.seat = true;
	assert_eq!(message_limit(&scope, &run).await.unwrap(), 16_384);
	assert_eq!(
		media_routes(&scope, &run).await.unwrap(),
		Vec::<Vec<String>>::new()
	);
	assert_eq!(*scope.trace.lock().unwrap(), Vec::<String>::new());
}

#[rstest]
#[tokio::test]
async fn multiple_private_sources_share_one_flat_prompt_document_list(
	mut scope: Scope,
	run: RunMetadata,
) {
	scope.skills = false;
	scope.private_sources = 2;
	let snapshot = scope.snapshot(&run).await.unwrap();
	let context = json!({"reference_documents":["private instruction from references-0", "private instruction from references-1"]});
	let expected = scope
		.validation()
		.bound_prompt_headroom(&snapshot, &context)
		.unwrap();
	scope.trace.lock().unwrap().clear();
	assert_eq!(request(&scope, &run).await.unwrap(), expected);
	assert_eq!(
		*scope.trace.lock().unwrap(),
		["snapshot", "documents", "contracts"]
	);
}

/// Pinned Tenant and Node Instructions are part of the system text, so they
/// shrink what is left for corrections by at least their size (#1010).
#[rstest]
#[tokio::test]
async fn pinned_standing_instructions_shrink_the_headroom(mut scope: Scope, run: RunMetadata) {
	scope.skills = false;
	let without = request(&scope, &run).await.unwrap();
	scope.standing = aidash_domain::standing_instructions::StandingInstructions {
		tenant: "t".repeat(4_000),
		node: "n".repeat(4_000),
		duty: String::new(),
	};
	let with = request(&scope, &run).await.unwrap();
	assert!(without > 0);
	assert!(without.saturating_sub(with) >= 8_000, "{without} -> {with}");
}
