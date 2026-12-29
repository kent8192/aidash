//! A step asks about all its Bindings in one transaction, and each answer is the
//! one it would get alone (#2777).
use super::super::Guard;
use super::{BindingDemand, READ};
use crate::{
	apps::execution::{
		repositories::bindings::Providers,
		test_database::{DatabaseFixture, database},
	},
	authorization::{Authorization, catalog},
	database::{fixture::PoolFixture as _, lock_order::GatewayLock, test_root},
	domain::Run,
	egress_tests::{settings, statements::recorded},
	federation::{Federation, Home},
	tenant_roots,
};
use aidash_application::{
	Error, OutsideTx, Result,
	authorization::{
		catalog::{CatalogChange, set_in_with_restriction},
		refusal_note,
	},
	ports::{bindings::BindingResolver as _, execution::Tools},
	registry::{bindings::execution::PinnedResolver, system},
	tenancy::TenancyScope,
};
use aidash_domain::{
	ForbiddenReason, RunState,
	decision::Hook,
	identity::catalog::{CatalogRestriction, RestrictionChange},
	provider::{ModelResponse, ToolCall},
	registry::{
		EntityRef,
		bindings::{QualifiedRef, ResolvedBinding},
		rules::digest,
	},
	run_state::ToolCallState,
	tool::{RefusalCheck, preinstalled::WEB_REQUEST_ID},
};
use rstest::rstest;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc, time::Instant};
use uuid::Uuid;

/// Tools that need a Catalog Approval. Sorting their IDs does not give the order
/// of their locks, whose keys are `<id>@<version>`.
const TOOLS: [&str; 3] = ["send", "send-copy", "send.later"];
const ENDPOINT: &str = "http://127.0.0.1:9";

/// A Run of an Agent that binds [`TOOLS`] and the web request tool beside its
/// default Bindings.
struct Step {
	_database: DatabaseFixture,
	f: Federation,
	scope: TenancyScope,
	run: Run,
}

impl Step {
	async fn new(database: DatabaseFixture) -> Self {
		let context =
			reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
		let connection = crate::database::runtime::connect(&database.url, 8)
			.await
			.unwrap();
		let settings = settings::settings_for(&database.url);
		let mut f = crate::bootstrap::initialize(&context, &settings, connection)
			.await
			.unwrap();
		let mut profile = (*f.store.capabilities.0).clone();
		profile.admission = true;
		f.store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
		f.store.keyless.permit_origin_of(ENDPOINT).unwrap();
		let scope = tenant_roots::tenant_scope(&f.store, "acme").await;
		let tenant = scope.tenant_name().unwrap();
		let deployment = &f.config.deployment;

		let model = json!({
			"provider":"openai_compatible", "model_id":"fixture", "endpoint":ENDPOINT, "streaming":false,
			"context_window":128000, "provider_max_output_tokens":4096, "modalities":["text"], "cost":{},
		});
		let tool = |id: &str| {
			let alias = id.replace(['-', '.'], "_");
			let config = json!({
				"registry_deployment":deployment, "provider":"integration.http@1", "operation":"invoke",
				"default_alias":alias, "tier":"integration", "narrow":{},
				"transport":{"transport":"http", "endpoint":ENDPOINT, "replay":"unsafe"},
			});
			let binding = json!({
				"kind":"tool", "target":{"registry_deployment":deployment, "id":id, "version":"1.0.0"},
				"alias":alias, "narrow":{},
			});
			(("tool", id.to_owned(), config), binding)
		};
		let (tools, mut bindings): (Vec<_>, Vec<_>) = TOOLS.into_iter().map(tool).unzip();
		bindings.push(json!({
			"kind":"tool",
			"target":{"registry_deployment":deployment, "id":WEB_REQUEST_ID, "version":"1.0.0"},
		}));
		let agent = json!({
			"model":{"id":"model", "version":"1.0.0"}, "instructions":"Work",
			"bindings":bindings, "remove_default":[],
		});
		for (kind, id, config) in [("model", "model".to_owned(), model)]
			.into_iter()
			.chain(tools)
			.chain([("agent", "agent".to_owned(), agent)])
		{
			let entry = json!({
				"id":id, "version":"1.0.0", "kind":kind, "name":{"en":id}, "description":{"en":"Fixture"},
				"capabilities":[], "languages":["en"], "schema":{"type":"object"}, "config":config,
			});
			let entry = serde_json::from_value(entry).unwrap();
			tenant_roots::register_entry(&f.registry, tenant, entry).await;
		}
		let agent = tenant_roots::registry_entry(&f.registry, tenant, "agent", "1.0.0").await;

		let thread = f
			.store
			.create_thread(&scope, "alice", "Bindings")
			.await
			.unwrap();
		let task = aidash_domain::NewTask {
			title: "Bindings".into(),
			description: "Use the tools".into(),
			requirements: json!({}),
			goal: None,
			dependencies: vec![],
			parent_id: None,
			task_model: None,
		};
		let task = f
			.store
			.create_task(&scope, thread.id, &task, "alice", None)
			.await
			.unwrap();
		let run = tenant_roots::admitted_run(&f, "acme", &task, &agent).await;
		Self {
			_database: database,
			f,
			scope,
			run,
		}
	}

	/// The Bindings that the resolver asks about.
	fn bindings(&self) -> Vec<&ResolvedBinding> {
		let snapshot = self.run.context.binding_snapshot.as_deref().unwrap();
		snapshot
			.bindings
			.iter()
			.filter(|binding| binding.excluded_reason.is_none())
			.collect()
	}

	fn binding(&self, id: &str) -> &ResolvedBinding {
		self.bindings()
			.into_iter()
			.find(|binding| binding.identity.id == id)
			.unwrap()
	}

	async fn admit(&self, calls_tools: bool) -> Guard {
		test_root(async |outside| self.admit_in(outside, calls_tools).await).await
	}

	/// Admit a step that thinks, or one that calls tools and so keeps its
	/// transaction.
	async fn admit_in(&self, outside: &mut OutsideTx, calls_tools: bool) -> Guard {
		let mut run = self.run.clone();
		if calls_tools {
			run.state = RunState::ToolCall(Box::new(ToolCallState {
				response_epoch: 1,
				included_input_seq: run.observed_input_seq,
				request_window: 1_000_000,
				response: ModelResponse {
					tool_calls: vec![ToolCall {
						id: "call-0".into(),
						name: "file_read".into(),
						arguments: json!({}),
					}],
					..Default::default()
				},
				..Default::default()
			}));
		}
		Guard::begin(outside, &self.f, &run).await.unwrap()
	}

	async fn tools(&self, guard: &Guard) -> Result<Tools> {
		test_root(async |outside| self.tools_in(outside, guard).await).await
	}

	/// The tools of a step, resolved as the worker resolves them.
	async fn tools_in(&self, outside: &mut OutsideTx, guard: &Guard) -> Result<Tools> {
		let resolver = PinnedResolver {
			providers: Arc::new(Providers {
				federation: self.f.clone(),
				home: Home::new(self.f.clone(), self.run.clone()),
				scope: self.scope.clone(),
			}),
			authority: guard.binding_authority(),
			sessions: None,
		};
		resolver.tools(outside, &self.run).await
	}

	async fn available<'a>(
		&self,
		guard: &Guard,
		bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
	) -> Result<Vec<&'a ResolvedBinding>> {
		let authority = guard.binding_authority();
		test_root(async |outside| authority.available(outside, &self.run, bindings).await).await
	}

	/// The aliases of the tools that pass a check of their own.
	async fn usable_alone(&self, guard: &Guard) -> BTreeSet<String> {
		let authority = guard.binding_authority();
		let mut usable = BTreeSet::new();
		for binding in self.bindings() {
			let checked =
				test_root(async |outside| authority.check(outside, &self.run, binding).await).await;
			match checked {
				// Skills, memory and sources are no tools and have no alias.
				Ok(()) => usable.extend(binding.alias.clone()),
				Err(Error::ForbiddenBecause(_)) => {}
				Err(error) => panic!("{}: {error}", binding.identity.id),
			}
		}
		usable
	}

	/// The policy allows everything except reading `tool`.
	async fn deny(&self, tool: &QualifiedRef) {
		let bundle = json!({
			"tenant":"acme", "subjects":{"alice":{"kind":"user"}},
			"policies":[
				{"id":"fixture", "effect":"allow", "subjects":{"any":true}, "actions":["*"], "resources":{"kinds":["*"]}},
				{"id":"denied", "effect":"deny", "subjects":{"any":true}, "actions":[READ],
					"resources":{"kinds":["tool"], "ids":[tool.resource_id()]}},
			],
		});
		tenant_roots::replace_policy(&self.f.store, "acme", bundle).await;
	}

	/// How many times `tool` was denied. Each denial has a row for every subject
	/// of the Run.
	async fn denials(&self, tool: &QualifiedRef) -> i64 {
		sqlx::query_scalar(
			"SELECT COALESCE(max(denials), 0) FROM ( \
			 SELECT count(*) AS denials FROM authorization_decisions \
			 WHERE action = $1 AND resource_id = $2 AND decision->>'allowed' = 'false' \
			 GROUP BY subject) AS each",
		)
		.bind(READ)
		.bind(tool.resource_id())
		.fetch_one(self.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	async fn switch_off(&self, tool: &str) {
		sqlx::query(
			"INSERT INTO tenant_execution_settings \
			 (tenant, lease_recovery_limit, disabled_preinstalled_tools, revision, updated_at, updated_by) \
			 VALUES ('acme', 2, $1, 1, now(), 'fixture')",
		)
		.bind(json!([tool]))
		.execute(self.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}

	/// Change the Catalog Approval of `tool`: give it to `subject` alone, or
	/// withdraw it.
	async fn approve_only(&self, tool: &EntityRef, subject: Option<&str>) {
		let pool = &self.f.store.pool;
		let authorization = Authorization { pool: pool.clone() };
		let node = tenant_roots::default_node(&self.f.store, "acme").await.node;
		let approvals =
			test_root(async |outside| authorization.catalog(outside, "acme", &node).await)
				.await
				.unwrap();
		let expected_revision = approvals
			.iter()
			.find(|approval| approval.entry_id == tool.id && approval.entry_version == tool.version)
			.map_or(0, |approval| approval.revision);
		let restriction = subject.map(|subject| CatalogRestriction {
			subjects: BTreeSet::from([subject.into()]),
			groups: BTreeSet::new(),
		});
		pool.scoped(&self.scope, async |tx| {
			let change = CatalogChange {
				tenant: "acme",
				node: &node,
				reference: tool,
				expected_revision,
				enabled: subject.is_some(),
				restriction: RestrictionChange::Replace(restriction),
				actor: "fixture",
			};
			set_in_with_restriction(&mut crate::bootstrap::catalog_mutation_scope(tx), change)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
	}
}

fn aliases(tools: Tools) -> BTreeSet<String> {
	tools.into_keys().collect()
}

fn locks(statements: &[String], lock: GatewayLock) -> usize {
	statements
		.iter()
		.filter(|statement| lock.appears_in(statement))
		.count()
}

/// Every transaction of a Run proves its policy first.
fn transactions(statements: &[String]) -> usize {
	locks(statements, GatewayLock::Policy(String::new()))
}

fn approval_locks(statements: &[String]) -> usize {
	let approval = GatewayLock::CatalogApproval {
		node: String::new(),
		entry: String::new(),
		version: String::new(),
	};
	locks(statements, approval)
}

/// Statements that lock one definition or several.
fn definition_locks(statements: &[String]) -> usize {
	let definition = GatewayLock::Definition {
		id: String::new(),
		version: String::new(),
	};
	locks(statements, definition)
}

/// Locks with a statement of their own that refuses to wait. An approval refuses
/// it within its lock statement.
fn late_locks(statements: &[String]) -> usize {
	statements
		.iter()
		.filter(|statement| {
			statement.contains("SELECT current_setting('lock_timeout') AS \"value\"")
		})
		.count()
}

#[rstest]
#[tokio::test]
async fn a_step_checks_all_its_bindings_in_one_transaction(#[future] database: DatabaseFixture) {
	// Arrange
	let step = Step::new(database.await).await;
	let (guard, start) = recorded(step.admit(false)).await;
	let bindings = step.bindings();
	let required = |ids: &[&str]| -> Vec<_> {
		ids.iter()
			.map(|id| (step.binding(id), BindingDemand::Required))
			.collect()
	};

	// Act
	let started = Instant::now();
	let (tools, together) = recorded(step.tools(&guard)).await;
	let took = started.elapsed();
	let (alone, each) = recorded(step.usable_alone(&guard)).await;

	println!(
		"BINDING_CHECKS bindings={} together={}/{} in {took:?} each={}/{} in {:?} step_start={}/{}",
		bindings.len(),
		transactions(&together),
		together.len(),
		transactions(&each),
		each.len(),
		started.elapsed() - took,
		transactions(&start),
		start.len()
	);

	// Assert
	let tools = aliases(tools.unwrap());
	assert_eq!(tools, alone);
	assert!(tools.contains("send_copy") && tools.contains("web_request"));
	assert_eq!(transactions(&together), 1, "{together:#?}");
	assert_eq!(transactions(&each), bindings.len());
	assert_eq!(definition_locks(&together), 1, "{together:#?}");
	assert_eq!(approval_locks(&together), TOOLS.len(), "{together:#?}");
	// The Run already holds its Thread, which ADR 0256 orders after the Catalog
	// and the Registry, so the step takes each of the two without waiting.
	assert_eq!(late_locks(&together), 2, "{together:#?}");

	// The checks above put every allowed read on record, so these write none.
	let builtin: Vec<_> = bindings
		.iter()
		.filter(|binding| !TOOLS.contains(&binding.identity.id.as_str()))
		.map(|binding| (*binding, BindingDemand::Required))
		.collect();
	assert!(builtin.len() > 10, "{}", builtin.len());
	let (few, few_statements) = recorded(step.available(&guard, builtin[..2].to_vec())).await;
	let (many, many_statements) = recorded(step.available(&guard, builtin.clone())).await;
	assert_eq!(few.unwrap().len(), 2);
	assert_eq!(many.unwrap().len(), builtin.len());
	assert_eq!(
		few_statements.len(),
		many_statements.len(),
		"{many_statements:#?}"
	);
	let (one, one_statements) = recorded(step.available(&guard, required(&TOOLS[..1]))).await;
	let (all, all_statements) = recorded(step.available(&guard, required(&TOOLS))).await;
	assert_eq!((one.unwrap().len(), all.unwrap().len()), (1, TOOLS.len()));
	assert_eq!(
		all_statements.len() - one_statements.len(),
		TOOLS.len() - 1,
		"an approval costs only its lock: {all_statements:#?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_refused_optional_tool_takes_only_itself_out_of_the_step(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let denied = &step.binding(WEB_REQUEST_ID).identity;
	step.deny(denied).await;
	step.switch_off("aidash.memory_edit").await;
	let before = step.denials(denied).await;

	// Act
	let (tools, note) = refusal_note::scoped(step.tools(&guard)).await;

	// Assert
	let tools = aliases(tools.unwrap());
	assert!(!tools.contains("web_request"), "{tools:?}");
	assert!(!tools.contains("memory_amend"), "{tools:?}");
	assert!(tools.contains("memory_read") && tools.contains("send"));
	assert_eq!(note, None, "a later refusal must not take over this reason");
	assert_eq!(step.denials(denied).await, before + 1);
	assert_eq!(tools, step.usable_alone(&guard).await);
}

/// A step that calls tools checks them in the transaction it keeps for its calls.
#[rstest]
#[tokio::test]
async fn a_refusal_leaves_the_transaction_of_a_step_that_calls_tools_usable(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let step = Step::new(database.await).await;
	step.switch_off("aidash.memory_edit").await;
	let send = step.binding("send");

	// The guard holds its transaction, so all of the step runs on one root.
	test_root(async |outside| {
		let guard = step.admit_in(outside, true).await;

		// Act
		let (tools, statements) = recorded(step.tools_in(outside, &guard)).await;

		// Assert
		let tools = aliases(tools.unwrap());
		assert!(!tools.contains("memory_amend"), "{tools:?}");
		assert!(tools.contains("memory_read") && tools.contains("send"));
		assert_eq!(transactions(&statements), 0, "{statements:#?}");
		assert!(guard.transaction_active().await);
		let again = guard
			.binding_authority()
			.available(outside, &step.run, vec![(send, BindingDemand::Required)])
			.await;
		assert_eq!(again.unwrap(), [send]);
		guard.finish(Ok(())).await.unwrap();
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn a_required_tool_that_is_refused_fails_the_step(#[future] database: DatabaseFixture) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let send = step.binding("send");
	let failure = async || {
		let (tools, note) = refusal_note::scoped(step.tools(&guard)).await;
		(tools.map(aliases), note.map(|note| note.check))
	};

	// Act and assert: the policy, then the Catalog.
	let before = step.denials(&send.identity).await;
	step.deny(&send.identity).await;
	let (refused, check) = failure().await;
	assert!(
		matches!(
			refused,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		),
		"{refused:?}"
	);
	assert_eq!(check, Some(RefusalCheck::Policy));
	assert_eq!(step.denials(&send.identity).await, before + 1);

	step.deny(&step.binding(WEB_REQUEST_ID).identity).await;
	step.approve_only(&send.identity.local(), None).await;
	let (refused, check) = failure().await;
	assert!(
		matches!(
			refused,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		),
		"{refused:?}"
	);
	assert_eq!(check, Some(RefusalCheck::Catalog));
}

#[rstest]
#[tokio::test]
async fn an_approval_admits_only_the_subjects_it_names(#[future] database: DatabaseFixture) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let web_request = step.binding(WEB_REQUEST_ID).identity.local();
	let send = step.binding("send").identity.local();
	let node = tenant_roots::default_node(&step.f.store, "acme").await;
	let agent = crate::domain::qualified_agent(&node, "agent", "1.0.0");

	// Act and assert: this holds for a tool that needs no approval as well.
	step.approve_only(&web_request, Some("bob")).await;
	step.approve_only(&send, Some(&agent)).await;
	let tools = aliases(step.tools(&guard).await.unwrap());
	assert!(!tools.contains("web_request"), "{tools:?}");
	assert!(tools.contains("send"), "{tools:?}");
	assert_eq!(tools, step.usable_alone(&guard).await);

	step.approve_only(&send, Some("bob")).await;
	let refused = step.tools(&guard).await.map(aliases);
	assert!(
		matches!(
			refused,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		),
		"{refused:?}"
	);
	assert!(!step.usable_alone(&guard).await.contains("send"));
}

#[rstest]
#[tokio::test]
async fn a_binding_that_is_not_the_admitted_one_is_not_available(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let send = step.binding("send");
	let mut changed = send.clone();
	let description = &mut changed.definition.description;
	description.insert("en".into(), "Not what is registered".into());
	changed.digest = digest(&serde_json::to_value(&changed.definition).unwrap());
	let mut elsewhere = send.clone();
	elsewhere.identity.registry_deployment = "aidash://elsewhere".into();
	let mut other_run = step.run.clone();
	other_run.id = Uuid::new_v4();
	let wrong_scope = |answer: Result<Vec<&ResolvedBinding>>| {
		matches!(
			answer,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		)
	};

	// Act and assert: no demand accepts another definition.
	for demand in [BindingDemand::Required, BindingDemand::Optional] {
		let answer = step.available(&guard, vec![(&changed, demand)]).await;
		assert!(
			matches!(&answer, Err(Error::Conflict(text)) if text == "admitted definition changed: send@1.0.0"),
			"{demand:?}: {answer:?}"
		);
	}
	// A definition of another Node is not this Node's to allow.
	let required = vec![(&elsewhere, BindingDemand::Required)];
	assert!(wrong_scope(step.available(&guard, required).await));
	let optional = vec![
		(&elsewhere, BindingDemand::Optional),
		(send, BindingDemand::Required),
	];
	assert_eq!(step.available(&guard, optional).await.unwrap(), [send]);
	// Nor does this authority answer for another Run.
	let authority = guard.binding_authority();
	let bindings = vec![(send, BindingDemand::Optional)];
	let answer =
		test_root(async |outside| authority.available(outside, &other_run, bindings).await).await;
	assert!(wrong_scope(answer));
}

#[rstest]
#[tokio::test]
async fn a_decider_is_read_as_metadata_without_its_approval(#[future] database: DatabaseFixture) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let send = step.binding("send");
	let mut decider = send.clone();
	decider.definition = system::approval_decider().unwrap();
	decider.definition.config["hook"] = json!(Hook::ContextSelection);
	decider.identity.id = decider.definition.id.clone();
	decider.identity.version = decider.definition.version.clone();
	decider.digest = digest(&serde_json::to_value(&decider.definition).unwrap());
	decider.alias = None;
	let metadata_alone = async |binding: &ResolvedBinding| {
		let reference = binding.identity.local();
		test_root(async |outside| {
			let mut phase = guard.authority.phase(outside).await?;
			let result = catalog::metadata(&mut phase, &reference).await;
			phase.finish(result).await.map_err(Error::from)
		})
		.await
		.unwrap_err()
		.to_string()
	};

	// Act and assert: the Registry stores no Decider any more, so a Run that
	// still pins one stops, as it does when it reads this definition alone.
	let bindings = vec![
		(send, BindingDemand::Required),
		(&decider, BindingDemand::Metadata),
	];
	let (answer, statements) = recorded(step.available(&guard, bindings)).await;
	assert_eq!(
		answer.unwrap_err().to_string(),
		metadata_alone(&decider).await
	);
	assert_eq!(transactions(&statements), 1, "{statements:#?}");
	assert_eq!(definition_locks(&statements), 1, "{statements:#?}");
	assert_eq!(approval_locks(&statements), 1, "only `send` needs one");

	// Metadata is no way around the approval of a tool.
	let bindings = vec![(send, BindingDemand::Metadata)];
	let (answer, statements) = recorded(step.available(&guard, bindings)).await;
	assert_eq!(answer.unwrap_err().to_string(), metadata_alone(send).await);
	assert_eq!(approval_locks(&statements), 0, "{statements:#?}");
}

#[rstest]
#[tokio::test]
async fn a_batch_answers_only_while_its_locks_are_held(#[future] database: DatabaseFixture) {
	// Arrange
	let step = Step::new(database.await).await;
	let guard = step.admit(false).await;
	let send = step.binding("send").identity.local();

	// Act
	let (held, released) = test_root(async |outside| -> crate::Result<_> {
		let mut phase = guard.authority.phase(outside).await?;
		phase.tx.savepoint("batch").await?;
		let mut batch = crate::bootstrap::catalog_scope(&mut phase)
			.for_batch(READ, std::slice::from_ref(&send), &[])
			.await?;
		let (entry, held) = recorded(aidash_application::authorization::catalog::entry(
			&mut batch, &send, READ,
		))
		.await;
		entry?;
		batch.0.tx.rollback_to_savepoint("batch").await?;
		let (entry, released) = recorded(aidash_application::authorization::catalog::entry(
			&mut batch, &send, READ,
		))
		.await;
		entry?;
		phase.finish(Ok((held, released))).await
	})
	.await
	.unwrap();

	// Assert
	assert_eq!(approval_locks(&held), 0, "{held:#?}");
	assert_eq!(approval_locks(&released), 1, "{released:#?}");
}
