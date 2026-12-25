//! The `demo-data` command (#432, ADR 0079, ADR 0080) against PostgreSQL. The
//! real `manage` binary runs with the migration owner's login, as the
//! migration Job runs it, so these tests also prove that the command works
//! under `FORCE ROW LEVEL SECURITY` with that login.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../execution/tests/support/native_database.rs"]
mod native_database;
use aidash_server::apps::identity::models::{
	AuthorizationBundle, AuthorizationCatalog, AuthorizationCatalogHistory, DemoDataLoad,
	DemoReservation, DemoTenant, Node, Tenant,
};
use aidash_server::apps::identity::services::tenant_purge;
use aidash_server::registry::Search;
use aidash_server::store::Store;
use native_database::{DatabaseFixture, database};
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const DEPLOYMENT: &str = "aidash://demo-data-test";

/// The structure the repository checks in, which every Environment loads.
fn structure() -> Value {
	let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/demo-data/structure.json");
	serde_json::from_slice(&std::fs::read(path).expect("deploy/demo-data/structure.json exists"))
		.expect("the checked-in structure is JSON")
}

/// Settings for the command; the guard is off unless `enabled`.
fn settings(directory: &Path, enabled: bool) {
	std::fs::write(
		directory.join("base.toml"),
		format!(
			r#"[core]
secret_key = "demo-data-fixture-secret-key-not-for-production-at-least-50-bytes"
[deployment]
id = {DEPLOYMENT:?}
endpoint = "http://127.0.0.1:8080"
[demo_data]
enabled = {enabled}
"#
		),
	)
	.unwrap();
}

async fn command(f: &DatabaseFixture, directory: &Path, structure: &Path) -> std::process::Output {
	command_with_people(f, directory, structure, None).await
}

async fn command_with_people(
	f: &DatabaseFixture,
	directory: &Path,
	structure: &Path,
	people: Option<&Path>,
) -> std::process::Output {
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
	command.arg("demo-data").arg("--from").arg(structure);
	if let Some(path) = people {
		command.arg("--people").arg(path);
	}
	command
		// The migration Job's login: it owns every table.
		.env("DATABASE_URL", &f.owner_url)
		.env("REINHARDT_SETTINGS_DIR", directory)
		.env("REINHARDT_ENV", "local")
		.env_remove("AIDASH_DEMO_DATA_ENABLED")
		.stdin(std::process::Stdio::null())
		.kill_on_drop(true)
		.output()
		.await
		.expect("spawn manage demo-data")
}

#[rstest]
#[tokio::test]
async fn demo_inputs_are_validated_before_writes_and_people_load_additively(
	#[future] database: DatabaseFixture,
) {
	let f = database.await;
	let directory = tempfile::tempdir().unwrap();
	settings(directory.path(), true);
	let structure = write(
		directory.path(),
		"structure.json",
		&json!({"tenants":[{"key":"team","label":"Demo Team"}]}),
	);
	let person = json!({
		"email":"  Reserved@Example.com  ","tenant":"team","subject":"owner","role":"administrator"
	});
	let colleague = json!({
		"email":"member@example.com","tenant":"team","subject":"colleague","role":"member"
	});
	let duplicate = json!({
		"email":"reserved@example.com","tenant":"team","subject":"colleague","role":"member"
	});
	let empty = rows(&f).await;
	let reservations = async || {
		f.fixture(async |tx| {
			let records = DemoReservation::objects().all().all_with_db(tx).await?;
			Ok(records
				.into_iter()
				.map(|row| (row.email, (row.tenant, row.subject, row.spent_by_id)))
				.collect::<BTreeMap<_, _>>())
		})
		.await
	};
	let tenant = json!({"key":"team","label":"Demo Team"});
	for (tenants, reason) in [
		(
			json!([tenant, {"key":"team","label":"Other Team"}]),
			"appears twice",
		),
		(
			json!([{"key":"UpperCase","label":"Demo Team"}]),
			"must match [a-z]",
		),
		(
			json!([tenant, {"key":"other","label":"Other Team",
				"subjects":[{"id":"guest","groups":["operators"]}]}]),
			"group \"operators\" must be",
		),
		(
			json!([tenant, {"key":"other","label":"Other Team","approvals":[
				{"entry":{"id":"example-tool","version":"1.0.0"},"groups":[]}
			]}]),
			"approval of example-tool@1.0.0 names no group",
		),
	] {
		let invalid = write(
			directory.path(),
			"invalid.json",
			&json!({"tenants":tenants}),
		);
		let refused = command(&f, directory.path(), &invalid).await;
		assert!(!refused.status.success());
		assert!(stderr(&refused).contains(reason), "{}", stderr(&refused));
		assert_eq!(rows(&f).await, empty);
		assert!(reservations().await.is_empty());
	}
	for (override_value, field, reason) in [
		(json!("other"), "tenant", "is not a structure key"),
		(
			json!("private address@example.com"),
			"email",
			"must have one @",
		),
		(json!("operator"), "role", "unknown variant"),
	] {
		let mut invalid = person.clone();
		invalid[field] = override_value;
		let people = write(
			directory.path(),
			"people.json",
			&json!({"people":[colleague, invalid]}),
		);
		let refused = command_with_people(&f, directory.path(), &structure, Some(&people)).await;
		let diagnostic = stderr(&refused);
		assert!(!refused.status.success());
		assert!(diagnostic.contains(reason), "{diagnostic}");
		assert!(!diagnostic.contains("private address@example.com"));
		assert_eq!(rows(&f).await, empty);
		assert!(reservations().await.is_empty());
	}
	let people = write(
		directory.path(),
		"people.json",
		&json!({"people":[person, duplicate]}),
	);
	let refused = command_with_people(&f, directory.path(), &structure, Some(&people)).await;
	let diagnostic = stderr(&refused);
	assert!(!refused.status.success());
	assert!(
		diagnostic.contains("record 2 reserves the same address twice"),
		"{diagnostic}"
	);
	assert!(!diagnostic.to_lowercase().contains("reserved@example.com"));
	assert_eq!(rows(&f).await, empty);
	assert!(reservations().await.is_empty());

	let people = write(
		directory.path(),
		"people.json",
		&json!({"people":[person, colleague]}),
	);
	let loaded = command_with_people(&f, directory.path(), &structure, Some(&people)).await;
	assert!(loaded.status.success(), "{}", stderr(&loaded));
	let initial = rows(&f).await;
	assert_eq!(initial.loads, 1);
	let tenant = &initial.tenants["team"];
	assert_eq!(
		initial.policies[tenant].1["owner"]["groups"],
		json!(["administrators"])
	);
	assert_eq!(
		initial.policies[tenant].1["colleague"]["groups"],
		json!(["members"])
	);
	let reserved = reservations().await;
	assert_eq!(reserved.len(), 2);
	assert_eq!(
		reserved["reserved@example.com"],
		(tenant.clone(), "owner".into(), None)
	);
	assert_eq!(
		reserved["member@example.com"],
		(tenant.clone(), "colleague".into(), None)
	);

	// Reformatting either input keeps the digest. Dropping a person from a
	// later input must preserve the existing reservation and its subject.
	std::fs::write(&people, json!({"people":[person, colleague]}).to_string()).unwrap();
	let replay = command_with_people(&f, directory.path(), &structure, Some(&people)).await;
	assert!(replay.status.success(), "{}", stderr(&replay));
	assert!(stdout(&replay).contains("Demo data unchanged"));
	assert_eq!(rows(&f).await, initial);
	let smaller = write(directory.path(), "people.json", &json!({"people":[person]}));
	let changed = command_with_people(&f, directory.path(), &structure, Some(&smaller)).await;
	assert!(changed.status.success(), "{}", stderr(&changed));
	let latest = rows(&f).await;
	assert_eq!(latest.loads, 2);
	assert_eq!(latest.policies, initial.policies);
	assert_eq!(reservations().await, reserved);
}

fn stdout(output: &std::process::Output) -> String {
	String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
	String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write(directory: &Path, name: &str, document: &Value) -> PathBuf {
	let path = directory.join(name);
	std::fs::write(&path, serde_json::to_vec_pretty(document).unwrap()).unwrap();
	path
}

/// Everything the command writes, read back in the test-fixture scope.
#[derive(Debug, PartialEq)]
struct Rows {
	/// Structure key to Tenant name.
	tenants: BTreeMap<String, String>,
	/// Tenant name to its default Node address.
	nodes: BTreeMap<String, aidash_domain::nodes::NodeAddress>,
	/// Tenant name to its policy revision and subjects.
	policies: BTreeMap<String, (i64, Value)>,
	/// Tenant name to the approved `id@version` entries.
	approved: BTreeMap<String, Vec<String>>,
	history: usize,
	loads: usize,
	/// The number of Tenants of any kind.
	roots: usize,
}

async fn rows(f: &DatabaseFixture) -> Rows {
	f.fixture(async |tx| {
		let tenants = DemoTenant::objects()
			.all()
			.all_with_db(tx)
			.await?
			.into_iter()
			.map(|named| (named.key, named.tenant))
			.collect();
		let deployment = aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap();
		let nodes: BTreeMap<_, _> = Node::objects()
			.filter(Node::field_is_default().eq(true))
			.all_with_db(tx)
			.await?
			.into_iter()
			.map(|node| {
				(
					node.tenant,
					aidash_domain::nodes::NodeAddress {
						deployment: deployment.clone(),
						node: aidash_domain::nodes::NodeName::parse(&node.name).unwrap(),
					},
				)
			})
			.collect();
		let policies = AuthorizationBundle::objects()
			.all()
			.all_with_db(tx)
			.await?
			.into_iter()
			.map(|bundle| {
				(
					bundle.tenant,
					(bundle.revision, bundle.document.0["subjects"].clone()),
				)
			})
			.collect();
		let mut approved: BTreeMap<String, Vec<String>> = BTreeMap::new();
		for binding in AuthorizationCatalog::objects()
			.all()
			.all_with_db(tx)
			.await?
		{
			assert!(binding.enabled);
			assert_eq!(binding.node, nodes[&binding.tenant].node.as_str());
			approved
				.entry(binding.tenant)
				.or_default()
				.push(format!("{}@{}", binding.entry_key, binding.entry_version));
		}
		approved.values_mut().for_each(|entries| entries.sort());
		Ok(Rows {
			tenants,
			nodes,
			policies,
			approved,
			history: AuthorizationCatalogHistory::objects()
				.count_with_conn(tx)
				.await? as usize,
			loads: DemoDataLoad::objects().count_with_conn(tx).await? as usize,
			roots: Tenant::objects().count_with_conn(tx).await? as usize,
		})
	})
	.await
}

#[rstest]
#[tokio::test]
async fn demo_data_loads_once_and_adds_only_what_is_missing(#[future] database: DatabaseFixture) {
	// Arrange: a migrated database, as the migration Job leaves it.
	let f = database.await;
	let directory = tempfile::tempdir().unwrap();
	let inputs = tempfile::tempdir().unwrap();
	let original = write(inputs.path(), "structure.json", &structure());

	// Act / Assert: the guard is off, so nothing is written.
	settings(directory.path(), false);
	let refused = command(&f, directory.path(), &original).await;
	assert!(!refused.status.success());
	assert!(
		stderr(&refused).contains("demo-data is off"),
		"{}",
		stderr(&refused)
	);
	let empty = rows(&f).await;
	assert_eq!(
		(
			empty.roots,
			empty.loads,
			empty.tenants.len(),
			empty.policies.len()
		),
		(0, 0, 0, 0)
	);

	// Act: the first load with the guard on.
	settings(directory.path(), true);
	let first = command(&f, directory.path(), &original).await;
	// Assert: every step ran.
	assert!(first.status.success(), "{}", stderr(&first));
	assert!(
		stdout(&first).contains("Demo data loaded"),
		"{}",
		stdout(&first)
	);
	let loaded = rows(&f).await;
	f.fixture(async |tx| {
		for binding in AuthorizationCatalog::objects()
			.all()
			.all_with_db(tx)
			.await?
		{
			let carries = matches!(
				binding.entry_key.as_str(),
				"aidash.compaction-decider"
					| "research-assistant"
					| "summarizer" | "support-triage"
			);
			assert_eq!(binding.carry_over, carries, "{}", binding.entry_key);
			// A model approval spans every Node (#1154).
			let deployment = carries || binding.entry_key.starts_with("demo-gpt");
			assert_eq!(
				binding.scope,
				if deployment { "deployment" } else { "node" },
				"{}",
				binding.entry_key
			);
		}
		Ok(())
	})
	.await;
	assert_eq!(loaded.loads, 1);
	assert_eq!(loaded.roots, 2);
	assert_eq!(
		loaded.tenants.keys().cloned().collect::<Vec<_>>(),
		["acme", "globex"]
	);
	let acme = &loaded.tenants["acme"];
	let globex = &loaded.tenants["globex"];
	let subjects = |rows: &Rows, tenant: &str| -> Vec<String> {
		rows.policies[tenant]
			.1
			.as_object()
			.unwrap()
			.keys()
			.cloned()
			.collect()
	};
	for fictional in ["morgan", "dana", "sam"] {
		assert!(subjects(&loaded, acme).contains(&fictional.to_owned()));
	}
	assert_eq!(
		loaded.policies[acme].1["dana"]["groups"],
		json!(["members"])
	);
	assert_eq!(
		loaded.policies[acme].1["morgan"]["groups"],
		json!(["administrators"])
	);
	for fictional in ["riley", "jordan"] {
		assert!(subjects(&loaded, globex).contains(&fictional.to_owned()));
	}
	// Approving an agent version made the agent a subject of the policy.
	let agent =
		aidash_server::domain::qualified_agent(&loaded.nodes[acme], "research-assistant", "1.0.0");
	assert!(loaded.policies[acme].1.get(&agent).is_some());
	assert_eq!(
		loaded.approved[acme],
		[
			"demo-gpt-4o-mini@1.0.0",
			"research-assistant@1.0.0",
			"summarizer@1.0.0",
			"weather-lookup@1.0.0"
		]
	);
	assert_eq!(
		loaded.approved[globex],
		["demo-gpt-4o-mini@1.0.0", "support-triage@1.0.0"]
	);
	assert_eq!(loaded.history, 6);
	// The Registry holds the entries, with the tool bound to this Deployment.
	let registry = aidash_server::apps::registry::repositories::Registry::new(
		f.pool().await,
		&aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new(acme.clone()).unwrap();
	let tool = aidash_server::database::test_root(async |outside| {
		registry
			.get(outside, &tenant, "weather-lookup", "1.0.0")
			.await
	})
	.await
	.unwrap();
	assert_eq!(tool.config["registry_deployment"], DEPLOYMENT);
	let listed = aidash_server::database::test_root(async |outside| {
		registry.list(outside, &tenant, &Search::default()).await
	})
	.await
	.unwrap();
	assert!(listed.iter().any(|entry| entry.id == "research-assistant"));

	// Act: the same inputs again.
	let again = command(&f, directory.path(), &original).await;
	// Assert: nothing changed, down to the policy revisions.
	assert!(again.status.success(), "{}", stderr(&again));
	assert!(
		stdout(&again).contains("Demo data unchanged"),
		"{}",
		stdout(&again)
	);
	assert_eq!(rows(&f).await, loaded);

	// Act: a changed structure adds a subject and tries to regroup another.
	let mut changed = structure();
	let subjects = changed["tenants"][0]["subjects"].as_array_mut().unwrap();
	subjects.push(json!({"id": "casey", "groups": ["members"]}));
	subjects[1]["groups"] = json!(["administrators"]);
	let changed = write(inputs.path(), "changed.json", &changed);
	let second = command(&f, directory.path(), &changed).await;
	// Assert: the new subject is added, the existing one is left as it was, and
	// everything else is untouched.
	assert!(second.status.success(), "{}", stderr(&second));
	assert!(
		stdout(&second).contains("Demo data loaded"),
		"{}",
		stdout(&second)
	);
	let extended = rows(&f).await;
	assert_eq!(extended.tenants, loaded.tenants);
	assert_eq!(extended.roots, 2);
	assert_eq!(extended.loads, 2);
	assert_eq!(extended.approved, loaded.approved);
	assert_eq!(extended.history, loaded.history);
	assert_eq!(extended.policies[acme].0, loaded.policies[acme].0 + 1);
	assert_eq!(
		extended.policies[acme].1["casey"]["groups"],
		json!(["members"])
	);
	assert_eq!(
		extended.policies[acme].1["dana"],
		loaded.policies[acme].1["dana"]
	);
	assert_eq!(extended.policies[globex], loaded.policies[globex]);

	// Act: an entry whose content changed under the same id and version.
	let mut edited = structure();
	edited["tenants"][0]["registry"][3]["config"]["instructions"] = json!("Say less.");
	let edited = write(inputs.path(), "edited.json", &edited);
	let third = command(&f, directory.path(), &edited).await;
	// Assert: the load fails loudly, names the entry and records nothing.
	assert!(!third.status.success());
	assert!(
		stderr(&third).contains("summarizer@1.0.0"),
		"{}",
		stderr(&third)
	);
	assert_eq!(rows(&f).await, extended);
}

/// A Demo Tenant a reviewer deleted stays deleted after its grace-period
/// purge. Its structure key still resolves to the purged Tenant through
/// `demo_tenants`, so a later load with changed inputs must not create a
/// replacement Tenant for the key.
#[rstest]
#[tokio::test]
async fn a_purged_demo_tenant_is_not_recreated_by_a_changed_load(
	#[future] database: DatabaseFixture,
) {
	// Arrange: a loaded Deployment.
	let f = database.await;
	let directory = tempfile::tempdir().unwrap();
	let inputs = tempfile::tempdir().unwrap();
	settings(directory.path(), true);
	let original = write(inputs.path(), "structure.json", &structure());
	let first = command(&f, directory.path(), &original).await;
	assert!(first.status.success(), "{}", stderr(&first));
	let loaded = rows(&f).await;
	let acme = loaded.tenants["acme"].clone();
	let globex = loaded.tenants["globex"].clone();

	// The reviewer deleted one Demo Tenant and its grace period ended.
	let pool = f.connection.clone().into_postgres().unwrap();
	sqlx::query(
		"INSERT INTO tenant_deletions \
		 (id, tenant, deleted_at, deleted_by_kind, purge_after, purge_failures) \
		 VALUES ($1, $2, now() - interval '2 seconds', 'deployment_administrator', \
		 now() - interval '1 second', 0)",
	)
	.bind(Uuid::new_v4())
	.bind(acme.as_str())
	.execute(&pool)
	.await
	.unwrap();
	let store = Store::from_pool(
		pool.clone(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap();

	// Act: purge the Tenant's rows. The Store shares the fixture's pool, so it
	// stays open for the reload below.
	aidash_server::database::test_root(async |outside| {
		tenant_purge::sweep(outside, &store, 365).await
	})
	.await
	.unwrap();

	// Assert: the key-to-tombstone mapping survived the purge.
	let mapping = f
		.fixture(async |tx| {
			Ok(DemoTenant::objects()
				.filter(DemoTenant::field_key().eq("acme"))
				.all_with_db(tx)
				.await?)
		})
		.await;
	assert_eq!(mapping.len(), 1);
	assert_eq!(mapping[0].tenant, acme);

	// Act: a changed structure forces another load.
	let mut changed = structure();
	changed["tenants"][1]["subjects"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id": "casey", "groups": ["members"]}));
	let changed = write(inputs.path(), "changed.json", &changed);
	let reload = command(&f, directory.path(), &changed).await;

	// Assert: the purged Tenant keeps its key and gets nothing; the live
	// Tenant still receives its new subject.
	assert!(reload.status.success(), "{}", stderr(&reload));
	let after = rows(&f).await;
	assert_eq!(after.tenants, loaded.tenants);
	assert_eq!(after.roots, loaded.roots);
	assert_eq!(after.tenants["acme"], acme);
	assert_eq!(after.tenants["globex"], globex);
	assert!(!after.policies.contains_key(&acme));
	assert!(after.policies.contains_key(&globex));
	assert_eq!(after.loads, 2);
}
