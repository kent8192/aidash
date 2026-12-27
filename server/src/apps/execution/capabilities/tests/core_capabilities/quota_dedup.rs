use super::reference_set_tests::{add, file};
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

#[rstest::rstest]
#[tokio::test]
async fn concurrent_same_digest_reservations_do_not_double_count_retained_capacity(
	#[future] capability_fixture: CoreFixture,
) {
	let mut c = Box::pin(capability_fixture).await;
	let used: i64 = sqlx::query_scalar("SELECT used_bytes FROM core_quotas WHERE tenant='acme'")
		.fetch_optional(c.f.store.pool.fixture_driver())
		.await
		.unwrap()
		.unwrap_or(0);
	let limit = used as u64 + 10;
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.working_bytes = limit;
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	c.app.context.set_singleton(c.f.clone());
	let pool = c.f.store.pool.fixture_driver();
	// A Deployment Administrator limits the Tenant's storage (#1168).
	sqlx::query(
		"INSERT INTO core_capacity_limits (tenant, retained_bytes, revision) VALUES ('acme', $1, 1)",
	)
	.bind(limit as i64)
	.execute(pool)
	.await
	.unwrap();
	let prior = b"used!";
	fixture_blob(
		pool,
		&c.root,
		&aidash_server::capabilities::objects::digest(prior),
		prior,
	)
	.await;
	sqlx::query("INSERT INTO core_quotas (tenant,used_bytes) VALUES ('acme',5) ON CONFLICT (tenant) DO UPDATE SET used_bytes=core_quotas.used_bytes+5")
        .execute(pool).await.unwrap();
	let other = Uuid::new_v4();
	let digest = aidash_server::capabilities::objects::digest(b"abc\n");
	sqlx::query(
		"INSERT INTO core_blob_uploads (id,tenant,size,digest,purpose,storage_generation) VALUES ($1,'acme',4,$2,'object',7)",
	)
	.bind(other)
	.bind(&digest)
	.execute(pool)
	.await
	.unwrap();
	let mut owner =
		c.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let key = format!("core-object:{other}");
	aidash_server::database::lock_order::advisory_xact(
		&mut *owner,
		aidash_server::database::lock_order::LockResource::AdvisoryCapabilityObject,
		aidash_server::database::lock_order::LockKey::Uuid(other),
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
	let (status, result) = add(&c, &c.token, vec![file("same.txt", "abc\n")]).await;
	owner.rollback().await.unwrap();
	c.close().await;
	assert_eq!(
		status, 200,
		"identical in-flight content must fit retained capacity: {result}"
	);
	assert_eq!(result["references"].as_array().unwrap().len(), 1);
}
