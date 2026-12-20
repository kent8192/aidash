use super::*;
use crate::apps::{
	execution::test_database::{DatabaseFixture, database},
	knowledge::repositories::recovery::FileRecovery,
};
use candidates::distill_tenant;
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
			.unwrap()
			.0,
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
			.unwrap()
			.0,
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

async fn add_node(db: &DatabaseFixture, node: &NodeName, label: &str) {
	let mut seed = db.begin_fixture().await;
	for q in [
		Query::insert()
			.into_table("node_names")
			.columns(["name", "tenant", "created_at"])
			.from_subquery(
				Query::select()
					.expr(Expr::value(node.as_str()))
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
					.expr(Expr::value(node.as_str()))
					.expr(Expr::value(label))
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
}

async fn seed_authorization_bundle(tx: &mut Tx) {
	native::query(
		&Query::insert()
			.into_table("authorization_bundles")
			.columns(["tenant", "revision", "document"])
			.from_subquery(
				Query::select()
					.expr(Expr::value(TENANT))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(json!({"subjects": {}, "policies": []})))
					.to_owned(),
			)
			.on_conflict(
				reinhardt::query::OnConflict::column("tenant")
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await
	.unwrap();
}

async fn enable_tenant_dreaming(tx: &mut Tx) {
	native::query(
		&Query::insert()
			.into_table("memory_dreaming_routes")
			.columns([
				"id",
				"tenant",
				"owner",
				"revision",
				"enabled",
				"daily_calls",
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(TENANT))
					.expr(Expr::value("tenant"))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(true))
					.expr(Expr::value(32_i64))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await
	.unwrap();
}

async fn typed_source(tx: &mut Tx, scope_kind: &str, restricted: bool) -> Result<ProvenanceRef> {
	let id = Uuid::new_v4();
	Source::objects()
		.insert_with_executor(
			&mut **tx,
			&Source {
				id,
				tenant: TENANT.into(),
				source_kind: "run".into(),
				source_key: id.to_string(),
				source_revision: 1,
				scope_kind: scope_kind.into(),
				status: "complete".into(),
				revocation_kind: None,
				grant_id: None,
				do_not_relearn: false,
				fence_epoch: 0,
				metadata: json!({"third_party_restricted": restricted}).into(),
			},
		)
		.await
		.map_err(FrameworkError::from)?;
	Ok(ProvenanceRef {
		source_id: id,
		source_revision: 1,
		grant_id: None,
	})
}

async fn sharing_grant(
	tx: &mut Tx,
	src: ProvenanceRef,
	scope_kind: &str,
	node: Option<&NodeName>,
) -> Result<ProvenanceRef> {
	let grant_id = Uuid::new_v4();
	Grant::objects()
		.insert_with_executor(
			&mut **tx,
			&Grant {
				id: grant_id,
				tenant: TENANT.into(),
				source: ForeignKeyField::new(),
				source_id: src.source_id,
				source_revision: src.source_revision,
				scope_kind: scope_kind.into(),
				node: node.map(|n| n.as_str().to_owned()),
				granted_by: "alice".into(),
				granted_at: Utc::now(),
				revoked_at: None,
			},
		)
		.await
		.map_err(FrameworkError::from)?;
	Ok(ProvenanceRef {
		source_id: src.source_id,
		source_revision: src.source_revision,
		grant_id: Some(grant_id),
	})
}

#[rstest]
#[tokio::test]
async fn tenant_dreaming_respects_opt_in_disabled(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let node_a = NodeName::derived("acme");
	let node_b = NodeName::derived("beta");
	add_node(&db, &node_b, "Beta").await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let src_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_b = typed_source(&mut tx, "node", false).await.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a), "topics/release.md"),
		[src_a].into(),
		"Procedure: 1. Run checks. 2. Tag release.",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b), "topics/release.md"),
		[src_b].into(),
		"Procedure: 1. Run checks. 2. Tag release.",
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let outcome = distill_tenant(&pool, TENANT).await.unwrap();
	assert!(outcome.skipped_disabled);
	assert_eq!(outcome.distilled_topics, 0);
	assert_eq!(outcome.drafted_candidates, 0);

	// sweep_tenant must not distill Node documents into Tenant while disabled.
	sweep_tenant(&pool, TENANT).await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	assert!(
		active(&mut tx, &job(MemoryScope::Tenant, "topics/release.md"))
			.await
			.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn multi_node_tenant_dreaming_excludes_leaks_and_separates_maturity_from_verified(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let node_a = NodeName::derived("acme");
	let node_b = NodeName::derived("beta");
	add_node(&db, &node_b, "Beta").await;

	let mut tx = pool.begin(&tenant).await.unwrap();
	seed_authorization_bundle(&mut tx).await;
	enable_tenant_dreaming(&mut tx).await;
	let src_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_b = typed_source(&mut tx, "node", false).await.unwrap();
	let src_promoted_base = typed_source(&mut tx, "personal", false).await.unwrap();
	let src_promoted = sharing_grant(&mut tx, src_promoted_base, "tenant", None)
		.await
		.unwrap();
	let src_personal = typed_source(&mut tx, "personal", false).await.unwrap();
	let src_node_only_base = typed_source(&mut tx, "personal", false).await.unwrap();
	let src_node_only = sharing_grant(&mut tx, src_node_only_base, "node", Some(&node_a))
		.await
		.unwrap();
	let src_restricted = typed_source(&mut tx, "node", true).await.unwrap();

	let topic_path = "topics/release.md";
	let rule = "Procedure: 1. Run checks. 2. Tag release.";
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), topic_path),
		[src_a].into(),
		rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), topic_path),
		[src_b].into(),
		rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Tenant, topic_path),
		[src_promoted].into(),
		"Tenant promoted release note",
	)
	.await
	.unwrap();
	// Excluded sources: unshared Personal, Node-only grant, third-party restricted.
	episode(
		&mut tx,
		&job(
			MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			topic_path,
		),
		[src_personal].into(),
		"SECRET_PERSONAL_DO_NOT_LEAK",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), topic_path),
		[src_node_only].into(),
		"SECRET_NODE_ONLY_GRANT_DO_NOT_LEAK",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), topic_path),
		[src_restricted].into(),
		"SECRET_RESTRICTED_HR_DO_NOT_LEAK",
	)
	.await
	.unwrap();
	// Node-level Verified amendment must NEVER auto-verify Tenant scope.
	let mut node_topic = Address {
		tenant: TENANT,
		scope: &MemoryScope::Node(node_a.clone()),
		path: &DocumentPath::parse("topics/verified-node.md").unwrap(),
	}
	.row(
		DocumentKind::Topic,
		"Node policy",
		"[Verified] Never push directly to main\nApplies when: always\n",
	);
	let src_node_verified = typed_source(&mut tx, "node", false).await.unwrap();
	let src_node_verified_2 = typed_source(&mut tx, "node", false).await.unwrap();
	node_topic.metadata = json!({"topic": "topics/verified-node.md"}).into();
	node_topic.verification = "verified".into();
	Document::objects()
		.insert_with_executor(&mut *tx, &node_topic)
		.await
		.unwrap();
	record(&mut tx, &node_topic, None, &[src_node_verified].into())
		.await
		.unwrap();
	Amendment::objects()
		.insert_with_executor(
			&mut *tx,
			&Amendment {
				id: Uuid::new_v4(),
				tenant: TENANT.into(),
				document: ForeignKeyField::new(),
				document_id: node_topic.id,
				stable_section_id: "s1".into(),
				exact_wording: "Never push directly to main".into(),
				applicability: "always".into(),
				author_subject: "alice".into(),
				confirmed_by: "alice".into(),
				confirmed_at: Utc::now(),
				superseded_by: None,
				inherited_provenance: vec![src_node_verified].into(),
				erased_at: None,
			},
		)
		.await
		.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), "topics/verified-node.md"),
		[src_node_verified_2].into(),
		"Never push directly to main",
	)
	.await
	.unwrap();
	// Playbook candidate (multi-task handoff across two Nodes).
	let pb_path = "topics/deploy.md";
	let src_pb_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_pb_b = typed_source(&mut tx, "node", false).await.unwrap();
	let pb_rule = "Playbook: review and deploy with handoff between seats.";
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), pb_path),
		[src_pb_a].into(),
		pb_rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), pb_path),
		[src_pb_b].into(),
		pb_rule,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let outcome = distill_tenant(&pool, TENANT).await.unwrap();
	assert!(!outcome.skipped_disabled);
	assert_eq!(outcome.distilled_topics, 3);
	assert_eq!(outcome.drafted_candidates, 2);

	let mut tx = pool.begin(&tenant).await.unwrap();
	let release_doc = active(&mut tx, &job(MemoryScope::Tenant, topic_path))
		.await
		.unwrap();
	assert!(release_doc.body.contains(rule));
	assert!(release_doc.body.contains("Tenant promoted release note"));
	for leaked in [
		"SECRET_PERSONAL_DO_NOT_LEAK",
		"SECRET_NODE_ONLY_GRANT_DO_NOT_LEAK",
		"SECRET_RESTRICTED_HR_DO_NOT_LEAK",
	] {
		assert!(!release_doc.body.contains(leaked), "leaked {leaked}");
	}
	assert_eq!(release_doc.maturity, "candidate");
	assert_eq!(release_doc.verification, "supported");
	assert_eq!(
		release_doc.metadata.0["contributing_nodes"],
		json!([node_a.as_str(), node_b.as_str()])
	);
	assert_eq!(
		sources(&mut tx, &release_doc).await.unwrap(),
		[src_a, src_b, src_promoted].into()
	);

	// Node-level Verified never auto-promotes Tenant verification to verified.
	let verified_doc = active(
		&mut tx,
		&job(MemoryScope::Tenant, "topics/verified-node.md"),
	)
	.await
	.unwrap();
	assert_eq!(verified_doc.maturity, "convention");
	assert_eq!(verified_doc.verification, "supported");

	// Verify Skill and Playbook Registry drafts are unapproved and have open requests.
	let candidates_rows =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_tenant()
					.eq(TENANT),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
	assert_eq!(candidates_rows.len(), 2);
	let mut kinds = BTreeSet::new();
	for c in &candidates_rows {
		kinds.insert(c.entry_kind.clone());
		assert_eq!(c.maturity, "candidate");
		assert_eq!(c.verification, "supported");
		assert_eq!(c.state, "drafted");
		let entry = crate::apps::registry::models::Definition::read_of(
			&mut *tx,
			TENANT,
			&c.entry_id,
			&c.entry_version,
		)
		.await
		.unwrap();
		if entry.kind == "playbook" {
			let decoded = aidash_domain::playbook::Playbook::decode(
				&serde_json::to_string(&entry.config).unwrap(),
			)
			.unwrap();
			assert!(decoded.violations().is_empty());
		}
		let expected_digest =
			aidash_domain::memory::tacit::candidate_closure_digest(&entry).unwrap();
		let reference = aidash_domain::registry::EntityRef {
			id: c.entry_id.clone(),
			version: c.entry_version.clone(),
		};
		for node in [&node_a, &node_b] {
			assert!(
				!crate::apps::identity::repositories::catalog_approvals::approved(
					&mut tx, TENANT, node, &reference,
				)
				.await
				.unwrap()
			);
			let req = crate::apps::identity::repositories::catalog_requests::open_by_root(
				&mut tx, TENANT, node, &reference,
			)
			.await
			.unwrap();
			assert_eq!(req.len(), 1);
			assert_eq!(req[0].requester, "dreaming:tenant");
			assert_eq!(req[0].closure_digest, expected_digest);
		}
	}
	assert_eq!(kinds, BTreeSet::from(["playbook".into(), "skill".into()]));
	tx.commit().await.unwrap();

	// Idempotent re-run reuses existing candidates without creating duplicates.
	let second = distill_tenant(&pool, TENANT).await.unwrap();
	assert_eq!(second.drafted_candidates, 0);
	assert_eq!(second.reused_candidates, 2);
}

#[rstest]
#[tokio::test]
async fn unshare_withdraws_unapproved_candidate_and_deletion_notices_approved(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::catalog::CatalogMutation;
	use aidash_domain::identity::catalog::RestrictionChange;

	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let node_a = NodeName::derived("acme");
	let node_b = NodeName::derived("beta");
	add_node(&db, &node_b, "Beta").await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	seed_authorization_bundle(&mut tx).await;
	enable_tenant_dreaming(&mut tx).await;
	let src_base = typed_source(&mut tx, "personal", false).await.unwrap();
	let src_promoted = sharing_grant(&mut tx, src_base, "tenant", None)
		.await
		.unwrap();
	let src_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_b = typed_source(&mut tx, "node", false).await.unwrap();
	let personal_ep = episode(
		&mut tx,
		&job(
			MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
			"topics/unshare.md",
		),
		[src_base].into(),
		"Procedure: 1. Validate schema.",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Tenant, "topics/unshare.md"),
		[src_promoted].into(),
		"Procedure: 1. Validate schema.",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), "topics/unshare.md"),
		[src_a].into(),
		"Procedure: 1. Validate schema.",
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), "topics/unshare.md"),
		[src_b].into(),
		"Procedure: 1. Validate schema.",
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let outcome = distill_tenant(&pool, TENANT).await.unwrap();
	assert_eq!(outcome.drafted_candidates, 1);

	let mut tx = pool.begin(&tenant).await.unwrap();
	let candidate =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_tenant()
					.eq(TENANT),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	let grant_id = src_promoted.grant_id.unwrap();
	withdraw(
		&mut tx,
		TENANT,
		src_base.source_id,
		Kind::Unshare { grant_id },
	)
	.await
	.unwrap();
	let updated =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_id()
					.eq(candidate.id),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	assert_eq!(updated.state, "withdrawn");
	assert_eq!(updated.revocation_kind.as_deref(), Some("unshare"));
	// Original Personal episode stays intact.
	let original = documents(&mut tx, TENANT, vec![personal_ep.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(!original.revoked);
	let reference = aidash_domain::registry::EntityRef {
		id: candidate.entry_id.clone(),
		version: candidate.entry_version.clone(),
	};
	for node in [&node_a, &node_b] {
		assert!(
			crate::apps::identity::repositories::catalog_requests::open_by_root(
				&mut tx, TENANT, node, &reference,
			)
			.await
			.unwrap()
			.is_empty()
		);
	}
	assert!(
		crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
			.compare_and_set(
				TENANT,
				&node_a,
				&reference,
				0,
				true,
				RestrictionChange::Preserve,
			)
			.await
			.is_err()
	);
	tx.commit().await.unwrap();

	// Now distill a second topic, approve it on node_a, and trigger ordinary Deletion.
	let mut tx = pool.begin(&tenant).await.unwrap();
	let src_del_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_del_b = typed_source(&mut tx, "node", false).await.unwrap();
	let del_rule = "Procedure: 1. Check alerts. 2. Rollback.";
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), "topics/rollback.md"),
		[src_del_a].into(),
		del_rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), "topics/rollback.md"),
		[src_del_b].into(),
		del_rule,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	distill_tenant(&pool, TENANT).await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let cand2 =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_tenant()
					.eq(TENANT),
			)
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_state()
					.eq("drafted"),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	let ref2 = aidash_domain::registry::EntityRef {
		id: cand2.entry_id.clone(),
		version: cand2.entry_version.clone(),
	};
	let binding = crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
		.compare_and_set(TENANT, &node_a, &ref2, 0, true, RestrictionChange::Preserve)
		.await
		.unwrap()
		.unwrap();
	crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
		.history(&binding, "admin", None)
		.await
		.unwrap();
	withdraw(&mut tx, TENANT, src_del_a.source_id, Kind::Deletion)
		.await
		.unwrap();
	let noticed =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_id()
					.eq(cand2.id),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	assert_eq!(noticed.state, "drafted");
	assert!(noticed.admin_notice_required);
	assert_eq!(noticed.revocation_kind.as_deref(), Some("deletion"));
	// Ordinary non-erasure revocation leaves node_a enabled and withdraws open request on node_b.
	assert!(
		crate::apps::identity::repositories::catalog_approvals::approved(
			&mut tx, TENANT, &node_a, &ref2,
		)
		.await
		.unwrap()
	);
	assert!(
		crate::apps::identity::repositories::catalog_requests::open_by_root(
			&mut tx, TENANT, &node_b, &ref2,
		)
		.await
		.unwrap()
		.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn erasure_suspends_approved_definition_scrubs_registry_and_blocks_reapproval(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::ports::catalog::CatalogMutation;
	use aidash_domain::identity::catalog::RestrictionChange;

	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let node_a = NodeName::derived("acme");
	let node_b = NodeName::derived("beta");
	let node_c = NodeName::derived("gamma");
	add_node(&db, &node_b, "Beta").await;
	add_node(&db, &node_c, "Gamma").await;

	let mut tx = pool.begin(&tenant).await.unwrap();
	seed_authorization_bundle(&mut tx).await;
	enable_tenant_dreaming(&mut tx).await;
	let src_a = typed_source(&mut tx, "node", false).await.unwrap();
	let src_b = typed_source(&mut tx, "node", false).await.unwrap();
	let erased_rule = "Procedure: 1. Apply UNIQUE_ERASED_TOKEN_987 policy.";
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_a.clone()), "topics/erasure.md"),
		[src_a].into(),
		erased_rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), "topics/erasure.md"),
		[src_b].into(),
		erased_rule,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let first = distill_tenant(&pool, TENANT).await.unwrap();
	assert_eq!(first.drafted_candidates, 1);

	let mut tx = pool.begin(&tenant).await.unwrap();
	let cand = crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects(
	)
	.filter(
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_tenant()
			.eq(TENANT),
	)
	.all_with_executor(&mut *tx)
	.await
	.unwrap()
	.pop()
	.unwrap();
	let reference = aidash_domain::registry::EntityRef {
		id: cand.entry_id.clone(),
		version: cand.entry_version.clone(),
	};
	let approved = crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
		.compare_and_set(
			TENANT,
			&node_a,
			&reference,
			0,
			true,
			RestrictionChange::Preserve,
		)
		.await
		.unwrap()
		.unwrap();
	crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
		.history(&approved, "admin", None)
		.await
		.unwrap();
	assert!(
		crate::apps::identity::repositories::catalog_approvals::approved(
			&mut tx, TENANT, &node_a, &reference,
		)
		.await
		.unwrap()
	);

	// Erasure deterministically suspends the approved definition in the same tx.
	withdraw(&mut tx, TENANT, src_a.source_id, Kind::Erasure)
		.await
		.unwrap();
	assert!(
		!crate::apps::identity::repositories::catalog_approvals::approved(
			&mut tx, TENANT, &node_a, &reference,
		)
		.await
		.unwrap()
	);
	let history_actor: String = native::query_scalar(
		&Query::select()
			.column("actor")
			.from("authorization_catalog_history")
			.and_where(Expr::col("tenant").eq(TENANT))
			.and_where(Expr::col("node").eq(node_a.as_str()))
			.and_where(Expr::col("entry_id").eq(cand.entry_id.as_str()))
			.and_where(Expr::col("entry_version").eq(cand.entry_version.as_str()))
			.and_where(Expr::col("revision").eq(approved.revision + 1))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(
		history_actor,
		aidash_domain::memory::tacit::CANDIDATE_SUSPENSION_ACTOR
	);
	let suspended =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_id()
					.eq(cand.id),
			)
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
	assert_eq!(suspended.state, "suspended");
	assert_eq!(suspended.revocation_kind.as_deref(), Some("erasure"));
	assert_eq!(
		suspended.suspended_reason.as_deref(),
		Some("erased_source_material")
	);
	assert!(suspended.admin_notice_required);
	for node in [&node_b, &node_c] {
		assert!(
			crate::apps::identity::repositories::catalog_requests::open_by_root(
				&mut tx, TENANT, node, &reference,
			)
			.await
			.unwrap()
			.is_empty()
		);
	}
	let scrubbed = crate::apps::registry::models::Definition::read_of(
		&mut *tx,
		TENANT,
		&cand.entry_id,
		&cand.entry_version,
	)
	.await
	.unwrap();
	let scrubbed_json = serde_json::to_string(&scrubbed).unwrap();
	assert!(!scrubbed_json.contains("UNIQUE_ERASED_TOKEN_987"));
	assert!(scrubbed_json.contains(aidash_domain::memory::tacit::REDACTED_CANDIDATE_TEXT));
	// Attempting to re-approve the suspended version must fail.
	assert!(
		crate::apps::identity::repositories::catalog_mutation::NativeMutation(&mut tx)
			.compare_and_set(
				TENANT,
				&node_a,
				&reference,
				approved.revision + 1,
				true,
				RestrictionChange::Preserve,
			)
			.await
			.is_err()
	);
	tx.commit().await.unwrap();

	// Distilling with fresh clean sources across node_b and node_c mints 0.1.1.
	let mut tx = pool.begin(&tenant).await.unwrap();
	let src_b2 = typed_source(&mut tx, "node", false).await.unwrap();
	let src_c2 = typed_source(&mut tx, "node", false).await.unwrap();
	let clean_rule = "Procedure: 1. Apply clean release policy.";
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_b.clone()), "topics/erasure.md"),
		[src_b2].into(),
		clean_rule,
	)
	.await
	.unwrap();
	episode(
		&mut tx,
		&job(MemoryScope::Node(node_c.clone()), "topics/erasure.md"),
		[src_c2].into(),
		clean_rule,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let rebuilt = distill_tenant(&pool, TENANT).await.unwrap();
	assert_eq!(rebuilt.drafted_candidates, 1);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let versions =
		crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::objects()
			.filter(
				crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate::field_tenant()
					.eq(TENANT),
			)
			.order_by(&["entry_version"])
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
	assert_eq!(versions.len(), 2);
	assert_eq!(versions[0].entry_version, "0.1.0");
	assert_eq!(versions[0].state, "suspended");
	assert_eq!(versions[1].entry_version, "0.1.1");
	assert_eq!(versions[1].state, "drafted");
}

/// #2079: Phase 2 and candidate jobs dispatched via `synthesis::parallel` must
/// run on isolated Tokio tasks so open transaction state never crosses jobs.
#[tokio::test]
async fn phase2_parallel_isolates_concurrent_jobs_from_open_transactions() {
	use std::cell::Cell;
	use std::collections::HashMap;
	use std::sync::Mutex;
	use tokio::sync::{Mutex as AsyncMutex, oneshot};

	tokio::task_local! {
		static OPEN_LOCAL: Cell<usize>;
	}
	let jobs = vec![
		job(MemoryScope::Tenant, "topics/a.md"),
		job(MemoryScope::Tenant, "topics/b.md"),
	];
	let open_by_task: Arc<Mutex<HashMap<Option<tokio::task::Id>, usize>>> = Default::default();
	let (entered_tx, entered_rx) = oneshot::channel();
	let (release_tx, release_rx) = oneshot::channel();
	let entered_tx = Arc::new(AsyncMutex::new(Some(entered_tx)));
	let entered_rx = Arc::new(AsyncMutex::new(Some(entered_rx)));
	let release_tx = Arc::new(AsyncMutex::new(Some(release_tx)));
	let release_rx = Arc::new(AsyncMutex::new(Some(release_rx)));
	let parent_task = tokio::task::try_id();

	let published = OPEN_LOCAL
		.scope(Cell::new(0), async move {
			parallel(jobs, move |job| {
				let open_by_task = Arc::clone(&open_by_task);
				let entered_tx = Arc::clone(&entered_tx);
				let entered_rx = Arc::clone(&entered_rx);
				let release_tx = Arc::clone(&release_tx);
				let release_rx = Arc::clone(&release_rx);
				Box::pin(async move {
					let task_id = tokio::task::try_id();
					if job.path == "topics/a.md" {
						*open_by_task.lock().unwrap().entry(task_id).or_default() += 1;
						let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() + 1));
						let _ = entered_tx.lock().await.take().unwrap().send(());
						let release = release_rx.lock().await.take().unwrap();
						tokio::time::timeout(std::time::Duration::from_secs(2), release)
							.await
							.unwrap()
							.unwrap();
						let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() - 1));
						*open_by_task.lock().unwrap().entry(task_id).or_default() -= 1;
					} else {
						let entered = entered_rx.lock().await.take().unwrap();
						tokio::time::timeout(std::time::Duration::from_secs(2), entered)
							.await
							.unwrap()
							.unwrap();
						let open_local = OPEN_LOCAL.try_with(Cell::get).unwrap_or(0);
						let open_task = open_by_task
							.lock()
							.unwrap()
							.get(&task_id)
							.copied()
							.unwrap_or(0);
						assert!(
							open_local == 0 && open_task == 0,
							"concurrent phase2 job saw open transaction (local={open_local}, by_task={open_task})"
						);
						let _ = release_tx.lock().await.take().unwrap().send(());
					}
					assert!(
						task_id.is_some() && task_id != parent_task,
						"expected isolated Tokio task (got {task_id:?}, parent={parent_task:?})"
					);
					Ok::<_, Error>(Attempt::Published)
				})
			})
			.await
			.unwrap()
		})
		.await;

	assert_eq!(published, 2);
}
