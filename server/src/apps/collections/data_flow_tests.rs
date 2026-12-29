//! What a Script tool may read and write past its Run's Node, on a real
//! database (#1657 d7, #1868 d16, d17, d19). The tool runs in A. B and C are
//! other Nodes of the Tenant.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::aidash_data_tests::graphql_token;
use super::app_agents_tests::call;
use super::tests::{BrowserPerson, TestEnv};
use super::{data_flows, scope_token, service};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::registry::repositories::data_flows as approvals;
use crate::apps::registry::repositories::script_tools::{NewInvocation, start_invocation};
use crate::authorization::Authorization;
use crate::database::{fixture::PoolFixture as _, test_root};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::flows::{FlowSource, FlowTarget};
use aidash_domain::app_api::{AppCallerKind, AppTokenClaims};
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::script::{ScriptReplay, parse_declared_effects};
use chrono::{Duration, Utc};
use reqwest::Method;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

const TENANT: &str = "acme";
const TOOL: &str = "acme.reports.router";
const TOPIC: &str = "topic:reports.follow.*";

/// Registers `id` at `version` with these flows and approves it in the default
/// Node. Every declared effect is there.
pub(super) async fn seed_tool(env: &TestEnv, (id, version): (&str, &str), flows: Value) {
	let mut effects = vec![
		"records:read".to_owned(),
		"records:write".to_owned(),
		"notify".to_owned(),
		"events:emit".to_owned(),
	];
	effects.extend(
		["tasks", "runs", "spend", "settings", "decisions"].map(|kind| format!("aidash:{kind}")),
	);
	let manifest = serde_json::from_value(json!({
		"schema_version": 1, "id": "aidash.board", "version": version, "name": "Board",
		"source": "builtin", "entry": "server.ts", "settings_schema": {"type": "object"},
		"bundled_tools": [{
			"name": "router", "runtime": "python", "entry": "tools/router.py",
			"declared_effects": effects, "data_flows": flows,
			"examples": [{"name": "refuses", "input": {}, "expected_error": "node"}],
		}],
	}))
	.unwrap();
	let mut tool = aidash_application::apps::bundled_tool_entries(
		&manifest,
		env.federation.config.deployment.as_str(),
		|_| Some("raise SystemExit('node')".into()),
	)
	.unwrap()
	.remove(0);
	tool.id = id.to_owned();
	tool.config["transport"]
		.as_object_mut()
		.unwrap()
		.remove("bundled_app");
	sqlx::query(
		"INSERT INTO registry (tenant, id, version, kind, metadata) VALUES ($1, $2, $3, 'tool', $4)",
	)
	.bind(TENANT)
	.bind(id)
	.bind(version)
	.bind(serde_json::to_value(&tool).unwrap())
	.execute(env.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO authorization_catalog \
		 (tenant, node, entry_id, entry_version, enabled, carry_over, scope, revision) \
		 VALUES ($1, $2, $3, $4, true, false, 'node', 1)",
	)
	.bind(TENANT)
	.bind(NodeName::derived(TENANT).as_str())
	.bind(id)
	.bind(version)
	.execute(env.driver())
	.await
	.unwrap();
}

/// Approves without the API, for tests of what an approval gives.
pub(super) async fn approve(
	env: &TestEnv,
	node: &str,
	tool: (&str, &str),
	(source, target): (&str, &str),
	collection: Option<Uuid>,
) {
	let tool = EntityRef {
		id: tool.0.into(),
		version: tool.1.into(),
	};
	let scope = TenancyScope::tenant(TENANT).unwrap();
	env.federation
		.store
		.pool
		.scoped(&scope, async |tx| {
			approvals::approve(
				&mut **tx,
				TENANT,
				(&NodeName::parse(node)?, &tool),
				(
					&FlowSource::try_from(source.to_owned())?,
					&target.parse::<FlowTarget>()?,
				),
				collection,
				"alice",
			)
			.await
		})
		.await
		.unwrap();
}

/// How a call came to be.
#[derive(Clone, Copy)]
pub(super) struct Caller {
	pub kind: &'static str,
	pub duty: Option<Uuid>,
}

pub(super) const DUTY: Caller = Caller {
	kind: "duty",
	duty: None,
};

/// A new call of the tool in `node` as `person`: its Run and its token.
pub(super) async fn command(
	env: &TestEnv,
	person: &BrowserPerson,
	node: &str,
	tool: (&str, &str),
	caller: Caller,
) -> (Uuid, String) {
	let (_, run) = env.seed_run(TENANT, node, person).await;
	let token = token_of(env, person, &run, node, tool, caller).await;
	(run.id, token)
}

/// The token of a new call of the tool in `run`.
pub(super) async fn token_of(
	env: &TestEnv,
	person: &BrowserPerson,
	run: &aidash_domain::Run,
	node: &str,
	tool: (&str, &str),
	caller: Caller,
) -> String {
	let invocation = Uuid::now_v7();
	let input = json!({});
	let subject = person.identity.subject.clone();
	env.federation
		.store
		.pool
		.scoped(&TenancyScope::tenant(TENANT).unwrap(), async |tx| {
			start_invocation(
				&mut **tx,
				NewInvocation {
					id: invocation,
					tenant: TENANT,
					node,
					tool_id: tool.0,
					tool_version: tool.1,
					run_id: Some(run.id),
					task_id: Some(run.task_id),
					duty_id: caller.duty,
					caller_kind: caller.kind,
					caller_subject: &subject,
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
	let effects = [
		"records:read",
		"records:write",
		"notify",
		"events:emit",
		"aidash:tasks",
		"aidash:runs",
		"aidash:spend",
		"aidash:settings",
		"aidash:decisions",
	]
	.map(str::to_owned);
	scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: TENANT.into(),
			subject,
			caller_kind: AppCallerKind::ScriptRun,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: json!({}),
			node: Some(NodeName::parse(node).unwrap()),
			declared_effects: parse_declared_effects(&effects).unwrap(),
			run_id: Some(run.id),
			run_task_id: Some(run.task_id),
			duty_id: caller.duty,
			script_tool_version: Some(format!("{}@{}", tool.0, tool.1)),
			invocation_id: Some(invocation),
			exp: (Utc::now() + Duration::minutes(10)).timestamp(),
		},
	)
	.unwrap()
}

fn policy(also: &[Value]) -> Value {
	let mut policies = vec![
		json!({"id": "alice-all", "effect": "allow", "subjects": {"ids": ["alice"]},
			"actions": ["*"], "resources": {"kinds": ["*"]}}),
		json!({"id": "bob-reads", "effect": "allow", "subjects": {"ids": ["bob"]},
			"actions": ["node.read", "registry.read"], "resources": {"kinds": ["*"]}}),
	];
	policies.extend_from_slice(also);
	json!({
		"tenant": TENANT,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": policies,
	})
}

fn deny(kind: &str, id: impl ToString) -> Value {
	json!({"id": "deny-one", "effect": "deny", "subjects": {"ids": ["alice"]},
		"actions": [format!("{kind}.read")], "resources": {"kinds": [kind], "ids": [id.to_string()]}})
}

struct World {
	env: TestEnv,
	auth: Authorization,
	alice: BrowserPerson,
	bob: BrowserPerson,
	a: String,
	b: String,
	c: String,
	follow: Uuid,
	measurement: Uuid,
}

impl World {
	/// The Reports flows of version 1.0.0, and a version 1.1.0 nobody approved.
	async fn new(database: DatabaseFuture) -> Self {
		let env = TestEnv::new(database.await).await;
		let (a, auth) = env.seed_tenant_with_policy(TENANT, policy(&[])).await;
		let alice = env.browser_person(&auth, TENANT, "alice").await;
		let bob = env.browser_person(&auth, TENANT, "bob").await;
		let b = env.create_node(TENANT, "B").await;
		let c = env.create_node(TENANT, "C").await;
		let flows = json!([
			{"read": ["aidash:tasks"], "to": "bell"},
			{"read": ["aidash:tasks"], "to": "collection:follow"},
			{"read": ["aidash:tasks"], "to": TOPIC},
			{"read": ["aidash:tasks"], "to": "collection:measurement", "coverage": "complete"},
		]);
		for version in ["1.0.0", "1.1.0"] {
			seed_tool(&env, (TOOL, version), flows.clone()).await;
		}
		let mut made = Vec::new();
		for name in ["follow", "measurement"] {
			let view = test_root(async |outside| {
				service::create_collection(
					outside,
					&env.federation,
					&alice.identity,
					&a,
					name,
					None,
				)
				.await
			})
			.await
			.unwrap();
			made.push(view.id);
		}
		for node in [&b, &c] {
			env.seed_run(TENANT, node, &alice).await;
		}
		Self {
			env,
			auth,
			alice,
			bob,
			a,
			b,
			c,
			follow: made[0],
			measurement: made[1],
		}
	}

	async fn decide(
		&self,
		by: &BrowserPerson,
		source: &str,
		to: &str,
		approved: bool,
	) -> (u16, Value) {
		call(
			&self.env,
			by,
			Method::PUT,
			&format!("/api/registry/{TOOL}/1.0.0/script/data-flows"),
			json!({"node": self.a, "source": source, "to": to, "approved": approved}),
		)
		.await
	}

	async fn approve(&self, source: &str, to: &str) {
		let (status, answer) = self.decide(&self.alice, source, to, true).await;
		assert_eq!(status, 204, "{answer}");
	}

	async fn start(&self) -> Script<'_> {
		self.start_as(("1.0.0", DUTY)).await
	}

	async fn start_as(&self, (version, caller): (&str, Caller)) -> Script<'_> {
		let (run, token) = command(&self.env, &self.alice, &self.a, (TOOL, version), caller).await;
		Script {
			world: self,
			run,
			token,
		}
	}
}

/// One call of the tool.
struct Script<'w> {
	world: &'w World,
	run: Uuid,
	token: String,
}

const EVERYWHERE: &str = "{ tasks { total items { node } } }";

impl Script<'_> {
	async fn ask(&self, query: &str, variables: Value) -> Value {
		graphql_token(&self.world.env, &self.token, query, variables)
			.await
			.1
	}

	/// The Nodes whose Tasks the script gets.
	async fn sees(&self) -> Vec<&'static str> {
		let answer = self.ask(EVERYWHERE, json!({})).await;
		let items = answer["data"]["tasks"]["items"]
			.as_array()
			.unwrap_or_else(|| panic!("{answer}"));
		let world = self.world;
		[("a", &world.a), ("b", &world.b), ("c", &world.c)]
			.into_iter()
			.filter(|(_, node)| items.iter().any(|item| item["node"] == node.as_str()))
			.map(|(name, _)| name)
			.collect()
	}

	async fn read_node(&self, node: &str) -> Value {
		self.ask(
			"query($node: String!) { tasks(node: $node) { total } }",
			json!({"node": node}),
		)
		.await
	}

	/// Reads all Tasks of the Tenant in pages of `limit`, at most `pages` of them.
	async fn read_everything(&self, limit: usize, pages: usize) -> Value {
		let mut answer = Value::Null;
		for page in 0..pages {
			answer = self
				.ask(
					"query($limit: Int!, $offset: Int!) { \
					 tasks(coverage: COMPLETE, limit: $limit, offset: $offset) { total items { id } } }",
					json!({"limit": limit, "offset": page * limit}),
				)
				.await;
			let Some(total) = answer["data"]["tasks"]["total"].as_u64() else {
				return answer;
			};
			if (page + 1) * limit >= usize::try_from(total).unwrap() {
				break;
			}
		}
		answer
	}

	/// The outputs that go through now, of all the ways out there are.
	async fn outputs(&self) -> Vec<&'static str> {
		let world = self.world;
		let insert = "mutation($node: String!, $id: ID!) { \
			insertRecord(node: $node, collectionId: $id, data: {n: 1}) { version } }";
		let mut open = Vec::new();
		for (name, query, variables) in [
			(
				"bell",
				"mutation { notify(title: \"t\", body: \"b\") { id } }",
				json!({}),
			),
			(
				"follow",
				insert,
				json!({"node": world.a, "id": world.follow}),
			),
			(
				"measurement",
				insert,
				json!({"node": world.a, "id": world.measurement}),
			),
			(
				"topic",
				"mutation($node: String!) { emitEvent(node: $node, topic: \"reports.follow.7\", payload: {}) { eventId } }",
				json!({"node": world.a}),
			),
			(
				"other topic",
				"mutation($node: String!) { emitEvent(node: $node, topic: \"reports.other\", payload: {}) { eventId } }",
				json!({"node": world.a}),
			),
			(
				"log",
				"mutation { writeLog(input: {level: \"info\", message: \"m\"}) { recorded } }",
				json!({}),
			),
			(
				"new collection",
				"mutation($node: String!, $name: String!) { createCollection(node: $node, name: $name) { id } }",
				json!({"node": world.a, "name": format!("c{}", self.run.simple())}),
			),
		] {
			let answer = self.ask(query, variables).await;
			if answer["errors"].is_null() {
				open.push(name);
			} else {
				let text = answer["errors"].to_string();
				for hidden in [&world.b, &world.c] {
					assert!(!text.contains(hidden.as_str()), "{name}: {text}");
				}
				assert_ne!(
					answer["errors"][0]["extensions"]["code"], "INTERNAL",
					"{name}: {text}"
				);
				assert!(!text.contains("Unknown"), "{name}: {text}");
			}
		}
		open
	}
}

const ALL: [&str; 7] = [
	"bell",
	"follow",
	"measurement",
	"topic",
	"other topic",
	"log",
	"new collection",
];

#[rstest]
#[tokio::test]
async fn each_source_and_destination_is_approved_together(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	// Without an approval the Run stays in its Node and writes there freely.
	let script = world.start().await;
	assert_eq!(script.sees().await, ["a"]);
	assert!(script.read_node(&world.b).await["errors"].is_array());
	assert_eq!(script.outputs().await, ALL);

	// B may reach the follow state, and C the measurement. Neither gives the other.
	let (status, _) = world
		.decide(&world.bob, &world.b, "collection:follow", true)
		.await;
	assert_eq!(status, 403);
	world.approve(&world.b, "collection:follow").await;
	world.approve(&world.c, "collection:measurement").await;
	let both = world.start().await;
	assert_eq!(both.sees().await, ["a", "b", "c"]);
	assert_eq!(both.outputs().await, Vec::<&str>::new());
	let only_b = world.start().await;
	assert!(only_b.read_node(&world.b).await["errors"].is_null());
	assert_eq!(only_b.outputs().await, ["follow"]);

	// Each destination opens once every source behind the output is approved for it.
	world.approve(&world.c, "collection:follow").await;
	assert_eq!(both.outputs().await, ["follow"]);
	for source in [&world.b, &world.c] {
		world.approve(source, "bell").await;
		world.approve(source, TOPIC).await;
		if *source == world.b {
			world.approve(source, "collection:measurement").await;
		}
	}
	// What was read without asking for everything never becomes a measurement.
	assert_eq!(both.outputs().await, ["bell", "follow", "topic"]);

	// An approval is for one version, and for a script that runs alone.
	for other in [
		("1.1.0", DUTY),
		(
			"1.0.0",
			Caller {
				kind: "agent",
				duty: None,
			},
		),
		(
			"1.0.0",
			Caller {
				kind: "viewer_token",
				duty: None,
			},
		),
	] {
		assert_eq!(world.start_as(other).await.sees().await, ["a"]);
	}

	// Withdrawing B stops the Run that has read it, before it writes anything.
	let (status, answer) = world.decide(&world.alice, &world.b, "bell", false).await;
	assert_eq!(status, 204, "{answer}");
	assert_eq!(both.outputs().await, ["follow", "topic"]);
	let kept: Vec<(String, Option<String>)> = sqlx::query_as(
		"SELECT approved_by, withdrawn_by FROM script_tool_flows WHERE source = $1 AND target = 'bell'",
	)
	.bind(&world.b)
	.fetch_all(world.env.driver())
	.await
	.unwrap();
	assert_eq!(kept, [("alice".to_owned(), Some("alice".to_owned()))]);
}

#[rstest]
#[tokio::test]
async fn an_output_needs_the_rights_the_person_has_now(#[from(database)] database: DatabaseFuture) {
	let world = World::new(database).await;
	for to in ["bell", "collection:follow", TOPIC] {
		world.approve(&world.b, to).await;
	}
	let script = world.start().await;
	assert_eq!(script.sees().await, ["a", "b"]);
	assert_eq!(script.outputs().await, ["bell", "follow", "topic"]);
	let own = NodeName::parse(&world.a).unwrap();
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let crossed = world
		.env
		.federation
		.store
		.pool
		.scoped(&scope, async |tx| {
			data_flows::crossed(&mut **tx, TENANT, &own, script.run).await
		})
		.await
		.unwrap();
	assert!(crossed);
	world
		.env
		.replace_policy(&world.auth, TENANT, policy(&[deny("node", &world.b)]))
		.await;
	assert_eq!(script.outputs().await, Vec::<&str>::new());
	// A new Run finds B gone and goes on with its own Node.
	let next = world.start().await;
	assert_eq!(next.sees().await, ["a"]);
	assert_eq!(next.outputs().await, ALL);
}

#[rstest]
#[tokio::test]
async fn a_measurement_is_about_every_task_of_the_tenant_or_nothing(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	world.approve(&world.b, "collection:measurement").await;
	// C is not approved. The refusal is the same as for anything else hidden.
	let script = world.start().await;
	let unapproved = script.read_everything(1000, 1).await;
	assert_eq!(
		unapproved["errors"][0]["extensions"]["code"],
		"UNPROCESSABLE"
	);
	// Nothing was read, so the tool may note in its Node that it failed, but
	// must not publish a measurement without a complete population read.
	assert_eq!(
		script.outputs().await,
		ALL.into_iter()
			.filter(|out| *out != "measurement")
			.collect::<Vec<_>>()
	);

	world.approve(&world.c, "collection:measurement").await;
	let whole = world.start().await;
	let answer = whole.read_everything(1000, 1).await;
	assert!(answer["errors"].is_null(), "{answer}");
	let total = answer["data"]["tasks"]["total"].as_i64().unwrap();
	assert_eq!(total, world.env.count("SELECT count(*) FROM tasks").await);
	assert_eq!(whole.outputs().await, ["measurement"]);

	// Page by page counts once the last page was read.
	let paged = world.start().await;
	paged.read_everything(2, 1).await;
	assert_eq!(paged.outputs().await, Vec::<&str>::new());
	let paged = world.start().await;
	paged.read_everything(2, usize::MAX).await;
	assert_eq!(paged.outputs().await, ["measurement"]);

	let narrowed = world
		.start()
		.await
		.ask(
			"query($node: String!) { tasks(coverage: COMPLETE, node: $node) { total } }",
			json!({"node": world.a}),
		)
		.await;
	assert_eq!(narrowed["errors"][0]["extensions"]["code"], "INVALID");

	// One hidden Thread stops the output of a Run that has read everything, and
	// the next Run is told no more than that something is missing.
	let hidden: Uuid = sqlx::query_scalar("SELECT id FROM threads WHERE node = $1")
		.bind(&world.c)
		.fetch_one(world.env.driver())
		.await
		.unwrap();
	world
		.env
		.replace_policy(&world.auth, TENANT, policy(&[deny("thread", hidden)]))
		.await;
	assert_eq!(whole.outputs().await, Vec::<&str>::new());
	let next = world.start().await;
	assert_eq!(
		next.read_everything(1000, 1).await["errors"],
		unapproved["errors"]
	);
	// It read nothing either, so it may write all but the measurement.
	assert_eq!(
		next.outputs().await,
		ALL.into_iter()
			.filter(|out| *out != "measurement")
			.collect::<Vec<_>>()
	);
}

#[rstest]
#[tokio::test]
async fn a_duty_from_an_app_reads_no_further_than_its_placement(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	for source in [&world.b, &world.c] {
		world.approve(source, "bell").await;
	}
	let (thread, _) = world.env.seed_run(TENANT, &world.a, &world.alice).await;
	let duty = world
		.env
		.seed_duty(TENANT, thread, &world.alice, "Follow", "Look")
		.await;
	let caller = Caller {
		kind: "duty",
		duty: Some(duty),
	};
	// A person made this one without an app.
	let script = world.start_as(("1.0.0", caller)).await;
	assert_eq!(script.sees().await, ["a", "b", "c"]);

	let (status, placed) = call(
		&world.env,
		&world.alice,
		Method::POST,
		"/api/app-placements",
		json!({"app_id": "aidash.reports", "scope": "tenant", "name": "Board",
			"allowed_nodes": [world.a, world.b], "settings": {}}),
	)
	.await;
	assert_eq!(status, 201, "{placed}");
	sqlx::query("UPDATE duties SET app_placement_id = $1 WHERE id = $2")
		.bind(placed["id"].as_str().unwrap().parse::<Uuid>().unwrap())
		.bind(duty)
		.execute(world.env.driver())
		.await
		.unwrap();
	assert_eq!(script.outputs().await, Vec::<&str>::new());
	let bound = world.start_as(("1.0.0", caller)).await;
	assert_eq!(bound.sees().await, ["a", "b"]);
	assert_eq!(bound.outputs().await, ["bell"]);
	let path = format!("/api/app-placements/{}", placed["id"].as_str().unwrap());
	let (status, answer) = call(&world.env, &world.alice, Method::DELETE, &path, json!({})).await;
	assert!(status < 300, "{status} {answer}");
	assert_eq!(bound.outputs().await, Vec::<&str>::new());
	assert_eq!(world.start_as(("1.0.0", caller)).await.sees().await, ["a"]);
}

#[rstest]
#[tokio::test]
async fn the_screen_says_what_is_asked_for_and_who_would_read_it(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	world.approve(&world.b, "collection:follow").await;
	let path = format!("/api/registry/{TOOL}/1.0.0/script/data-flows");
	let (status, shown) = call(&world.env, &world.bob, Method::GET, &path, json!({})).await;
	assert_eq!(status, 200, "{shown}");
	assert_eq!(shown["may_approve"], false);
	assert_eq!(shown["node"], world.a.as_str());
	let follow = shown["flows"]
		.as_array()
		.unwrap()
		.iter()
		.find(|flow| flow["to"] == "collection:follow")
		.unwrap();
	let readers: Vec<_> = follow["readers"]["people"]
		.as_array()
		.unwrap()
		.iter()
		.map(|person| person["subject"].as_str().unwrap())
		.collect();
	assert_eq!(readers, ["alice", "bob"]);
	let approved: Vec<_> = follow["sources"]
		.as_array()
		.unwrap()
		.iter()
		.map(|source| {
			(
				source["label"].as_str().unwrap(),
				source["approved"] == true,
			)
		})
		.collect();
	assert_eq!(approved, [("B", true), ("C", false)]);
	assert_eq!(shown["flows"][0]["readers"], json!({"kind": "requester"}));

	for (source, to, expected) in [
		(world.b.as_str(), "collection:elsewhere", 400),
		("calm-river-abcd1234", "bell", 404),
		(world.a.as_str(), "bell", 404),
		("tenant", "bell", 404),
	] {
		let (status, answer) = world.decide(&world.alice, source, to, true).await;
		assert_eq!(status, expected, "{source} {to}: {answer}");
	}
	// Another Collection of the same name is another destination.
	test_root(async |outside| {
		service::delete_collection(
			outside,
			&world.env.federation,
			&world.alice.identity,
			&world.a,
			world.follow,
		)
		.await
	})
	.await
	.unwrap();
	let (_, shown) = call(&world.env, &world.alice, Method::GET, &path, json!({})).await;
	let follow = &shown["flows"][1];
	assert_eq!(follow["destination_exists"], false, "{shown}");
	assert_eq!(follow["sources"][0]["approved"], false);
	let (status, _) = world
		.decide(&world.alice, &world.b, "collection:follow", true)
		.await;
	assert_eq!(status, 409);
}

#[rstest]
#[tokio::test]
async fn looking_for_a_budget_of_the_tenant_and_finding_none_is_a_read(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	let tool = ("acme.spending", "1.0.0");
	let read = ["aidash:spend", "aidash:settings"];
	let flows = json!([
		{"read": read, "to": "bell"},
		{"read": read, "to": "collection:follow"},
	]);
	seed_tool(&world.env, tool, flows).await;
	approve(&world.env, &world.a, tool, ("tenant", "bell"), None).await;
	for query in [
		"{ spend { total items { id } } }",
		"{ spend(offset: 50) { items { id } } }",
		"{ settings { budgets { id } } }",
	] {
		let (run, token) = command(&world.env, &world.alice, &world.a, tool, DUTY).await;
		let script = Script {
			world: &world,
			run,
			token,
		};
		assert_eq!(script.outputs().await, ALL, "{query}");
		let answer = script.ask(query, json!({})).await;
		assert!(answer["errors"].is_null(), "{query}: {answer}");
		assert_eq!(script.outputs().await, ["bell"], "{query}");
	}
}

#[rstest]
#[tokio::test]
async fn an_administrator_withdraws_what_they_cannot_read(
	#[from(database)] database: DatabaseFuture,
) {
	let world = World::new(database).await;
	world.approve(&world.b, "bell").await;
	world
		.env
		.replace_policy(&world.auth, TENANT, policy(&[deny("node", &world.a)]))
		.await;
	let (status, answer) = world.decide(&world.alice, &world.b, "bell", false).await;
	assert_eq!(status, 204, "{answer}");
	assert_eq!(
		world
			.env
			.count("SELECT count(*) FROM script_tool_flows WHERE withdrawn_at IS NULL")
			.await,
		0
	);
}
