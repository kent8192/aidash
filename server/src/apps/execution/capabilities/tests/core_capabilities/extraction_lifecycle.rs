use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

const ORIGINAL: &[u8] = include_bytes!("../../../tests/fixtures/dispatch.xlsx");

struct ExtractionFixture {
	c: CoreFixture,
	record_id: Uuid,
	path: String,
	operation: Uuid,
	original_file: Uuid,
	expected: &'static str,
	expected_runner: &'static str,
}

pub(super) async fn runner(
	c: &CoreFixture,
	method: reqwest::Method,
	path: &str,
	body: Option<Value>,
) -> Value {
	let profile = c.f.store.capabilities.0.runner.as_ref().unwrap();

	let mut request = aidash_integrations::runner::RunnerTls::default()
		.client(&profile.endpoint)
		.await
		.unwrap()
		.request(
			method,
			format!("{}{path}", profile.endpoint.trim_end_matches('/')),
		)
		.timeout(std::time::Duration::from_secs(60));
	if let Some(body) = body {
		request = request.json(&body);
	}
	let reply = request.send().await.unwrap();
	if reply.status() == reqwest::StatusCode::NOT_FOUND {
		return json!({"status":"absent"});
	}
	reply.error_for_status().unwrap().json().await.unwrap()
}

#[rstest::fixture]
fn extraction_lifecycle_fixture(
	#[default("failed")] case: &'static str,
	#[future] runtime_fixture: CoreFixture,
) -> impl std::future::Future<Output = ExtractionFixture> {
	let runtime_fixture = Box::pin(runtime_fixture);
	async move {
		let mut c = runtime_fixture.await;

		let (status, added) = tus_reference(
			&c.app,
			&c.token,
			"dispatch.xlsx",
			"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
			ORIGINAL,
		)
		.await;
		assert_eq!(status, 200, "{added}");
		let id: Uuid = serde_json::from_value(added["reference"]["reference_id"].clone()).unwrap();
		let path = format!("/api/references/{id}");
		let mut data: Value = {
			let query_bind_1 = id;
			sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("data"))
					.from(Alias::new("core_records"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		let operation: Uuid = serde_json::from_value(data["operation_id"].clone()).unwrap();
		let original = data["original"].clone();
		let original_file: Uuid =
			serde_json::from_value(data["original"]["file_id"].clone()).unwrap();
		let digest = aidash_server::registry::digest(&json!(["extract/1", id, original]));
		let disabled = case.starts_with("disabled");
		let mut expected_runner = "absent";
		if case != "disabled_undispatched" {
			let health = runner(&c, reqwest::Method::GET, "/v1/health", None).await;
			data["instance"] = health["instance"].clone();
			let undispatched = matches!(case, "disabled_intent" | "revoked_intent");
			data["dispatch_pending"] = json!(undispatched);
			if !undispatched {
				let staged = matches!(case, "cancelled" | "disabled_staged");
				let files = if staged {
					json!([{"file_id":original["file_id"],"path":"original","scope":"references","size":original["size"],"digest":original["digest"]}])
				} else {
					json!([])
				};
				let code = if case == "truncated" {
					r#"python -I -c 'print("x" * (9 << 20))'"#
				} else if case == "malformed" {
					"printf null"
				} else if case == "failed" {
					"exit 7"
				} else {
					"sleep 30; printf must-not-complete"
				};
				// Inject a real runner failure or leave its real input staging open.
				// The database models the already committed extraction intent.
				let observed = runner(&c, reqwest::Method::POST, "/v1/operations", Some(json!({"operation_id":operation,"area_id":id,"epoch":1,"digest":digest,"usage_tenant":"acme","kind":"shell","code":code,"seconds":40,"files":files}))).await;
				if staged {
					assert_eq!(observed["status"], "awaiting_files");
				}
				if case == "cancelled" {
					let cancelled = runner(
						&c,
						reqwest::Method::POST,
						&format!("/v1/operations/{operation}/cancel"),
						None,
					)
					.await;
					assert_eq!(cancelled["status"], "cancelled");
				}
				if !staged {
					let wanted = if matches!(case, "truncated" | "malformed") {
						"completed"
					} else if case == "failed" {
						"failed"
					} else {
						"running"
					};
					let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
					loop {
						let observed = runner(
							&c,
							reqwest::Method::GET,
							&format!("/v1/operations/{operation}"),
							None,
						)
						.await;
						if observed["status"] == wanted {
							break;
						}
						assert!(tokio::time::Instant::now() < deadline, "{observed}");
						tokio::time::sleep(std::time::Duration::from_millis(100)).await;
					}
				}
				expected_runner = if matches!(case, "truncated" | "malformed") {
					"completed"
				} else if case == "failed" {
					"failed"
				} else {
					"cancelled"
				};
			}
			{
				let query_bind_1 = id;
				let query_bind_2 = data;
				sqlx::query(
					&Query::update()
						.table(Alias::new("core_records"))
						.value_expr(
							Alias::new("data"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(c.f.store.pool.fixture_driver())
				.await
			}
			.unwrap();
			if case == "revoked_intent" {
				let (status, response) = request(
					&c.app,
					&c.token,
					"POST",
					&format!("{path}/revoke"),
					json!({"expected_revision":added["reference"]["revision"]}),
				)
				.await;
				assert_eq!(status, 200, "{response}");
			}
		}
		if disabled {
			let mut profile = (*c.f.store.capabilities.0).clone();
			profile.admission = false;
			c.f.store.capabilities = Runtime::new(profile).unwrap();
			c.app.context.set_singleton(c.f.clone());
		}
		ExtractionFixture {
			c,
			record_id: id,
			path,
			operation,
			original_file,
			expected: if case == "truncated" {
				"extraction_failed"
			} else if disabled {
				"admission_disabled"
			} else {
				"extraction_failed"
			},
			expected_runner,
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn revoked_undispatched_extraction_intent_releases_its_original_object(
	#[future]
	#[from(running_extraction)]
	#[with("revoked_intent")]
	extraction_lifecycle_fixture: (ExtractionFixture, CapabilityWorker),
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let (f, worker) = Box::pin(extraction_lifecycle_fixture).await;
	let stop = worker.stop.clone();
	let query = Query::select()
		.columns([Alias::new("state"), Alias::new("data")])
		.from(Alias::new("core_records"))
		.and_where(
			reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(Expr::cust("$1")),
		)
		.to_string(PostgresQueryBuilder);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
	loop {
		let (state, data): (String, Value) = sqlx::query_as(&query)
			.bind(f.record_id)
			.fetch_one(f.c.f.store.pool.fixture_driver())
			.await
			.unwrap();
		if state == "revoked" && data["runner_released"] == true && data["objects_released"] == true
		{
			assert_eq!(data["dispatch_pending"], false);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{state}: {data}");
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	let object: Option<Uuid> = {
		let query_bind_1 = f.original_file;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("core_objects"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(f.c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert!(object.is_none(), "revoked original object remained owned");
	assert!(!f.c.root.join(f.original_file.simple().to_string()).exists());
	assert_eq!(
		runner(
			&f.c,
			reqwest::Method::GET,
			&format!("/v1/operations/{}", f.operation),
			None
		)
		.await["status"],
		"absent"
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	f.c.close().await;
}

#[rstest::rstest]
#[case("failed")]
#[case("cancelled")]
#[case("truncated")]
#[case("malformed")]
#[case("disabled_undispatched")]
#[case("disabled_intent")]
#[case("disabled_staged")]
#[case("disabled_running")]
#[tokio::test]
async fn extraction_releases_terminal_runner_payloads_and_rollback_starts_no_new_parser(
	#[case] case: &'static str,
	#[future]
	#[from(running_extraction)]
	#[with(case)]
	extraction_lifecycle_fixture: (ExtractionFixture, CapabilityWorker),
) {
	let (f, worker) = Box::pin(extraction_lifecycle_fixture).await;
	let stop = worker.stop.clone();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
	loop {
		let (status, state) = request(&f.c.app, &f.c.token, "GET", &f.path, Value::Null).await;
		assert_eq!(status, 200, "{state}");
		if state["state"] == "ready" {
			assert_eq!(state["extraction_state"], f.expected, "{case}: {state}");
			assert!(state["extraction"].is_null());
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{case}: {state}");
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	loop {
		let observed = runner(
			&f.c,
			reqwest::Method::GET,
			&format!("/v1/operations/{}", f.operation),
			None,
		)
		.await;
		assert_eq!(observed["status"], f.expected_runner, "{case}: {observed}");
		if f.expected_runner == "absent" {
			break;
		}
		if observed["acknowledged"] == true {
			assert_eq!(observed["termination_confirmed"], true);
			assert_eq!(observed["stdout"], "");
			assert_eq!(observed["files"], json!([]));
			assert_eq!(observed["displays"], json!([]));
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"{case}: acknowledgement missing"
		);
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	let (status, original) = request(
		&f.c.app,
		&f.c.token,
		"GET",
		&format!("{}/download", f.path),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{original}");
	assert_eq!(
		STANDARD.decode(original["data"].as_str().unwrap()).unwrap(),
		ORIGINAL
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	f.c.close().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

#[rstest::fixture]
async fn running_extraction(
	#[default("revoked_intent")] _case: &'static str,
	#[future]
	#[with(_case)]
	extraction_lifecycle_fixture: ExtractionFixture,
	worker_control: WorkerControl,
) -> (ExtractionFixture, CapabilityWorker) {
	let f = Box::pin(extraction_lifecycle_fixture).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			f.c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(f, worker)
}
