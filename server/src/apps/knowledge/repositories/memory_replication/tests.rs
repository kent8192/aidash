use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::knowledge::repositories::memory_documents::{self as docs, Address, Audit};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::memory::documents::{DocumentKind, DocumentPath, MemoryScope, PersonalOwner};
use aidash_domain::nodes::NodeName;
use chrono::Duration;
use rstest::rstest;
use serde_json::json;

const AUDIT: Audit<'static> = Audit {
	editor_kind: "host",
	reason: "replication test",
	idempotency_key: "replication-test",
};

async fn insert_source(
	db: &DatabaseFixture,
	scope: &TenancyScope,
	id: Uuid,
	key: &str,
	source_cell: Option<&str>,
) {
	let mut tx = db.begin_in(scope).await;
	let sql = Query::insert()
		.into_table(Alias::new("memory_sources"))
		.columns(
			[
				"tenant",
				"id",
				"source_kind",
				"source_key",
				"source_revision",
				"scope_kind",
				"status",
				"do_not_relearn",
				"fence_epoch",
				"source_cell",
				"metadata",
			]
			.map(Alias::new),
		)
		.values_panic([
			Expr::value("acme"),
			Expr::value(id),
			Expr::value("run"),
			Expr::value(key),
			Expr::value(1_i64),
			Expr::value("personal"),
			Expr::value("complete"),
			Expr::value(false),
			Expr::value(0_i64),
			Expr::value(source_cell.map(str::to_owned)),
			Expr::value(json!({})),
		])
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
}

async fn insert_grant(db: &DatabaseFixture, scope: &TenancyScope, grant_id: Uuid, source_id: Uuid) {
	let mut tx = db.begin_in(scope).await;
	let sql = Query::insert()
		.into_table(Alias::new("memory_sharing_grants"))
		.columns(
			[
				"tenant",
				"id",
				"source_id",
				"source_revision",
				"scope_kind",
				"granted_by",
				"granted_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			Expr::value("acme"),
			Expr::value(grant_id),
			Expr::value(source_id),
			Expr::value(1_i64),
			Expr::value("tenant"),
			Expr::value("alice"),
			Expr::value(Utc::now()),
		])
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
}

async fn link_doc_source(
	db: &DatabaseFixture,
	scope: &TenancyScope,
	doc_id: Uuid,
	source_id: Uuid,
	grant_id: Option<Uuid>,
) {
	let mut tx = db.begin_in(scope).await;
	let sql = Query::insert()
		.into_table(Alias::new("memory_document_sources"))
		.columns(
			[
				"tenant",
				"id",
				"document_id",
				"document_revision",
				"source_id",
				"source_revision",
				"grant_id",
			]
			.map(Alias::new),
		)
		.values_panic([
			Expr::value("acme"),
			Expr::value(Uuid::new_v4()),
			Expr::value(doc_id),
			Expr::value(1_i64),
			Expr::value(source_id),
			Expr::value(1_i64),
			Expr::value(grant_id),
		])
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
}

async fn check_fresh(db: &DatabaseFixture, scope: &TenancyScope, doc_id: Uuid) -> Result<()> {
	let mut tx = db.begin_in(scope).await;
	let res = verify_replica_freshness(&mut *tx, "acme", doc_id, 1).await;
	tx.commit().await?;
	res
}

async fn doc_revoked(db: &DatabaseFixture, scope: &TenancyScope, doc_id: Uuid) -> Option<bool> {
	let mut tx = db.begin_in(scope).await;
	let sql = select("memory_documents", "acme")
		.column(Alias::new("revoked"))
		.and_where(Expr::col("id").eq(Expr::value(doc_id)))
		.to_string(PostgresQueryBuilder);
	let value = native::query_scalar::<bool>(&sql)
		.scalar_optional(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	value
}

#[rstest]
#[tokio::test]
async fn three_cell_replication_preserves_source_age_and_fails_closed(
	#[future] database: DatabaseFixture,
	#[future]
	#[from(database)]
	home: DatabaseFixture,
	#[future]
	#[from(database)]
	reader: DatabaseFixture,
) {
	let source = database.await;
	let home = home.await;
	let reader = reader.await;
	let scope = source.tenant("acme").await;
	home.tenant("acme").await;
	reader.tenant("acme").await;
	let source_pool = source.pool().await;
	let home_pool = home.pool().await;
	let reader_pool = reader.pool().await;

	let tenant_topic_path = DocumentPath::parse("ops/guide.md").unwrap();
	let personal_index_path = DocumentPath::parse("INDEX.md").unwrap();
	let episode_path = DocumentPath::parse("episodes/e1.md").unwrap();
	let node_topic_path = DocumentPath::parse("node/local.md").unwrap();
	let personal_scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let node_scope = MemoryScope::Node(NodeName::derived("acme"));

	let (tenant_topic, personal_index, episode, node_topic) = home_pool
		.atomic(&scope, async |tx| {
			let t = Address {
				tenant: "acme",
				scope: &MemoryScope::Tenant,
				path: &tenant_topic_path,
			}
			.create(tx, DocumentKind::Topic, "Guide", "body", AUDIT)
			.await?;
			let p = Address {
				tenant: "acme",
				scope: &personal_scope,
				path: &personal_index_path,
			}
			.create(tx, DocumentKind::Index, "Index", "entry", AUDIT)
			.await?;
			let e = Address {
				tenant: "acme",
				scope: &MemoryScope::Tenant,
				path: &episode_path,
			}
			.create(tx, DocumentKind::Episode, "Ep", "raw", AUDIT)
			.await?;
			let n = Address {
				tenant: "acme",
				scope: &node_scope,
				path: &node_topic_path,
			}
			.create(tx, DocumentKind::Topic, "Local", "node", AUDIT)
			.await?;
			Ok((t.id, p.id, e.id, n.id))
		})
		.await
		.unwrap();

	let source_id = Uuid::new_v4();
	insert_source(&source, &scope, source_id, "src-1", None).await;
	insert_source(&home, &scope, source_id, "src-1", Some("source")).await;
	link_doc_source(&home, &scope, tenant_topic, source_id, None).await;

	// Before Home refreshes from Source, pull fails closed for the sourced topic
	// while still replicating the Home-local Personal INDEX.
	let initial = pull(&home_pool, "home", &reader_pool, "reader", "acme").await;
	assert!(matches!(initial, Err(Error::Unavailable(_))));
	assert!(matches!(
		check_fresh(&reader, &scope, tenant_topic).await,
		Err(Error::Unavailable(_))
	));
	assert!(check_fresh(&reader, &scope, personal_index).await.is_ok());
	assert_eq!(doc_revoked(&reader, &scope, episode).await, None);
	assert_eq!(doc_revoked(&reader, &scope, node_topic).await, None);

	assert_eq!(
		source_cells(&home_pool, "acme").await.unwrap(),
		vec!["source".to_owned()]
	);
	refresh_sources(&home_pool, "home", "acme", "source", &source_pool)
		.await
		.unwrap();
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	assert!(check_fresh(&reader, &scope, tenant_topic).await.is_ok());

	// Replicated documents reject direct mutation/revocation on member Cells.
	let mut_err = reader_pool
		.atomic(&scope, async |tx| {
			let doc = Address {
				tenant: "acme",
				scope: &MemoryScope::Tenant,
				path: &tenant_topic_path,
			}
			.load(tx)
			.await?
			.unwrap();
			assert!(doc.replica_generation.is_some());
			docs::revoke(tx, &doc).await
		})
		.await;
	assert!(matches!(mut_err, Err(Error::Forbidden)));

	// Disconnecting Source beyond the staleness window cannot be masked by a
	// healthy Home heartbeat.
	let expired = Utc::now() - Duration::seconds(181);
	let mut tx = home.begin_in(&scope).await;
	native::query(
		&Query::update()
			.table(Alias::new("memory_cell_watermarks"))
			.value("verified_at", expired)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = reader.begin_in(&scope).await;
	let before_mark: DateTime<Utc> = native::query_scalar(
		&select("memory_cell_watermarks", "acme")
			.column(Alias::new("verified_at"))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		pull(&home_pool, "home", &reader_pool, "reader", "acme").await,
		Err(Error::Unavailable(_))
	));
	let mut tx = reader.begin_in(&scope).await;
	let after_mark: DateTime<Utc> = native::query_scalar(
		&select("memory_cell_watermarks", "acme")
			.column(Alias::new("verified_at"))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(after_mark, before_mark);
	native::query(
		&Query::update()
			.table(Alias::new("memory_cell_watermarks"))
			.value("verified_at", expired)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("source_id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		check_fresh(&reader, &scope, tenant_topic).await,
		Err(Error::Unavailable(_))
	));

	// Dropping the replica state side table never makes the copy canonical.
	let mut tx = reader.begin_in(&scope).await;
	native::query(
		&Query::delete()
			.from_table(Alias::new("memory_replica_states"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("document_id").eq(Expr::value(personal_index)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		check_fresh(&reader, &scope, personal_index).await,
		Err(Error::Unavailable(_))
	));
}

#[rstest]
#[tokio::test]
async fn revocation_move_and_restore_fences_prevent_resurrection(
	#[future] database: DatabaseFixture,
	#[future]
	#[from(database)]
	home: DatabaseFixture,
	#[future]
	#[from(database)]
	reader: DatabaseFixture,
) {
	let source = database.await;
	let home = home.await;
	let reader = reader.await;
	let scope = source.tenant("acme").await;
	home.tenant("acme").await;
	reader.tenant("acme").await;
	let source_pool = source.pool().await;
	let home_pool = home.pool().await;
	let reader_pool = reader.pool().await;

	let source_id = Uuid::new_v4();
	let grant_a = Uuid::new_v4();
	let grant_b = Uuid::new_v4();
	insert_source(&source, &scope, source_id, "shared", None).await;
	insert_grant(&source, &scope, grant_a, source_id).await;
	insert_grant(&source, &scope, grant_b, source_id).await;
	insert_source(&home, &scope, source_id, "shared", Some("source")).await;
	insert_grant(&home, &scope, grant_a, source_id).await;
	insert_grant(&home, &scope, grant_b, source_id).await;

	let (doc_a, doc_b, personal_doc) = home_pool
		.atomic(&scope, async |tx| {
			let a = Address {
				tenant: "acme",
				scope: &MemoryScope::Tenant,
				path: &DocumentPath::parse("grants/a.md").unwrap(),
			}
			.create(tx, DocumentKind::Topic, "A", "grant a", AUDIT)
			.await?;
			let b = Address {
				tenant: "acme",
				scope: &MemoryScope::Tenant,
				path: &DocumentPath::parse("grants/b.md").unwrap(),
			}
			.create(tx, DocumentKind::Topic, "B", "grant b", AUDIT)
			.await?;
			let p = Address {
				tenant: "acme",
				scope: &MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
				path: &DocumentPath::parse("personal/p.md").unwrap(),
			}
			.create(tx, DocumentKind::Topic, "P", "personal", AUDIT)
			.await?;
			Ok((a.id, b.id, p.id))
		})
		.await
		.unwrap();

	link_doc_source(&home, &scope, doc_a, source_id, Some(grant_a)).await;
	link_doc_source(&home, &scope, doc_b, source_id, Some(grant_b)).await;
	link_doc_source(&home, &scope, personal_doc, source_id, None).await;

	refresh_sources(&home_pool, "home", "acme", "source", &source_pool)
		.await
		.unwrap();
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	for id in [doc_a, doc_b, personal_doc] {
		assert!(check_fresh(&reader, &scope, id).await.is_ok());
	}

	// Node-move invalidation fences replicas immediately until re-sync.
	let mut tx = reader.begin_in(&scope).await;
	invalidate(&mut *tx, "acme").await.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		check_fresh(&reader, &scope, doc_a).await,
		Err(Error::Unavailable(_))
	));
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	assert!(check_fresh(&reader, &scope, doc_a).await.is_ok());

	// 1. Unshare revokes only grant_a, preserving grant_b and personal_doc.
	let mut tx = source.begin_in(&scope).await;
	native::query(
		&Query::update()
			.table(Alias::new("memory_sharing_grants"))
			.value("revoked_at", Utc::now())
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq(Expr::value(grant_a)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_sources"))
			.value("fence_epoch", 1_i64)
			.value("revocation_kind", "unshare")
			.value("grant_id", Expr::value(grant_a))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_revocation_fences"))
			.columns(
				[
					"tenant",
					"id",
					"source_id",
					"source_revision",
					"revocation_kind",
					"grant_id",
					"subject",
					"fence_epoch",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(Uuid::new_v4()),
				Expr::value(source_id),
				Expr::value(1_i64),
				Expr::value("unshare"),
				Expr::value(Some(grant_a)),
				Expr::value(Option::<String>::None),
				Expr::value(1_i64),
				Expr::value(Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	refresh_sources(&home_pool, "home", "acme", "source", &source_pool)
		.await
		.unwrap();
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	assert_eq!(doc_revoked(&home, &scope, doc_a).await, Some(true));
	assert_eq!(doc_revoked(&reader, &scope, doc_a).await, Some(true));
	assert_eq!(doc_revoked(&reader, &scope, doc_b).await, Some(false));
	assert_eq!(
		doc_revoked(&reader, &scope, personal_doc).await,
		Some(false)
	);
	assert!(check_fresh(&reader, &scope, doc_b).await.is_ok());

	// 2. Access loss imports the subject fence while keeping docs readable for others.
	let mut tx = source.begin_in(&scope).await;
	native::query(
		&Query::update()
			.table(Alias::new("memory_sources"))
			.value("fence_epoch", 2_i64)
			.value("revocation_kind", "access_loss")
			.value("grant_id", Expr::value(Option::<Uuid>::None))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_revocation_fences"))
			.columns(
				[
					"tenant",
					"id",
					"source_id",
					"source_revision",
					"revocation_kind",
					"grant_id",
					"subject",
					"fence_epoch",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(Uuid::new_v4()),
				Expr::value(source_id),
				Expr::value(1_i64),
				Expr::value("access_loss"),
				Expr::value(Option::<Uuid>::None),
				Expr::value(Some("bob".to_owned())),
				Expr::value(2_i64),
				Expr::value(Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	refresh_sources(&home_pool, "home", "acme", "source", &source_pool)
		.await
		.unwrap();
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	assert_eq!(doc_revoked(&reader, &scope, doc_b).await, Some(false));
	assert!(check_fresh(&reader, &scope, doc_b).await.is_ok());

	// 3. Global deletion sets do_not_relearn and revokes all derived docs.
	let mut tx = source.begin_in(&scope).await;
	native::query(
		&Query::update()
			.table(Alias::new("memory_sources"))
			.value("fence_epoch", 3_i64)
			.value("status", "revoked")
			.value("revocation_kind", "deletion")
			.value("grant_id", Expr::value(Option::<Uuid>::None))
			.value("do_not_relearn", true)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_revocation_fences"))
			.columns(
				[
					"tenant",
					"id",
					"source_id",
					"source_revision",
					"revocation_kind",
					"grant_id",
					"subject",
					"fence_epoch",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(Uuid::new_v4()),
				Expr::value(source_id),
				Expr::value(1_i64),
				Expr::value("deletion"),
				Expr::value(Option::<Uuid>::None),
				Expr::value(Option::<String>::None),
				Expr::value(3_i64),
				Expr::value(Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	refresh_sources(&home_pool, "home", "acme", "source", &source_pool)
		.await
		.unwrap();
	pull(&home_pool, "home", &reader_pool, "reader", "acme")
		.await
		.unwrap();
	assert_eq!(doc_revoked(&home, &scope, doc_b).await, Some(true));
	assert_eq!(doc_revoked(&reader, &scope, doc_b).await, Some(true));
	assert_eq!(doc_revoked(&reader, &scope, personal_doc).await, Some(true));

	// 4. Backup restore regression on Source is rejected; fences never rewind.
	let mut tx = source.begin_in(&scope).await;
	native::query(
		&Query::update()
			.table(Alias::new("memory_sources"))
			.value("fence_epoch", 0_i64)
			.value("status", "complete")
			.value("revocation_kind", Expr::value(Option::<String>::None))
			.value("do_not_relearn", false)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		refresh_sources(&home_pool, "home", "acme", "source", &source_pool).await,
		Err(Error::Unavailable(_))
	));
	let mut tx = home.begin_in(&scope).await;
	let row = native::query(
		&select("memory_sources", "acme")
			.columns(["fence_epoch", "do_not_relearn"].map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(source_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(row.try_get::<i64>("fence_epoch").unwrap(), 3);
	assert!(row.try_get::<bool>("do_not_relearn").unwrap());
	tx.commit().await.unwrap();
	// A fence table ahead of memory_sources.fence_epoch also fails closed.
	let mut tx = reader.begin_in(&scope).await;
	let fresh_doc = Uuid::new_v4();
	let fenced_src = Uuid::new_v4();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_sources"))
			.columns(
				[
					"tenant",
					"id",
					"source_kind",
					"source_key",
					"source_revision",
					"scope_kind",
					"status",
					"do_not_relearn",
					"fence_epoch",
					"source_cell",
					"metadata",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(fenced_src),
				Expr::value("run"),
				Expr::value("fenced"),
				Expr::value(1_i64),
				Expr::value("personal"),
				Expr::value("complete"),
				Expr::value(false),
				Expr::value(0_i64),
				Expr::value("source"),
				Expr::value(json!({})),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_revocation_fences"))
			.columns(
				[
					"tenant",
					"id",
					"source_id",
					"source_revision",
					"revocation_kind",
					"grant_id",
					"subject",
					"fence_epoch",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(Uuid::new_v4()),
				Expr::value(fenced_src),
				Expr::value(1_i64),
				Expr::value("access_loss"),
				Expr::value(Option::<Uuid>::None),
				Expr::value(Some("eve".to_owned())),
				Expr::value(4_i64),
				Expr::value(Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	let now = Utc::now();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_documents"))
			.columns(
				[
					"tenant",
					"id",
					"scope_kind",
					"virtual_path",
					"doc_kind",
					"title",
					"body",
					"maturity",
					"verification",
					"revision",
					"revoked",
					"metadata",
					"created_at",
					"updated_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(fresh_doc),
				Expr::value("tenant"),
				Expr::value("fenced/doc.md"),
				Expr::value("topic"),
				Expr::value("Fenced"),
				Expr::value("body"),
				Expr::value("pattern"),
				Expr::value("unverified"),
				Expr::value(1_i64),
				Expr::value(false),
				Expr::value(json!({})),
				Expr::value(now),
				Expr::value(now),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_document_sources"))
			.columns(
				[
					"tenant",
					"id",
					"document_id",
					"document_revision",
					"source_id",
					"source_revision",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value("acme"),
				Expr::value(Uuid::new_v4()),
				Expr::value(fresh_doc),
				Expr::value(1_i64),
				Expr::value(fenced_src),
				Expr::value(1_i64),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(matches!(
		check_fresh(&reader, &scope, fresh_doc).await,
		Err(Error::Unavailable(_))
	));
}
