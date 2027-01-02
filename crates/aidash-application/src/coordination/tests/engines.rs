//! Which Agents a Task starts with, what executes each Run, and the log of what it did.
use super::*;
use crate::{
	registry::{AgentDraft, INFERENCE, Payer},
	test_support::connect_model,
};
use aidash_domain::{
	HarnessKind, RunKind,
	duties::{Definition, Delivery, EventInput},
	egress::AllowedHosts,
	external_agent::Harness,
	identity::Principal,
	run_activity::{ActivityUsage, NewActivity, RunActivityKind},
};
use rstest::rstest;
use serde_json::Map;

/// The first version of an Agent, or its next one.
fn save_agent(ws: &mut WorkspaceState, name: &str, engine: AgentEngine) -> AgentRef {
	let owner = ws.tenant.owner_identity_id;
	let version = ws.registry.agents.len() as i64;
	let draft = AgentDraft {
		base_image: None,
		name: name.into(),
		description: String::new(),
		instructions: "Do your part.".into(),
		engine,
		skill_ids: Vec::new(),
		plugin_ids: Vec::new(),
		removed_default_tools: BTreeSet::new(),
	};
	let at = NOW + Duration::seconds(version);
	in_tenant(ws, NOW, |tenant| tenant.save_agent(owner, draft, at)).unwrap()
}

fn claude_code(connection_id: ConnectionId) -> AgentEngine {
	AgentEngine::ExternalAcp {
		harness: Harness::ClaudeCode,
		model: Some("claude-opus-5".into()),
		connection_id: Some(connection_id),
	}
}

fn local(ws: &WorkspaceState) -> AgentEngine {
	let model_id = *ws
		.registry
		.models
		.iter()
		.find(|(_, model)| model.connection_id.is_none())
		.unwrap()
		.0;
	AgentEngine::InternalModel { model_id }
}

/// A Duty pins the reviewed roster even when a newer Agent exists.
#[test]
fn ordinary_tasks_default_to_offered_agents_but_duties_use_the_reviewed_counts() {
	let (mut ws, _) = participants(1, NOW);
	ws.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = ws.tenant.owner_identity_id;
	let engine = local(&ws);
	let writer = save_agent(&mut ws, "Writer", engine.clone());
	let reader = ws.offered_agents()[0].definition.agent.clone();
	assert_eq!(reader.agent_id, "reader");
	let agents = |ws: &WorkspaceState, task: TaskId| ws.tasks[&task].agents.clone();

	let chosen = std::slice::from_ref(&writer);
	let at = |seconds| NOW + Duration::seconds(seconds);
	ws.start_task(task_of(&ws, owner), chosen, at(1)).unwrap();
	let next = ws.start_task(task_of(&ws, owner), &[], at(2)).unwrap();
	assert_eq!(
		agents(&ws, next),
		[reader.clone(), writer.clone()],
		"the choice for the last Task does not carry over"
	);

	let newer = save_agent(&mut ws, "Writer", engine);
	assert_eq!(newer.agent_id, writer.agent_id);
	let definition: Definition = serde_json::from_value(json!({
		"title": "Mail", "goal": "Read new mail",
		"roster":[{"agent":reader,"count":1},{"agent":writer,"count":2}],"initial_participants":3,"trigger": {"trigger_kind": "webhook", "trigger_config": {}}
	}))
	.unwrap();
	let duty = ws
		.draft_duty(Principal::Person(owner), definition.clone(), at(3))
		.unwrap();
	ws.enable_duty(owner, duty, &definition, at(3)).unwrap();
	let event = |key: &str| EventInput {
		external_event_key: key.into(),
		payload: json!({}),
	};
	ws.record_event(duty, event("one"), None, at(3)).unwrap();
	let Delivery::Started(started) = ws.deliver_duty(duty, &[], None, at(3)).unwrap() else {
		panic!("Task expected")
	};
	assert_eq!(
		ws.tasks[&started.task.id].discovery.starting,
		[reader.clone(), writer.clone(), writer.clone()],
		"keep both reviewed seats on the pinned version"
	);
	ws.stop_task(started.task.id, owner, at(3)).unwrap();

	in_tenant(&mut ws, at(4), |tenant| {
		tenant.remove_agent(owner, &writer.agent_id)?;
		tenant.remove_agent(owner, &reader.agent_id)
	})
	.unwrap();
	let refusal = ws
		.start_task(task_of(&ws, owner), &[], at(4))
		.unwrap_err()
		.words();
	assert!(refusal.contains("no Agent for this Workspace"), "{refusal}");
	ws.record_event(duty, event("two"), None, at(4)).unwrap();
	assert!(matches!(
		ws.deliver_duty(duty, &[], None, at(4)).unwrap(),
		Delivery::RetryAt(_)
	));
	let kept = ws.duties.events.last().unwrap();
	assert_eq!(
		kept.reason.as_deref(),
		Some("An initial Duty Agent is unavailable")
	);
}

/// The Goal judge runs on what the Task's Agents run on, whichever kind of engine that is.
#[test]
fn a_judge_takes_an_engine_of_the_task_that_works_and_stays_on_it() {
	let (mut ws, _) = participants(1, NOW);
	ws.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = ws.tenant.owner_identity_id;
	let key = connect(
		&mut ws,
		"anthropic",
		&["api.anthropic.com"],
		&[INFERENCE],
		NOW,
	);
	let (_, paid) = connect_model(&mut ws, NOW);
	let external = save_agent(&mut ws, "Coder", claude_code(key));
	let internal = save_agent(
		&mut ws,
		"Checker",
		AgentEngine::InternalModel { model_id: paid },
	);
	let task = ws
		.start_task(task_of(&ws, owner), &[external.clone(), internal], NOW)
		.unwrap();
	let run = ws.tasks[&task]
		.runs
		.values()
		.find(|run| run.agent() == external)
		.unwrap()
		.id;
	let auth = ws
		.acquire(task, run, "worker", Duration::hours(1), NOW)
		.unwrap();
	let kind =
		|ws: &WorkspaceState, id: RunId| ws.harness_kind(&ws.tasks[&task].runs[&id]).unwrap();
	assert_eq!(kind(&ws, run), HarnessKind::ClaudeCode);
	let payer = |ws: &WorkspaceState, id: RunId| {
		let Payer::Connection { destination, .. } = ws.payer(&ws.tasks[&task].runs[&id]).unwrap()
		else {
			panic!("a Connection pays")
		};
		destination
	};
	assert_eq!(payer(&ws, run), "api.anthropic.com");

	let engines = ws.tasks[&task].available.engines.clone();
	ws.submit(auth, submit("draft"), NOW).unwrap();
	let judge = judge(&mut ws, task).run_id;
	let first = engines.first().unwrap();
	let judging = |ws: &WorkspaceState| ws.engine(&ws.tasks[&task].runs[&judge]).unwrap();
	assert_eq!(judging(&ws), *first);

	let revoked = match first {
		AgentEngine::ExternalAcp { connection_id, .. } => connection_id.unwrap(),
		AgentEngine::InternalModel { model_id } => {
			ws.registry.models[model_id].connection_id.unwrap()
		}
	};
	in_tenant(&mut ws, NOW, |tenant| {
		tenant.revoke_connection(owner, revoked, NOW)
	})
	.unwrap();
	assert_eq!(
		judging(&ws),
		*engines.last().unwrap(),
		"the one that is left"
	);

	ws.stop_task(task, owner, NOW).unwrap();
	let state = &ws.tasks[&task];
	let learner = TaskRun::ready(
		Uuid::new_v4().into(),
		&state.task,
		RunKind::Dreaming,
		crate::registry::host_agent(crate::registry::DREAMING),
		NOW,
	);
	assert!(
		matches!(ws.engine(&learner), Ok(AgentEngine::InternalModel { .. })),
		"no External Agent learns from a Task"
	);
}

fn step(kind: RunActivityKind, label: &str) -> NewActivity {
	NewActivity {
		kind,
		label: label.into(),
		status: None,
		started_at: NOW,
		finished_at: Some(NOW + Duration::seconds(3)),
		usage: ActivityUsage {
			input_tokens: Some(1_200),
			output_tokens: Some(80),
			cost_nanocredits: Some(45),
			source_bytes_read: 98_304,
		},
		payload: Map::new(),
	}
}

#[tokio::test]
async fn the_steps_of_a_run_are_numbered_over_all_transactions() {
	OutsideTx::test_root(async |outside| {
		let (ws, runs) = participants(2, NOW);
		let task = runs[0].task_id;
		let store = MemoryRepository::new(ws);
		for (auth, label) in [
			(runs[0], "Read a"),
			(runs[1], "Read b"),
			(runs[0], "Read c"),
		] {
			store
				.transact(outside, auth.workspace_id, |ws, _| {
					ws.record_activity(task, auth.run_id, step(RunActivityKind::SourceRead, label))
				})
				.await
				.unwrap();
		}
		let ws = store.snapshot();
		let steps: Vec<_> = ws.tasks[&task]
			.activities
			.iter()
			.map(|step| (step.run_id, step.sequence, step.label.as_str()))
			.collect();
		assert_eq!(
			steps,
			[
				(runs[0].run_id, 0, "Read a"),
				(runs[1].run_id, 0, "Read b"),
				(runs[0].run_id, 1, "Read c"),
			]
		);
		assert_eq!(
			ws.tasks[&task].activities[0].harness_kind,
			HarnessKind::InternalModel
		);
	})
	.await;
}

/// The words of a step can name where a credential is kept. It is recorded without that place.
#[rstest]
#[case::label("git diff ../profile/api.rs", None, json!({}), "git diff [REDACTED]", json!({}))]
#[case::status("Edit", Some("wrote /profile/api"), json!({}), "Edit", json!({}))]
#[case::payload(
	"Edit",
	Some("completed"),
	json!({"path": "../../profile/api.rs", "exit_code": 1}),
	"Edit",
	json!({"path": "[REDACTED]", "exit_code": 1})
)]
#[case::nested(
	"Edit",
	Some("completed"),
	json!({"files": [{"/run/secrets/a": 1}]}),
	"Edit",
	json!({"files": [{"[REDACTED]": 1}]})
)]
#[case::nothing_to_read("\u{7}", None, json!({}), "tool_step", json!({}))]
fn a_step_is_never_lost_over_its_wording(
	#[case] label: &str,
	#[case] status: Option<&str>,
	#[case] payload: serde_json::Value,
	#[case] shown_label: &str,
	#[case] shown_payload: serde_json::Value,
) {
	let (mut ws, runs) = participants(1, NOW);
	let (task, run) = (runs[0].task_id, runs[0].run_id);
	let new = NewActivity {
		status: status.map(str::to_owned),
		payload: payload.as_object().unwrap().clone(),
		..step(RunActivityKind::ToolCall, label)
	};
	ws.record_activity(task, run, new).unwrap();
	let recorded = &ws.tasks[&task].activities[0];
	assert_eq!(
		(
			recorded.label.as_str(),
			serde_json::Value::Object(recorded.payload.clone())
		),
		(shown_label, shown_payload)
	);
	assert_eq!(
		recorded.status,
		status.map(|status| status.replace("/profile/api", "[REDACTED]"))
	);
	assert_eq!(
		(
			recorded.finished_at,
			recorded.input_tokens,
			recorded.output_tokens,
			recorded.cost_nanocredits,
			recorded.source_bytes_read
		),
		(
			Some(NOW + Duration::seconds(3)),
			Some(1_200),
			Some(80),
			Some(45),
			98_304
		)
	);
}

#[test]
fn a_subscription_does_not_open_vendor_hosts_in_the_workspace_proxy() {
	let (mut ws, auths) = participants(1, NOW);
	let auth = auths[0];
	ws.workspace.network = AllowedHosts::none();
	assert_eq!(ws.allowed_hosts(auth, NOW).unwrap(), AllowedHosts::none());

	let agent = ws.participant(auth, NOW).unwrap().agent();
	let runs_on = |ws: &mut WorkspaceState, connection_id| {
		std::sync::Arc::make_mut(&mut ws.registry)
			.agents
			.get_mut(&agent)
			.unwrap()
			.definition
			.engine = AgentEngine::ExternalAcp {
			harness: Harness::ClaudeCode,
			model: None,
			connection_id,
		};
		ws.allowed_hosts(auth, NOW).unwrap()
	};
	// Both API-key and subscription model requests go through the Egress gateway, never the
	// Workspace's public-host proxy.
	let paid = runs_on(&mut ws, Some(Uuid::from_u128(77).into()));
	assert_eq!(paid, AllowedHosts::none());
	let subscribed = runs_on(&mut ws, None);
	assert_eq!(subscribed, AllowedHosts::none());
	assert!(!subscribed.permits("api.anthropic.com", true));
	assert!(!subscribed.permits("example.com", true));
}
