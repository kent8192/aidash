//! Automated E2E verification for ALL ADR 0219 Context Journal lifecycle
//! scenarios (`Active -> Closed -> Archived -> Expired -> Erased`), independent
//! `last_seq`, Work Queue (ADR 0211) & Subnode protection, mandatory archive
//! precedence over hard TTL, ordered erasure, and `journal_expired` status.
use super::*;
use crate::apps::execution::test_database::database;
use aidash_application::ports::{blob_store::BlobStore, journal_export::JournalSource};
use aidash_domain::context::{ContextEvent, HistoryEntry, JournalCursor};
use rstest::rstest;

async fn seed_active_journal(
	f: &Fixture,
	owner: &SubjectIdentity,
	events_count: u64,
) -> (Uuid, Uuid, Uuid) {
	let (thread, run_id, run, _) = f
		.create_run_with_agent(owner, &f.node_a, "journal-agent", "1.0.0", "READY", false)
		.await;
	let driver = f.driver();
	for seq in 1..=events_count {
		let ev = serde_json::to_value(ContextEvent::ModelMediaObservation {
			text: format!("journal event {seq}"),
			through_seq: None,
			truncated: false,
		})
		.unwrap();
		sqlx::query(
			"INSERT INTO run_context_events (tenant,run_id,seq,origin,event,digest) VALUES ($1,$2,$3,'appended',$4,$5)",
		)
		.bind(TENANT)
		.bind(run_id)
		.bind(seq as i64)
		.bind(&ev)
		.bind(aidash_domain::registry::rules::digest(&ev))
		.execute(driver)
		.await
		.unwrap();
	}
	(thread, run.task_id, run_id)
}

async fn seed_closed_journal(
	f: &Fixture,
	owner: &SubjectIdentity,
	phase: &str,
	extraction_outcome: &str,
	events_count: u64,
	due_now: bool,
) -> (Uuid, Uuid, Uuid) {
	let (thread, run_id, run, _) = f
		.create_run_with_agent(owner, &f.node_a, "journal-agent", "1.0.0", phase, false)
		.await;
	let driver = f.driver();
	for seq in 1..=events_count {
		let ev = serde_json::to_value(ContextEvent::ModelMediaObservation {
			text: format!("journal event {seq}"),
			through_seq: None,
			truncated: false,
		})
		.unwrap();
		sqlx::query(
			"INSERT INTO run_context_events (tenant,run_id,seq,origin,event,digest) VALUES ($1,$2,$3,'appended',$4,$5)",
		)
		.bind(TENANT)
		.bind(run_id)
		.bind(seq as i64)
		.bind(&ev)
		.bind(aidash_domain::registry::rules::digest(&ev))
		.execute(driver)
		.await
		.unwrap();
	}
	let grace_sql = if due_now {
		"grace_until = now() - interval '1 minute', hard_ttl_at = now() - interval '1 minute'"
	} else {
		"grace_until = now() + interval '7 days', hard_ttl_at = now() + interval '14 days'"
	};
	sqlx::query(&format!(
		"INSERT INTO run_context_journals (tenant,run_id,journal_state,extraction_outcome,last_seq,closed_at,grace_until,hard_ttl_at) VALUES ($1,$2,'Closed',$3,$4,now(),now(),now()) ON CONFLICT (run_id) DO UPDATE SET journal_state='Closed', extraction_outcome=$3, last_seq=$4, closed_at=now(), {grace_sql}"
	))
	.bind(TENANT)
	.bind(run_id)
	.bind(extraction_outcome)
	.bind(events_count as i64)
	.execute(driver)
	.await
	.unwrap();
	if !due_now {
		sqlx::query(
			"UPDATE run_context_journals SET grace_until = now() + interval '7 days', hard_ttl_at = now() + interval '14 days' WHERE run_id = $1",
		)
		.bind(run_id)
		.execute(driver)
		.await
		.unwrap();
	}
	(thread, run.task_id, run_id)
}

async fn set_archive_settings(f: &Fixture, mode: &str, days: i32) {
	sqlx::query(
		"INSERT INTO tenant_execution_settings (tenant,lease_recovery_limit,revision,updated_at,updated_by,journal_archive,journal_archive_days) VALUES ($1,5,1,now(),'admin',$2,$3) ON CONFLICT (tenant) DO UPDATE SET journal_archive=$2, journal_archive_days=$3, revision=tenant_execution_settings.revision+1, updated_at=now()",
	)
	.bind(TENANT)
	.bind(mode)
	.bind(days)
	.execute(f.driver())
	.await
	.unwrap();
}

async fn event_count(f: &Fixture, run_id: Uuid) -> i64 {
	sqlx::query_scalar("SELECT count(*) FROM run_context_events WHERE run_id = $1")
		.bind(run_id)
		.fetch_one(f.driver())
		.await
		.unwrap()
}

/// Five-state lifecycle `Active -> Closed -> Archived -> Expired`, independent `last_seq`,
/// `not_applicable` vs `unextracted_expired`, and `JournalExpired` status (never empty list).
#[rstest]
#[tokio::test]
async fn adr0219_five_state_lifecycle_active_closed_archived_expired_and_erased(
	#[future] database: DatabaseFixture,
) {
	let dir = tempfile::tempdir().unwrap();
	let f = setup(database.await, Some(dir.path().to_path_buf())).await;
	let blobs = aidash_integrations::blob_store::LocalBlobStore::new(dir.path()).unwrap();
	set_archive_settings(&f, "mandatory", 1).await;

	// `Active` Run is never expired by sweep.
	let (_, _, active_id) = seed_active_journal(&f, &f.alice, 2).await;
	f.store.sweep_context_journals().await.unwrap();
	assert_eq!(event_count(&f, active_id).await, 2);

	// `Closed` with `pending` past hard TTL -> `unextracted_expired` + `Archived`.
	let (_, _, failed_run) = seed_closed_journal(&f, &f.alice, "FAILED", "pending", 4, true).await;
	// `Closed` with `CANCELLED` -> `not_applicable` + `Archived`.
	let (_, _, cancelled_run) =
		seed_closed_journal(&f, &f.alice, "CANCELLED", "not_applicable", 2, true).await;
	// Reader Run in same Tenant for `export`.
	let (_, _, reader_run) =
		seed_closed_journal(&f, &f.alice, "COMPLETED", "complete", 1, false).await;

	f.store.sweep_context_journals().await.unwrap();
	for (id, expected_outcome) in [
		(failed_run, "unextracted_expired"),
		(cancelled_run, "not_applicable"),
	] {
		let (state, outcome, digest, bytes, last_seq): (String, String, String, i64, i64) =
			sqlx::query_as(
				"SELECT journal_state, extraction_outcome, archive_digest, archive_bytes, last_seq FROM run_context_journals WHERE run_id = $1",
			)
			.bind(id)
			.fetch_one(f.driver())
			.await
			.unwrap();
		assert_eq!(state, "Archived");
		assert_eq!(outcome, expected_outcome);
		assert!(bytes > 0 && blobs.exists(TENANT, digest.parse().unwrap()).await.unwrap());
		assert_eq!(event_count(&f, id).await, 0);
		assert!(last_seq >= 2);
	}

	// Reading an `Archived` journal round-trips exact events from object storage.
	let restored = f
		.store
		.export(&f.tenancy(), reader_run, failed_run, Some((3, 4)))
		.await
		.unwrap();
	assert_eq!(restored.iter().map(|e| e.seq).collect::<Vec<_>>(), [3, 4]);
	assert_eq!(restored[0].text.as_deref(), Some("journal event 3"));

	// Advance archive past retention window -> `Expired` + `JournalExpired` error (not empty!).
	sqlx::query(
		"UPDATE run_context_journals SET archived_at = now() - interval '2 days', maintenance_at = NULL WHERE run_id = $1",
	)
	.bind(cancelled_run)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(matches!(
		f.store
			.export(&f.tenancy(), reader_run, cancelled_run, None)
			.await,
		Err(aidash_application::Error::JournalExpired)
	));
	assert!(matches!(
		f.store
			.context_journal(&f.tenancy(), cancelled_run, 1, 10)
			.await,
		Err(Error::Unavailable(_))
	));
	f.store.sweep_context_journals().await.unwrap();
	assert!(matches!(
		f.store
			.context_journal(&f.tenancy(), cancelled_run, 1, 10)
			.await,
		Err(Error::JournalExpired)
	));
	let (state, digest_opt, last_seq): (String, Option<String>, i64) = sqlx::query_as(
		"SELECT journal_state, archive_digest, last_seq FROM run_context_journals WHERE run_id = $1",
	)
	.bind(cancelled_run)
	.fetch_one(f.driver())
	.await
	.unwrap();
	assert_eq!(state, "Expired");
	assert!(digest_opt.is_none());
	assert_eq!(last_seq, 2);

	// Late worker holding old `run.context` cannot re-insert rows into an `Expired` journal.
	let mut stale_run = f.store.run(&f.tenancy(), cancelled_run).await.unwrap();
	stale_run.context.history.push(HistoryEntry::new(
		3,
		ContextEvent::ModelMediaObservation {
			text: "late event".into(),
			through_seq: None,
			truncated: false,
		},
	));
	stale_run.context.journal = JournalCursor {
		head: 3,
		imported_through: 0,
		inferred_through: 0,
	};
	let worker = Uuid::new_v4();
	sqlx::query(
		"UPDATE task_executions SET lease_owner = $2, lease_until = now() + interval '5 minutes' WHERE id = $1",
	)
	.bind(cancelled_run)
	.bind(worker)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(matches!(
		f.store
			.save_run(
				&f.tenancy(),
				&stale_run,
				worker,
				"execution.sources_observed"
			)
			.await,
		Err(Error::JournalExpired)
	));
	assert_eq!(event_count(&f, cancelled_run).await, 0);

	// Explicit erasure removes the archive blob from `failed_run` as well.
	let failed_digest: String =
		sqlx::query_scalar("SELECT archive_digest FROM run_context_journals WHERE run_id = $1")
			.bind(failed_run)
			.fetch_one(f.driver())
			.await
			.unwrap();
	f.store.erase_run_journal(TENANT, failed_run).await.unwrap();
	assert!(
		!blobs
			.exists(TENANT, failed_digest.parse().unwrap())
			.await
			.unwrap()
	);
	assert!(matches!(
		f.store
			.export(&f.tenancy(), reader_run, failed_run, None)
			.await,
		Err(aidash_application::Error::JournalExpired)
	));
}

/// Work Queue (ADR 0211) & Subnode protection blocks expiration until proofs finalize;
/// once finalized, proof records survive journal expiration intact.
#[rstest]
#[tokio::test]
async fn adr0219_work_queue_and_subnode_protection_and_finalized_proof_survival(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, None).await;
	let (_thread, task_id, run_id) =
		seed_closed_journal(&f, &f.alice, "COMPLETED", "complete", 3, true).await;
	let driver = f.driver();

	// Active Subnode with `journal_range` blocks expiration.
	let subnode_id = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO subnodes (id,tenant,node,creator_run_id,creator_task_id,creator_agent_id,creator_agent_version,leader_agent_id,leader_agent_version,allowance,thread_id,title,state,created_at,creation_key,creation_fingerprint) SELECT $1,tenant,$3||'/'||node,id,task_id,agent_id,agent_version,agent_id,agent_version,'{\"tools\":[],\"secrets\":[]}',thread_id,'Protect','active',now(),'k1','f1' FROM task_executions WHERE id=$2",
	)
	.bind(subnode_id)
	.bind(run_id)
	.bind(DEPLOYMENT)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("UPDATE tasks SET journal_range = $2 WHERE id = $1")
		.bind(task_id)
		.bind(json!({"from_seq": 1, "through_seq": 3}))
		.execute(driver)
		.await
		.unwrap();
	f.store.sweep_context_journals().await.unwrap();
	assert_eq!(event_count(&f, run_id).await, 3);

	// Dissolve Subnode, then attach unsettled Work Queue item (`delivery_check`).
	sqlx::query(
		"UPDATE subnodes SET state='dissolved', ended_reason='dissolved', ended_at=now() WHERE id=$1",
	)
	.bind(subnode_id)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("UPDATE tasks SET work_queue_item_task_id = id WHERE id = $1")
		.bind(task_id)
		.execute(driver)
		.await
		.unwrap();
	let proof = json!({"verified_bytes": 4096, "sha256": "abc123", "status": "completed"});
	sqlx::query(
		"INSERT INTO subnode_journal_items (subnode,tenant,node,card,queue,item,child_task,status,record) SELECT thread_id,tenant,node,thread_id,'evidence','page',task_id,'delivery_check',$2 FROM task_executions WHERE id=$1",
	)
	.bind(run_id)
	.bind(&proof)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("UPDATE run_context_journals SET maintenance_at = NULL WHERE run_id = $1")
		.bind(run_id)
		.execute(driver)
		.await
		.unwrap();
	f.store.sweep_context_journals().await.unwrap();
	assert_eq!(event_count(&f, run_id).await, 3);

	// Once finalized (`completed`), journal expires while proof record survives verbatim.
	sqlx::query("UPDATE subnode_journal_items SET status = 'completed' WHERE child_task = $1")
		.bind(task_id)
		.execute(driver)
		.await
		.unwrap();
	sqlx::query("UPDATE run_context_journals SET maintenance_at = NULL WHERE run_id = $1")
		.bind(run_id)
		.execute(driver)
		.await
		.unwrap();
	f.store.sweep_context_journals().await.unwrap();
	assert_eq!(event_count(&f, run_id).await, 0);
	let saved_proof: Value =
		sqlx::query_scalar("SELECT record FROM subnode_journal_items WHERE child_task = $1")
			.bind(task_id)
			.fetch_one(driver)
			.await
			.unwrap();
	assert_eq!(saved_proof, proof);
	let state: String =
		sqlx::query_scalar("SELECT journal_state FROM run_context_journals WHERE run_id = $1")
			.bind(run_id)
			.fetch_one(driver)
			.await
			.unwrap();
	assert_eq!(state, "Expired");
}

/// Mandatory archive takes precedence over hard TTL deletion: persistent storage failure
/// retries with backoff without deleting PostgreSQL rows.
#[rstest]
#[tokio::test]
async fn adr0219_mandatory_archive_precedence_over_hard_ttl_on_storage_failure(
	#[future] database: DatabaseFixture,
) {
	// Point blob storage at a regular file so every archive PUT fails deterministically.
	let bad_path = tempfile::NamedTempFile::new().unwrap();
	let f = setup(database.await, Some(bad_path.path().to_path_buf())).await;
	set_archive_settings(&f, "mandatory", 1).await;
	let (_, _, run_id) = seed_closed_journal(&f, &f.alice, "FAILED", "pending", 3, true).await;

	f.store.sweep_context_journals().await.unwrap();
	let (state, failures, backoff_set): (String, i32, bool) = sqlx::query_as(
		"SELECT journal_state, archive_failures, maintenance_at > now() FROM run_context_journals WHERE run_id = $1",
	)
	.bind(run_id)
	.fetch_one(f.driver())
	.await
	.unwrap();
	assert_eq!(state, "Closed");
	assert_eq!(failures, 1);
	assert!(backoff_set);
	assert_eq!(event_count(&f, run_id).await, 3);

	// Only explicit change to `optional` allows fallback deletion past hard TTL.
	set_archive_settings(&f, "optional", 1).await;
	sqlx::query("UPDATE run_context_journals SET maintenance_at = NULL WHERE run_id = $1")
		.bind(run_id)
		.execute(f.driver())
		.await
		.unwrap();
	f.store.sweep_context_journals().await.unwrap();
	assert_eq!(event_count(&f, run_id).await, 0);
	let expired: String =
		sqlx::query_scalar("SELECT journal_state FROM run_context_journals WHERE run_id = $1")
			.bind(run_id)
			.fetch_one(f.driver())
			.await
			.unwrap();
	assert_eq!(expired, "Expired");
}

/// Ordered erasure on active Run / Subnode / unsettled Work Queue item: immediately
/// commits `Erased` read fence, cancels Run & dissolves Subnode, redacts evidence,
/// wipes derived memory/versions/amendments, sets `do_not_relearn`, and purges events.
#[rstest]
#[tokio::test]
async fn adr0219_ordered_erasure_preempts_active_run_and_blocks_relearning(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, None).await;
	let (_, task_id, run_id) = seed_active_journal(&f, &f.alice, 3).await;
	let driver = f.driver();
	let subnode_id = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO subnodes (id,tenant,node,creator_run_id,creator_task_id,creator_agent_id,creator_agent_version,leader_agent_id,leader_agent_version,allowance,thread_id,title,state,created_at,creation_key,creation_fingerprint) SELECT $1,tenant,$3||'/'||node,id,task_id,agent_id,agent_version,agent_id,agent_version,'{\"tools\":[],\"secrets\":[]}',thread_id,'Erase','active',now(),'k2','f2' FROM task_executions WHERE id=$2",
	)
	.bind(subnode_id)
	.bind(run_id)
	.bind(DEPLOYMENT)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("UPDATE tasks SET work_queue_item_task_id = id WHERE id = $1")
		.bind(task_id)
		.execute(driver)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO subnode_journal_items (subnode,tenant,node,card,queue,item,child_task,status,record) SELECT thread_id,tenant,node,thread_id,'evidence','page',task_id,'running','{\"summary\":\"secret\"}' FROM task_executions WHERE id=$1",
	)
	.bind(run_id)
	.execute(driver)
	.await
	.unwrap();
	let src = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO memory_sources (id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,$2,'run',$3,1,'personal','complete',false,0,'{}')",
	)
	.bind(src)
	.bind(TENANT)
	.bind(run_id.to_string())
	.execute(driver)
	.await
	.unwrap();
	let doc = f
		.insert_document(
			&MemoryScope::Tenant,
			"erased-journal-ep.md",
			DocumentKind::Episode,
			"Journal ep",
			"secret from journal",
			&[(
				None,
				ProvenanceRef {
					source_id: src,
					source_revision: 1,
					grant_id: None,
				},
			)],
		)
		.await;
	let amend_id = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO memory_amendments (id,tenant,document_id,stable_section_id,exact_wording,applicability,author_subject,confirmed_by,confirmed_at,inherited_provenance) VALUES ($1,$2,$3,'s','secret rule','always','alice','alice',now(),$4)",
	)
	.bind(amend_id)
	.bind(TENANT)
	.bind(doc.id)
	.bind(json!([{"source_id": src, "source_revision": 1}]))
	.execute(driver)
	.await
	.unwrap();

	f.store.erase_run_journal(TENANT, run_id).await.unwrap();

	assert_eq!(event_count(&f, run_id).await, 0);
	assert!(matches!(
		f.store.export(&f.tenancy(), run_id, run_id, None).await,
		Err(aidash_application::Error::JournalExpired)
	));
	let (phase, lease_cleared): (String, bool) =
		sqlx::query_as("SELECT phase, lease_owner IS NULL FROM task_executions WHERE id = $1")
			.bind(run_id)
			.fetch_one(driver)
			.await
			.unwrap();
	assert_eq!((phase.as_str(), lease_cleared), ("CANCELLED", true));
	let dissolved: bool =
		sqlx::query_scalar("SELECT state = 'dissolved' FROM subnodes WHERE id = $1")
			.bind(subnode_id)
			.fetch_one(driver)
			.await
			.unwrap();
	assert!(dissolved);
	let (item_status, item_record): (String, Value) =
		sqlx::query_as("SELECT status, record FROM subnode_journal_items WHERE child_task = $1")
			.bind(task_id)
			.fetch_one(driver)
			.await
			.unwrap();
	assert_eq!(
		(item_status.as_str(), item_record),
		("cancelled", json!({"status": "cancelled"}))
	);
	let wiped: bool = sqlx::query_scalar(
		"SELECT d.revoked AND d.body='' AND a.erased_at IS NOT NULL AND a.exact_wording='' AND s.do_not_relearn AND NOT EXISTS(SELECT 1 FROM memory_document_versions WHERE document_id=d.id) FROM memory_documents d JOIN memory_amendments a ON d.id=a.document_id JOIN memory_sources s ON s.id=$2 WHERE d.id=$1",
	)
	.bind(doc.id)
	.bind(src)
	.fetch_one(driver)
	.await
	.unwrap();
	assert!(wiped);
}
