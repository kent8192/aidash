//! A Tenant's Nodes: the default Node every Tenant starts with, "Nodes per
//! Tenant" and a Tier's limit, and who may list, create and relabel them
//! (#241), over HTTP and PostgreSQL.
use super::*;
use aidash_application::ports::nodes::TierLimits;

/// A Tier that allows one Node, like the Free Tier #242 describes.
struct OneNode;

#[async_trait::async_trait]
impl TierLimits for OneNode {
	async fn nodes(
		&self,
		_: &aidash_domain::tenancy::TenantName,
	) -> aidash_application::Result<Option<u32>> {
		Ok(Some(1))
	}
}

impl Deployment {
	pub(super) async fn node_tenant(&self, person: &Person, label: &str) -> (String, String) {
		let (status, created) = self
			.as_person(person, "POST", "/api/tenants", None, json!({"label":label}))
			.await;
		assert_eq!(status, 201, "{created}");
		let tenant = created["name"].as_str().unwrap().to_owned();
		let context = self.context(person, &tenant).await;
		(tenant, context)
	}

	pub(super) async fn nodes_of(
		&self,
		person: &Person,
		context: &str,
		tenant: &str,
	) -> Vec<Value> {
		let (status, nodes) = self
			.as_person(
				person,
				"GET",
				&format!("/api/tenants/{tenant}/nodes"),
				Some(context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{nodes}");
		nodes.as_array().unwrap().clone()
	}

	pub(super) async fn create_node(
		&self,
		person: &Person,
		context: &str,
		tenant: &str,
		label: &str,
	) -> (u16, Value) {
		self.as_person(
			person,
			"POST",
			&format!("/api/tenants/{tenant}/nodes"),
			Some(context),
			json!({"label":label}),
		)
		.await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn every_way_to_create_a_tenant_leaves_one_default_node(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			personal_tenants: true,
			..open_rules()
		},
	)
	.await;
	let alice = d.person("alice").await;
	let (status, created) = d
		.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Research"}))
		.await;
	assert_eq!(status, 201, "{created}");
	let (by_person, context) = d.node_tenant(&alice, "Team").await;
	let (status, session) = d
		.as_person(&alice, "GET", "/auth/session", None, Value::Null)
		.await;
	assert_eq!(status, 200, "{session}");
	assert!(session["personal_account"].as_bool().unwrap(), "{session}");

	let tenants = d.count("SELECT count(*) FROM tenants").await;
	assert_eq!(tenants, 3);
	assert_eq!(
		d.count("SELECT count(*) FROM nodes WHERE is_default").await,
		tenants
	);
	assert_eq!(d.count("SELECT count(*) FROM nodes").await, tenants);
	assert_eq!(d.count("SELECT count(*) FROM node_names").await, tenants);
	assert_eq!(
		d.count("SELECT count(*) FROM tenants t JOIN node_names n ON n.tenant=t.name WHERE t.home_cell='default' AND n.cell=t.home_cell").await,
		tenants
	);
	let nodes = d.nodes_of(&alice, &context, &by_person).await;
	assert_eq!(nodes.len(), 1, "{nodes:?}");
	assert_eq!(nodes[0]["default"], true);
	assert_eq!(nodes[0]["label"], "Default");
	let name = nodes[0]["name"].as_str().unwrap();
	assert_assigned_name(name);
	assert_eq!(
		nodes[0]["address"],
		format!("{}/{name}", d.federation.config.deployment)
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn nodes_per_tenant_refuses_a_creation_beyond_the_rule(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;

	let labels: Vec<_> = (1..=12).map(|index| format!("Node {index}")).collect();
	let created = join_all(
		labels
			.iter()
			.map(|label| d.create_node(&alice, &context, &tenant, label)),
	)
	.await;

	let accepted = created.iter().filter(|(status, _)| *status == 201).count();
	assert_eq!(
		accepted, 9,
		"the default Node plus nine reach ten: {created:?}"
	);
	assert!(
		created
			.iter()
			.filter(|(status, _)| *status != 201)
			.all(|(status, body)| *status == 403 && body["error"] == "node_limit_reached"),
		"{created:?}"
	);
	assert_eq!(d.nodes_of(&alice, &context, &tenant).await.len(), 10);
	let (status, refused) = d.create_node(&alice, &context, &tenant, "Eleventh").await;
	assert_eq!(status, 403, "{refused}");
	assert_eq!(refused["error"], "node_limit_reached");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_rule_can_be_lowered_and_a_tier_may_be_stricter(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::with_tier_limits(
		runtime,
		TenancyRules {
			nodes_per_tenant: 5,
			..open_rules()
		},
		Some(Arc::new(OneNode)),
	)
	.await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;

	let (status, refused) = d.create_node(&alice, &context, &tenant, "Second").await;

	assert_eq!(status, 403, "{refused}");
	assert_eq!(refused["error"], "node_limit_reached");
	assert_eq!(d.nodes_of(&alice, &context, &tenant).await.len(), 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn members_list_nodes_and_administrators_create_and_relabel_them(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;

	let (status, created) = d.create_node(&alice, &context, &tenant, "  Build  ").await;
	assert_eq!(status, 201, "{created}");
	assert_eq!(created["label"], "Build");
	assert_eq!(created["default"], false);
	assert_assigned_name(created["name"].as_str().unwrap());
	let node = created["name"].as_str().unwrap().to_owned();

	assert_eq!(d.nodes_of(&bob, &bob_context, &tenant).await.len(), 2);
	let (status, body) = d.create_node(&bob, &bob_context, &tenant, "Mine").await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = d
		.as_person(
			&bob,
			"PATCH",
			&format!("/api/tenants/{tenant}/nodes/{node}"),
			Some(&bob_context),
			json!({"label":"Renamed"}),
		)
		.await;
	assert_eq!(status, 403, "{body}");

	let (status, body) = d
		.as_person(
			&alice,
			"PATCH",
			&format!("/api/tenants/{tenant}/nodes/{node}"),
			Some(&context),
			json!({"label":"CI"}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["label"], "CI");
	assert_eq!(body["name"], node);
	// A relabel changes policy attributes, so each accepted actor is recorded.
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND action = 'node.update' AND actor_kind = 'tenant_administrator'")).await, 1);
	let (status, body) = d
		.as_deployment_administrator(
			"PATCH",
			&format!("/api/tenants/{tenant}/nodes/{node}"),
			json!({"label":"Deployment CI"}),
		)
		.await;
	// Tenant Nodes are Tenant settings: a Deployment Administrator relabels none (#484).
	assert_eq!(status, 403, "{body}");
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND action = 'node.update' AND actor_kind = 'deployment_administrator'")).await, 0);
	for label in ["", "   ", "line\nbreak"] {
		let (status, _) = d.create_node(&alice, &context, &tenant, label).await;
		assert_eq!(status, 400, "{label:?}");
	}
	let (status, body) = d
		.as_person(
			&alice,
			"PATCH",
			&format!("/api/tenants/{tenant}/nodes/unknown-node-00000000"),
			Some(&context),
			json!({"label":"CI"}),
		)
		.await;
	assert_eq!(status, 404, "{body}");
	let (status, administration) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/administration"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{administration}");
	let actions = administration["actions"].as_array().unwrap();
	for action in ["node.create", "node.update"] {
		assert!(
			actions.iter().any(|held| held == action),
			"{administration}"
		);
	}
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_cannot_reach_another_tenants_nodes(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (alice_tenant, alice_context) = d.node_tenant(&alice, "Alice").await;
	let (_, bob_context) = d.node_tenant(&bob, "Bob").await;

	let (status, body) = d
		.as_person(
			&bob,
			"GET",
			&format!("/api/tenants/{alice_tenant}/nodes"),
			Some(&bob_context),
			Value::Null,
		)
		.await;

	assert!(matches!(status, 403 | 404), "{status} {body}");
	let own = d.nodes_of(&alice, &alice_context, &alice_tenant).await;
	assert_eq!(own.len(), 1);
	d.finish().await;
}

impl Deployment {
	async fn thread_on(&self, person: &Person, context: &str, node: Option<&str>) -> (u16, Value) {
		let default_node;
		let node = match node {
			Some(node) => node,
			None => {
				let tenant = context.split(':').nth(1).unwrap();
				default_node = common::default_node(&self.federation.store, tenant)
					.await
					.node;
				default_node.as_str()
			}
		};
		let body = json!({
			"title":"Work","request":"Keep the work on this Node",
			"target_kind":"node","target":{"id":node,"version":"1"}
		});
		self.as_person(person, "POST", "/api/threads", Some(context), body)
			.await
	}

	/// Replaces `members`' policy so it no longer allows `node.use`.
	async fn withdraw_node_use(&self, tenant: &str) {
		let path = format!("/api/authorization/{tenant}");
		let (status, snapshot) = self
			.as_deployment_administrator("GET", &path, Value::Null)
			.await;
		assert_eq!(status, 200, "{snapshot}");
		let mut bundle = snapshot["bundle"].clone();
		for policy in bundle["policies"].as_array_mut().unwrap() {
			if let Some(actions) = policy["actions"].as_array_mut() {
				actions.retain(|action| action != "node.use");
			}
		}
		let (status, replaced) = self
			.as_deployment_administrator(
				"POST",
				&path,
				json!({"expected_revision":snapshot["revision"],"bundle":bundle}),
			)
			.await;
		assert_eq!(status, 200, "{replaced}");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_thread_goes_to_the_node_its_creator_chooses_and_may_use(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let carol = d.person("carol").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
	let (other, other_context) = d.node_tenant(&carol, "Other").await;
	let default = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, second) = d.create_node(&alice, &context, &tenant, "Build").await;
	let second = second["name"].as_str().unwrap().to_owned();
	let foreign = d.nodes_of(&carol, &other_context, &other).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();

	let (status, thread) = d.thread_on(&bob, &bob_context, None).await;
	assert_eq!(status, 200, "{thread}");
	assert_eq!(thread["node"], default);
	let (status, thread) = d.thread_on(&bob, &bob_context, Some(&second)).await;
	assert_eq!(status, 200, "{thread}");
	assert_eq!(thread["node"], second);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM threads WHERE tenant = '{tenant}' AND node = '{second}'"
		))
		.await,
		1
	);
	let (status, body) = d.thread_on(&bob, &bob_context, Some(&foreign)).await;
	assert_eq!(status, 404, "another Tenant's Node is unknown: {body}");
	let (status, body) = d
		.thread_on(&bob, &bob_context, Some("able-oak-00000000"))
		.await;
	assert_eq!(status, 404, "{body}");

	d.withdraw_node_use(&tenant).await;

	let (status, body) = d.thread_on(&bob, &bob_context, Some(&second)).await;
	assert_eq!(status, 403, "a member without node.use: {body}");
	let (status, body) = d.thread_on(&bob, &bob_context, None).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = d.thread_on(&alice, &context, Some(&second)).await;
	assert_eq!(status, 200, "an administrator holds every action: {body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn catalog_approvals_belong_to_one_node(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let first = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (_, created) = d.create_node(&alice, &context, &tenant, "Build").await;
	let second = created["name"].as_str().unwrap().to_owned();
	let issued = common::issued_credential(&d.federation.store, &tenant, "owner").await;
	let token = issued["token"].as_str().unwrap().to_owned();
	let send = async |method: &str, path: String, body: Value| {
		let (status, body, _) = d.send(method, &path, None, None, Some(&token), body).await;
		(status, body)
	};
	let (status, entry) = send(
		"POST",
		"/api/registry".into(),
		json!({"id":"probe","version":"1.0.0","kind":"skill","name":{"en":"Probe"},
			"description":{"en":"Per Node approval"},"config":{"instructions":"Use"}}),
	)
	.await;
	assert_eq!(status, 200, "{entry}");
	let approve = |node: &str, enabled: bool, revision: i64| {
		json!({"node":node,"approvals":[{"entry":{"id":"probe","version":"1.0.0"},
			"enabled":enabled,"expected_revision":revision,"scope":"node"}]})
	};
	let catalog = async |node: &str| {
		let (status, body) = send(
			"GET",
			format!("/api/authorization/{tenant}/catalog?node={node}"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{body}");
		body.as_array().unwrap().clone()
	};

	let (status, bindings) = send(
		"POST",
		format!("/api/authorization/{tenant}/catalog/approvals"),
		approve(&first, true, 0),
	)
	.await;
	assert_eq!(status, 200, "{bindings}");
	assert_eq!(bindings[0]["node"], first);
	assert_eq!(catalog(&first).await.len(), 1);
	assert!(
		catalog(&second).await.is_empty(),
		"a new Node starts without approvals"
	);

	// The same exact version is a separate decision on the other Node, with its own revision.
	let (status, bindings) = send(
		"POST",
		format!("/api/authorization/{tenant}/catalog/approvals"),
		approve(&second, true, 0),
	)
	.await;
	assert_eq!(status, 200, "{bindings}");
	let (status, bindings) = send(
		"POST",
		format!("/api/authorization/{tenant}/catalog/approvals"),
		approve(&first, false, 1),
	)
	.await;
	assert_eq!(status, 200, "{bindings}");
	assert_eq!(catalog(&first).await[0]["enabled"], false);
	assert_eq!(catalog(&second).await[0]["enabled"], true);

	let (status, body) = send(
		"POST",
		format!("/api/authorization/{tenant}/catalog/approvals"),
		approve("able-oak-00000000", true, 0),
	)
	.await;
	assert_eq!(status, 404, "a Node of no Tenant: {body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_office_preinstalls_are_subject_to_catalog_withdrawal(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Office").await;
	let node = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let mut versions = Vec::new();
	let mut offset = 0;
	loop {
		let (status, page) = d
			.as_person(
				&alice,
				"GET",
				&format!("/api/registry/versions?node={node}&offset={offset}"),
				Some(&context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{page}");
		versions.extend(page["versions"].as_array().unwrap().iter().cloned());
		let Some(next) = page["next_offset"].as_u64() else {
			break;
		};
		offset = next;
	}
	for id in [
		"anthropic-office.docx",
		"anthropic-office.pptx",
		"anthropic-office.xlsx",
	] {
		let version = versions
			.iter()
			.find(|version| version["entry"]["id"] == id)
			.unwrap_or_else(|| panic!("{id} missing from the Tenant Registry"));
		assert_eq!(version["entry"]["config"]["license"], "Apache-2.0");
		assert_eq!(version["needs_approval"], true);
		assert_eq!(version["approval"], Value::Null);
	}
	let approvals = format!("/api/authorization/{tenant}/catalog/approvals");
	for (enabled, revision) in [(true, 0), (false, 1)] {
		let (status, body) = d
			.as_person(
				&alice,
				"POST",
				&approvals,
				Some(&context),
				json!({"node":node,"approvals":[{"entry":{"id":"anthropic-office.xlsx","version":"1.0.0"},
					"enabled":enabled,"expected_revision":revision,"scope":"node"}]}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body[0]["enabled"], enabled);
	}
	aidash_server::database::test_root(async |outside| {
		d.federation.registry.seed_system(outside).await
	})
	.await
	.unwrap();
	let (status, catalog) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/authorization/{tenant}/catalog?node={node}"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{catalog}");
	let office = catalog
		.as_array()
		.unwrap()
		.iter()
		.find(|approval| approval["entry_id"] == "anthropic-office.xlsx")
		.expect("the withdrawn Office Skill retains its Catalog record");
	assert_eq!(office["enabled"], false);
	assert_eq!(office["revision"], 2);
	d.finish().await;
}

/// Every Tenant has Reports from the start, and an administrator's removal of
/// it lasts (#1868).
#[rstest::rstest]
#[tokio::test]
async fn every_tenant_has_reports_until_an_administrator_removes_it(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Office").await;
	let send = async |method: &str, path: &str| {
		d.as_person(&alice, method, path, Some(&context), Value::Null)
			.await
	};
	let placed = async || {
		let (status, body) = send("GET", "/api/app-placements").await;
		assert_eq!(status, 200, "{body}");
		body.as_array()
			.unwrap()
			.iter()
			.filter(|placement| placement["app_id"] == "aidash.reports")
			.cloned()
			.collect::<Vec<_>>()
	};
	let reports = placed().await;
	assert_eq!(reports.len(), 1, "{reports:?}");
	assert_eq!(reports[0]["scope"], "tenant");
	let path = format!("/api/app-placements/{}", reports[0]["id"].as_str().unwrap());
	let (status, audit) = send("GET", &format!("{path}/audit")).await;
	assert_eq!(status, 200, "{audit}");

	// A Tenant from before Reports gets it at the next startup, once.
	let mut driver = d
		.federation
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	for statement in [
		"DELETE FROM core_previews WHERE tenant = $1 AND kind = 'app'",
		"DELETE FROM app_placement_changes WHERE tenant = $1",
		"DELETE FROM app_placements WHERE tenant = $1",
	] {
		sqlx::query(statement)
			.bind(&tenant)
			.execute(&mut *driver)
			.await
			.unwrap();
	}
	driver.commit().await.unwrap();
	assert!(placed().await.is_empty());
	aidash_server::database::test_root(async |outside| {
		d.federation.registry.seed_system(outside).await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		d.federation.registry.seed_system(outside).await
	})
	.await
	.unwrap();
	assert_eq!(placed().await[0]["id"], reports[0]["id"]);

	let (status, body) = send("DELETE", &path).await;
	assert_eq!(status, 204, "{body}");
	aidash_server::database::test_root(async |outside| {
		d.federation.registry.seed_system(outside).await
	})
	.await
	.unwrap();
	assert!(placed().await.is_empty(), "a removal lasts");
	d.finish().await;
}

#[path = "nodes/purge.rs"]
mod purge;

#[rstest::rstest]
#[tokio::test]
async fn retained_drive_bytes_follow_the_drive_through_node_deletion_and_move(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::ExprTrait;

	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Team").await;
	let nodes = d.nodes_of(&alice, &context, &tenant).await;
	let destination = nodes[0]["name"].as_str().unwrap();
	let (status, created) = d.create_node(&alice, &context, &tenant, "Source").await;
	assert_eq!(status, 201, "{created}");
	let source = created["name"].as_str().unwrap();
	let path = format!("/api/tenants/{tenant}/nodes");
	let management = format!("{path}?include_deleted=true");
	let drive = format!("/api/nodes/{source}/drive");
	let token = common::subject_credential(&d.federation.store, &tenant, "owner").await;

	let assert_managed = async |source_bytes: u64, destination_bytes: u64| {
		let (status, rows) = d
			.as_deployment_administrator("GET", &management, Value::Null)
			.await;
		assert_eq!(status, 200, "{rows}");
		let rows = rows.as_array().unwrap();
		for (name, expected) in [(source, source_bytes), (destination, destination_bytes)] {
			let row = rows.iter().find(|r| r["name"] == name).unwrap();
			assert_eq!(row["retained_storage_bytes"], expected, "{row}");
		}
	};
	// A previous version, its replacement and a separate copy of the old
	// content are three logical files even though only two blobs are stored.
	for (file, base, content) in [
		("report.txt", json!("new"), b"old".as_slice()),
		("report.txt", json!(1), b"latest".as_slice()),
		("copy.txt", json!("new"), b"old".as_slice()),
	] {
		let id = common::tus_upload(&d.app, &token, file, "text/plain", content).await;
		let (status, receipt) = common::request(
			&d.app,
			&token,
			"POST",
			&format!("{drive}/uploads"),
			json!({"upload_id":id, "path":file, "base_version":base, "index":false}),
		)
		.await;
		assert_eq!(status, 200, "{receipt}");
		assert_eq!(receipt["status"], "published", "{receipt}");
	}
	assert_managed(12, 0).await;
	let (status, trash) = common::request(
		&d.app,
		&token,
		"POST",
		&drive,
		json!({"action":"trash", "path":"copy.txt", "base_version":3}),
	)
	.await;
	assert_eq!(status, 200, "{trash}");
	assert_eq!(trash["status"], "published", "{trash}");
	let (status, before) = common::request(&d.app, &token, "GET", &drive, Value::Null).await;
	assert_eq!(status, 200, "{before}");
	let move_to = async |target: &str| {
		common::request(
			&d.app,
			&token,
			"POST",
			&drive,
			json!({"action":"move", "destination":target, "confirm":true}),
		)
		.await
	};
	let (status, live) = move_to(destination).await;
	assert_eq!(status, 409, "{live}");
	assert_managed(12, 0).await;
	let (status, deleted) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{source}/deletion"),
			Some(&context),
			json!({"confirmation":source}),
		)
		.await;
	assert_eq!(status, 200, "{deleted}");
	assert_eq!(deleted["storage_retained_until_purge"], true);
	assert_eq!(deleted["retained_storage_bytes"], 12);
	assert_managed(12, 0).await;

	let bob = d.person("bob").await;
	let (other, _) = d.node_tenant(&bob, "Other").await;
	let other_path = format!("/api/tenants/{other}/nodes?include_deleted=true");
	let (status, other_nodes) = d
		.as_deployment_administrator("GET", &other_path, Value::Null)
		.await;
	assert_eq!(status, 200, "{other_nodes}");
	assert_eq!(other_nodes[0]["retained_storage_bytes"], 0);

	let (status, occupied) = d.create_node(&alice, &context, &tenant, "Occupied").await;
	assert_eq!(status, 201, "{occupied}");
	let occupied = occupied["name"].as_str().unwrap();
	let id = common::tus_upload(&d.app, &token, "keep.txt", "text/plain", b"keep").await;
	let (status, published) = common::request(
		&d.app,
		&token,
		"POST",
		&format!("/api/nodes/{occupied}/drive/uploads"),
		json!({"upload_id":id, "path":"keep.txt", "base_version":"new", "index":false}),
	)
	.await;
	assert_eq!(status, 200, "{published}");
	assert_eq!(published["status"], "published", "{published}");
	let (status, conflict) = move_to(occupied).await;
	assert_eq!(status, 409, "{conflict}");

	// A concurrent lifecycle change holds the deletion row. Move must
	// yield its credential locks and let the caller retry from scratch.
	let id = Uuid::parse_str(deleted["deletion"]["id"].as_str().unwrap()).unwrap();
	let mut holder = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// orm-query-exception: Hold the deletion row FOR UPDATE across the HTTP request.
	lock_order::query_one(
		holder.as_mut(),
		LockResource::NodeDeletions,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("node_deletions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
	.await
	.unwrap();
	let (status, busy) = move_to(destination).await;
	holder.rollback().await.unwrap();
	assert_eq!(status, 503, "{busy}");
	assert_managed(12, 0).await;

	let (status, moved) = move_to(destination).await;
	assert_eq!(status, 200, "{moved}");
	assert_eq!(moved["drive_id"], before["drive"]["id"]);
	let (status, after) = common::request(
		&d.app,
		&token,
		"GET",
		&format!("/api/nodes/{destination}/drive"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{after}");
	assert_eq!(after["drive"]["id"], before["drive"]["id"]);
	assert_eq!(after["drive"]["head"], before["drive"]["head"]);
	assert_eq!(after["versions"], before["versions"]);
	assert_eq!(after["files"], before["files"]);
	assert_eq!(after["trash"], before["trash"]);
	assert_managed(0, 12).await;
	let (status, restored) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{source}/restore"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{restored}");
	assert_eq!(restored["retained_storage_bytes"], 0);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn retained_drive_bytes_management_list_stays_consistent_during_concurrent_move(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Concurrent Move").await;
	let nodes = d.nodes_of(&alice, &context, &tenant).await;
	let destination = nodes[0]["name"].as_str().unwrap().to_owned();
	let (status, created) = d.create_node(&alice, &context, &tenant, "Source").await;
	assert_eq!(status, 201, "{created}");
	let source = created["name"].as_str().unwrap().to_owned();
	let path = format!("/api/tenants/{tenant}/nodes");
	let management = format!("{path}?include_deleted=true");
	let drive = format!("/api/nodes/{source}/drive");
	let token = common::subject_credential(&d.federation.store, &tenant, "owner").await;

	// Seed 12 logical bytes on source (history + replacement + copy) and trash one copy.
	for (file, base, content) in [
		("report.txt", json!("new"), b"old".as_slice()),
		("report.txt", json!(1), b"latest".as_slice()),
		("copy.txt", json!("new"), b"old".as_slice()),
	] {
		let id = common::tus_upload(&d.app, &token, file, "text/plain", content).await;
		let (status, receipt) = common::request(
			&d.app,
			&token,
			"POST",
			&format!("{drive}/uploads"),
			json!({"upload_id":id, "path":file, "base_version":base, "index":false}),
		)
		.await;
		assert_eq!(status, 200, "{receipt}");
	}
	let (status, trash) = common::request(
		&d.app,
		&token,
		"POST",
		&drive,
		json!({"action":"trash", "path":"copy.txt", "base_version":3}),
	)
	.await;
	assert_eq!(status, 200, "{trash}");
	let (status, deleted) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{source}/deletion"),
			Some(&context),
			json!({"confirmation":source}),
		)
		.await;
	assert_eq!(status, 200, "{deleted}");

	// Separate Tenant with its own 5-byte Drive must stay completely unaffected.
	let bob = d.person("bob").await;
	let (other, bob_context) = d.node_tenant(&bob, "Other Tenant").await;
	let other_node = d.nodes_of(&bob, &bob_context, &other).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let bob_token = common::subject_credential(&d.federation.store, &other, "owner").await;
	let other_upload =
		common::tus_upload(&d.app, &bob_token, "keep.txt", "text/plain", b"hello").await;
	let (status, receipt) = common::request(
		&d.app,
		&bob_token,
		"POST",
		&format!("/api/nodes/{other_node}/drive/uploads"),
		json!({"upload_id":other_upload, "path":"keep.txt", "base_version":"new", "index":false}),
	)
	.await;
	assert_eq!(status, 200, "{receipt}");
	let other_management = format!("/api/tenants/{other}/nodes?include_deleted=true");

	// Hold a real PostgreSQL row lock on the source Drive row so the
	// authorized HTTP Move parks right at its Drive lock boundary.
	let driver = d.federation.store.pool.fixture_driver();
	let mut drive_lock = driver.begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *drive_lock)
		.await
		.unwrap();
	let locked = sqlx::query("UPDATE drives SET head = head WHERE tenant = $1 AND node = $2")
		.bind(&tenant)
		.bind(&source)
		.execute(&mut *drive_lock)
		.await
		.unwrap();
	assert_eq!(
		locked.rows_affected(),
		1,
		"source Drive row must exist before move"
	);

	let mut move_fut = Box::pin(common::request(
		&d.app,
		&token,
		"POST",
		&drive,
		json!({"action":"move", "destination":destination, "confirm":true}),
	));

	// Wait until PostgreSQL confirms the Move transaction is blocked on the Drive row lock.
	let waiting_on_lock = async {
		while d
			.count("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'")
			.await == 0
		{
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	};
	tokio::select! {
		() = waiting_on_lock => {}
		early = &mut move_fut => panic!("Move did not block on source Drive lock: {early:?}"),
	}

	// Release the Drive lock concurrently with a synchronized wave of management
	// list requests for both Tenants so list reads race across the Move commit.
	let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(5));
	let release_barrier = barrier.clone();
	let release_fut = async move {
		release_barrier.wait().await;
		drive_lock.commit().await.unwrap();
	};
	let list_one = |b: std::sync::Arc<tokio::sync::Barrier>, url: String| {
		let d_ref = &d;
		async move {
			b.wait().await;
			d_ref
				.as_deployment_administrator("GET", &url, Value::Null)
				.await
		}
	};
	let ((), move_res, list_a, list_b, list_c, other_res) = tokio::join!(
		release_fut,
		move_fut,
		list_one(barrier.clone(), management.clone()),
		list_one(barrier.clone(), management.clone()),
		list_one(barrier.clone(), management.clone()),
		list_one(barrier, other_management.clone()),
	);
	assert_eq!(
		move_res.0, 200,
		"concurrent Move must succeed: {:?}",
		move_res.1
	);

	for (status, rows) in [list_a, list_b, list_c] {
		assert_eq!(status, 200, "{rows}");
		let rows = rows.as_array().unwrap();
		let src_bytes =
			rows.iter().find(|r| r["name"] == source).unwrap()["retained_storage_bytes"]
				.as_u64()
				.unwrap();
		let dst_bytes =
			rows.iter().find(|r| r["name"] == destination).unwrap()["retained_storage_bytes"]
				.as_u64()
				.unwrap();
		assert!(
			matches!((src_bytes, dst_bytes), (12, 0) | (0, 12)),
			"management list must never omit or double-count bytes across concurrent Move: source={src_bytes}, destination={dst_bytes}, rows={rows:?}"
		);
	}
	assert_eq!(other_res.0, 200, "{:?}", other_res.1);
	assert_eq!(
		other_res.1.as_array().unwrap()[0]["retained_storage_bytes"],
		5,
		"separate Tenant retained bytes must stay unaffected"
	);

	// Post-move steady state must report (0, 12).
	let (status, after) = d
		.as_deployment_administrator("GET", &management, Value::Null)
		.await;
	assert_eq!(status, 200, "{after}");
	let after = after.as_array().unwrap();
	assert_eq!(
		after.iter().find(|r| r["name"] == source).unwrap()["retained_storage_bytes"],
		0
	);
	assert_eq!(
		after.iter().find(|r| r["name"] == destination).unwrap()["retained_storage_bytes"],
		12
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_drive_move_reconfirms_locked_destination_identity_without_touching_replacement(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::{
		apps::drives::models::DrivesRow,
		database::{
			lock_order::{self, LockKey, LockMode, LockResource},
			native,
		},
	};
	use reinhardt::db::orm::Model as _;
	use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Concurrent Move Race").await;
	let initial_default = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, first_extra) = d.create_node(&alice, &context, &tenant, "Source 1").await;
	assert_eq!(status, 201, "{first_extra}");
	let (status, second_extra) = d.create_node(&alice, &context, &tenant, "Source 2").await;
	assert_eq!(status, 201, "{second_extra}");
	let token = common::subject_credential(&d.federation.store, &tenant, "owner").await;

	// Order the three Drives by UUID so source_2 (B) < source_1 (A) < destination (D).
	// Holding B parks T2 after it discovers (B, D) and before it reaches D, so T1
	// can move A onto destination and delete D while T2 still holds stale destination D.
	let mut drives = Vec::with_capacity(3);
	for name in [
		initial_default.clone(),
		first_extra["name"].as_str().unwrap().to_owned(),
		second_extra["name"].as_str().unwrap().to_owned(),
	] {
		let (status, browse) = common::request(
			&d.app,
			&token,
			"GET",
			&format!("/api/nodes/{name}/drive"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{browse}");
		let id = Uuid::parse_str(browse["drive"]["id"].as_str().unwrap()).unwrap();
		drives.push((id, name));
	}
	drives.sort_by_key(|(id, _)| *id);
	let [
		(drive_b, source_2),
		(drive_a, source_1),
		(drive_d, destination),
	]: [(Uuid, String); 3] = drives.try_into().unwrap();
	let path = format!("/api/tenants/{tenant}/nodes");
	if destination != initial_default {
		let (status, body) = d
			.as_person(
				&alice,
				"POST",
				&format!("{path}/{destination}/default"),
				Some(&context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}
	for name in [&source_1, &source_2] {
		let (status, deleted) = d
			.as_person(
				&alice,
				"POST",
				&format!("{path}/{name}/deletion"),
				Some(&context),
				json!({"confirmation": name}),
			)
			.await;
		assert_eq!(status, 200, "{deleted}");
	}

	let mut holder_b = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// orm-query-exception: Hold source_2 Drive B FOR UPDATE across T2 while recording holder_b's backend PID.
	let holder_b_pid: i32 = lock_order::scalar_one(
		holder_b.as_mut(),
		LockResource::Drives,
		vec![LockKey::Uuid(drive_b)],
		LockMode::Update,
		None,
		Query::select()
			.expr(Expr::cust("pg_backend_pid()"))
			.from(Alias::new("drives"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
			.and_where(Expr::col("id").eq(Expr::value(drive_b)))
			.to_owned(),
	)
	.await
	.unwrap();

	let t2_path = format!("/api/nodes/{source_2}/drive");
	let mut t2_fut = Box::pin(common::request(
		&d.app,
		&token,
		"POST",
		&t2_path,
		json!({"action": "move", "destination": destination, "confirm": true}),
	));
	let wait_sql = Query::select()
		.expr(Expr::cust("count(*)"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::col(Alias::new("datname")).eq(Expr::cust("current_database()")))
		.and_where(Expr::col(Alias::new("wait_event_type")).eq(Expr::value("Lock")))
		.and_where(Expr::cust_with_values(
			"? = ANY(pg_blocking_pids(pid))",
			[holder_b_pid],
		))
		.and_where(Expr::col(Alias::new("query")).like("%drives%"))
		.to_string(PostgresQueryBuilder);
	let waiting_on_b = async {
		loop {
			let mut probe = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			let blocked = native::query_scalar::<i64>(&wait_sql)
				.scalar_one(probe.as_mut())
				.await
				.unwrap();
			probe.rollback().await.unwrap();
			if blocked > 0 {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	};
	tokio::select! {
		waited = tokio::time::timeout(std::time::Duration::from_secs(15), waiting_on_b) => {
			waited.expect("timed out waiting for T2 to block on holder_b's Drive B row lock");
		}
		early = &mut t2_fut => panic!("T2 did not block on source_2 Drive lock: {early:?}"),
	}

	// T1 moves empty Drive A onto destination, deleting D while T2 waits on B.
	let (t1_status, t1_body) = common::request(
		&d.app,
		&token,
		"POST",
		&format!("/api/nodes/{source_1}/drive"),
		json!({"action": "move", "destination": destination, "confirm": true}),
	)
	.await;
	assert_eq!(t1_status, 200, "T1 move must succeed: {t1_body}");
	assert_eq!(t1_body["drive_id"], drive_a.to_string(), "{t1_body}");

	// Hold an exclusive lock on replacement Drive A (still empty) so any attempt
	// by T2 to lock or delete A without a proof blocks here instead of finishing.
	let mut holder_a = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// orm-query-exception: Hold replacement Drive A FOR UPDATE across T2 wakeup to prove T2 never touches A.
	lock_order::query_one(
		holder_a.as_mut(),
		LockResource::Drives,
		vec![LockKey::Uuid(drive_a)],
		LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("drives"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
			.and_where(Expr::col("id").eq(Expr::value(drive_a)))
			.to_owned(),
	)
	.await
	.unwrap();

	// Releasing B lets T2 observe the missing D proof and fail before touching A.
	holder_b.commit().await.unwrap();
	let (t2_status, t2_body) = tokio::time::timeout(std::time::Duration::from_secs(15), t2_fut)
		.await
		.expect("T2 must reject stale destination lock proof without touching replacement Drive A");
	assert_eq!(
		t2_status, 409,
		"T2 must conflict after T1 replaced destination Drive D with A: {t2_body}"
	);
	assert_eq!(
		t2_body["error"], "Drive changed concurrently; retry the Drive move",
		"T2 must fail on stale locked Drive identity, not another 409: {t2_body}"
	);
	holder_a.rollback().await.unwrap();

	// Normal uploads to destination must publish onto Drive A and keep exact file/history.
	for (base, content) in [
		(json!("new"), b"first".as_slice()),
		(json!(1), b"second".as_slice()),
	] {
		let upload_id =
			common::tus_upload(&d.app, &token, "report.txt", "text/plain", content).await;
		let (status, receipt) = common::request(
			&d.app,
			&token,
			"POST",
			&format!("/api/nodes/{destination}/drive/uploads"),
			json!({"upload_id": upload_id, "path": "report.txt", "base_version": base, "index": false}),
		)
		.await;
		assert_eq!(status, 200, "{receipt}");
		assert_eq!(receipt["status"], "published", "{receipt}");
	}

	let (status, after) = common::request(
		&d.app,
		&token,
		"GET",
		&format!("/api/nodes/{destination}/drive"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{after}");
	assert_eq!(after["drive"]["id"], drive_a.to_string(), "{after}");
	assert_eq!(after["drive"]["head"], 2, "{after}");
	let files = after["files"].as_array().unwrap();
	assert_eq!(files.len(), 1, "{after}");
	assert_eq!(files[0]["path"], "report.txt", "{after}");
	assert_eq!(files[0]["size"], 6, "{after}");
	assert_eq!(files[0]["added_in_version"], 2, "{after}");
	let versions: std::collections::BTreeSet<i64> = after["versions"]
		.as_array()
		.unwrap()
		.iter()
		.map(|v| v["version"].as_i64().unwrap())
		.collect();
	assert_eq!(
		versions,
		std::collections::BTreeSet::from([1, 2]),
		"{after}"
	);
	let mut check_tx = d.federation.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let source_2_drives = DrivesRow::objects()
		.filter(DrivesRow::field_tenant().eq(tenant.clone()))
		.filter(DrivesRow::field_node().eq(source_2.clone()))
		.all_with_executor(check_tx.as_mut())
		.await
		.unwrap();
	assert_eq!(
		source_2_drives.iter().map(|row| row.id).collect::<Vec<_>>(),
		vec![drive_b],
		"source_2 must retain Drive B after T2 conflicts"
	);
	let deleted_drives = DrivesRow::objects()
		.filter(DrivesRow::field_tenant().eq(tenant.clone()))
		.filter(DrivesRow::field_id().eq(drive_d))
		.all_with_executor(check_tx.as_mut())
		.await
		.unwrap();
	assert!(
		deleted_drives.is_empty(),
		"old destination Drive D must remain deleted"
	);
	check_tx.rollback().await.unwrap();
	d.finish().await;
}

/// The HTTP lifecycle owns default safety, capacity release, and immutable
/// deletion history. Missing lifecycle routes or counting retained rows breaks
/// this contract; a pure repository test would miss authorization and routing.
#[rstest::rstest]
#[tokio::test]
async fn node_lifecycle_releases_capacity_and_keeps_each_deletion_history(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			nodes_per_tenant: 2,
			..open_rules()
		},
	)
	.await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.node_tenant(&alice, "Lifecycle").await;
	let first = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let path = format!("/api/tenants/{tenant}/nodes");
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/deletion"),
			Some(&context),
			json!({"confirmation":first}),
		)
		.await;
	assert_eq!(status, 409, "default/last Node cannot be deleted: {body}");
	let (status, second) = d.create_node(&alice, &context, &tenant, "Second").await;
	assert_eq!(status, 201, "{second}");
	let second = second["name"].as_str().unwrap();
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{second}/deletion"),
			Some(&context),
			json!({"confirmation":"wrong"}),
		)
		.await;
	assert_eq!(status, 400, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{second}/default"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["default"], true);
	let (status, target_thread) = d.thread_on(&alice, &context, Some(&first)).await;
	assert_eq!(status, 200, "{target_thread}");
	let (status, sibling_thread) = d.thread_on(&alice, &context, Some(second)).await;
	assert_eq!(status, 200, "{sibling_thread}");
	let (status, deleted) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/deletion"),
			Some(&context),
			json!({"confirmation":first}),
		)
		.await;
	assert_eq!(status, 200, "{deleted}");
	assert_eq!(deleted["state"], "deleted");
	// Cached browser context and an existing Thread ID cannot retain deleted Node authority.
	for (thread, expected) in [(&target_thread, 403), (&sibling_thread, 200)] {
		let (status, body) = d
			.as_person(
				&alice,
				"GET",
				&format!("/api/threads/{}", thread["id"].as_str().unwrap()),
				Some(&context),
				Value::Null,
			)
			.await;
		assert_eq!(status, expected, "{body}");
	}
	let (status, body) = d.thread_on(&alice, &context, Some(&first)).await;
	assert_eq!(status, 404, "deleted Node cannot create fresh work: {body}");

	let deadline = deleted["deletion"]["purge_after"].clone();
	assert!(deadline.is_string(), "{deleted}");
	assert_eq!(d.nodes_of(&alice, &context, &tenant).await.len(), 1);
	let (status, third) = d
		.create_node(&alice, &context, &tenant, "Reuses slot")
		.await;
	assert_eq!(
		status, 201,
		"deleted Node releases its slot immediately: {third}"
	);
	let third = third["name"].as_str().unwrap();
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/restore"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(
		status, 409,
		"restore must respect the current limit: {body}"
	);
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{third}/deletion"),
			Some(&context),
			json!({"confirmation":third}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, restored) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/restore"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{restored}");
	assert_eq!(restored["state"], "live");
	let (status, deleted_again) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/deletion"),
			Some(&context),
			json!({"confirmation":first}),
		)
		.await;
	assert_eq!(status, 200, "{deleted_again}");
	assert_ne!(deleted_again["deletion"]["id"], deleted["deletion"]["id"]);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM node_deletions WHERE tenant = '{tenant}' AND node = '{first}'"
		))
		.await,
		2
	);
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/purge"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(
		status, 403,
		"only Deployment Administrators request immediate purge: {body}"
	);
	let (status, requested) = d
		.as_deployment_administrator("POST", &format!("{path}/{first}/purge"), Value::Null)
		.await;
	assert_eq!(status, 200, "{requested}");
	assert_eq!(requested["state"], "deleting");
	assert_eq!(requested["deletion"]["id"], deleted_again["deletion"]["id"]);
	assert_eq!(requested["deletion"]["purge_step"], "capability_objects");
	assert_eq!(
		requested["deletion"]["purge_after"],
		deleted_again["deletion"]["purge_after"]
	);
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{first}/restore"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 409, "requested purge cannot be restored: {body}");
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM nodes WHERE tenant = '{tenant}' AND name = '{first}'"
		))
		.await,
		1,
		"purge endpoint only requests worker execution"
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_lifecycle_management_and_restore_use_current_collection_authority(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.node_tenant(&alice, "Policy").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
	let (status, created) = d
		.create_node(&alice, &context, &tenant, "Recoverable")
		.await;
	assert_eq!(status, 201, "{created}");
	let node = created["name"].as_str().unwrap();
	let path = format!("/api/tenants/{tenant}/nodes");
	let (status, ordinary) = d
		.as_person(
			&alice,
			"GET",
			&format!("{path}?limit=1&offset=1"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{ordinary}");
	assert_eq!(
		ordinary.as_array().unwrap().len(),
		2,
		"management pagination must not hide live Nodes from ordinary selectors"
	);
	let manage = format!("{path}?include_deleted=true&limit=1&offset=0");
	let (status, body) = d
		.as_person(&bob, "GET", &manage, Some(&bob_context), Value::Null)
		.await;
	assert_eq!(
		status, 403,
		"member read is not deletion management authority: {body}"
	);
	let (status, body) = d
		.as_person(
			&bob,
			"POST",
			&format!("{path}/{node}/deletion"),
			Some(&bob_context),
			json!({"confirmation":node}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{node}/deletion"),
			Some(&context),
			json!({"confirmation":node}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"GET",
			&format!("{path}?include_deleted=true"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body.as_array().unwrap().len(), 2);
	assert!(
		body.as_array()
			.unwrap()
			.iter()
			.any(|record| record["name"] == node && record["storage_retained_until_purge"] == true)
	);
	let (status, body) = d
		.as_person(&alice, "GET", &manage, Some(&context), Value::Null)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body.as_array().unwrap().len(), 1);
	let (status, body) = d
		.as_person(
			&alice,
			"GET",
			&format!("{path}?include_deleted=true&limit=101"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 400, "{body}");

	let policy_path = format!("/api/authorization/{tenant}");
	let (status, snapshot) = d
		.as_deployment_administrator("GET", &policy_path, Value::Null)
		.await;
	assert_eq!(status, 200, "{snapshot}");
	let mut bundle = snapshot["bundle"].clone();
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-node-deletion", "effect":"deny", "subjects":{"groups":["administrators"]},
		"actions":["node.delete"], "resources":{"kinds":["node"]}
	}));
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&policy_path,
			json!({"expected_revision":snapshot["revision"],"bundle":bundle}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("{path}/{node}/restore"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403, "restore uses intervening policy edits: {body}");
	let (status, body) = d
		.as_person(&alice, "GET", &manage, Some(&context), Value::Null)
		.await;
	assert_eq!(
		status, 403,
		"management rechecks collection authority: {body}"
	);
	// Restore is Tenant administration: the Deployment Administrator cannot
	// bypass the Tenant's current policy (ADR 0083, ADR 0102).
	let (status, body) = d
		.as_deployment_administrator("POST", &format!("{path}/{node}/restore"), Value::Null)
		.await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(d.count(&format!("SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND node = '{node}' AND action IN ('node.create','node.delete','node.restore')")).await, 2);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_lifecycle_browser_administrator_only_purges_and_requires_current_grant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let carol = d.person("carol").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(carol.identity)
		.execute(d.federation.store.pool.driver())
		.await
		.unwrap();
	let (tenant, context) = d.node_tenant(&alice, "Browser management").await;
	let first = d.nodes_of(&alice, &context, &tenant).await[0]["name"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, second) = d
		.create_node(&alice, &context, &tenant, "New default")
		.await;
	assert_eq!(status, 201, "{second}");
	let second = second["name"].as_str().unwrap();
	let path = format!("/api/tenants/{tenant}/nodes");
	// Default, deletion and restore are Tenant administration (ADR 0102).
	for (suffix, body) in [
		("default", Value::Null),
		("deletion", json!({"confirmation":first})),
		("restore", Value::Null),
	] {
		let (status, response) = d
			.as_person(
				&carol,
				"POST",
				&format!("{path}/{first}/{suffix}"),
				Some("deployment_administrator"),
				body,
			)
			.await;
		assert_eq!(status, 403, "{suffix}: {response}");
	}
	for suffix in ["purge/extra", "%70urge", "%2Fpurge"] {
		let (status, body) = d
			.as_person(
				&carol,
				"POST",
				&format!("{path}/{first}/{suffix}"),
				Some("deployment_administrator"),
				Value::Null,
			)
			.await;
		assert!(
			matches!(status, 403..=405),
			"noncanonical lifecycle path must be refused: {status} {body}"
		);
	}
	for (suffix, body) in [
		(format!("{second}/default"), Value::Null),
		(format!("{first}/deletion"), json!({"confirmation":first})),
	] {
		let (status, response) = d
			.as_person(
				&alice,
				"POST",
				&format!("{path}/{suffix}"),
				Some(&context),
				body,
			)
			.await;
		assert_eq!(status, 200, "{suffix}: {response}");
	}
	let (status, body) = d
		.as_person(
			&carol,
			"POST",
			&format!("{path}/{first}/purge"),
			Some("deployment_administrator"),
			Value::Null,
		)
		.await;
	assert_eq!(
		status, 200,
		"browser administrator may request immediate purge: {body}"
	);
	let history = format!(
		"SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND actor_identity_id = '{}' AND node IS NOT NULL AND action IN ('node.default','node.delete','node.restore','node.purge')",
		carol.identity
	);
	assert_eq!(d.count(&history).await, 1);
	sqlx::query("UPDATE dashboard_deployment_administrator_grants SET enabled=false,revision=revision+1 WHERE identity_id=$1")
		.bind(carol.identity).execute(d.federation.store.pool.driver()).await.unwrap();
	let (status, body) = d
		.as_person(
			&carol,
			"POST",
			&format!("{path}/{first}/purge"),
			Some("deployment_administrator"),
			Value::Null,
		)
		.await;
	assert_eq!(
		status, 403,
		"a disabled grant cannot retain browser purge authority: {body}"
	);
	assert_eq!(d.count(&history).await, 1);
	d.finish().await;
}

/// A Deployment Administrator's grant can end after the request was admitted.
/// Each write checks it again in its own transaction, which waits for the
/// revocation and then refuses.
#[rstest::rstest]
#[tokio::test]
async fn a_grant_that_ends_during_a_request_refuses_the_write(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, _) = d.node_tenant(&alice, "Revoked during a request").await;
	d.host_token().await;
	let bundle = json!({
		"tenant": tenant, "subjects": {"alice": {"kind": "user"}}, "policies": []
	});
	let limits = json!({"retained_bytes": 1_073_741_824, "expected_revision": 0});
	for (method, path, body) in [
		(
			"PUT",
			"/api/capacity-limits/deployment".to_owned(),
			limits.clone(),
		),
		(
			"PUT",
			format!("/api/capacity-limits/tenants/{tenant}"),
			limits,
		),
		(
			"DELETE",
			format!("/api/capacity-limits/tenants/{tenant}"),
			Value::Null,
		),
		(
			"POST",
			format!("/api/authorization/{tenant}/evaluate"),
			json!({"subject":"alice","action":"thread.read","resource":{"tenant":tenant,"kind":"thread","id":"one","attributes":{}}}),
		),
		(
			"POST",
			format!("/api/authorization/{tenant}"),
			json!({"expected_revision":1,"bundle":bundle}),
		),
	] {
		let driver = d.federation.store.pool.fixture_driver();
		let mut revocation = driver.begin().await.unwrap();
		sqlx::query(
			"UPDATE dashboard_deployment_administrator_grants SET enabled = false, revision = revision + 1",
		)
		.execute(&mut *revocation)
		.await
		.unwrap();
		let request = d.as_deployment_administrator(method, &path, body);
		tokio::pin!(request);
		let waiting = async {
			while d
				.count("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'")
				.await == 0
			{
				tokio::time::sleep(std::time::Duration::from_millis(20)).await;
			}
		};
		tokio::select! {
			() = waiting => {}
			answer = &mut request => panic!("{method} {path} did not check the grant again: {answer:?}"),
		}
		revocation.commit().await.unwrap();
		let (status, body) = request.await;
		assert_eq!(status, 403, "{method} {path}: {body}");
		sqlx::query(
			"UPDATE dashboard_deployment_administrator_grants SET enabled = true, revision = revision - 1",
		)
		.execute(driver)
		.await
		.unwrap();
	}
	assert_eq!(
		d.count("SELECT count(*) FROM core_capacity_limits").await,
		0,
		"no refused change was kept"
	);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM authorization_decisions WHERE tenant = '{tenant}' AND subject = 'alice' AND action = 'thread.read'"
		))
		.await,
		0
	);
	d.finish().await;
}
