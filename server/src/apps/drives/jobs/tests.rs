//! Real queue rows and independent PostgreSQL transactions. A removed Run
//! makes an unintended attempt observable without contacting a Runner.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::database::test_root;
use reinhardt::query::{PostgresQueryBuilder, QueryStatementBuilder};
use std::time::Duration;

const TENANT: &str = "acme";

async fn with_outside<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(work)).await
}

async fn process_test(store: &Store, tenant: &str, id: Uuid) -> Result<Option<Value>> {
	with_outside(async |outside| process(outside, store, tenant, id).await).await
}

/// Hold a transaction on a task of its own while `work` runs. `work` opens the
/// root of this task, which refuses to start beside an open transaction.
async fn while_held<T>(
	store: &Store,
	lock: impl for<'t> FnOnce(
		&'t mut crate::database::native::Transaction,
	) -> futures_util::future::BoxFuture<'t, ()>
	+ Send
	+ 'static,
	work: impl Future<Output = T>,
) -> T {
	let pool = store.pool.clone();
	let (locked, ready) = tokio::sync::oneshot::channel();
	let (release, released) = tokio::sync::oneshot::channel::<()>();
	let holder = tokio::spawn(async move {
		let mut held = pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		lock(&mut held).await;
		locked.send(()).unwrap();
		let _ = released.await;
		held.rollback().await.unwrap();
	});
	ready.await.expect("the other task holds its lock");
	let result = tokio::time::timeout(Duration::from_secs(5), work)
		.await
		.unwrap();
	release.send(()).unwrap();
	holder.await.unwrap();
	result
}

/// Lock the one row that `query` selects.
fn row_lock(
	resource: LockResource,
	key: LockKey,
	query: reinhardt::query::SelectStatement,
) -> impl for<'t> FnOnce(
	&'t mut crate::database::native::Transaction,
) -> futures_util::future::BoxFuture<'t, ()>
+ Send
+ 'static {
	move |held| {
		Box::pin(async move {
			let row = lock_order::query_optional(
				held.as_mut(),
				resource,
				vec![key],
				LockMode::Update,
				None,
				query,
				None,
			);
			assert!(row.await.unwrap().is_some());
		})
	}
}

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
	assert_eq!(job.state.as_str(), "failed");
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

	let outcome = process_test(&store, &candidate.tenant, id).await;
	assert!(
		matches!(outcome, Ok(None)),
		"stale scan ran the job: {outcome:?}"
	);
	let job = saved(&database, id).await;
	assert_eq!(job.state.as_str(), "pending");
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

async fn expire_staging(database: &DatabaseFixture, staging_id: Uuid) {
	let past = chrono::Utc::now() - chrono::Duration::days(1);
	let mut tx = database.begin_fixture().await;
	db::update(
		tx.as_mut(),
		"drive_job_staging",
		TENANT,
		staging_id,
		[("lease_until", Expr::value(past).into())],
	)
	.await
	.unwrap();
	let (sql, values) = Query::update()
		.table("core_blob_uploads")
		.value("lease_until", past)
		.and_where(db::col("tenant").eq(TENANT))
		.and_where(db::col("id").eq(Expr::value(staging_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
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
	assert_eq!(saved(&database, busy).await.state.as_str(), "pending");
	assert_eq!(saved(&database, independent).await.state.as_str(), "failed");
	held.rollback().await.unwrap();

	let row = db::select("drive_jobs", TENANT)
		.and_where(db::col("id").eq(Expr::value(busy)))
		.to_owned();
	let attempt = while_held(
		&store,
		row_lock(LockResource::DriveJobs, LockKey::Uuid(busy), row),
		process_test(&store, TENANT, busy),
	)
	.await;
	assert_eq!(attempt.unwrap(), None);
	assert_eq!(saved(&database, busy).await.attempts, 0);
	tick(&store).await.unwrap();
	assert_eq!(saved(&database, busy).await.state.as_str(), "failed");
}

async fn heartbeat(store: &Store, owner: &mut Claim<'_>) -> Result<()> {
	// Trigger a heartbeat without sleeping or advancing the database clock.
	tokio::time::pause();
	tokio::time::advance(Duration::from_secs(31)).await;
	tokio::time::resume();
	with_outside(async |outside| {
		owner
			.during(outside, store, async {
				tokio::task::yield_now().await;
				Ok(())
			})
			.await
	})
	.await
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_renews_during_copy_and_yields_on_contention(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let before = Claim::new(&job, token, until);
	let mut active = Claim::new(&job, token, until);
	heartbeat(&f.store, &mut active).await.unwrap();
	assert_eq!(
		with_outside(async |outside| before
			.settle_error(
				outside,
				&f.store,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied)
			)
			.await)
		.await
		.unwrap(),
		None
	);
	assert!(
		with_outside(async |outside| ownership::claim(outside, &f.store, TENANT, f.id).await)
			.await
			.unwrap()
			.is_none()
	);
	let busy = with_outside(async |outside| {
		active
			.settle_error(outside, &f.store, Error::SweepBusy("Drive blob"))
			.await
	})
	.await;
	assert!(matches!(busy, Err(Error::SweepBusy(_))));
	let (next, _, _) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	assert_eq!(next.attempts, 0);
	assert!(next.result.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_restart_fences_late_failure_and_backoff(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let id = enqueue(&database).await.id;
	let (first, first_token, until) = with_outside(async |outside| {
		ownership::claim(outside, &store, TENANT, id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let old = Claim::new(&first, first_token, until);
	let restarted = worker(&database).await;
	assert!(
		with_outside(async |outside| ownership::claim(outside, &restarted, TENANT, id).await)
			.await
			.unwrap()
			.is_none()
	);
	// Abandon the first process after the committed claim. No unlock or
	// release callback is required to take over.
	expire(&database, id).await;
	assert_eq!(
		with_outside(async |outside| old
			.settle_error(
				outside,
				&store,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied)
			)
			.await)
		.await
		.unwrap(),
		None
	);
	let (next, next_token, deadline) = with_outside(async |outside| {
		ownership::claim(outside, &restarted, TENANT, id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	assert_ne!(next_token, first_token);
	assert_eq!(next.attempts, 0);
	assert!(deadline > until);
	for late in [
		Error::Internal("late copy error".into()),
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
	] {
		assert_eq!(
			with_outside(async |outside| old.settle_error(outside, &store, late).await)
				.await
				.unwrap(),
			None
		);
	}
	let current = Claim::new(&next, next_token, deadline);
	let transient = with_outside(async |outside| {
		current
			.settle_error(
				outside,
				&restarted,
				Error::Unavailable("storage offline".into()),
			)
			.await
	})
	.await;
	assert!(matches!(transient, Err(Error::Unavailable(_))));
	let deferred = saved(&database, id).await;
	assert_eq!(deferred.state.as_str(), "pending");
	assert_eq!(deferred.attempts, 1);
	assert!(deferred.result.is_none());
	assert!(
		with_outside(async |outside| ownership::claim(outside, &store, TENANT, id).await)
			.await
			.unwrap()
			.is_none()
	);
	// A digest being collected clears by itself, unlike other conflicts.
	expire(&database, id).await;
	let (retried, retried_token, deadline) =
		with_outside(async |outside| ownership::claim(outside, &restarted, TENANT, id).await)
			.await
			.unwrap()
			.unwrap();
	let collecting = crate::apps::execution::repositories::blob_fencing::deleting_conflict("d1");
	let waiting = with_outside(async |outside| {
		Claim::new(&retried, retried_token, deadline)
			.settle_error(outside, &restarted, collecting)
			.await
	})
	.await;
	assert!(matches!(waiting, Err(Error::Conflict(_))), "{waiting:?}");
	assert_eq!(saved(&database, id).await.state.as_str(), "pending");
	expire(&database, id).await;
	let failure = process_test(&restarted, TENANT, id).await.unwrap().unwrap();
	assert_eq!(failure["error_code"], "not_found");
	let terminal = saved(&database, id).await;
	assert_eq!(terminal.state.as_str(), "failed");
	assert_eq!(
		serde_json::from_str::<Value>(&terminal.result.unwrap()).unwrap(),
		failure
	);
	assert_eq!(process_test(&store, TENANT, id).await.unwrap(), None);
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
	let credential = test_root(async |outside| {
		Authorization {
			pool: store.pool.clone(),
		}
		.issue_credential(outside, TENANT, "alice", 3600, "fixture")
		.await
	})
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
	let (first, first_token, until) = with_outside(async |outside| {
		ownership::claim(outside, &store, TENANT, job.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let stale = Claim::new(&first, first_token, until);
	expire(&database, job.id).await;
	let (current, current_token, deadline) = with_outside(async |outside| {
		ownership::claim(outside, &store, TENANT, job.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let owner = Claim::new(&current, current_token, deadline);
	let scope = TenancyScope::tenant(TENANT).unwrap();
	assert_eq!(
		with_outside(async |outside| stale
			.settle_error(
				outside,
				&store,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied)
			)
			.await)
		.await
		.unwrap(),
		None
	);
	assert!(
		test_root(async |outside| store.run_inputs(outside, &scope, root.id).await)
			.await
			.unwrap()
			.is_empty()
	);

	let receiver = root.id;
	let blocked = while_held(
		&store,
		move |busy| {
			Box::pin(async move {
				RunInput::queue_receiver(busy.as_mut(), receiver)
					.await
					.unwrap();
			})
		},
		with_outside(async |outside| {
			owner
				.settle_error(
					outside,
					&store,
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
				)
				.await
		}),
	)
	.await
	.unwrap_err();
	assert!(blocked.has_database_code("55P03"), "{blocked:?}");
	assert_eq!(saved(&database, job.id).await.state.as_str(), "pending");
	assert!(
		test_root(async |outside| store.run_inputs(outside, &scope, root.id).await)
			.await
			.unwrap()
			.is_empty()
	);

	let failure = with_outside(async |outside| {
		owner
			.settle_error(
				outside,
				&store,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
			)
			.await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(failure["error_code"], "forbidden");
	assert_eq!(
		with_outside(async |outside| {
			owner
				.settle_error(outside, &store, Error::Invalid("late".into()))
				.await
		})
		.await
		.unwrap(),
		None
	);
	let notices = test_root(async |outside| store.run_inputs(outside, &scope, root.id).await)
		.await
		.unwrap();
	assert_eq!(notices.len(), 1);
	assert_eq!(
		notices[0].idempotency_key,
		format!(
			"{}archive:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			job.id
		)
	);
	assert_eq!(saved(&database, job.id).await.state.as_str(), "failed");
}

struct Publication {
	store: Store,
	run: Run,
	id: Uuid,
	digest: String,
	blobs: std::sync::Arc<aidash_integrations::blob_store::LocalBlobStore>,
	_directory: tempfile::TempDir,
}

impl Publication {
	async fn new(database: &DatabaseFixture) -> Self {
		use crate::capabilities::Runtime;
		use aidash_application::ports::{
			blob_store::BlobStore, capabilities::execution_pod::ExecutionPodSettings,
		};
		use aidash_integrations::blob_store::LocalBlobStore;
		use std::sync::Arc;

		let mut store = worker(database).await;
		let directory = tempfile::tempdir().unwrap();
		let blobs = Arc::new(LocalBlobStore::new(directory.path()).unwrap());
		let mut profile = (*store.capabilities.0).clone();
		profile.storage = directory.path().to_owned();
		store.capabilities = Runtime::new(profile)
			.unwrap()
			.with_blob_store(blobs.clone());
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
		test_root(async |outside| {
			crate::apps::execution::repositories::task_pods::ensure_base(
				outside, &store, TENANT, space,
			)
			.await
		})
		.await;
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
			blobs,
			_directory: directory,
		}
	}

	async fn staging(&self) -> Staging<'_> {
		let metadata = self.run.metadata();
		let admitted = with_outside(async |outside| {
			crate::apps::identity::services::execution::with_run_access(
				outside,
				&self.store,
				&metadata,
				false,
				async |access| Staging::capture(&self.run, access).await,
			)
			.await
		})
		.await
		.unwrap()
		.unwrap();
		Staging::from_admitted(&self.store, &self.run, admitted)
	}

	async fn adopt(&self, staging: &Staging<'_>, owner: &Claim<'_>) -> Result<()> {
		with_outside(async |outside| staging.adopt(outside, owner, &[&self.digest], &[]).await)
			.await
	}

	async fn publish(&self, staging: &Staging<'_>, owner: &mut Claim<'_>) -> Result<Value> {
		self.publish_with(staging, owner, vec![]).await
	}

	/// Publish as if the merge of `proposal` had changed its content.
	async fn publish_merged(
		&self,
		staging: &Staging<'_>,
		owner: &mut Claim<'_>,
		proposal: dependencies::Evidence,
	) -> Result<Value> {
		self.publish_with(staging, owner, vec![proposal]).await
	}

	async fn publish_with(
		&self,
		staging: &Staging<'_>,
		owner: &mut Claim<'_>,
		changed_proposals: Vec<dependencies::Evidence>,
	) -> Result<Value> {
		let metadata = self.run.metadata();
		with_outside(async |outside| {
			let mut prepared = reconcile::prepare(outside, staging, owner).await?;
			prepared.changed_proposals = changed_proposals;
			crate::apps::identity::services::execution::with_run_access(
				outside,
				&self.store,
				&metadata,
				false,
				async |access| {
					publish_prepared(access, &self.store, &self.run, owner, &mut prepared).await
				},
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
		})
		.await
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

	async fn staging_rows(&self) -> Vec<staging::StagingRow> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let query = db::select("drive_job_staging", TENANT)
			.and_where(db::col("job_id").eq(Expr::value(self.id)))
			.order_by("id", Order::Asc)
			.to_owned();
		let rows = db::rows::<staging::StagingRow>(tx.as_mut(), &query)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		rows
	}

	/// Run both sweeps once: the Drive rows, then the transfers they leave.
	/// Return how many Drive rows went.
	async fn sweep_staging(&self) -> usize {
		let reaped = with_outside(async |outside| {
			reconcile::reap_expired_staging(outside, &self.store)
				.await
				.unwrap()
		})
		.await;
		test_root(async |outside| {
			self.store
				.capabilities
				.reap_transfers(outside, &self.store.pool, None, Duration::from_secs(30))
				.await
		})
		.await
		.unwrap();
		reaped
	}

	/// Leave the bytes of a put whose worker crashed before it was recorded,
	/// at the storage generation its reservation names.
	async fn interrupted_put(&self, reservation: Uuid, bytes: &[u8]) {
		use aidash_application::ports::blob_store::{FencedBlobs as _, StorageGeneration};

		let rows = self.upload_rows(reservation).await;
		let generation = rows[0]["storage_generation"].as_i64().unwrap();
		let generation = StorageGeneration::from_column(generation).unwrap();
		let digest = crate::apps::execution::repositories::capability_objects::digest(bytes);
		with_outside(async |outside| {
			self.blobs
				.put_generation(
					outside,
					TENANT,
					digest.parse().unwrap(),
					bytes.len() as u64,
					generation,
					Box::pin(std::io::Cursor::new(bytes.to_vec())),
				)
				.await
		})
		.await
		.unwrap();
	}

	/// Collect the digest as the blob sweep does. `false` when it is kept.
	async fn collect(&self, digest: &str) -> bool {
		use crate::apps::execution::repositories::blob_fencing::deletion::{
			Collection, finish_isolated, mark_unreferenced,
		};

		let mut sweep = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let found = mark_unreferenced(&mut sweep, TENANT, digest).await.unwrap();
		sweep.commit().await.unwrap();
		match found {
			Collection::Marked(marked) => {
				finish_isolated(&self.store.pool, self.blobs.clone(), marked)
					.await
					.unwrap()
			}
			Collection::Retained => false,
			Collection::Busy => panic!("nothing else holds the digest"),
		}
	}

	async fn set_job_state(&self, state: &str) {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		db::update(
			tx.as_mut(),
			"drive_jobs",
			TENANT,
			self.id,
			[("state", Expr::value(state).into())],
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn upload_rows(&self, id: Uuid) -> Vec<Value> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let query = db::select("core_blob_uploads", TENANT)
			.and_where(db::col("id").eq(Expr::value(id)))
			.to_owned();
		let rows = db::rows::<Value>(tx.as_mut(), &query).await.unwrap();
		tx.commit().await.unwrap();
		rows
	}
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_takeover_fences_staging_and_late_success(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let metadata = f.run.metadata();
	let poll = async || {
		with_outside(async |outside| {
			crate::apps::identity::services::execution::with_run_access(
				outside,
				&f.store,
				&metadata,
				false,
				async |access| status(access, &f.run, f.id).await,
			)
			.await
		})
		.await
		.unwrap()
		.unwrap()
	};
	let (first, first_token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut old = Claim::new(&first, first_token, until);
	let staging = f.staging().await;
	// A collector owns this exact catalogue row. No references may appear.
	let row = db::select("core_blobs", TENANT)
		.and_where(db::col("digest").eq(f.digest.as_str()))
		.to_owned();
	let blocked = while_held(
		&f.store,
		row_lock(
			LockResource::CoreBlobs,
			LockKey::Text(format!("{TENANT}:{}", f.digest)),
			row,
		),
		f.adopt(&staging, &old),
	)
	.await
	.unwrap_err();
	assert!(blocked.has_database_code("55P03"), "{blocked:?}");
	assert_eq!(f.inspect().await, (0, vec![]));
	assert_eq!(
		poll().await,
		json!({"status":"pending","job_id":f.id,"copied":0,"total":1})
	);

	expire(&database, f.id).await;
	let (next, next_token, deadline) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut active = Claim::new(&next, next_token, deadline);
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
		with_outside(async |outside| old
			.settle_error(
				outside,
				&f.store,
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied)
			)
			.await)
		.await
		.unwrap(),
		None
	);
	assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));
	assert_eq!(saved(&database, f.id).await.state.as_str(), "pending");
	assert_eq!(
		poll().await,
		json!({"status":"pending","job_id":f.id,"copied":1,"total":1})
	);

	let receipt = f.publish(&staging, &mut active).await.unwrap();
	assert_eq!(receipt["status"], "published");
	assert_eq!(receipt["version"]["version"], 1);
	assert_eq!(f.inspect().await, (1, vec![]));
	assert_eq!(process_test(&f.store, TENANT, f.id).await.unwrap(), None);
	assert_eq!(poll().await, receipt);
	assert_eq!(f.inspect().await, (1, vec![]));
}

/// A merged proposal makes the publication lock the Task and the Run as well as
/// the Subnode, and recording the outputs reads the attempt of the Run after the
/// Drive. The lock order tracker panics if one of them comes too late.
#[rstest::rstest]
#[tokio::test]
async fn drive_job_publishes_a_merged_proposal_from_a_subnode(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let mut tx = database.begin_fixture().await;
	db::insert(
		tx.as_mut(),
		"subnodes",
		[
			"id",
			"tenant",
			"node",
			"creator_run_id",
			"creator_task_id",
			"creator_agent_id",
			"creator_agent_version",
			"allowance",
			"thread_id",
			"state",
			"created_at",
			"creation_key",
			"creation_fingerprint",
		],
		[
			Uuid::new_v4().into(),
			TENANT.into(),
			f.store
				.deployment
				.node(f.run.node.clone())
				.to_string()
				.into(),
			f.run.id.into(),
			f.run.task_id.into(),
			f.run.agent_id.clone().into(),
			f.run.agent_version.clone().into(),
			json!({}).into(),
			f.run.thread_id.into(),
			"active".into(),
			chrono::Utc::now().into(),
			"publication".into(),
			"publication".into(),
		],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	f.adopt(&staging, &owner).await.unwrap();
	let merged = dependencies::Evidence {
		drive_id: job.drive_id,
		path: "page.txt".into(),
		kind: dependencies::Reason::GoalEvidenceRequired,
		expected_version: None,
		current_version: 0,
		expected_digest: None,
		current_digest: None,
		proposed_digest: Some(f.digest.clone()),
		mergeable: true,
	};

	// A worker that holds the Run delays the publication, and nothing is published.
	let run = db::select("task_executions", TENANT)
		.and_where(db::col("id").eq(Expr::value(f.run.id)))
		.to_owned();
	let busy = while_held(
		&f.store,
		row_lock(LockResource::TaskExecutions, LockKey::Uuid(f.run.id), run),
		f.publish_merged(&staging, &mut owner, merged.clone()),
	)
	.await
	.unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	assert_eq!(f.inspect().await.0, 0);

	let receipt = f
		.publish_merged(&staging, &mut owner, merged)
		.await
		.unwrap();
	assert_eq!(receipt["status"], "published");
	assert_eq!(f.inspect().await, (1, vec![]));
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_rechecks_permission_after_upload_before_adoption(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	crate::tenant_roots::replace_policy(&f.store, TENANT, json!({
		"tenant":TENANT, "subjects":{"alice":{"kind":"user"}},
		"policies":[
			{"id":"allow","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
			{"id":"revoke-use","effect":"deny","subjects":{"ids":["alice"]},"actions":["node.use"],"resources":{"kinds":["node"]}}
		]
	})).await;
	let error = f.adopt(&staging, &owner).await.unwrap_err();
	assert!(error.is_forbidden(), "{error:?}");
	assert_eq!(f.inspect().await, (0, vec![]));
	let result = with_outside(async |outside| owner.settle_error(outside, &f.store, error).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(result["error_code"], "forbidden");
	assert_eq!(saved(&database, f.id).await.state.as_str(), "failed");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_cancel_stops_renewal_and_restart_cleans_staged_refs(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut owner = Claim::new(&job, token, until);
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
	assert_eq!(job.state.as_str(), "failed");
	let result: Value = serde_json::from_str(&job.result.unwrap()).unwrap();
	assert_eq!(result["error_code"], "conflict");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_control_change_fences_a_plan_without_dependencies(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut owner = Claim::new(&job, token, until);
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
	let result = with_outside(async |outside| owner.settle_error(outside, &f.store, error).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(result["error_code"], "conflict");
	assert_eq!(f.inspect().await, (0, vec![]));
	assert_eq!(saved(&database, f.id).await.state.as_str(), "failed");
	// The durable job already records this failure, so the Run must not count it again.
	assert_eq!(result["job_id"], json!(f.id));
	let receipt: aidash_domain::tool::receipts::PublishReceipt =
		serde_json::from_value(result).unwrap();
	assert!(receipt.immediate_failure().is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_reconcile_recovers_uploaded_and_reclaims_interrupted_staging(
	database: DatabaseFuture,
) {
	use aidash_application::ports::blob_store::BlobStore;

	let database = database.await;
	let f = Publication::new(&database).await;
	let interrupted_bytes = b"interrupted upload bytes".to_vec();
	let interrupted_size = interrupted_bytes.len() as u64;
	let interrupted_digest =
		crate::apps::execution::repositories::capability_objects::digest(&interrupted_bytes);
	let mut tx = database.begin_fixture().await;
	let mut job = load(tx.as_mut(), TENANT, f.id).await.unwrap().unwrap();
	job.plan.files.push(ManifestFile {
		path: "interrupted.txt".into(),
		size: interrupted_size,
		sha256: interrupted_digest.clone(),
	});
	db::update(
		tx.as_mut(),
		"drive_jobs",
		TENANT,
		f.id,
		[(
			"plan",
			Expr::value(serde_json::to_value(&job.plan).unwrap()).into(),
		)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let (first, first_token, first_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let first_owner = Claim::new(&first, first_token, first_until);
	let staging = f.staging().await;
	let reserved = with_outside(async |outside| {
		staging
			.reserve(
				outside,
				&first_owner,
				&[
					(f.digest.as_str(), 4),
					(interrupted_digest.as_str(), interrupted_size),
				],
				true,
			)
			.await
			.unwrap()
	})
	.await;
	let uploaded_res = reserved[0].clone();
	let interrupted_res = reserved[1].clone();
	let first_key = first_owner.lease_key();
	with_outside(async |outside| {
		upload_bytes_reserved(
			outside,
			&f.store,
			&first_key,
			&uploaded_res,
			b"page".to_vec(),
		)
		.await
		.unwrap()
	})
	.await;
	// Simulate bytes reaching the blob store before a crash left the staging row 'reserved'.
	f.interrupted_put(interrupted_res.id, &interrupted_bytes)
		.await;

	expire(&database, f.id).await;
	expire_staging(&database, uploaded_res.id).await;
	expire_staging(&database, interrupted_res.id).await;

	let (second, second_token, second_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let second_owner = Claim::new(&second, second_token, second_until);
	with_outside(async |outside| {
		reconcile::recover_staging(outside, &staging, &second_owner)
			.await
			.unwrap()
	})
	.await;

	// Recovery leaves the interrupted row expired; the next reservation of the
	// same content replaces it under a new id.
	let replacement = with_outside(async |outside| {
		staging
			.reserve(
				outside,
				&second_owner,
				&[(interrupted_digest.as_str(), interrupted_size)],
				true,
			)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	assert_ne!(replacement.id, interrupted_res.id);
	f.interrupted_put(replacement.id, &interrupted_bytes).await;
	assert_eq!(f.sweep_staging().await, 0);
	assert!(f.upload_rows(interrupted_res.id).await.is_empty());
	assert_eq!(f.upload_rows(replacement.id).await.len(), 1);
	assert!(
		f.blobs
			.exists(TENANT, interrupted_digest.parse().unwrap())
			.await
			.unwrap(),
		"the sweep of the old reservation must keep the bytes of the new one"
	);
	expire_staging(&database, replacement.id).await;
	assert_eq!(f.sweep_staging().await, 1);
	assert!(f.upload_rows(replacement.id).await.is_empty());
	assert!(
		!f.blobs
			.exists(TENANT, interrupted_digest.parse().unwrap())
			.await
			.unwrap()
	);

	let rows = f.staging_rows().await;
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0].id, uploaded_res.id);
	assert_eq!(rows[0].owner_token, second_token);
	assert_eq!(rows[0].state.as_str(), "uploaded");

	let recovered = staging::Reservation {
		id: rows[0].id,
		tenant: rows[0].tenant.clone(),
		job_id: rows[0].job_id,
		owner_token: rows[0].owner_token,
		digest: rows[0].digest.clone(),
		size: rows[0].size,
		grandfather_existing: true,
	};
	with_outside(async |outside| {
		staging
			.adopt(outside, &second_owner, &[f.digest.as_str()], &[recovered])
			.await
			.unwrap()
	})
	.await;
	assert!(f.staging_rows().await.is_empty());
	assert!(f.upload_rows(uploaded_res.id).await.is_empty());
	assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));

	// Also verify the periodic reaper reclaims an expired orphan reservation.
	let orphan_bytes = b"orphan reservation".to_vec();
	let orphan_digest =
		crate::apps::execution::repositories::capability_objects::digest(&orphan_bytes);
	let orphan_res = with_outside(async |outside| {
		staging
			.reserve(
				outside,
				&second_owner,
				&[(orphan_digest.as_str(), orphan_bytes.len() as u64)],
				true,
			)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	f.interrupted_put(orphan_res.id, &orphan_bytes).await;
	expire_staging(&database, orphan_res.id).await;
	assert_eq!(f.sweep_staging().await, 1);
	assert!(f.upload_rows(orphan_res.id).await.is_empty());
	assert!(
		!f.blobs
			.exists(TENANT, orphan_digest.parse().unwrap())
			.await
			.unwrap()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_active_staging_reservation_protects_blob_from_gc(database: DatabaseFuture) {
	use aidash_application::ports::blob_store::BlobStore;

	let database = database.await;
	let f = Publication::new(&database).await;
	let bytes = b"actively reserved blob".to_vec();
	let size = bytes.len() as u64;
	let digest = crate::apps::execution::repositories::capability_objects::digest(&bytes);
	let (first, first_token, first_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let first_owner = Claim::new(&first, first_token, first_until);
	let staging = f.staging().await;
	// A collector that checked the owners first must finish its delete before
	// anything is reserved, or the put would trust bytes about to go.
	let locked = digest.clone();
	let refused = while_held(
		&f.store,
		move |gc| {
			Box::pin(async move {
				crate::apps::execution::repositories::blob_fencing::lock_digest(
					gc, TENANT, &locked,
				)
				.await
				.unwrap();
			})
		},
		with_outside(async |outside| {
			staging
				.reserve(outside, &first_owner, &[(digest.as_str(), size)], true)
				.await
		}),
	)
	.await;
	assert!(matches!(refused, Err(Error::SweepBusy("Drive blob"))));
	assert!(f.staging_rows().await.is_empty());
	let res = with_outside(async |outside| {
		staging
			.reserve(outside, &first_owner, &[(digest.as_str(), size)], true)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	let key = first_owner.lease_key();
	with_outside(async |outside| {
		upload_bytes_reserved(outside, &f.store, &key, &res, bytes)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(f.inspect().await, (0, vec![]));
	assert_eq!(f.staging_rows().await.len(), 1);
	assert_eq!(f.upload_rows(res.id).await.len(), 1);

	assert!(!f.collect(&digest).await, "a live reservation keeps it");

	let intents = f._directory.path().join(".intents");
	tokio::fs::create_dir_all(&intents).await.unwrap();
	tokio::fs::write(
		intents.join(res.id.to_string()),
		json!({"id": res.id, "tenant": TENANT, "digest": digest}).to_string(),
	)
	.await
	.unwrap();
	let mut cursor = None;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.capabilities
				.reconcile_orphan_batch(outside, &f.store.pool, &mut cursor)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(f.upload_rows(res.id).await.len(), 1);
	assert!(
		f.blobs
			.exists(TENANT, digest.parse().unwrap())
			.await
			.unwrap()
	);

	// Even after the job row expires, a still-live staging lease blocks takeover
	// and expiration sweeps until the reservation itself expires.
	expire(&database, f.id).await;
	let (second, second_token, second_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let second_owner = Claim::new(&second, second_token, second_until);
	let busy = with_outside(async |outside| {
		reconcile::recover_staging(outside, &staging, &second_owner).await
	})
	.await;
	assert!(matches!(busy, Err(Error::SweepBusy("Drive staging"))));
	assert_eq!(f.sweep_staging().await, 0);

	// The next claim of a pending job reuses its upload, so the sweep that runs
	// before the claim must leave it.
	expire_staging(&database, res.id).await;
	assert_eq!(f.sweep_staging().await, 0);
	assert_eq!(f.staging_rows().await.len(), 1);
	f.set_job_state("failed").await;
	assert_eq!(f.sweep_staging().await, 1);
	assert!(f.staging_rows().await.is_empty());
	assert!(f.upload_rows(res.id).await.is_empty());
	assert!(f.collect(&digest).await);
	assert!(
		!f.blobs
			.exists(TENANT, digest.parse().unwrap())
			.await
			.unwrap()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_fences_staging_and_finalization_on_claim_loss(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (first, first_token, first_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut old_owner = Claim::new(&first, first_token, first_until);
	let staging = f.staging().await;
	let old_res = with_outside(async |outside| {
		staging
			.reserve(outside, &old_owner, &[(f.digest.as_str(), 4)], true)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	let old_key = old_owner.lease_key();
	// Its bytes reach the store while the claim is live; only recording them
	// comes too late.
	let target = with_outside(async |outside| {
		Staging::verify_live_before_put(outside, &f.store, &old_key, &old_res).await
	})
	.await
	.unwrap();
	let staged = with_outside(async |outside| {
		f.store
			.capabilities
			.store_drive_staging_blob(
				outside,
				&f.store.pool,
				TENANT,
				old_res.id,
				&f.digest,
				4,
				target,
				Box::pin(std::io::Cursor::new(b"page".to_vec())),
			)
			.await
	})
	.await
	.unwrap();

	expire(&database, f.id).await;
	expire_staging(&database, old_res.id).await;
	let (second, second_token, second_until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut new_owner = Claim::new(&second, second_token, second_until);
	with_outside(async |outside| {
		reconcile::recover_staging(outside, &staging, &new_owner)
			.await
			.unwrap()
	})
	.await;
	let new_res = with_outside(async |outside| {
		staging
			.reserve(outside, &new_owner, &[(f.digest.as_str(), 4)], true)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	assert_ne!(new_res.owner_token, old_res.owner_token);

	assert!(matches!(
		with_outside(async |outside| {
			Staging::verify_live_before_put(outside, &f.store, &old_key, &old_res).await
		})
		.await,
		Err(Error::Unavailable(_))
	));
	assert!(matches!(
		with_outside(async |outside| {
			Staging::mark_uploaded(outside, &f.store, &old_key, &old_res, staged).await
		})
		.await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(f.staging_rows().await[0].state.as_str(), "reserved");
	assert_eq!(f.staging_rows().await[0].owner_token, second_token);
	assert!(matches!(
		with_outside(async |outside| {
			staging
				.adopt(
					outside,
					&old_owner,
					&[f.digest.as_str()],
					std::slice::from_ref(&old_res),
				)
				.await
		})
		.await,
		Err(Error::Unavailable(_))
	));
	assert!(matches!(
		f.publish(&staging, &mut old_owner).await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(
		with_outside(async |outside| {
			old_owner
				.settle_error(
					outside,
					&f.store,
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
				)
				.await
		})
		.await
		.unwrap(),
		None
	);
	assert_eq!(f.inspect().await, (0, vec![]));
	assert_eq!(saved(&database, f.id).await.state.as_str(), "pending");

	let new_key = new_owner.lease_key();
	with_outside(async |outside| {
		upload_bytes_reserved(outside, &f.store, &new_key, &new_res, b"page".to_vec())
			.await
			.unwrap()
	})
	.await;
	with_outside(async |outside| {
		staging
			.adopt(
				outside,
				&new_owner,
				&[f.digest.as_str()],
				std::slice::from_ref(&new_res),
			)
			.await
			.unwrap()
	})
	.await;
	let receipt = f.publish(&staging, &mut new_owner).await.unwrap();
	assert_eq!(receipt["status"], "published");
	assert_eq!(receipt["version"]["version"], 1);
	assert!(f.staging_rows().await.is_empty());
	assert!(f.upload_rows(new_res.id).await.is_empty());
	assert_eq!(f.inspect().await, (1, vec![]));
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_upload_runs_without_an_open_db_transaction(database: DatabaseFuture) {
	use crate::capabilities::Runtime;
	use aidash_application::ports::blob_store::{
		BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
	};
	use aidash_domain::capabilities::Digest as BlobDigest;
	use aidash_integrations::blob_store::LocalBlobStore;
	use std::{
		ops::Range,
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
	};

	struct CheckingBlobStore {
		inner: Arc<LocalBlobStore>,
		pool: crate::database::native::Pool,
		observed: Arc<AtomicBool>,
	}

	impl CheckingBlobStore {
		/// The upload I/O leaves the only connection of the pool free.
		async fn check_connection(&self, tenant: &str) -> aidash_application::Result<()> {
			crate::database::provider_io::require_no_transaction("drive staging put");
			assert_eq!(crate::database::provider_io::open(), 0);
			let scope = TenancyScope::tenant(tenant)?;
			let probe = Query::select()
				.expr(Expr::value(1_i32))
				.to_string(PostgresQueryBuilder);
			let row: i32 = tokio::time::timeout(
				Duration::from_secs(5),
				crate::database::native::query_scalar(&probe)
					.scalar_one(self.pool.in_scope(&scope)),
			)
			.await
			.expect("upload I/O held the single database connection open")
			.map_err(|error| aidash_application::Error::Internal(error.to_string()))?;
			assert_eq!(row, 1);
			self.observed.store(true, Ordering::SeqCst);
			Ok(())
		}
	}

	#[async_trait::async_trait]
	impl BlobStore for CheckingBlobStore {
		async fn put_if_absent(
			&self,
			tenant: &str,
			digest: BlobDigest,
			size: u64,
			input: BlobReader,
		) -> aidash_application::Result<PutResult> {
			self.inner.put_if_absent(tenant, digest, size, input).await
		}

		async fn get(
			&self,
			tenant: &str,
			digest: BlobDigest,
			range: Option<Range<u64>>,
		) -> aidash_application::Result<Option<BlobReader>> {
			self.inner.get(tenant, digest, range).await
		}

		async fn exists(
			&self,
			tenant: &str,
			digest: BlobDigest,
		) -> aidash_application::Result<bool> {
			self.inner.exists(tenant, digest).await
		}

		async fn delete(&self, tenant: &str, digest: BlobDigest) -> aidash_application::Result<()> {
			self.inner.delete(tenant, digest).await
		}

		async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
			self.inner.delete_tenant(tenant).await
		}

		async fn put_if_absent_at(
			&self,
			io: OutsideIo<'_>,
			tenant: &str,
			digest: BlobDigest,
			size: u64,
			generation: StorageGeneration,
			input: BlobReader,
		) -> aidash_application::Result<PutResult> {
			self.check_connection(tenant).await?;
			self.inner
				.put_if_absent_at(io, tenant, digest, size, generation, input)
				.await
		}

		async fn get_at(
			&self,
			io: OutsideIo<'_>,
			tenant: &str,
			digest: BlobDigest,
			generation: StorageGeneration,
			range: Option<Range<u64>>,
		) -> aidash_application::Result<Option<BlobReader>> {
			self.inner
				.get_at(io, tenant, digest, generation, range)
				.await
		}

		async fn exists_at(
			&self,
			io: OutsideIo<'_>,
			tenant: &str,
			digest: BlobDigest,
			generation: StorageGeneration,
		) -> aidash_application::Result<bool> {
			self.inner.exists_at(io, tenant, digest, generation).await
		}

		async fn delete_at(
			&self,
			io: OutsideIo<'_>,
			tenant: &str,
			digest: BlobDigest,
			generation: StorageGeneration,
		) -> aidash_application::Result<()> {
			self.inner.delete_at(io, tenant, digest, generation).await
		}

		async fn stage_stream_at(
			&self,
			io: OutsideIo<'_>,
			tenant: &str,
			input: BlobReader,
		) -> aidash_application::Result<StagedBlob> {
			self.inner.stage_stream_at(io, tenant, input).await
		}

		async fn publish_staged_at(
			&self,
			io: OutsideIo<'_>,
			staged: StagedBlob,
			generation: StorageGeneration,
		) -> aidash_application::Result<PutResult> {
			self.inner.publish_staged_at(io, staged, generation).await
		}

		async fn abort_staged_at(
			&self,
			io: OutsideIo<'_>,
			staged: StagedBlob,
		) -> aidash_application::Result<()> {
			self.inner.abort_staged_at(io, staged).await
		}
	}

	let database = database.await;
	let mut f = Publication::new(&database).await;
	let single_pool: crate::database::native::Pool =
		crate::database::runtime::connect(&database.url, 1)
			.await
			.unwrap()
			.into_postgres()
			.unwrap()
			.into();
	let observed = Arc::new(AtomicBool::new(false));
	let checking = Arc::new(CheckingBlobStore {
		inner: f.blobs.clone(),
		pool: single_pool.clone(),
		observed: Arc::clone(&observed),
	});
	f.store.pool = single_pool;
	let mut profile = (*f.store.capabilities.0).clone();
	profile.storage = f._directory.path().to_owned();
	f.store.capabilities = Runtime::new(profile).unwrap().with_blob_store(checking);

	let bytes = b"fresh blob outside tx".to_vec();
	let size = bytes.len() as u64;
	let digest = crate::apps::execution::repositories::capability_objects::digest(&bytes);
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	let res = with_outside(async |outside| {
		staging
			.reserve(outside, &owner, &[(digest.as_str(), size)], true)
			.await
			.unwrap()
			.pop()
			.unwrap()
	})
	.await;
	let key = owner.lease_key();
	with_outside(async |outside| {
		upload_bytes_reserved(outside, &f.store, &key, &res, bytes)
			.await
			.unwrap()
	})
	.await;
	assert!(observed.load(Ordering::SeqCst));
	with_outside(async |outside| {
		staging
			.adopt(
				outside,
				&owner,
				&[digest.as_str()],
				std::slice::from_ref(&res),
			)
			.await
			.unwrap()
	})
	.await;
	let receipt = f.publish(&staging, &mut owner).await.unwrap();
	assert_eq!(receipt["status"], "published");
	assert_eq!(f.inspect().await, (1, vec![]));
	assert!(f.staging_rows().await.is_empty());
	assert!(f.upload_rows(res.id).await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_transfers_of_one_claim_take_turns_and_survive_a_retry(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	let files: Vec<_> = (0..STAGE_CONCURRENCY)
		.map(|file| {
			let bytes = format!("file {file}").into_bytes();
			let digest = crate::apps::execution::repositories::capability_objects::digest(&bytes);
			(digest, bytes)
		})
		.collect();
	let wanted: Vec<_> = files
		.iter()
		.map(|(digest, bytes)| (digest.as_str(), bytes.len() as u64))
		.collect();
	let reserved =
		with_outside(async |outside| staging.reserve(outside, &owner, &wanted, true).await)
			.await
			.unwrap();
	let uploads = reserved
		.into_iter()
		.zip(files.clone())
		.map(|(reservation, file)| {
			let (store, key) = (f.store.clone(), owner.lease_key());
			crate::database::provider_io::try_isolated_root(move |outside| {
				Box::pin(async move {
					upload_bytes_reserved(outside, &store, &key, &reservation, file.1).await
				})
			})
		});
	for upload in futures_util::future::join_all(uploads).await {
		upload.unwrap().unwrap();
	}
	assert!(
		f.staging_rows()
			.await
			.iter()
			.all(|row| row.state.as_str() == "uploaded")
	);

	// Settling only expires the uploads, so the next claim never waits for them.
	let busy = with_outside(async |outside| {
		owner
			.settle_error(outside, &f.store, Error::SweepBusy("Drive blob"))
			.await
	})
	.await;
	assert!(matches!(busy, Err(Error::SweepBusy(_))));
	assert_eq!(f.sweep_staging().await, 0);
	let (next, next_token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	assert_ne!(next_token, token);
	let next_owner = Claim::new(&next, next_token, until);
	let again = with_outside(async |outside| {
		staging
			.reserve(outside, &next_owner, &wanted[..1], true)
			.await
	})
	.await
	.unwrap();
	assert_eq!(again[0].owner_token, next_token);
}

/// A merge result is new content, so it is refused before the transfer when the
/// Tenant has no room for it. Files that exist in a Scratch Space may move.
#[rstest::rstest]
#[tokio::test]
async fn drive_job_reservation_counts_what_the_tenant_already_keeps(database: DatabaseFuture) {
	let database = database.await;
	let f = Publication::new(&database).await;
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	let mut tx = database.begin_fixture().await;
	db::insert(
		tx.as_mut(),
		"core_capacity_limits",
		["tenant", "retained_bytes", "revision"],
		[TENANT.into(), 100_i64.into(), 1_i64.into()],
	)
	.await
	.unwrap();
	f.store
		.capabilities
		.adjust_quota_tx(&mut tx, TENANT, 90, "used_bytes", true, 0)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let digest = "b".repeat(64);
	let reserve = async |size: u64, grandfather_existing: bool| {
		with_outside(async |outside| {
			staging
				.reserve(
					outside,
					&owner,
					&[(digest.as_str(), size)],
					grandfather_existing,
				)
				.await
		})
		.await
	};
	assert!(matches!(reserve(20, false).await, Err(Error::Conflict(_))));
	assert!(f.staging_rows().await.is_empty());
	assert_eq!(reserve(20, true).await.unwrap().len(), 1);
}

/// An authority that confirms one signed-in identity.
struct SignedIn(aidash_domain::accounts::DurableOrigin);

#[async_trait::async_trait]
impl aidash_application::ports::accounts::Authority for SignedIn {
	async fn validate_interactive(&self, _: Uuid, _: Uuid) -> aidash_application::Result<()> {
		Err(aidash_application::Error::Unauthorized)
	}
	async fn validate_origin(&self, identity: Uuid) -> aidash_application::Result<()> {
		crate::database::provider_io::require_no_transaction("publisher sign-in");
		if identity == self.0.identity_id {
			Ok(())
		} else {
			Err(aidash_application::Error::Unauthorized)
		}
	}
	async fn origin_binding(
		&self,
		identity: Uuid,
	) -> aidash_application::Result<aidash_domain::accounts::DurableOrigin> {
		self.validate_origin(identity).await?;
		Ok(self.0.clone())
	}
	async fn validate_bound_origin(
		&self,
		origin: &aidash_domain::accounts::DurableOrigin,
	) -> aidash_application::Result<()> {
		self.validate_origin(origin.identity_id).await?;
		if *origin == self.0 {
			Ok(())
		} else {
			Err(aidash_application::Error::Unauthorized)
		}
	}
}

/// The store with common authentication, after the publisher signed in.
async fn signed_in(database: &DatabaseFixture, f: &Publication) -> Store {
	use crate::apps::identity::{
		models::{DashboardIdentity, DashboardMapping},
		repositories::execution::Grant,
	};
	use aidash_application::ports::authorization::dashboard::{AccountPolicy, Issuer};
	use reinhardt::db::orm::Model;
	let (source, mapping, account) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let run = f.run.id;
	database
		.fixture(async |tx| {
			let credential = Grant::lookup(&mut *tx, run)
				.await?
				.expect("the Run has a grant")
				.credential_id;
			let identity = DashboardIdentity::build()
				.id(source)
				.issuer("upstream")
				.subject("alice")
				.valid_since(None)
				.verified_email(None)
				.display_name(None)
				.last_valid_at(Some(chrono::Utc::now()))
				.disabled_at(None)
				.approval_request_mail(true)
				.display_observed_at(None)
				.display_erased_at(None)
				.display_erased_by(None)
				.time_zone(None)
				.finish();
			DashboardIdentity::objects()
				.create_with_conn(tx, &identity)
				.await?;
			let mapping = DashboardMapping::build()
				.id(mapping)
				.identity(source)
				.tenant(TENANT)
				.subject("alice")
				.credential(credential)
				.enabled(true)
				.revision(1)
				.finish();
			DashboardMapping::objects()
				.create_with_conn(tx, &mapping)
				.await?;
			Ok(())
		})
		.await;
	let mut tx = database.begin_fixture().await;
	db::insert(
		tx.as_mut(),
		"dashboard_execution_origins",
		[
			"tenant",
			"run_id",
			"identity_id",
			"mapping_id",
			"account_id",
			"suspension_epoch",
			"source_disable_epoch",
		],
		[
			TENANT.into(),
			run.into(),
			source.into(),
			mapping.into(),
			account.into(),
			0_i64.into(),
			0_i64.into(),
		],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	f.store.clone().with_dashboard_policy(Some(AccountPolicy {
		issuers: std::sync::Arc::new(Issuer("upstream".into())),
		authority: Some(std::sync::Arc::new(SignedIn(
			aidash_domain::accounts::DurableOrigin {
				identity_id: source,
				account_id: Some(account),
				suspension_epoch: Some(0),
				source_disable_epoch: Some(0),
			},
		))),
		personal_tenants: false,
		demo_data: false,
	}))
}

#[rstest::rstest]
#[case::approve(true, false)]
#[case::approve_with_common_sign_in(true, true)]
#[case::request_changes(false, false)]
#[tokio::test]
async fn drive_job_review_keeps_staged_files_private_until_commit(
	database: DatabaseFuture,
	#[case] approve: bool,
	#[case] common: bool,
) {
	use crate::apps::{
		execution::{models::CompletionReviewRecord, repositories::completion_reviews},
		workspaces::models::Thread,
	};
	use reinhardt::db::orm::Model;
	let database = database.await;
	let f = Publication::new(&database).await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	let mut thread = Thread::objects()
		.filter(Thread::field_id().eq(f.run.thread_id))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
		.pop()
		.unwrap();
	thread.completion_review = Some(true);
	Thread::objects()
		.save_with_executor(tx.as_mut(), &thread)
		.await
		.unwrap();
	assert!(matches!(
		review::ready(tx.as_mut(), TENANT, f.run.id).await,
		Err(Error::TransactionPending)
	));
	tx.commit().await.unwrap();
	let (job, token, until) = with_outside(async |outside| {
		ownership::claim(outside, &f.store, TENANT, f.id)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let mut owner = Claim::new(&job, token, until);
	let staging = f.staging().await;
	f.adopt(&staging, &owner).await.unwrap();
	let receipt = f.publish(&staging, &mut owner).await.unwrap();
	assert_eq!(receipt["status"], review::HELD);
	assert!(!receipt.to_string().contains(&f.digest));
	assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));
	assert_eq!(process_test(&f.store, TENANT, f.id).await.unwrap(), None);
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	review::ready(tx.as_mut(), TENANT, f.run.id).await.unwrap();
	assert!(
		review::has_held(tx.as_mut(), TENANT, f.run.id)
			.await
			.unwrap()
	);
	if !approve {
		review::withdraw(tx.as_mut(), TENANT, f.run.id)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(f.inspect().await, (0, vec![]));
		assert_eq!(saved(&database, f.id).await.state.as_str(), "superseded");
		return;
	}
	let completion = aidash_domain::deliverable::Completion::new(
		f.run.task_id,
		&f.run.completion_key(),
		"done".into(),
		None,
	);
	let id = completion_reviews::open(
		&mut tx,
		TENANT,
		&f.run,
		&thread.into(),
		&completion,
		None,
		None,
		None,
	)
	.await
	.unwrap();
	assert!(matches!(
		review::publish(&mut tx, &f.store, f.run.id, id).await,
		Err(Error::Conflict(_))
	));
	let mut row = completion_reviews::read(tx.as_mut(), id).await.unwrap();
	row.status = "approved".into();
	CompletionReviewRecord::objects()
		.save_with_executor(tx.as_mut(), &row)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	// A changed proposal set must invalidate the existing approval.
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	review::withdraw(tx.as_mut(), TENANT, f.run.id)
		.await
		.unwrap();
	assert!(
		matches!(review::publish(&mut tx,&f.store,f.run.id,id).await,Err(Error::Conflict(message)) if message == review::PUBLICATION_CHANGED)
	);
	tx.rollback().await.unwrap();
	let store = if common {
		let store = signed_in(&database, &f).await;
		// The locked publication never asks online, so it refuses a publisher
		// whose sign-in nobody checked before.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		assert!(matches!(
			review::publish(&mut tx, &store, f.run.id, id).await,
			Err(Error::Unauthorized)
		));
		tx.rollback().await.unwrap();
		store
	} else {
		f.store.clone()
	};
	for commit in [false, true] {
		let checks = with_outside(async |outside| {
			review::preflight(outside, &store, &scope, f.run.id).await
		})
		.await
		.unwrap();
		assert_eq!(checks.is_some(), common);
		let mut tx = store.pool.begin(&scope).await.unwrap();
		tx.origins = checks;
		let versions = review::publish(&mut tx, &store, f.run.id, id)
			.await
			.unwrap();
		assert_eq!(versions.len(), 1);
		assert_eq!(versions[0].version, 1);
		assert_eq!(versions[0].paths, vec!["page.txt"]);
		if commit {
			tx.commit().await.unwrap();
			assert_eq!(f.inspect().await, (1, vec![]));
		} else {
			tx.rollback().await.unwrap();
			assert_eq!(f.inspect().await, (0, vec![f.digest.clone()]));
		}
	}
}
