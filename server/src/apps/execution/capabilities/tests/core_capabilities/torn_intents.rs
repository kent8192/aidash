use super::reference_set_tests::{add, file};
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

#[rstest::rstest]
#[tokio::test]
async fn torn_intent_does_not_block_uploads_or_unrelated_blob_reclamation(
	#[future] capability_fixture: CoreFixture,
	#[from(worker_control)] control: WorkerControl,
) {
	let c = Box::pin(capability_fixture).await;
	let orphan = b"unrelated orphan";
	let digest = aidash_server::capabilities::objects::digest(orphan);
	let pool = c.f.store.pool.fixture_driver();
	// Seed a backlog of abandoned in-transaction upload reservations (`lease_until IS NULL`)
	// alongside one held by an open advisory lock, verifying reclamation progresses cleanly.
	let held = Uuid::new_v4();
	let mut owner =
		c.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let key = format!("core-object:{held}");
	aidash_server::database::lock_order::advisory_xact(
		&mut *owner,
		aidash_server::database::lock_order::LockResource::AdvisoryCapabilityObject,
		aidash_server::database::lock_order::LockKey::Uuid(held),
		vec![reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				reinhardt::query::Expr::value(key).into(),
				reinhardt::query::Expr::value(0_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	for id in std::iter::once(held).chain((0..24).map(|_| Uuid::new_v4())) {
		sqlx::query(
			"INSERT INTO core_blob_uploads (id, tenant, size, purpose) VALUES ($1, 'acme', 12, 'object')",
		)
		.bind(id)
		.execute(pool)
		.await
		.unwrap();
	}
	fixture_blob(pool, &c.root, &digest, orphan).await;
	sqlx::query("INSERT INTO core_quotas (tenant,used_bytes) VALUES ('acme',$1) ON CONFLICT (tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+$1")
        .bind(orphan.len() as i64).execute(pool).await.unwrap();
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		control.receiver,
	));
	let reclaimed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
		loop {
			let blob: Option<String> = sqlx::query_scalar(
				"SELECT digest FROM core_blobs WHERE tenant='acme' AND digest=$1",
			)
			.bind(&digest)
			.fetch_optional(pool)
			.await
			.unwrap();
			if blob.is_none() {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	})
	.await
	.is_ok();
	let (status, body) = add(&c, &c.token, vec![file("new.txt", "new\n")]).await;
	owner.rollback().await.unwrap();
	control.stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
	assert!(
		reclaimed,
		"a torn intent stalled unrelated blob reclamation"
	);
	assert_eq!(status, 200, "a torn intent stalled an upload: {body}");
	assert_eq!(body["references"].as_array().unwrap().len(), 1);
}
