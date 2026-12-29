use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::query::{Alias, Expr, OnConflict, PostgresQueryBuilder, Query};

#[rstest::rstest]
#[tokio::test]
async fn locked_blob_does_not_stop_reclamation_of_other_blobs(
	#[future] capability_fixture: CoreFixture,
	#[from(worker_control)] control: WorkerControl,
) {
	let c = Box::pin(capability_fixture).await;
	let first = b"locked garbage";
	let second = b"other garbage";
	let first_digest = aidash_server::capabilities::objects::digest(first);
	let second_digest = aidash_server::capabilities::objects::digest(second);
	let pool = c.f.store.pool.fixture_driver();
	fixture_blob(pool, &c.root, &first_digest, first).await;
	fixture_blob(pool, &c.root, &second_digest, second).await;
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("core_quotas"))
			.columns([Alias::new("tenant")])
			.values(vec!["acme".into()])
			.unwrap()
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		&Query::update()
			.table(Alias::new("core_quotas"))
			.value_expr(
				Alias::new("used_bytes"),
				Expr::col(Alias::new("used_bytes"))
					.add(Expr::value((first.len() + second.len()) as i64)),
			)
			.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	let _owner = pool.begin().await.unwrap();
	let mut owner =
		c.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *owner,
		aidash_server::database::lock_order::LockResource::CoreBlobs,
		vec![aidash_server::database::lock_order::LockKey::Text(format!(
			"acme:{first_digest}"
		))],
		aidash_server::database::lock_order::LockMode::KeyShare,
		None,
		Query::select()
			.column(Alias::new("digest"))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
			.and_where(Expr::col(Alias::new("digest")).eq(first_digest.as_str()))
			.to_owned(),
	)
	.await
	.unwrap();
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		control.receiver,
	));
	let progressed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
		loop {
			let exists: Option<String> = sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("digest"))
					.from(Alias::new("core_blobs"))
					.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
					.and_where(Expr::col(Alias::new("digest")).eq(second_digest.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(pool)
			.await
			.unwrap();
			if exists.is_none() {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	})
	.await
	.is_ok();
	owner.rollback().await.unwrap();
	control.stop.send(true).unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), worker)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	c.close().await;
	assert!(
		progressed,
		"a publisher-locked blob prevented other garbage collection"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn recovering_an_orphan_preserves_another_writers_uncatalogued_bytes(
	#[future] capability_fixture: CoreFixture,
	worker_control: WorkerControl,
) {
	use reinhardt::query::SimpleExpr;
	let c = Box::pin(capability_fixture).await;
	let pool = c.f.store.pool.fixture_driver();
	let bytes = b"verified but not yet published";
	let hash = aidash_server::capabilities::objects::digest(bytes);
	let path = super::lifecycle_tests::blob_path(&c, &hash);
	tokio::fs::create_dir_all(path.parent().unwrap())
		.await
		.unwrap();
	tokio::fs::write(&path, bytes).await.unwrap();
	let live = Uuid::new_v4();
	let dead = Uuid::new_v4();
	let mut owner =
		c.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let key = format!("core-object:{live}");
	aidash_server::database::lock_order::advisory_xact(
		&mut *owner,
		aidash_server::database::lock_order::LockResource::AdvisoryCapabilityObject,
		aidash_server::database::lock_order::LockKey::Uuid(live),
		vec![SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![Expr::value(key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await
	.unwrap();
	for id in [live, dead] {
		sqlx::query(
			&Query::insert()
				.into_table("core_blob_uploads")
				.columns([
					"id",
					"tenant",
					"size",
					"digest",
					"purpose",
					"storage_generation",
				])
				.values_panic([
					reinhardt::query::Value::from(id),
					"acme".into(),
					(bytes.len() as i64).into(),
					hash.clone().into(),
					"object".into(),
					1_i64.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(pool)
		.await
		.unwrap();
	}
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		worker_control.receiver,
	));
	let swept = tokio::time::timeout(std::time::Duration::from_secs(12), async {
		loop {
			let dead_exists: Option<Uuid> = sqlx::query_scalar(
				&Query::select()
					.column("id")
					.from("core_blob_uploads")
					.and_where(Expr::col("id").eq(Expr::value(dead)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(pool)
			.await
			.unwrap();
			if dead_exists.is_none() {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await;
	worker_control.stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	let remaining = tokio::fs::read(path).await;
	let owners: Vec<Uuid> = sqlx::query_scalar(
		&Query::select()
			.column("id")
			.from("core_blob_uploads")
			.and_where(Expr::col("digest").eq(hash))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(pool)
	.await
	.unwrap();
	owner.rollback().await.unwrap();
	c.close().await;
	swept.expect("the stopped writer was never reaped");
	assert_eq!(owners, [live]);
	assert_eq!(
		remaining.expect("GC deleted the live writer's bytes"),
		bytes
	);
}
