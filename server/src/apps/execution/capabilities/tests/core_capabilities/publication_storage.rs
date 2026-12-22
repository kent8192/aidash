use super::*;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

#[rstest::fixture]
fn storage_fixture(
	#[future] runtime_fixture: CoreFixture,
) -> impl std::future::Future<Output = (CoreFixture, Uuid, Value)> {
	let runtime_fixture = Box::pin(runtime_fixture);
	async move {
		let c = runtime_fixture.await;
		let run = admit(&c).await;
		let (status, area) = request(
			&c.app,
			&c.token,
			"GET",
			&format!("/api/executions/{}/execution-scope", run.id),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{area}");
		(c, run.id, area)
	}
}

async fn seed_receipt(c: &CoreFixture, template: Uuid, id: Uuid, instance: &str, digest: &str) {
	let columns = [
		"id",
		"area_id",
		"run_id",
		"tenant",
		"principal",
		"credential_id",
		"subjects",
		"request_key",
		"digest",
		"kind",
		"state",
		"epoch",
		"generation",
		"revision",
		"policy_revision",
		"input",
		"result",
		"runner_instance",
	];
	let mut select = Query::select();
	for column in columns {
		select.expr(match column {
			"id" => Expr::cust("$1"),
			"request_key" => Expr::cust("$1::text"),
			"runner_instance" => Expr::cust("$2"),
			"digest" => Expr::cust("$4"),
			"result" => Expr::cust("'{\"runner_acknowledged\":false}'::jsonb"),
			_ => Expr::col(Alias::new(column)),
		});
	}
	select.from(Alias::new("core_operations")).and_where(
		reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(Expr::cust("$3")),
	);
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("core_operations"))
			.columns(columns.map(Alias::new))
			.from_subquery(select)
			.to_string(PostgresQueryBuilder),
	)
	.bind(id)
	.bind(instance)
	.bind(template)
	.bind(digest)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn stale_and_rejected_receipts_cannot_starve_new_terminal_payload_acknowledgement(
	#[future]
	#[from(running_storage_fixture)]
	storage_fixture: (CoreFixture, Uuid, Value, CapabilityWorker),
) {
	use super::extraction_lifecycle_tests::runner;
	let (c, run, initial, worker) = Box::pin(storage_fixture).await;
	let stop = worker.stop.clone();
	let (status, operation) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{run}/shell"),
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":initial["revision"],"command":":"}),
	)
	.await;
	assert_eq!(status, 200, "{operation}");
	operation_until(&c, run, "shell", &operation["operation_id"], &["completed"]).await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	let template: Uuid = serde_json::from_value(operation["operation_id"].clone()).unwrap();
	let health = runner(&c, reqwest::Method::GET, "/v1/health", None).await;
	let instance = health["instance"].as_str().unwrap();
	let mut staged = vec![];
	for index in 0..40 {
		let mut bytes = *Uuid::new_v4().as_bytes();
		bytes[0] = 0;
		let id = Uuid::from_bytes(bytes);
		if index >= 20 {
			let observed=runner(&c,reqwest::Method::POST,"/v1/operations",Some(json!({"operation_id":id,"area_id":Uuid::new_v4(),"epoch":1,"digest":"receipt-fixture","usage_tenant":"acme","kind":"shell","code":":","seconds":30,"files":[{"file_id":Uuid::new_v4(),"path":"not-uploaded","scope":"working","size":1,"digest":aidash_server::capabilities::objects::digest(b"x")}]}))).await;
			assert_eq!(observed["status"], "awaiting_files");
			staged.push(id);
		}
		seed_receipt(
			&c,
			template,
			id,
			if index < 20 {
				"lost-runner-instance"
			} else {
				instance
			},
			"receipt-fixture",
		)
		.await;
	}
	let mut bytes = *Uuid::new_v4().as_bytes();
	bytes[0] = 254;
	let fresh = Uuid::from_bytes(bytes);
	runner(&c,reqwest::Method::POST,"/v1/operations",Some(json!({"operation_id":fresh,"area_id":Uuid::new_v4(),"epoch":1,"digest":"fresh-receipt","usage_tenant":"acme","kind":"shell","code":"printf fresh-payload","seconds":30,"files":[]}))).await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	loop {
		let observed = runner(
			&c,
			reqwest::Method::GET,
			&format!("/v1/operations/{fresh}"),
			None,
		)
		.await;
		if observed["status"] == "completed" {
			assert_ne!(observed["stdout"], "");
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{observed}");
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	seed_receipt(&c, template, fresh, instance, "fresh-receipt").await;
	stop.send_replace(false);
	// Act: start reconciliation after the preceding configuration or fault-state change.
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		stop.subscribe(),
	));
	loop {
		let observed = runner(
			&c,
			reqwest::Method::GET,
			&format!("/v1/operations/{fresh}"),
			None,
		)
		.await;
		if observed["acknowledged"] == true {
			assert_eq!(observed["stdout"], "");
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"new receipt starved: {observed}"
		);
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	let retired: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(Alias::new("id")).into(),
			))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col(Alias::new("runner_instance")).eq("lost-runner-instance"))
			.and_where(Expr::cust("result->'runner_acknowledged' = 'true'::jsonb"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(retired, 20);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	for id in staged {
		runner(
			&c,
			reqwest::Method::POST,
			&format!("/v1/operations/{id}/cancel"),
			None,
		)
		.await;
		runner(
			&c,
			reqwest::Method::POST,
			&format!("/v1/operations/{id}/ack"),
			Some(json!({"digest":"receipt-fixture"})),
		)
		.await;
	}
	c.close().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

#[rstest::fixture]
async fn running_storage_fixture(
	#[future] storage_fixture: (CoreFixture, Uuid, Value),
	worker_control: WorkerControl,
) -> (CoreFixture, Uuid, Value, CapabilityWorker) {
	let (c, run, initial) = Box::pin(storage_fixture).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(c, run, initial, worker)
}

struct PausedBlobStore {
	/// Pause the first read and the acknowledgement of the assembled put.
	/// Without a target, pause before sending the first PATCH instead.
	whole: Option<String>,
	read: std::sync::atomic::AtomicBool,
	pause_put: std::sync::atomic::AtomicBool,
	inner: aidash_integrations::blob_store::LocalBlobStore,
	entered: tokio::sync::Notify,
	resume: tokio::sync::Notify,
	fail: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl aidash_application::ports::blob_store::BlobStore for PausedBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		if self.read.swap(false, std::sync::atomic::Ordering::SeqCst) {
			self.entered.notify_one();
			self.resume.notified().await;
		}
		self.inner.get(tenant, digest, range).await
	}
	async fn exists(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
	) -> aidash_application::Result<bool> {
		self.inner.exists(tenant, digest).await
	}
	async fn delete(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
	) -> aidash_application::Result<()> {
		self.inner.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
	}
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		if let Some(whole) = &self.whole {
			let result = self
				.inner
				.put_if_absent_at(io, tenant, digest, size, generation, input)
				.await?;
			if digest.to_string() == *whole
				&& self
					.pause_put
					.swap(false, std::sync::atomic::Ordering::SeqCst)
			{
				self.entered.notify_one();
				self.resume.notified().await;
			}
			return Ok(result);
		}
		if self
			.pause_put
			.swap(false, std::sync::atomic::Ordering::SeqCst)
		{
			self.entered.notify_one();
			self.resume.notified().await;
		}
		if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
			return Err(aidash_application::Error::upstream(
				aidash_application::upstream::Service::BlobStore,
				"put blob",
				"injected upload failure",
			));
		}
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
	) -> aidash_application::Result<()> {
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> aidash_application::Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

fn install_paused_store(c: &mut CoreFixture, whole: Option<String>) -> Arc<PausedBlobStore> {
	let paused = Arc::new(PausedBlobStore {
		read: std::sync::atomic::AtomicBool::new(whole.is_some()),
		pause_put: std::sync::atomic::AtomicBool::new(true),
		fail: std::sync::atomic::AtomicBool::new(false),
		whole,
		inner: aidash_integrations::blob_store::LocalBlobStore::new(&c.root).unwrap(),
		entered: tokio::sync::Notify::new(),
		resume: tokio::sync::Notify::new(),
	});
	c.f.store.capabilities = Runtime::new((*c.f.store.capabilities.0).clone())
		.unwrap()
		.with_blob_store(paused.clone());
	c.app.context.set_singleton(c.f.clone());
	paused
}

#[rstest::rstest]
#[tokio::test]
async fn a_blocked_upload_does_not_lock_tenant_quota_and_failure_releases_reservation(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = capability_fixture.await;
	let paused = install_paused_store(&mut c, None);
	let app = c.app.clone();
	let token = c.token.clone();
	let bytes = b"unique blocked bytes\n";
	let metadata = tus_metadata("blocked.txt", "text/plain", bytes);
	let length = bytes.len().to_string();
	let created = tus_request(
		&app,
		&token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201);
	let location = created.header("Location").unwrap().to_owned();
	// The part's bytes reach the object store inside the PATCH.
	let id: Uuid = location
		.strip_prefix("/api/uploads/")
		.unwrap()
		.parse()
		.unwrap();
	let task = tokio::spawn(async move {
		let response = tus_request(
			&app,
			&token,
			"PATCH",
			&location,
			&[
				("Upload-Offset", "0"),
				("Content-Type", "application/offset+octet-stream"),
			],
			bytes,
		)
		.await;
		(response.status_code(), ())
	});
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		paused.entered.notified(),
	)
	.await
	.expect("upload did not start");
	let query = Query::select()
		.column(Alias::new("tenant"))
		.from(Alias::new("core_quotas"))
		.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
		.lock(reinhardt::query::LockType::Update)
		.to_string(PostgresQueryBuilder);
	let available = tokio::time::timeout(
		std::time::Duration::from_secs(2),
		sqlx::query_scalar::<_, String>(&query).fetch_one(c.f.store.pool.fixture_driver()),
	)
	.await;
	let pool = c.f.store.pool.fixture_driver();
	let unlocked: Option<i64> = sqlx::query_scalar(
		&Query::select()
			.column("received")
			.from("core_tus_uploads")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(reinhardt::query::LockType::Update)
			.lock_behavior(reinhardt::query::LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(pool)
	.await
	.unwrap();
	let digest = aidash_server::capabilities::objects::digest(bytes);
	let available_digest: bool = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
				"pg_try_advisory_xact_lock(hashtextextended(?, 0))".into(),
				vec![Expr::value(format!("core-blob:acme:{digest}")).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	paused.fail.store(true, std::sync::atomic::Ordering::SeqCst);
	paused.resume.notify_one();
	let (status, _) = task.await.unwrap();
	assert!(
		matches!(available, Ok(Ok(_))),
		"upload held the Tenant quota row or quota was unavailable"
	);
	assert_ne!(status, 204, "injected upload failure should abort the part");
	let count = Query::select()
		.expr(reinhardt::query::Func::count(
			Expr::col(Alias::new("id")).into(),
		))
		.from(Alias::new("core_blob_uploads"))
		.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
		.to_string(PostgresQueryBuilder);
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
	loop {
		let count: i64 = sqlx::query_scalar(&count)
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap();
		if count == 0 {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"failed upload reservation remained"
		);
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	c.close().await;
	assert_eq!(
		unlocked,
		Some(0),
		"PATCH held the upload row during transport"
	);
	assert!(
		available_digest,
		"PATCH held the digest lock during transport"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn assembly_loses_its_lease_after_put_and_resumes_from_committed_parts(
	#[future] capability_fixture: CoreFixture,
	worker_control: WorkerControl,
) {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use std::time::Duration;
	let mut c = Box::pin(capability_fixture).await;
	let bytes = b"first second";
	let digest = aidash_server::capabilities::objects::digest(bytes);
	let paused = install_paused_store(&mut c, Some(digest.clone()));
	let metadata = tus_metadata("two.txt", "text/plain", bytes);
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "12"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201);
	let location = created.header("Location").unwrap().to_owned();
	let id: Uuid = location
		.strip_prefix("/api/uploads/")
		.unwrap()
		.parse()
		.unwrap();
	let octets = ("Content-Type", "application/offset+octet-stream");
	let first = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0"), octets],
		&bytes[..6],
	)
	.await;
	assert_eq!(first.status_code(), 204);
	let app = c.app.clone();
	let token = c.token.clone();
	let url = location.clone();
	let task = tokio::spawn(async move {
		let response = tus_request(
			&app,
			&token,
			"PATCH",
			&url,
			&[("Upload-Offset", "6"), octets],
			&bytes[6..],
		)
		.await;
		(
			response.status_code(),
			String::from_utf8_lossy(response.body()).into_owned(),
		)
	});
	// The first part read is stopped. HEAD must report the committed final
	// offset, while termination must respect the lease without a long lock.
	tokio::time::timeout(Duration::from_secs(10), paused.entered.notified())
		.await
		.unwrap();
	let pool = c.f.store.pool.fixture_driver();
	let head = tus_request(&c.app, &c.token, "HEAD", &location, &[], &[]).await;
	assert_eq!(head.header("Upload-Offset"), Some("12"));
	let deleted = tus_request(&c.app, &c.token, "DELETE", &location, &[], &[]).await;
	assert_eq!(deleted.status_code(), 409);
	assert!(String::from_utf8_lossy(deleted.body()).contains("UPLOAD_BUSY"));
	let unlocked: Option<Option<String>> = sqlx::query_scalar(
		&Query::select()
			.column("digest")
			.from("core_tus_uploads")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(reinhardt::query::LockType::Update)
			.lock_behavior(reinhardt::query::LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(pool)
	.await
	.unwrap();
	assert_eq!(unlocked, Some(None));
	paused.resume.notify_one();
	// The immutable whole now exists but its acknowledgement has not
	// returned. Simulate loss of the replica by expiring only that attempt.
	tokio::time::timeout(Duration::from_secs(10), paused.entered.notified())
		.await
		.unwrap();
	let lost = super::lifecycle_tests::blob_path(&c, &digest);
	assert_eq!(tokio::fs::read(&lost).await.unwrap(), bytes);
	expire_and_reap(&c, worker_control, id, &digest).await;
	assert!(!tokio::fs::try_exists(&lost).await.unwrap());
	paused.resume.notify_one();
	let (status, reason) = task.await.unwrap();
	assert_eq!(status, 409, "{reason}");
	assert!(reason.contains("UPLOAD_RESERVATION_CHANGED"), "{reason}");
	let parts = Query::select()
		.column("digest")
		.from("core_tus_upload_parts")
		.and_where(Expr::col("upload_id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let remaining: Vec<String> = sqlx::query_scalar(&parts).fetch_all(pool).await.unwrap();
	assert_eq!(remaining.len(), 2);
	for hash in remaining {
		assert!(
			tokio::fs::try_exists(super::lifecycle_tests::blob_path(&c, &hash))
				.await
				.unwrap()
		);
	}
	let usage = Query::select()
		.column("used_bytes")
		.from("core_quotas")
		.and_where(Expr::col("tenant").eq("acme"))
		.to_string(PostgresQueryBuilder);
	let before: i64 = sqlx::query_scalar(&usage).fetch_one(pool).await.unwrap();
	// Lose the first successful reply, repeat the same end offset, then
	// observe one charged whole, no remaining parts and one stable receipt.
	for _ in 0..2 {
		let done = tus_request(
			&c.app,
			&c.token,
			"PATCH",
			&location,
			&[("Upload-Offset", "12"), octets],
			&[],
		)
		.await;
		assert_eq!(
			done.status_code(),
			204,
			"{}",
			String::from_utf8_lossy(done.body())
		);
		assert_eq!(done.header("Upload-Offset"), Some("12"));
	}
	let path = super::lifecycle_tests::blob_path(&c, &digest);
	assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
	assert_ne!(path, lost, "a retry never reuses a collected key");
	assert!(
		sqlx::query(&parts)
			.fetch_optional(pool)
			.await
			.unwrap()
			.is_none()
	);
	let sizes: Vec<i64> = sqlx::query_scalar(
		&Query::select()
			.column("size")
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("digest").eq(digest.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(pool)
	.await
	.unwrap();
	assert_eq!(sizes, [12]);
	let after: i64 = sqlx::query_scalar(&usage).fetch_one(pool).await.unwrap();
	assert_eq!(after - before, 12, "the two replies charge one whole");
	let take = json!({"upload_id":id,"path":"two.txt"});
	let (status, one) = request(&c.app, &c.token, "POST", "/api/references", take.clone()).await;
	assert_eq!(status, 200, "{one}");
	let (status, two) = request(&c.app, &c.token, "POST", "/api/references", take).await;
	assert_eq!(status, 200, "{two}");
	assert!(one["reference"]["reference_id"].is_string());
	assert_eq!(
		one["reference"]["reference_id"],
		two["reference"]["reference_id"]
	);
	assert_eq!(one["reference"]["digest"], digest);
	let reference = two["reference"]["reference_id"].as_str().unwrap();
	let (status, download) = common::get(
		&c.app,
		&c.token,
		&format!("/api/references/{reference}/download"),
	)
	.await;
	assert_eq!(status, 200, "{download}");
	let recovered = STANDARD.decode(download["data"].as_str().unwrap()).unwrap();
	assert_eq!(recovered, bytes);
	c.close().await;
}

/// Move only this generation past the database deadline, then run the
/// production maintenance loop until its cleanup transaction has committed.
async fn expire_and_reap(c: &CoreFixture, control: WorkerControl, id: Uuid, hash: &str) {
	use std::time::Duration;
	let pool = c.f.store.pool.fixture_driver();
	let expired = sqlx::query(
		&Query::update()
			.table("core_blob_uploads")
			.value_expr("lease_until", Expr::current_timestamp())
			.and_where(Expr::col("tus_id").eq(Expr::value(id)))
			.and_where(Expr::col("digest").eq(hash))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	assert_eq!(expired.rows_affected(), 1);
	let query = Query::select()
		.column("id")
		.from("core_blob_uploads")
		.and_where(Expr::col("tus_id").eq(Expr::value(id)))
		.and_where(Expr::col("digest").eq(hash))
		.to_string(PostgresQueryBuilder);
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		control.receiver,
	));
	let swept = tokio::time::timeout(Duration::from_secs(8), async {
		while sqlx::query(&query)
			.fetch_optional(pool)
			.await
			.unwrap()
			.is_some()
		{
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await;
	control.stop.send(true).unwrap();
	tokio::time::timeout(Duration::from_secs(10), worker)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	swept.expect("the expired writer was never reaped");
}

#[rstest::rstest]
#[tokio::test]
async fn a_late_patch_cannot_replace_a_retry_at_the_same_offset(
	#[future] capability_fixture: CoreFixture,
	worker_control: WorkerControl,
) {
	use std::time::Duration;
	let mut c = Box::pin(capability_fixture).await;
	let paused = install_paused_store(&mut c, None);
	let metadata = tus_metadata("recover.txt", "text/plain", b"new data");
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "8"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201);
	let location = created.header("Location").unwrap().to_owned();
	let id: Uuid = location
		.strip_prefix("/api/uploads/")
		.unwrap()
		.parse()
		.unwrap();
	let octets = ("Content-Type", "application/offset+octet-stream");
	let app = c.app.clone();
	let token = c.token.clone();
	let url = location.clone();
	let old = b"old ";
	let digest = aidash_server::capabilities::objects::digest(old);
	let stale = tokio::spawn(async move {
		tus_request(
			&app,
			&token,
			"PATCH",
			&url,
			&[("Upload-Offset", "0"), octets],
			old,
		)
		.await
		.status_code()
	});
	tokio::time::timeout(Duration::from_secs(10), paused.entered.notified())
		.await
		.unwrap();
	let head = tus_request(&c.app, &c.token, "HEAD", &location, &[], &[]).await;
	assert_eq!(head.header("Upload-Offset"), Some("0"));
	expire_and_reap(&c, worker_control, id, &digest).await;

	// The first put has not reached storage yet. A new writer wins this offset.
	let retry = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0"), octets],
		b"new ",
	)
	.await;
	assert_eq!(retry.status_code(), 204);
	assert_eq!(retry.header("Upload-Offset"), Some("4"));
	paused.resume.notify_one();
	assert_eq!(stale.await.unwrap(), 409);
	tokio::time::timeout(Duration::from_secs(10), async {
		while super::lifecycle_tests::blob_path(&c, &digest).exists() {
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("the late put left uncatalogued bytes");
	let last = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "4"), octets],
		b"data",
	)
	.await;
	assert_eq!(
		last.status_code(),
		204,
		"{}",
		String::from_utf8_lossy(last.body())
	);
	let hash = aidash_server::capabilities::objects::digest(b"new data");
	assert_eq!(
		tokio::fs::read(super::lifecycle_tests::blob_path(&c, &hash))
			.await
			.unwrap(),
		b"new data"
	);
	c.close().await;
}
