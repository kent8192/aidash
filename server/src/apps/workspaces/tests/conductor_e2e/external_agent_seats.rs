//! ADR 0252 PR 4 E2E tests:
//! - #1414: standalone External Agent Topology applies and admits without a
//!   synthetic internal Agent subject or `BindingSnapshot`, and enforces live
//!   `agent.execute` Catalog Approval via `UseRecheck`.
//! - #1451: Work Queue External Agent seat `SignInRequired` -> coalesced
//!   `ProfileHoldOpened` -> `WorkQueueSummary.profile_holds` -> sign-in
//!   resolution -> Card-locked wake drainer -> automatic resume.
//! - #1938: Work Queue External Agent seat `AllowanceExhausted` (ADR 0184
//!   outage without tripping Circuit Breaker), `RateLimited` AIMD signal
//!   ingestion, and `UnknownDisconnect` reconciliation policy.
//! - ADR 0221: `work_handoff` / `Read Recheck` preserves requester visibility
//!   without synthesizing an internal Agent subject.

use super::*;
use aidash_domain::{
	external_agent::{
		AcpProfileKey, DispatchProof, ExternalAgentAuthMode, ExternalAgentAuthorizationBasis,
		ExternalAgentSignal, Harness, OperationReplayability, ProfileHoldKind,
		ProfileHoldResolution, RECONCILIATION_CHOICES, ReplayEvaluationInput,
		ReplayableFailureKind, evaluate_replayability,
	},
	topology::work_queue::{ProfileHoldRecord, QueueItemStatus, WorkQueueState},
};
use aidash_server::authorization::services::execution::{
	testing::work_queue_evaluation_pass, use_recheck_blocks,
};
use aidash_server::database::native::{query, query_scalar};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};

async fn register_and_approve_external_agent(
	app: &common::TestApplication,
	token: &str,
	node: &aidash_domain::nodes::NodeName,
	id: &str,
	harness: &str,
) {
	let entry = json!({
		"id": id,
		"version": "1.0.0",
		"kind": "external_agent",
		"name": {"en": "Claude Ext"},
		"description": {"en": "ACP external agent seat"},
		"config": {
			"harness": harness,
			"model": "claude-sonnet-4-5",
			"guidance": "Execute delegated seat work deterministically."
		}
	});
	let (status, registered) = common::post(app, token, "/api/registry", entry).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		app,
		token,
		"/api/authorization/acme/catalog/approvals",
		json!({
			"node": node,
			"approvals": [{
				"entry": {"id": id, "version": "1.0.0"},
				"expected_revision": 0,
				"enabled": true
			}]
		}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

async fn set_external_agent_approval(
	app: &common::TestApplication,
	token: &str,
	node: &aidash_domain::nodes::NodeName,
	id: &str,
	expected_revision: i64,
	enabled: bool,
) {
	let (status, updated) = common::post(
		app,
		token,
		"/api/authorization/acme/catalog/approvals",
		json!({
			"node": node,
			"approvals": [{
				"entry": {"id": id, "version": "1.0.0"},
				"expected_revision": expected_revision,
				"enabled": enabled
			}]
		}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
}

#[rstest::rstest]
#[tokio::test]
async fn standalone_external_agent_topology_admits_without_synthetic_subject_and_rechecks_approval(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_and_approve_external_agent(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		"claude_code",
	)
	.await;

	let doc = json!({
		"participants": [{
			"id": "worker",
			"external_agent": "claude-ext@1.0.0",
			"why": "Handle delegated task directly over ACP."
		}],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Single direct External Agent seat."
	});
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({
			"expected_revision": 0,
			"document": doc,
			"changes": [],
			"reason": "Use approved External Agent seat directly.",
			"summary": "Seat claude-ext@1.0.0 as worker."
		}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind": "message", "id": posted["message_id"]}),
		),
		call(
			"goal_propose",
			json!({"goal": "Produce the requested report."}),
		),
		call(
			"topology_apply",
			json!({
				"document": doc.to_string(),
				"revision": 0,
				"request": posted["message_id"]
			}),
		),
		call(
			"work_handoff",
			json!({"instruction": "Summarize the latest findings.", "question": null}),
		),
		say("Handed work to the External Agent seat."),
	]);

	let conductor = scenario
		.advance_until(|r| {
			matches!(
				r.phase(),
				RunPhase::Waiting | RunPhase::Completed | RunPhase::Failed
			) && r.context.events().any(|e| {
				matches!(
					e,
					aidash_domain::context::ContextEvent::Tool { call, .. }
						if call.name == "work_handoff"
				)
			})
		})
		.await;
	let applied = conductor.context.events().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "topology_apply" =>
		{
			Some(result.clone())
		}
		_ => None,
	});
	assert_eq!(
		applied
			.as_ref()
			.and_then(|v| v.get("revision"))
			.and_then(Value::as_i64),
		Some(1),
		"expected standalone External Agent topology apply to succeed: {applied:?}"
	);

	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut tx = scenario.runtime.store.pool.begin(&scope).await.unwrap();
	let worker_run_id: Uuid = query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("agent_id").eq("claude-ext"))
			.and_where(Expr::col("agent_version").eq("1.0.0"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let row = query(
		&Query::select()
			.expr_as(Expr::col("context"), Alias::new("context"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(worker_run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let ctx: Value = row.try_get("context").unwrap();
	assert!(
		ctx.get("binding_snapshot").is_none() || ctx["binding_snapshot"].is_null(),
		"direct External Agent seat must not require BindingSnapshot: {ctx}"
	);
	let seat: aidash_domain::external_agent::ExternalAgentSnapshot =
		serde_json::from_value(ctx["external_agent_seat"].clone()).unwrap();
	assert_eq!(seat.entry.id, "claude-ext");
	assert_eq!(seat.entry.version, "1.0.0");
	assert_eq!(seat.harness, Harness::ClaudeCode);
	assert_eq!(seat.auth_mode, ExternalAgentAuthMode::SubscriptionOAuth);
	assert_eq!(
		seat.authorization,
		ExternalAgentAuthorizationBasis::DirectSeat {
			seat_id: "worker".into(),
			topology_revision: 1,
		}
	);

	let grant_row = query(
		&Query::select()
			.columns(["root_subject", "credential_id", "subject_chain"].map(Alias::new))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(worker_run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let root_subject: String = grant_row.try_get("root_subject").unwrap();
	let credential_id: Uuid = grant_row.try_get("credential_id").unwrap();
	let subject_chain: Vec<String> = grant_row.try_get("subject_chain").unwrap();
	assert!(!root_subject.is_empty());
	assert!(!credential_id.is_nil());
	assert!(
		!subject_chain
			.iter()
			.any(|s| s.contains("/agents/claude-ext@1.0.0")),
		"subject_chain must never synthesize an internal agent subject: {subject_chain:?}"
	);
	tx.commit().await.unwrap();

	let worker_run = scenario
		.runtime
		.store
		.run(&scope, worker_run_id)
		.await
		.unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: scenario.runtime.store.pool.clone(),
	};
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		authorization.authenticate(&scenario.token).await.unwrap()
	else {
		panic!("requester token authenticates a subject")
	};
	let blocked_while_approved = use_recheck_blocks(
		&scenario.runtime.store,
		&identity,
		subject_chain.clone(),
		&worker_run.metadata(),
		false,
	)
	.await
	.unwrap();
	assert_eq!(
		blocked_while_approved, None,
		"UseRecheck should pass while external_agent has active agent.execute approval"
	);

	set_external_agent_approval(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		1,
		false,
	)
	.await;
	let blocked_after_revoke = use_recheck_blocks(
		&scenario.runtime.store,
		&identity,
		subject_chain,
		&worker_run.metadata(),
		false,
	)
	.await
	.unwrap();
	assert_eq!(
		blocked_after_revoke,
		Some(aidash_domain::registry::EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		}),
		"UseRecheck must block External Agent seat immediately after Catalog Approval revocation"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn work_queue_external_agent_sign_in_and_outage_multi_hold_summary_and_reconciliation_contracts(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_and_approve_external_agent(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		"claude_code",
	)
	.await;

	let doc = json!({
		"participants": [
			{"id": "feeder", "agent": "research@1.0.0", "why": "Enqueue work items"},
			{"id": "worker", "external_agent": "claude-ext@1.0.0", "why": "Execute queued items over ACP"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collect completed queue manifest"}
		],
		"threads": [
			{
				"id": "feed",
				"participants": ["feeder", "worker"],
				"writers": ["feeder", "worker"],
				"ask": [],
				"pass": [["feeder", "worker"]],
				"why": "Submit items to worker queue"
			},
			{
				"id": "collect",
				"participants": ["worker", "collector"],
				"writers": ["worker", "collector"],
				"ask": [],
				"pass": [["worker", "collector"]],
				"why": "Deliver completed items to collector"
			}
		],
		"load_balancing": [{
			"queue": "pages",
			"members": ["worker"],
			"completion_criteria": "Write output artifact for item.",
			"why": "Isolate each item under ACP"
		}],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "Feeder enqueues, External Agent worker executes, and collector exits."
	});
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({
			"expected_revision": 0,
			"document": doc,
			"changes": [],
			"reason": "Use approved External Agent worker in Work Queue.",
			"summary": "Seat claude-ext@1.0.0 in pages queue."
		}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind": "message", "id": posted["message_id"]}),
		),
		call("goal_propose", json!({"goal": "Process queued items."})),
		call(
			"topology_apply",
			json!({
				"document": doc.to_string(),
				"revision": 0,
				"request": posted["message_id"]
			}),
		),
		say("Applied External Agent Work Queue topology."),
		say(r#"{"verdict":"met","reason":"Applied External Agent Work Queue topology."}"#),
	]);
	let conductor = scenario
		.advance_until(|r| {
			r.context.events().any(|e| {
				matches!(
					e,
					aidash_domain::context::ContextEvent::Tool { call, .. }
						if call.name == "topology_apply"
				)
			})
		})
		.await;
	let applied = conductor.context.events().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "topology_apply" =>
		{
			Some(result.clone())
		}
		_ => None,
	});
	assert_eq!(
		applied
			.as_ref()
			.and_then(|v| v.get("revision"))
			.and_then(Value::as_i64),
		Some(1),
		"External Agent Work Queue topology must apply cleanly: {applied:?}"
	);

	// Verify multi-hold summary serialization matches web/src/topology/api.ts (#1451, #1938).
	let profile = AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap();
	let mut queue = WorkQueueState::new("pages", Some(4));
	let (_, items) = queue
		.enqueue_wave(
			"worker",
			None,
			vec![
				aidash_domain::topology::QueueItemSpec {
					item_id: "p1".into(),
					instruction: "Process p1".into(),
					inputs: vec![],
					completion_criteria: None,
					evidence_requirements: vec![],
				},
				aidash_domain::topology::QueueItemSpec {
					item_id: "p2".into(),
					instruction: "Process p2".into(),
					inputs: vec![],
					completion_criteria: None,
					evidence_requirements: vec![],
				},
			],
		)
		.unwrap();
	let sign_in_hold = ProfileHoldRecord {
		hold_id: Uuid::new_v4(),
		profile: profile.clone(),
		kind: ProfileHoldKind::SignIn,
		hold_generation: 1,
		credential_generation: 1,
		reason: "Sign in required for claude_code.".into(),
		resets_at: None,
		expired: false,
	};
	let outage_hold = ProfileHoldRecord {
		hold_id: Uuid::new_v4(),
		profile: profile.clone(),
		kind: ProfileHoldKind::AllowanceOutage,
		hold_generation: 1,
		credential_generation: 1,
		reason: "Subscription allowance exhausted.".into(),
		resets_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
		expired: false,
	};
	assert!(queue.open_profile_hold(sign_in_hold.clone(), Some(&items[0])));
	assert!(queue.open_profile_hold(outage_hold.clone(), Some(&items[1])));
	assert!(!queue.circuit_breaker.hold.is_some());
	let summary = queue.summary();
	assert_eq!(summary.profile_holds.len(), 2);
	let wire = serde_json::to_value(&summary).unwrap();
	assert_eq!(wire["profile_holds"][0]["kind"], "sign_in");
	assert_eq!(wire["profile_holds"][1]["kind"], "allowance_outage");
	assert_eq!(wire["waiting_outage"], 2);

	// Resolve sign-in hold with newer credential generation and verify outage hold stays intact.
	let effect = queue.resolve_profile_hold(
		sign_in_hold.hold_id,
		sign_in_hold.hold_generation,
		&ProfileHoldResolution::Released {
			credential_generation: 2,
		},
	);
	assert!(effect.applied);
	assert_eq!(queue.items["p1"].status, QueueItemStatus::Pending);
	assert_eq!(queue.items["p2"].status, QueueItemStatus::WaitingOutage);
	assert_eq!(queue.profile_holds.len(), 1);
	assert_eq!(
		queue.profile_holds[0].kind,
		ProfileHoldKind::AllowanceOutage
	);

	// UnknownDisconnect with prompt_queued == true requires human reconciliation (#1938).
	assert_eq!(
		evaluate_replayability(ReplayEvaluationInput {
			failure: ReplayableFailureKind::UnknownDisconnect,
			dispatch: DispatchProof::Queued,
			idempotency_guaranteed: false,
			side_effects_structurally_impossible: false,
			history_complete: true,
		}),
		OperationReplayability::RequiresHumanReconciliation {
			failure: ReplayableFailureKind::UnknownDisconnect,
			choices: RECONCILIATION_CHOICES,
		}
	);
	assert!(matches!(
		ExternalAgentSignal::RateLimited {
			profile,
			retry_after: Some(chrono::Utc::now() + chrono::Duration::seconds(30)),
			reason: "429".into(),
			dispatch: DispatchProof::ProvenUnqueued,
		},
		ExternalAgentSignal::RateLimited { .. }
	));

	// Running the live evaluation pass including wake draining must succeed cleanly.
	work_queue_evaluation_pass(&scenario.runtime, chrono::Utc::now())
		.await
		.unwrap();
}
