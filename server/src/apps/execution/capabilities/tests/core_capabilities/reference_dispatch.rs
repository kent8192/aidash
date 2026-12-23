use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

struct DispatchFixture {
	c: CoreFixture,
	id: Uuid,
	path: String,
	bytes: Vec<u8>,
	valid: Runtime,
}

#[rstest::fixture]
fn dispatch_fixture(
	#[default("mismatch")] case: &str,
	#[future] runtime_fixture: CoreFixture,
) -> impl std::future::Future<Output = DispatchFixture> {
	let runtime_fixture = Box::pin(runtime_fixture);
	async move {
		let mut c = runtime_fixture.await;
		let valid = c.f.store.capabilities.clone();
		let mut profile = (*valid.0).clone();
		if case == "mismatch" {
			profile.cpu += 1;
		} else {
			profile.output_bytes = 4096;
		}
		c.f.store.capabilities = Runtime::new(profile).unwrap();
		c.app.context.set_singleton(c.f.clone());
		let bytes = include_bytes!("../../../tests/fixtures/dispatch.xlsx").to_vec();
		let (status, added) = tus_reference(
			&c.app,
			&c.token,
			"dispatch.xlsx",
			"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
			&bytes,
		)
		.await;
		assert_eq!(status, 200, "{added}");
		let id: Uuid = serde_json::from_value(added["reference"]["reference_id"].clone()).unwrap();
		let path = format!("/api/references/{id}");
		DispatchFixture {
			c,
			id,
			path,
			bytes,
			valid,
		}
	}
}

async fn record(f: &DispatchFixture) -> Value {
	{
		let query_bind_1 = f.id;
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
		.fetch_one(f.c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap()
}

#[rstest::rstest]
#[case("mismatch")]
#[case("output")]
#[tokio::test]
async fn extraction_requires_current_runner_limits_and_its_text_passes_any_output_budget(
	#[case] case: &str,
	#[with(case)]
	#[future]
	dispatch_fixture: DispatchFixture,
	#[from(worker_control)] control_1: WorkerControl,
) {
	use super::extraction_lifecycle_tests::runner;
	let mut f = Box::pin(dispatch_fixture).await;
	let expiry: Option<chrono::DateTime<chrono::Utc>> = {
		let query_bind_1 = f.id;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("expires_at"))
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
		.fetch_one(f.c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert!(
		expiry.is_none(),
		"committed reference cannot retain an upload expiry"
	);
	let WorkerControl { stop, receiver: rx } = control_1;
	// Act: launch extraction after checking this case-specific reference and runner limits.
	let mut worker = tokio::spawn(aidash_server::capabilities::operations::run(
		f.c.f.store.clone(),
		rx,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
	if case == "mismatch" {
		loop {
			let (_, state) = request(&f.c.app, &f.c.token, "GET", &f.path, Value::Null).await;
			if state["extraction_state"] == "runtime_unavailable" {
				break;
			}
			assert!(tokio::time::Instant::now() < deadline, "{state}");
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
		let data = record(&f).await;
		assert!(data["instance"].is_null());
		let operation = data["operation_id"].as_str().unwrap();
		assert_eq!(
			runner(
				&f.c,
				reqwest::Method::GET,
				&format!("/v2/document-jobs/{operation}"),
				None
			)
			.await["status"],
			"absent"
		);
		stop.send(true).unwrap();
		worker.await.unwrap().unwrap();
		f.c.f.store.capabilities = f.valid.clone();
		f.c.app.context.set_singleton(f.c.f.clone());
		stop.send_replace(false);
		worker = tokio::spawn(aidash_server::capabilities::operations::run(
			f.c.f.store.clone(),
			stop.subscribe(),
		));
	}
	loop {
		let (_, state) = request(&f.c.app, &f.c.token, "GET", &f.path, Value::Null).await;
		if state["state"] == "ready" {
			// The text is fetched as a file in parts, so a small command
			// output budget no longer cuts it (#1168 decision 6).
			assert_eq!(state["extraction_state"], "ready", "{state}");
			assert!(
				state["extraction"]["size"].as_u64().unwrap() >= 12000,
				"{state}"
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{state}");
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	let data = record(&f).await;
	let operation = data["operation_id"].as_str().unwrap();
	loop {
		let state = runner(
			&f.c,
			reqwest::Method::GET,
			&format!("/v2/document-jobs/{operation}"),
			None,
		)
		.await;
		if state["acknowledged"] == true {
			assert!(state.get("stdout").is_none());
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{state}");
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
		f.bytes
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	f.c.close().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;
