use super::*;
use crate::{
	model_calls::PlanRetry,
	plugin_tools::test_support::{FakeSessions, Listed, listed_tool},
	plugins::{Caller, DataKey, StoredData},
	ports::{
		InferenceProgressSink,
		tools::{PluginSessions, SessionScope},
	},
	registry::{ConnectionState, ModelDraft, ModelSource},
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
	identity::Principal,
	ids::PluginId,
	plan_connections::Failure,
	projection::native::{NativeMessage, check_model_turns},
	provider::{
		ModelContext, ModelRequest, ModelResponse, ToolCall, progress::InferenceProgress,
		usage::ProviderCost,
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
			"registry_list",
			"script_upsert",
			"plugin_register_and_test",
			"plugin_set_enabled",
			"workspace_update",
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
		let prompt = NewPrompt {
			prompt: "Hello".into(),
			selected_engine: None,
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
		let prompt = NewPrompt {
			prompt: "Write a Skill".into(),
			selected_engine: None,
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
#[case::refused(fails(Error::ProviderRejected { status: 400, reason: "no".into() }), 0, 0)]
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

#[tokio::test]
async fn the_deployments_model_comes_first_and_costs_the_tenant_nothing() {
	let mut world = World::of(paid(bare(TenantKind::Shared)));
	world.system = Some(SystemModel {
		id: Uuid::new_v4(),
		label: "Aidash".into(),
		definition: keyless_model(),
	});
	OutsideTx::test_root(async |outside| {
		let status = world
			.configurator()
			.status(outside, world.tenant, world.owner)
			.await
			.unwrap();
		let labels: Vec<_> = status
			.available_engines
			.iter()
			.map(|option| option.label.as_str())
			.collect();
		assert_eq!(labels, ["Aidash", "Paid"]);
		assert_eq!(
			status.default_engine.as_ref(),
			status.available_engines.first()
		);

		world
			.turn(outside, "Hello", [says("Hello.").costing(9)])
			.await;
		assert_eq!(
			world.engine.calls.lock().unwrap()[0].payer,
			TurnPayer::Deployment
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
async fn a_session_stays_on_the_engine_that_was_chosen_while_it_can_answer() {
	let mut state = paid(bare(TenantKind::Shared));
	let owner = state.tenant.owner_identity_id;
	let local = state
		.register_model(owner, "Local".into(), keyless_model(), None, Utc::now())
		.unwrap();
	let world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let choose = async |outside: &mut OutsideTx, model_id| {
			let prompt = NewPrompt {
				prompt: "Hello".into(),
				selected_engine: Some(AgentEngine::InternalModel { model_id }),
			};
			world
				.configurator()
				.say(
					outside,
					world.tenant,
					world.owner,
					session,
					prompt,
					&world.events,
				)
				.await
		};
		assert!(choose(outside, Uuid::new_v4()).await.is_err());
		let conversation = world.repository.conversation(session);
		assert!(conversation.messages.is_empty(), "the prompt was not taken");

		world
			.engine
			.plan([says("One."), says("Two."), says("Three.")]);
		choose(outside, local.id).await.unwrap();
		world.say(outside, session, "Again").await.unwrap();
		world
			.repository
			.transact_tenant(outside, world.tenant, |state, _| {
				state.disable_model(owner, local.id)
			})
			.await
			.unwrap();
		world.say(outside, session, "And again").await.unwrap();
		let payers: Vec<_> = world
			.engine
			.calls
			.lock()
			.unwrap()
			.iter()
			.map(|call| call.payer == TurnPayer::Nobody)
			.collect();
		assert_eq!(payers, [true, true, false]);
	})
	.await;
}

/// A Personal Tenant whose one Model is paid by the ChatGPT plan of its person.
fn on_a_plan() -> (TenantState, AgentEngine) {
	let mut state = bare(TenantKind::Personal);
	let owner = state.tenant.owner_identity_id;
	state
		.registry
		.subscriptions
		.insert(Subscription::ChatgptPlan);
	let draft = ModelDraft {
		slug: "gpt-6.3-astra".into(),
		label: "Astra".into(),
		source: ModelSource::ChatgptPlan,
	};
	let model = state.save_model(owner, &draft, Utc::now()).unwrap();
	(state, AgentEngine::InternalModel { model_id: model.id })
}

fn lent() -> SystemModel {
	SystemModel {
		id: Uuid::new_v4(),
		label: "Aidash".into(),
		definition: keyless_model(),
	}
}

fn sign_out(state: &mut TenantState) {
	state.registry.subscriptions.clear();
}

async fn say_with(
	world: &World,
	outside: &mut OutsideTx,
	session: Uuid,
	engine: &AgentEngine,
) -> Result<ConfiguratorMessage> {
	let prompt = NewPrompt {
		prompt: "Hello".into(),
		selected_engine: Some(engine.clone()),
	};
	world
		.configurator()
		.say(
			outside,
			world.tenant,
			world.owner,
			session,
			prompt,
			&world.events,
		)
		.await
}

fn payers(world: &World) -> Vec<TurnPayer> {
	let calls = world.engine.calls.lock().unwrap();
	calls.iter().map(|call| call.payer.clone()).collect()
}

/// Clients send the engine of the session again with each prompt.
#[tokio::test]
async fn a_session_on_a_lost_plan_is_answered_by_the_deployments_model() {
	let (state, astra) = on_a_plan();
	let mut world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([says("One.")]);
		say_with(&world, outside, session, &astra).await.unwrap();
		world
			.repository
			.transact_tenant(outside, world.tenant, |state, _| {
				sign_out(state);
				Ok(())
			})
			.await
			.unwrap();
		let refused = say_with(&world, outside, session, &astra).await;
		assert!(
			matches!(refused, Err(Error::Conflict(_))),
			"no other engine"
		);

		world.system = Some(lent());
		let status = world
			.configurator()
			.status(outside, world.tenant, world.owner)
			.await
			.unwrap();
		assert_eq!(status.available_engines.len(), 1);
		assert_eq!(status.default_engine.unwrap().label, "Aidash");
		world.engine.plan([says("Two."), says("Three.")]);
		let answer = say_with(&world, outside, session, &astra).await.unwrap();
		assert_eq!(answer.body, "Two.");
		assert_eq!(payers(&world).last(), Some(&TurnPayer::Deployment));
		let kept = world.repository.conversation(session);
		assert_eq!(kept.session.selected_engine, Some(astra.clone()));

		// It goes back to the plan once that is connected again.
		world
			.repository
			.transact_tenant(outside, world.tenant, |state, _| {
				state
					.registry
					.subscriptions
					.insert(Subscription::ChatgptPlan);
				Ok(())
			})
			.await
			.unwrap();
		say_with(&world, outside, session, &astra).await.unwrap();
		assert_eq!(
			payers(&world).last(),
			Some(&TurnPayer::Subscription(Subscription::ChatgptPlan))
		);
	})
	.await;
}

#[rstest]
#[case::the_plan_wants_a_new_sign_in(fails(Error::Plan(Failure::NeedsReconnection)))]
#[case::the_plan_has_no_access_to_the_model(fails(Error::Plan(Failure::Ineligible)))]
#[case::nobody_pays(fails(Error::ProviderUnbound { provider: "chatgpt".into() }))]
#[case::the_seat_is_lost(renewed().while_it_answers(sign_out))]
#[tokio::test]
async fn a_plan_that_fails_before_the_first_answer_leaves_the_turn_to_the_deployment(
	#[case] failure: Reply,
) {
	let (state, astra) = on_a_plan();
	let mut world = World::of(state);
	world.system = Some(lent());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan([
			failure,
			uses([("skill_upsert", skill())]),
			says("It is there.").costing(9),
		]);
		let answer = say_with(&world, outside, session, &astra).await.unwrap();
		assert_eq!(answer.body, "It is there.");
		succeeded(&answer);
		assert_eq!(
			payers(&world),
			[
				TurnPayer::Subscription(Subscription::ChatgptPlan),
				TurnPayer::Deployment,
				TurnPayer::Deployment,
			]
		);
		let kept = world.repository.conversation(session);
		let turn = kept.messages.last().unwrap().turn.clone().unwrap();
		assert_eq!(turn.engine.as_deref(), Some("Aidash"));
		let spending = world.tenant().spending;
		assert_eq!(
			(spending.spent_nanocredits, spending.unknown_cost_calls),
			(0, 0)
		);
	})
	.await;
}

#[tokio::test]
async fn a_connection_that_is_lost_leaves_no_call_of_unknown_cost() {
	let state = paid(bare(TenantKind::Shared));
	let model_id = *state.registry.models.keys().next().unwrap();
	let mut world = World::of(state);
	world.system = Some(lent());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let provider = "openrouter".into();
		world
			.engine
			.plan([fails(Error::ProviderUnbound { provider }), says("Hello.")]);
		let engine = AgentEngine::InternalModel { model_id };
		let answer = say_with(&world, outside, session, &engine).await.unwrap();
		assert_eq!(answer.body, "Hello.");
		let included = Spending {
			included_calls: 1,
			..Spending::default()
		};
		assert_eq!(world.tenant().spending, included);
	})
	.await;
}

/// What an engine has done or said stays its own, and other failures are told.
#[rstest]
#[case::after_a_tool([uses([("skill_upsert", skill())]), fails(Error::Plan(Failure::NeedsReconnection))])]
#[case::after_a_word([fails(Error::Plan(Failure::NeedsReconnection)).in_chunks(["Well"])])]
#[case::for_another_reason([fails(Error::InferenceStalled)])]
#[tokio::test]
async fn nobody_takes_over_a_turn_that_has_begun(#[case] replies: impl IntoIterator<Item = Reply>) {
	let (state, astra) = on_a_plan();
	let mut world = World::of(state);
	world.system = Some(lent());
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		world.engine.plan(replies);
		let answer = say_with(&world, outside, session, &astra).await.unwrap();
		assert!(answer.body.contains("stopped early"), "{}", answer.body);
		assert!(!payers(&world).contains(&TurnPayer::Deployment));
	})
	.await;
}

#[tokio::test]
async fn an_external_agent_without_its_account_is_replaced_as_well() {
	let mut state = bare(TenantKind::Personal);
	let signed_in = Subscription::ExternalAgent(Harness::ClaudeCode);
	state.registry.subscriptions.insert(signed_in);
	let mut world = World::of(state);
	world.runs_agents = true;
	world.system = Some(lent());
	let engine = AgentEngine::ExternalAcp {
		harness: Harness::ClaudeCode,
		model: None,
		connection_id: None,
	};
	OutsideTx::test_root(async |outside| {
		let session = world.open(outside).await;
		let provider = "claude_code".into();
		world
			.engine
			.plan([fails(Error::ProviderUnbound { provider }), says("Hello.")]);
		let answer = say_with(&world, outside, session, &engine).await.unwrap();
		assert_eq!(answer.body, "Hello.");
		assert_eq!(
			payers(&world),
			[TurnPayer::Subscription(signed_in), TurnPayer::Deployment]
		);
	})
	.await;
}

/// The Registry does not know the deployment's Model, so no Agent and no Run can be given it.
#[tokio::test]
async fn nothing_but_the_configurator_reaches_the_deployments_model() {
	let mut world = World::of(shared());
	let system = lent();
	let model_id = system.id;
	world.system = Some(system);
	let state = world.tenant();
	let engine = AgentEngine::InternalModel { model_id };
	let admitted = state
		.registry
		.admit_engine(&state.tenant, state.offering, None, &engine);
	assert!(matches!(admitted, Err(Error::NotFound(_))));
	OutsideTx::test_root(async |outside| {
		let agent = json!({"name": "A", "instructions": "Go", "engine": engine});
		let answer = world.tool(outside, "agent_upsert", agent).await;
		assert!(failed(&answer).contains("Not found"));
		assert_eq!(payers(&world)[0], TurnPayer::Deployment);
	})
	.await;
}

#[tokio::test]
async fn without_an_engine_a_person_is_asked_to_connect_one() {
	let world = World::of(bare(TenantKind::Personal));
	OutsideTx::test_root(async |outside| {
		let status = async |outside: &mut OutsideTx| {
			world
				.configurator()
				.status(outside, world.tenant, world.owner)
				.await
				.unwrap()
		};
		let empty = status(outside).await;
		assert_eq!(
			empty,
			Status {
				ready: false,
				bootstrap_required: true,
				tenant_kind: TenantKind::Personal,
				available_engines: Vec::new(),
				default_engine: None,
			}
		);
		let answer = world.turn(outside, "Make me an Agent", []).await;
		assert_eq!(answer.author_kind, AuthorKind::System);
		assert_eq!(answer.action_cards, [ActionCard::BootstrapConnection]);

		let answer = world.turn(outside, "/model", []).await;
		assert_eq!(answer.body, "There are no models yet.");

		let owner = world.owner;
		world
			.repository
			.transact_tenant(outside, world.tenant, |state, now| {
				state.register_model(owner, "Local".into(), keyless_model(), None, now)
			})
			.await
			.unwrap();
		assert!(status(outside).await.ready);
	})
	.await;
}

/// An External Agent runs its own loop. Its tools, its record and its events are the same.
#[tokio::test]
async fn an_external_agent_answers_with_the_same_tools() {
	let mut state = bare(TenantKind::Personal);
	let signed_in = Subscription::ExternalAgent(Harness::ClaudeCode);
	state.registry.subscriptions.insert(signed_in);
	let mut world = World::of(state);
	OutsideTx::test_root(async |outside| {
		let status = world
			.configurator()
			.status(outside, world.tenant, world.owner)
			.await
			.unwrap();
		assert!(
			status.bootstrap_required,
			"nothing here runs External Agents"
		);

		world.runs_agents = true;
		let answer = world
			.turn(
				outside,
				"Write a Skill",
				[
					uses([("skill_upsert", skill())]).in_chunks(["On ", "it."]),
					says("Done.").in_chunks(["Done."]),
				],
			)
			.await;
		assert_eq!(answer.body, "On it.\n\nDone.");
		succeeded(&answer);
		assert_eq!(answer.diffs.len(), 1);
		assert_eq!(
			world.engine.calls.lock().unwrap()[0].payer,
			TurnPayer::Subscription(signed_in)
		);
		let told = world.engine.asked.lock().unwrap()[0].instructions.clone();
		assert!(
			told.ends_with("The person says now:\nWrite a Skill"),
			"{told}"
		);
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
	let state = paid(bare(TenantKind::Shared));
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
		let prompt = NewPrompt {
			prompt: "Invite an administrator".into(),
			selected_engine: None,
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
