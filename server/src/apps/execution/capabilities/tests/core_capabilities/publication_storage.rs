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
		self.entered.notify_one();
		self.resume.notified().await;
		if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
			return Err(aidash_application::Error::upstream(
				aidash_application::upstream::Service::BlobStore,
				"put blob",
				"injected upload failure",
			));
		}
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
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
}

#[rstest::rstest]
#[tokio::test]
async fn a_blocked_upload_does_not_lock_tenant_quota_and_failure_releases_reservation(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = capability_fixture.await;
	let paused = Arc::new(PausedBlobStore {
		inner: aidash_integrations::blob_store::LocalBlobStore::new(&c.root).unwrap(),
		entered: tokio::sync::Notify::new(),
		resume: tokio::sync::Notify::new(),
		fail: std::sync::atomic::AtomicBool::new(false),
	});
	c.f.store.capabilities = Runtime::new((*c.f.store.capabilities.0).clone())
		.unwrap()
		.with_blob_store(paused.clone());
	c.app.context.set_singleton(c.f.clone());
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
}
