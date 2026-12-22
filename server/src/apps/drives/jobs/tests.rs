//! Real queue rows and independent PostgreSQL transactions. A removed Run
//! makes an unintended attempt observable without contacting a Runner.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
use std::time::Duration;

const TENANT: &str = "acme";

async fn worker(database: &DatabaseFixture) -> Store {
	Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		"aidash://drive-jobs".parse().unwrap(),
	)
	.await
	.unwrap()
}

async fn enqueue(database: &DatabaseFixture) -> Job {
	database.tenant(TENANT).await;
	let mut tx = database.begin_fixture().await;
	let node = NodeName::derived(TENANT);
	let drive = db::by_node(tx.as_mut(), TENANT, &node, false)
		.await
		.unwrap();
	let id = Uuid::new_v4();
	db::insert(
		tx.as_mut(),
		"drive_jobs",
		[
			"id",
			"tenant",
			"drive_id",
			"run_id",
			"task_id",
			"author",
			"plan",
			"state",
			"created_at",
		],
		[
			id.into(),
			TENANT.into(),
			drive.id.into(),
			Uuid::new_v4().into(),
			Uuid::new_v4().into(),
			"alice".into(),
			json!({"node":node,"base":"new","changes":[],"files":[],"requester":"alice"}).into(),
			"pending".into(),
			chrono::Utc::now().into(),
		],
	)
	.await
	.unwrap();
	let job = load(tx.as_mut(), TENANT, id).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	job
}

async fn saved(database: &DatabaseFixture, id: Uuid) -> Job {
	let mut tx = database.begin_fixture().await;
	let job = load(tx.as_mut(), TENANT, id).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	job
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_releases_its_claim_connection_before_reading_the_run(database: DatabaseFuture) {
	let database = database.await;
	let mut store = worker(&database).await;
	let id = enqueue(&database).await.id;
	// Make a second checkout impossible. The owner can still read the Run
	// and persist its absence if each local change releases its connection.
	store.pool = crate::database::runtime::connect(&database.url, 1)
		.await
		.unwrap()
		.into_postgres()
		.unwrap()
		.into();
	store.control_pool = store.pool.clone();
	tokio::time::timeout(Duration::from_secs(5), tick(&store))
		.await
		.expect("Drive job waited for its own connection")
		.unwrap();
	let job = saved(&database, id).await;
	assert_eq!(job.state, "failed");
	let result: Value = serde_json::from_str(&job.result.unwrap()).unwrap();
	assert_eq!(result["job_id"], json!(id));
	assert_eq!(result["error_code"], "not_found");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_rechecks_due_time_after_another_worker_defers(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let candidate = enqueue(&database).await;
	let id = candidate.id;
	let mut tx = database.begin_fixture().await;
	db::defer(tx.as_mut(), "drive_jobs", TENANT, id, 0)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let outcome = process(&store, &candidate.tenant, id).await;
	assert!(
		matches!(outcome, Ok(None)),
		"stale scan ran the job: {outcome:?}"
	);
	let job = saved(&database, id).await;
	assert_eq!(job.state, "pending");
	assert!(job.result.is_none());
	assert_eq!(job.attempts, 1);
}

async fn expire(database: &DatabaseFixture, id: Uuid) {
	// Advance the durable queue without relying on a sleep or clock skew.
	let mut tx = database.begin_fixture().await;
	db::update(
		tx.as_mut(),
		"drive_jobs",
		TENANT,
		id,
		[(
			"retry_at",
			Expr::value(chrono::Utc::now() - chrono::Duration::days(1)).into(),
		)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_skips_contended_owners_and_revisits_after_release(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let busy = enqueue(&database).await.id;
	let independent = enqueue(&database).await.id;
	let mut held = database.begin_fixture().await;
	// An old publisher still holds this original key across its whole copy.
	let legacy = crate::database::lock_order::try_advisory_xact(
		held.as_mut(),
		crate::database::lock_order::LockResource::AdvisoryDriveJob,
		crate::database::lock_order::LockKey::Uuid(busy),
		vec![SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				Expr::value(format!("drive-job:{busy}")).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	assert!(legacy);
	tokio::time::timeout(Duration::from_secs(5), tick(&store))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(saved(&database, busy).await.state, "pending");
	assert_eq!(saved(&database, independent).await.state, "failed");
	held.rollback().await.unwrap();

	let mut held = database.begin_fixture().await;
	let row = db::select("drive_jobs", TENANT)
		.and_where(db::col("id").eq(Expr::value(busy)))
		.to_owned();
	assert!(
		crate::database::lock_order::queries::query_optional_model::<Job>(
			held.as_mut(),
			crate::database::lock_order::LockResource::DriveJobs,
			vec![crate::database::lock_order::LockKey::Uuid(busy)],
			crate::database::lock_order::LockMode::Update,
			None,
			row,
		)
		.await
		.unwrap()
		.is_some()
	);
	let attempt = tokio::time::timeout(Duration::from_secs(5), process(&store, TENANT, busy))
		.await
		.unwrap();
	assert_eq!(attempt.unwrap(), None);
	held.rollback().await.unwrap();
	assert_eq!(saved(&database, busy).await.attempts, 0);
	tick(&store).await.unwrap();
	assert_eq!(saved(&database, busy).await.state, "failed");
}

async fn heartbeat(store: &Store, owner: &mut Claim<'_>) -> Result<()> {
	// Trigger a heartbeat without sleeping or advancing the database clock.
	tokio::time::pause();
	tokio::time::advance(Duration::from_secs(31)).await;
	tokio::time::resume();
	owner
		.during(store, async {
			tokio::task::yield_now().await;
			Ok(())
		})
		.await
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_renews_during_copy_and_yields_on_contention(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, until) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let before = Claim::new(&job, until);
	let mut active = Claim::new(&job, until);
	heartbeat(&f.store, &mut active).await.unwrap();
	assert_eq!(
		before
			.settle_error(&f.store, Error::Forbidden)
			.await
			.unwrap(),
		None
	);
	assert!(
		ownership::claim(&f.store, TENANT, f.id)
			.await
			.unwrap()
			.is_none()
	);
	let busy = active
		.settle_error(&f.store, Error::SweepBusy("Drive blob"))
		.await;
	assert!(matches!(busy, Err(Error::SweepBusy(_))));
	let (next, _) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(next.attempts, 0);
	assert!(next.result.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_restart_fences_late_failure_and_backoff(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let id = enqueue(&database).await.id;
	let (first, until) = ownership::claim(&store, TENANT, id).await.unwrap().unwrap();
	let old = Claim::new(&first, until);
	let restarted = worker(&database).await;
	assert!(
		ownership::claim(&restarted, TENANT, id)
			.await
			.unwrap()
			.is_none()
	);
	// Abandon the first process after the committed claim. No unlock or
	// release callback is required to take over.
	expire(&database, id).await;
	assert_eq!(
		old.settle_error(&store, Error::Forbidden).await.unwrap(),
		None
	);
	let (next, deadline) = ownership::claim(&restarted, TENANT, id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(next.attempts, 0);
	assert!(deadline > until);
	for late in [Error::Internal("late copy error".into()), Error::Forbidden] {
		assert_eq!(old.settle_error(&store, late).await.unwrap(), None);
	}
	let current = Claim::new(&next, deadline);
	let transient = current
		.settle_error(&restarted, Error::Unavailable("storage offline".into()))
		.await;
	assert!(matches!(transient, Err(Error::Unavailable(_))));
	let deferred = saved(&database, id).await;
	assert_eq!(deferred.state, "pending");
	assert_eq!(deferred.attempts, 1);
	assert!(deferred.result.is_none());
	assert!(
		ownership::claim(&store, TENANT, id)
			.await
			.unwrap()
			.is_none()
	);
	// A digest being collected clears by itself, unlike other conflicts.
	expire(&database, id).await;
	let (retried, deadline) = ownership::claim(&restarted, TENANT, id)
		.await
		.unwrap()
		.unwrap();
	let collecting = crate::apps::execution::repositories::blob_fencing::deleting_conflict("d1");
	let waiting = Claim::new(&retried, deadline)
		.settle_error(&restarted, collecting)
		.await;
	assert!(matches!(waiting, Err(Error::Conflict(_))), "{waiting:?}");
	assert_eq!(saved(&database, id).await.state, "pending");
	expire(&database, id).await;
	let failure = process(&restarted, TENANT, id).await.unwrap().unwrap();
	assert_eq!(failure["error_code"], "not_found");
	let terminal = saved(&database, id).await;
	assert_eq!(terminal.state, "failed");
	assert_eq!(
		serde_json::from_str::<Value>(&terminal.result.unwrap()).unwrap(),
		failure
	);
	assert_eq!(process(&store, TENANT, id).await.unwrap(), None);
}

async fn conductor(store: &Store) -> (Run, Uuid) {
	use crate::{authorization::Authorization, tenant_roots};
	use aidash_domain::{identity::execution::ExecutionGrant, tool::conductor};

	let scope = tenant_roots::tenant_scope(store, TENANT).await;
	let thread = store
		.create_thread(&scope, "alice", "Publication")
		.await
		.unwrap();
	let task = store
		.create_task(
			&scope,
			thread.id,
			&aidash_domain::NewTask {
				title: "Publish".into(),
				description: "Publish a page".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
				task_model: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let home = tenant_roots::thread_node(store, thread.id)
		.await
		.to_string();
	let run = tenant_roots::remote_run_in(
		store,
		TENANT,
		&task,
		&home,
		conductor::ID,
		conductor::VERSION,
	)
	.await;
	let credential = Authorization {
		pool: store.pool.clone(),
	}
	.issue_credential(TENANT, "alice", 3600, "fixture")
	.await
	.unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	crate::apps::identity::repositories::admission::persist_grant_in(
		tx.as_mut(),
		&ExecutionGrant {
			run_id: run.id,
			task_id: task.id,
			thread_id: thread.id,
			tenant: TENANT.into(),
			credential_id: credential.credential.id,
			root_subject: "alice".into(),
			subject_chain: vec!["alice".into()],
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	(run, thread.scratch_space_id)
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_exchange_notice_belongs_to_the_committed_failure(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let mut job = enqueue(&database).await;
	let (root, _) = conductor(&store).await;
	job.plan.exchange = Some(Exchange {
		root: root.task_id,
		thread: root.thread_id,
		attachments: vec![],
	});
	let mut tx = database.begin_fixture().await;
	db::update(
		tx.as_mut(),
		"drive_jobs",
		TENANT,
		job.id,
		[(
			"plan",
			Expr::value(serde_json::to_value(&job.plan).unwrap()).into(),
		)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (first, until) = ownership::claim(&store, TENANT, job.id)
		.await
		.unwrap()
		.unwrap();
	let stale = Claim::new(&first, until);
	expire(&database, job.id).await;
	let (current, deadline) = ownership::claim(&store, TENANT, job.id)
		.await
		.unwrap()
		.unwrap();
	let owner = Claim::new(&current, deadline);
	let scope = TenancyScope::tenant(TENANT).unwrap();
	assert_eq!(
		stale.settle_error(&store, Error::Forbidden).await.unwrap(),
		None
	);
	assert!(store.run_inputs(&scope, root.id).await.unwrap().is_empty());

	let mut busy = database.begin_fixture().await;
	RunInput::queue_receiver(busy.as_mut(), root.id)
		.await
		.unwrap();
	let blocked = tokio::time::timeout(
		Duration::from_secs(5),
		owner.settle_error(&store, Error::Forbidden),
	)
	.await
	.unwrap()
	.unwrap_err();
	assert!(blocked.has_database_code("55P03"), "{blocked:?}");
	busy.rollback().await.unwrap();
	assert_eq!(saved(&database, job.id).await.state, "pending");
	assert!(store.run_inputs(&scope, root.id).await.unwrap().is_empty());

	let failure = owner
		.settle_error(&store, Error::Forbidden)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(failure["error_code"], "forbidden");
	assert_eq!(
		owner
			.settle_error(&store, Error::Invalid("late".into()))
			.await
			.unwrap(),
		None
	);
	let notices = store.run_inputs(&scope, root.id).await.unwrap();
	assert_eq!(notices.len(), 1);
	assert_eq!(
		notices[0].idempotency_key,
		format!(
			"{}archive:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			job.id
		)
	);
	assert_eq!(saved(&database, job.id).await.state, "failed");
}

struct Publication {
	store: Store,
	run: Run,
	id: Uuid,
	digest: String,
	_directory: tempfile::TempDir,
}

impl Publication {
	async fn new(database: &DatabaseFixture) -> Self {
		use aidash_application::ports::{
			blob_store::BlobStore, capabilities::execution_pod::ExecutionPodSettings,
		};
		use aidash_integrations::blob_store::LocalBlobStore;
		use std::sync::Arc;

		let mut store = worker(database).await;
		let directory = tempfile::tempdir().unwrap();
		let blobs = Arc::new(LocalBlobStore::new(directory.path()).unwrap());
		store.capabilities = store.capabilities.clone().with_blob_store(blobs.clone());
		let mut job = enqueue(database).await;
		let (run, space) = conductor(&store).await;
		let settings = ExecutionPodSettings {
			fallback_images: vec![],
			command_slots: 8,
			scratch_space_id: space.to_string(),
			image: format!("host/image@sha256:{}", "a".repeat(64)),
			cpu: 1,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 2 << 30,
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: Some(TENANT.into()),
		};
		let scope = TenancyScope::tenant(TENANT).unwrap();
		crate::apps::execution::repositories::task_pods::ensure_base(&store, TENANT, space).await;
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let placement = crate::apps::execution::repositories::task_pods::place(
			&store,
			&mut tx,
			TENANT,
			space,
			run.task_id,
			&settings,
		)
		.await
		.unwrap()
		.unwrap();
		tx.commit().await.unwrap();
		let bytes = b"page".to_vec();
		let size = bytes.len() as u64;
		let digest = crate::apps::execution::repositories::capability_objects::digest(&bytes);
		blobs
			.put_if_absent(
				TENANT,
				digest.parse().unwrap(),
				size,
				Box::pin(std::io::Cursor::new(bytes)),
			)
			.await
			.unwrap();
		let mut tx = database.begin_fixture().await;
		db::insert(
			tx.as_mut(),
			"core_blobs",
			["tenant", "digest", "size", "storage_generation"],
			[
				TENANT.into(),
				digest.clone().into(),
				(size as i64).into(),
				1_i64.into(),
			],
		)
		.await
		.unwrap();
		job.plan.control_revision = run.control_revision;
		job.plan.fence = Some(placement.fence);
		job.plan.files.push(ManifestFile {
			path: "page.txt".into(),
			size,
			sha256: digest.clone(),
		});
		job.plan.changes.push(Change::Put {
			path: "page.txt".into(),
			size: size as i64,
			digest: digest.clone(),
			media_type: "text/plain".into(),
			index: false,
		});
		db::update(
			tx.as_mut(),
			"drive_jobs",
			TENANT,
			job.id,
			[
				("task_id", Expr::value(run.task_id).into()),
				("run_id", Expr::value(run.id).into()),
				(
					"plan",
					Expr::value(serde_json::to_value(&job.plan).unwrap()).into(),
				),
			],
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		Self {
			store,
			run,
			id: job.id,
			digest,
			_directory: directory,
		}
	}

	async fn staging(&self) -> Staging<'_> {
		let mut access = recheck(&self.store, &self.run).await.unwrap();
		let staging = Staging::admit(&self.store, &self.run, &mut access)
			.await
			.unwrap();
		access.finish(Ok(staging)).await.unwrap()
	}

	async fn adopt(&self, staging: &Staging<'_>, owner: &Claim<'_>) -> Result<()> {
		let (_slot, tx) = staging.begin().await?;
		staging.adopt(tx, owner, &[&self.digest]).await
	}

	async fn publish(&self, staging: &Staging<'_>, owner: &mut Claim<'_>) -> Result<Value> {
		let mut prepared = reconcile::prepare(staging, owner).await?;
		let mut access = recheck(&self.store, &self.run).await?;
		let result = publish_prepared(&mut access, &self.run, owner, &mut prepared).await;
		access.finish(result).await
	}

	async fn inspect(&self) -> (i64, Vec<String>) {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let drive = db::by_node(tx.as_mut(), TENANT, &self.run.node, false)
			.await
			.unwrap();
		let query = db::select("drive_job_blobs", TENANT)
			.and_where(db::col("job_id").eq(Expr::value(self.id)))
			.to_owned();
		let staged = db::rows::<Digest>(tx.as_mut(), &query)
			.await
			.unwrap()
			.into_iter()
			.map(|row| row.digest)
			.collect();
		tx.commit().await.unwrap();
		(drive.head, staged)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_takeover_fences_staging_and_late_success(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (first, until) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let mut old = Claim::new(&first, until);
	let staging = f.staging().await;
	// A collector owns this exact catalogue row. No references may appear.
	let mut gc = database.begin_fixture().await;
	let row = db::select("core_blobs", TENANT)
		.and_where(db::col("digest").eq(f.digest.as_str()))
		.to_owned();
	assert!(
		crate::database::lock_order::queries::query_optional_model::<Digest>(
			gc.as_mut(),
			crate::database::lock_order::LockResource::CoreBlobs,
			vec![crate::database::lock_order::LockKey::Text(format!(
				"{TENANT}:{}",
				f.digest
			))],
			crate::database::lock_order::LockMode::Update,
			None,
			row,
		)
		.await
		.unwrap()
		.is_some()
	);
	let blocked = tokio::time::timeout(Duration::from_secs(5), f.adopt(&staging, &old))
		.await
		.unwrap()
		.unwrap_err();
	assert!(blocked.has_database_code("55P03"), "{blocked:?}");
	gc.rollback().await.unwrap();
	assert_eq!(f.inspect().await, (0, vec![]));

	expire(&database, f.id).await;
	let (next, deadline) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let mut active = Claim::new(&next, deadline);
	assert!(matches!(
		f.adopt(&staging, &old).await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(f.inspect().await, (0, vec![]));
	f.adopt(&staging, &active).await.unwrap();
	// The same digest may also be returned by a merge.
	f.adopt(&staging, &active).await.unwrap();
	assert!(matches!(
		f.publish(&staging, &mut old).await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(
		old.settle_error(&f.store, Error::Forbidden).await.unwrap(),
		None
	);
	assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));
	assert_eq!(saved(&database, f.id).await.state, "pending");

	let receipt = f.publish(&staging, &mut active).await.unwrap();
	assert_eq!(receipt["status"], "published");
	assert_eq!(receipt["version"]["version"], 1);
	assert_eq!(f.inspect().await, (1, vec![]));
	assert_eq!(process(&f.store, TENANT, f.id).await.unwrap(), None);
	let mut access = recheck(&f.store, &f.run).await.unwrap();
	let result = status(&mut access, &f.run, f.id).await;
	assert_eq!(access.finish(result).await.unwrap(), receipt);
	assert_eq!(f.inspect().await, (1, vec![]));
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_rechecks_permission_after_upload_before_adoption(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, until) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let owner = Claim::new(&job, until);
	let staging = f.staging().await;
	let (_slot, tx) = staging.begin().await.unwrap();
	crate::tenant_roots::replace_policy(&f.store, TENANT, json!({
		"tenant":TENANT, "subjects":{"alice":{"kind":"user"}},
		"policies":[
			{"id":"allow","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
			{"id":"revoke-use","effect":"deny","subjects":{"ids":["alice"]},"actions":["node.use"],"resources":{"kinds":["node"]}}
		]
	})).await;
	let error = staging.adopt(tx, &owner, &[&f.digest]).await.unwrap_err();
	assert!(matches!(error, Error::Forbidden), "{error:?}");
	assert_eq!(f.inspect().await, (0, vec![]));
	let result = owner.settle_error(&f.store, error).await.unwrap().unwrap();
	assert_eq!(result["error_code"], "forbidden");
	assert_eq!(saved(&database, f.id).await.state, "failed");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_cancel_stops_renewal_and_restart_cleans_staged_refs(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, until) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let mut owner = Claim::new(&job, until);
	let staging = f.staging().await;
	f.adopt(&staging, &owner).await.unwrap();
	f.store
		.control(
			&TenancyScope::tenant(TENANT).unwrap(),
			f.run.id,
			aidash_domain::RunControlAction::Cancel,
		)
		.await
		.unwrap();
	let error = heartbeat(&f.store, &mut owner).await.unwrap_err();
	assert!(
		matches!(&error, Error::Conflict(message) if message.contains("Run authority changed")),
		"{error:?}"
	);
	assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));
	// Crash without settling. A fresh pass must honor cancellation before
	// contacting the Pod, then release only the logical staged references.
	expire(&database, f.id).await;
	tick(&f.store).await.unwrap();
	assert_eq!(f.inspect().await, (0, vec![]));
	let job = saved(&database, f.id).await;
	assert_eq!(job.state, "failed");
	let result: Value = serde_json::from_str(&job.result.unwrap()).unwrap();
	assert_eq!(result["error_code"], "conflict");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_control_change_fences_a_plan_without_dependencies(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, until) = ownership::claim(&f.store, TENANT, f.id)
		.await
		.unwrap()
		.unwrap();
	let mut owner = Claim::new(&job, until);
	let staging = f.staging().await;
	f.adopt(&staging, &owner).await.unwrap();
	f.store
		.control(
			&TenancyScope::tenant(TENANT).unwrap(),
			f.run.id,
			aidash_domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	let error = f.publish(&staging, &mut owner).await.unwrap_err();
	assert!(
		matches!(&error,Error::Conflict(message) if message.contains("Run authority changed")),
		"{error:?}"
	);
	let result = owner.settle_error(&f.store, error).await.unwrap().unwrap();
	assert_eq!(result["error_code"], "conflict");
	assert_eq!(f.inspect().await, (0, vec![]));
	assert_eq!(saved(&database, f.id).await.state, "failed");
}
