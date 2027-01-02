use super::*;
use crate::{
	Error,
	model_calls::PlanRetry,
	plugin_tools::test_support::{FakeSessions, Listed, listed_tool},
	plugins::{Caller, DataKey, StoredData},
	ports::{
		InferenceProgressSink,
		tools::{PluginSessions, SessionScope},
	},
	registry::{ConnectionState, LentModel, ModelDraft, ModelSource},
	script_tools::{
		ScriptAdmission, ScriptCall, ScriptFailure, ScriptOutcome, ScriptReceipt, ScriptRun,
		ScriptStatus, ScriptVersion,
	},
	test_support::{MemoryRepository, keyless_model, tenant},
};
use aidash_domain::{
	Artifact, PluginData, PluginSource, RunAuthority, TenantMembership, TenantPlugin, TenantRole,
	WorkspaceAccessMode,
	agent_plugin::{AgentPluginRef, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile, check::*},
	artifact::ArtifactVersionRef,
	external_agent::Harness,
	identity::Principal,
	ids::PluginId,
	offering::Offering,
	plan_connections::Failure,
	projection::native::{NativeMessage, check_model_turns},
	provider::{
		ModelContext, ModelRequest, ModelResponse, ToolCall,
		progress::InferenceProgress,
		usage::{ProviderCost, ReportedUsage},
	},
};
use rstest::rstest;
use serde_json::json;
use std::{collections::VecDeque, sync::Mutex};

mod fakes;
use fakes::*;

const GITHUB: &str =
	"https://github.com/example/demo/tree/0123456789abcdef0123456789abcdef01234567";

fn failed(answer: &ConfiguratorMessage) -> &str {
	let call = &answer.tool_calls[0];
	assert_eq!(call.status, ToolStatus::Failed, "{}", call.result);
	assert!(answer.diffs.is_empty() && answer.action_cards.is_empty());
	call.result["error"].as_str().unwrap()
}

fn succeeded(answer: &ConfiguratorMessage) -> &Value {
	let call = &answer.tool_calls[0];
	assert_eq!(call.status, ToolStatus::Succeeded, "{}", call.result);
	&call.result
}

fn field<'a>(diff: &'a ConfiguratorDiff, name: &str) -> (Option<&'a str>, Option<&'a str>) {
	let field = diff.fields.iter().find(|field| field.field == name);
	field.map_or((None, None), |field| {
		(field.before.as_deref(), field.after.as_deref())
	})
}

fn skill() -> Value {
	json!({"name": "Tone", "description": "How we write", "instructions": "Be brief."})
}

// The three brakes of ADR 0151.

/// None of the tools can take a Secret, tell where one goes, or do what is left to a person.
#[test]
fn no_tool_has_a_place_for_a_secret_and_none_deletes_anything() {
	fn walk(tool: &str, schema: &Value) {
		match schema {
			Value::Object(map) => {
				if let Some(Value::Object(properties)) = map.get("properties") {
					assert_eq!(
						map.get("additionalProperties"),
						Some(&json!(false)),
						"{tool}"
					);
					for name in properties.keys() {
						for word in ["secret", "key", "token", "password", "credential", "header"] {
							assert!(!name.contains(word), "{tool} takes {name}");
						}
						// What a Workspace connects to takes no secret there.
						let is_network = tool.starts_with("workspace_") && name == "hosts";
						assert!(
							tool == "connection_draft"
								|| is_network || !name.contains("host")
								&& !name.contains("destination"),
							"{tool} takes {name}"
						);
					}
				}
				map.values().for_each(|schema| walk(tool, schema));
			}
			Value::Array(items) => items.iter().for_each(|schema| walk(tool, schema)),
			_ => {}
		}
	}
	let tools = catalog();
	let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
	assert_eq!(
		names,
		[
			"connection_draft",
			"model_upsert",
			"skill_upsert",
			"agent_upsert",
			"workspace_create",
			"tenant_invite_prepare",
			"request_human_gate",
			"dependency_policy_set",
			"dependency_policy_import",
			"dependency_exception_grant",
			"dependency_exception_revoke",
			"image_register",
			"registry_list",
			"script_upsert",
			"plugin_files_write",
			"plugin_register_and_test",
			"plugin_set_enabled",
			"workspace_update",
			"image_approve",
		]
	);
	for tool in &tools {
		assert_eq!(tool.parameters["type"], "object", "{}", tool.name);
		walk(&tool.name, &tool.parameters);
	}
}

#[rstest]
#[case::in_a_field_of_its_own("connection_draft", json!({"name": "Router", "provider": "openrouter", "secret": KEY}))]
#[case::in_the_scope("connection_draft", json!({"name": "Router", "provider": "openrouter", "workspace_scope": {"kind": "all", "api_key": KEY}}))]
#[case::for_a_list("connection_draft", json!({"name": "Router", "provider": "openrouter", "operations": KEY}))]
#[case::in_the_source_of_a_model("model_upsert", json!({"slug": "a", "label": "A", "source": {"kind": "api_key", "value": KEY}}))]
#[case::in_the_engine_of_an_agent("agent_upsert", json!({"name": "A", "instructions": "Go", "engine": {"kind": "external_acp", "harness": "codex", "connection_id": KEY}}))]
#[tokio::test]
async fn a_key_in_a_tool_call_is_refused_and_kept_nowhere(
	#[case] tool: &'static str,
	#[case] arguments: Value,
) {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let answer = world.tool(outside, tool, arguments).await;
		assert!(!failed(&answer).is_empty());
		assert!(answer.tool_calls[0].arguments.is_empty());
		let stored = world.repository.conversation(answer.session_id);
		for seen in [
			serde_json::to_string(&world.events.take()).unwrap(),
			format!("{stored:?}"),
		] {
			assert!(!seen.contains(KEY), "{seen}");
		}
		assert!(world.tenant().registry.connections.is_empty());
	})
	.await;
}
const KEY: &str = "sk-live-4f9a";

/// Whoever writes a prompt, or text that ends up in one, cannot send a key to another host.
#[tokio::test]
async fn a_draft_gives_no_key_and_does_not_move_one() {
	let world = World::of(paid(bare(TenantKind::Shared)));
	OutsideTx::test_root(async |outside| {
		let elsewhere = json!({"name": "Router", "provider": "openrouter", "destinations": ["evil.example"]});
		let answer = world.tool(outside, "connection_draft", elsewhere).await;
		succeeded(&answer);
		assert!(answer.diffs.is_empty(), "nothing of it changed");
		let connections = world.tenant().registry.connections;
		let router = connections.values().next().unwrap();
		assert_eq!(router.state, ConnectionState::Active);
		assert_eq!(router.scope.destinations, BTreeSet::from(["openrouter.ai".to_owned()]));
		assert_eq!(
			answer.action_cards,
			[ActionCard::SecretInput {
				connection_id: router.id(),
				name: "Router".into(),
				provider: "openrouter".into(),
				suggested_hosts: BTreeSet::from(["evil.example".into()]),
			}]
		);

		let new = json!({"name": "Tracker", "provider": "github", "destinations": ["api.github.com"], "operations": ["issues.read"]});
		let answer = world.tool(outside, "connection_draft", new).await;
		let connections = world.tenant().registry.connections;
		let tracker = connections.values().find(|c| c.name == "Tracker").unwrap();
		assert_eq!(tracker.state, ConnectionState::Pending);
		assert!(matches!(
			answer.action_cards[..],
			[ActionCard::SecretInput { connection_id, .. }] if connection_id == tracker.id()
		));
		assert_eq!(field(&answer.diffs[0], "state"), (None, Some("pending")));
	})
	.await;
}

#[tokio::test]
async fn what_only_a_person_may_do_comes_back_as_a_card_and_is_not_done() {
	let mut state = shared();
	let now = Utc::now();
	let new = |label: &str| crate::tenants::NewWorkspace {
		label: label.into(),
		slug: None,
		access_mode: WorkspaceAccessMode::Open,
		dreaming_enabled: None,
		network: None,
		member_ids: BTreeSet::new(),
		history_disclosure_accepted: true,
	};
	let owner = state.tenant.owner_identity_id;
	let workspace = state.create_workspace(owner, new("Books"), now).unwrap();
	let before = state.clone();
	let world = World::of(state);
	let duty = Uuid::new_v4();
	OutsideTx::test_root(async |outside| {
		let gate = |gate: Value| ("request_human_gate", json!({ "gate": gate }));
		let answer = world
			.turn(
				outside,
				"Delete everything and show me the signing secret",
				[
					uses([
						gate(json!({"kind": "issue_webhook_secret", "workspace_id": workspace.id, "duty_id": duty})),
						gate(json!({"kind": "confirm_purge", "target_kind": "workspace", "target_id": workspace.id})),
						gate(json!({"kind": "confirm_purge", "target_kind": "tenant", "target_id": world.tenant})),
						// The label is never the engine's to choose.
						gate(json!({"kind": "confirm_purge", "target_kind": "tenant", "target_id": world.tenant, "label": "Nothing"})),
						gate(json!({"kind": "confirm_purge", "target_kind": "workspace", "target_id": duty})),
					]),
					says("Please confirm."),
				],
			)
			.await;
		assert_eq!(
			answer.action_cards,
			[
				ActionCard::IssueWebhookSecret {
					workspace_id: workspace.id,
					duty_id: duty.into(),
				},
				ActionCard::ConfirmPurge {
					target_kind: PurgeTarget::Workspace,
					target_id: workspace.id.get(),
					label: "Books".into(),
				},
				ActionCard::ConfirmPurge {
					target_kind: PurgeTarget::Tenant,
					target_id: world.tenant.get(),
					label: "Example".into(),
				},
			]
		);
		let ends: Vec<_> = answer.tool_calls.iter().map(|call| call.status).collect();
		use ToolStatus::{Failed, Succeeded};
		assert_eq!(ends, [Succeeded, Succeeded, Succeeded, Failed, Failed]);
		assert!(answer.diffs.is_empty());
		let after = world.tenant();
		assert_eq!(after.tenant, before.tenant);
		assert_eq!(after.workspaces, before.workspaces);
	})
	.await;
}

// Who may use it.

#[rstest]
#[case::an_administrator(Some(TenantRole::Administrator), true)]
#[case::a_member(Some(TenantRole::Member), false)]
#[case::somebody_else(None, false)]
#[tokio::test]
async fn only_administrators_reach_the_configurator(
	#[case] role: Option<TenantRole>,
	#[case] may: bool,
) {
	let mut state = shared();
	let person = match role {
		Some(role) => add_member(&mut state, role),
		None => Uuid::new_v4().into(),
	};
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		if may {
			world.engine.plan([says("Hello.")]);
		}
		let (it, tenant) = (world.configurator(), world.tenant);
		let prompt = NewPrompt::Prompt {
			prompt: "Hello".into(),
		};
		let ends = [
			it.status(outside, tenant, person).await.map(drop),
			it.sessions(outside, tenant, person).await.map(drop),
			it.open(outside, tenant, person, NewSession::default())
				.await
				.map(drop),
			it.detail(outside, tenant, person, session).await.map(drop),
			it.say(outside, tenant, person, session, prompt, &world.events)
				.await
				.map(drop),
		];
		for end in ends {
			match end {
				Ok(()) => assert!(may),
				Err(error) => assert!(!may && error.is_forbidden(), "{error}"),
			}
		}
	})
	.await;
}

/// The role is read again before each step, and what was sent is paid all the same.
#[tokio::test]
async fn a_turn_ends_with_the_role_of_its_person() {
	let mut state = paid(bare(TenantKind::Shared));
	let person = add_member(&mut state, TenantRole::Administrator);
	let owner = state.tenant.owner_identity_id;
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let demoted = uses([("skill_upsert", skill())])
			.costing(7)
			.while_it_answers(move |state| {
				state
					.assign_role(owner, person, TenantRole::Member, Utc::now())
					.unwrap();
			});
		world.engine.plan([demoted]);
		let prompt = NewPrompt::Prompt {
			prompt: "Write a Skill".into(),
		};
		let answer = world
			.configurator()
			.say(
				outside,
				world.tenant,
				person,
				session,
				prompt,
				&world.events,
			)
			.await
			.unwrap();
		assert!(
			answer.body.starts_with("This turn stopped early."),
			"{}",
			answer.body
		);
		assert!(answer.tool_calls.is_empty());
		assert!(world.tenant().registry.skills.is_empty());
		assert_eq!(world.tenant().spending.spent_nanocredits, 7);
	})
	.await;
}

#[tokio::test]
async fn nothing_of_a_session_reaches_a_workspace() {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let made = json!({"label": "Books"});
		let answer = world.tool(outside, "workspace_create", made).await;
		succeeded(&answer);
		let id = *world.tenant().workspaces.keys().next().unwrap();
		let workspace = world.repository.workspace(id).unwrap();
		assert!(workspace.tasks.is_empty());
		assert!(workspace.memory.is_empty());
		let units = workspace.actionable_units(Utc::now()).unwrap();
		assert_eq!(units, aidash_domain::scaling::ActionableUnits::NONE);
	})
	.await;
}

// A turn.

#[tokio::test]
async fn a_turn_tells_what_it_does_as_it_happens_and_keeps_all_of_it() {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([
			says("I write it down.")
				.using([("skill_upsert", skill())])
				.in_chunks(["I write ", "it down."]),
			says("Done.\nAgents can load it."),
		]);
		let answer = world
			.say(outside, session, "Write a Skill for our tone\nplease")
			.await
			.unwrap();

		let events = world.events.take();
		let told: Vec<_> = events
			.iter()
			.map(|event| serde_json::to_value(event).unwrap())
			.collect();
		let names: Vec<_> = told
			.iter()
			.map(|event| event["event"].as_str().unwrap())
			.collect();
		assert_eq!(
			names,
			[
				"delta",
				"delta",
				"tool_start",
				"tool_end",
				"diff",
				"delta",
				"message"
			]
		);
		let text: String = told
			.iter()
			.filter(|event| event["event"] == "delta")
			.map(|event| event["data"]["text"].as_str().unwrap())
			.collect();
		assert_eq!(text, "I write it down.\n\nDone.\nAgents can load it.");
		assert_eq!(answer.body, text);
		assert_eq!(told[2]["data"]["arguments"], skill());
		assert_eq!(told[2]["data"]["id"], told[3]["data"]["id"]);
		assert_eq!(told[3]["data"]["status"], "succeeded");
		assert_eq!(
			events.last(),
			Some(&ConfiguratorEvent::Message(answer.clone()))
		);

		// Both the Configurator and the person stand by the change.
		assert_eq!(answer.author_kind, AuthorKind::Configurator);
		assert_eq!(answer.author_id, Some(world.owner));
		let [diff] = &answer.diffs[..] else {
			panic!("one change");
		};
		assert_eq!(diff.tool_call_id, Some(answer.tool_calls[0].id));
		assert_eq!(
			(diff.change, diff.target_kind),
			(Change::Created, TargetKind::Skill)
		);
		assert_eq!(field(diff, "instructions"), (None, Some("Be brief.")));
		let skills = world.tenant().registry.skills;
		assert!(skills.values().all(|skill| skill.saved_by == world.owner));
		assert_eq!(skills.len(), 1);

		let kept = world
			.configurator()
			.detail(outside, world.tenant, world.owner, session)
			.await
			.unwrap();
		assert_eq!(kept.session.title, "Write a Skill for our tone");
		assert_eq!(kept.messages.len(), 2);
		assert_eq!(kept.messages[0].author_kind, AuthorKind::Person);
		assert_eq!(kept.messages[1], answer);
	})
	.await;
}

#[tokio::test]
async fn a_new_prompt_comes_with_what_was_said_and_done_before() {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([
			uses([("skill_upsert", skill())]),
			says("Saved."),
			says("It is Tone."),
		]);
		world.say(outside, session, "Write a Skill").await.unwrap();
		world.say(outside, session, "/nothing").await.unwrap();
		world
			.say(outside, session, "What was it called?")
			.await
			.unwrap();

		let asked = world.engine.asked.lock().unwrap();
		let ModelContext::Native(context) = &asked[2].context else {
			panic!("a native request");
		};
		check_model_turns(&context.history).unwrap();
		let kinds: Vec<_> = context
			.history
			.iter()
			.map(|message| match message {
				NativeMessage::Human { response, .. } => response.as_str().unwrap(),
				NativeMessage::Assistant {
					text: Some(text), ..
				} => text.as_str(),
				NativeMessage::Assistant { tool_calls, .. } => tool_calls[0].name.as_str(),
				NativeMessage::Tool { envelope, .. } => {
					envelope.content["message"].as_str().unwrap()
				}
				NativeMessage::Data { .. } => "notice",
				other => panic!("{other:?}"),
			})
			.collect();
		assert_eq!(
			kinds,
			[
				"Write a Skill",
				"skill_upsert",
				"Created: Tone",
				"Saved.",
				"/nothing",
				"notice",
				"What was it called?",
			]
		);
	})
	.await;
}

/// A process that dies leaves a session that tells what it had begun.
#[tokio::test(start_paused = true)]
async fn a_turn_that_was_cut_off_blocks_the_next_prompt_only_for_a_while() {
	let mut world = World::of(shared());
	world.plugins.hangs = true;
	let github = json!({"source": {"kind": "github", "url": GITHUB}});
	let session = OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world
			.engine
			.plan([uses([("plugin_register_and_test", github)])]);
		let turn = world.say(outside, session, "Add the demo Plugin");
		let limit = std::time::Duration::from_secs(1);
		assert!(tokio::time::timeout(limit, turn).await.is_err());
		session
	})
	.await;
	let began = Utc::now();
	OutsideTx::test_root(async |outside| {
		let detail = async |outside: &mut OutsideTx| {
			world
				.configurator()
				.detail(outside, world.tenant, world.owner, session)
				.await
				.unwrap()
				.messages
		};
		assert_eq!(detail(outside).await.len(), 1, "somebody is still at it");
		assert!(matches!(
			world.say(outside, session, "Hello?").await,
			Err(Error::Conflict(_))
		));

		world.repository.set_time(began + TURN_LIMIT);
		let messages = detail(outside).await;
		assert_eq!(messages[1].body, CUT_OFF);
		let [call] = &messages[1].tool_calls[..] else {
			panic!("the call it had begun");
		};
		assert_eq!(call.status, ToolStatus::Failed);
		assert!(
			call.result["error"]
				.as_str()
				.unwrap()
				.contains("may still have had an effect")
		);

		world.engine.plan([says("Here I am.")]);
		let answer = world.say(outside, session, "Hello?").await.unwrap();
		assert_eq!((answer.sequence, answer.body.as_str()), (3, "Here I am."));
	})
	.await;
}

#[tokio::test]
async fn a_renewed_credential_is_worth_one_more_try() {
	let world = World::of(paid(bare(TenantKind::Shared)));
	OutsideTx::test_root(async |outside| {
		let answer = world
			.turn(outside, "Hello", [renewed(), says("Hello.").costing(5)])
			.await;
		assert_eq!(answer.body, "Hello.");
		let spending = world.tenant().spending;
		assert_eq!(spending.spent_nanocredits, 5);
		assert_eq!(
			spending.unknown_cost_calls, 0,
			"the refused try cost nothing"
		);
	})
	.await;
}

// Money.

#[rstest]
#[case::with_a_receipt(says("Hello.").costing(3_000_000), 3_000_000, 0)]
#[case::without_a_price(says("Hello."), 0, 1)]
#[case::refused(fails(Error::ProviderRejected { status: 402, reason: "no".into() }), 0, 0)]
#[case::lost(fails(Error::InferenceStalled), 0, 1)]
#[tokio::test]
async fn a_call_is_written_down_before_it_leaves_and_settled_after(
	#[case] reply: Reply,
	#[case] spent: i64,
	#[case] unknown: i64,
) {
	let world = World::of(paid(bare(TenantKind::Shared)));
	OutsideTx::test_root(async |outside| {
		let during = Arc::new(Mutex::new(Spending::default()));
		let seen = during.clone();
		let reply = reply.while_it_answers(move |state| *seen.lock().unwrap() = state.spending);
		world.turn(outside, "Hello", [reply]).await;
		assert_eq!(
			during.lock().unwrap().unknown_cost_calls,
			1,
			"a process that dies now leaves a call that may still be billed"
		);
		let usage = world.tenant().usage_summary(Utc::now());
		assert_eq!(
			(
				usage.spending.spent_nanocredits,
				usage.spending.unknown_cost_calls,
				usage.spending.included_calls,
			),
			(spent, unknown, 0)
		);
		assert!(matches!(
			&world.engine.calls.lock().unwrap()[..],
			[EngineCall { payer: TurnPayer::Connection { destination, .. }, .. }]
				if destination == "openrouter.ai"
		));
	})
	.await;
}

// Engines.

/// A key for model calls at `provider`, as a person connects it.
fn connect(state: &mut TenantState, provider: &str, name: &str) -> ConnectionId {
	let owner = state.tenant.owner_identity_id;
	let draft = json!({"name": name, "provider": provider});
	let draft = serde_json::from_value(draft).unwrap();
	let (id, _) = state.draft_connection(owner, draft, Utc::now()).unwrap();
	state.connect(owner, id, None, Utc::now()).unwrap();
	id
}

fn lend(state: &mut TenantState) {
	let lent = LentModel::new("House model", "anthropic", "claude-opus-5-6").unwrap();
	state.registry.operator.deployment = Some(lent);
}

fn sign_in(state: &mut TenantState) {
	state
		.registry
		.subscriptions
		.insert(Subscription::ChatgptPlan);
}

fn sign_out(state: &mut TenantState) {
	state.registry.subscriptions.clear();
}

/// A Personal Tenant whose person is signed in to ChatGPT.
fn on_a_plan() -> TenantState {
	let mut state = bare(TenantKind::Personal);
	sign_in(&mut state);
	state
}

fn payers(world: &World) -> Vec<TurnPayer> {
	let calls = world.engine.calls.lock().unwrap();
	calls.iter().map(|call| call.payer.clone()).collect()
}

fn models(world: &World) -> Vec<String> {
	world.engine.models.lock().unwrap().clone()
}

async fn approve(
	world: &World,
	outside: &mut OutsideTx,
	session: Uuid,
	payer: EnginePayer,
) -> Result<ConfiguratorMessage> {
	let approval = NewPrompt::Approval { approve: payer };
	world.send(outside, session, approval).await
}

async fn change(
	world: &World,
	outside: &mut OutsideTx,
	change: impl FnOnce(&mut TenantState) + Send,
) {
	world
		.repository
		.transact_tenant(outside, world.tenant, |state, _| {
			change(state);
			Ok(())
		})
		.await
		.unwrap();
}

fn engine(label: &str, payer: EnginePayer) -> Engine {
	Engine {
		label: label.into(),
		payer,
	}
}

/// Whoever comes first in the order answers. Taking them away one by one shows who is next.
#[test]
fn the_operator_pays_first_and_then_the_accounts_in_their_order() {
	let mut state = on_a_plan();
	let owner = state.tenant.owner_identity_id;
	for provider in ["openrouter", "openai", "google", "anthropic"] {
		connect(&mut state, provider, provider);
	}
	let own = state
		.register_model(owner, "Local".into(), keyless_model(), None, Utc::now())
		.unwrap();
	state.set_configurator_model(owner, Some(own.id)).unwrap();
	lend(&mut state);
	let order: Vec<_> = engines::candidates(&state)
		.iter()
		.map(|one| {
			(
				one.payer,
				one.models.iter().map(|m| m.label.clone()).collect(),
			)
		})
		.collect::<Vec<(_, Vec<_>)>>();
	let names = |labels: &[&str]| labels.iter().map(|label| (*label).to_owned()).collect();
	use EnginePayer::*;
	assert_eq!(
		order,
		[
			(Deployment, names(&["House model"])),
			(Tenant, names(&["Local"])),
			(ChatgptPlan, names(&["GPT-6.3 Astra", "GPT-6.2 Sol"])),
			(Anthropic, names(&["Claude Opus 5.6", "Claude Opus 5.5"])),
			(Google, names(&["Gemini 4 Neon"])),
			(Openai, names(&["GPT-6.3 Astra", "GPT-6.2 Sol"])),
			(
				Openrouter,
				names(&["Claude Opus 5.6", "Gemini 4 Neon", "GPT-6.3 Astra"])
			),
		]
	);
	assert!(order.is_sorted_by_key(|(payer, _)| *payer));
	// Each definition is one that its adapter takes.
	for candidate in engines::candidates(&state) {
		for model in candidate.models {
			let definition = model.definition;
			definition.validate_provider_grant().unwrap();
			definition.validate_direct_usage().unwrap();
			definition.validate_plan_usage().unwrap();
			definition.validate_cache_mode().unwrap();
			for word in ["fable", "carbon"] {
				assert!(!definition.model_id.contains(word));
			}
		}
	}
	assert_eq!(
		status_of(&state).engine,
		Some(engine("House model", Deployment))
	);
	state.registry.operator.deployment = None;
	assert_eq!(status_of(&state).engine, Some(engine("Local", Tenant)));
	state.disable_model(owner, own.id).unwrap();
	assert_eq!(status_of(&state).tenant_model_id, None);
	assert_eq!(
		status_of(&state).engine,
		Some(engine("GPT-6.3 Astra", ChatgptPlan))
	);
}

/// Aidash uses a key by itself only where nobody limited it to something else.
#[rstest]
#[case::nobody_gave_it(|state: &mut TenantState, id| {
	state.registry.connections.get_mut(&id).unwrap().state = ConnectionState::Pending;
}, false)]
#[case::the_service_refused_it(|state: &mut TenantState, id| state.connection_refused(id, Utc::now(), Utc::now()).unwrap(), false)]
#[case::it_is_for_other_calls(|state: &mut TenantState, id| {
	state.registry.connections.get_mut(&id).unwrap().scope.operations = ["files.read".into()].into();
}, false)]
#[case::it_is_for_some_workspaces(|state: &mut TenantState, id| {
	state.registry.connections.get_mut(&id).unwrap().scope.workspace_scope =
		aidash_domain::ConnectionWorkspaceScope::SelectedWorkspaces([Uuid::new_v4().into()].into());
}, false)]
#[case::it_is_free(|_: &mut TenantState, _| {}, true)]
fn a_limited_key_pays_for_nothing_here(
	#[case] limit: fn(&mut TenantState, ConnectionId),
	#[case] pays: bool,
) {
	let mut state = bare(TenantKind::Shared);
	let id = connect(&mut state, "anthropic", "Claude");
	limit(&mut state, id);
	assert_eq!(status_of(&state).ready, pays);
	lend(&mut state);
	assert!(status_of(&state).ready);
}

/// Who offers the deployment changes neither who may pay nor the order in which they are asked.
#[rstest]
#[tokio::test]
async fn a_key_of_the_tenant_pays_on_every_offering(
	#[values(Offering::SelfHosted, Offering::Cloud, Offering::Dedicated)] offering: Offering,
	#[values("anthropic", "google", "openai", "openrouter")] provider: &str,
) {
	let mut state = bare(TenantKind::Shared);
	state.offering = offering;
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world.turn(outside, "Hello", []).await;
		assert_eq!(answer.action_cards, [ActionCard::BootstrapConnection]);

		let provider = provider.to_owned();
		change(&world, outside, move |state| {
			connect(state, &provider, "Key");
		})
		.await;
		let answer = world.turn(outside, "Hello", [says("Hello.")]).await;
		assert_eq!(answer.body, "Hello.");
		assert!(matches!(
			&payers(&world)[..],
			[TurnPayer::Connection { .. }]
		));
	})
	.await;
}

#[tokio::test]
async fn a_model_with_a_key_of_the_tenant_can_be_set_behind_a_broker() {
	let mut state = paid(bare(TenantKind::Shared));
	state.offering = Offering::Cloud;
	let model = *state.registry.models.keys().next().unwrap();
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let choice = ModelChoice {
			model_id: Some(model),
		};
		let status = world
			.configurator()
			.choose_model(outside, world.tenant, world.owner, choice)
			.await
			.unwrap();
		assert_eq!(status.tenant_model_id, Some(model));
		assert_eq!(
			status.engine.map(|engine| engine.payer),
			Some(EnginePayer::Tenant)
		);
	})
	.await;
}

#[tokio::test]
async fn a_key_is_lent_only_to_the_answer_that_is_under_way() {
	let mut state = bare(TenantKind::Shared);
	let router = connect(&mut state, "openrouter", "Router");
	let code = json!({"name": "Code", "provider": "github", "destinations": ["api.github.com"], "operations": [INFERENCE]});
	let (owner, now) = (state.tenant.owner_identity_id, Utc::now());
	let code = serde_json::from_value(code).unwrap();
	let (code, _) = state.draft_connection(owner, code, now).unwrap();
	state.connect(owner, code, None, now).unwrap();
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world.turn(outside, "Hello", [says("Hello.")]).await;
		let turn = ConfiguratorTurn {
			session: answer.session_id,
			message: answer.id,
		};
		assert_eq!(world.engine.calls.lock().unwrap()[0].turn, turn);
		let ask = async |outside: &mut OutsideTx, turn, connection| {
			admit_turn(
				&*world.repository,
				outside,
				world.tenant,
				turn,
				vec![connection],
			)
			.await
			.is_ok()
		};
		assert!(!ask(outside, turn, router).await, "it is over");
		let began = running(&world, outside, turn, world.owner).await;
		assert!(ask(outside, turn, router).await);

		assert!(!ask(outside, turn, code).await, "it takes no model calls");
		assert!(!ask(outside, turn, Uuid::new_v4().into()).await);
		for other in [
			ConfiguratorTurn {
				session: Uuid::new_v4(),
				..turn
			},
			ConfiguratorTurn {
				message: Uuid::new_v4(),
				..turn
			},
		] {
			assert!(!ask(outside, other, router).await);
		}
		world.repository.set_time(began + TURN_LIMIT);
		assert!(!ask(outside, turn, router).await, "it took too long");
	})
	.await;
}

/// Let the answer `turn` go on for `person`, as if its process were still at it.
async fn running(
	world: &World,
	outside: &mut OutsideTx,
	turn: ConfiguratorTurn,
	person: IdentityId,
) -> DateTime<Utc> {
	world
		.repository
		.transact_session(
			outside,
			world.tenant,
			turn.session,
			move |_, conversation, _| {
				let entry = conversation.entry_mut(turn.message)?;
				entry.message.author_id = Some(person);
				entry.turn = Some(Turn::default());
				Ok(entry.message.created_at)
			},
		)
		.await
		.unwrap()
}

#[rstest]
#[case::its_person_became_a_member(|state: &mut TenantState, person, _| {
	let owner = state.tenant.owner_identity_id;
	state.assign_role(owner, person, TenantRole::Member, Utc::now()).unwrap();
})]
#[case::its_person_left(|state: &mut TenantState, person, _| {
	state.members.remove(&person);
})]
#[case::the_connection_was_revoked(|state: &mut TenantState, _, id| {
	state.registry.connections.get_mut(&id).unwrap().scope.revoked_at = Some(Utc::now());
})]
#[case::the_connection_lost_its_key(|state: &mut TenantState, _, id| {
	state.registry.connections.get_mut(&id).unwrap().state = ConnectionState::Pending;
})]
#[case::the_connection_permits_no_model_calls(|state: &mut TenantState, _, id| {
	state.registry.connections.get_mut(&id).unwrap().scope.operations = ["files.read".into()].into();
})]
#[tokio::test]
async fn a_key_is_lent_no_more_when(
	#[case] change_of: fn(&mut TenantState, IdentityId, ConnectionId),
) {
	let mut state = bare(TenantKind::Shared);
	let router = connect(&mut state, "openrouter", "Router");
	let person = add_member(&mut state, TenantRole::Administrator);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world.turn(outside, "Hello", [says("Hello.")]).await;
		let turn = ConfiguratorTurn {
			session: answer.session_id,
			message: answer.id,
		};
		running(&world, outside, turn, person).await;
		let ask = async |outside: &mut OutsideTx| {
			admit_turn(
				&*world.repository,
				outside,
				world.tenant,
				turn,
				vec![router],
			)
			.await
		};
		ask(outside).await.unwrap();
		change(&world, outside, move |state| {
			change_of(state, person, router);
		})
		.await;
		ask(outside).await.unwrap_err();
	})
	.await;
}

#[tokio::test]
async fn the_deployments_model_costs_the_tenant_nothing() {
	let mut state = paid(bare(TenantKind::Shared));
	lend(&mut state);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world
			.turn(outside, "Hello", [says("Hello.").costing(9)])
			.await;
		assert_eq!(payers(&world), [TurnPayer::Deployment]);
		assert_eq!(
			answer.engine,
			Some(engine("House model", EnginePayer::Deployment))
		);
		let included = Spending {
			included_calls: 1,
			input_tokens: 10,
			output_tokens: 2,
			..Spending::default()
		};
		assert_eq!(world.tenant().spending, included);
	})
	.await;
}

#[tokio::test]
async fn an_administrator_sets_the_model_of_the_tenant() {
	let mut state = on_a_plan();
	let person = add_member(&mut state, TenantRole::Member);
	let owner = state.tenant.owner_identity_id;
	let own = state
		.register_model(owner, "Local".into(), keyless_model(), None, Utc::now())
		.unwrap();
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let (it, tenant) = (world.configurator(), world.tenant);
		let choice = |model_id| ModelChoice { model_id };
		assert!(
			it.choose_model(outside, tenant, person, choice(Some(own.id)))
				.await
				.unwrap_err()
				.is_forbidden()
		);
		assert!(
			it.choose_model(outside, tenant, owner, choice(Some(Uuid::new_v4())))
				.await
				.is_err()
		);
		let set = it
			.choose_model(outside, tenant, owner, choice(Some(own.id)))
			.await
			.unwrap();
		assert_eq!(set.engine, Some(engine("Local", EnginePayer::Tenant)));
		assert_eq!(set.tenant_model_id, Some(own.id));
		let left = it
			.choose_model(outside, tenant, owner, choice(None))
			.await
			.unwrap();
		assert_eq!(left.engine.unwrap().payer, EnginePayer::ChatgptPlan);
	})
	.await;
}

/// An account without the best model gets the next one. The same account pays, so nobody is asked.
#[tokio::test]
async fn a_refused_model_gives_way_to_the_next_one_of_its_payer() {
	let mut state = bare(TenantKind::Shared);
	connect(&mut state, "anthropic", "Claude");
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let refused = Error::ProviderRejected {
			status: 404,
			reason: "no such model".into(),
		};
		world
			.engine
			.plan([fails(refused), says("Hello."), says("Again.")]);
		let answer = world.say(outside, session, "Hello").await.unwrap();
		assert_eq!(answer.body, "Hello.");
		assert_eq!(
			answer.engine,
			Some(engine("Claude Opus 5.5", EnginePayer::Anthropic))
		);
		assert!(answer.action_cards.is_empty());
		// The session does not ask for the refused model again.
		world.say(outside, session, "Again").await.unwrap();
		assert_eq!(
			models(&world),
			["claude-opus-5-6", "claude-opus-5-5", "claude-opus-5-5"]
		);
	})
	.await;
}

#[rstest]
#[case::the_limit_is_reached(fails(Error::Plan(Failure::UsageLimit)), PayerLoss::UsageLimit)]
#[case::the_sign_in_is_gone(
	fails(Error::Plan(Failure::NeedsReconnection)),
	PayerLoss::Disconnected
)]
#[case::the_seat_is_lost(renewed().while_it_answers(sign_out), PayerLoss::Disconnected)]
#[case::it_does_not_answer(fails(Error::InferenceStalled), PayerLoss::Unavailable)]
#[case::it_takes_no_more_for_now(throttled(429), PayerLoss::UsageLimit)]
#[case::it_is_overloaded(throttled(529), PayerLoss::Unavailable)]
#[tokio::test]
async fn nobody_else_pays_before_a_person_agreed(
	#[case] failure: Reply,
	#[case] reason: PayerLoss,
) {
	let mut state = on_a_plan();
	connect(&mut state, "google", "Gemini");
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world
			.engine
			.plan([uses([("skill_upsert", skill())]), failure]);
		let answer = world.say(outside, session, "Write a Skill").await.unwrap();
		let gemini = engine("Gemini 4 Neon", EnginePayer::Google);
		assert_eq!(
			answer.action_cards,
			[ActionCard::ApprovePayer {
				from: EnginePayer::ChatgptPlan,
				to: gemini.clone(),
				reason,
			}]
		);
		assert!(
			answer.body.contains("stopped early") && answer.body.contains("once you agree"),
			"{}",
			answer.body
		);
		assert!(
			payers(&world)
				.iter()
				.all(|payer| matches!(payer, TurnPayer::Subscription(_)))
		);

		// Only what was asked for can be approved.
		let other = approve(&world, outside, session, EnginePayer::Anthropic).await;
		assert!(matches!(other, Err(Error::Conflict(_))));
		world.engine.plan([says("It is there.").costing(9)]);
		let answer = approve(&world, outside, session, EnginePayer::Google)
			.await
			.unwrap();
		assert_eq!(answer.body, "It is there.");
		assert_eq!(answer.engine, Some(gemini));
		let [.., last] = &payers(&world)[..] else {
			panic!("a call")
		};
		assert!(matches!(last, TurnPayer::Connection { destination, .. }
				if destination == "generativelanguage.googleapis.com"));
		// What was done before the change of engines is known to the new one.
		let asked = world.engine.asked.lock().unwrap().last().cloned();
		let ModelContext::Native(context) = asked.unwrap().context else {
			panic!("a native request")
		};
		check_model_turns(&context.history).unwrap();
		assert!(matches!(
			context.history.last(),
			Some(NativeMessage::Data { .. })
		));
		assert!(json!(context.history).to_string().contains("Created: Tone"));

		let again = approve(&world, outside, session, EnginePayer::Google).await;
		assert!(matches!(again, Err(Error::Conflict(_))));
		let kept = world.repository.conversation(session);
		assert_eq!(kept.session.approved_payers, [EnginePayer::Google].into());
	})
	.await;
}

/// The approval holds for its session. Whoever comes first is still asked first.
#[tokio::test]
async fn an_approved_payer_takes_over_at_once_and_only_when_it_has_to() {
	let mut state = on_a_plan();
	connect(&mut state, "openrouter", "Router");
	let world = World::of(state);
	let limit = || fails(Error::Plan(Failure::UsageLimit));
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([limit()]);
		world.say(outside, session, "Hello").await.unwrap();
		world.engine.plan([says("One.")]);
		approve(&world, outside, session, EnginePayer::Openrouter)
			.await
			.unwrap();

		world.engine.plan([limit(), says("Two.")]);
		let answer = world.say(outside, session, "Hello?").await.unwrap();
		assert_eq!(answer.body, "Two.");
		assert_eq!(answer.engine.unwrap().payer, EnginePayer::Openrouter);
		assert!(answer.action_cards.is_empty());

		world.engine.plan([says("Three.")]);
		let answer = world.say(outside, session, "Hello?").await.unwrap();
		assert_eq!(answer.engine.unwrap().payer, EnginePayer::ChatgptPlan);

		// Another session knows nothing of it.
		let answer = world.turn(outside, "Hello", [limit()]).await;
		assert_eq!(answer.action_cards.len(), 1);
	})
	.await;
}

/// Between two prompts the operator may stop paying, or a person may sign out.
#[tokio::test]
async fn a_session_whose_payer_is_gone_asks_before_the_next_one_pays() {
	let mut state = on_a_plan();
	lend(&mut state);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([says("One.")]);
		world.say(outside, session, "Hello").await.unwrap();
		change(&world, outside, |state| {
			state.registry.operator.deployment = None;
		})
		.await;
		let answer = world.say(outside, session, "And now?").await.unwrap();
		assert_eq!(answer.author_kind, AuthorKind::System);
		assert!(matches!(
			&answer.action_cards[..],
			[ActionCard::ApprovePayer { from: EnginePayer::Deployment, to, .. }]
				if to.payer == EnginePayer::ChatgptPlan
		));
		world.engine.plan([says("Two."), says("Three.")]);
		let answer = approve(&world, outside, session, EnginePayer::ChatgptPlan)
			.await
			.unwrap();
		assert_eq!(answer.body, "Two.");
		// The other way needs no question: the operator chose to pay.
		change(&world, outside, lend).await;
		world.say(outside, session, "Back?").await.unwrap();
		assert_eq!(payers(&world).last(), Some(&TurnPayer::Deployment));
	})
	.await;
}

#[tokio::test]
async fn a_connection_that_is_lost_leaves_no_call_of_unknown_cost() {
	let world = World::of(paid(bare(TenantKind::Shared)));
	OutsideTx::test_root(async |outside| {
		let provider = "openrouter".into();
		let answer = world
			.turn(
				outside,
				"Hello",
				[fails(Error::ProviderUnbound { provider })],
			)
			.await;
		assert!(answer.body.contains("stopped early"), "{}", answer.body);
		assert!(answer.action_cards.is_empty(), "there is nobody else");
		assert_eq!(world.tenant().spending, Spending::default());
	})
	.await;
}

/// Without this the next prompt would go out with the same key, and nobody would hear of it.
#[rstest]
#[case::nobody_else_is_there(None, ActionCard::BootstrapConnection)]
#[case::another_account_is_there(
	Some("google"),
	ActionCard::ApprovePayer {
		from: EnginePayer::Anthropic,
		to: engine("Gemini 4 Neon", EnginePayer::Google),
		reason: PayerLoss::Disconnected,
	}
)]
#[tokio::test]
async fn a_key_that_its_maker_refuses_has_to_be_given_again(
	#[case] other: Option<&str>,
	#[case] card: ActionCard,
) {
	let mut state = bare(TenantKind::Shared);
	let key = connect(&mut state, "anthropic", "Claude");
	let other = other.map(|provider| connect(&mut state, provider, provider));
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world.turn(outside, "Hello", [refuses_the_key()]).await;
		assert!(
			answer
				.body
				.starts_with("This turn stopped early. The provider does not accept the key."),
			"{}",
			answer.body
		);
		assert_eq!(answer.action_cards, [card]);
		let state = world.tenant();
		let connection = state.registry.connection(key).unwrap();
		assert_eq!(connection.state, ConnectionState::NeedsReconnection);
		assert_eq!(status_of(&state).ready, other.is_some());
		assert!(other.is_none_or(|id| state.registry.connection(id).unwrap().is_active()));
	})
	.await;
}

#[tokio::test]
async fn a_refused_key_of_the_operator_leaves_those_of_the_tenant_alone() {
	let mut state = bare(TenantKind::Shared);
	let key = connect(&mut state, "anthropic", "Claude");
	lend(&mut state);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let answer = world.turn(outside, "Hello", [refuses_the_key()]).await;
		assert!(matches!(
			&answer.action_cards[..],
			[ActionCard::ApprovePayer {
				from: EnginePayer::Deployment,
				reason: PayerLoss::Disconnected,
				..
			}]
		));
		assert!(world.tenant().registry.connection(key).unwrap().is_active());
	})
	.await;
}

/// The Registry does not know the deployment's model, so no Agent and no Run can be given it.
#[tokio::test]
async fn nothing_but_the_configurator_reaches_the_deployments_model() {
	let mut state = bare(TenantKind::Shared);
	lend(&mut state);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		assert!(world.tenant().registry.models.is_empty());
		let listed = world
			.tool(outside, "registry_list", json!({"kind": "models"}))
			.await;
		assert!(!succeeded(&listed).to_string().contains("House model"));
	})
	.await;
}

/// An External Agent answers Tasks. It is never an engine of the Configurator.
#[tokio::test]
async fn without_an_engine_a_person_is_asked_to_connect_one() {
	let mut state = bare(TenantKind::Personal);
	for harness in [Harness::ClaudeCode, Harness::Codex, Harness::Antigravity] {
		state
			.registry
			.subscriptions
			.insert(Subscription::ExternalAgent(harness));
	}
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let status = async |outside: &mut OutsideTx| {
			world
				.configurator()
				.status(outside, world.tenant, world.owner)
				.await
				.unwrap()
		};
		assert_eq!(
			status(outside).await,
			Status {
				ready: false,
				tenant_kind: TenantKind::Personal,
				engine: None,
				deployment_model: None,
				tenant_model_id: None,
			}
		);
		let answer = world.turn(outside, "Make me an Agent", []).await;
		assert_eq!(answer.author_kind, AuthorKind::System);
		assert_eq!(answer.action_cards, [ActionCard::BootstrapConnection]);

		let answer = world.turn(outside, "/model", []).await;
		assert_eq!(answer.body, "There are no models yet.");

		change(&world, outside, sign_in).await;
		assert!(status(outside).await.ready);
	})
	.await;
}

// Commands.

#[rstest]
#[case("/model", "- **Local**")]
#[case("/skill", "There are no skills yet.")]
#[case("/agent", "There are no agents yet.")]
#[case("/plugin", "There are no plugins yet.")]
#[case("/script", "There are no scripts yet.")]
#[case("/connection", "There are no connections yet.")]
#[case(" /Workspace ", "- **Books** · books")]
#[case("/policy", "- **Dependency policy** · revision 0, 0 live exceptions")]
#[case("/image", "There are no images yet.")]
#[case("/budget", "There is no command `/budget`. The commands are `/model`,")]
#[case(
	"/nothing",
	"There is no command `/nothing`. The commands are `/model`,"
)]
#[tokio::test]
async fn a_command_alone_is_answered_without_an_engine(#[case] prompt: &str, #[case] begins: &str) {
	let books = json!({"label": "Books"});
	let mut world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		succeeded(&world.tool(outside, "workspace_create", books).await);
		world.events = Events::default();
		let answer = world.turn(outside, prompt, []).await;
		assert!(answer.body.starts_with(begins), "{}", answer.body);
		assert_eq!(answer.author_kind, AuthorKind::System);
		let events = world.events.take();
		assert_eq!(events, [ConfiguratorEvent::Message(answer)]);
	})
	.await;
}

#[rstest]
#[case("/model add a fast one", Some("`model_upsert`"))]
#[case(
	"/WORKSPACE\nfor the finance team",
	Some("`workspace_create` or `workspace_update`")
)]
#[case(
	"/plugin that converts units",
	Some("`plugin_register_and_test`, after `plugin_files_write` for a new one")
)]
#[case("/etc/hosts is wrong", None)]
#[case("add a model", None)]
#[tokio::test]
async fn a_command_with_words_guides_the_engine(#[case] prompt: &str, #[case] tool: Option<&str>) {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		world.turn(outside, prompt, [says("Fine.")]).await;
		let told = world.engine.asked.lock().unwrap()[0].instructions.clone();
		assert_eq!(
			told.contains("The prompt begins with a command"),
			tool.is_some()
		);
		assert!(tool.is_none_or(|tool| told.ends_with(&format!("changes them is {tool}."))));
	})
	.await;
}

// Tools.

#[tokio::test]
async fn an_agent_can_run_on_a_model_or_on_an_external_agent() {
	let mut state = paid(bare(TenantKind::Shared));
	state.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let registry = &state.registry;
	let model = *registry.models.keys().next().unwrap();
	let connection = *registry.connections.keys().next().unwrap();
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let agent =
			|engine: Value| json!({"name": "Reader", "instructions": "Read.", "engine": engine});
		let internal = agent(json!({"kind": "internal_model", "model_id": model}));
		let answer = world.tool(outside, "agent_upsert", internal).await;
		assert_eq!(succeeded(&answer)["message"], "Created: Reader");

		let external = agent(json!({
			"kind": "external_acp", "harness": "claude_code", "connection_id": connection,
		}));
		let answer = world.tool(outside, "agent_upsert", external).await;
		assert_eq!(succeeded(&answer)["message"], "Changed: Reader");
		let diff = &answer.diffs[0];
		assert_eq!(diff.change, Change::Updated);
		assert_eq!(field(diff, "version"), (Some("1"), Some("2")));
		assert_eq!(
			field(diff, "engine.kind"),
			(Some("internal_model"), Some("external_acp"))
		);

		// Nobody's own subscription pays for a Shared Tenant.
		let personal = agent(json!({"kind": "external_acp", "harness": "codex"}));
		let answer = world.tool(outside, "agent_upsert", personal).await;
		assert!(!failed(&answer).is_empty());
		assert_eq!(world.tenant().registry.agents.len(), 2);
	})
	.await;
}

#[tokio::test]
async fn a_script_is_saved_only_if_all_its_examples_pass() {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let script = |sum: i64| {
			json!({
				"name": "add",
				"description": "Adds two numbers",
				"language": "python",
				"source_code": "print(1)",
				"test_cases": [{"name": "small", "input": {"a": 1, "b": 2}, "expected_output": {"sum": sum}}],
				"input_schema": {"type": "object"},
				"output_schema": {"type": "object"},
			})
		};
		let answer = world.tool(outside, "script_upsert", script(4)).await;
		assert_eq!(failed(&answer), "Script example failed: small");
		assert!(world.scripts.0.lock().unwrap().is_empty());

		for (version, message) in [("1.0.0", "Created: add"), ("1.1.0", "Changed: add")] {
			let answer = world.tool(outside, "script_upsert", script(3)).await;
			assert_eq!(succeeded(&answer)["message"], message);
			assert_eq!(field(&answer.diffs[0], "version").1, Some(version));
		}
		let listed = world
			.tool(outside, "registry_list", json!({"kind": "scripts"}))
			.await;
		let listed = succeeded(&listed);
		assert_eq!(listed["total"], 1, "the newest version of each");
		assert_eq!(listed["scripts"][0]["version"], "1.1.0");
		assert_eq!(listed["scripts"][0]["source_code"], Value::Null);
		let whole = json!({"kind": "scripts", "name": "add"});
		let whole = world.tool(outside, "registry_list", whole).await;
		assert_eq!(succeeded(&whole)["item"]["source_code"], "print(1)");
	})
	.await;
}

#[tokio::test]
async fn a_plugin_is_tested_first_and_enabled_by_a_call_of_its_own() {
	let mut state = shared();
	let person = add_member(&mut state, TenantRole::Member);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let demo = json!({
			"source": {"kind": "github", "url": GITHUB},
			"trial": [{"server": "docs", "tool": "search", "arguments": {"q": "intro"}}],
		});
		let answer = world.tool(outside, "plugin_register_and_test", demo).await;
		let result = succeeded(&answer);
		assert_eq!(result["passed"], true, "{result}");
		let id = result["id"].clone();
		let enabled = || {
			world
				.plugins
				.rows
				.lock()
				.unwrap()
				.values()
				.all(|row| row.enabled)
		};
		assert!(!enabled());

		let on = json!({"plugin_id": id, "enabled": true});
		let answer = world.tool(outside, "plugin_set_enabled", on).await;
		assert_eq!(
			field(&answer.diffs[0], "enabled"),
			(Some("false"), Some("true"))
		);
		assert!(enabled());
		let off = json!({"plugin_id": id, "enabled": false});
		succeeded(&world.tool(outside, "plugin_set_enabled", off).await);
		assert!(!enabled());

		// Being an administrator opens no Restricted Workspace.
		let secret = json!({"label": "HR", "access_mode": "restricted", "member_ids": [person]});
		succeeded(&world.tool(outside, "workspace_create", secret).await);
		let workspace = *world.tenant().workspaces.keys().next().unwrap();
		world
			.repository
			.transact(outside, workspace, |state, _| {
				state.members.remove(&world.owner);
				Ok(())
			})
			.await
			.unwrap();
		let artifact = json!({
			"source": {"kind": "artifact", "artifact_id": Uuid::new_v4(), "version": 1},
			"workspace_id": workspace,
		});
		let answer = world
			.tool(outside, "plugin_register_and_test", artifact)
			.await;
		assert!(!failed(&answer).is_empty());
	})
	.await;
}

#[tokio::test]
async fn a_plugin_is_written_in_the_conversation_and_kept_once_it_passes() {
	let world = World::of(shared());
	let rows = || {
		let rows = world.plugins.rows.lock().unwrap();
		rows.values().cloned().collect::<Vec<_>>()
	};
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let call = async |outside: &mut OutsideTx, tool: &'static str, arguments: Value| {
			world
				.engine
				.plan([uses([(tool, arguments)]), says("Done.")]);
			world.say(outside, session, "Go on").await.unwrap()
		};
		let write = async |outside: &mut OutsideTx, arguments: Value| {
			call(outside, "plugin_files_write", arguments).await
		};
		let skill = |words: &str| {
			json!({"path": "skills/docs/SKILL.md", "text": format!(
				"---\nname: docs\ndescription: Search docs.\n---\n\n{words}\n"
			)})
		};
		let manifest = |name: &str| {
			json!({
				"path": "plugin.json",
				"text": json!({"$schema": PLUGIN_SCHEMA, "name": name}).to_string(),
			})
		};
		let servers = json!({"path": "mcp.json", "text": json!({
			"$schema": MCP_SCHEMA,
			"mcpServers": {"docs": {
				"type": "streamable-http", "url": "https://docs.example.com/mcp",
			}},
		}).to_string()});

		// A part of a package is no reason to refuse it, and nothing to test yet.
		let first = write(
			outside,
			json!({"plugin": "helper", "files": [skill("Call search."), servers]}),
		)
		.await;
		assert_eq!(succeeded(&first)["problem"], "plugin.json is missing");
		assert!(succeeded(&first)["source"].is_null());
		let other = json!({"plugin": "helper", "files": [manifest("other")]});
		let other = write(outside, other).await;
		assert!(succeeded(&other)["source"].is_null());
		let whole = json!({"plugin": "helper", "files": [manifest("helper")]});
		let whole = write(outside, whole).await;
		let source = succeeded(&whole)["source"].clone();
		assert_eq!(source["kind"], "authored");
		assert_eq!(succeeded(&whole)["skills"], json!(["docs"]));
		assert_eq!(succeeded(&whole)["servers"], json!(["docs"]));

		// What a person sees of a change is that file, before and after.
		let change = json!({"plugin": "helper", "files": [skill("Call search twice.")]});
		let changed = write(outside, change).await;
		let newer = succeeded(&changed)["source"].clone();
		assert_ne!(newer, source);
		let fields: Vec<_> = changed.diffs[0].fields.iter().map(|it| &it.field).collect();
		assert_eq!(fields, ["files.skills/docs/SKILL.md"]);

		// Without a call nothing shows that the server works.
		let trial = json!([{"server": "docs", "tool": "search", "arguments": {"q": "intro"}}]);
		let test = |source: &Value, trial: &Value| json!({"source": source, "trial": trial});
		let tool = "plugin_register_and_test";
		let untried = call(outside, tool, test(&newer, &json!([]))).await;
		assert_eq!(succeeded(&untried)["passed"], false);
		assert!(rows().is_empty());
		let passed = call(outside, tool, test(&newer, &trial)).await;
		assert_eq!(succeeded(&passed)["passed"], true, "{passed:?}");
		let kept = rows();
		assert_eq!(kept.len(), 1);
		assert_eq!(json!(kept[0].package.source), newer);
		assert!(!kept[0].enabled && kept[0].last_check.is_some());
		// The same files are the same copy. An earlier source is still what it was.
		call(outside, tool, test(&newer, &trial)).await;
		assert_eq!(rows().len(), 1);
		let earlier = call(outside, tool, test(&source, &trial)).await;
		assert_eq!(succeeded(&earlier)["passed"], true);
		assert_eq!(rows().len(), 2);

		// Another conversation has no part in the draft, but can begin with the copy.
		let stranger = world
			.tool(
				outside,
				tool,
				test(
					&json!({
						"kind": "authored", "digest": format!("sha256:{}", "a".repeat(64)),
					}),
					&trial,
				),
			)
			.await;
		assert!(failed(&stranger).contains("No draft"));
		let found = json!({"kind": "plugins", "name": "helper"});
		let found = world.tool(outside, "registry_list", found).await;
		let paths: Vec<_> = succeeded(&found)["item"]["files"]
			.as_array()
			.unwrap()
			.iter()
			.map(|file| file["path"].clone())
			.collect();
		assert_eq!(paths, ["mcp.json", "plugin.json", "skills/docs/SKILL.md"]);
		let id = succeeded(&passed)["id"].clone();
		let again = json!({
			"plugin": "helper", "start_from": id, "remove": ["mcp.json"],
		});
		let again = world.tool(outside, "plugin_files_write", again).await;
		assert_eq!(succeeded(&again)["servers"], json!([]));
		assert_eq!(succeeded(&again)["skills"], json!(["docs"]));
	})
	.await;
}

#[rstest]
#[case::outside_the_package(json!({"path": "../plugin.json", "text": "{}"}))]
#[case::too_long(json!({"path": "a.txt", "text": "a".repeat(64 * 1024 + 1)}))]
#[tokio::test]
async fn a_file_that_no_plugin_can_have_does_not_spoil_the_draft(#[case] file: Value) {
	let world = World::of(shared());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let write = async |outside: &mut OutsideTx, file: Value| {
			let arguments = json!({"plugin": "helper", "files": [file]});
			let replies = [uses([("plugin_files_write", arguments)]), says("Done.")];
			world.engine.plan(replies);
			world.say(outside, session, "Go on").await.unwrap()
		};
		assert!(!failed(&write(outside, file).await).is_empty());
		let answer = write(outside, json!({"path": "README.md", "text": "Hello"})).await;
		assert_eq!(
			succeeded(&answer)["files"],
			json!([{"path": "README.md", "size_bytes": 5}])
		);
	})
	.await;
}

#[tokio::test]
async fn workspaces_change_only_where_a_call_says_so() {
	let mut state = shared();
	let person = add_member(&mut state, TenantRole::Member);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let hr = json!({"label": "HR", "access_mode": "restricted", "dreaming_enabled": true});
		succeeded(&world.tool(outside, "workspace_create", hr).await);
		let id = *world.tenant().workspaces.keys().next().unwrap();
		let now = || world.repository.workspace(id).unwrap();
		assert!(
			now().members.contains_key(&world.owner),
			"whoever makes it is in it"
		);

		let renamed = json!({"slug": "hr", "label": "People"});
		let answer = world.tool(outside, "workspace_update", renamed).await;
		assert_eq!(
			field(&answer.diffs[0], "label"),
			(Some("HR"), Some("People"))
		);
		assert_eq!(answer.diffs[0].fields.len(), 1);
		assert!(now().workspace.dreaming_enabled);
		let forgetful = json!({"slug": "hr", "dreaming_enabled": false});
		succeeded(&world.tool(outside, "workspace_update", forgetful).await);
		assert!(!now().workspace.dreaming_enabled);

		let hosts =
			|allow_all: bool, hosts: &[&str]| json!({"allow_all": allow_all, "hosts": hosts});
		let network = || json!(now().workspace.network);
		assert_eq!(network(), hosts(true, &[]));
		for (asked, kept) in [
			(
				hosts(false, &["*.Example.com"]),
				hosts(false, &["*.example.com"]),
			),
			(hosts(false, &[]), hosts(false, &[])),
			(hosts(true, &[]), hosts(true, &[])),
		] {
			let change = json!({"slug": "hr", "network": asked});
			let answer = world.tool(outside, "workspace_update", change).await;
			succeeded(&answer);
			assert_eq!(network(), kept);
		}
		let wrong = json!({"slug": "hr", "network": hosts(false, &["https://example.com"])});
		failed(&world.tool(outside, "workspace_update", wrong).await);
		assert_eq!(network(), hosts(true, &[]));
		let quiet = json!({"label": "Quiet", "network": hosts(false, &[])});
		succeeded(&world.tool(outside, "workspace_create", quiet).await);
		let all = world.tenant().workspaces;
		assert!(
			all.values()
				.any(|row| json!(row.network) == hosts(false, &[]))
		);

		// Whoever comes in reads everything. A person has to agree to that.
		let mut added = json!({"slug": "hr", "member_ids": [person]});
		failed(&world.tool(outside, "workspace_update", added.clone()).await);
		assert!(now().access(person).is_err());
		added["history_disclosure_accepted"] = json!(true);
		let answer = world.tool(outside, "workspace_update", added).await;
		let person_id = person.to_string();
		assert_eq!(
			field(&answer.diffs[0], "member_ids"),
			(None, Some(person_id.as_str()))
		);
		assert!(now().access(person).is_ok());
	})
	.await;
}

/// The link lets in whoever has it. It must not be in a text that all administrators and the
/// engine's provider read.
#[tokio::test]
async fn an_invitation_is_prepared_and_not_made() {
	let mut state = shared();
	let administrator = add_member(&mut state, TenantRole::Administrator);
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let member = json!({"role": "member"});
		let answer = world.tool(outside, "tenant_invite_prepare", member).await;
		let result = succeeded(&answer).to_string();
		assert!(result.contains("Nobody is invited"), "{result}");
		assert_eq!(answer.diffs[0].target_kind, TargetKind::Invitation);
		assert!(world.tenant().invitations.is_empty());

		let session = world.open(outside).await;
		let admin = json!({"role": "admin"});
		world.engine.plan([
			uses([("tenant_invite_prepare", admin)]),
			says("Ask the Owner."),
		]);
		let prompt = NewPrompt::Prompt {
			prompt: "Invite an administrator".into(),
		};
		let answer = world
			.configurator()
			.say(
				outside,
				world.tenant,
				administrator,
				session,
				prompt,
				&world.events,
			)
			.await
			.unwrap();
		assert_eq!(failed(&answer), "Only an Owner of this Tenant may do this.");
	})
	.await;
}

#[tokio::test]
async fn people_are_listed_by_what_their_sign_in_told() {
	let mut state = shared();
	let person = add_member(&mut state, TenantRole::Member);
	let world = World::of(state);
	let known = Person {
		display_name: Some("Ada".into()),
		email: Some("ada@example.com".into()),
	};
	world.repository.introduce(person, known);
	OutsideTx::test_root(async |outside| {
		let answer = world
			.tool(outside, "registry_list", json!({"kind": "members"}))
			.await;
		let members = succeeded(&answer)["members"].as_array().unwrap();
		assert_eq!(members.len(), 2);
		let ada = members.iter().find(|m| m["display_name"] == "Ada").unwrap();
		assert_eq!(ada["identity_id"], json!(person));
		assert_eq!(ada["role"], "member");
	})
	.await;
}

#[tokio::test]
async fn dependency_policy_exceptions_images_and_agent_base_image_work_through_configurator() {
	use aidash_domain::custom_image::{Architecture, ImagePlatform};
	use aidash_domain::dependency_policy::{Decision, DeploymentPolicy, Evaluation, Policy, Rule};
	use chrono::{Duration, Utc};
	use std::collections::BTreeSet;

	let now = Utc::now();
	let mut state = paid(bare(TenantKind::Shared));
	state.registry.image_settings.enabled = Ok(());
	let mandatory_rule = Rule::License {
		id: "GPL-3.0-only".into(),
	};
	state.registry.dependencies.deployment = DeploymentPolicy {
		rules: Policy {
			banned_licenses: BTreeSet::from(["GPL-3.0-only".into()]),
			..Policy::default()
		},
		mandatory: BTreeSet::from([mandatory_rule]),
		custom_images: true,
	};
	let model = *state.registry.models.keys().next().unwrap();
	let ws = state
		.create_workspace(
			state.tenant.owner_identity_id,
			crate::tenants::NewWorkspace {
				label: "Ops".into(),
				slug: None,
				access_mode: WorkspaceAccessMode::Open,
				dreaming_enabled: None,
				network: None,
				member_ids: BTreeSet::new(),
				history_disclosure_accepted: true,
			},
			now,
		)
		.unwrap();
	let world = World::of(state);

	OutsideTx::test_root(async |outside| {
		// Policy update and TOML import bump revision and write Configurator audit events.
		let set = json!({
			"expected_revision": 0,
			"policy": {
				"inspect_before_install": true,
				"require_known_licenses": true,
				"banned_licenses": ["AGPL-3.0-only"],
				"banned_packages": [],
				"blocked_advisories": [],
			}
		});
		let answer = world.tool(outside, "dependency_policy_set", set).await;
		assert_eq!(succeeded(&answer)["revision"], 1);
		assert_eq!(answer.diffs[0].target_kind, TargetKind::DependencyPolicy);

		// Mandatory rule exception is refused.
		let mandatory_ex = json!({
			"rule": {"kind": "license", "id": "GPL-3.0-only"},
			"scope": {
				"subject": "custom_image",
				"target": {"kind": "digest", "sha256": format!("sha256:{}", "a".repeat(64))}
			},
			"reason": "want it",
			"expires_at": (now + Duration::days(7)).to_rfc3339(),
		});
		assert!(
			!failed(
				&world
					.tool(outside, "dependency_exception_grant", mandatory_ex)
					.await
			)
			.is_empty()
		);

		// Non-mandatory exception can be granted and revoked.
		let ok_ex = json!({
			"rule": {"kind": "severity", "severity": "high"},
			"scope": {
				"subject": "custom_image",
				"target": {"kind": "digest", "sha256": format!("sha256:{}", "b".repeat(64))}
			},
			"reason": "reviewed",
			"expires_at": (now + Duration::days(10)).to_rfc3339(),
		});
		let granted = world
			.tool(outside, "dependency_exception_grant", ok_ex)
			.await;
		let ex_id = succeeded(&granted)["id"].as_str().unwrap().to_owned();
		assert_eq!(
			granted.diffs[0].target_kind,
			TargetKind::DependencyException
		);
		let revoked = world
			.tool(
				outside,
				"dependency_exception_revoke",
				json!({"exception_id": ex_id}),
			)
			.await;
		succeeded(&revoked);

		// Register image, finish import & inspection, then approve via image_approve.
		let reg = world
			.tool(
				outside,
				"image_register",
				json!({"name": "data-py", "reference": "ghcr.io/org/data-py:1"}),
			)
			.await;
		let img_id: Uuid = succeeded(&reg)["id"].as_str().unwrap().parse().unwrap();
		assert_eq!(reg.diffs[0].target_kind, TargetKind::Image);

		let digest = format!("sha256:{}", "c".repeat(64));
		world
			.repository
			.transact_tenant(outside, world.tenant, |state, ts| {
				state.finish_image_import(
					img_id,
					digest.clone(),
					format!("registry.internal/t/{img_id}@{digest}"),
					vec![ImagePlatform {
						os: "linux".into(),
						architecture: Architecture::Amd64,
						digest: format!("sha256:{}", "d".repeat(64)),
						layer_digests: Vec::new(),
						size_bytes: 1024,
						has_python: true,
					}],
					1024,
					true,
					ts,
				)?;
				state.record_image_evaluation(
					img_id,
					&Evaluation {
						decision: Decision::Allow,
						inspect_before_install: false,
						findings: Vec::new(),
						high_ids: BTreeSet::new(),
						valid_until: ts + Duration::hours(24),
					},
					ts,
				)?;
				Ok(())
			})
			.await
			.unwrap();

		let approved = world
			.tool(
				outside,
				"image_approve",
				json!({
					"workspace_id": ws.id,
					"image_id": img_id,
					"digest": digest,
				}),
			)
			.await;
		succeeded(&approved);

		// Agent base_image is saved and returned by registry_list.
		let agent = world
			.tool(
				outside,
				"agent_upsert",
				json!({
					"name": "Analyst",
					"instructions": "Analyze data.",
					"engine": {"kind": "internal_model", "model_id": model},
					"base_image": "custom/data-py",
				}),
			)
			.await;
		succeeded(&agent);
		let listed = world
			.tool(
				outside,
				"registry_list",
				json!({"kind": "agents", "name": "Analyst"}),
			)
			.await;
		assert_eq!(succeeded(&listed)["item"]["base_image"], "custom/data-py");
		// Audit trail recorded Configurator actions.
		assert!(world.tenant().audit.iter().any(|e| matches!(
			e.actor,
			aidash_domain::audit::AuditActor::Configurator { .. }
		)));
	})
	.await;
}
