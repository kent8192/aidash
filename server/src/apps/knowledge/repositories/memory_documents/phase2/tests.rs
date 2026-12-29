use super::*;
use crate::apps::{
	execution::test_database::{DatabaseFixture, database},
	knowledge::repositories::recovery::FileRecovery,
};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use candidates::distill_tenant;
use fences::{read_revision, withdraw};
use rstest::rstest;
use std::sync::Arc;

const TENANT: &str = "acme";
async fn setup(db: &DatabaseFixture) -> (Pool, TenancyScope) {
	let tenant = db.tenant(TENANT).await;
	let directory = db.recovery_directory.path().join("phase2");
	let external = FileRecovery::new(directory, "aidash://home".into()).unwrap();
	external.initialize().await.unwrap();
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
				canonical_source_key: None,
				effective_at: None,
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
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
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
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		4
	);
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
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		1
	);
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
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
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
	// Reads hold the sources, so a withdrawal begins its own transaction.
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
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
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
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

/// The retired graph stopped after 64 visits. One source now contributes
/// to more Episodes than even a single maintenance page can list.
#[rstest]
#[tokio::test]
async fn deleting_a_widely_read_source_hides_every_derived_episode_before_rebuild(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "calibration.md");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let original = source(&mut tx).await.unwrap();
	let first = episode(&mut tx, &target, [original].into(), "obsolete calibration")
		.await
		.unwrap();
	let (_, inherited) = read_revision(&mut tx, TENANT, "alice", first.id, first.revision, None)
		.await
		.unwrap();
	let mut ids = vec![first.id];
	for n in 0..129 {
		let mut refs = inherited.clone();
		refs.insert(source(&mut tx).await.unwrap());
		let derived = episode(&mut tx, &target, refs, &format!("derived calibration {n}"))
			.await
			.unwrap();
		ids.push(derived.id);
	}
	let kept = source(&mut tx).await.unwrap();
	episode(&mut tx, &target, [kept].into(), "independent measurement")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	let before = active(&mut tx, &target).await.unwrap();
	assert!(sources(&mut tx, &before).await.unwrap().contains(&original));
	withdraw(&mut tx, TENANT, original.source_id, Kind::Deletion)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// No maintenance pass has run since the deletion committed.
	let mut tx = pool.begin(&tenant).await.unwrap();
	let affected = documents(&mut tx, TENANT, ids).await.unwrap();
	assert_eq!(affected.len(), 130);
	assert!(affected.iter().all(|doc| doc.revoked));
	assert!(matches!(
		read_revision(&mut tx, TENANT, "alice", before.id, before.revision, None).await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible
		))
	));
	tx.commit().await.unwrap();

	test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let rebuilt = active(&mut tx, &target).await.unwrap();
	assert!(rebuilt.body.contains("independent measurement"));
	assert!(!rebuilt.body.contains("derived calibration"));
	assert_eq!(sources(&mut tx, &rebuilt).await.unwrap(), [kept].into());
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
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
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
		cleared_at: None,
		cleared_by: None,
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
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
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
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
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
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible
		))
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
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		1
	);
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
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		1
	);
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

#[rstest]
#[tokio::test]
async fn index_ranks_verified_first_retires_overflow_pages_and_splits_in_place(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let verified_job = job(scope.clone(), "topics/deploy-rules.md");
	let episode_job = job(scope.clone(), "topics/zz-recent.md");
	let big_job = job(scope.clone(), "topics/large-runbook.md");
	let index_job = job(scope.clone(), INDEX_PATH);

	let mut tx = pool.begin(&tenant).await.unwrap();
	let s1 = source(&mut tx).await.unwrap();
	let s2 = source(&mut tx).await.unwrap();
	let s3 = source(&mut tx).await.unwrap();

	let mut ep_verified = episode(&mut tx, &verified_job, [s1].into(), "require approval")
		.await
		.unwrap();
	ep_verified.metadata.0["topic_slug"] = json!("deploy-rules");
	ep_verified.metadata.0["title"] = json!("Deploy Rules");
	ep_verified.metadata.0["summary"] = json!("episode summary");
	Document::objects()
		.save_with_executor(&mut *tx, &ep_verified)
		.await
		.unwrap();

	let mut ep_plain = episode(&mut tx, &episode_job, [s2].into(), "single observation")
		.await
		.unwrap();
	ep_plain.metadata.0["topic_slug"] = json!("zz-recent");
	ep_plain.metadata.0["title"] = json!("Recent Note");
	ep_plain.metadata.0["summary"] = json!("plain episode summary");
	Document::objects()
		.save_with_executor(&mut *tx, &ep_plain)
		.await
		.unwrap();

	// Seed a legacy overflow index page (`indexes/1.md`) to verify retirement.
	let legacy_overflow = Address {
		tenant: TENANT,
		scope: &scope,
		path: &DocumentPath::parse("indexes/1.md").unwrap(),
	}
	.row(
		DocumentKind::Index,
		"Legacy Overflow",
		"- [Old](topics/old.md)\n",
	);
	Document::objects()
		.insert_with_executor(&mut *tx, &legacy_overflow)
		.await
		.unwrap();

	// Seed an oversized episode (> 16 KiB) to verify in-place Part 1 splitting.
	let large_text = (0..180)
		.map(|i| format!("step {i:03}: {}", "手順".repeat(36)))
		.collect::<Vec<_>>()
		.join("\n");
	let mut ep_big = episode(&mut tx, &big_job, [s3].into(), &large_text)
		.await
		.unwrap();
	ep_big.metadata.0["topic_slug"] = json!("large-runbook");
	ep_big.metadata.0["title"] = json!("Large Runbook");
	ep_big.metadata.0["summary"] = json!("multi-part runbook");
	Document::objects()
		.save_with_executor(&mut *tx, &ep_big)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	// Attach a host-confirmed Verified amendment to `topics/deploy-rules.md` and rebuild.
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut deploy_doc = active(&mut tx, &verified_job).await.unwrap();
	Amendment::objects()
		.insert_with_executor(
			&mut *tx,
			&Amendment {
				id: Uuid::new_v4(),
				tenant: TENANT.into(),
				document: ForeignKeyField::new(),
				document_id: deploy_doc.id,
				stable_section_id: "s1".into(),
				exact_wording: "Always get lead sign-off before prod deploy".into(),
				applicability: "production releases".into(),
				author_subject: "alice".into(),
				confirmed_by: "alice".into(),
				confirmed_at: Utc::now(),
				superseded_by: None,
				inherited_provenance: vec![s1].into(),
				erased_at: None,
				cleared_at: None,
				cleared_by: None,
			},
		)
		.await
		.unwrap();
	deploy_doc.metadata.0["rebuild"] = json!(true);
	Document::objects()
		.save_with_executor(&mut *tx, &deploy_doc)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	// 1. Part 1 stays at canonical path; Part 2 lives at sibling `-part2.md`.
	let part1 = active(&mut tx, &big_job).await.unwrap();
	let part2 = active(
		&mut tx,
		&job(scope.clone(), "topics/large-runbook-part2.md"),
	)
	.await
	.unwrap();
	assert!(
		part1
			.body
			.contains("[Next part](topics/large-runbook-part2.md)")
	);
	assert!(part1.body.len() <= synthesis::TOPIC_BYTES);
	assert!(part2.body.len() <= synthesis::TOPIC_BYTES);

	// 2. INDEX.md puts Verified first with its confirmed summary, omits Part 2,
	//    and retires the legacy `indexes/1.md` overflow page.
	let idx = active(&mut tx, &index_job).await.unwrap();
	let lines: Vec<_> = idx.body.lines().collect();
	assert!(
		lines[0].contains("topics/deploy-rules.md")
			&& lines[0].contains("[Verified] Always get lead sign-off before prod deploy"),
		"unexpected top line: {:?}",
		lines
	);
	assert!(!idx.body.contains("large-runbook-part2.md"));
	assert!(!idx.body.contains("indexes/1.md"));
	let retired = documents(&mut tx, TENANT, vec![legacy_overflow.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(retired.revoked);

	// 3. `scope_topic_hints` reads up to 200 (slug, title) pairs from INDEX.md.
	let hints = scope_topic_hints(&mut tx, TENANT, &scope, &["alice".into()], &BTreeSet::new())
		.await
		.unwrap()
		.topics;
	assert_eq!(hints[0].slug, "deploy-rules");
	assert_eq!(hints[0].title, "Deploy Rules");
	assert!(hints.iter().any(|h| h.slug == "large-runbook"));
	assert!(hints.iter().any(|h| h.slug == "zz-recent"));
}

/// Store the next revision of a document, as an edit outside Phase 2 does.
async fn revise(tx: &mut Tx, doc: &mut Document, body: String) {
	let refs = sources(tx, doc).await.unwrap();
	doc.body = body;
	doc.revision += 1;
	Document::objects()
		.save_with_executor(&mut **tx, doc)
		.await
		.unwrap();
	record(tx, doc, None, &refs).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn sections_stay_editable_after_synthesis_and_after_clearing(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::memory::edit::Amend;
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/release.md");
	let index = job(scope.clone(), INDEX_PATH);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let edited = source(&mut tx).await.unwrap();
	let learned = source(&mut tx).await.unwrap();
	let created = Address {
		tenant: TENANT,
		scope: &scope,
		path: &DocumentPath::parse(&target.path).unwrap(),
	}
	.create(
		&mut *tx,
		DocumentKind::Topic,
		"Release",
		&block("checks", "Run checks"),
		Audit {
			editor_kind: "agent",
			reason: "policy",
			idempotency_key: "create",
		},
	)
	.await
	.unwrap();
	record(&mut tx, &created, None, &[edited].into())
		.await
		.unwrap();
	episode(&mut tx, &target, [learned].into(), "Tag after the build")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut before = "Run checks";
	for content in ["Run checks twice", "Run checks three times"] {
		let mut tx = pool.begin(&tenant).await.unwrap();
		let mut doc = active(&mut tx, &target).await.unwrap();
		let edit: Amend = serde_json::from_value(json!({
			"scope":"personal", "path":target.path, "operation":"replace_section",
			"expected_revision":doc.revision, "idempotency_key":content,
			"reason":"policy", "section_id":"checks", "content":content
		}))
		.unwrap();
		let body = edit
			.preview(&doc.body, false, Utc::now().date_naive())
			.unwrap();
		revise(&mut tx, &mut doc, body).await;
		tx.commit().await.unwrap();
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap();
		let mut tx = pool.begin(&tenant).await.unwrap();
		let body = active(&mut tx, &target).await.unwrap().body;
		assert_eq!(body.matches(&block("checks", content)).count(), 1, "{body}");
		assert_eq!(body.matches("Tag after the build").count(), 1, "{body}");
		assert!(!body.contains(&block("checks", before)), "{body}");
		before = content;
	}

	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut doc = active(&mut tx, &target).await.unwrap();
	let mut amendment = Amendment {
		id: Uuid::new_v4(),
		tenant: TENANT.into(),
		document: ForeignKeyField::new(),
		document_id: doc.id,
		stable_section_id: "checks".into(),
		exact_wording: before.into(),
		applicability: "production".into(),
		author_subject: "alice".into(),
		confirmed_by: "alice".into(),
		confirmed_at: Utc::now(),
		superseded_by: None,
		inherited_provenance: vec![edited].into(),
		erased_at: None,
		cleared_at: None,
		cleared_by: None,
	};
	Amendment::objects()
		.insert_with_executor(&mut *tx, &amendment)
		.await
		.unwrap();
	let body = doc.body.clone();
	doc.metadata.0["confirmed"] = json!({amendment.id.to_string():"checks"});
	revise(&mut tx, &mut doc, body).await;
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut doc = active(&mut tx, &target).await.unwrap();
	let confirmed = format!(
		"[Verified] Applies when: production\n{}",
		block("checks", before)
	);
	assert!(doc.body.contains(&confirmed), "{}", doc.body);
	assert_eq!(doc.body.matches(before).count(), 1, "{}", doc.body);
	assert_eq!(
		confirmed_sections(&doc),
		BTreeMap::from([(amendment.id, "checks".to_owned())])
	);
	let row = active(&mut tx, &index).await.unwrap().body;
	assert!(row.contains("[Verified] Run checks three times"), "{row}");

	// Clearing the direction keeps the section and drops the label for good.
	amendment.cleared_at = Some(Utc::now());
	amendment.cleared_by = Some("alice".into());
	Amendment::objects()
		.save_with_executor(&mut *tx, &amendment)
		.await
		.unwrap();
	let body = doc.body.clone();
	doc.metadata.0["confirmed"] = json!({});
	revise(&mut tx, &mut doc, body).await;
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let cleared = active(&mut tx, &target).await.unwrap();
	assert!(
		cleared.body.contains(&block("checks", before)),
		"{}",
		cleared.body
	);
	assert!(!cleared.body.contains("[Verified]"), "{}", cleared.body);
	assert_ne!(cleared.verification, "verified");
	let row = active(&mut tx, &index).await.unwrap().body;
	assert!(!row.contains("[Verified]"), "{row}");
}

#[rstest]
#[tokio::test]
async fn copied_titles_summaries_and_hints_follow_their_own_sources(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/runbook.md");
	let index = job(scope.clone(), INDEX_PATH);
	let long = (0..180)
		.map(|i| format!("step {i:03}: {}", "手順".repeat(36)))
		.collect::<Vec<_>>()
		.join("\n");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let first = source(&mut tx).await.unwrap();
	let second = source(&mut tx).await.unwrap();
	// The later episode only reaches the last part, and still names them all.
	for (reference, text, title, summary) in [
		(first, long.as_str(), "Runbook", "all steps"),
		(
			second,
			"zz closing note",
			"Kestrel",
			"see [plan](topics/kestrel.md)",
		),
	] {
		let mut doc = episode(&mut tx, &target, [reference].into(), text)
			.await
			.unwrap();
		doc.metadata.0["title"] = json!(title);
		doc.metadata.0["summary"] = json!(summary);
		Document::objects()
			.save_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	let part = active(&mut tx, &target).await.unwrap();
	assert!(!part.body.contains("zz closing note"));
	assert_eq!(
		sources(&mut tx, &part).await.unwrap(),
		[first, second].into()
	);
	let listed = active(&mut tx, &index).await.unwrap();
	let (row, refs) = read_revision(
		&mut tx,
		TENANT,
		"alice",
		listed.id,
		listed.revision,
		Some("topics/runbook.md"),
	)
	.await
	.unwrap();
	assert!(
		row.contains("Kestrel") && row.contains("see [plan]"),
		"{row}"
	);
	assert_eq!(refs, [first, second].into());
	// The link inside the summary names another document, not this row.
	assert!(
		read_revision(
			&mut tx,
			TENANT,
			"alice",
			listed.id,
			listed.revision,
			Some("topics/kestrel.md"),
		)
		.await
		.is_err()
	);
	// Reads hold the sources, so a withdrawal begins its own transaction.
	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	withdraw(&mut tx, TENANT, second.source_id, Kind::Erasure)
		.await
		.unwrap();
	assert!(active(&mut tx, &target).await.is_err());
	assert!(
		!active(&mut tx, &index)
			.await
			.unwrap()
			.body
			.contains("Kestrel")
	);
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let rebuilt = active(&mut tx, &target).await.unwrap();
	assert_eq!(rebuilt.title, "Runbook");
	assert_eq!(rebuilt.metadata.0["summary"], "all steps");
	let hints = scope_topic_hints(&mut tx, TENANT, &scope, &["alice".into()], &BTreeSet::new())
		.await
		.unwrap()
		.topics;
	assert_eq!(hints.len(), 1);
	assert_eq!(hints[0].title, "Runbook");

	tx.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	// After a restore the row is active again, but the ledger says otherwise.
	withdraw(&mut tx, TENANT, first.source_id, Kind::Deletion)
		.await
		.unwrap();
	tx.rollback().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	assert!(
		active(&mut tx, &index)
			.await
			.unwrap()
			.body
			.contains("Runbook")
	);
	assert!(
		scope_topic_hints(&mut tx, TENANT, &scope, &["alice".into()], &BTreeSet::new())
			.await
			.unwrap()
			.topics
			.is_empty()
	);
}

/// A manual edit has no other home than the part that shows it. That part also
/// carries the sources of the title it repeats.
#[rstest]
#[case::only_the_title(false)]
#[case::then_the_edit_before_the_rebuild(true)]
#[tokio::test]
async fn an_edit_outlives_the_source_of_a_title_that_was_copied_next_to_it(
	#[case] both: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/release.md");
	let index = job(scope.clone(), INDEX_PATH);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let edited = source(&mut tx).await.unwrap();
	let created = Address {
		tenant: TENANT,
		scope: &scope,
		path: &DocumentPath::parse(&target.path).unwrap(),
	}
	.create(
		&mut *tx,
		DocumentKind::Topic,
		"Release",
		&block("checks", "Run checks"),
		Audit {
			editor_kind: "agent",
			reason: "policy",
			idempotency_key: "create",
		},
	)
	.await
	.unwrap();
	record(&mut tx, &created, None, &[edited].into())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let learned = source(&mut tx).await.unwrap();
	let mut later = episode(&mut tx, &target, [learned].into(), "Tag after the build")
		.await
		.unwrap();
	later.metadata.0["title"] = json!("Kestrel");
	Document::objects()
		.save_with_executor(&mut *tx, &later)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	let shown = active(&mut tx, &target).await.unwrap();
	assert_eq!(shown.title, "Kestrel");
	assert_eq!(
		sources(&mut tx, &shown).await.unwrap(),
		[edited, learned].into()
	);
	withdraw(&mut tx, TENANT, learned.source_id, Kind::Erasure)
		.await
		.unwrap();
	if both {
		withdraw(&mut tx, TENANT, edited.source_id, Kind::Erasure)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	let retired = documents(&mut tx, TENANT, vec![shown.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(retired.metadata.0["edits"].is_null());
	let listed = active(&mut tx, &index).await.unwrap().body;
	assert!(!listed.contains("Kestrel"), "{listed}");
	if both {
		assert!(active(&mut tx, &target).await.is_err());
		return;
	}
	let rebuilt = active(&mut tx, &target).await.unwrap();
	assert!(
		rebuilt.body.contains(&block("checks", "Run checks")),
		"{}",
		rebuilt.body
	);
	assert!(!rebuilt.body.contains("Tag after the build"));
	assert_eq!(rebuilt.title, target.path);
	assert_eq!(sources(&mut tx, &rebuilt).await.unwrap(), [edited].into());
}

/// An erased Run takes what was learned from it along. A message that the Run
/// wrote is no copy of its journal.
#[rstest]
#[tokio::test]
async fn the_erasure_of_a_run_withdraws_what_was_learned_from_it(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let (run, other) = (Uuid::new_v4(), Uuid::new_v4());
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut kept = Vec::new();
	for (origin, kind) in [(run, None), (other, None), (run, Some("message"))] {
		let id = source(&mut tx).await.unwrap().source_id;
		let mut row = Source::objects()
			.filter(Source::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		if let Some(kind) = kind {
			row.source_kind = kind.into();
		}
		row.metadata = json!({"origin":{"origin_run_id":origin}}).into();
		Source::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.unwrap();
		kept.push(id);
	}
	for _ in 0..2 {
		super::fences::erase_run(&mut tx, TENANT, run)
			.await
			.unwrap();
	}
	let mut revoked = Vec::new();
	for id in kept {
		let row = Source::objects()
			.filter(Source::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		revoked.push((
			row.status == "revoked" && row.do_not_relearn,
			row.fence_epoch,
		));
	}
	assert_eq!(revoked, [(true, 1), (false, 0), (false, 0)]);
}

/// One lookup checks hundreds of sources, and many lookups run at once.
#[rstest]
#[tokio::test]
async fn readers_of_the_withdrawal_ledger_do_not_exclude_each_other(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let gone = source(&mut tx).await.unwrap().source_id;
	let kept = source(&mut tx).await.unwrap().source_id;
	withdraw(&mut tx, TENANT, gone, Kind::Deletion)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let other = std::fs::File::open(
		db.recovery_directory
			.path()
			.join("phase2")
			.join("ledger.lock"),
	)
	.unwrap();
	other.lock_shared().unwrap();
	let ledger = pool.memory_recovery().unwrap();
	ledger.require_serving().unwrap();
	let read = tokio::task::spawn_blocking(move || ledger.withdrawals(&[gone, kept].into()));
	let found = tokio::time::timeout(std::time::Duration::from_secs(10), read)
		.await
		.expect("another reader must not hold this one up")
		.unwrap()
		.unwrap();
	assert_eq!(
		found,
		BTreeMap::from([(gone, vec![Kind::Deletion]), (kept, vec![])])
	);
}

#[rstest]
#[tokio::test]
async fn hints_of_a_shared_index_follow_what_each_subject_may_read(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut refs = vec![];
	for path in ["topics/open.md", "topics/closed.md", "parts/manual.md"] {
		let reference = typed_source(&mut tx, "tenant", false).await.unwrap();
		episode(
			&mut tx,
			&job(MemoryScope::Tenant, path),
			[reference].into(),
			"shared note",
		)
		.await
		.unwrap();
		refs.push(reference);
	}
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	let listed = active(&mut tx, &job(MemoryScope::Tenant, INDEX_PATH))
		.await
		.unwrap()
		.body;
	assert!(listed.contains("(parts/manual.md)"), "{listed}");
	withdraw(
		&mut tx,
		TENANT,
		refs[1].source_id,
		Kind::AccessLoss {
			subject: "bob".into(),
		},
	)
	.await
	.unwrap();
	for (subjects, wanted, from) in [
		(vec!["carol"], vec!["closed", "open"], &refs[..2]),
		(vec!["bob"], vec!["open"], &refs[..1]),
		// Every subject in the chain has to be allowed to read a row.
		(vec!["carol", "bob"], vec!["open"], &refs[..1]),
	] {
		let subjects: Vec<String> = subjects.into_iter().map(str::to_owned).collect();
		let hints = scope_topic_hints(
			&mut tx,
			TENANT,
			&MemoryScope::Tenant,
			&subjects,
			&BTreeSet::new(),
		)
		.await
		.unwrap();
		let mut slugs: Vec<_> = hints.topics.into_iter().map(|hint| hint.slug).collect();
		slugs.sort();
		assert_eq!(slugs, wanted, "{subjects:?}");
		// An answer depends only on the rows that the model got.
		let from: Sources = from.iter().copied().collect();
		assert_eq!(hints.sources, from, "{subjects:?}");
	}
}

#[rstest]
#[tokio::test]
async fn a_topic_split_by_an_earlier_release_stays_listed_and_is_rebuilt_in_place(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/legacy.md");
	let index = job(scope.clone(), INDEX_PATH);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let parts = [1, 2].map(|n| format!("parts/{}-{n}.md", "0f".repeat(16)));
	for (part, text) in parts.iter().zip(["first half", "second half"]) {
		let kept = source(&mut tx).await.unwrap();
		let mut doc = Address {
			tenant: TENANT,
			scope: &scope,
			path: &DocumentPath::parse(part).unwrap(),
		}
		.row(DocumentKind::Topic, "Legacy", text);
		doc.metadata = json!({
			"topic":target.path, "split":true, "processed":1,
			"redirects":{target.path.clone():parts[0]},
			"edits":[("2026-11-01", text, [kept])]
		})
		.into();
		Document::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		record(&mut tx, &doc, None, &[kept].into()).await.unwrap();
	}
	rebuild_index(&mut tx, TENANT, &scope).await.unwrap();
	let listed = active(&mut tx, &index).await.unwrap().body;
	assert!(listed.contains(&format!("({})", parts[0])), "{listed}");
	assert!(!listed.contains(&parts[1]), "{listed}");
	tx.commit().await.unwrap();

	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let body = active(&mut tx, &target).await.unwrap().body;
	assert!(
		body.contains("first half") && body.contains("second half"),
		"{body}"
	);
	let listed = active(&mut tx, &index).await.unwrap().body;
	assert!(listed.contains("(topics/legacy.md)"), "{listed}");
	assert!(!listed.contains("parts/"), "{listed}");
	tx.commit().await.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		0
	);

	// A topic that somebody put under `parts/` is not such a leftover, not even
	// once it is split. Another sweep finds nothing to do.
	let own = job(scope.clone(), "parts/release.md");
	let long = (0..180)
		.map(|i| format!("step {i:03}: {}", "手順".repeat(36)))
		.collect::<Vec<_>>()
		.join("\n");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let kept = source(&mut tx).await.unwrap();
	episode(&mut tx, &own, [kept].into(), &long).await.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let split = job(scope.clone(), "parts/release-part2.md");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut revisions = vec![];
	for part in [&own, &split] {
		revisions.push(active(&mut tx, part).await.unwrap().revision);
	}
	tx.commit().await.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| sweep(outside, &pool).await)
			.await
			.unwrap(),
		0
	);
	let mut tx = pool.begin(&tenant).await.unwrap();
	for (part, revision) in [&own, &split].into_iter().zip(revisions) {
		assert_eq!(active(&mut tx, part).await.unwrap().revision, revision);
	}
}

#[rstest]
#[tokio::test]
async fn a_confirmation_on_a_later_part_shows_on_the_first_one_at_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let mut tx = pool.begin(&tenant).await.unwrap();
	let kept = source(&mut tx).await.unwrap();
	let mut parts = vec![];
	for path in ["topics/release.md", "topics/release-part2.md"] {
		let mut doc = Address {
			tenant: TENANT,
			scope: &scope,
			path: &DocumentPath::parse(path).unwrap(),
		}
		.row(DocumentKind::Topic, "Release", &block("checks", "Sign off"));
		doc.metadata = json!({"topic":"topics/release.md", "summary":"old summary"}).into();
		Document::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		parts.push(doc);
	}
	let learned = source(&mut tx).await.unwrap();
	let mut newest = episode(
		&mut tx,
		&job(scope.clone(), "topics/release.md"),
		[learned].into(),
		"Tag after the build",
	)
	.await
	.unwrap();
	newest.metadata.0["summary"] = json!("newest episode");
	Document::objects()
		.save_with_executor(&mut *tx, &newest)
		.await
		.unwrap();
	let mut amendment = confirmation(&mut tx, &parts[1], "Sign off", kept).await;
	let listed = job(scope.clone(), INDEX_PATH);
	for confirmed in [true, false] {
		if !confirmed {
			amendment.cleared_at = Some(Utc::now());
			Amendment::objects()
				.save_with_executor(&mut *tx, &amendment)
				.await
				.unwrap();
		}
		parts[1].metadata.0["confirmed"] = if confirmed {
			json!({amendment.id.to_string():amendment.stable_section_id})
		} else {
			json!({})
		};
		Document::objects()
			.save_with_executor(&mut *tx, &parts[1])
			.await
			.unwrap();
		refresh_canonical(&mut tx, &parts[1], None).await.unwrap();
		rebuild_index(&mut tx, TENANT, &scope).await.unwrap();
		let row = active(&mut tx, &listed).await.unwrap().body;
		assert_eq!(row.contains("[Verified] Sign off"), confirmed, "{row}");
		// The cleared wording is gone from the summary as well.
		assert_eq!(row.contains("Sign off"), confirmed, "{row}");
		assert_eq!(row.contains("newest episode"), !confirmed, "{row}");
		assert!(!row.contains("part2"), "{row}");
	}
	let first = documents(&mut tx, TENANT, vec![parts[0].id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(first.verification, "unverified");
	// Its index row repeated both, so erasing one of the sources reaches it.
	assert_eq!(
		sources(&mut tx, &first).await.unwrap(),
		[kept, learned].into()
	);
}

/// The summary that takes the place of a cleared confirmation brings its own
/// sources, and none that is being withdrawn at that moment.
#[rstest]
#[tokio::test]
async fn a_summary_chosen_again_rests_only_on_sources_it_can_hold(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/release.md");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut parts = vec![];
	for path in ["topics/release.md", "topics/release-part2.md"] {
		let mut doc = Address {
			tenant: TENANT,
			scope: &scope,
			path: &DocumentPath::parse(path).unwrap(),
		}
		.row(DocumentKind::Topic, "Release", &block("checks", "Sign off"));
		doc.metadata = json!({"topic":target.path, "summary":"cleared wording"}).into();
		Document::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		parts.push(doc);
	}
	let mut refs = vec![];
	for summary in ["older episode", "newer episode"] {
		let from = source(&mut tx).await.unwrap();
		let mut doc = episode(&mut tx, &target, [from].into(), "note")
			.await
			.unwrap();
		doc.metadata.0["summary"] = json!(summary);
		Document::objects()
			.save_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		refs.push(from);
	}
	let edit = source(&mut tx).await.unwrap();
	tx.commit().await.unwrap();

	let given: Sources = [edit].into();
	let limit = std::time::Duration::from_secs(10);
	for (withdrawing, withdrawn, summary, from) in [
		(false, false, "newer episode", refs[1]),
		(true, false, "older episode", refs[0]),
		(false, true, "given with the change", edit),
	] {
		let mut other = pool.begin(&tenant).await.unwrap();
		let mut tx = pool.begin(&tenant).await.unwrap();
		if withdrawing {
			fences::hold_exclusively(&mut other, TENANT, "memory_sources", refs[1].source_id)
				.await
				.unwrap();
		}
		if withdrawn {
			for gone in &refs {
				withdraw(&mut tx, TENANT, gone.source_id, Kind::Deletion)
					.await
					.unwrap();
			}
		}
		let proposed = Some(("given with the change", &given));
		tokio::time::timeout(limit, refresh_canonical(&mut tx, &parts[1], proposed))
			.await
			.expect("the edit must not wait for the withdrawal")
			.unwrap();
		let first = active(&mut tx, &target).await.unwrap();
		assert_eq!(first.metadata.0["summary"], summary);
		assert_eq!(sources(&mut tx, &first).await.unwrap(), [from].into());
		tx.rollback().await.unwrap();
		other.rollback().await.unwrap();
	}
}

/// A confirmation in force on the section `checks` of `doc`.
async fn confirmation(
	tx: &mut Tx,
	doc: &Document,
	wording: &str,
	from: ProvenanceRef,
) -> Amendment {
	let amendment = Amendment {
		id: Uuid::new_v4(),
		tenant: TENANT.into(),
		document: ForeignKeyField::new(),
		document_id: doc.id,
		stable_section_id: "checks".into(),
		exact_wording: wording.into(),
		applicability: "production".into(),
		author_subject: "alice".into(),
		confirmed_by: "alice".into(),
		confirmed_at: Utc::now(),
		superseded_by: None,
		inherited_provenance: vec![from].into(),
		erased_at: None,
		cleared_at: None,
		cleared_by: None,
	};
	Amendment::objects()
		.insert_with_executor(&mut **tx, &amendment)
		.await
		.unwrap();
	amendment
}

/// A Tenant learns from its own episodes and from those that its Nodes may share.
/// A summary that is chosen again comes from the same ones as in a synthesis.
#[rstest]
#[case::from_the_tenant([true, false])]
#[case::from_a_node([false, true])]
#[tokio::test]
async fn a_tenant_summary_comes_from_the_newest_episode_that_it_may_use(
	#[case] on_a_node: [bool; 2],
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let path = "topics/release.md";
	let target = job(MemoryScope::Tenant, path);
	let mut tx = pool.begin(&tenant).await.unwrap();
	seed_authorization_bundle(&mut tx).await;
	enable_tenant_dreaming(&mut tx).await;
	let edited = typed_source(&mut tx, "tenant", false).await.unwrap();
	let mut topic = Address {
		tenant: TENANT,
		scope: &target.scope,
		path: &DocumentPath::parse(path).unwrap(),
	}
	.row(DocumentKind::Topic, "Release", &block("checks", "Sign off"));
	topic.metadata = json!({"topic":path, "summary":"cleared wording"}).into();
	Document::objects()
		.insert_with_executor(&mut *tx, &topic)
		.await
		.unwrap();
	record(&mut tx, &topic, None, &[edited].into())
		.await
		.unwrap();
	let mut newest = edited;
	for (node, summary) in on_a_node
		.into_iter()
		.zip(["older episode", "newer episode"])
	{
		let (scope, kind) = if node {
			(MemoryScope::Node(NodeName::derived(TENANT)), "node")
		} else {
			(MemoryScope::Tenant, "tenant")
		};
		newest = typed_source(&mut tx, kind, false).await.unwrap();
		let mut doc = episode(&mut tx, &job(scope, path), [newest].into(), "note")
			.await
			.unwrap();
		doc.metadata.0["summary"] = json!(summary);
		Document::objects()
			.save_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	let mut tx = pool.begin(&tenant).await.unwrap();
	refresh_canonical(&mut tx, &topic, None).await.unwrap();
	let first = active(&mut tx, &target).await.unwrap();
	assert_eq!(first.metadata.0["summary"], "newer episode");
	assert_eq!(
		sources(&mut tx, &first).await.unwrap(),
		[edited, newest].into()
	);
	tx.rollback().await.unwrap();

	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let synthesized = active(&mut tx, &target).await.unwrap();
	assert!(synthesized.revision > topic.revision);
	assert_eq!(synthesized.metadata.0["summary"], "newer episode");
}

/// A person confirms a section without changing it. The section existed before,
/// so it stays as an ordinary edit once only the confirmation is withdrawn. A
/// rebuild that meets another withdrawal halfway waits, and keeps the section.
#[rstest]
#[tokio::test]
async fn a_section_outlives_the_source_of_its_confirmation(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let target = job(scope.clone(), "topics/release.md");
	let mut tx = pool.begin(&tenant).await.unwrap();
	let edited = source(&mut tx).await.unwrap();
	let shared = sharing_grant(&mut tx, edited, "node", Some(&NodeName::derived(TENANT)))
		.await
		.unwrap();
	let created = Address {
		tenant: TENANT,
		scope: &scope,
		path: &DocumentPath::parse(&target.path).unwrap(),
	}
	.create(
		&mut *tx,
		DocumentKind::Topic,
		"Release",
		&block("checks", "Run checks"),
		Audit {
			editor_kind: "agent",
			reason: "policy",
			idempotency_key: "create",
		},
	)
	.await
	.unwrap();
	record(&mut tx, &created, None, &[edited].into())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	// The next synthesis reads the confirmation together with a new episode.
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut shown = active(&mut tx, &target).await.unwrap();
	let person = source(&mut tx).await.unwrap();
	let amendment = confirmation(&mut tx, &shown, "Run checks", person).await;
	shown.metadata.0["confirmed"] = json!({amendment.id.to_string():amendment.stable_section_id});
	Document::objects()
		.save_with_executor(&mut *tx, &shown)
		.await
		.unwrap();
	let learned = source(&mut tx).await.unwrap();
	episode(&mut tx, &target, [learned].into(), "Tag after the build")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let shown = active(&mut tx, &target).await.unwrap();
	assert_eq!(shown.verification, "verified");
	assert_eq!(
		sources(&mut tx, &shown).await.unwrap(),
		[edited, person, learned].into()
	);

	withdraw(&mut tx, TENANT, person.source_id, Kind::Deletion)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// Only the ledger has the end of this unrelated sharing so far.
	let mut unsharing = pool.begin(&tenant).await.unwrap();
	withdraw(
		&mut unsharing,
		TENANT,
		edited.source_id,
		Kind::Unshare {
			grant_id: shared.grant_id.unwrap(),
		},
	)
	.await
	.unwrap();
	// On a task of its own: this one holds the unsharing.
	let sweeping = pool.clone();
	tokio::spawn(crate::database::test_root(async move |outside| {
		sweep(outside, &sweeping).await
	}))
	.await
	.unwrap()
	.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	assert!(active(&mut tx, &target).await.is_err());
	let waiting = documents(&mut tx, TENANT, vec![shown.id])
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(awaits_rebuild(&waiting));
	let kept = stored_edits(&waiting, &Sources::new()).unwrap();
	assert!(
		kept.iter()
			.any(|(_, text, from)| text.contains("Run checks") && *from == [edited].into()),
		"{kept:?}"
	);
	tx.commit().await.unwrap();
	unsharing.commit().await.unwrap();

	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let rebuilt = active(&mut tx, &target).await.unwrap();
	assert!(
		rebuilt.body.contains(&block("checks", "Run checks")),
		"{}",
		rebuilt.body
	);
	assert!(rebuilt.body.contains("Tag after the build"));
	assert!(!rebuilt.body.contains("[Verified]"), "{}", rebuilt.body);
	assert_eq!(rebuilt.metadata.0["confirmed"], json!({}));
	// The independent episode is the only evidence now.
	assert_eq!(rebuilt.verification, "recorded");
	assert_eq!(
		sources(&mut tx, &rebuilt).await.unwrap(),
		[edited, learned].into()
	);
	let listed = active(&mut tx, &job(scope, INDEX_PATH)).await.unwrap().body;
	assert!(listed.contains(&target.path), "{listed}");
	assert!(!listed.contains("[Verified]"), "{listed}");
}

/// The body of a revoked document can hold withdrawn text.
#[test]
fn a_revoked_document_gives_back_only_listed_edits_with_sources() {
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let mut doc = Address {
		tenant: TENANT,
		scope: &scope,
		path: &DocumentPath::parse("topics/release.md").unwrap(),
	}
	.row(
		DocumentKind::Topic,
		"Release",
		&block("checks", "withdrawn text"),
	);
	doc.revoked = true;
	let from: Sources = [ProvenanceRef {
		source_id: Uuid::new_v4(),
		source_revision: 1,
		grant_id: None,
	}]
	.into();
	let kept: Edit = ("2026-12-23".into(), "- kept".into(), from.clone());
	let unproven: Edit = ("2026-12-23".into(), "- unproven".into(), Sources::new());
	let edits = json!([kept, unproven]);
	for (metadata, wanted) in [
		(json!({"processed":doc.revision}), vec![]),
		(json!({"processed":doc.revision, "edits":null}), vec![]),
		(json!({"processed":doc.revision - 1, "edits":edits}), vec![]),
		(json!({"edited":doc.revision, "edits":edits}), vec![]),
		(json!({"processed":doc.revision, "edits":edits}), vec![kept]),
	] {
		doc.metadata = metadata.clone().into();
		assert_eq!(stored_edits(&doc, &from).unwrap(), wanted, "{metadata}");
	}
}

/// An edit of one topic writes the index again while a source of another topic is
/// being withdrawn. Neither side may wait for the other one.
#[rstest]
#[tokio::test]
async fn an_index_is_written_while_a_source_of_another_topic_is_withdrawn(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let index = job(scope.clone(), INDEX_PATH);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut refs = vec![];
	for path in ["topics/edited.md", "topics/leaving.md"] {
		let from = source(&mut tx).await.unwrap();
		episode(&mut tx, &job(scope.clone(), path), [from].into(), "note")
			.await
			.unwrap();
		refs.push(from);
	}
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();

	let mut edit = pool.begin(&tenant).await.unwrap();
	let mut withdrawal = pool.begin(&tenant).await.unwrap();
	let doc = active(&mut edit, &job(scope.clone(), "topics/edited.md"))
		.await
		.unwrap();
	lock_topic(&mut edit, &doc, true).await.unwrap();
	fences::hold_exclusively(&mut withdrawal, TENANT, "memory_sources", refs[1].source_id)
		.await
		.unwrap();
	// The new index rows name the source that the withdrawal holds.
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		rebuild_index(&mut edit, TENANT, &scope),
	)
	.await
	.expect("the edit must not wait for the withdrawal")
	.unwrap();
	edit.commit().await.unwrap();
	withdraw(&mut withdrawal, TENANT, refs[1].source_id, Kind::Deletion)
		.await
		.unwrap();
	withdrawal.commit().await.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	let listed = active(&mut tx, &index).await.unwrap().body;
	assert!(listed.contains("topics/edited.md"), "{listed}");
	assert!(!listed.contains("topics/leaving.md"), "{listed}");
}

#[rstest]
#[tokio::test]
async fn deleting_an_input_withdraws_what_an_edit_wrote_after_reading_it(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let (file, thread) = (Uuid::new_v4(), Uuid::new_v4());
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut written = vec![];
	let other = Uuid::new_v4();
	for (path, kind, drive, metadata) in [
		(
			"topics/file.md",
			"memory_edit",
			true,
			json!({"drive_entries":[Uuid::new_v4(), file]}),
		),
		(
			"topics/thread.md",
			"memory_edit",
			false,
			json!({"read_threads":[thread]}),
		),
		(
			"topics/learned.md",
			"run",
			false,
			json!({"thread_id":Uuid::new_v4(),"restricted_threads":[Uuid::new_v4(), other]}),
		),
	] {
		let reference = source(&mut tx).await.unwrap();
		let mut row = Source::objects()
			.filter(Source::field_id().eq(reference.source_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		row.source_kind = kind.into();
		row.metadata = metadata.into();
		Source::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.unwrap();
		let doc = Address {
			tenant: TENANT,
			scope: &scope,
			path: &DocumentPath::parse(path).unwrap(),
		}
		.row(DocumentKind::Topic, "Copied", "copied text");
		Document::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		record(&mut tx, &doc, None, &[reference].into())
			.await
			.unwrap();
		let input = match path {
			"topics/file.md" => file,
			"topics/thread.md" => thread,
			_ => other,
		};
		written.push((path, drive, input, doc.id));
	}
	for unrelated in [true, false] {
		delete_inputs(&mut tx, TENANT, &[Uuid::new_v4()], unrelated)
			.await
			.unwrap();
	}
	for (path, drive, input, id) in written {
		assert!(active(&mut tx, &job(scope.clone(), path)).await.is_ok());
		delete_inputs(&mut tx, TENANT, &[input], drive)
			.await
			.unwrap();
		let doc = documents(&mut tx, TENANT, vec![id])
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert!(doc.revoked, "{path}");
	}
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
				canonical_source_key: None,
				effective_at: None,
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

	let outcome = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
	assert!(outcome.skipped_disabled);
	assert_eq!(outcome.distilled_topics, 0);
	assert_eq!(outcome.drafted_candidates, 0);

	// sweep_tenant must not distill Node documents into Tenant while disabled.
	test_root(async |outside| sweep_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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
				cleared_at: None,
				cleared_by: None,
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

	let outcome = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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
	let second = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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

	let outcome = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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

	test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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

	let first = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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

	let rebuilt = test_root(async |outside| distill_tenant(outside, &pool, TENANT).await)
		.await
		.unwrap();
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

/// Both callers must reach two independent PostgreSQL publication transactions
/// before either topic can commit.
#[rstest]
#[case::dirty(false)]
#[case::candidates(true)]
#[tokio::test]
async fn phase2_dispatch_overlaps_topic_transactions(
	#[future] database: DatabaseFixture,
	#[case] candidates: bool,
) {
	use reinhardt::query::SimpleExpr;
	use std::time::Duration;
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut seed = pool.begin(&tenant).await.unwrap();
	seed_authorization_bundle(&mut seed).await;
	enable_tenant_dreaming(&mut seed).await;
	let topics = ["topics/alpha.md", "topics/beta.md"].map(|path| job(MemoryScope::Tenant, path));
	for topic in &topics {
		let source = typed_source(&mut seed, "tenant", false).await.unwrap();
		episode(&mut seed, topic, [source].into(), "Keep the release log")
			.await
			.unwrap();
	}
	seed.commit().await.unwrap();

	let mut gate = pool.begin(&tenant).await.unwrap();
	for topic in &topics {
		publish::lock(&mut gate, topic, &topic.path).await.unwrap();
	}
	let pid: i32 = native::query_scalar(
		&Query::select()
			.expr(Expr::cust("pg_backend_pid()"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *gate)
	.await
	.unwrap();
	let waiting = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from("pg_stat_activity")
		.and_where(SimpleExpr::CustomWithExpr(
			"? = ANY(pg_blocking_pids(pid))".into(),
			vec![Expr::value(pid).into()],
		))
		.to_string(PostgresQueryBuilder);
	let worker = pool.clone();
	let mut tasks = tokio::task::JoinSet::new();
	tasks.spawn(async move {
		if candidates {
			test_root(async |outside| distill_tenant(outside, &worker, TENANT).await)
				.await
				.unwrap()
				.distilled_topics
		} else {
			crate::database::test_root(async |outside| sweep(outside, &worker).await)
				.await
				.unwrap()
		}
	});
	tokio::time::timeout(Duration::from_secs(30), async {
		while native::query_scalar::<i64>(&waiting)
			.scalar_one(pool.in_scope(&tenant))
			.await
			.unwrap() != 2
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		gate.commit().await.unwrap();
		assert_eq!(tasks.join_next().await.unwrap().unwrap(), 2);
	})
	.await
	.expect("both publication transactions must overlap and settle");

	let mut read = pool.begin(&tenant).await.unwrap();
	for topic in &topics {
		assert!(
			active(&mut read, topic)
				.await
				.unwrap()
				.body
				.contains("Keep the release log")
		);
	}
	read.commit().await.unwrap();
}

/// ADR 0242: the switch for direct edits does not stop Dreaming.
#[rstest]
#[tokio::test]
async fn dreaming_continues_while_memory_edit_is_disabled(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	sqlx::query("INSERT INTO tenant_execution_settings(tenant,lease_recovery_limit,revision,updated_at,updated_by,disabled_preinstalled_tools) VALUES('acme',5,1,now(),'alice','[\"aidash.memory_edit\"]')")
		.execute(pool.fixture_driver())
		.await
		.unwrap();
	let target = job(
		MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
		"dream.md",
	);
	let mut tx = pool.begin(&tenant).await.unwrap();
	let learned = source(&mut tx).await.unwrap();
	episode(&mut tx, &target, [learned].into(), "still learned")
		.await
		.unwrap();
	tx.commit().await.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &pool).await)
		.await
		.unwrap();
	let mut tx = pool.begin(&tenant).await.unwrap();
	assert!(
		active(&mut tx, &target)
			.await
			.unwrap()
			.body
			.contains("still learned")
	);
}
