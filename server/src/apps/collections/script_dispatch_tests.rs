//! Who may send and who may end a Script tool call when two workers hold it
//! (#1657 d18): one ending stands, and an ended call is never sent. The same
//! goes for two repeats of a keyed request. And whose approval lets a running
//! command call the App API.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::repository::request_keys::{self, Claim, RequestKey};
use super::tests::{TestEnv, full_policy};
use crate::apps::execution::repositories::tools::script::{
	CommandCredential, admit_app_api, issue_command_credential, settlement,
};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::registry::repositories::script_tools::{
	Dispatch, Ending, InvocationStatus, NewInvocation, get_invocation, mark_dispatched,
	start_invocation,
};
use crate::database::fixture::PoolFixture as _;
use crate::database::{run_owner, run_root};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::tool::script::ScriptReplay;
use chrono::Utc;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const TENANT: &str = "acme";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
	/// A worker sends the command.
	Send,
	/// A worker finds that the call may not start.
	Refuse,
	/// The Run ends, or the Runner says how the command ended.
	End,
}

#[rstest]
#[case::sent_twice(&[Step::Send, Step::Send], InvocationStatus::Running, &["first", "repeated"])]
#[case::refused_after_another_sent(&[Step::Send, Step::Refuse], InvocationStatus::Running, &["first", "kept"])]
#[case::sent_after_a_refusal(&[Step::Refuse, Step::Send], InvocationStatus::Refused, &["ended", "over"])]
#[case::sent_after_the_run_ended(&[Step::End, Step::Send], InvocationStatus::Cancelled, &["ended", "over"])]
#[case::refused_after_the_run_ended(&[Step::End, Step::Refuse], InvocationStatus::Cancelled, &["ended", "kept"])]
#[tokio::test]
async fn one_worker_decides_what_becomes_of_a_call(
	#[from(database)] database: DatabaseFuture,
	#[case] steps: &[Step],
	#[case] status: InvocationStatus,
	#[case] expected: &[&str],
) {
	let env = TestEnv::new(database.await).await;
	let (node, _) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let pool = &env.federation.store.pool;
	let id = Uuid::now_v7();
	let input = json!({});
	pool.scoped(&scope, async |tx| {
		start_invocation(
			&mut **tx,
			NewInvocation {
				id,
				tenant: TENANT,
				node: &node,
				tool_id: "report",
				tool_version: "1.0.0",
				run_id: None,
				task_id: None,
				duty_id: None,
				caller_kind: "browser_session",
				caller_subject: "alice",
				parent_invocation_id: None,
				input: &input,
				idempotency_key: None,
				replay: ScriptReplay::Unsafe,
				started_at: Utc::now(),
			},
		)
		.await
	})
	.await
	.unwrap();
	let mut seen = vec![];
	for step in steps {
		seen.push(
			pool.scoped(&scope, async |tx| {
				let tx = &mut **tx;
				Ok(match step {
					Step::Send => match mark_dispatched(tx, TENANT, id, Utc::now()).await? {
						Dispatch::First => "first",
						Dispatch::Repeated => "repeated",
						Dispatch::Ended(record) => {
							assert_eq!(record.status, status);
							"over"
						}
					},
					Step::Refuse => {
						match settlement::refuse_unsent(tx, TENANT, id, "gone").await? {
							Some(_) => "ended",
							None => "kept",
						}
					}
					Step::End => {
						let ending = Ending::without_output(InvocationStatus::Cancelled, None);
						match settlement::end(tx, TENANT, id, ending).await? {
							Some(_) => "ended",
							None => "kept",
						}
					}
				})
			})
			.await
			.unwrap(),
		);
	}
	assert_eq!(seen, expected);
	let stored = pool
		.scoped(&scope, async |tx| {
			get_invocation(&mut **tx, TENANT, id).await
		})
		.await
		.unwrap()
		.unwrap();
	assert_eq!(stored.status, status);
	// An ended call was never sent, so nobody waits for the Runner about it.
	assert_eq!(stored.dispatched_at.is_some(), steps[0] == Step::Send);
}

/// Two repeats of a model question whose first attempt ended without an answer
/// both find it over. Only one of them may ask again.
#[rstest]
#[tokio::test]
async fn a_repeat_waits_for_an_earlier_repeat_of_the_same_request(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, _) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let pool = &env.federation.store.pool;
	let key = RequestKey {
		id: Uuid::now_v7(),
		digest: "asked".into(),
	};
	let claim_and_keep = async |attempt: &str, held: std::time::Duration| {
		pool.scoped(&scope, async |tx| {
			let tx = &mut **tx;
			let claim = request_keys::claim(tx, TENANT, &node, &key).await?;
			tokio::time::sleep(held).await;
			request_keys::keep(tx, TENANT, key.id, json!(attempt)).await?;
			Ok(claim)
		})
		.await
		.unwrap()
	};
	let none = std::time::Duration::ZERO;
	assert_eq!(claim_and_keep("first", none).await, Claim::New);
	let held = std::time::Duration::from_millis(500);
	let (one, two) = tokio::join!(claim_and_keep("a", held), claim_and_keep("b", held));
	let first = || Claim::Repeated(Some(json!("first")));
	let after = |attempt: &str| Claim::Repeated(Some(json!(attempt)));
	assert!(
		(one == first() && two == after("a")) || (two == first() && one == after("b")),
		"{one:?} {two:?}"
	);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Maker {
	/// A built-in app bundles the tool.
	BuiltIn,
	/// A Marketplace app bundles the tool.
	Marketplace,
	/// The Tenant registered the tool.
	Tenant,
}

/// What an approval row on the Node names.
#[derive(Debug, Clone, Copy)]
enum Decided {
	App(bool),
	Tool(bool),
}

/// The Script tool `count-rows` a built-in app's release bundles.
fn count_rows(env: &TestEnv) -> aidash_domain::registry::Entry {
	let manifest = serde_json::from_value(json!({
		"schema_version": 1, "id": "aidash.board", "version": "1.0.0", "name": "Board",
		"source": "builtin", "entry": "server.ts", "settings_schema": {"type": "object"},
		"bundled_tools": [{
			"name": "count-rows", "runtime": "python", "entry": "tools/count.py",
			"declared_effects": ["records:write"],
			"examples": [{"name": "refuses", "input": {}, "expected_error": "node"}],
		}],
	}))
	.unwrap();
	aidash_application::apps::bundled_tool_entries(
		&manifest,
		env.federation.config.deployment.as_str(),
		|_| Some("raise SystemExit('node')".into()),
	)
	.unwrap()
	.remove(0)
}

/// Registers `app` with the tool it bundles.
async fn register(env: &TestEnv, app: &str, tool: &aidash_domain::registry::Entry) {
	for (id, kind, metadata) in [
		(
			app,
			"app",
			json!({"id": app, "version": "1.0.0", "kind": "app", "name": {"en": "Board"},
				"description": {"en": "Fixture"}, "config": {}}),
		),
		(
			tool.id.as_str(),
			"tool",
			serde_json::to_value(tool).unwrap(),
		),
	] {
		sqlx::query(
			"INSERT INTO registry (tenant, id, version, kind, metadata) \
			 VALUES ($1, $2, '1.0.0', $3, $4)",
		)
		.bind(TENANT)
		.bind(id)
		.bind(kind)
		.bind(&metadata)
		.execute(env.driver())
		.await
		.unwrap();
	}
}

/// A command may call the App API as long as the rule that admitted its tool
/// holds: a bundled tool follows its app (#1657 d30).
#[rstest]
#[case::built_in(Maker::BuiltIn, &[], true)]
#[case::app_not_approved(Maker::Marketplace, &[], false)]
#[case::app_approved(Maker::Marketplace, &[Decided::App(true)], true)]
#[case::app_withdrawn(Maker::Marketplace, &[Decided::App(false)], false)]
#[case::tool_withdrawn_beside_its_app(Maker::Marketplace, &[Decided::App(true), Decided::Tool(false)], false)]
#[case::own_tool_not_approved(Maker::Tenant, &[], false)]
#[case::own_tool_approved(Maker::Tenant, &[Decided::Tool(true)], true)]
#[case::own_tool_withdrawn(Maker::Tenant, &[Decided::Tool(false)], false)]
#[tokio::test]
async fn a_running_command_keeps_what_its_tools_approval_gives(
	#[from(database)] database: DatabaseFuture,
	#[case] maker: Maker,
	#[case] decided: &[Decided],
	#[case] admitted: bool,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let (thread, run) = env.seed_run(TENANT, &node, &alice).await;
	let app = match maker {
		Maker::BuiltIn => "aidash.board",
		Maker::Marketplace | Maker::Tenant => "acme.board",
	};
	let mut tool = count_rows(&env);
	tool.id = format!("{app}.count-rows");
	let transport = tool.config["transport"].as_object_mut().unwrap();
	if maker == Maker::Tenant {
		transport.remove("bundled_app");
	} else {
		transport["bundled_app"]["id"] = json!(app);
	}
	register(&env, app, &tool).await;
	for decision in decided {
		let (id, enabled) = match decision {
			Decided::App(enabled) => (app, enabled),
			Decided::Tool(enabled) => (tool.id.as_str(), enabled),
		};
		sqlx::query(
			"INSERT INTO authorization_catalog \
			 (tenant, node, entry_id, entry_version, enabled, carry_over, scope, revision) \
			 VALUES ($1, $2, $3, '1.0.0', $4, false, 'node', 1)",
		)
		.bind(TENANT)
		.bind(&node)
		.bind(id)
		.bind(enabled)
		.execute(env.driver())
		.await
		.unwrap();
	}
	let store = &env.federation.store;
	let invocation = Uuid::now_v7();
	let input = json!({});
	store
		.pool
		.scoped(&TenancyScope::tenant(TENANT).unwrap(), async |tx| {
			start_invocation(
				&mut **tx,
				NewInvocation {
					id: invocation,
					tenant: TENANT,
					node: &node,
					tool_id: &tool.id,
					tool_version: "1.0.0",
					run_id: Some(run.id),
					task_id: Some(run.task_id),
					duty_id: None,
					caller_kind: "agent",
					caller_subject: "alice",
					parent_invocation_id: None,
					input: &input,
					idempotency_key: None,
					replay: ScriptReplay::Unsafe,
					started_at: Utc::now(),
				},
			)
			.await
		})
		.await
		.unwrap();
	let space: Uuid = sqlx::query_scalar("SELECT scratch_space_id FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(env.driver())
		.await
		.unwrap();
	let answer = run_owner(run_root(async |outside| {
		let credential = issue_command_credential(
			outside,
			store,
			CommandCredential {
				tenant: TENANT,
				space,
				run: run.id,
				invocation,
				subject: "alice",
				ttl: std::time::Duration::from_secs(60),
			},
		)
		.await?;
		admit_app_api(outside, store, &[7; 32], &credential, "POST", "/graphql").await
	}))
	.await
	.map(|admission| admission.node);
	if admitted {
		assert_eq!(answer.unwrap(), node);
	} else {
		assert!(
			matches!(
				answer,
				Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::CapabilityUnapproved
				))
			),
			"{answer:?}"
		);
	}
}

/// Script Runner has no model (ADR 0266), so a person tries a tool on a Node
/// where nobody chose one, and the page of that Run opens.
#[rstest]
#[tokio::test]
async fn a_person_tries_a_tool_where_no_model_is_set(#[from(database)] database: DatabaseFuture) {
	// Arrange
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	run_owner(run_root(async |outside| {
		env.federation.registry.seed_system(outside).await
	}))
	.await
	.unwrap();
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let tool = count_rows(&env);
	register(&env, "aidash.board", &tool).await;

	// Act
	let tried = env
		.browser_post(
			&alice,
			&format!("/api/registry/{}/1.0.0/script/try", tool.id),
		)
		.json(&json!({"node": node, "input": {}}))
		.send()
		.await
		.unwrap();
	let status = tried.status().as_u16();
	let tried: serde_json::Value = tried.json().await.unwrap();

	// Assert
	assert_eq!(status, 202, "{tried}");
	assert_eq!(tried["agent"]["id"], "aidash.script-runner");
	let task: Uuid = serde_json::from_value(tried["task_id"].clone()).unwrap();
	let run: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(task)
		.fetch_one(env.driver())
		.await
		.unwrap();
	let page = env
		.http
		.get(format!("{}/api/executions/{run}", env.server.url))
		.header("cookie", format!("__Host-aidash-session={}", alice.secret))
		.header("x-aidash-context", alice.context.as_str())
		.send()
		.await
		.unwrap();
	let status = page.status().as_u16();
	let page: serde_json::Value = page.json().await.unwrap();
	assert_eq!(status, 200, "{page}");
}
