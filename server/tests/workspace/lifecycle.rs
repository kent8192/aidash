//! Process-level startup and migration contracts on a disposable database.
use aidash_server_test_support::WorkspaceDatabase;
use aidash_test_infra::postgres;
use reinhardt::query::{
	Expr, IntoIden as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use std::{net::TcpListener, time::Duration};
use tokio::{process::Command, time::timeout};

fn binary(url: &str, args: &[&str]) -> Command {
	let mut cmd = Command::new(env!("CARGO_BIN_EXE_aidash"));
	// Keep the test runner's library path and LLVM profile settings, but
	// never pick up a developer's server, storage or identity configuration.
	for (key, _) in std::env::vars_os() {
		if key
			.to_str()
			.is_some_and(|name| name.starts_with("AIDASH_") || name.starts_with("REINHARDT_"))
		{
			cmd.env_remove(key);
		}
	}
	cmd.args(args)
		.env("DATABASE_URL", url)
		.env("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "local")
		.env("TOKIO_WORKER_THREADS", "2")
		.kill_on_drop(true);
	cmd
}

async fn refused(cmd: &mut Command, message: &str) {
	let out = timeout(Duration::from_secs(40), cmd.output())
		.await
		.expect("command should refuse before serving")
		.unwrap();
	let error = String::from_utf8_lossy(&out.stderr);
	assert!(
		!out.status.success() && error.contains(message),
		"expected {message}, got {:?}: {error}",
		out.status
	);
}

async fn run(cmd: &mut Command) {
	let out = timeout(Duration::from_secs(120), cmd.output())
		.await
		.expect("command should finish")
		.unwrap();
	assert!(
		out.status.success(),
		"{}",
		String::from_utf8_lossy(&out.stderr)
	);
}

#[tokio::test]
async fn only_a_real_migration_can_establish_the_workspace_baseline() {
	let (_instance, _pool, _port, admin) = postgres::postgres_container(false).await;
	let db = postgres::prepare_database(&admin, "workspace_install").await;
	let superuser = postgres::database_admin_url(&admin, "workspace_install");
	let setup = || {
		let mut command = binary(&db.owner_url, &["setup-roles"]);
		command.env("AIDASH_SUPERUSER_DATABASE_URL", &superuser);
		command
	};
	refused(
		setup().args(["--iam-role-map", "unknown=fixture"]),
		"unknown role key",
	)
	.await;
	// The shared image has no pgvector: setup must say what is missing.
	refused(&mut setup(), "could not create extension vector").await;
	let connection = sqlx::PgPool::connect(&db.owner_url).await.unwrap();
	refused(
		&mut binary(&db.server_url, &["server"]),
		"migrations are not applied",
	)
	.await;
	for option in ["--fake", "--fake-initial"] {
		refused(
			&mut binary(&db.owner_url, &["migrate", option]),
			"empty-database baseline cannot be faked",
		)
		.await;
	}
	let schema = || async {
		let exists = Query::select()
			.expr(Expr::cust("to_regclass('public.workspaces') IS NOT NULL"))
			.to_string(PostgresQueryBuilder);
		sqlx::query_scalar::<_, bool>(&exists)
			.fetch_one(&connection)
			.await
			.unwrap()
	};
	assert!(!schema().await);
	run(&mut binary(&db.owner_url, &["migrate"])).await;
	assert!(schema().await);
	refused(
		&mut binary(&db.owner_url, &["migrate", "workspaces", "zero", "--fake"]),
		"baseline reversal cannot be faked",
	)
	.await;
	assert!(schema().await);
	let runtime = sqlx::PgPool::connect(&db.server_url).await.unwrap();
	let may = |privilege: &str| {
		SimpleExpr::FunctionCall(
			"has_table_privilege".into_iden(),
			vec![
				Expr::value("reinhardt_migrations").into(),
				Expr::value(privilege).into(),
			],
		)
	};
	let held = Query::select()
		.expr(may("SELECT"))
		.expr(may("INSERT"))
		.to_string(PostgresQueryBuilder);
	let privileges: (bool, bool) = sqlx::query_as(&held).fetch_one(&runtime).await.unwrap();
	assert_eq!(privileges, (true, false));
	runtime.close().await;
	connection.close().await;
}

#[tokio::test]
async fn server_serves_health_and_isolates_probes_until_graceful_shutdown() {
	let db = WorkspaceDatabase::new().await;
	let dir = tempfile::tempdir().unwrap();
	let profile = dir.path().join("profile.json");
	let storage = dir.path().join("storage");
	std::fs::write(
		&profile,
		json!({"admission":true,"storage":storage}).to_string(),
	)
	.unwrap();
	let api = TcpListener::bind("127.0.0.1:0").unwrap();
	let probe = TcpListener::bind("127.0.0.1:0").unwrap();
	let address = api.local_addr().unwrap();
	let internal = probe.local_addr().unwrap();
	let mut command = binary(&db.server_url, &["server"]);
	command
		.env("AIDASH_LISTEN", address.to_string())
		.env("AIDASH_PROBE_LISTEN", internal.to_string())
		.env("AIDASH_CAPABILITY_PROFILE", &profile);
	let client = reqwest::Client::builder()
		.no_proxy()
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();
	drop((api, probe));
	let mut process = command.spawn().unwrap();
	let health = timeout(Duration::from_secs(45), async {
		loop {
			if let Some(status) = process.try_wait().unwrap() {
				panic!("server exited before listening: {status}");
			}
			if let Ok(reply) = client.get(format!("http://{address}/health")).send().await {
				break reply;
			}
			tokio::time::sleep(Duration::from_millis(80)).await;
		}
	})
	.await
	.expect("server should start");
	assert!(storage.is_dir());
	assert_eq!(health.status(), 200);
	assert_eq!(
		health.json::<Value>().await.unwrap(),
		json!({"status":"ok"})
	);
	for path in ["/ready", "/live"] {
		let reply = client
			.get(format!("http://{internal}{path}"))
			.send()
			.await
			.unwrap();
		assert_eq!(reply.status(), 200);
		assert_eq!(reply.json::<Value>().await.unwrap(), json!({"status":"ok"}));
	}
	let private = client
		.get(format!("http://{internal}/api/workspaces"))
		.send()
		.await
		.unwrap();
	assert_eq!(private.status(), 404);
	// Without a configured identity provider nobody can sign in, so the API
	// answers that it is unavailable and serves nothing.
	let no_login = client
		.get(format!("http://{address}/api/workspaces"))
		.send()
		.await
		.unwrap();
	assert_eq!(no_login.status(), 503);
	assert_eq!(
		no_login.json::<Value>().await.unwrap(),
		json!({"error":"temporarily unavailable"})
	);
	drop(client);
	let pid = process.id().expect("running test server");
	assert!(
		Command::new("kill")
			.args(["-TERM", &pid.to_string()])
			.status()
			.await
			.unwrap()
			.success()
	);
	let status = timeout(Duration::from_secs(20), process.wait())
		.await
		.expect("SIGTERM must stop the server")
		.unwrap();
	assert!(status.success(), "{status}");
}

#[tokio::test]
async fn runner_storage_configuration_is_validated_before_listening() {
	let db = WorkspaceDatabase::new().await;
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("profile.json");
	for (profile, message) in [
		(
			json!({"admission":true}),
			"Runner requires shared blob storage",
		),
		(
			json!({"blob_storage":{"type":"gcs","bucket":"one/two"}}),
			"invalid blob_storage bucket",
		),
		(
			json!({"blob_storage":{"type":"other","bucket":"valid"}}),
			"blob_storage type must be gcs or s3",
		),
	] {
		std::fs::write(&path, profile.to_string()).unwrap();
		refused(
			binary(&db.server_url, &["server"])
				.env("AIDASH_CAPABILITY_PROFILE", &path)
				.env("AIDASH_LISTEN", "127.0.0.1:0"),
			message,
		)
		.await;
	}
}
