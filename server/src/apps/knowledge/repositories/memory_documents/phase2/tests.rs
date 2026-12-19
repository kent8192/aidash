use super::*;
use crate::apps::{
	execution::test_database::{DatabaseFixture, database},
	knowledge::repositories::recovery::FileRecovery,
};
use fences::{read_revision, withdraw};
use rstest::rstest;
use std::sync::Arc;

const TENANT: &str = "acme";
async fn setup(db: &DatabaseFixture) -> (Pool, TenancyScope) {
	let tenant = db.tenant(TENANT).await;
	let directory = db.recovery_directory.path().join("phase2");
	let external = FileRecovery::new(directory, "aidash://home".into()).unwrap();
	external.initialize(&[]).await.unwrap();
	(
		db.pool()
			.await
			.with_memory_recovery(Some(Arc::new(external))),
		tenant,
	)
}
async fn source(tx: &mut Tx) -> Result<ProvenanceRef> {
	let id = Uuid::new_v4();
	Source::objects()
		.insert_with_executor(
			&mut **tx,
			&Source {
				id,
				tenant: TENANT.into(),
				source_kind: "run".into(),
				source_key: id.to_string(),
				source_revision: 7,
				scope_kind: "personal".into(),
				status: "complete".into(),
				revocation_kind: None,
				grant_id: None,
				do_not_relearn: false,
				fence_epoch: 0,
				metadata: json!({}).into(),
			},
		)
		.await
		.map_err(FrameworkError::from)?;
	Ok(ProvenanceRef {
		source_id: id,
		source_revision: 7,
		grant_id: None,
	})
}
async fn episode(tx: &mut Tx, job: &Job, refs: Sources, text: &str) -> Result<Document> {
	let mut doc = Address {
		tenant: TENANT,
		scope: &job.scope,
		path: &DocumentPath::parse(&format!("episodes/{}.md", Uuid::new_v4()))?,
	}
	.row(DocumentKind::Episode, "example", text);
	doc.metadata =
		json!({"topic":job.path,"origin_case_id":Uuid::new_v4(),"origin_run_id":Uuid::new_v4()})
			.into();
	Document::objects()
		.insert_with_executor(&mut **tx, &doc)
		.await
		.map_err(FrameworkError::from)?;
	let snapshot = version(
		&doc,
		Audit {
			editor_kind: "dreaming",
			reason: "extraction",
			idempotency_key: "episode",
		},
	);
	Version::objects()
		.insert_with_executor(&mut **tx, &snapshot)
		.await
		.map_err(FrameworkError::from)?;
	record(tx, &doc, None, &refs).await?;
	Ok(doc)
}
async fn active(tx: &mut Tx, job: &Job) -> Result<Document> {
	let mut q = scoped_query(job);
	q.and_where(Expr::col("virtual_path").eq(job.path.as_str()))
		.and_where(Expr::col("revoked").eq(false));
	let ids = native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await?;
	documents(tx, TENANT, ids)
		.await?
		.pop()
		.ok_or(Error::Forbidden)
}
fn job(scope: MemoryScope, path: &str) -> Job {
	Job {
		scope,
		tenant: TENANT.into(),
		path: path.into(),
	}
}

#[rstest]
#[tokio::test]
async fn independent_grants_secondary_learning_and_exact_entry_reads(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let second = NodeName::derived("second");
	let mut seed = db.begin_fixture().await;
	for q in [
		Query::insert()
			.into_table("node_names")
			.columns(["name", "tenant", "created_at"])
			.from_subquery(
				Query::select()
					.expr(Expr::value(second.as_str()))
					.expr(Expr::value(TENANT))
					.expr(Expr::value(Utc::now()))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("nodes")
			.columns([
				"tenant",
				"name",
				"label",
				"is_default",
				"created_at",
				"created_by_kind",
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(TENANT))
					.expr(Expr::value(second.as_str()))
					.expr(Expr::value("Second"))
					.expr(Expr::value(false))
					.expr(Expr::value(Utc::now()))
					.expr(Expr::value("deployment_administrator"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	] {
		native::query(&q).execute(&mut *seed).await.unwrap();
	}
	seed.commit().await.unwrap();
	let personal = job(
		MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
		"private.md",
	);
	let a = job(MemoryScope::Node(NodeName::derived(TENANT)), "a.md");
	let b = job(MemoryScope::Node(second), "b.md");
	let unrelated = job(a.scope.clone(), "other.md");
	let index = job(a.scope.clone(), "INDEX.md");
	let derived = job(
		MemoryScope::Personal(PersonalOwner::Subject("bob".into())),
		"derived.md",
	);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let original = source(&mut tx).await.unwrap();
	let first = episode(&mut tx, &personal, [original].into(), "private")
		.await
		.unwrap();
	let other = source(&mut tx).await.unwrap();
	episode(&mut tx, &unrelated, [other].into(), "unrelated")
		.await
		.unwrap();
	let grant_a = Uuid::new_v4();
	for (target, grant_id) in [(&a, grant_a), (&b, Uuid::new_v4())] {
		let MemoryScope::Node(node) = &target.scope else {
			unreachable!()
		};
		Grant::objects()
			.insert_with_executor(
				&mut *tx,
				&Grant {
					id: grant_id,
					tenant: TENANT.into(),
					source: ForeignKeyField::new(),
					source_id: original.source_id,
					source_revision: 7,
					scope_kind: "node".into(),
					node: Some(node.to_string()),
					granted_by: "alice".into(),
					granted_at: Utc::now(),
					revoked_at: None,
				},
			)
			.await
			.unwrap();
		episode(
			&mut tx,
			target,
			[ProvenanceRef {
				grant_id: Some(grant_id),
				..original
			}]
			.into(),
			"shared",
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	assert_eq!(sweep(&pool).await.unwrap(), 4);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let old = active(&mut tx, &index).await.unwrap();
	let (_, mut inherited) =
		read_revision(&mut tx, TENANT, "bob", old.id, old.revision, Some("a.md"))
			.await
			.unwrap();
	assert_eq!(
		inherited,
		Sources::from([ProvenanceRef {
			grant_id: Some(grant_a),
			..original
		}])
	);
	inherited.insert(source(&mut tx).await.unwrap());
	let secondary = episode(&mut tx, &derived, inherited.clone(), "derived from A")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(sweep(&pool).await.unwrap(), 1);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let topic = active(&mut tx, &derived).await.unwrap();
	assert_eq!(sources(&mut tx, &topic).await.unwrap(), inherited);
	withdraw(
		&mut tx,
		TENANT,
		original.source_id,
		Kind::Unshare { grant_id: grant_a },
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	for doc in [old, secondary, topic] {
		assert!(matches!(
			read_revision(&mut tx, TENANT, "bob", doc.id, doc.revision, None).await,
			Err(Error::Forbidden)
		));
	}
	assert!(active(&mut tx, &a).await.is_err());
	assert!(active(&mut tx, &b).await.unwrap().body.contains("shared"));
	assert!(
		active(&mut tx, &unrelated)
			.await
			.unwrap()
			.body
			.contains("unrelated")
	);
	assert!(
		active(&mut tx, &index)
			.await
			.unwrap()
			.body
			.contains("other.md")
	);
	assert_eq!(
		read_revision(&mut tx, TENANT, "alice", first.id, 1, None)
			.await
			.unwrap()
			.0,
		"private"
	);
	let shared = active(&mut tx, &b).await.unwrap();
	withdraw(
		&mut tx,
		TENANT,
		original.source_id,
		Kind::AccessLoss {
			subject: "bob".into(),
		},
	)
	.await
	.unwrap();
	assert!(
		read_revision(&mut tx, TENANT, "bob", shared.id, shared.revision, None)
			.await
			.is_err()
	);
	assert!(
		read_revision(&mut tx, TENANT, "carol", shared.id, shared.revision, None)
			.await
			.is_ok()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn optimistic_retry_rebuild_preserves_confirmation_and_restore_fails_closed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let target = job(
		MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
		"release.md",
	);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let gone = source(&mut tx).await.unwrap();
	let kept = source(&mut tx).await.unwrap();
	let erased = episode(&mut tx, &target, [gone].into(), "obsolete")
		.await
		.unwrap();
	episode(&mut tx, &target, [kept].into(), "release")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	sweep(&pool).await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut stale = gather(&mut tx, &target).await.unwrap();
	let mut doc = active(&mut tx, &target).await.unwrap();
	let mut amendment = Amendment {
		id: Uuid::new_v4(),
		tenant: TENANT.into(),
		document: ForeignKeyField::new(),
		document_id: doc.id,
		stable_section_id: "release".into(),
		exact_wording: "do not release".into(),
		applicability: "until signed  twice".into(),
		author_subject: "alice".into(),
		confirmed_by: "alice".into(),
		confirmed_at: Utc::now(),
		superseded_by: None,
		cleared_at: None,
		cleared_by: None,
		inherited_provenance: vec![kept].into(),
		erased_at: None,
	};
	Amendment::objects()
		.insert_with_executor(&mut *tx, &amendment)
		.await
		.unwrap();
	amendment.id = Uuid::new_v4();
	amendment.stable_section_id = "obsolete".into();
	amendment.exact_wording = "withdraw this".into();
	amendment.inherited_provenance = vec![gone].into();
	Amendment::objects()
		.insert_with_executor(&mut *tx, &amendment)
		.await
		.unwrap();
	doc.revision += 1;
	Document::objects()
		.save_with_executor(&mut *tx, &doc)
		.await
		.unwrap();
	record(&mut tx, &doc, None, &[kept, gone].into())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let pages = std::mem::take(&mut stale.signal).consolidate();
	assert!(matches!(
		publish::commit(&mut tx, &target, stale, pages)
			.await
			.unwrap(),
		Attempt::Changed
	));
	tx.rollback().await.unwrap();
	sweep(&pool).await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut flight = gather(&mut tx, &target).await.unwrap();
	let prior = active(&mut tx, &target).await.unwrap();
	assert!(prior.body.contains("Contradicted") && prior.body.contains("withdraw this"));
	tx.commit().await.unwrap();
	pool.scoped(&tenant, async |tx| {
		withdraw(tx, TENANT, gone.source_id, Kind::Erasure).await
	})
	.await
	.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let pages = std::mem::take(&mut flight.signal).consolidate();
	assert!(matches!(
		publish::commit(&mut tx, &target, flight, pages)
			.await
			.unwrap(),
		Attempt::Withdrawn
	));
	assert!(active(&mut tx, &target).await.is_err());
	assert!(
		Version::objects()
			.filter(Version::field_document_id().eq(erased.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	let wiped = Amendment::objects()
		.filter(Amendment::field_id().eq(amendment.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(
		wiped.erased_at.is_some()
			&& wiped.exact_wording.is_empty()
			&& wiped.applicability.is_empty()
	);
	tx.commit().await.unwrap();
	sweep(&pool).await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let regenerated = active(&mut tx, &target).await.unwrap();
	assert!(
		regenerated.body.contains("do not release")
			&& regenerated.body.contains("until signed  twice")
	);
	assert!(!regenerated.body.contains("obsolete") && !regenerated.body.contains("withdraw this"));
	assert_eq!(sources(&mut tx, &regenerated).await.unwrap(), [kept].into());
	// Roll the SQL transaction back after the durable external write. This is
	// the same database image as restoring the backup taken before deletion.
	withdraw(&mut tx, TENANT, kept.source_id, Kind::Deletion)
		.await
		.unwrap();
	tx.rollback().await.unwrap();
	let mut restored = pool.begin(&tenant).await.unwrap();
	assert!(active(&mut restored, &target).await.is_ok());
	assert!(matches!(
		read_revision(
			&mut restored,
			TENANT,
			"alice",
			regenerated.id,
			regenerated.revision,
			None
		)
		.await,
		Err(Error::Forbidden)
	));
}

#[rstest]
#[tokio::test]
async fn tenant_scope_synthesizes_and_erased_index_notes_keep_rebuild_marker(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let target = job(MemoryScope::Tenant, "tenant.md");
	let index = job(MemoryScope::Tenant, "INDEX.md");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let kept = source(&mut tx).await.unwrap();
	let gone = source(&mut tx).await.unwrap();
	episode(&mut tx, &target, [kept].into(), "tenant convention")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(sweep(&pool).await.unwrap(), 1);
	let mut tx = pool.begin(&tenant).await.unwrap();
	assert!(
		active(&mut tx, &target)
			.await
			.unwrap()
			.body
			.contains("tenant convention")
	);
	assert!(
		active(&mut tx, &index)
			.await
			.unwrap()
			.body
			.contains("tenant.md")
	);
	let mut notes = Address {
		tenant: TENANT,
		scope: &MemoryScope::Tenant,
		path: &DocumentPath::parse("indexes/notes.md").unwrap(),
	}
	.row(DocumentKind::Index, "Notes", "erased note");
	notes.metadata = json!({"topic": "index-notes/notes.md", "rebuild": true}).into();
	Document::objects()
		.insert_with_executor(&mut *tx, &notes)
		.await
		.unwrap();
	record(&mut tx, &notes, None, &[gone].into()).await.unwrap();
	withdraw(&mut tx, TENANT, gone.source_id, Kind::Erasure)
		.await
		.unwrap();
	let wiped = documents(&mut tx, TENANT, vec![notes.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(
		wiped.revoked
			&& wiped.body.is_empty()
			&& wiped.metadata.0["topic"] == "index-notes/notes.md"
			&& wiped.metadata.0["rebuild"] == true
	);
	tx.commit().await.unwrap();
	assert_eq!(sweep(&pool).await.unwrap(), 1);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let settled = documents(&mut tx, TENANT, vec![notes.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(settled.metadata.0["rebuild"], false);
	assert!(
		active(&mut tx, &target)
			.await
			.unwrap()
			.body
			.contains("tenant convention")
	);
}
