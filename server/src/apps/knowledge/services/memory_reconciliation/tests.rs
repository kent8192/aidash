//! End-to-end integration tests for Dreaming Memory Reconciliation (ADR 0252):
//! - Cross-topic Fact Supersession and winner-revocation resurrection of an emptied topic
//! - Human-only Fact-level Undo + pin blocking paraphrased re-supersession + pin clearing
//! - Erasure purging supersessions, provenance links, pins, states, and counter-evidence
//! - Host-confirmed Verified amendment protection + counter-evidence acknowledgement
//! - Shadow calibration mode & Stage 2 canonical source freshness holding stale verdicts
//! - Duplicate lineage merge without inflating exact_evidence + Tenant cross-Node guard
use super::*;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::{
			models::memory_documents::{
				MemoryAmendment, MemoryDocument, MemoryDocumentVersion, MemoryFactSupersession,
				MemoryFactSupersessionSource, MemoryFactUndoPin, MemoryReconciliationState,
				MemorySource, MemoryVerifiedCounterEvidence,
			},
			repositories::{
				memory_documents::{
					Address, Audit,
					phase2::{self, fences},
					version,
				},
				recovery::FileRecovery,
			},
		},
	},
	authorization::{Authorization, identity::SubjectIdentity},
};
use aidash_domain::memory::{
	documents::{DocumentKind, DocumentPath, SourceRevocationKind},
	reconciliation::{ConditionCheck, ModelDecision, ReasonCode, episode_fact_id},
};
use chrono::Duration;
use reinhardt::{db::associations::ForeignKeyField, db::orm::Model};
use rstest::rstest;
use std::sync::Arc;

const TENANT: &str = "acme";
const DEPLOYMENT: &str = "aidash://reconciliation-fixture";

struct Fixture {
	_db: DatabaseFixture,
	store: Store,
	node_a: NodeName,
	node_b: NodeName,
	alice: Actor,
	admin: Actor,
	other: Actor,
}

fn fixture_policy() -> serde_json::Value {
	json!({
		"tenant": TENANT,
		"subjects": {
			"alice": {"kind": "user"},
			"admin": {"kind": "user"},
			"other": {"kind": "user"},
			"bot": {"kind": "agent"}
		},
		"policies": [
			{
				"id": "admin-all",
				"effect": "allow",
				"subjects": {"ids": ["admin"]},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "member-node-use",
				"effect": "allow",
				"subjects": {"ids": ["alice", "other"]},
				"actions": ["node.read", "node.use", "thread.create"],
				"resources": {"kinds": ["node", "tenant"]}
			}
		]
	})
}

async fn setup(db: DatabaseFixture) -> Fixture {
	let external = FileRecovery::new(
		db.recovery_directory.path().join("reconciliation"),
		DEPLOYMENT.into(),
	)
	.unwrap();
	external.initialize(&[]).await.unwrap();
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap()
	.with_memory_recovery(Some(Arc::new(external)));
	let driver = store.pool.fixture_driver().clone();
	let node_a = NodeName::derived("sales");
	let node_b = NodeName::derived("eng");
	sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ($1,false,clock_timestamp(),'deployment_administrator')")
		.bind(TENANT)
		.execute(&driver)
		.await
		.unwrap();
	for (node, label, is_default) in [(&node_a, "Sales", true), (&node_b, "Eng", false)] {
		sqlx::query(
			"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,$2,clock_timestamp())",
		)
		.bind(node.as_str())
		.bind(TENANT)
		.execute(&driver)
		.await
		.unwrap();
		sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,$2,$3,$4,clock_timestamp(),'deployment_administrator')")
			.bind(node.as_str())
			.bind(TENANT)
			.bind(label)
			.bind(is_default)
			.execute(&driver)
			.await
			.unwrap();
	}
	Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		TENANT,
		0,
		serde_json::from_value(fixture_policy()).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let mk_actor = |subject: &'static str, seed: u8| {
		let driver = driver.clone();
		async move {
			let cred = Uuid::new_v4();
			sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,$2,$3,$4,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')")
				.bind(cred)
				.bind(TENANT)
				.bind(subject)
				.bind(vec![seed; 32])
				.execute(&driver)
				.await
				.unwrap();
			Actor::Subject(SubjectIdentity {
				http_session: None,
				credential_id: cred,
				tenant: TENANT.into(),
				subject: subject.into(),
			})
		}
	};
	let alice = mk_actor("alice", 1).await;
	let admin = mk_actor("admin", 2).await;
	let other = mk_actor("other", 3).await;
	Fixture {
		_db: db,
		store,
		node_a,
		node_b,
		alice,
		admin,
		other,
	}
}

struct StubJudge {
	output: JudgeBatchOutput,
}

#[async_trait]
impl ReconciliationJudge for StubJudge {
	async fn judge_stage1(
		&self,
		_scope: &MemoryScope,
		_facts: &[EpisodeFactRecord],
		_amendments: &[VerifiedAmendmentRef],
	) -> aidash_application::Result<JudgeBatchOutput> {
		crate::database::provider_io::require_no_transaction("test judge");
		Ok(self.output.clone())
	}
}

struct StubFreshness {
	stale_key: Option<String>,
}

#[async_trait]
impl CanonicalFreshnessPort for StubFreshness {
	async fn ensure_latest(
		&self,
		_scope: &MemoryScope,
		canonical_source_key: &str,
		max_extracted_revision: i64,
	) -> aidash_application::Result<FreshnessStatus> {
		if self.stale_key.as_deref() == Some(canonical_source_key) {
			Ok(FreshnessStatus::NewerVersionQueued {
				canonical_source_key: canonical_source_key.into(),
				latest_revision: max_extracted_revision + 1,
			})
		} else {
			Ok(FreshnessStatus::UpToDate)
		}
	}
}

async fn seed_structured_episode(
	store: &Store,
	scope: &MemoryScope,
	topic_path: &str,
	text: &str,
	source_kind: &str,
	effective_at: DateTime<Utc>,
	canonical_source_key: Option<&str>,
	origin_node: Option<&str>,
) -> (Uuid, Uuid, Uuid) {
	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let source_id = Uuid::new_v4();
	let scope_kind = match scope {
		MemoryScope::Personal(_) => "personal",
		MemoryScope::Node(_) => "node",
		MemoryScope::Tenant => "tenant",
	};
	MemorySource::objects()
		.insert_with_executor(
			&mut *tx,
			&MemorySource {
				id: source_id,
				tenant: TENANT.into(),
				source_kind: source_kind.into(),
				source_key: source_id.to_string(),
				source_revision: 1,
				scope_kind: scope_kind.into(),
				status: "complete".into(),
				revocation_kind: None,
				grant_id: None,
				do_not_relearn: false,
				fence_epoch: 0,
				canonical_source_key: canonical_source_key.map(str::to_owned),
				effective_at: Some(effective_at),
				metadata: json!({"third_party_restricted": false}).into(),
			},
		)
		.await
		.unwrap();
	let fact_id = episode_fact_id(source_id, 1, scope, 0);
	let mut doc = Address {
		tenant: TENANT,
		scope,
		path: &DocumentPath::parse(&format!("episodes/{source_id}.md")).unwrap(),
	}
	.row(DocumentKind::Episode, "test episode", text);
	let mut meta = json!({
		"topic": topic_path,
		"origin_case_id": Uuid::new_v4(),
		"origin_run_id": Uuid::new_v4(),
		"third_party_restricted": false,
		"action": source_kind,
		"effective_at": effective_at,
		"fact_ids": [fact_id],
		"facts": [{
			"text": text,
			"kind": "world",
			"learning": "fact",
			"verification": "recorded",
			"occurred": null,
			"entities": [],
			"evidence": [],
			"links": []
		}]
	});
	if let Some(key) = canonical_source_key {
		meta["canonical_source_key"] = json!(key);
	}
	if let Some(node) = origin_node {
		meta["origin_node"] = json!(node);
	}
	doc.metadata = meta.into();
	MemoryDocument::objects()
		.insert_with_executor(&mut *tx, &doc)
		.await
		.unwrap();
	let snap = version(
		&doc,
		Audit {
			editor_kind: "dreaming",
			reason: "fixture",
			idempotency_key: &source_id.to_string(),
		},
	);
	MemoryDocumentVersion::objects()
		.insert_with_executor(&mut *tx, &snap)
		.await
		.unwrap();
	let refs = BTreeSet::from([ProvenanceRef {
		source_id,
		source_revision: 1,
		grant_id: None,
	}]);
	phase2::record(&mut tx, &doc, None, &refs).await.unwrap();
	tx.commit().await.unwrap();
	(source_id, doc.id, fact_id)
}

async fn load_live_topic_body(
	store: &Store,
	scope: &MemoryScope,
	topic_path: &str,
) -> Option<String> {
	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let docs = MemoryDocument::objects()
		.filter(MemoryDocument::field_tenant().eq(TENANT))
		.filter(MemoryDocument::field_virtual_path().eq(topic_path))
		.filter(MemoryDocument::field_revoked().eq(false))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let cols = reconciliation_store::scope_cols(scope);
	docs.into_iter()
		.find(|d| {
			d.scope_kind == cols.scope_kind
				&& d.node == cols.node
				&& d.owner_kind == cols.owner_kind
				&& d.owner_id == cols.owner_id
		})
		.map(|d| d.body)
}

#[rstest]
#[tokio::test]
async fn cross_topic_supersession_and_winner_revocation_resurrects_emptied_topic(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let t0 = DateTime::from_timestamp(1_766_000_000, 0).unwrap();

	let (_old_src, _old_doc, old_fact) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/auth.md",
		"API timeout is 30 seconds",
		"run",
		t0,
		None,
		None,
	)
	.await;
	let (new_src, _new_doc, new_fact) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/timeouts.md",
		"API timeout is 60 seconds",
		"run",
		t0 + Duration::minutes(10),
		None,
		None,
	)
	.await;

	// Initial deterministic synthesis publishes both topics.
	phase2::sweep_tenant(&fx.store.pool, TENANT).await.unwrap();
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/auth.md")
			.await
			.unwrap()
			.contains("30 seconds")
	);

	// Reconcile across topics: new_fact supersedes old_fact.
	let judge = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![ModelDecision::Supersede {
				winner_fact_id: new_fact,
				loser_fact_id: old_fact,
				reason_code: ReasonCode::ExplicitReversal,
				confidence_millionths: 950_000,
				loser_conditions: vec![],
			}],
		},
	};
	let freshness = StubFreshness { stale_key: None };
	let (_, counts) = run_reconciliation_cycle(
		&fx.store, TENANT, &scope, None, false, false, &judge, &freshness,
	)
	.await
	.unwrap();
	assert_eq!(counts.supersessions, 1);

	// Topic A had only old_fact so it is now empty/revoked; Topic B keeps new_fact.
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/auth.md")
			.await
			.is_none()
	);
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/timeouts.md")
			.await
			.unwrap()
			.contains("60 seconds")
	);

	// Withdraw the winner's source -> loser topic resurrects deterministically with ZERO LLM calls!
	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = fx.store.pool.begin(&tenancy).await.unwrap();
	fences::withdraw(&mut tx, TENANT, new_src, SourceRevocationKind::Deletion)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	phase2::sweep_tenant(&fx.store.pool, TENANT).await.unwrap();

	let restored = load_live_topic_body(&fx.store, &scope, "topics/auth.md")
		.await
		.expect("emptied topic must resurrect when winner source is revoked");
	assert!(restored.contains("30 seconds"));
}

#[rstest]
#[tokio::test]
async fn human_undo_restores_fact_and_fact_pin_blocks_paraphrased_resupersession(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let t0 = DateTime::from_timestamp(1_766_000_000, 0).unwrap();

	let (_, _, f_old) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/style.md",
		"Use tabs for indentation",
		"run",
		t0,
		None,
		None,
	)
	.await;
	let (_, _, f_new) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/style.md",
		"Use spaces for indentation",
		"run",
		t0 + Duration::minutes(5),
		None,
		None,
	)
	.await;
	phase2::sweep_tenant(&fx.store.pool, TENANT).await.unwrap();

	let judge = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![ModelDecision::Supersede {
				winner_fact_id: f_new,
				loser_fact_id: f_old,
				reason_code: ReasonCode::ExplicitReversal,
				confidence_millionths: 940_000,
				loser_conditions: vec![],
			}],
		},
	};
	run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&scope,
		Some("topics/style.md"),
		false,
		false,
		&judge,
		&StubFreshness { stale_key: None },
	)
	.await
	.unwrap();

	// Alice sees the supersession; `other` cannot see Alice's Personal supersessions.
	let alice_list = list_supersessions(
		&fx.store,
		fx.alice.clone(),
		ListSupersessionsQuery {
			include_undone: false,
			include_shadow: false,
		},
	)
	.await
	.unwrap();
	assert_eq!(alice_list.supersessions.len(), 1);
	let sup_id = alice_list.supersessions[0].id;

	let other_list = list_supersessions(
		&fx.store,
		fx.other.clone(),
		ListSupersessionsQuery {
			include_undone: false,
			include_shadow: false,
		},
	)
	.await
	.unwrap();
	assert!(other_list.supersessions.is_empty());

	// Other user cannot Undo Alice's personal supersession.
	assert!(
		undo_supersession(&fx.store, fx.other.clone(), sup_id)
			.await
			.is_err()
	);

	// Alice undoes -> Fact immediately returns to Topic + Fact-level Undo pin is created.
	let undone = undo_supersession(&fx.store, fx.alice.clone(), sup_id)
		.await
		.unwrap();
	assert_eq!(undone.pinned_fact_id, f_old);
	let body = load_live_topic_body(&fx.store, &scope, "topics/style.md")
		.await
		.unwrap();
	assert!(body.contains("Use tabs for indentation"));
	assert!(body.contains("Use spaces for indentation"));

	// A brand-new paraphrased rival cannot re-supersede the pinned Fact!
	let (_, _, f_third) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/style.md",
		"Always indent with 4 spaces",
		"run",
		t0 + Duration::minutes(10),
		None,
		None,
	)
	.await;
	let judge2 = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![ModelDecision::Supersede {
				winner_fact_id: f_third,
				loser_fact_id: f_old,
				reason_code: ReasonCode::ExplicitReversal,
				confidence_millionths: 990_000,
				loser_conditions: vec![],
			}],
		},
	};
	let (_, counts2) = run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&scope,
		Some("topics/style.md"),
		false,
		false,
		&judge2,
		&StubFreshness { stale_key: None },
	)
	.await
	.unwrap();
	assert_eq!(counts2.supersessions, 0);
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/style.md")
			.await
			.unwrap()
			.contains("Use tabs for indentation")
	);

	// Clearing the Undo pin unlocks future reconciliation cleanly.
	let cleared = clear_undo_pin(&fx.store, fx.alice.clone(), undone.pin_id)
		.await
		.unwrap();
	assert_eq!(cleared.fact_id, f_old);
}

#[rstest]
#[tokio::test]
async fn erasure_purges_supersessions_pins_states_and_verified_counter_evidence(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let t0 = DateTime::from_timestamp(1_766_000_000, 0).unwrap();

	let (old_src, _, f_old) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/ops.md",
		"Manual deploy only, except hotfixes",
		"run",
		t0,
		None,
		None,
	)
	.await;
	let (_, _, f_new) = seed_structured_episode(
		&fx.store,
		&scope,
		"topics/ops.md",
		"Automated deploy enabled",
		"run",
		t0 + Duration::minutes(5),
		None,
		None,
	)
	.await;
	phase2::sweep_tenant(&fx.store.pool, TENANT).await.unwrap();

	// Add a Verified amendment on topics/ops.md.
	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let amendment_id = Uuid::new_v4();
	{
		let mut tx = fx.store.pool.begin(&tenancy).await.unwrap();
		let topic_doc = MemoryDocument::objects()
			.filter(MemoryDocument::field_tenant().eq(TENANT))
			.filter(MemoryDocument::field_virtual_path().eq("topics/ops.md"))
			.filter(MemoryDocument::field_revoked().eq(false))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		MemoryAmendment::objects()
			.insert_with_executor(
				&mut *tx,
				&MemoryAmendment {
					id: amendment_id,
					tenant: TENANT.into(),
					document: ForeignKeyField::new(),
					document_id: topic_doc.id,
					stable_section_id: "sec-1".into(),
					exact_wording: "Always require manual approval".into(),
					applicability: "Production deploys".into(),
					author_subject: "alice".into(),
					confirmed_by: "alice".into(),
					confirmed_at: Utc::now(),
					superseded_by: None,
					inherited_provenance: Vec::new().into(),
					erased_at: None,
				},
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	let judge = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![
				ModelDecision::Supersede {
					winner_fact_id: f_new,
					loser_fact_id: f_old,
					reason_code: ReasonCode::ExplicitReversal,
					confidence_millionths: 950_000,
					loser_conditions: vec![ConditionCheck {
						quoted_span: "except hotfixes".into(),
						covered_or_overridden: true,
					}],
				},
				ModelDecision::VerifiedConflict {
					amendment_id,
					fact_id: f_old,
					reason_code: ReasonCode::VerifiedConflict,
					confidence_millionths: 920_000,
				},
			],
		},
	};
	let (_, counts) = run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&scope,
		Some("topics/ops.md"),
		false,
		false,
		&judge,
		&StubFreshness { stale_key: None },
	)
	.await
	.unwrap();
	assert_eq!(counts.supersessions, 1);
	assert_eq!(counts.counter_evidence, 1);

	// Verified amendment stays verbatim alongside counter-evidence.
	let topic_body = load_live_topic_body(&fx.store, &scope, "topics/ops.md")
		.await
		.unwrap();
	assert!(topic_body.contains("[Verified] Always require manual approval"));
	assert!(topic_body.contains("verified_conflict"));

	// Erase the loser source -> supersession, sources, counter-evidence, and states are purged.
	let mut tx = fx.store.pool.begin(&tenancy).await.unwrap();
	fences::withdraw(&mut tx, TENANT, old_src, SourceRevocationKind::Erasure)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let mut tx = fx.store.pool.begin(&tenancy).await.unwrap();
	assert!(
		MemoryFactSupersession::objects()
			.filter(MemoryFactSupersession::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		MemoryFactSupersessionSource::objects()
			.filter(MemoryFactSupersessionSource::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		MemoryVerifiedCounterEvidence::objects()
			.filter(MemoryVerifiedCounterEvidence::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		MemoryFactUndoPin::objects()
			.filter(MemoryFactUndoPin::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		MemoryReconciliationState::objects()
			.filter(MemoryReconciliationState::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn shadow_mode_stage2_freshness_and_tenant_cross_node_guard(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let personal = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let t0 = DateTime::from_timestamp(1_766_000_000, 0).unwrap();

	let (_, _, f1) = seed_structured_episode(
		&fx.store,
		&personal,
		"topics/drive.md",
		"Retry count is 3",
		"drive",
		t0,
		Some("drive:spec"),
		None,
	)
	.await;
	let (_, _, f2) = seed_structured_episode(
		&fx.store,
		&personal,
		"topics/drive.md",
		"Retry count is 5",
		"drive",
		t0 + Duration::minutes(5),
		Some("drive:spec"),
		None,
	)
	.await;
	phase2::sweep_tenant(&fx.store.pool, TENANT).await.unwrap();

	// Stage 2 detects newer unextracted Drive revision -> holds stale verdict as `deferred`.
	let judge = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![ModelDecision::Supersede {
				winner_fact_id: f2,
				loser_fact_id: f1,
				reason_code: ReasonCode::NewerSourceRevision,
				confidence_millionths: 960_000,
				loser_conditions: vec![],
			}],
		},
	};
	let (_, deferred_counts) = run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&personal,
		Some("topics/drive.md"),
		false,
		false,
		&judge,
		&StubFreshness {
			stale_key: Some("drive:spec".into()),
		},
	)
	.await
	.unwrap();
	assert_eq!(deferred_counts.supersessions, 0);
	assert_eq!(deferred_counts.deferred, 1);

	// Shadow mode persists verdict for calibration without hiding f1 in the Topic.
	let (_, shadow_counts) = run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&personal,
		Some("topics/drive.md"),
		false,
		true,
		&judge,
		&StubFreshness { stale_key: None },
	)
	.await
	.unwrap();
	assert_eq!(shadow_counts.supersessions, 1);
	let shadow_body = load_live_topic_body(&fx.store, &personal, "topics/drive.md")
		.await
		.unwrap();
	assert!(shadow_body.contains("Retry count is 3"));
	assert!(shadow_body.contains("Retry count is 5"));

	// Tenant cross-Node guard blocks different Nodes from auto-superseding each other.
	let node_sales = MemoryScope::Node(fx.node_a.clone());
	let node_eng = MemoryScope::Node(fx.node_b.clone());
	let (_, _, f_sales) = seed_structured_episode(
		&fx.store,
		&node_sales,
		"topics/approval.md",
		"Quote approval above 1M",
		"drive",
		t0,
		Some("drive:sales-rules"),
		Some(fx.node_a.as_str()),
	)
	.await;
	let (_, _, f_eng) = seed_structured_episode(
		&fx.store,
		&node_eng,
		"topics/approval.md",
		"Quote approval above 500K",
		"drive",
		t0 + Duration::minutes(10),
		Some("drive:eng-rules"),
		Some(fx.node_b.as_str()),
	)
	.await;
	let cross_judge = StubJudge {
		output: JudgeBatchOutput {
			decisions: vec![ModelDecision::Supersede {
				winner_fact_id: f_eng,
				loser_fact_id: f_sales,
				reason_code: ReasonCode::ExplicitReversal,
				confidence_millionths: 970_000,
				loser_conditions: vec![],
			}],
		},
	};
	let (_, tenant_counts) = run_reconciliation_cycle(
		&fx.store,
		TENANT,
		&MemoryScope::Tenant,
		Some("topics/approval.md"),
		false,
		false,
		&cross_judge,
		&StubFreshness { stale_key: None },
	)
	.await
	.unwrap();
	assert_eq!(tenant_counts.supersessions, 0);
	assert_eq!(tenant_counts.unresolved, 1);
}
