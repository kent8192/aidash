//! Private document admission and provider execution through native endpoints.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::endpoint;
#[path = "../../execution/tests/support/execution.rs"]
mod execution_fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
// The adapter suite also uses delayed and unavailable provider variants.
#[allow(dead_code)]
#[path = "../../execution/tests/provider_fixtures.rs"]
mod provider_fixtures;

use aidash_server::apps::registry::models::{
	AgentKnowledge, AgentKnowledgeExtraction, AgentKnowledgeImage, AgentKnowledgeText,
};
use aidash_server::database::test_root;
use aidash_server::{context, harness::Harness, knowledge, registry::Entry, tool};
use endpoint::assert_json;
use execution_fixtures::{ExecutionFixture, execution};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt::test::APIClient;
use serde_json::{Value, json};
use uuid::Uuid;

async fn personal(client: &APIClient, key: Uuid, value: Value) -> (u16, Value) {
	client
		.set_header("Idempotency-Key", &key.to_string())
		.await
		.unwrap();
	let response = client
		.post("/api/agents/personal", &value, "json")
		.await
		.unwrap();
	(response.status_code(), response.json_value().unwrap())
}

/// Carry outcomes describe writes performed by this request; an idempotent
/// replay returns the same Entry and has no new carry attempts.
fn registered_entry(mut response: Value) -> Entry {
	let results = response
		.as_object_mut()
		.unwrap()
		.remove("carry_results")
		.unwrap();
	let _: Vec<aidash_server::apps::registry::serializers::contracts::RegistrationCarryResult> =
		serde_json::from_value(results).unwrap();
	serde_json::from_value(response).unwrap()
}

fn assert_replay(first: &(u16, Value), replay: (u16, Value)) {
	assert_eq!(replay.0, first.0);
	let outcomes = first.1["carry_results"].as_array().unwrap();
	assert!(!outcomes.is_empty());
	for outcome in outcomes {
		assert_eq!(outcome["carried"], false);
		assert_eq!(outcome["source_version"], Value::Null);
		assert_eq!(outcome["changed"], json!(["no earlier carrying approval"]));
		assert_eq!(outcome["unapproved_dependencies"], json!([]));
		assert!(
			outcome["node"]
				.as_str()
				.is_some_and(|node| !node.is_empty())
		);
	}
	let mut expected = first.clone();
	expected.1["carry_results"] = json!([]);
	assert_eq!(replay, expected);
}

#[rstest::rstest]
#[tokio::test]
async fn private_documents_are_atomic_idempotent_and_absent_from_registry(
	#[future] execution: ExecutionFixture,
) {
	personal_agent_roundtrip(Box::pin(execution).await, false).await;
}

#[rstest::rstest]
#[tokio::test]
async fn admitted_large_private_documents_fit_the_execution_soft_window(
	#[future] execution: ExecutionFixture,
) {
	personal_agent_roundtrip(Box::pin(execution).await, true).await;
}

/// Upload `bytes` through tus 1.0 (ADR 0168) in one part and return its id.
async fn upload(client: &APIClient, filename: &str, media_type: &str, bytes: &[u8]) -> String {
	use base64::Engine as _;
	let encode = |value: &str| base64::engine::general_purpose::STANDARD.encode(value);
	let created = client
		.request(http::Method::POST, "/api/uploads")
		.header("Tus-Resumable", "1.0.0")
		.header("Upload-Length", bytes.len().to_string())
		.header(
			"Upload-Metadata",
			format!(
				"filename {},filetype {},sha256 {}",
				encode(filename),
				encode(media_type),
				encode(&aidash_server::capabilities::objects::digest(bytes))
			),
		)
		.send()
		.await
		.unwrap();
	assert_eq!(created.status_code(), 201, "{:?}", created.body());
	let location = created.header("Location").unwrap().to_owned();
	let sent = client
		.request(http::Method::PATCH, &location)
		.header("Tus-Resumable", "1.0.0")
		.header("Upload-Offset", "0")
		.header("Content-Type", "application/offset+octet-stream")
		.body(bytes::Bytes::copy_from_slice(bytes))
		.send()
		.await
		.unwrap();
	assert_eq!(sent.status_code(), 204, "{:?}", sent.body());
	location.rsplit('/').next().unwrap().to_owned()
}

#[rstest::rstest]
#[tokio::test]
async fn uploaded_documents_are_extracted_after_registration_and_settle_by_their_cause(
	#[future] execution: ExecutionFixture,
) {
	use aidash_domain::registry::knowledge::extraction::Attempt;
	use aidash_server::apps::registry::services::reference_documents::{extract, work_once};
	// Arrange: two originals go up through tus; the browser extracts nothing
	// (#1168 decision 16).
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let f = &app.runtime;
	let subject = &execution.subject;
	let skill = json!({"id":"notes","version":"1.0.0","kind":"skill","name":{"en":"Notes"},"description":{"en":"Notes"},"config":{"instructions":"Use the provided reference documents."}});
	assert_eq!(
		subject
			.post("/api/registry", &skill, "json")
			.await
			.unwrap()
			.status_code(),
		200
	);
	let plan = "# Plan\nUPLOADED-REFERENCE-456\n";
	let notes = "# Notes\nSECOND-UPLOADED-DOCUMENT\n";
	let plan_upload = upload(subject, "plan.md", "text/markdown", plan.as_bytes()).await;
	let notes_upload = upload(subject, "notes.md", "text/markdown", notes.as_bytes()).await;
	let entry = json!({"id":"","version":"1.0.0","kind":"agent","name":{"en":"Uploaded"},"description":{"en":"Uploaded documents"},"config":{"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"bindings":[{"kind":"skill","target":{"registry_deployment":f.config.deployment,"id":"notes","version":"1.0.0"},"narrow":{},"exposure":"eager"}],"remove_default":[]}});
	let input = json!({"entry":entry,"documents":[
		{"name":"plan.md","media_type":"text/plain","upload_id":plan_upload},
		{"name":"notes.md","media_type":"text/plain","upload_id":notes_upload}
	]});
	// Act: registration answers at once; nothing is extracted yet.
	let key = Uuid::new_v4();
	let first = personal(subject, key, input.clone()).await;
	assert_eq!(first.0, 200, "{first:?}");
	assert_replay(&first, personal(subject, key, input.clone()).await);
	let registered = registered_entry(first.1);
	let status_path = format!(
		"/api/agents/personal/{}/{}/documents",
		registered.id, registered.version
	);
	let status = |path: String| async move {
		let response = subject.get(&path).await.unwrap();
		(
			response.status_code(),
			response.json_value().unwrap_or_default(),
		)
	};
	let (code, waiting) = status(status_path.clone()).await;
	assert_eq!(code, 200, "{waiting}");
	assert_eq!(waiting["extracting"], 2, "{waiting}");
	assert_eq!(waiting["documents"][0]["name"], "plan.md");
	// Only the person who registered the Agent sees its documents' names.
	let refused = app
		.deployment_administrator
		.get(&status_path)
		.await
		.unwrap()
		.status_code();
	assert!([403, 404].contains(&refused), "{refused}");
	let source = registered.config["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|b| b["kind"] == "source")
		.unwrap()["target"]
		.clone();
	let documents = AgentKnowledge::objects()
		.filter(AgentKnowledge::field_agent_key().eq(source["id"].as_str().unwrap()))
		.filter(AgentKnowledge::field_agent_version().eq(source["version"].as_str().unwrap()))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	// The pinned record names its original only; the text comes later.
	assert_eq!(documents.documents[0]["upload_id"], Value::Null);
	assert_eq!(documents.documents[0]["text"], "");
	assert_eq!(
		documents.documents[0]["original"],
		json!({"digest": aidash_server::capabilities::objects::digest(plan.as_bytes()), "size": plan.len()})
	);
	// No Run of the version starts while its documents are extracted; the
	// Task stays open to be claimed again.
	let approvals: Vec<Value> = [
		json!({"id":"notes","version":"1.0.0"}),
		source.clone(),
		json!({"id":registered.id,"version":registered.version}),
	]
	.into_iter()
	.map(|reference| json!({"entry":{"id":reference["id"],"version":reference["version"]},"enabled":true,"expected_revision":0}))
	.collect();
	assert_json(
		subject
			.post(
				"/api/authorization/acme/catalog/approvals",
				&json!({"node":aidash_domain::nodes::NodeName::derived("acme"), "approvals": approvals }),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let claim = || async {
		let response = subject
			.post(
				&format!("/api/tasks/{}/claim", execution.task),
				&json!({"revision":0,"agent":{"id":registered.id,"version":registered.version}}),
				"json",
			)
			.await
			.unwrap();
		(
			response.status_code(),
			response.json_value().unwrap_or_default(),
		)
	};
	let (code, waiting_run) = claim().await;
	assert_eq!(code, 409, "{waiting_run}");
	assert!(
		waiting_run
			.to_string()
			.contains("REFERENCE_DOCUMENTS_EXTRACTING"),
		"{waiting_run}"
	);
	// A Runner that cannot work leaves each extraction waiting, showing why
	// and when it is tried again.
	for _ in 0..2 {
		assert!(
			test_root(async |outside| work_once(
				outside,
				&f.store,
				async |_| Attempt::Unavailable("runner_disk_full".into())
			)
			.await)
			.await
			.unwrap()
		);
	}
	assert!(
		!test_root(
			async |outside| work_once(outside, &f.store, async |_| -> Attempt {
				unreachable!("both wait for their next try")
			})
			.await
		)
		.await
		.unwrap()
	);
	let (_, after_outage) = status(status_path.clone()).await;
	assert_eq!(after_outage["extracting"], 2, "{after_outage}");
	for document in after_outage["documents"].as_array().unwrap() {
		assert_eq!(document["reason"], "runner_disk_full", "{after_outage}");
		assert!(document["retry_at"].is_string(), "{after_outage}");
		assert_eq!(document["cancellable"], true, "{after_outage}");
		assert_eq!(document["retriable"], true, "{after_outage}");
	}
	// The waits double: 60 s after the first, 120 s after the second in a row.
	let waits = || async {
		sqlx::query_as::<_, (i32, i32, Option<f64>)>(
			"SELECT document_index, waits, EXTRACT(EPOCH FROM retry_at - updated_at)::float8 FROM agent_knowledge_extractions ORDER BY document_index",
		)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	for (_, count, delay) in waits().await {
		assert_eq!((count, delay.map(f64::round)), (1, Some(60.0)));
	}
	sqlx::query("UPDATE agent_knowledge_extractions SET retry_at = now() - interval '1 second' WHERE document_index = 0")
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		test_root(
			async |outside| work_once(outside, &f.store, async |_| Attempt::Unavailable(
				"runner_disk_full".into()
			))
			.await
		)
		.await
		.unwrap()
	);
	let doubled = waits().await;
	assert_eq!(
		(doubled[0].1, doubled[0].2.map(f64::round)),
		(2, Some(120.0)),
		"{doubled:?}"
	);
	// The person who registered the version cancels one; its Runs are
	// refused with that reason, and a cancelled extraction is never claimed.
	let document = |position: usize, action: &str| format!("{status_path}/{position}/{action}");
	let act = |path: String| async move {
		let response = subject.post(&path, &json!({}), "json").await.unwrap();
		(
			response.status_code(),
			response.json_value().unwrap_or_default(),
		)
	};
	let refused = app
		.deployment_administrator
		.post(&document(0, "cancel"), &json!({}), "json")
		.await
		.unwrap()
		.status_code();
	assert!([403, 404].contains(&refused), "{refused}");
	let (code, cancelled) = act(document(0, "cancel")).await;
	assert_eq!(code, 200, "{cancelled}");
	assert_eq!(
		cancelled["documents"][0]["state"], "cancelled",
		"{cancelled}"
	);
	assert_eq!(cancelled["documents"][0]["retry_at"], Value::Null);
	assert_eq!(cancelled["cancelled"], 1, "{cancelled}");
	assert_eq!(cancelled["extracting"], 1, "{cancelled}");
	let (code, again) = act(document(0, "cancel")).await;
	assert_eq!(code, 409, "{again}");
	let (code, unknown) = act(document(9, "retry")).await;
	assert_eq!(code, 404, "{unknown}");
	let (code, waiting_run) = claim().await;
	assert_eq!(code, 409, "{waiting_run}");
	assert!(
		waiting_run
			.to_string()
			.contains("REFERENCE_DOCUMENTS_CANCELLED"),
		"{waiting_run}"
	);
	sqlx::query("UPDATE agent_knowledge_extractions SET retry_at = now() - interval '1 second'")
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		test_root(
			async |outside| work_once(outside, &f.store, async |_| Attempt::Unavailable(
				"runner_disk_full".into()
			))
			.await
		)
		.await
		.unwrap()
	);
	assert!(
		!test_root(
			async |outside| work_once(outside, &f.store, async |_| -> Attempt {
				unreachable!("the cancelled one is not claimed")
			})
			.await
		)
		.await
		.unwrap()
	);
	// Retrying now resumes both at once, their waits counted from the first.
	for position in [0, 1] {
		let (code, retried) = act(document(position, "retry")).await;
		assert_eq!(code, 200, "{retried}");
		assert_eq!(retried["documents"][position]["state"], "extracting");
		assert_eq!(retried["documents"][position]["retry_at"], Value::Null);
	}
	for (_, count, delay) in waits().await {
		assert_eq!((count, delay), (0, None));
	}
	// Cancelling ends a running claim for good: after a retry the old worker's
	// answer must not settle the extraction, whoever runs it next (#2016).
	let mut position = 0;
	assert!(
		test_root(async |outside| work_once(outside, &f.store, async |_| {
			let running: i32 = sqlx::query_scalar(
				"SELECT document_index FROM agent_knowledge_extractions WHERE claimed_until IS NOT NULL",
			)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
			position = usize::try_from(running).unwrap();
			assert_eq!(act(document(position, "cancel")).await.0, 200);
			assert_eq!(act(document(position, "retry")).await.0, 200);
			Attempt::Unreadable("the answer of a cancelled attempt".into())
		})
		.await)
		.await
		.unwrap()
	);
	let (_, kept) = status(status_path.clone()).await;
	assert_eq!(kept["documents"][position]["state"], "extracting", "{kept}");
	for (_, count, delay) in waits().await {
		assert_eq!((count, delay), (0, None));
	}
	// One document cannot be read; it fails with its own reason.
	assert!(
		test_root(
			async |outside| work_once(outside, &f.store, async |_| Attempt::Unreadable(
				"encrypted".into()
			))
			.await
		)
		.await
		.unwrap()
	);
	// The other is read without a Runner, as text. Its row is busy when the text
	// is to be saved, and another worker counts the claim as lapsed meanwhile:
	// the text is still saved, once, and no wait is left behind (#2016).
	let mut extractions = 0;
	assert!(
		test_root(async |outside| work_once(outside, &f.store, async |claimed| {
			extractions += 1;
			let attempt = extract(&f.store, claimed).await;
			let mut holder = f.store.pool.fixture_driver().begin().await.unwrap();
			let lapsed = sqlx::query("UPDATE agent_knowledge_extractions SET reason = 'worker_lost', claimed_until = NULL, waits = waits + 1, retry_at = now() + interval '60 seconds' WHERE state = 'extracting'")
				.execute(&mut *holder)
				.await
				.unwrap();
			assert_eq!(lapsed.rows_affected(), 1);
			tokio::spawn(async move {
				tokio::time::sleep(std::time::Duration::from_millis(700)).await;
				holder.commit().await.unwrap();
			});
			attempt
		})
		.await).await
		.unwrap()
	);
	assert_eq!(extractions, 1);
	for (_, count, delay) in waits().await {
		assert_eq!((count, delay), (0, None));
	}
	assert!(
		!test_root(
			async |outside| work_once(outside, &f.store, async |_| -> Attempt {
				unreachable!("nothing waits")
			})
			.await
		)
		.await
		.unwrap()
	);
	// Assert
	let (_, settled) = status(status_path).await;
	assert_eq!(settled["extracting"], 0, "{settled}");
	let states = settled["documents"]
		.as_array()
		.unwrap()
		.iter()
		.map(|document| document["state"].as_str().unwrap().to_owned())
		.collect::<std::collections::BTreeSet<_>>();
	assert_eq!(
		states,
		["failed".to_owned(), "ready".to_owned()]
			.into_iter()
			.collect()
	);
	assert!(settled.to_string().contains("encrypted"), "{settled}");
	// Every document settled, a failure included: the Run starts.
	let (code, started) = claim().await;
	assert_eq!(code, 200, "{started}");
	// Each original is an object its extraction names. Object reclamation
	// keeps a named one and removes one no row names any more, as after its
	// version is purged (#1168).
	let originals = || async {
		sqlx::query_scalar::<_, uuid::Uuid>(
			"SELECT id FROM core_objects WHERE kind = 'reference_document' ORDER BY id",
		)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	let kept = originals().await;
	assert_eq!(kept.len(), 2, "{kept:?}");
	let named: Vec<uuid::Uuid> =
		sqlx::query_scalar("SELECT object_id FROM agent_knowledge_extractions ORDER BY object_id")
			.fetch_all(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(named, kept);
	sqlx::query("DELETE FROM agent_knowledge_extractions WHERE object_id = $1")
		.bind(kept[0])
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let sweep = tokio::spawn(aidash_server::capabilities::reclamation::run(
		f.store.clone(),
		stopping,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
	while originals().await.len() != 1 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"an original no extraction names was not reclaimed"
		);
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
	stop.send(true).unwrap();
	sweep.await.unwrap().unwrap();
	assert_eq!(originals().await, [kept[1]]);
	let stored = AgentKnowledgeText::objects()
		.filter(AgentKnowledgeText::field_agent_key().eq(source["id"].as_str().unwrap()))
		.filter(AgentKnowledgeText::field_agent_version().eq(source["version"].as_str().unwrap()))
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(stored.len(), 1);
	assert!(stored[0].bytes == plan.as_bytes() || stored[0].bytes == notes.as_bytes());
	// Only the server records an original; a submitted one is refused.
	let forged = json!({"entry":entry,"documents":[{"name":"forged.pdf","media_type":"application/pdf","text":"forged","original":{"digest":"a".repeat(64),"size":1}}]});
	let refused = personal(subject, Uuid::new_v4(), forged).await;
	assert_eq!(refused.0, 400, "{refused:?}");
	assert!(refused.1.to_string().contains("read-only"), "{refused:?}");
}

/// A registration refused before its uploads are taken keeps no original,
/// and the upload stays free for the next one (#1168). Two versions of the
/// same bytes each keep their own object: reclaiming one, once no extraction
/// names it, leaves the other's bytes readable.
#[rstest::rstest]
#[tokio::test]
async fn reference_document_originals_are_kept_per_version_and_none_for_a_refusal(
	#[future] execution: ExecutionFixture,
) {
	use aidash_domain::registry::knowledge::extraction::Attempt;
	use aidash_server::apps::registry::services::reference_documents::{extract, work_once};
	// Arrange
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let f = &app.runtime;
	let subject = &execution.subject;
	let skill = json!({"id":"notes","version":"1.0.0","kind":"skill","name":{"en":"Notes"},"description":{"en":"Notes"},"config":{"instructions":"Use the provided reference documents."}});
	assert_eq!(
		subject
			.post("/api/registry", &skill, "json")
			.await
			.unwrap()
			.status_code(),
		200
	);
	let plan = "# Plan\nKEPT-PER-VERSION\n";
	let plan_upload = upload(subject, "plan.md", "text/markdown", plan.as_bytes()).await;
	let entry = |name: &str| json!({"id":"","version":"1.0.0","kind":"agent","name":{"en":name},"description":{"en":"Uploaded documents"},"config":{"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"bindings":[{"kind":"skill","target":{"registry_deployment":f.config.deployment,"id":"notes","version":"1.0.0"},"narrow":{},"exposure":"eager"}],"remove_default":[]}});
	let originals = || async {
		sqlx::query_scalar::<_, uuid::Uuid>(
			"SELECT id FROM core_objects WHERE kind = 'reference_document' ORDER BY id",
		)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	// Act: the second document names an upload that does not exist.
	let failed = personal(
		subject,
		Uuid::new_v4(),
		json!({"entry":entry("Refused"),"documents":[
			{"name":"plan.md","media_type":"text/plain","upload_id":plan_upload},
			{"name":"gone.md","media_type":"text/plain","upload_id":Uuid::new_v4()}
		]}),
	)
	.await;
	// Assert
	assert!((400..500).contains(&failed.0), "{failed:?}");
	assert!(originals().await.is_empty());
	// The same upload goes into two versions, each with an object of its own.
	let mut source = Value::Null;
	for name in ["First", "Second"] {
		let registered = personal(
			subject,
			Uuid::new_v4(),
			json!({"entry":entry(name),"documents":[
				{"name":"plan.md","media_type":"text/plain","upload_id":plan_upload}
			]}),
		)
		.await;
		assert_eq!(registered.0, 200, "{registered:?}");
		source = registered.1["config"]["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|binding| binding["kind"] == "source")
			.unwrap()["target"]
			.clone();
	}
	let kept = originals().await;
	assert_eq!(kept.len(), 2, "{kept:?}");
	let reference = json!({"id":source["id"],"version":source["version"]});
	assert_json(
		subject
			.post(
				"/api/authorization/acme/catalog/approvals",
				&json!({
					"node":aidash_domain::nodes::NodeName::derived("acme"),
					"approvals":[{"entry":reference,"enabled":true,"expected_revision":0}]
				}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let package = subject.post("/api/marketplace/packages", &json!({
		"source":reference,"package_id":"document-original","author":"test","idempotency_key":Uuid::new_v4()
	}),"json").await.unwrap();
	assert_eq!(package.status_code(), 200, "{:?}", package.body());
	let package = package.json_value().unwrap();
	let installed = subject
		.post(
			&format!(
				"/api/marketplace/packages/{}/install",
				package["key"].as_str().unwrap()
			),
			&json!({"digest":package["digest"],"config":{},"idempotency_key":Uuid::new_v4()}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(installed.status_code(), 200, "{:?}", installed.body());
	let installed = installed.json_value().unwrap();
	let copy_query = Query::select()
		.columns(["object_id", "original_sha256"].map(Alias::new))
		.from(Alias::new(AgentKnowledgeExtraction::table_name()))
		.and_where(Expr::col("agent_id").eq(installed["entry"]["id"].as_str().unwrap()))
		.and_where(Expr::col("agent_version").eq(installed["entry"]["version"].as_str().unwrap()))
		.to_string(PostgresQueryBuilder);
	let copy: (Uuid, String) = sqlx::query_as(&copy_query)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(!kept.contains(&copy.0));
	assert_eq!(
		copy.1,
		aidash_server::capabilities::objects::digest(plan.as_bytes())
	);
	assert_eq!(originals().await.len(), 3);
	// Reclaim both registrations. The installed version must still read the bytes.
	let delete = Query::delete()
		.from_table(Alias::new(AgentKnowledgeExtraction::table_name()))
		.and_where(Expr::col("object_id").is_in(kept.iter().copied().map(IntoValue::into_value)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&delete)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let sweep = tokio::spawn(aidash_server::capabilities::reclamation::run(
		f.store.clone(),
		stopping,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
	while originals().await.len() != 1 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"an original no extraction names was not reclaimed"
		);
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
	stop.send(true).unwrap();
	sweep.await.unwrap().unwrap();
	assert_eq!(originals().await, [copy.0]);
	// The sweep's process also runs the extraction worker, which may have read
	// the document already; read it again now that the other object is gone.
	sqlx::query("DELETE FROM agent_knowledge_texts")
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("UPDATE agent_knowledge_extractions SET state = 'extracting', reason = NULL, text_size = NULL, text_sha256 = NULL, claimed_until = NULL, retry_at = NULL, waits = 0")
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		test_root(
			async |outside| work_once(outside, &f.store, async |claimed| extract(
				&f.store, claimed
			)
			.await)
			.await
		)
		.await
		.unwrap()
	);
	let states: Vec<(String, Option<String>)> =
		sqlx::query_as("SELECT state, reason FROM agent_knowledge_extractions")
			.fetch_all(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(states, [("ready".to_owned(), None)]);
	assert!(
		!test_root(
			async |outside| work_once(outside, &f.store, async |_| -> Attempt {
				unreachable!("nothing waits")
			})
			.await
		)
		.await
		.unwrap()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn reference_image_replay_uses_saved_binary_without_another_provider_call(
	#[future] execution: ExecutionFixture,
) {
	use provider_fixtures::upstream_fixtures::{FixedServerGuard, reply};
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};
	let mut execution = Box::pin(execution).await;
	let app = &execution.app;
	let count = Arc::new(AtomicUsize::new(0));
	let observed = count.clone();
	let router = reinhardt::test::stub::StubRouter::new().route("/v1/embeddings", http::Method::POST, reply(move |request: reinhardt::Request| {
		let observed = observed.clone();
		let body = request.json::<Value>().unwrap();
		async move { observed.fetch_add(1, Ordering::SeqCst); reinhardt::Response::ok().with_json(&json!({"model":body["model"],"data":[{"index":0,"embedding":[1.0,0.0]}],"usage":{"prompt_tokens":1}})).unwrap() }
	})).into_server_router();
	let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
	let server = FixedServerGuard::spawn(listener, Arc::new(router), None);
	let endpoint = server.url.clone();
	let runtime = &app.runtime;
	runtime.store.keyless.permit_origin_of(&endpoint).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let embedding: Entry = serde_json::from_value(json!({"id":"reference-image-test","version":"1.0.0","kind":"embedding","name":{"en":"Reference embedding"},"description":{"en":"Fixture"},"config":{"provider":"openai_compatible","endpoint":format!("{endpoint}/v1"),"model":"image-test","model_version":"1","dimensions":2,"inputs":["text","image"]}})).unwrap();
	test_root(async |outside| runtime.registry.register(outside, &tenant, embedding).await)
		.await
		.unwrap();
	let authority = aidash_server::authorization::Authorization {
		pool: runtime.store.pool.clone(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authority
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&aidash_server::registry::EntityRef {
					id: "reference-image-test".into(),
					version: "1.0.0".into(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let image = upload(
		&execution.subject,
		"chart.png",
		"image/png",
		b"\x89PNG\r\n\x1a\n",
	)
	.await;
	let input = json!({"entry":{"id":"","version":"1.0.0","kind":"agent","name":{"en":"Image agent"},"description":{"en":"Fixture"},"config":{"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"instructions":"Use the reference images.","reference_embedding":{"id":"reference-image-test","version":"1.0.0"},"remove_default":[]}},"documents":[{"name":"chart.png","media_type":"image/png","upload_id":image}]});
	let key = Uuid::new_v4();
	let first = personal(&execution.subject, key, input.clone()).await;
	assert_eq!(first.0, 200, "{first:?}");
	assert_eq!(count.load(Ordering::SeqCst), 1);
	let source = first.1["config"]["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|binding| binding["kind"] == "source")
		.unwrap()["target"]
		.clone();
	let record = AgentKnowledgeImage::objects()
		.filter(AgentKnowledgeImage::field_agent_key().eq(source["id"].as_str().unwrap()))
		.filter(AgentKnowledgeImage::field_agent_version().eq(source["version"].as_str().unwrap()))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(record.bytes.as_slice(), b"\x89PNG\r\n\x1a\n".as_slice());
	assert_eq!(record.document_index, 0);
	assert_eq!(record.media_type, "image/png");
	assert_eq!(record.size, 8);
	assert_eq!(
		record.sha256,
		aidash_domain::semantic::indexing::content_digest_bytes(&record.bytes)
	);
	let entry = registered_entry(first.1.clone());
	assert_json(
		execution
			.subject
			.post(
				"/api/authorization/acme/catalog/approvals",
				&json!({"node":aidash_domain::nodes::NodeName::derived("acme"), "approvals":[
					{"entry":{"id":source["id"],"version":source["version"]},"enabled":true,"expected_revision":0},
					{"entry":{"id":entry.id,"version":entry.version},"enabled":true,"expected_revision":0}
				]}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_json(
		execution
			.subject
			.post(
				&format!("/api/tasks/{}/claim", execution.task),
				&json!({"revision":0,"agent":{"id":entry.id,"version":entry.version}}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let harness = Harness {
		federation: runtime.clone(),
	};
	for _ in 0..12 {
		if !harness.worker_once().await.unwrap() {
			break;
		}
	}
	let body = execution
		.provider
		.received
		.try_recv()
		.expect("agent must reach inference");
	let context: Value = crate::native_request::captured_context(&body);
	assert_eq!(
		context["snapshot"]["reference_documents"],
		json!([{"name":"chart.png"}])
	);
	// Observe a full collection pass by giving it an unreferenced sibling.
	let objects_query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("core_objects"))
		.and_where(Expr::col("kind").eq("reference_document"))
		.order_by(Alias::new("id"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	let objects = || async {
		sqlx::query_scalar::<_, Uuid>(&objects_query)
			.fetch_all(runtime.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let original = objects().await;
	assert_eq!(original.len(), 1);
	let mut other = input.clone();
	other["entry"]["name"]["en"] = json!("Other image agent");
	other["documents"][0]["name"] = json!("other.png");
	let registered = personal(&execution.subject, Uuid::new_v4(), other).await;
	assert_eq!(registered.0, 200, "{registered:?}");
	let siblings = objects().await;
	assert_eq!(siblings.len(), 2);
	let orphan = siblings.into_iter().find(|id| *id != original[0]).unwrap();
	let delete = Query::delete()
		.from_table(Alias::new(AgentKnowledgeExtraction::table_name()))
		.and_where(Expr::col("object_id").eq(orphan.into_value()))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&delete)
		.execute(runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let sweep = tokio::spawn(aidash_server::capabilities::reclamation::run(
		runtime.store.clone(),
		stopping,
	));
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		while objects().await.contains(&orphan) {
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("collection must remove the unnamed image original");
	stop.send(true).unwrap();
	sweep.await.unwrap().unwrap();
	assert_eq!(objects().await, original);
	let calls = count.load(Ordering::SeqCst);
	server.abort();
	assert_replay(&first, personal(&execution.subject, key, input).await);
	assert_eq!(count.load(Ordering::SeqCst), calls);
}

async fn personal_agent_roundtrip(mut execution: ExecutionFixture, large_documents: bool) {
	let app = &execution.app;
	let f = &app.runtime;
	let subject = &execution.subject;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let skill = json!({"id":"writing","version":"1.0.0","kind":"skill","name":{"en":"Writing"},"description":{"en":"Writing"},"config":{"instructions":"Use the provided reference documents."}});
	assert_eq!(
		subject
			.post("/api/registry", &skill, "json")
			.await
			.unwrap()
			.status_code(),
		200
	);
	let mut input = json!({"entry":{"id":"","version":"1.0.0","kind":"agent","name":{"en":"Personal"},"description":{"en":"Skills first"},"config":{"model":{"id":"model","version":"1.0.0"},"exposure":{"version":"deferred@1"},"bindings":[{"kind":"skill","target":{"registry_deployment":f.config.deployment,"id":"writing","version":"1.0.0"},"narrow":{},"exposure":"eager"}],"remove_default":[]}},"documents":[{"name":"private.pdf","media_type":"application/pdf","text":"PRIVATE-REFERENCE-123"}]});
	if large_documents {
		let mut model = aidash_server::database::test_root(async |outside| {
			f.registry.get(outside, &tenant, "model", "1.0.0").await
		})
		.await
		.unwrap();
		model.id = "small-model".into();
		// The default tools include the Schedule tools (#557), the Tenant
		// Configurator's tools (#1155) and the Drive and browser tools (#1176,
		// #1187). With them, 131,072 leaves the document under the 4,000-token
		// whole-set limit, so it would be sent whole.
		model.config["context_window"] = json!(262144);
		test_root(async |outside| f.registry.register(outside, &tenant, model).await)
			.await
			.unwrap();
		input["entry"]["config"]["model"]["id"] = json!("small-model");
		let tools = tool::builtins()
			.values()
			.map(|tool| tool.specification())
			.collect::<Vec<_>>();
		let budget = context::RequestBudget {
			input_format: Default::default(),
			window: 262144,
			instructions: "",
			tools: &tools,
			projection: &aidash_domain::context::RequestProjection::Native(
				aidash_domain::projection::CacheScope {
					tenant: String::new(),
					key_version: 1,
				},
			),
		};
		let private = json!({"reference_documents":input["documents"]});
		// Leave 6,000 units for the system prompt and thread: admission fits,
		// but reserving 8,192 units without accounting for documents cannot.
		let padding = budget.remaining(&context::Context::default(), &private) - 6000;
		input["documents"][0]["text"] =
			json!(format!("PRIVATE-REFERENCE-123{}", "x".repeat(padding)));
	}
	let expected_text = input["documents"][0]["text"].clone();
	for field in ["name", "text"] {
		let mut invalid = input.clone();
		invalid["documents"][0][field] = json!("invalid\0document");
		let rejected = personal(subject, Uuid::new_v4(), invalid).await;
		assert_eq!(rejected.0, 400, "{rejected:?}");
		assert!(rejected.1.to_string().contains("NUL"), "{rejected:?}");
	}
	let key = Uuid::new_v4();
	assert_eq!(
		personal(&app.deployment_administrator, key, input.clone())
			.await
			.0,
		403
	);
	let first = personal(subject, key, input.clone()).await;
	assert_eq!(first.0, 200, "{first:?}");
	assert!(!first.1.to_string().contains("PRIVATE-REFERENCE"));
	assert_replay(&first, personal(subject, key, input.clone()).await);
	let entry = registered_entry(first.1.clone());
	let source = entry.config["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|b| b["kind"] == "source")
		.unwrap()["target"]
		.clone();
	let documents = AgentKnowledge::objects()
		.filter(AgentKnowledge::field_agent_key().eq(source["id"].as_str().unwrap()))
		.filter(AgentKnowledge::field_agent_version().eq(source["version"].as_str().unwrap()))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	// The record keeps the text's size and digest; the text is stored apart (#624).
	assert_eq!(documents.documents[0]["text"], "");
	assert_eq!(
		documents.documents[0]["text_size"],
		expected_text.as_str().unwrap().len()
	);
	let stored = AgentKnowledgeText::objects()
		.filter(AgentKnowledgeText::field_agent_key().eq(source["id"].as_str().unwrap()))
		.filter(AgentKnowledgeText::field_agent_version().eq(source["version"].as_str().unwrap()))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(stored.bytes, expected_text.as_str().unwrap().as_bytes());
	let mut changed = input.clone();
	changed["documents"][0]["text"] = json!("Different");
	assert_eq!(personal(subject, key, changed).await.0, 409);
	let state = assert_json(
		app.deployment_administrator
			.get("/api/state")
			.await
			.unwrap(),
		200,
	);
	assert!(!state.to_string().contains("PRIVATE-REFERENCE"));
	assert!(!state.to_string().contains("private.pdf"));
	let mut cloned = entry.clone();
	cloned.id = "cloned-personal".into();
	cloned.binding_normalization = None;
	let cloned = test_root(async |outside| f.registry.register(outside, &tenant, cloned).await)
		.await
		.unwrap();
	assert_eq!(
		test_root(async |outside| knowledge::load(outside, &f.registry, &tenant, &cloned).await)
			.await
			.unwrap(),
		test_root(async |outside| knowledge::load(outside, &f.registry, &tenant, &entry).await)
			.await
			.unwrap()
	);
	// A text document needs text; a PDF without a text layer registers (#1168).
	let mut invalid = input;
	invalid["documents"][0]["media_type"] = json!("text/plain");
	invalid["documents"][0]["text"] = json!(" ");
	assert_eq!(personal(subject, Uuid::new_v4(), invalid).await.0, 400);
	let model = &entry.config["model"];
	let approvals: Vec<Value> = (large_documents.then(|| model.clone()))
		.into_iter()
		.chain([
		json!({"id":"writing","version":"1.0.0"}),
		source.clone(),
		json!({"id":entry.id,"version":entry.version}),
	])
	.map(|reference| json!({"entry":{"id":reference["id"],"version":reference["version"]},"enabled":true,"expected_revision":0}))
	.collect();
	assert_json(
		subject
			.post(
				"/api/authorization/acme/catalog/approvals",
				&json!({"node":aidash_domain::nodes::NodeName::derived("acme"), "approvals": approvals }),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let claimed = subject
		.post(
			&format!("/api/tasks/{}/claim", execution.task),
			&json!({"revision":0,"agent":{"id":entry.id,"version":entry.version}}),
			"json",
		)
		.await
		.unwrap();
	assert_json(claimed, 200);
	let harness = Harness {
		federation: f.clone(),
	};
	for _ in 0..12 {
		if !harness.worker_once().await.unwrap() {
			break;
		}
	}
	let diagnostic_state = assert_json(subject.get("/api/state").await.unwrap(), 200);
	let body = execution
		.provider
		.received
		.try_recv()
		.unwrap_or_else(|error| panic!("no inference ({error}): {}", diagnostic_state["runs"]));
	let run: Uuid = serde_json::from_value(diagnostic_state["runs"][0]["id"].clone()).unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let run =
		aidash_server::database::test_root(async |outside| f.store.run(outside, &scope, run).await)
			.await
			.unwrap();
	let borrowed =
		aidash_server::authorization::services::execution::testing::message_limit_in_transaction(
			f, &run,
		)
		.await
		.unwrap();
	assert_eq!(
		borrowed,
		test_root(async |outside| f.run_message_limit(outside, &run).await)
			.await
			.unwrap(),
		"private documents and Skills count the same on the caller's transaction"
	);
	let context: Value = crate::native_request::captured_context(&body);
	let delivered = &context["snapshot"]["reference_documents"];
	if large_documents {
		// Too large to send whole: the request carries a table of contents.
		let line = delivered["table_of_contents"][0]
			.as_str()
			.unwrap_or_else(|| panic!("no table of contents: {delivered}"));
		assert!(line.contains("| private.pdf |"), "{delivered}");
		assert!(!delivered.to_string().contains("PRIVATE-REFERENCE-123"));
	} else {
		assert_eq!(delivered[0]["text"], expected_text);
	}
	let instructions = body["messages"][0]["content"].as_str().unwrap();
	assert!(instructions.contains("Use the provided reference documents."));
	assert!(!instructions.contains("PRIVATE-REFERENCE-123"));
}

#[allow(unused_imports)]
use aidash_server_test_support::native_request;
