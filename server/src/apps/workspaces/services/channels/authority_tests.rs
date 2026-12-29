//! Exercise the same attachment service the HTTP route calls, including
//! credential checks, policy locks, real PNG decoding and durable publication.
use super::*;
use crate::database::{fixture::PoolFixture as _, test_root};
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::Authorization,
	database::native,
};
use aidash_application::ports::blob_store::{BlobReader, BlobStore, PutResult};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::capabilities::Digest;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::{
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::sync::{Notify, oneshot};

#[path = "../../../execution/tests/support/tus.rs"]
mod tus;

const PNG: &[u8] = include_bytes!("../../../execution/tests/support/media/pixel.png");
const BROKEN: &[u8] = b"\x89PNG\r\n\x1a\nbroken";
const WAIT: Duration = Duration::from_secs(10);

struct Paused<'a> {
	request: std::pin::Pin<Box<dyn Future<Output = Result<ChannelAttachment>> + 'a>>,
	resume: std::sync::mpsc::Sender<()>,
	done: oneshot::Receiver<()>,
}

impl Paused<'_> {
	async fn resume(self) -> Result<ChannelAttachment> {
		self.resume.send(()).unwrap();
		self.done.await.unwrap();
		self.request.await
	}
}

struct Upload {
	channels: Channels,
	thread: Uuid,
	id: Uuid,
	authorization: Authorization,
}

impl Upload {
	async fn new(db: &DatabaseFixture, bytes: &[u8]) -> Self {
		Self::prepare(db, bytes, None).await
	}

	async fn prepare(db: &DatabaseFixture, bytes: &[u8], replacement: Option<&[u8]>) -> Self {
		let context =
			reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
		let settings = crate::egress_tests::settings::settings_for(&db.url);
		let mut runtime = crate::bootstrap::initialize(&context, &settings, db.connection.clone())
			.await
			.unwrap();
		let mut profile = (*runtime.store.capabilities.0).clone();
		profile.storage = db.recovery_directory.path().join("png-objects");
		runtime.store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
		context.set_singleton(runtime.clone());
		let scope = crate::tenant_roots::tenant_scope(&runtime.store, "acme").await;
		let token = crate::tenant_roots::subject_credential(&runtime.store, "acme", "alice").await;
		let authorization = Authorization {
			pool: runtime.store.pool.clone(),
		};
		let actor = crate::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap();
		let thread = runtime
			.store
			.create_thread(&scope, "alice", "Private PNG")
			.await
			.unwrap()
			.id;
		let router = crate::routes()
			.with_di_context(Arc::new(context))
			.into_server();
		let server = reinhardt::test::fixtures::server::test_server_guard(router).await;
		let client = reinhardt::test::api_client_from_url(&server.url);
		client
			.set_header("Authorization", &format!("Bearer {token}"))
			.await
			.unwrap();
		let id = tus::tus_upload(&client, "private.png", "image/png", bytes)
			.await
			.parse()
			.unwrap();
		if let Some(other) = replacement {
			// Keep a real assembled blob of the same length for a version race.
			tus::tus_upload(&client, "other.png", "image/png", other).await;
		}
		Self {
			channels: Channels { runtime, actor },
			thread,
			id,
			authorization,
		}
	}

	fn input(&self) -> ChannelAttachmentFromUpload {
		ChannelAttachmentFromUpload {
			upload_id: self.id,
			description: Some("private image".into()),
		}
	}

	async fn attach(&self) -> Result<ChannelAttachment> {
		test_root(async |outside| {
			self.channels
				.attach_upload(outside, self.thread, self.input())
				.await
		})
		.await
	}

	async fn pause(&self) -> Paused<'_> {
		let (started, entered) = oneshot::channel();
		let (resume, wait) = std::sync::mpsc::channel();
		let (finished, done) = oneshot::channel();
		let mut request = Box::pin(attachments::DECODE_PAUSE.scope(
			std::cell::Cell::new(Some(Box::new(move || {
				started.send(()).unwrap();
				wait.recv_timeout(WAIT + WAIT).expect("resume decoder");
				finished
			}))),
			self.attach(),
		));
		tokio::select! {
			early = &mut request => panic!("attachment did not reach the decoder: {early:?}"),
			entered = tokio::time::timeout(WAIT, entered) => entered.unwrap().unwrap(),
		}
		Paused {
			request,
			resume,
			done,
		}
	}

	async fn assert_unpublished(&self, db: &DatabaseFixture) {
		let mut tx = db.begin_fixture().await;
		let upload = Query::select()
			.column(Alias::new("claim"))
			.from(Alias::new("core_tus_uploads"))
			.and_where(Expr::col("id").eq(Expr::value(self.id)))
			.to_string(PostgresQueryBuilder);
		let claim: Option<String> = native::query_scalar(&upload)
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		assert_eq!(claim, None);
		let attachments = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(self.thread)))
			.to_string(PostgresQueryBuilder);
		assert!(
			native::query(&attachments)
				.fetch_all(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		let objects = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("core_objects"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("kind").eq("thread_attachment"))
			.to_string(PostgresQueryBuilder);
		assert!(
			native::query(&objects)
				.fetch_all(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		tx.commit().await.unwrap();
	}

	async fn assert_published(&self, db: &DatabaseFixture, id: Uuid) {
		let mut tx = db.begin_fixture().await;
		let sql = Query::select()
			.columns(["id", "idempotency_key", "sha256", "width", "height"].map(Alias::new))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(self.thread)))
			.to_string(PostgresQueryBuilder);
		let rows = native::query(&sql).fetch_all(&mut *tx).await.unwrap();
		assert_eq!(rows.len(), 1);
		let row = &rows[0];
		assert_eq!(row.try_get::<Uuid>("id").unwrap(), id);
		assert_eq!(row.try_get::<Uuid>("idempotency_key").unwrap(), self.id);
		assert_eq!(
			row.try_get::<String>("sha256").unwrap(),
			crate::capabilities::objects::digest(PNG)
		);
		assert_eq!(row.try_get::<i32>("width").unwrap(), 1);
		assert_eq!(row.try_get::<i32>("height").unwrap(), 1);
		tx.commit().await.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn png_decode_allows_credential_revocation_without_publishing(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let Actor::Subject(identity) = &upload.channels.actor else {
		unreachable!()
	};
	let paused = upload.pause().await;
	// On a task of its own: the paused request holds the root of this one.
	let (authorization, credential) = (upload.authorization.clone(), identity.credential_id);
	let revoked = tokio::time::timeout(
		WAIT,
		tokio::spawn(test_root(async move |outside| {
			authorization
				.revoke_credential(outside, "acme", credential)
				.await
		})),
	)
	.await;
	let result = paused.resume().await;
	revoked
		.expect("the Authority Change must commit while the decoder is paused")
		.unwrap()
		.unwrap();
	assert!(
		matches!(
			result,
			Err(Error::CredentialUnauthorized(
				crate::error::CredentialReason::Revoked
			))
		),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
}

#[rstest::rstest]
#[tokio::test]
async fn policy_denial_hides_even_a_decoder_refusal(#[future] database: DatabaseFixture) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, BROKEN)).await;
	let mut policy = crate::database::test_root(async |outside| {
		upload.authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	policy.bundle.policies.push(
		serde_json::from_value(serde_json::json!({
			"id":"deny-attachments", "effect":"deny", "subjects":{"ids":["alice"]},
			"actions":["message.create"], "resources":{"kinds":["thread"]}
		}))
		.unwrap(),
	);
	let paused = upload.pause().await;
	let changed = tokio::time::timeout(
		WAIT,
		upload.authorization.replace(
			"acme",
			policy.revision,
			policy.bundle,
			"deployment_administrator",
		),
	)
	.await
	.unwrap()
	.unwrap();
	let result = paused.resume().await;
	assert!(
		matches!(&result, Err(error) if error.is_forbidden()),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
	let decisions = test_root(async |outside| {
		upload
			.authorization
			.decisions(outside, "acme", 0, 200)
			.await
	})
	.await
	.unwrap();
	assert!(decisions.iter().any(|row| {
		row["revision"] == changed.revision
			&& row["subject"] == "alice"
			&& row["action"] == "message.create"
			&& row["resource_id"] == upload.thread.to_string()
			&& row["decision"]["reason"] == "explicit_deny"
	}));
}

#[rstest::rstest]
#[tokio::test]
async fn an_allow_at_a_new_generation_requires_fresh_measurements(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let mut policy = crate::database::test_root(async |outside| {
		upload.authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	policy.bundle.policies[0].id = "replacement".into();
	let paused = upload.pause().await;
	let changed = tokio::time::timeout(
		WAIT,
		upload.authorization.replace(
			"acme",
			policy.revision,
			policy.bundle,
			"deployment_administrator",
		),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(changed.revision, policy.revision + 1);
	let result = paused.resume().await;
	assert!(
		matches!(&result, Err(Error::Conflict(reason)) if reason == "attachment authority changed"),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
	let fresh = upload.attach().await.unwrap();
	upload.assert_published(&db, fresh.id).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_different_blob_of_the_same_length_invalidates_the_decode(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut replacement = BROKEN.to_vec();
	replacement.resize(PNG.len(), 0);
	let digest = crate::capabilities::objects::digest(&replacement);
	let upload = Box::pin(Upload::prepare(&db, PNG, Some(&replacement))).await;
	let paused = upload.pause().await;
	let mut tx = db.begin_fixture().await;
	// Inject a new assembled version without changing the owner, filename,
	// media type, length, upload id, policy or Thread.
	let update = Query::update()
		.table(Alias::new("core_tus_uploads"))
		.value(Alias::new("digest"), digest.clone())
		.value(Alias::new("sha256"), digest)
		.and_where(Expr::col("id").eq(Expr::value(upload.id)))
		.to_string(PostgresQueryBuilder);
	let written = tokio::time::timeout(WAIT, native::query(&update).execute(&mut *tx))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(written.rows_affected(), 1);
	tx.commit().await.unwrap();
	let result = paused.resume().await;
	assert!(
		matches!(&result, Err(Error::Conflict(reason)) if reason == "attachment upload changed"),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
	assert!(
		matches!(upload.attach().await, Err(Error::Invalid(reason)) if reason == "MEDIA_UNDECODABLE")
	);
	upload.assert_unpublished(&db).await;
}

#[rstest::rstest]
#[tokio::test]
async fn unavailable_authority_store_withholds_the_result(#[future] database: DatabaseFixture) {
	let db = database.await;
	let mut upload = Box::pin(Upload::new(&db, BROKEN)).await;
	// A dedicated pool can disappear between checks without impairing
	// independent observations of committed state on the fixture connection.
	upload.channels.runtime.store.pool = db.pool().await;
	let paused = upload.pause().await;
	tokio::time::timeout(WAIT, upload.channels.runtime.store.pool.close())
		.await
		.unwrap();
	let error = paused.resume().await.unwrap_err();
	assert!(error.is_transient_database(), "{error:?}");
	upload.assert_unpublished(&db).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_busy_upload_cannot_supply_a_version_check(#[future] database: DatabaseFixture) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let paused = upload.pause().await;
	// Another session: the request reads blobs, which its task may not do while
	// it holds a transaction.
	let pool = db.pool().await;
	let mut tx = tokio::spawn(async move { pool.begin(&TEST_FIXTURE).await.unwrap() })
		.await
		.unwrap();
	crate::database::lock_order::query_one(
		tx.as_mut(),
		crate::database::lock_order::LockResource::CoreTusUploads,
		vec![crate::database::lock_order::LockKey::Uuid(upload.id)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("core_tus_uploads"))
			.and_where(Expr::col("id").eq(Expr::value(upload.id)))
			.to_owned(),
	)
	.await
	.unwrap();
	let result = tokio::time::timeout(WAIT, paused.resume()).await.unwrap();
	tx.rollback().await.unwrap();
	assert!(
		matches!(&result, Err(Error::Conflict(reason)) if reason.starts_with("UPLOAD_BUSY")),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
	let fresh = upload.attach().await.unwrap();
	upload.assert_published(&db, fresh.id).await;
}

#[rstest::rstest]
#[tokio::test]
async fn cancelled_request_cannot_publish_from_the_blocking_worker(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let Paused {
		request,
		resume,
		done,
	} = upload.pause().await;
	drop(request);
	resume.send(()).unwrap();
	tokio::time::timeout(WAIT, done).await.unwrap().unwrap();
	upload.assert_unpublished(&db).await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_already_finished_decode_cannot_outlive_its_deadline(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let Paused {
		request,
		resume,
		done,
	} = upload.pause().await;
	resume.send(()).unwrap();
	done.await.unwrap();
	tokio::time::pause();
	tokio::time::advance(Duration::from_secs(21)).await;
	let result = request.await;
	tokio::time::resume();
	assert!(
		matches!(result, Err(Error::MediaDecodeTimeout)),
		"{result:?}"
	);
	upload.assert_unpublished(&db).await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_claim_replays_the_committed_attachment_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let Paused {
		request,
		resume,
		done,
	} = upload.pause().await;
	// Free the decoder slot even on a single-core host. Leave the first
	// request unpolled until the second has committed the claim.
	resume.send(()).unwrap();
	done.await.unwrap();
	// The first request still holds this task's OutsideTx root, so the second
	// request runs on a task of its own, as another HTTP request does.
	let second = {
		let (channels, thread, input) = (upload.channels.clone(), upload.thread, upload.input());
		tokio::spawn(async move {
			test_root(async |outside| channels.attach_upload(outside, thread, input).await).await
		})
	};
	let winner = second.await.unwrap().unwrap();
	assert_eq!(request.await.unwrap().id, winner.id);
	upload.assert_published(&db, winner.id).await;
}

/// Intercept the actual BlobStore boundary after tus assembly. A full read
/// can be remote even on the original Cell.
struct ObservedBlobs {
	inner: Arc<dyn BlobStore>,
	calls: AtomicUsize,
	reading: Notify,
	resume: Notify,
}

#[async_trait::async_trait]
impl BlobStore for ObservedBlobs {
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		let call = self.calls.fetch_add(1, Ordering::SeqCst);
		if range.is_none() && call == 0 {
			self.reading.notify_one();
			self.resume.notified().await;
		}
		self.inner.get(tenant, digest, range).await
	}

	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		self.inner.put_if_absent(tenant, digest, size, input).await
	}

	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		self.inner.exists(tenant, digest).await
	}

	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		self.inner.delete(tenant, digest).await
	}

	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		self.inner.delete_tenant(tenant).await
	}
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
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

async fn try_policy_lock(db: &DatabaseFixture) -> Result<i64> {
	let mut tx = db.begin_fixture().await;
	let result = crate::database::lock_order::scalar_one(
		tx.as_mut(),
		crate::database::lock_order::LockResource::AuthorizationBundles,
		vec![crate::database::lock_order::LockKey::Text("acme".into())],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("authorization_bundles"))
			.and_where(Expr::col("tenant").eq("acme"))
			.to_owned(),
	)
	.await;
	tx.rollback().await.unwrap();
	result
}

#[rstest::rstest]
#[tokio::test]
async fn blob_io_is_protected_and_only_private_decoding_releases_the_policy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut upload = Box::pin(Upload::new(&db, PNG)).await;
	let caps = &mut upload.channels.runtime.store.capabilities;
	let blobs = Arc::new(ObservedBlobs {
		inner: caps.blob_store().await.unwrap(),
		calls: AtomicUsize::new(0),
		reading: Notify::new(),
		resume: Notify::new(),
	});
	*caps = caps.clone().with_blob_store(blobs.clone());
	let mut starting = Box::pin(upload.pause());
	tokio::select! {
		_ = &mut starting => panic!("worker started before the full read"),
		entered = tokio::time::timeout(WAIT, blobs.reading.notified()) => entered.unwrap(),
	}
	let error = try_policy_lock(&db).await.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	blobs.resume.notify_one();
	let paused = starting.await;
	assert_eq!(try_policy_lock(&db).await.unwrap(), 1);
	assert_eq!(blobs.calls.load(Ordering::SeqCst), 1);
	upload.assert_unpublished(&db).await;
	let attachment = paused.resume().await.unwrap();
	assert_eq!(attachment.description.as_deref(), Some("private image"));
	assert_eq!(upload.attach().await.unwrap().id, attachment.id);
	upload.assert_published(&db, attachment.id).await;
	assert_eq!(blobs.calls.load(Ordering::SeqCst), 1, "only the full read");
}

#[rstest::rstest]
#[tokio::test]
async fn recheck_and_adoption_rollback_together_under_the_policy_lock(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let input = upload.input();
	let (upload_ref, db_ref, input_ref) = (&upload, &db, &input);
	let aborted = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let job = upload_ref
				.channels
				.with_open(
					outside,
					upload_ref.thread,
					"message.create",
					true,
					async |runtime, lease, guard| {
						let step = attachments::from_upload(
							&runtime.store,
							lease,
							None,
							upload_ref.thread,
							input_ref,
							guard.original_home,
						)
						.await?;
						let attachments::UploadStep::Decoding(job) = step else {
							panic!("eligible PNG was adopted inside the read");
						};
						Ok(job)
					},
				)
				.await
				.unwrap();
			let decoded = job.measure().await.unwrap();
			assert_eq!(try_policy_lock(db_ref).await.unwrap(), 1);
			upload_ref
				.channels
				.with_open(
					outside,
					upload_ref.thread,
					"message.create",
					true,
					async |runtime, lease, _guard| {
						let attachment = decoded
							.attach(&runtime.store, lease, upload_ref.thread, input_ref)
							.await?;
						assert_eq!(attachment.filename, "private.png");
						let error = try_policy_lock(db_ref).await.unwrap_err();
						assert!(error.has_database_code("55P03"), "{error:?}");
						upload_ref.assert_unpublished(db_ref).await;
						// Simulate a later failure in the protected action after
						// object adoption.
						Err::<(), _>(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::PolicyDenied,
						))
					},
				)
				.await
		},
	))
	.await;
	assert!(matches!(&aborted, Err(error) if error.is_forbidden()));
	upload.assert_unpublished(&db).await;
	let fresh = upload.attach().await.unwrap();
	upload.assert_published(&db, fresh.id).await;
}

#[rstest::rstest]
#[tokio::test]
async fn delegated_user_keeps_authority_through_decoding(#[future] database: DatabaseFixture) {
	let db = database.await;
	let upload = Box::pin(Upload::new(&db, PNG)).await;
	let mut policy = crate::database::test_root(async |outside| {
		upload.authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let subjects = &mut policy.bundle.subjects;
	subjects.insert("parent".into(), subjects["alice"].clone());
	subjects.get_mut("alice").unwrap().delegated_by = Some("parent".into());
	upload
		.authorization
		.replace(
			"acme",
			policy.revision,
			policy.bundle,
			"deployment_administrator",
		)
		.await
		.unwrap();
	let paused = upload.pause().await;
	let error = try_policy_lock(&db).await.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	let attached = paused.resume().await.unwrap();
	upload.assert_published(&db, attached.id).await;
}

/// A moved Node's own bearer reads on that Node while home is unreachable. Every
/// other request asks home before it opens a transaction.
#[rstest::rstest]
#[tokio::test]
async fn a_node_owned_bearer_reads_without_its_home_cell(#[future] database: DatabaseFixture) {
	use crate::authorization::identity::HomeBinding;

	let db = database.await;
	let mut upload = Box::pin(Upload::new(&db, PNG)).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let mut policy =
		test_root(async |outside| upload.authorization.snapshot(outside, "acme").await)
			.await
			.unwrap();
	policy.bundle.subjects.insert(
		"ci".into(),
		serde_json::from_value(serde_json::json!({"kind":"service", "node":node})).unwrap(),
	);
	upload
		.authorization
		.replace(
			"acme",
			policy.revision,
			policy.bundle,
			"deployment_administrator",
		)
		.await
		.unwrap();
	let token =
		crate::tenant_roots::subject_credential(&upload.channels.runtime.store, "acme", "ci").await;
	let actor = test_root(async |outside| upload.authorization.authenticate(outside, &token).await)
		.await
		.unwrap();
	let (Actor::Subject(service), Actor::Subject(user)) = (&actor, &upload.channels.actor) else {
		unreachable!()
	};
	// No endpoint is configured for the home Cell.
	let store = &mut upload.channels.runtime.store;
	store.cells = Arc::new(crate::database::cells::Cells::new([]));
	let store = &*store;
	let check = async |identity: &crate::authorization::identity::SubjectIdentity, read| {
		test_root(async |outside| {
			identity
				.check_home_binding(outside, store, &store.pool, "away", read)
				.await
		})
		.await
	};

	let binding = check(service, true).await.unwrap();
	assert!(matches!(binding, HomeBinding::NodeOwned));
	for (identity, read) in [(service, false), (user, true), (user, false)] {
		assert!(matches!(
			check(identity, read).await,
			Err(Error::Unavailable(_))
		));
	}

	let scope = service.tenancy().unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let (snapshot, authority) = service
		.lock_on_copy(binding, store, &mut *tx, node.as_str(), "away")
		.await
		.unwrap();
	assert!(snapshot.bundle.subjects.contains_key("ci"));
	assert!(authority.is_none());
	tx.rollback().await.unwrap();

	// A subject that stopped belonging to the Node after the check is refused,
	// because nothing asked home about it.
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let refused = user
		.lock_on_copy(
			HomeBinding::NodeOwned,
			store,
			&mut *tx,
			node.as_str(),
			"away",
		)
		.await;
	assert!(matches!(refused, Err(Error::Unavailable(_))));
	tx.rollback().await.unwrap();
}

/// Confirms every identity as it was when its Mapping was made.
struct Confirmed;

#[async_trait::async_trait]
impl aidash_application::ports::accounts::Authority for Confirmed {
	async fn validate_interactive(&self, _: Uuid, _: Uuid) -> aidash_application::Result<()> {
		Ok(())
	}
	async fn validate_origin(&self, _: Uuid) -> aidash_application::Result<()> {
		Ok(())
	}
	async fn origin_binding(
		&self,
		identity_id: Uuid,
	) -> aidash_application::Result<aidash_domain::accounts::DurableOrigin> {
		Ok(aidash_domain::accounts::DurableOrigin {
			identity_id,
			account_id: Some(identity_id),
			suspension_epoch: Some(3),
			source_disable_epoch: Some(2),
		})
	}
	async fn validate_bound_origin(
		&self,
		_: &aidash_domain::accounts::DurableOrigin,
	) -> aidash_application::Result<()> {
		Ok(())
	}
}

/// A message on a moved Node can continue a Root Task, and the new Run saves
/// the identity behind it. The serving transaction must hold that answer.
#[rstest::rstest]
#[tokio::test]
async fn a_post_on_a_moved_node_can_admit_a_run(#[future] database: DatabaseFixture) {
	use aidash_application::ports::authorization::dashboard::{AccountPolicy, Issuer};

	let db = database.await;
	let mut upload = Box::pin(Upload::new(&db, PNG)).await;
	let Actor::Subject(identity) = &upload.channels.actor else {
		unreachable!()
	};
	let (person, mapping) = (Uuid::new_v4(), Uuid::new_v4());
	let node = aidash_domain::nodes::NodeName::derived("acme");
	// One database stands for both Cells: the Node moved to `second`, and the
	// Tenant's home stayed on `default`.
	let mut tx = db.begin_fixture().await;
	for change in [
		Query::insert()
			.into_table(Alias::new("dashboard_identities"))
			.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
			.values_panic([
				Expr::value(person),
				Expr::value("upstream"),
				Expr::value("alice"),
				Expr::value(chrono::Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table(Alias::new("dashboard_mappings"))
			.columns(
				[
					"id",
					"identity_id",
					"tenant",
					"subject",
					"credential_id",
					"enabled",
					"revision",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(mapping),
				Expr::value(person),
				Expr::value("acme"),
				Expr::value("alice"),
				Expr::value(identity.credential_id),
				Expr::value(true),
				Expr::value(1_i64),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table(Alias::new("cell_directory_cells"))
			.columns([Alias::new("name")])
			.values_panic([Expr::value("second")])
			.to_string(PostgresQueryBuilder),
		Query::update()
			.table(Alias::new("node_names"))
			.value(Alias::new("cell"), "second")
			.value(Alias::new("cell_generation"), 1_i64)
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table(Alias::new("cell_node_copies"))
			.columns(
				[
					"node",
					"tenant",
					"move_key",
					"phase",
					"home_seen_at",
					"shared_revision",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(node.as_str()),
				Expr::value("acme"),
				Expr::value("moved-to-second"),
				Expr::value("active"),
				Expr::value(chrono::Utc::now()),
				Expr::value(Uuid::new_v4()),
			])
			.to_string(PostgresQueryBuilder),
	] {
		native::query(&change).execute(&mut *tx).await.unwrap();
	}
	tx.commit().await.unwrap();
	let store = &mut upload.channels.runtime.store;
	store.cells = Arc::new(crate::database::cells::Cells::new([(
		"second".to_owned(),
		db.url.clone(),
	)]));
	store.pool = store
		.pool
		.clone()
		.with_dashboard_policy(Some(AccountPolicy {
			issuers: Arc::new(Issuer("upstream".into())),
			authority: Some(Arc::new(Confirmed)),
			personal_tenants: false,
			demo_data: false,
		}));

	let admitted = test_root(async |outside| {
		upload
			.channels
			.with_open(
				outside,
				upload.thread,
				"message.create",
				false,
				async |_, lease, _| {
					let origins = lease.access_mut().tx.origins.clone();
					origins
						.expect("the serving transaction carries the checks")
						.source(person, mapping, 1)
				},
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(admitted.identity_id, person);
	assert_eq!(admitted.suspension_epoch, Some(3));
}
