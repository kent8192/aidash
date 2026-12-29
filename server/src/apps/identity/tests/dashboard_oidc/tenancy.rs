//! Tenancy Rules, the Tenant creation API, assigned Tenant names, Invitations
//! and the last-administrator guard (#238), over HTTP and PostgreSQL.
use super::*;
use aidash_domain::identity::tenancy::TenancyRules;
use aidash_domain::offering::Offering;
use aidash_server::database::test_root;

use aidash_server::apps::identity::services::deployment_administrator_token::{self, Issued};

/// One deployment with direct Google sign-in and the given Tenancy Rules.
struct Deployment {
	federation: aidash_server::federation::Federation,
	app: common::TestApplication,
	url: String,
	database: String,
	_runtime: common::RuntimeFixture,
	host_token: tokio::sync::OnceCell<Issued>,
}

impl Deployment {
	async fn new(runtime: common::RuntimeFuture, rules: TenancyRules) -> Self {
		Self::with_tier_limits(runtime, rules, None).await
	}

	/// A Deployment that holds no Deployment Key, so it cannot federate with
	/// another Deployment.
	async fn without_key(runtime: common::RuntimeFuture, rules: TenancyRules) -> Self {
		Self::build(runtime, rules, None, false, false).await
	}

	async fn with_tier_limits(
		runtime: common::RuntimeFuture,
		rules: TenancyRules,
		tier_limits: Option<Arc<dyn aidash_application::ports::nodes::TierLimits>>,
	) -> Self {
		Self::build(runtime, rules, tier_limits, true, false).await
	}

	/// Like [`Self::new`], with `[demo_data] enabled` as given.
	async fn with_demo_data(
		runtime: common::RuntimeFuture,
		rules: TenancyRules,
		demo_data: bool,
	) -> Self {
		Self::build(runtime, rules, None, true, demo_data).await
	}

	async fn build(
		runtime: common::RuntimeFuture,
		rules: TenancyRules,
		tier_limits: Option<Arc<dyn aidash_application::ports::nodes::TierLimits>>,
		keyed: bool,
		demo_data: bool,
	) -> Self {
		let runtime = runtime.await;
		let (mut federation, url, database) = runtime.parts();
		if !keyed {
			federation.config.deployment_key = None;
			federation.store.egress = Default::default();
		}
		federation.config.oidc = Some(OidcConfig {
			issuer: "https://accounts.google.com".into(),
			client_id: "aidash".into(),
			client_secret: "test-secret".into(),
			public_origin: "https://127.0.0.1:8080".into(),
			session_absolute_seconds: 43_200,
			session_idle_seconds: 1_800,
		});
		federation.config.tenancy = rules;
		if let Some(tier_limits) = tier_limits {
			federation.config.tier_limits = tier_limits;
		}
		federation.config.demo_data = demo_data;
		let app = common::application(federation.clone()).await;
		Self {
			federation,
			app,
			url,
			database,
			_runtime: runtime,
			host_token: tokio::sync::OnceCell::new(),
		}
	}

	/// A signed-in External Identity with Display Attributes; its browser
	/// session and CSRF secrets are both `name`.
	async fn person(&self, name: &str) -> Person {
		let identity = Uuid::new_v4();
		let pool = self.federation.store.pool.driver();
		sqlx::query(
			"INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at, verified_email, display_name, display_observed_at) \
			 VALUES ($1, 'https://accounts.google.com', $2, clock_timestamp(), $3, $2, clock_timestamp())",
		)
		.bind(identity)
		.bind(name)
		.bind(format!("{name}@example.com"))
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO dashboard_sessions (id, token_hash, csrf_hash, identity_id, created_at, last_activity_at, expires_at) \
			 VALUES ($1, $2, $3, $4, clock_timestamp(), clock_timestamp(), clock_timestamp() + interval '12 hours')",
		)
		.bind(Uuid::new_v4())
		.bind(common::browser_session_digest(name.as_bytes()))
		.bind(Sha256::digest(name.as_bytes()).to_vec())
		.bind(identity)
		.execute(pool)
		.await
		.unwrap();
		Person {
			name: name.into(),
			identity,
		}
	}

	async fn send(
		&self,
		method: &str,
		path: &str,
		person: Option<&Person>,
		context: Option<&str>,
		bearer: Option<&str>,
		body: Value,
	) -> (u16, Value, http::HeaderMap) {
		let mut request = self
			.app
			.api_http
			.request(
				Method::from_bytes(method.as_bytes()).unwrap(),
				&self.app.url(path),
			)
			.header("content-type", "application/json");
		if let Some(person) = person {
			request = request
				.header("cookie", format!("__Host-aidash-session={}", person.name))
				.header("origin", "https://127.0.0.1:8080")
				.header("x-aidash-csrf", person.name.as_str());
		}
		if let Some(context) = context {
			request = request.header("x-aidash-context", context);
		}
		if let Some(token) = bearer {
			request = request.header("authorization", format!("Bearer {token}"));
		}
		let response = request.json(&body).send().await.unwrap();
		let status = response.status().as_u16();
		let headers = response.headers().clone();
		let body = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
		(status, body, headers)
	}

	async fn issue_host_token(&self, person: &Person) -> Issued {
		sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1) ON CONFLICT (identity_id) DO NOTHING")
			.bind(person.identity)
			.execute(self.federation.store.pool.fixture_driver())
			.await
			.unwrap();
		test_root(async |outside| {
			deployment_administrator_token::issue(
				outside,
				&self.federation.store.pool,
				person.identity,
				3600,
			)
			.await
		})
		.await
		.unwrap()
	}

	async fn host_token(&self) -> &Issued {
		self.host_token
			.get_or_init(|| async {
				let person = self.person("host-token-fixture-administrator").await;
				self.issue_host_token(&person).await
			})
			.await
	}

	async fn as_deployment_administrator(
		&self,
		method: &str,
		path: &str,
		body: Value,
	) -> (u16, Value) {
		let (status, body, _) = self
			.send(
				method,
				path,
				None,
				None,
				Some(&self.host_token().await.token),
				body,
			)
			.await;
		(status, body)
	}

	/// A Deployment Administrator command that carries an `Idempotency-Key`.
	async fn as_deployment_administrator_keyed(
		&self,
		path: &str,
		key: Uuid,
		body: Value,
	) -> (u16, Value) {
		let response = self
			.app
			.api_http
			.request("POST".parse().unwrap(), &self.app.url(path))
			.header("content-type", "application/json")
			.header(
				"authorization",
				format!("Bearer {}", self.host_token().await.token),
			)
			.header("idempotency-key", key.to_string())
			.json(&body)
			.send()
			.await
			.unwrap();
		(
			response.status().as_u16(),
			serde_json::from_slice(response.body()).unwrap_or(Value::Null),
		)
	}

	async fn as_person(
		&self,
		person: &Person,
		method: &str,
		path: &str,
		context: Option<&str>,
		body: Value,
	) -> (u16, Value) {
		let (status, body, _) = self
			.send(method, path, Some(person), context, None, body)
			.await;
		(status, body)
	}

	/// The person's enabled Mapping into `tenant`, as a context selector.
	async fn context(&self, person: &Person, tenant: &str) -> String {
		let (status, session) = self
			.as_person(person, "GET", "/auth/session", None, Value::Null)
			.await;
		assert_eq!(status, 200, "{session}");
		let mapping = session["mappings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|mapping| mapping["tenant"] == tenant)
			.unwrap_or_else(|| panic!("no Mapping into {tenant}: {session}"));
		format!("mapping:{tenant}:{}", mapping["id"].as_str().unwrap())
	}

	/// The Tenant's policy revision history, read from the host: a Deployment
	/// Administrator may not read it over HTTP (#484).
	async fn revisions(&self, tenant: &str) -> Vec<Value> {
		test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: self.federation.store.pool.clone(),
			}
			.revisions(outside, tenant, 0, 50)
			.await
		})
		.await
		.unwrap()
	}

	async fn count(&self, sql: &str) -> i64 {
		sqlx::query_scalar(sql)
			.fetch_one(self.federation.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	async fn finish(self) {
		drop(self.app);
		common::cleanup(self.federation, &self.url, &self.database).await;
	}
}

struct Person {
	name: String,
	identity: Uuid,
}

fn open_rules() -> TenancyRules {
	TenancyRules {
		tenant_creation: true,
		..TenancyRules::of(Offering::SelfHosted)
	}
}

fn assert_assigned_name(name: &str) {
	let parts: Vec<_> = name.split('-').collect();
	assert_eq!(parts.len(), 3, "{name}");
	assert_eq!(parts[2].len(), 8, "{name}");
	assert!(name.len() <= 63);
}

#[rstest::rstest]
#[tokio::test]
async fn deployment_administrators_create_tenants_under_assigned_names(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;

	let (status, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"  Research  "}))
		.await;

	assert_eq!(status, 201, "{created}");
	let name = created["name"].as_str().unwrap().to_owned();
	assert_assigned_name(&name);
	assert_eq!(created["label"], "Research");
	assert!(created["mapping_id"].is_null());
	let (status, policy) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{name}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{policy}");
	assert_eq!(policy["revision"], 1);
	assert_eq!(
		policy["bundle"]["groups"]["administrators"]["assignable"],
		true
	);
	assert_eq!(policy["bundle"]["groups"]["members"]["assignable"], true);
	// A new Tenant grants service and member Agents their respective groups.
	use aidash_application::registry::system::{conductor, configurator};
	use aidash_domain::registry::bindings::builtin_agents;
	let subjects = policy["bundle"]["subjects"].as_object().unwrap();
	let services = [
		(
			configurator::ID,
			configurator::VERSION,
			json!(["administrators"]),
		),
		(
			builtin_agents::SCRIPT_RUNNER_ID,
			builtin_agents::SCRIPT_RUNNER_VERSION,
			json!(["members"]),
		),
		(conductor::ID, conductor::VERSION, json!([])),
		(conductor::ID, conductor::MODULAR_GUIDE_VERSION, json!([])),
		(conductor::ID, conductor::REQUESTS_VERSION, json!([])),
		(conductor::ID, conductor::DECISIONS_VERSION, json!([])),
		(conductor::ID, conductor::BREAKER_HOLD_VERSION, json!([])),
		(conductor::ID, conductor::MEDIA_EVIDENCE_VERSION, json!([])),
		(conductor::ID, conductor::SETTLEMENT_VERSION, json!([])),
		(conductor::ID, conductor::MIGRATION_VERSION, json!([])),
		(
			conductor::ID,
			conductor::ASK_VERIFICATION_VERSION,
			json!([]),
		),
		(
			conductor::ID,
			conductor::WORK_QUEUE_ITEMS_VERSION,
			json!([]),
		),
		(conductor::ID, conductor::DISCOVERY_VERSION, json!([])),
		(conductor::ID, conductor::REGISTRY_VERSION, json!([])),
		(conductor::ID, conductor::PLAYBOOK_VERSION, json!([])),
		(conductor::ID, conductor::THREADS_VERSION, json!([])),
		(conductor::ID, conductor::QUEUE_SIZING_VERSION, json!([])),
		(conductor::ID, conductor::INTAKE_VERSION, json!([])),
	];
	let members = builtin_agents::IDS.map(|id| (id, builtin_agents::VERSION, json!(["members"])));
	assert_eq!(
		subjects.len(),
		services.len() + members.len(),
		"{subjects:?}"
	);
	for (agent, version, groups) in services.into_iter().chain(members) {
		let suffix = format!("/agents/{agent}@{version}");
		let (_, subject) = subjects
			.iter()
			.find(|(id, _)| id.ends_with(&suffix))
			.unwrap_or_else(|| panic!("missing built-in subject {suffix}: {subjects:?}"));
		assert_eq!(subject["kind"], "agent");
		assert_eq!(subject["groups"], groups);
	}
	// The revision history is Tenant content: refused over HTTP to an Administrator.
	let (status, refused) = d
		.as_deployment_administrator(
			"GET",
			&format!("/api/authorization/{name}/revisions"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403, "{refused}");
	let revisions = d.revisions(&name).await;
	assert_eq!(
		revisions[0]["actor"],
		format!(
			"deployment_administrator:oidc:{}",
			d.host_token().await.identity_id
		)
	);
	let (status, tenants) = d
		.as_deployment_administrator("GET", "/api/tenants", Value::Null)
		.await;
	assert_eq!(status, 200, "{tenants}");
	assert_eq!(tenants[0]["name"], name);
	assert_eq!(tenants[0]["created_by_kind"], "deployment_administrator");
	// A second Tenant never takes the first one's name.
	let (_, second) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Research"}))
		.await;
	assert_ne!(second["name"], name);
	// The list pages from the newest Tenant.
	let (status, page) = d
		.as_deployment_administrator("GET", "/api/tenants?offset=1", Value::Null)
		.await;
	assert_eq!(status, 200, "{page}");
	let total = tenants.as_array().unwrap().len();
	assert_eq!(page.as_array().unwrap().len(), total, "{page}");
	assert_eq!(page[0]["name"], tenants[0]["name"]);
	for label in ["", "   ", "line\nbreak"] {
		let (status, _) = d
			.as_deployment_administrator("POST", "/api/tenants", json!({"label":label}))
			.await;
		assert_eq!(status, 400, "{label:?}");
	}
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_policy_needs_a_root_record_so_tenants_are_never_created_implicitly(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;

	// Neither the Tenant nor its policy exists: a first policy misses the root
	// record, and a later revision misses the policy it would replace.
	for (expected_revision, expected) in [(0, 404), (1, 409)] {
		let (status, body) = d
			.as_deployment_administrator(
				"POST",
				"/api/authorization/chosen-name",
				json!({"expected_revision":expected_revision,"bundle":{"tenant":"chosen-name","subjects":{},"policies":[]}}),
			)
			.await;

		assert_eq!(status, expected, "{body}");
	}
	assert_eq!(d.count("SELECT count(*) FROM tenants").await, 0);
	assert_eq!(
		d.count("SELECT count(*) FROM authorization_bundles").await,
		0
	);
	d.finish().await;
}

/// A Tenant whose policy is missing answers the revision conflict once, after
/// the administrator is authorized, and then takes its first policy (#2243).
#[rstest::rstest]
#[case::host_token(false)]
#[case::browser_session(true)]
#[tokio::test]
async fn a_missing_policy_is_a_revision_conflict_until_its_first_write(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] browser: bool,
) {
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;
	let carol = d.person("carol").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(carol.identity)
		.execute(d.federation.store.pool.driver())
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ('acme',false,clock_timestamp(),'deployment_administrator')",
	)
	.execute(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();

	for (expected_revision, expected, stored) in [(3, 409, 0), (0, 200, 1), (3, 409, 1)] {
		let path = "/api/authorization/acme";
		let input = json!({"expected_revision":expected_revision,"bundle":{"tenant":"acme","subjects":{},"policies":[]}});
		let (status, body) = if browser {
			d.as_person(
				&carol,
				"POST",
				path,
				Some("deployment_administrator"),
				input,
			)
			.await
		} else {
			d.as_deployment_administrator("POST", path, input).await
		};

		assert_eq!(status, expected, "{body}");
		assert_eq!(
			d.count("SELECT count(*) FROM authorization_bundles WHERE tenant = 'acme'")
				.await,
			stored
		);
	}
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn only_signed_in_people_and_deployment_administrators_create_tenants(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let closed = Deployment::new(runtime.clone(), TenancyRules::of(Offering::SelfHosted)).await;
	let alice = closed.person("alice").await;
	let (status, body) = closed
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let (_, session) = closed
		.as_person(&alice, "GET", "/auth/session", None, Value::Null)
		.await;
	assert_eq!(session["tenant_creation"], false);
	closed.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_browser_deployment_administrator_creates_tenants_only_while_granted(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Arrange: Carol holds a Deployment Administrator grant; the Tenancy
	// Rules allow nobody to create Tenants.
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;
	let carol = d.person("carol").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(carol.identity)
		.execute(d.federation.store.pool.driver())
		.await
		.unwrap();
	let create = async || {
		d.as_person(
			&carol,
			"POST",
			"/api/tenants",
			Some("deployment_administrator"),
			json!({"label":"Operations"}),
		)
		.await
	};

	// Act: she creates one Tenant, loses the grant, and tries again.
	let (status, created) = create().await;
	assert_eq!(status, 201, "{created}");
	sqlx::query(
		"UPDATE dashboard_deployment_administrator_grants SET enabled = false, revision = revision + 1 WHERE identity_id = $1",
	)
	.bind(carol.identity)
	.execute(d.federation.store.pool.driver())
	.await
	.unwrap();
	let (refused, body) = create().await;

	// Assert: the grant, checked in the creation transaction, decided both;
	// the Tenant names her as its creator and maps nobody.
	assert_eq!(refused, 403, "{body}");
	assert!(created["mapping_id"].is_null());
	let (kind, creator): (String, Option<Uuid>) =
		sqlx::query_as("SELECT created_by_kind, created_by_identity FROM tenants WHERE name = $1")
			.bind(created["name"].as_str().unwrap())
			.fetch_one(d.federation.store.pool.driver())
			.await
			.unwrap();
	assert_eq!(kind, "deployment_administrator");
	assert_eq!(creator, Some(carol.identity));
	assert_eq!(d.count("SELECT count(*) FROM tenants").await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_creator_administers_the_tenant_it_created(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (_, session) = d
		.as_person(&alice, "GET", "/auth/session", None, Value::Null)
		.await;
	assert_eq!(session["tenant_creation"], true);

	let (status, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;

	assert_eq!(status, 201, "{created}");
	let tenant = created["name"].as_str().unwrap().to_owned();
	assert!(created["mapping_id"].is_string());
	let context = d.context(&alice, &tenant).await;
	let (status, overview) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/administration"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	assert!(
		overview["actions"]
			.as_array()
			.unwrap()
			.contains(&json!("invitation.create"))
	);
	let (status, refused) = d
		.as_deployment_administrator(
			"GET",
			&format!("/api/authorization/{tenant}/revisions"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403, "{refused}");
	let revisions = d.revisions(&tenant).await;
	assert_eq!(revisions[0]["actor"], format!("oidc:{}", alice.identity));
	// A Subject Credential never creates a Tenant, even with every action.
	let issued = common::issued_credential(&d.federation.store, &tenant, "owner").await;
	let token = issued["token"].as_str().unwrap();
	let (status, _, _) = d
		.send(
			"POST",
			"/api/tenants",
			None,
			None,
			Some(token),
			json!({"label":"Agentic"}),
		)
		.await;
	assert_eq!(status, 403);
	// The label is the creator's to change, under `tenant.update`.
	let (status, renamed) = d
		.as_person(
			&alice,
			"PUT",
			&format!("/api/tenants/{tenant}/label"),
			Some(context.as_str()),
			json!({"label":"Renamed team"}),
		)
		.await;
	assert_eq!(status, 200, "{renamed}");
	// The history names the Tenant as what changed and Alice only as the actor.
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE action = 'tenant.update' AND tenant = '{tenant}' AND subject IS NULL AND actor_identity_id = '{}'",
			alice.identity
		))
		.await,
		1
	);
	let (_, session) = d
		.as_person(&alice, "GET", "/auth/session", None, Value::Null)
		.await;
	assert!(
		session["mappings"]
			.as_array()
			.unwrap()
			.iter()
			.any(|mapping| mapping["tenant"] == tenant.as_str()
				&& mapping["label"] == "Renamed team")
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_creations_stop_exactly_at_the_total_limit(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			creation_total: 3,
			creation_per_hour: 100,
			..open_rules()
		},
	)
	.await;
	let alice = d.person("alice").await;

	let results = join_all((0..8).map(|index| {
		d.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":format!("Team {index}")}),
		)
	}))
	.await;

	let created = results.iter().filter(|(status, _)| *status == 201).count();
	assert_eq!(created, 3, "{results:?}");
	assert!(
		results
			.iter()
			.filter(|(status, _)| *status != 201)
			.all(|(status, body)| *status == 403 && body["error"] == "tenant_limit_reached"),
		"{results:?}"
	);
	// Deployment Administrators are never limited.
	let (status, _) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Ops"}))
		.await;
	assert_eq!(status, 201);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_hourly_limit_answers_when_to_retry(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			creation_per_hour: 2,
			..open_rules()
		},
	)
	.await;
	let alice = d.person("alice").await;
	for index in 0..2 {
		let (status, body) = d
			.as_person(
				&alice,
				"POST",
				"/api/tenants",
				None,
				json!({"label":format!("T{index}")}),
			)
			.await;
		assert_eq!(status, 201, "{body}");
	}

	let (status, body, headers) = d
		.send(
			"POST",
			"/api/tenants",
			Some(&alice),
			None,
			None,
			json!({"label":"T2"}),
		)
		.await;

	assert_eq!(status, 429, "{body}");
	let retry: i64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
	assert!((3_000..=3_600).contains(&retry), "{retry}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitations_are_single_use_tenant_addressed_and_approved(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let carol = d.person("carol").await;
	let (_, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;
	let tenant = created["name"].as_str().unwrap().to_owned();
	let context = d.context(&alice, &tenant).await;
	// A Tenant's own administrator never enumerates the Deployment's Tenants.
	let (status, _) = d
		.as_person(&alice, "GET", "/api/tenants", Some(&context), Value::Null)
		.await;
	assert_eq!(status, 403);

	let (status, invitation) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(context.as_str()),
			json!({"join_directly":false}),
		)
		.await;

	assert_eq!(status, 201, "{invitation}");
	assert_eq!(invitation["groups"], json!(["members"]));
	let secret = invitation["secret"].as_str().unwrap().to_owned();
	assert_eq!(
		invitation["link"],
		format!("https://127.0.0.1:8080/invitations/{tenant}#{secret}")
	);
	let link = json!({"tenant":tenant,"secret":secret});
	// Opening the link shows the Tenant and spends nothing.
	for _ in 0..2 {
		let (status, preview) = d
			.as_person(
				&bob,
				"POST",
				"/auth/invitations/inspect",
				None,
				link.clone(),
			)
			.await;
		assert_eq!(status, 200, "{preview}");
		assert_eq!(preview["label"], "Team");
	}
	let (status, request) = d
		.as_person(&bob, "POST", "/auth/invitations/redeem", None, link.clone())
		.await;
	assert_eq!(status, 200, "{request}");
	assert_eq!(request["status"], "pending");
	assert_eq!(request["tenant"], tenant.as_str());
	// A spent link joins nobody, whoever holds it.
	for person in [&bob, &carol] {
		let (status, body) = d
			.as_person(
				person,
				"POST",
				"/auth/invitations/redeem",
				None,
				link.clone(),
			)
			.await;
		assert_eq!(status, 404, "{body}");
		assert_eq!(body["error"], "invalid link");
	}
	// Nobody joins on redemption: an administrator approves.
	assert!(
		d.context_or_none(&bob, &tenant).await.is_none(),
		"redeeming must not map Bob"
	);
	let (status, pending) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/registrations"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{pending}");
	assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
	assert_eq!(pending[0]["identity"]["verified_email"], "bob@example.com");
	assert_eq!(pending[0]["proposed_groups"], json!(["members"]));
	// The queue is paged; the next page after the only request is empty.
	let (status, next) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/registrations?offset=1"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{next}");
	assert_eq!(next, json!([]));
	let id = pending[0]["id"].as_str().unwrap();
	let (status, approved) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/registrations/{id}/approve"),
			Some(context.as_str()),
			json!({"subject":"bob","groups":["members"]}),
		)
		.await;
	assert_eq!(status, 200, "{approved}");
	let bob_context = d.context(&bob, &tenant).await;
	// A member uses the Tenant but does not administer it.
	let (status, _) = d
		.as_person(
			&bob,
			"PUT",
			&format!("/api/tenants/{tenant}/label"),
			Some(&bob_context),
			json!({"label":"Taken over"}),
		)
		.await;
	assert_eq!(status, 403);
	let (status, _) = d
		.as_person(
			&bob,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(&bob_context),
			json!({}),
		)
		.await;
	assert_eq!(status, 403);
	// The administrator recognizes Bob, who chose this Tenant.
	let (status, mappings) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/mappings"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{mappings}");
	assert!(
		mappings
			.as_array()
			.unwrap()
			.iter()
			.any(|mapping| mapping["identity"]["verified_email"] == "bob@example.com")
	);
	// A revoked or expired link joins nobody either.
	let (_, revoked) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(context.as_str()),
			json!({"expires_in_seconds":60}),
		)
		.await;
	let (status, _) = d
		.as_person(
			&alice,
			"POST",
			&format!(
				"/api/tenants/{tenant}/invitations/{}/revoke",
				revoked["id"].as_str().unwrap()
			),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200);
	let (status, _) = d
		.as_person(
			&carol,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":revoked["secret"]}),
		)
		.await;
	assert_eq!(status, 404);
	let (_, expired) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(context.as_str()),
			json!({"expires_in_seconds":60}),
		)
		.await;
	sqlx::query("UPDATE tenant_invitations SET created_at = created_at - interval '2 minutes', expires_at = expires_at - interval '2 minutes' WHERE id = $1")
		.bind(Uuid::parse_str(expired["id"].as_str().unwrap()).unwrap())
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, _) = d
		.as_person(
			&carol,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":expired["secret"]}),
		)
		.await;
	assert_eq!(status, 404);
	assert_eq!(
		d.count(
			"SELECT count(*) FROM dashboard_administration_history WHERE action LIKE 'invitation.%'"
		)
		.await,
		5
	);
	d.finish().await;
}

impl Deployment {
	async fn context_or_none(&self, person: &Person, tenant: &str) -> Option<String> {
		let (_, session) = self
			.as_person(person, "GET", "/auth/session", None, Value::Null)
			.await;
		session["mappings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|mapping| mapping["tenant"] == tenant)
			.map(|mapping| format!("mapping:{tenant}:{}", mapping["id"].as_str().unwrap()))
	}

	/// Invites `person` into `groups` of `tenant` and approves the request as
	/// the Deployment Administrator, which may create the subject in any group.
	async fn admit(&self, tenant: &str, person: &Person, subject: &str, groups: Value) -> String {
		let (status, invitation) = self
			.as_deployment_administrator(
				"POST",
				&format!("/api/tenants/{tenant}/invitations"),
				json!({"groups":groups,"join_directly":false}),
			)
			.await;
		assert_eq!(status, 201, "{invitation}");
		let (status, request) = self
			.as_person(
				person,
				"POST",
				"/auth/invitations/redeem",
				None,
				json!({"tenant":tenant,"secret":invitation["secret"]}),
			)
			.await;
		assert_eq!(status, 200, "{request}");
		// The Deployment Administrators' queue shows what the Invitation
		// proposed, so the approval can start from it.
		let (status, queue) = self
			.as_deployment_administrator("GET", "/api/dashboard/registrations", Value::Null)
			.await;
		assert_eq!(status, 200, "{queue}");
		let queued = queue
			.as_array()
			.unwrap()
			.iter()
			.find(|row| row["id"] == request["id"])
			.unwrap_or_else(|| panic!("{queue}"));
		assert_eq!(queued["tenant"], tenant);
		assert_eq!(queued["invitation_id"], invitation["id"]);
		assert_eq!(queued["proposed_groups"], groups);
		// The queue is paged; past its end a page is empty.
		let (status, past) = self
			.as_deployment_administrator(
				"GET",
				&format!(
					"/api/dashboard/registrations?offset={}",
					queue.as_array().unwrap().len()
				),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{past}");
		assert_eq!(past, json!([]));
		let (status, approved) = self
			.as_deployment_administrator(
				"POST",
				&format!(
					"/api/dashboard/registrations/{}/approve",
					request["id"].as_str().unwrap()
				),
				json!({"tenant":tenant,"subject":subject,"groups":groups}),
			)
			.await;
		assert_eq!(status, 200, "{approved}");
		self.context(person, tenant).await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_deployment_administrator_created_tenant_gets_its_first_administrator_by_invitation(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;
	let dana = d.person("dana").await;
	let (_, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Customer"}))
		.await;
	let tenant = created["name"].as_str().unwrap().to_owned();

	let context = d
		.admit(&tenant, &dana, "dana", json!(["administrators"]))
		.await;

	let (status, overview) = d
		.as_person(
			&dana,
			"GET",
			&format!("/api/tenants/{tenant}/administration"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	let actions = overview["actions"].as_array().unwrap();
	// The administrator and Registry actions, tenant update/delete and the
	// caller's credential creation include both Node deletion and Subnode limits.
	assert_eq!(actions.len(), 41, "{overview}");
	for action in [
		"tenant.instructions.update",
		"node.administer",
		"budget.manage",
		"node.create",
		"node.update",
		"node.delete",
		"node.federation_tools.manage",
		"subnode.limits.update",
		"approval.read",
		"connection.scopes.update",
		"connection.administer",
		"duty.administer",
		"secret.manage",
		"secret.use",
		"tenant.delete",
		"registry.create",
		"catalog.approve",
		"marketplace.install",
		"policy.update",
		"credential.create",
	] {
		assert!(actions.contains(&json!(action)), "{action}: {overview}");
	}
	d.finish().await;
}

/// Waits until `count` backends of this test's database wait on a lock.
async fn lock_waiters(d: &Deployment, count: i64) {
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while d
			.count(
				"SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
			)
			.await != count
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{count} backends never waited on a lock"));
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_logout_committing_during_redemption_leaves_the_link_unspent(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;
	let bob = d.person("bob").await;
	let (_, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Customer"}))
		.await;
	let tenant = created["name"].as_str().unwrap().to_owned();
	let (status, invitation) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	// Bob logs out while redeeming. The logout's update holds his session row
	// until it commits, and the sign-in check before the redemption
	// transaction still sees the session as live.
	let mut logout = d.federation.store.pool.driver().begin().await.unwrap();
	let revoke = Query::update()
		.table(Alias::new("dashboard_sessions"))
		.value_expr(Alias::new("revoked_at"), Expr::cust("clock_timestamp()"))
		.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(bob.identity)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&revoke).execute(&mut *logout).await.unwrap();

	let redeem = d.as_person(
		&bob,
		"POST",
		"/auth/invitations/redeem",
		None,
		json!({"tenant":tenant,"secret":invitation["secret"]}),
	);
	let commit = async {
		// The redemption waits on the session under its identity lock.
		lock_waiters(&d, 1).await;
		logout.commit().await.unwrap();
	};
	let ((status, body), ()) = tokio::join!(redeem, commit);

	assert_eq!(status, 401, "{body}");
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM tenant_invitations WHERE id = '{}' AND redeemed_at IS NULL",
			invitation["id"].as_str().unwrap()
		))
		.await,
		1
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_registration_requests WHERE identity_id = '{}'",
			bob.identity
		))
		.await,
		0
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn members_cannot_remove_the_last_unconditional_administrator(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (_, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;
	let tenant = created["name"].as_str().unwrap().to_owned();
	let bob_context = d
		.admit(&tenant, &bob, "bob", json!(["administrators"]))
		.await;
	// Bob's administration now holds only under a condition, so it never
	// counts as unconditional.
	let (_, policy) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{tenant}"), Value::Null)
		.await;
	let mut bundle = policy["bundle"].clone();
	bundle["subjects"]["bob"]["groups"] = json!([]);
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-over-api","effect":"allow","subjects":{"ids":["bob"]},"actions":["*"],
		"resources":{"kinds":["*"]},
		"condition":{"op":"eq","left":{"source":"environment","path":"/transport"},
			"right":{"source":"literal","value":"api"}}
	}));
	let (status, replaced) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/authorization/{tenant}"),
			json!({"expected_revision":policy["revision"],"bundle":bundle}),
		)
		.await;
	assert_eq!(status, 200, "{replaced}");
	let (_, mappings) = d
		.as_person(
			&bob,
			"GET",
			&format!("/api/tenants/{tenant}/mappings"),
			Some(&bob_context),
			Value::Null,
		)
		.await;
	let alice_mapping = mappings
		.as_array()
		.unwrap()
		.iter()
		.find(|mapping| mapping["subject"] == "owner")
		.unwrap()
		.clone();

	let (demote, _) = d
		.as_person(
			&bob,
			"PUT",
			&format!("/api/tenants/{tenant}/subjects/owner/groups"),
			Some(&bob_context),
			json!({"groups":[],"expected_policy_revision":replaced["revision"]}),
		)
		.await;
	let (disable, _) = d
		.as_person(
			&bob,
			"POST",
			&format!(
				"/api/tenants/{tenant}/mappings/{}/disable",
				alice_mapping["id"].as_str().unwrap()
			),
			Some(&bob_context),
			json!({"expected_revision":alice_mapping["revision"]}),
		)
		.await;

	assert_eq!(demote, 409);
	assert_eq!(disable, 409);
	// A Deployment Administrator's whole-policy replacement is a deliberate
	// deployment-wide action and is never blocked.
	let (_, current) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{tenant}"), Value::Null)
		.await;
	let mut orphaning = current["bundle"].clone();
	orphaning["subjects"]["owner"]["groups"] = json!([]);
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/authorization/{tenant}"),
			json!({"expected_revision":current["revision"],"bundle":orphaning}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn personal_tenants_follow_the_rules_and_are_never_restored(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			personal_tenants: true,
			..TenancyRules::of(Offering::SelfHosted)
		},
	)
	.await;
	let alice = d.person("alice").await;

	let sessions =
		join_all((0..4).map(|_| d.as_person(&alice, "GET", "/auth/session", None, Value::Null)))
			.await;

	let (status, session) = &sessions[0];
	assert_eq!(*status, 200, "{session}");
	assert_eq!(session["personal_account"], true);
	let personal = &session["mappings"][0];
	assert_eq!(personal["personal"], true);
	assert_eq!(personal["label"], "Personal");
	let tenant = personal["tenant"].as_str().unwrap().to_owned();
	assert_assigned_name(&tenant);
	assert!(!tenant.contains(&alice.identity.simple().to_string()));
	assert_eq!(
		d.count("SELECT count(*) FROM tenants WHERE personal").await,
		1
	);
	// Its owner may choose Bypass, which still waits for the owner's acceptance (#899).
	let context = d.context(&alice, &tenant).await;
	let (status, preferences) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/approval-preferences/mine"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{preferences}");
	let bypass = preferences["modes"]
		.as_array()
		.unwrap()
		.iter()
		.find(|choice| choice["mode"] == "bypass")
		.unwrap_or_else(|| panic!("bypass is offered: {preferences}"));
	assert_eq!(bypass["allowed"], true, "{preferences}");
	assert_eq!(preferences["bypass_accepted_at"], Value::Null);
	// Disabling the Personal Tenant's Mapping is a durable decision.
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!(
				"/api/dashboard/mappings/{}/disable",
				personal["id"].as_str().unwrap()
			),
			json!({"expected_revision":1}),
		)
		.await;
	assert_eq!(status, 204, "{body}");
	let (status, session) = d
		.as_person(&alice, "GET", "/auth/session", None, Value::Null)
		.await;
	assert_eq!(status, 200, "{session}");
	assert!(
		session["mappings"].as_array().unwrap().is_empty(),
		"{session}"
	);
	assert_eq!(
		d.count("SELECT count(*) FROM tenants WHERE personal").await,
		1
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitations_follow_the_rules(#[from(common::runtime)] runtime: common::RuntimeFuture) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			invitations: false,
			..TenancyRules::of(Offering::SelfHosted)
		},
	)
	.await;
	let (_, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Team"}))
		.await;

	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!(
				"/api/tenants/{}/invitations",
				created["name"].as_str().unwrap()
			),
			json!({}),
		)
		.await;

	assert_eq!(status, 403, "{body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_pending_invitation_request_keeps_the_display_attributes_its_administrators_need(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (_, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;
	let tenant = created["name"].as_str().unwrap().to_owned();
	let context = d.context(&alice, &tenant).await;
	let (_, invitation) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(context.as_str()),
			json!({"join_directly":false}),
		)
		.await;
	let (status, _) = d
		.as_person(
			&bob,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200);

	// A retention pass without sign-in configuration counts no session or
	// recent sign-in: only authority or a pending request can retain.
	let mut unconfigured = d.federation.clone();
	unconfigured.config.oidc = None;
	let (stop, stopping) = tokio::sync::watch::channel(false);
	stop.send(true).unwrap();
	test_root(async |outside| {
		aidash_server::dashboard_auth::enforce_display_retention(outside, unconfigured, stopping)
			.await
	})
	.await
	.unwrap();

	let (_, pending) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/registrations"),
			Some(context.as_str()),
			Value::Null,
		)
		.await;
	assert_eq!(
		pending[0]["identity"]["verified_email"], "bob@example.com",
		"{pending}"
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn registration_status_coexists_with_an_identity_read_lease(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let person = d.person("registration-status-reader").await;
	let mut lease = d
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	{
		use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
		aidash_server::database::lock_order::scalar_one::<Uuid>(
			lease.as_mut(),
			aidash_server::database::lock_order::LockResource::DashboardIdentities,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				person.identity,
			)],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("dashboard_identities"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(person.identity)))
				.to_owned(),
		)
		.await
		.unwrap();
	}
	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		d.as_person(&person, "GET", "/auth/registration", None, Value::Null),
	)
	.await
	.expect("reading registration status must not wait for the identity's read lease");
	assert_eq!(status, 200, "{body}");
	assert!(body.is_null(), "{body}");
	lease.rollback().await.unwrap();
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn display_retention_follows_the_request_that_ended_last(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Arrange: Bob holds Invitation requests to two Tenants, the first made
	// before the second.
	let d = Deployment::new(runtime, TenancyRules::of(Offering::SelfHosted)).await;
	let bob = d.person("bob").await;
	let mut requests = Vec::new();
	for label in ["First", "Second"] {
		let (_, created) = d
			.as_deployment_administrator("POST", "/api/tenants", json!({"label":label}))
			.await;
		let tenant = created["name"].as_str().unwrap().to_owned();
		let (status, invitation) = d
			.as_deployment_administrator(
				"POST",
				&format!("/api/tenants/{tenant}/invitations"),
				json!({"join_directly":false}),
			)
			.await;
		assert_eq!(status, 201, "{invitation}");
		let (status, request) = d
			.as_person(
				&bob,
				"POST",
				"/auth/invitations/redeem",
				None,
				json!({"tenant":tenant,"secret":invitation["secret"]}),
			)
			.await;
		assert_eq!(status, 200, "{request}");
		requests.push(request["id"].as_str().unwrap().to_owned());
	}
	let reject = async |id: &str| {
		let (status, body) = d
			.as_deployment_administrator(
				"POST",
				&format!("/api/dashboard/registrations/{id}/reject"),
				json!({}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	};

	// Act: the later request ends first, Bob's claims are observed again, and
	// then the earlier request ends.
	reject(&requests[1]).await;
	sqlx::query(
		"UPDATE dashboard_identities SET display_observed_at = clock_timestamp() WHERE id = $1",
	)
	.bind(bob.identity)
	.execute(d.federation.store.pool.driver())
	.await
	.unwrap();
	reject(&requests[0]).await;

	// Assert: the observation preceded the last request's end, so nothing
	// retains the Display Attributes that request showed.
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_identities WHERE id = '{}' AND verified_email IS NULL AND display_name IS NULL",
			bob.identity
		))
		.await,
		1
	);
	d.finish().await;
}

#[path = "tenancy/deletion.rs"]
mod deletion;

#[path = "tenancy/demo_data.rs"]
mod demo_data;
#[path = "tenancy/duty_templates.rs"]
mod duty_templates;
#[path = "tenancy/exchange.rs"]
mod exchange;
#[path = "tenancy/nodes.rs"]
mod nodes;
#[path = "tenancy/registrations.rs"]
mod registrations;
#[path = "tenant_authority.rs"]
mod tenant_authority;
#[path = "tenancy/time_zones.rs"]
mod time_zones;

#[rstest::rstest]
#[tokio::test]
async fn invitation_direct_join_records_issuer_approval(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("direct-issuer").await;
	let bob = d.person("direct-holder").await;
	let (_, created) = d
		.as_person(
			&alice,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Direct"}),
		)
		.await;
	let tenant = created["name"].as_str().unwrap();
	let context = d.context(&alice, tenant).await;
	let (status, invitation) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(&context),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, registration) = d
		.as_person(
			&bob,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "approved");
	assert!(d.context_or_none(&bob, tenant).await.is_some());
	let subject: String = sqlx::query_scalar(
		"SELECT subject FROM dashboard_mappings WHERE tenant = $1 AND identity_id = $2 AND enabled",
	)
	.bind(tenant)
	.bind(bob.identity)
	.fetch_one(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, policy) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/authorization/{tenant}"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{policy}");
	assert_eq!(
		policy["bundle"]["subjects"][subject.as_str()]["groups"],
		json!(["members"])
	);
	let count: (i64,) = sqlx::query_as("SELECT count(*) FROM dashboard_administration_history WHERE action = 'registration.approve' AND actor_identity_id = $1 AND invitation_id = $2 AND \"groups\" = '[\"members\"]'::jsonb")
		.bind(alice.identity)
		.bind(Uuid::parse_str(invitation["id"].as_str().unwrap()).unwrap())
		.fetch_one(d.federation.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(count.0, 1);
	let (status, overview) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/invitation-approvals"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	assert_eq!(overview.as_array().unwrap().len(), 1);
	assert_eq!(
		overview[0]["identity"]["verified_email"],
		"direct-holder@example.com"
	);
	let (status, body) = d
		.as_deployment_administrator(
			"GET",
			&format!("/api/tenants/{tenant}/invitation-approvals"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let bob_context = d.context(&bob, tenant).await;
	let (status, member_overview) = d
		.as_person(
			&bob,
			"GET",
			&format!("/api/tenants/{tenant}/invitation-approvals"),
			Some(&bob_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403, "{member_overview}");
	let neighbour = d.person("neighbour-owner").await;
	let (status, created) = d
		.as_person(
			&neighbour,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Other"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let other = created["name"].as_str().unwrap();
	let other_context = d.context(&neighbour, other).await;
	let (status, other_notices) = d
		.as_person(
			&neighbour,
			"GET",
			&format!("/api/tenants/{other}/invitation-approvals"),
			Some(&other_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{other_notices}");
	assert_eq!(other_notices, json!([]));
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_waits_when_issuing_deployment_administrator_loses_grant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let issuer = d.person("former-admin").await;
	let holder = d.person("waiting-holder").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(issuer.identity)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, created) = d
		.as_person(
			&issuer,
			"POST",
			"/api/tenants",
			Some("deployment_administrator"),
			json!({"label":"Team"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let tenant = created["name"].as_str().unwrap();
	let (status, invitation) = d
		.as_person(
			&issuer,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some("deployment_administrator"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	sqlx::query("UPDATE dashboard_deployment_administrator_grants SET enabled = false, revision = revision + 1 WHERE identity_id = $1")
		.bind(issuer.identity).execute(d.federation.store.pool.fixture_driver()).await.unwrap();
	let (status, registration) = d
		.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "pending");
	assert!(d.context_or_none(&holder, tenant).await.is_none());
	d.finish().await;
}

#[rstest::rstest]
#[case("expiry")]
#[case("withdrawal")]
#[case("grant revocation")]
#[tokio::test]
async fn host_token_names_tenant_creator_and_stops_when_its_authority_ends(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] end: &str,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let person = d.person("host-administrator-lifecycle").await;
	let pool = &d.federation.store.pool;
	assert!(
		test_root(async |outside| deployment_administrator_token::issue(
			outside,
			pool,
			person.identity,
			3600
		)
		.await)
		.await
		.is_err()
	);
	let issued = d.issue_host_token(&person).await;
	assert!(
		test_root(async |outside| deployment_administrator_token::issue(
			outside,
			pool,
			person.identity,
			3601
		)
		.await)
		.await
		.is_err()
	);
	let (status, created, _) = d
		.send(
			"POST",
			"/api/tenants",
			None,
			None,
			Some(&issued.token),
			json!({"label":"Host credential"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let recorded: Uuid =
		sqlx::query_scalar("SELECT created_by_identity FROM tenants WHERE name = $1")
			.bind(created["name"].as_str().unwrap())
			.fetch_one(pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(recorded, person.identity);
	let end_authority = match end {
		"expiry" => {
			"UPDATE deployment_administrator_tokens SET expires_at = clock_timestamp() WHERE identity_id = $1"
		}
		"withdrawal" => "DELETE FROM deployment_administrator_tokens WHERE identity_id = $1",
		"grant revocation" => {
			"UPDATE dashboard_deployment_administrator_grants SET enabled = false, revision = revision + 1 WHERE identity_id = $1"
		}
		_ => unreachable!(),
	};
	sqlx::query(end_authority)
		.bind(person.identity)
		.execute(pool.fixture_driver())
		.await
		.unwrap();
	let (status, refused, _) = d
		.send(
			"POST",
			"/api/tenants",
			None,
			None,
			Some(&issued.token),
			json!({"label":"Refused"}),
		)
		.await;
	assert_eq!(
		status,
		if end == "grant revocation" { 403 } else { 401 },
		"{refused}"
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_waits_when_host_tokens_issuing_grant_is_revoked(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let holder = d.person("rotated-bearer-holder").await;
	let first_holder = d.person("current-bearer-holder").await;
	let (_, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Team"}))
		.await;
	let tenant = created["name"].as_str().unwrap();
	let (status, first) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{first}");
	let (status, joined) = d
		.as_person(
			&first_holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":first["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{joined}");
	assert_eq!(joined["status"], "approved");
	let issuer: Uuid =
		sqlx::query_scalar("SELECT issued_by_identity FROM tenant_invitations WHERE id = $1")
			.bind(Uuid::parse_str(first["id"].as_str().unwrap()).unwrap())
			.fetch_one(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(issuer, d.host_token().await.identity_id);
	let (status, invitation) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	sqlx::query("UPDATE dashboard_deployment_administrator_grants SET enabled = false, revision = revision + 1 WHERE identity_id = $1")
		.bind(issuer)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, registration) = d
		.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "pending");
	assert!(d.context_or_none(&holder, tenant).await.is_none());
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deployment_administrator_can_issue_an_immediate_administrator_invitation(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let issuer = d.person("granted-issuer").await;
	let holder = d.person("first-administrator").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(issuer.identity)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, created) = d
		.as_person(
			&issuer,
			"POST",
			"/api/tenants",
			Some("deployment_administrator"),
			json!({"label":"Team"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let tenant = created["name"].as_str().unwrap();
	let (status, invitation) = d
		.as_person(
			&issuer,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some("deployment_administrator"),
			json!({"groups":["administrators"]}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, registration) = d
		.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "approved");
	let context = d.context(&holder, tenant).await;
	let (status, overview) = d
		.as_person(
			&holder,
			"GET",
			&format!("/api/tenants/{tenant}/administration"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	let (status, notices) = d
		.as_person(
			&holder,
			"GET",
			&format!("/api/tenants/{tenant}/invitation-approvals"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{notices}");
	assert_eq!(notices[0]["identity"]["id"], holder.identity.to_string());
	assert!(
		overview["actions"]
			.as_array()
			.unwrap()
			.contains(&json!("registration.approve"))
	);
	let count: i64 = sqlx::query_scalar("SELECT count(*) FROM dashboard_administration_history WHERE action = 'registration.approve' AND actor_identity_id = $1 AND invitation_id = $2 AND \"groups\" = '[\"administrators\"]'::jsonb")
		.bind(issuer.identity).bind(Uuid::parse_str(invitation["id"].as_str().unwrap()).unwrap())
		.fetch_one(d.federation.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(count, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn direct_invitation_gives_a_returning_member_only_its_proposed_groups(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let owner = d.person("return-owner").await;
	let returning = d.person("return-member").await;
	let (_, created) = d
		.as_person(
			&owner,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Team"}),
		)
		.await;
	let tenant = created["name"].as_str().unwrap();
	let owner_context = d.context(&owner, tenant).await;
	let old_context = d
		.admit(
			tenant,
			&returning,
			"old-administrator",
			json!(["administrators"]),
		)
		.await;
	let (status, body) = d
		.as_person(
			&returning,
			"POST",
			&format!("/api/tenants/{tenant}/leave"),
			Some(&old_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 204, "{body}");
	let (status, invitation) = d
		.as_person(
			&owner,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(&owner_context),
			json!({"groups":["members"]}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, registration) = d
		.as_person(
			&returning,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "approved");
	let new_context = d.context(&returning, tenant).await;
	let (status, overview) = d
		.as_person(
			&returning,
			"GET",
			&format!("/api/tenants/{tenant}/administration"),
			Some(&new_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	assert!(
		!overview["actions"]
			.as_array()
			.unwrap()
			.contains(&json!("registration.approve"))
	);
	let subject: String = sqlx::query_scalar(
		"SELECT subject FROM dashboard_mappings WHERE tenant = $1 AND identity_id = $2 AND enabled",
	)
	.bind(tenant)
	.bind(returning.identity)
	.fetch_one(d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(subject, "old-administrator");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_deployment_issuer_share_lease_and_self_approval(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let issuer = d.person("invitation-deployment-issuer").await;
	let holder = d.person("invitation-share-holder").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(issuer.identity)
		.execute(d.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, created) = d
		.as_person(
			&issuer,
			"POST",
			"/api/tenants",
			Some("deployment_administrator"),
			json!({"label":"Team"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let tenant = created["name"].as_str().unwrap();
	let path = format!("/api/tenants/{tenant}/invitations");
	let (status, invitation) = d
		.as_person(
			&issuer,
			"POST",
			&path,
			Some("deployment_administrator"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	// The request boundary holds this same identity lease on another connection.
	let mut lease = d
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	{
		use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
		aidash_server::database::lock_order::scalar_one::<Uuid>(
			lease.as_mut(),
			aidash_server::database::lock_order::LockResource::DashboardIdentities,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				issuer.identity,
			)],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("dashboard_identities"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(issuer.identity)))
				.to_owned(),
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::scalar_one::<Uuid>(
			lease.as_mut(),
			aidash_server::database::lock_order::LockResource::DashboardDeploymentAdministratorGrants,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				issuer.identity,
			)],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("identity_id"))
				.from(Alias::new("dashboard_deployment_administrator_grants"))
				.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(issuer.identity)))
				.to_owned(),
		)
		.await
		.unwrap();
	}
	let (status, registration) = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		d.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		),
	)
	.await
	.expect("redemption must coexist with the administrator boundary lease");
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "approved");
	lease.rollback().await.unwrap();

	let (status, invitation) = d
		.as_person(
			&issuer,
			"POST",
			&path,
			Some("deployment_administrator"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let link = json!({"tenant":tenant,"secret":invitation["secret"]});
	let (status, registration) = d
		.as_person(
			&issuer,
			"POST",
			"/auth/invitations/redeem",
			None,
			link.clone(),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "pending");
	assert!(d.context_or_none(&issuer, tenant).await.is_none());
	let (status, _) = d
		.as_person(&issuer, "POST", "/auth/invitations/redeem", None, link)
		.await;
	assert_eq!(status, 404);
	d.finish().await;
}
