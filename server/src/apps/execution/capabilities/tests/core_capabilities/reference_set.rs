//! A Reference set: who can read it, how it is added and how an Agent finds it.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

pub(super) fn file(path: &str, text: &str) -> Value {
	json!({"path":path,"data":STANDARD.encode(text)})
}

/// Adds documents one by one, each through a resumable upload (ADR 0168) and
/// `POST /api/references`, and reports them as a list: each file's outcome,
/// and the entries for a `reference_attachments` Source. A file whose content
/// another file of the same call already added is reported as its duplicate.
pub(super) async fn add(c: &CoreFixture, token: &str, files: Vec<Value>) -> (u16, Value) {
	let code = |body: &Value| {
		body["error"]["code"]
			.as_str()
			.or_else(|| body["error"].as_str())
			.unwrap_or_default()
			.split(':')
			.next()
			.unwrap()
			.to_owned()
	};
	let mut outcomes = Vec::new();
	let mut references = Vec::new();
	let mut first = std::collections::BTreeMap::<String, String>::new();
	let mut throttled = false;
	for file in files {
		let path = file["path"].as_str().unwrap().to_owned();
		let bytes = STANDARD.decode(file["data"].as_str().unwrap()).unwrap();
		let name = path.rsplit('/').next().unwrap();
		let length = bytes.len().to_string();
		let metadata = tus_metadata(name, "", &bytes);
		// Three requests per file meet the per-person request rate; a client
		// waits and sends again, as the web does.
		let created = loop {
			let response = tus_request(
				&c.app,
				token,
				"POST",
				"/api/uploads",
				&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
				&[],
			)
			.await;
			if response.status_code() != 429 {
				break response;
			}
			throttled = true;
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		};
		if created.status_code() != 201 {
			let body: Value = serde_json::from_slice(created.body()).unwrap_or_default();
			outcomes.push(
				json!({"path":path,"reference":null,"reused":false,"duplicate_of":null,"error":code(&body)}),
			);
			continue;
		}
		let location = created.header("Location").unwrap().to_owned();
		if !bytes.is_empty() {
			let sent = loop {
				let response = tus_request(
					&c.app,
					token,
					"PATCH",
					&location,
					&[
						("Upload-Offset", "0"),
						("Content-Type", "application/offset+octet-stream"),
					],
					&bytes,
				)
				.await;
				if response.status_code() != 429 {
					break response;
				}
				throttled = true;
				tokio::time::sleep(std::time::Duration::from_millis(200)).await;
			};
			assert_eq!(sent.status_code(), 204);
		}
		let upload_id = location.strip_prefix("/api/uploads/").unwrap();
		let (status, added) = loop {
			// A refused rate answers in plain text, so read the status first.
			let response = c
				.app
				.api_http
				.request(http::Method::POST, "/api/references")
				.header("Authorization", format!("Bearer {token}"))
				.json(&json!({"upload_id": upload_id, "path": path}))
				.send()
				.await
				.unwrap();
			if response.status_code() != 429 {
				break (
					response.status_code(),
					serde_json::from_slice::<Value>(response.body()).unwrap(),
				);
			}
			throttled = true;
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		};
		if matches!(status, 401 | 403) {
			return (status, added);
		}
		if status != 200 {
			outcomes.push(
				json!({"path":path,"reference":null,"reused":false,"duplicate_of":null,"error":code(&added)}),
			);
			continue;
		}
		let id = added["reference"]["reference_id"]
			.as_str()
			.unwrap()
			.to_owned();
		if let Some(original) = first.get(&id) {
			outcomes.push(
				json!({"path":path,"reference":null,"reused":false,"duplicate_of":original,"error":null}),
			);
			continue;
		}
		first.insert(id, path.clone());
		references.push(added["attachment"].clone());
		outcomes.push(json!({"path":path,"reference":added["reference"],"reused":added["reused"],"duplicate_of":null,"error":null}));
	}
	if throttled {
		// Leave the caller's next requests room in the per-person rate.
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
	(200, json!({"files": outcomes, "references": references}))
}

pub(super) fn agent_subject(c: &CoreFixture, version: &str) -> String {
	aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(c.f.config.deployment.as_str(), "acme"),
		"research",
		version,
	)
}

async fn register_source(
	c: &CoreFixture,
	token: &str,
	id: &str,
	references: &Value,
) -> (u16, Value) {
	request(
		&c.app,
		token,
		"POST",
		"/api/registry",
		json!({"id":id,"version":"1.0.0","kind":"source","name":{"en":id},"description":{"en":"Project documents"},"schema":{},"config":{"schema_version":1,"source":{"adapter":"reference_attachments","references":references}}}),
	)
	.await
}

/// Registers and approves `research@1.2.0` bound to these Sources. Its subject
/// holds no reference action, as an Agent on the default policy does not.
pub(super) async fn bind_agent(c: &mut CoreFixture, sources: &[(&str, Value)]) {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let mut bindings = vec![];
	for (id, references) in sources {
		let (status, source) = register_source(c, &c.token, id, references).await;
		assert_eq!(status, 200, "{source}");
		let (status, approved) = request(
			&c.app,
			&c.token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}),
		)
		.await;
		assert_eq!(status, 200, "{approved}");
		bindings.push(json!({"kind":"source","target":{"registry_deployment":c.f.config.deployment,"id":id,"version":"1.0.0"},"narrow":{}}));
	}
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent = aidash_server::database::test_root(async |outside| {
		c.f.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	agent.version = "1.2.0".into();
	agent.binding_normalization = None;
	agent.config["bindings"]
		.as_array_mut()
		.unwrap()
		.extend(bindings);
	let (status, saved) = request(&c.app, &c.token, "POST", "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{saved}");
	let subject = agent_subject(c, "1.2.0");
	c.policy["subjects"][&subject] = json!({"kind":"agent","node":node});
	c.policy["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"agent-reads-no-reference","effect":"deny","subjects":{"ids":[subject]},"actions":["reference.read","reference.upload","reference.delete"],"resources":{"kinds":["reference"]}}));
	let (status, updated) = request(
		&c.app,
		&common::administrator_token(&c.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":c.policy}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
	let (status, approved) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":node,"entry":{"id":"research","version":"1.2.0"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

async fn start(c: &CoreFixture, token: &str, task: Uuid) -> (u16, Value) {
	request(
		&c.app,
		token,
		"POST",
		&format!("/api/tasks/{task}/delegate"),
		json!({"node_id":c.f.config.deployment,"agent":{"id":"research","version":"1.2.0"}}),
	)
	.await
}

async fn latest_run(c: &CoreFixture) -> aidash_server::domain::Run {
	aidash_server::database::test_root(async |outside| c.f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
		.remove(0)
}

async fn paths(c: &CoreFixture, token: &str, run: Uuid) -> Vec<String> {
	let (status, found) = request(
		&c.app,
		token,
		"POST",
		&format!("/api/executions/{run}/files/search"),
		json!({"query":"","mode":"path","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	found["matches"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["path"].as_str().unwrap().to_owned())
		.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn an_agent_with_no_reference_action_reads_the_files_its_version_binds(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(
		&c,
		&token,
		vec![
			file("backend/api.md", "# 注文 API\n注文を作成する\n"),
			file("frontend/api.md", "# 画面\n注文画面\n"),
		],
	)
	.await;
	assert_eq!(status, 200, "{added}");
	bind_agent(&mut c, &[("project-docs", added["references"].clone())]).await;

	let (status, started) = start(&c, &token, c.task).await;

	assert_eq!(status, 200, "{started}");
	let run = latest_run(&c).await;
	let listed = paths(&c, &token, run.id).await;
	assert_eq!(listed.len(), 2, "{listed:?}");
	assert!(listed.contains(&"references/backend/api.md".to_owned()));
	assert!(listed.contains(&"references/frontend/api.md".to_owned()));
	let (status, found) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"注文を作成","mode":"literal","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	assert_eq!(found["matches"].as_array().unwrap().len(), 1, "{found}");
	assert_eq!(found["matches"][0]["path"], "references/backend/api.md");
	let (status, read) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/read", run.id),
		json!({"file_id":found["matches"][0]["file_id"],"representation":"text"}),
	)
	.await;
	assert_eq!(status, 200, "{read}");
	assert!(read["content"].as_str().unwrap().contains("注文を作成する"));
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn another_person_can_run_the_agent_but_cannot_download_its_files(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let alice = c.token.clone();
	let (status, added) = add(&c, &alice, vec![file("private/plan.md", "alice の計画\n")]).await;
	assert_eq!(status, 200, "{added}");
	let id = added["references"][0]["reference_id"]
		.as_str()
		.unwrap()
		.to_owned();
	bind_agent(&mut c, &[("alice-docs", added["references"].clone())]).await;
	let credential = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = credential["token"].as_str().unwrap().to_owned();
	let run = {
		let (status, _) = start(&c, &alice, c.task).await;
		assert_eq!(status, 200);
		latest_run(&c).await
	};
	let (status, task) = request(
		&c.app,
		&bob,
		"POST",
		&format!("/api/threads/{}/tasks", run.thread_id),
		json!({"title":"Bob's work","description":"Read the plan","parent_id":run.task_id}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let task: Uuid = serde_json::from_value(task["id"].clone()).unwrap();

	let (status, started) = start(&c, &bob, task).await;

	assert_eq!(status, 200, "{started}");
	let run = aidash_server::database::test_root(async |outside| {
		c.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.unwrap();
	assert_eq!(
		paths(&c, &bob, run.id).await,
		vec!["references/private/plan.md"]
	);
	let (status, denied) = request(
		&c.app,
		&bob,
		"GET",
		&format!("/api/references/{id}/download"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 404, "{denied}");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_source_cannot_bind_a_file_its_registrant_cannot_read(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let (status, added) = add(&c, &c.token, vec![file("secret.md", "alice only\n")]).await;
	assert_eq!(status, 200, "{added}");
	let credential = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = credential["token"].as_str().unwrap().to_owned();

	let (status, refused) = register_source(&c, &bob, "stolen-docs", &added["references"]).await;

	assert_eq!(status, 404, "{refused}");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn adding_documents_twice_creates_no_duplicates_and_reports_each_file(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let files = vec![
		file("a/one.md", "one\n"),
		file("b/one.md", "two\n"),
		file("c/copy.md", "one\n"),
		file("../escape.md", "x\n"),
		json!({"path":"empty.md","data":""}),
		file("a/one.md", "again\n"),
		file(&format!("long/{}.md", "長".repeat(90)), "long name\n"),
		file("a/one.md.extracted.txt", "reserved for an extraction\n"),
	];

	let (status, first) = add(&c, &c.token, files.clone()).await;
	assert_eq!(status, 200, "{first}");
	let (status, second) = add(&c, &c.token, files).await;
	assert_eq!(status, 200, "{second}");

	assert_eq!(first["references"], second["references"]);
	// one.md, b/one.md and the second a/one.md, whose content differs.
	assert_eq!(first["references"].as_array().unwrap().len(), 3, "{first}");
	let outcome = &first["files"];
	assert_eq!(outcome[0]["reference"]["state"], "ready", "{first}");
	assert_eq!(outcome[0]["reference"]["extraction"], Value::Null);
	assert_eq!(outcome[0]["reused"], false);
	assert_eq!(second["files"][0]["reused"], true);
	assert_eq!(outcome[2]["duplicate_of"], "a/one.md");
	assert_eq!(outcome[3]["error"], "INVALID_PATH");
	assert_eq!(outcome[4]["error"], "INVALID_REFERENCE_UPLOAD");
	// One upload per file: a second file at a path is a new Reference, which
	// the folder's Source entry replaces (`mergeReferences` in the web).
	assert_eq!(outcome[5]["error"], Value::Null);
	// A file name over 255 bytes is refused when its upload is created.
	assert_eq!(outcome[6]["error"], "UPLOAD_METADATA");
	assert_eq!(outcome[7]["error"], "INVALID_PATH");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn text_that_is_not_utf8_keeps_its_original_and_says_why_it_cannot_be_read(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let shift_jis = STANDARD.encode([0x93_u8, 0xfa, 0x96, 0x7b, 0x8c, 0xea]);

	let (status, added) = add(
		&c,
		&c.token,
		vec![json!({"path":"legacy.txt","data":shift_jis})],
	)
	.await;

	assert_eq!(status, 200, "{added}");
	assert_eq!(added["files"][0]["reference"]["state"], "ready", "{added}");
	assert_eq!(
		added["files"][0]["reference"]["extraction_state"],
		"unsupported"
	);
	// The metadata survives a storage outage, but a short or missing original
	// must never be returned as a successful download.
	let reference = &added["files"][0]["reference"];
	let path = format!(
		"/api/references/{}/download",
		reference["reference_id"].as_str().unwrap()
	);
	let blob = super::lifecycle_tests::blob_path(&c, reference["digest"].as_str().unwrap());
	let retained = c.root.join("retained-original");
	tokio::fs::rename(&blob, &retained).await.unwrap();
	let (status, missing) = common::get(&c.app, &c.token, &path).await;
	assert_eq!(status, 404, "{missing}");
	assert!(missing.get("data").is_none());
	tokio::fs::write(&blob, [0x93]).await.unwrap();
	let (status, short) = common::get(&c.app, &c.token, &path).await;
	assert_eq!(status, 409, "{short}");
	assert!(short.to_string().contains("OBJECT_INTEGRITY"), "{short}");
	tokio::fs::rename(&retained, &blob).await.unwrap();
	let (status, recovered) = common::get(&c.app, &c.token, &path).await;
	assert_eq!(status, 200, "{recovered}");
	assert_eq!(recovered["data"], shift_jis);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_same_path_in_two_sources_is_refused_at_registration(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (_, first) = add(&c, &token, vec![file("README.md", "first\n")]).await;
	let (_, second) = add(&c, &token, vec![file("README.md", "second\n")]).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let mut bindings = vec![];
	for (id, added) in [("first-docs", &first), ("second-docs", &second)] {
		let (status, source) = register_source(&c, &token, id, &added["references"]).await;
		assert_eq!(status, 200, "{source}");
		let (status, approved) = request(
			&c.app,
			&token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}),
		)
		.await;
		assert_eq!(status, 200, "{approved}");
		bindings.push(json!({"kind":"source","target":{"registry_deployment":c.f.config.deployment,"id":id,"version":"1.0.0"},"narrow":{}}));
	}
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent = aidash_server::database::test_root(async |outside| {
		c.f.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	agent.version = "1.2.0".into();
	agent.binding_normalization = None;
	agent.config["bindings"]
		.as_array_mut()
		.unwrap()
		.extend(bindings);

	let (status, refused) = request(&c.app, &token, "POST", "/api/registry", json!(agent)).await;

	assert_eq!(status, 400, "{refused}");
	let (status, repeated) = register_source(
		&c,
		&token,
		"repeated-docs",
		&json!([
			first["references"][0],
			{"reference_id":second["references"][0]["reference_id"],"digest":second["references"][0]["digest"],"path":"README.md"}
		]),
	)
	.await;
	assert_eq!(status, 400, "{repeated}");
	c.policy["policies"] = c.policy["policies"].clone();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoking_one_file_refuses_new_runs_and_names_its_path(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(
		&c,
		&token,
		vec![file("keep.md", "keep\n"), file("gone/plan.md", "gone\n")],
	)
	.await;
	assert_eq!(status, 200, "{added}");
	bind_agent(&mut c, &[("revocable-docs", added["references"].clone())]).await;
	let revoked = &added["files"][1]["reference"];
	let revoke = format!(
		"/api/references/{}/revoke",
		revoked["reference_id"].as_str().unwrap()
	);
	let (status, stale) = request(
		&c.app,
		&token,
		"POST",
		&revoke,
		json!({"expected_revision":revoked["revision"].as_i64().unwrap()+1}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");
	assert!(stale.to_string().contains("REFERENCE_CHANGED"), "{stale}");
	let (status, result) = request(
		&c.app,
		&token,
		"POST",
		&revoke,
		json!({"expected_revision":revoked["revision"]}),
	)
	.await;
	assert_eq!(status, 200, "{result}");

	let (status, refused) = start(&c, &token, c.task).await;

	assert_eq!(status, 404, "{refused}");
	assert!(refused.to_string().contains("gone/plan.md"), "{refused}");
	c.close().await;
}

/// The default test policy lets everyone do everything. This one leaves Alice
/// the uploader's whole authority and gives Bob, if anyone, only `reference.delete`.
fn only_alice_uses_references(c: &mut CoreFixture, bob_may_revoke: bool) {
	let resources = c.policy["policies"][0]["resources"].clone();
	c.policy["policies"][0]["subjects"] = json!({"kinds":["agent"]});
	let policies = c.policy["policies"].as_array_mut().unwrap();
	policies.push(json!({"id":"alice-works","effect":"allow","subjects":{"ids":["alice"]},"actions":["*"],"resources":resources}));
	if bob_may_revoke {
		policies.push(json!({"id":"bob-revokes-references","effect":"allow","subjects":{"ids":["bob"]},"actions":["reference.delete"],"resources":{"kinds":["reference"]}}));
	}
}

#[rstest::rstest]
#[tokio::test]
async fn source_versions_offer_reference_revocation_without_auditing_the_hint(
	#[future] capability_fixture: CoreFixture,
) {
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Func, PostgresQueryBuilder, Query};

	let mut c = Box::pin(capability_fixture).await;
	let (status, added) = add(&c, &c.token, vec![file("plan.md", "plan\n")]).await;
	assert_eq!(status, 200, "{added}");
	let reference = &added["files"][0]["reference"];
	let id = reference["reference_id"].as_str().unwrap();
	let source_id = "source-revocation-hints";
	let (status, source) = register_source(&c, &c.token, source_id, &added["references"]).await;
	assert_eq!(status, 200, "{source}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, approval) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":node,"entry":{"id":source_id,"version":"1.0.0"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{approval}");
	only_alice_uses_references(&mut c, false);
	c.policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-reads-registry","effect":"allow","subjects":{"ids":["bob"]},
		"actions":["registry.read"],"resources":{"kinds":["registry","source"]}
	}));
	let (status, policy) = request(
		&c.app,
		&common::administrator_token(&c.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":c.policy}),
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	let bob = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = bob["token"].as_str().unwrap();
	let versions = format!("/api/registry/versions?node={node}");
	let hints = format!("/api/registry/{source_id}/1.0.0/reference-revocations?node={node}");
	let decisions = Query::select()
		.expr(Func::count(Expr::col("sequence").into()))
		.from(Alias::new("authorization_decisions"))
		.and_where(Expr::col("tenant").eq("acme"))
		.and_where(Expr::col("action").eq("reference.delete"))
		.and_where(Expr::col("resource_id").eq(id))
		.to_string(PostgresQueryBuilder);
	let audit_count = || async {
		sqlx::query_scalar::<_, i64>(&decisions)
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let before = audit_count().await;
	// The old page's probe writes a denial even though the request rolls back.
	let (status, probe) = request(
		&c.app,
		bob,
		"GET",
		&format!("/api/references/{id}/revocation"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 404, "{probe}");
	assert_eq!(audit_count().await, before + 1);

	for (token, expected) in [
		(
			bob,
			json!([{ "reference_id": id, "path": "plan.md", "may_revoke": false }]),
		),
		(
			&c.token,
			json!([{ "reference_id": id, "path": "plan.md", "may_revoke": true, "revision": reference["revision"] }]),
		),
	] {
		// Built-in definitions fill the first page, so follow `next_offset`.
		let mut offset = Some(0);
		let mut source = None;
		while let (None, Some(at)) = (&source, offset) {
			let (status, page) = request(
				&c.app,
				token,
				"GET",
				&format!("{versions}&offset={at}"),
				Value::Null,
			)
			.await;
			assert_eq!(status, 200, "{page}");
			source = page["versions"]
				.as_array()
				.unwrap()
				.iter()
				.find(|row| row["entry"]["id"] == source_id)
				.cloned();
			offset = page["next_offset"].as_u64();
		}
		let source = source.expect("the Source is listed");
		assert_eq!(source["reference_revocations"], expected);
		let (status, scoped) = request(&c.app, token, "GET", &hints, Value::Null).await;
		assert_eq!(status, 200, "{scoped}");
		assert_eq!(scoped, expected);
	}
	let policies = c.policy["policies"].as_array_mut().unwrap();
	policies.retain(|policy| policy["id"] != "bob-reads-registry");
	policies.extend([
		json!({"id":"bob-reads-source","effect":"allow","subjects":{"ids":["bob"]},"actions":["registry.read"],"resources":{"kinds":["source"],"ids":[source_id]}}),
		json!({"id":"bob-revokes-reference","effect":"allow","subjects":{"ids":["bob"]},"actions":["reference.delete"],"resources":{"kinds":["reference"],"ids":[id]}}),
	]);
	let (status, policy) = request(
		&c.app,
		&common::administrator_token(&c.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":3,"bundle":c.policy}),
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	let (status, page) = request(&c.app, bob, "GET", &versions, Value::Null).await;
	assert_eq!(status, 403, "{page}");
	let (status, scoped) = request(&c.app, bob, "GET", &hints, Value::Null).await;
	assert_eq!(status, 200, "{scoped}");
	assert_eq!(
		scoped,
		json!([{ "reference_id": id, "path": "plan.md", "may_revoke": true, "revision": reference["revision"] }])
	);
	assert_eq!(audit_count().await, before + 1);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_subject_the_policy_grants_reference_delete_revokes_a_file_it_did_not_upload(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(&c, &token, vec![file("gone/plan.md", "gone\n")]).await;
	assert_eq!(status, 200, "{added}");
	only_alice_uses_references(&mut c, true);
	bind_agent(
		&mut c,
		&[("bobs-revocable-docs", added["references"].clone())],
	)
	.await;
	let id = added["files"][0]["reference"]["reference_id"]
		.as_str()
		.unwrap()
		.to_owned();
	let bob = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = bob["token"].as_str().unwrap();

	// Reading and downloading stay with the uploader.
	let (status, read) = request(
		&c.app,
		bob,
		"GET",
		&format!("/api/references/{id}"),
		json!(null),
	)
	.await;
	assert_eq!(status, 404, "{read}");
	let (status, download) = request(
		&c.app,
		bob,
		"GET",
		&format!("/api/references/{id}/download"),
		json!(null),
	)
	.await;
	assert_eq!(status, 404, "{download}");
	// The revocation view gives the revision and state, and no content.
	let (status, view) = request(
		&c.app,
		bob,
		"GET",
		&format!("/api/references/{id}/revocation"),
		json!(null),
	)
	.await;
	assert_eq!(status, 200, "{view}");
	assert_eq!(view["state"], "ready", "{view}");
	assert_eq!(view.as_object().unwrap().len(), 3, "{view}");
	let (status, stale) = request(
		&c.app,
		bob,
		"POST",
		&format!("/api/references/{id}/revoke"),
		json!({"expected_revision":view["revision"].as_i64().unwrap() + 1}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");
	// The failed revision check leaves the original downloadable. Offsets
	// count bytes, including the final newline in "gone\n".
	let download = format!("/api/references/{id}/download");
	for (offset, expected) in [(2, "ne\n"), (5, "")] {
		let (status, chunk) =
			common::get(&c.app, &token, &format!("{download}?offset={offset}")).await;
		assert_eq!(status, 200, "{chunk}");
		assert_eq!(chunk["offset"], offset);
		assert_eq!(chunk["data"], STANDARD.encode(expected));
		assert!(chunk["next_offset"].is_null(), "{chunk}");
	}
	let (status, invalid) = common::get(&c.app, &token, &format!("{download}?offset=6")).await;
	assert_eq!(status, 400, "{invalid}");
	assert!(
		invalid.to_string().contains("INVALID_READ_RANGE"),
		"{invalid}"
	);
	let (status, result) = request(
		&c.app,
		bob,
		"POST",
		&format!("/api/references/{id}/revoke"),
		json!({"expected_revision":view["revision"]}),
	)
	.await;
	assert_eq!(status, 200, "{result}");

	let (status, withdrawn) = common::get(&c.app, &token, &format!("{download}?offset=2")).await;
	assert_eq!(status, 404, "{withdrawn}");
	assert!(withdrawn.get("data").is_none(), "{withdrawn}");
	let (status, refused) = start(&c, &token, c.task).await;
	assert_eq!(status, 404, "{refused}");
	assert!(refused.to_string().contains("gone/plan.md"), "{refused}");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_subject_the_policy_does_not_grant_reference_delete_gets_404_and_revokes_nothing(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(&c, &token, vec![file("keep.md", "keep\n")]).await;
	assert_eq!(status, 200, "{added}");
	only_alice_uses_references(&mut c, false);
	bind_agent(&mut c, &[("kept-docs", added["references"].clone())]).await;
	let reference = &added["files"][0]["reference"];
	let id = reference["reference_id"].as_str().unwrap();
	let bob = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = bob["token"].as_str().unwrap();

	let (status, view) = request(
		&c.app,
		bob,
		"GET",
		&format!("/api/references/{id}/revocation"),
		json!(null),
	)
	.await;
	assert_eq!(status, 404, "{view}");
	let (status, result) = request(
		&c.app,
		bob,
		"POST",
		&format!("/api/references/{id}/revoke"),
		json!({"expected_revision":reference["revision"]}),
	)
	.await;
	assert_eq!(status, 404, "{result}");

	let (status, started) = start(&c, &token, c.task).await;
	assert_eq!(status, 200, "{started}");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoking_a_file_does_not_lock_an_area_that_never_copied_it(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (_, added) = add(&c, &token, vec![file("plan.md", "plan\n")]).await;
	bind_agent(&mut c, &[("short-lived-docs", added["references"].clone())]).await;
	let (status, started) = start(&c, &token, c.task).await;
	assert_eq!(status, 200, "{started}");
	let run = latest_run(&c).await;
	let reference = &added["files"][0]["reference"];
	let (status, result) = request(
		&c.app,
		&token,
		"POST",
		&format!(
			"/api/references/{}/revoke",
			reference["reference_id"].as_str().unwrap()
		),
		json!({"expected_revision":reference["revision"]}),
	)
	.await;
	assert_eq!(status, 200, "{result}");

	let (status, area) = request(
		&c.app,
		&token,
		"GET",
		&format!("/api/executions/{}/execution-scope", run.id),
		Value::Null,
	)
	.await;

	assert_eq!(status, 200, "{area}");
	c.close().await;
}

/// A revoked file is gone from the Area's file routes too, even for a Run that has ended
/// or is still the Area's latest, while the Area and its other files stay usable.
#[rstest::rstest]
#[tokio::test]
async fn a_revoked_file_stops_being_readable_through_the_run_file_routes(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(
		&c,
		&token,
		vec![
			file("keep.md", "needle in the kept file\n"),
			file("gone.md", "needle in the revoked file\n"),
		],
	)
	.await;
	assert_eq!(status, 200, "{added}");
	bind_agent(&mut c, &[("secret-docs", added["references"].clone())]).await;
	let (status, started) = start(&c, &token, c.task).await;
	assert_eq!(status, 200, "{started}");
	let run = latest_run(&c).await;
	let (status, found) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"needle","mode":"literal","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	let id_of = |path: &str| {
		found["matches"]
			.as_array()
			.unwrap()
			.iter()
			.find(|item| item["path"] == path)
			.unwrap_or_else(|| panic!("{path} not found in {found}"))
			.clone()
	};
	let (kept, gone) = (id_of("references/keep.md"), id_of("references/gone.md"));
	let revoked = &added["files"][1]["reference"];
	let (status, result) = request(
		&c.app,
		&token,
		"POST",
		&format!(
			"/api/references/{}/revoke",
			revoked["reference_id"].as_str().unwrap()
		),
		json!({"expected_revision":revoked["revision"]}),
	)
	.await;
	assert_eq!(status, 200, "{result}");

	let (status, denied) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/read", run.id),
		json!({"file_id":gone["file_id"],"representation":"text"}),
	)
	.await;
	assert_eq!(status, 400, "{denied}");
	assert!(!denied.to_string().contains("revoked file"), "{denied}");
	let (status, found) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"needle","mode":"literal","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	assert_eq!(found["matches"].as_array().unwrap().len(), 1, "{found}");
	assert_eq!(found["matches"][0]["path"], "references/keep.md");
	assert_eq!(
		paths(&c, &token, run.id).await,
		vec!["references/keep.md"],
		"the listing omits the revoked file"
	);
	let (status, read) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/read", run.id),
		json!({"file_id":kept["file_id"],"representation":"text"}),
	)
	.await;
	assert_eq!(status, 200, "{read}");
	c.close().await;
}

/// A Tenant Administrator stops a Source's files by withdrawing its Catalog
/// Approval. The Run's file routes then answer as its worker does (#788).
#[rstest::rstest]
#[tokio::test]
async fn withdrawing_a_sources_approval_stops_the_run_file_routes(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let (status, added) = add(&c, &token, vec![file("plan.md", "needle\n")]).await;
	assert_eq!(status, 200, "{added}");
	bind_agent(&mut c, &[("withdrawn-docs", added["references"].clone())]).await;
	let (status, started) = start(&c, &token, c.task).await;
	assert_eq!(status, 200, "{started}");
	let run = latest_run(&c).await;
	let (status, found) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"","mode":"path","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	let plan = found["matches"][0].clone();
	let approve = |revision: i64, enabled: bool| {
		request(
			&c.app,
			&token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"withdrawn-docs","version":"1.0.0"},"expected_revision":revision,"enabled":enabled}),
		)
	};
	let (status, withdrawn) = approve(1, false).await;
	assert_eq!(status, 200, "{withdrawn}");

	for (route, input) in [
		(
			"files/read",
			json!({"file_id":plan["file_id"],"representation":"text"}),
		),
		(
			"files/search",
			json!({"query":"needle","mode":"literal","scope":"references"}),
		),
	] {
		let (status, denied) = request(
			&c.app,
			&token,
			"POST",
			&format!("/api/executions/{}/{route}", run.id),
			input,
		)
		.await;
		assert_eq!(status, 403, "{route}: {denied}");
		assert!(!denied.to_string().contains("needle"), "{route}: {denied}");
	}

	// Approving the Source again gives the files back.
	let (status, approved) = approve(withdrawn["revision"].as_i64().unwrap(), true).await;
	assert_eq!(status, 200, "{approved}");
	let (status, read) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/read", run.id),
		json!({"file_id":plan["file_id"],"representation":"text"}),
	)
	.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["content"], "needle\n", "{read}");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn another_person_can_build_an_agent_version_on_an_approved_source(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let alice = c.token.clone();
	let (_, added) = add(&c, &alice, vec![file("plan.md", "alice plan\n")]).await;
	bind_agent(&mut c, &[("shared-docs", added["references"].clone())]).await;
	let credential = common::issued_credential(&c.f.store, "acme", "bob").await;
	let bob = credential["token"].as_str().unwrap().to_owned();

	let (status, saved) = request(
		&c.app,
		&bob,
		"POST",
		"/api/agents/research/capabilities",
		json!({"idempotency_key":Uuid::new_v4(),"source_version":"1.2.0","new_version":"1.3.0","bindings":[{"kind":"source","target":{"registry_deployment":c.f.config.deployment,"id":"shared-docs","version":"1.0.0"},"narrow":{}}],"remove_default":[]}),
	)
	.await;

	assert_eq!(status, 200, "{saved}");
	c.close().await;
}

/// A whole project's documents, timed against an Agent with none (#719).
#[rstest::rstest]
#[tokio::test]
async fn ninety_documents_register_and_a_run_finds_a_passage_within_budget(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let token = c.token.clone();
	let line = "注文の取り消し条件と在庫の引き当てについて説明する。\n";
	let body = line.repeat(2_000_000 / 90 / line.len());
	let files = (0..90)
		.map(|index| {
			file(
				&format!("section-{}/doc-{index}.md", index % 9),
				&format!("marker-{index}\n{body}"),
			)
		})
		.collect::<Vec<_>>();

	let added_at = std::time::Instant::now();
	let (status, added) = add(&c, &token, files).await;
	let adding = added_at.elapsed();

	assert_eq!(status, 200);
	assert_eq!(added["references"].as_array().unwrap().len(), 90);
	// Refill the actor's request bucket after the bulk upload before measuring
	// the subsequent registration, Run start, and searches.
	let protection = aidash_server::http::Settings::default();
	tokio::time::sleep(
		protection
			.actor_period
			.saturating_mul(protection.actor_burst),
	)
	.await;
	bind_agent(&mut c, &[("whole-project", added["references"].clone())]).await;
	let started_at = std::time::Instant::now();
	let (status, started) = start(&c, &token, c.task).await;
	let starting = started_at.elapsed();
	assert_eq!(status, 200, "{started}");
	let run = latest_run(&c).await;
	// A page holds what fits the Run's read size (#1168 decision 10), and the
	// cursor reaches every path.
	let mut listed = Vec::new();
	let mut cursor = Value::Null;
	loop {
		let (status, page) = request(
			&c.app,
			&token,
			"POST",
			&format!("/api/executions/{}/files/search", run.id),
			json!({"query":"","mode":"path","scope":"references","cursor":cursor}),
		)
		.await;
		assert_eq!(status, 200, "{page}");
		listed.extend(page["matches"].as_array().unwrap().iter().cloned());
		cursor = page["next_cursor"].clone();
		if cursor.is_null() {
			break;
		}
		assert!(listed.len() < 90, "a cut page leaves paths for the cursor");
	}
	assert_eq!(listed.len(), 90, "every path is listed");
	let searched_at = std::time::Instant::now();
	let (status, found) = request(
		&c.app,
		&token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"marker-89","mode":"literal","scope":"references"}),
	)
	.await;
	let searching = searched_at.elapsed();
	assert_eq!(status, 200, "{found}");
	assert_eq!(
		found["matches"][0]["path"], "references/section-8/doc-89.md",
		"{found}"
	);
	println!("#719 timing: add {adding:?}, run start {starting:?}, search {searching:?}");
	assert!(
		searching < std::time::Duration::from_secs(5),
		"{searching:?}"
	);
	c.close().await;
}
