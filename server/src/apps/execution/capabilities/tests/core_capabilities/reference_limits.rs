use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[rstest::rstest]
#[tokio::test]
async fn a_reference_set_has_no_aggregate_cap_and_configuring_never_rewrites_versions(
	#[future]
	#[from(running_reference_fixture)]
	reference_fixture: (CoreFixture, CapabilityWorker),
) {
	// #1168 decision 5: no file count, size or text cap; the Tenant's storage
	// bounds the files. A profile that still names the old caps is ignored with
	// a startup warning (services_limits_tests).
	let (c, worker) = Box::pin(reference_fixture).await;
	let stop = worker.stop.clone();
	let mut bindings = vec![];
	for index in 0..2 {
		let bytes = format!("東京資料 {index}").into_bytes();
		let (status, added) = tus_reference(
			&c.app,
			&c.token,
			&format!("fixture-{index}.txt"),
			"text/plain",
			&bytes,
		)
		.await;
		assert_eq!(status, 200, "{added}");
		let path = format!(
			"/api/references/{}",
			added["reference"]["reference_id"].as_str().unwrap()
		);
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
		let ready = loop {
			let (_, ready) = request(&c.app, &c.token, "GET", &path, Value::Null).await;
			if ready["state"] == "ready" {
				break ready;
			}
			assert!(tokio::time::Instant::now() < deadline, "{ready}");
			tokio::time::sleep(std::time::Duration::from_millis(150)).await;
		};
		assert_eq!(ready["extraction_state"], "ready");
		assert!(ready["extraction"].is_null());
		bindings.push(added["attachment"].clone());
	}
	let before = aidash_server::database::test_root(async |outside| {
		c.f.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				"1.1.0",
			)
			.await
	})
	.await
	.unwrap();
	let source = register_reference_source(&c, "fixture-reference-set", &bindings).await;
	let input = json!({"idempotency_key":Uuid::new_v4(),"source_version":"1.1.0","new_version":"1.2.0","bindings":[source],"remove_default":[]});
	let path = "/api/agents/research/capabilities";
	let (status, saved) = request(&c.app, &c.token, "POST", path, input).await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["entry"]["version"], "1.2.0");
	assert_eq!(
		saved["entry"]["config"]["bindings"][0]["target"]["id"],
		json!("fixture-reference-set")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| c
			.f
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				"1.1.0"
			)
			.await)
		.await
		.unwrap(),
		before
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

struct ExtractionCase {
	bytes: Vec<u8>,
	expected: &'static str,
}
#[rstest::fixture]
fn extraction_case(#[default("blank")] kind: &str) -> ExtractionCase {
	let (bytes, expected) = match kind {
		"blank" => (
			include_bytes!(concat!(
				env!("CARGO_MANIFEST_DIR"),
				"/src/apps/execution/tests/fixtures/reference-errors/blank.pdf"
			))
			.to_vec(),
			"non_extractable",
		),
		"encrypted" => (
			include_bytes!(concat!(
				env!("CARGO_MANIFEST_DIR"),
				"/src/apps/execution/tests/fixtures/reference-errors/encrypted.pdf"
			))
			.to_vec(),
			"encrypted",
		),
		// 201 blank pages: the old 200-page cap is gone, so every page is
		// extracted and named as having no text (#1168 decision 5).
		"pages" => (
			include_bytes!(concat!(
				env!("CARGO_MANIFEST_DIR"),
				"/src/apps/execution/tests/fixtures/reference-errors/201-blank-pages.pdf"
			))
			.to_vec(),
			"non_extractable",
		),
		"xlsx" => (
			include_bytes!("../../../tests/fixtures/core-references.xlsx").to_vec(),
			"ready",
		),
		"malformed" => (b"%PDF-1.7\nnot a PDF".to_vec(), "malformed"),
		"unsupported" => (vec![0, 255, 0, 128], "unsupported"),
		"text" => ("東京資料\n".repeat(10000).into_bytes(), "ready"),
		_ => unreachable!(),
	};
	ExtractionCase { bytes, expected }
}
#[rstest::rstest]
#[case("blank")]
#[case("encrypted")]
#[case("pages")]
#[case("malformed")]
#[case("unsupported")]
#[case("text")]
#[case("xlsx")]
#[tokio::test]
async fn isolated_extraction_reports_its_state_without_losing_authorized_original(
	#[future] runtime_fixture: CoreFixture,
	#[case] kind: &str,
	#[with(kind)] extraction_case: ExtractionCase,
	#[from(worker_control)] control_1: WorkerControl,
) {
	let c = Box::pin(runtime_fixture).await;
	let ExtractionCase { bytes, expected } = extraction_case;
	let (name, mime) = if kind == "xlsx" {
		(
			"fixture.xlsx",
			"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
		)
	} else {
		("fixture.pdf", "application/pdf")
	};
	let (status, added) = tus_reference(&c.app, &c.token, name, mime, &bytes).await;
	assert_eq!(status, 200, "{added}");
	let path = format!(
		"/api/references/{}",
		added["reference"]["reference_id"].as_str().unwrap()
	);
	let WorkerControl { stop, receiver: rx } = control_1;
	// Act: start extraction of this case-specific uploaded PDF.
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		rx,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
	let ready = loop {
		let (status, value) = request(&c.app, &c.token, "GET", &path, Value::Null).await;
		assert_eq!(status, 200, "{value}");
		if value["state"] == "ready" {
			break value;
		}
		assert!(tokio::time::Instant::now() < deadline, "{value}");
		tokio::time::sleep(std::time::Duration::from_millis(150)).await;
	};
	assert_eq!(ready["extraction_state"], expected, "{kind}: {ready}");
	if expected == "non_extractable" {
		// Every page is marked, so an Agent sees why it has nothing to read.
		let pages = ready["page_count"].as_u64().unwrap();
		assert_eq!(pages, if kind == "pages" { 201 } else { 1 }, "{ready}");
		assert_eq!(
			ready["pages_without_text"],
			json!((1..=pages).collect::<Vec<_>>()),
			"{ready}"
		);
		assert_eq!(ready["skipped_pages"], json!([]), "{ready}");
		assert!(!ready["extraction"].is_null());
	} else if kind == "xlsx" {
		assert!(ready["extraction"]["size"].as_u64().unwrap() > 0, "{ready}");
	} else {
		assert!(ready["extraction"].is_null());
	}
	let (status, original) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("{path}/download"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{original}");
	assert_eq!(
		STANDARD.decode(original["data"].as_str().unwrap()).unwrap(),
		bytes
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_textless_reference_document_renders_a_page_for_its_agent(
	#[future] runtime_fixture: CoreFixture,
	#[with("blank")] extraction_case: ExtractionCase,
) {
	use aidash_server::apps::registry::services::reference_documents::{extract, work_once};
	let c = Box::pin(runtime_fixture).await;
	let bytes = extraction_case.bytes;
	let upload = tus_upload(&c.app, &c.token, "blank.pdf", "application/pdf", &bytes).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = aidash_server::database::test_root(async |outside| {
		c.f.registry.get(outside, &tenant, "model", "1.0.0").await
	})
	.await
	.unwrap();
	model.id = "document-vision".into();
	model.config["modalities"] = json!(["text", "image"]);
	model.config["media_routes"] = json!([{"tag":"fixture/verified","formats":["image/png"],"source":"fixture","verified_at":chrono::Utc::now() - chrono::Duration::minutes(1),"expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}]);
	let (status, saved) = request(&c.app, &c.token, "POST", "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{saved}");
	let response = c.app.api_http.request(http::Method::POST,"/api/agents/personal")
        .header("Authorization",format!("Bearer {}",c.token))
        .header("Idempotency-Key",Uuid::new_v4().to_string())
        .json(&json!({"entry":{"id":"","version":"1.0.0","kind":"agent","name":{"en":"Page reader"},"description":{"en":"Read a page"},"config":{"model":{"id":"document-vision","version":"1.0.0"},"instructions":"Read the reference document.","bindings":[],"remove_default":[]}},"documents":[{"name":"blank.pdf","media_type":"application/pdf","upload_id":upload}]}))
        .send().await.unwrap();
	assert_eq!(response.status_code(), 200, "{:?}", response.body());
	let agent = response.json_value().unwrap();
	let source = &agent["config"]["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["kind"] == "source")
		.unwrap()["target"];
	let approvals: Vec<_> = [&saved,source,&agent].into_iter().map(|entry|json!({"entry":{"id":entry["id"],"version":entry["version"]},"enabled":true,"expected_revision":0})).collect();
	let (status, result) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog/approvals",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"approvals":approvals}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	assert!(
		aidash_server::database::test_root(async |outside| work_once(
			outside,
			&c.f.store,
			async |claimed| extract(&c.f.store, claimed).await
		)
		.await)
		.await
		.unwrap()
	);
	let (status, claim) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/tasks/{}/claim", c.task),
		json!({"revision":0,"agent":{"id":agent["id"],"version":agent["version"]}}),
	)
	.await;
	assert_eq!(status, 200, "{claim}");
	let run = aidash_server::database::test_root(async |outside| {
		c.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let file = aidash_domain::registry::knowledge::delivery::file_id(
		source["id"].as_str().unwrap(),
		source["version"].as_str().unwrap(),
		0,
	);
	let (status, page) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/files/read", run.id),
		json!({"scope":"reference_documents","file_id":file,"representation":"page_image","page":1}),
	)
	.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page["page_count"], 1, "{page}");
	assert_eq!(
		page["selection"]["source_digest"],
		aidash_server::capabilities::objects::digest(&bytes)
	);
	assert_eq!(page["image"]["media_type"], "image/png");
	assert!(page["image"]["size"].as_u64().unwrap() > 0);
	c.close().await;
}

#[rstest::fixture]
async fn running_reference_fixture(
	#[future] runtime_fixture: CoreFixture,
	worker_control: WorkerControl,
) -> (CoreFixture, CapabilityWorker) {
	let c = Box::pin(runtime_fixture).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(c, worker)
}

pub(super) async fn register_reference_source(
	c: &CoreFixture,
	id: &str,
	references: &[Value],
) -> Value {
	let source = json!({"id":id,"version":"1.0.0","kind":"source","name":{"en":id},"description":{"en":"Immutable reference set"},"schema":{},"config":{"schema_version":1,"source":{"adapter":"reference_attachments","references":references}}});
	let (status, result) = request(&c.app, &c.token, "POST", "/api/registry", source).await;
	assert_eq!(status, 200, "{result}");
	let (status, result) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	json!({"kind":"source","target":{"registry_deployment":c.f.config.deployment,"id":id,"version":"1.0.0"},"narrow":{}})
}
