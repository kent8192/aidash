//! Recovery ledger fixtures. Built-in Memory banks never enter the ledger (ADR 0126), so
//! the ledger, floor and archive cases retired with Tenant memory providers (#1022).
use super::*;

use aidash_application::ports::memory::objects::{Object, ObjectName, ObjectPage, RecoveryObjects};
use aidash_application::{Error as ApplicationError, Result as ApplicationResult};
use aidash_server::semantic::services::memory_recovery as management;
use std::{collections::BTreeMap, sync::atomic::Ordering};

/// Models object-store durability separately from delivery of its acknowledgement.
#[derive(Default)]
pub(super) struct Objects {
	entries: Mutex<BTreeMap<String, Object>>,
	pub(super) outage: AtomicBool,
	lose_reply: AtomicBool,
	read_only_shards: Mutex<Option<std::path::PathBuf>>,
	pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
	pub(super) pause_list: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}
#[async_trait::async_trait]
impl RecoveryObjects for Objects {
	async fn get(&self, name: &str, generation: Option<&str>) -> ApplicationResult<Option<Object>> {
		if self.outage.load(Ordering::SeqCst) {
			return Err(ApplicationError::SemanticUnavailable);
		}
		let entries = self.entries.lock().unwrap();
		Ok(entries
			.get(name)
			.filter(|value| generation.is_none_or(|g| g == value.generation))
			.cloned())
	}
	async fn create(&self, name: &str, bytes: &[u8]) -> ApplicationResult<String> {
		let pause = self.pause.lock().unwrap().take();
		if let Some((entered, release)) = pause {
			entered.notify_one();
			release.notified().await;
		}
		if self.outage.load(Ordering::SeqCst) {
			return Err(ApplicationError::SemanticUnavailable);
		}
		let mut entries = self.entries.lock().unwrap();
		if let Some(old) = entries.get(name) {
			return if old.bytes == bytes {
				Ok(old.generation.clone())
			} else {
				Err(ApplicationError::Conflict(
					"immutable object differs".into(),
				))
			};
		}
		let generation = (entries.len() + 1).to_string();
		entries.insert(
			name.to_owned(),
			Object {
				bytes: bytes.to_vec(),
				generation: generation.clone(),
			},
		);
		if let Some(path) = self.read_only_shards.lock().unwrap().take() {
			use std::os::unix::fs::PermissionsExt;
			std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500)).unwrap();
		}
		if self.lose_reply.swap(false, Ordering::SeqCst) {
			return Err(ApplicationError::SemanticUnavailable);
		}
		Ok(generation)
	}
	async fn list(&self, prefix: &str, _: Option<&str>) -> ApplicationResult<ObjectPage> {
		let pause = self.pause_list.lock().unwrap().take();
		if let Some((entered, release)) = pause {
			entered.notify_one();
			release.notified().await;
		}
		if self.outage.load(Ordering::SeqCst) {
			return Err(ApplicationError::SemanticUnavailable);
		}
		Ok(ObjectPage {
			objects: self
				.entries
				.lock()
				.unwrap()
				.iter()
				.filter(|(key, _)| key.starts_with(prefix))
				.map(|(name, value)| ObjectName {
					name: name.clone(),
					generation: value.generation.clone(),
				})
				.collect(),
			next: None,
		})
	}
	async fn delete(&self, name: &str, generation: &str) -> ApplicationResult<()> {
		if self.outage.load(Ordering::SeqCst) {
			return Err(ApplicationError::SemanticUnavailable);
		}
		let mut entries = self.entries.lock().unwrap();
		if entries
			.get(name)
			.is_some_and(|old| old.generation != generation)
		{
			return Err(ApplicationError::Conflict("generation changed".into()));
		}
		entries.remove(name);
		Ok(())
	}
}

#[rstest]
#[tokio::test]
async fn scheduled_backup_revalidates_subject_authority_with_the_actual_read_only_job_login(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let home = aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme");
	let owner = aidash_domain::qualified_agent(&home, "a", "1.0.0");
	authorization.replace("acme", 1, serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent","node":&home.node}},"policies":[{"id":"backup-proof","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(), "deployment_administrator").await.unwrap();
	for id in ["m", "e", "a"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&home.node,
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let credential = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	let actor = authorization.authenticate(&credential.token).await.unwrap();
	let bank = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	memory::mutate(
		&store,
		&actor,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("Subject-owned backup proof"),
			},
		),
	)
	.await
	.unwrap();
	let job = read_only_job(&store, database.recovery_directory.path()).await;
	let receipt =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management::protection::backup_all(
				outside,
				&job,
				database.recovery_directory.path(),
				Arc::new(Objects::default()),
				Default::default(),
			)
			.await
		}))
		.await
		.unwrap();
	assert!(
		receipt.complete,
		"Subject-origin authority checks must not require audit writes under the read-only Job login"
	);
	// A CronJob gets its own key from Workload enrolment and uses the
	// maintenance login's certificate.
	let database_url = crate::native_database::with_login(&database.url, "aidash_memory_recovery");
	let settings = tempfile::tempdir().unwrap();
	std::fs::write(
		settings.path().join("base.toml"),
		include_str!(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/settings/base.example.toml"
		)),
	)
	.unwrap();
	let command = |action: &str| {
		let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_manage"));
		command
			.args(["memory-recovery", action, "--directory"])
			.arg(database.recovery_directory.path())
			.env_clear()
			.env("REINHARDT_ENV", "local")
			.env("REINHARDT_SETTINGS_DIR", settings.path())
			.env("TOKIO_WORKER_THREADS", "2")
			.env(
				"REINHARDT_SECRET_KEY",
				format!("memory-recovery-fixture-{}", Uuid::new_v4()),
			)
			.env("DATABASE_URL", &database_url)
			.env("AIDASH_DEPLOYMENT_ID", job.deployment.as_str());
		if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
			command.env("LLVM_PROFILE_FILE", profile);
		}
		command
	};

	let refused = command("protect").output().unwrap();
	assert!(!refused.status.success());
	let diagnostic = String::from_utf8_lossy(&refused.stderr);
	assert!(
		diagnostic.contains("requires --writers-fenced after stopping every floor writer"),
		"{diagnostic}"
	);

	let output = command("status").arg("--json").output().unwrap();
	assert!(
		output.status.success(),
		"maintenance command startup: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
	assert_eq!(status["serving"], true);
}

/// Real controller-owned database boundary shared by Subject and Run-origin archive tests.
pub(super) async fn read_only_job(store: &Store, directory: &std::path::Path) -> Store {
	use sqlx::{ConnectOptions as _, Executor as _};
	let options = store.pool.connect_options();
	let database = options.get_database().unwrap();
	let ddl = std::process::Command::new("python3")
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
        .args(["-c", "import sys; sys.path.insert(0, 'enterprise/infra/gcp/control'); from kube import memory_role_sql; print(memory_role_sql(sys.argv[1]))", database])
        .output().unwrap();
	assert!(
		ddl.status.success(),
		"{}",
		String::from_utf8_lossy(&ddl.stderr)
	);
	let ddl = String::from_utf8(ddl.stdout).unwrap();
	let admin = crate::native_database::admin_pool(store.pool.fixture_driver()).await;
	admin.execute(ddl.as_str()).await.unwrap();
	let url = crate::native_database::with_login(
		options.to_url_lossy().as_str(),
		"aidash_memory_recovery",
	);
	let pool = sqlx::postgres::PgPoolOptions::new()
		.max_connections(8)
		.connect(&url)
		.await
		.unwrap();
	let mut job = Store::from_pool(pool, store.deployment.clone())
		.await
		.unwrap();
	job.keyless = store.keyless.clone();
	management::attach(job, directory.to_owned()).await.unwrap()
}
