//! End-to-end integration tests for Dreaming Memory Reconciliation (ADR 0262):
//! - Cross-topic Fact Supersession and winner-revocation resurrection of an emptied topic
//! - Human-only Fact-level Undo + pin blocking paraphrased re-supersession + pin clearing
//! - Erasure purging supersessions, provenance links, pins, states, and counter-evidence
//! - Host-confirmed Verified amendment protection + counter-evidence acknowledgement
//! - Shadow calibration mode & Stage 2 canonical source freshness holding stale verdicts
//! - Tenant cross-Node guard, and only shareable Node facts for the Tenant's model
//! - One turn per route and interval
use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::{
			models::memory_documents::{
				MemoryAmendment, MemoryDocument, MemoryDocumentVersion, MemoryDreamingRoutes,
				MemoryFactSupersession, MemoryFactSupersessionSource, MemoryFactUndoPin,
				MemoryReconciliationState, MemorySource, MemoryVerifiedCounterEvidence,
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
	documents::{DocumentKind, DocumentPath, PersonalOwner, ProvenanceRef, SourceRevocationKind},
	reconciliation::{ConditionCheck, ModelDecision, ReasonCode, episode_fact_id},
};
use reinhardt::{db::associations::ForeignKeyField, db::orm::Model};
use rstest::rstest;
use std::{
	collections::BTreeSet,
	sync::{Arc, Mutex},
};

const TENANT: &str = "acme";
const DEPLOYMENT: &str = "aidash://reconciliation-fixture";

struct Fixture {
	_db: DatabaseFixture,
	store: Store,
	node_a: NodeName,
	node_b: NodeName,
	alice: Actor,
	other: Actor,
}

fn fixture_policy() -> serde_json::Value {
	json!({
		"tenant": TENANT,
		"subjects": {
			"alice": {"kind": "user"},
			"admin": {"kind": "user"},
			"other": {"kind": "user"},
			"bot": {"kind": "agent", "node": NodeName::derived("sales")}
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
	external.initialize().await.unwrap();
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
	let other = mk_actor("other", 2).await;
	Fixture {
		_db: db,
		store,
		node_a,
		node_b,
		alice,
		other,
	}
}

/// Answers with the same decisions each time, and keeps what it was shown.
struct StubJudge {
	output: JudgeBatchOutput,
	shown: Mutex<Vec<Vec<String>>>,
}

impl StubJudge {
	fn new(decisions: Vec<ModelDecision>) -> Self {
		Self {
			output: JudgeBatchOutput { decisions },
			shown: Mutex::default(),
		}
	}
	fn calls(&self) -> usize {
		self.shown.lock().unwrap().len()
	}
}

#[async_trait]
impl ReconciliationJudge for StubJudge {
	async fn judge_stage1(
		&self,
		_outside: &mut OutsideTx,
		_scope: &MemoryScope,
		facts: &[EpisodeFactRecord],
		_amendments: &[VerifiedAmendmentRef],
	) -> aidash_application::Result<JudgeBatchOutput> {
		self.shown
			.lock()
			.unwrap()
			.push(facts.iter().map(|fact| fact.text.clone()).collect());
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
		_outside: &mut OutsideTx,
		_scope: &MemoryScope,
		canonical_source_key: &str,
	) -> aidash_application::Result<FreshnessStatus> {
		if self.stale_key.as_deref() == Some(canonical_source_key) {
			Ok(FreshnessStatus::NewerVersionQueued {
				canonical_source_key: canonical_source_key.into(),
				latest_revision: 2,
			})
		} else {
			Ok(FreshnessStatus::UpToDate)
		}
	}
}

async fn rooted<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	crate::database::run_owner(crate::database::run_root(work)).await
}

async fn cycle(
	store: &Store,
	scope: &MemoryScope,
	shadow: bool,
	judge: &StubJudge,
	stale_key: Option<&str>,
) -> reconciliation_store::PersistedCounts {
	let freshness = StubFreshness {
		stale_key: stale_key.map(str::to_owned),
	};
	rooted(async |outside| {
		run_reconciliation_cycle(outside, store, TENANT, scope, shadow, judge, &freshness).await
	})
	.await
	.unwrap()
	.1
}

fn supersede(winner: Uuid, loser: Uuid) -> ModelDecision {
	ModelDecision::Supersede {
		winner_fact_id: winner,
		loser_fact_id: loser,
		reason_code: ReasonCode::ExplicitReversal,
		confidence_millionths: 950_000,
		loser_conditions: vec![],
	}
}

fn duplicate(winner: Uuid, loser: Uuid) -> ModelDecision {
	ModelDecision::Duplicate {
		canonical_fact_id: winner,
		duplicate_fact_id: loser,
		reason_code: ReasonCode::SemanticDuplicate,
		confidence_millionths: 950_000,
		mutually_equivalent: true,
		loser_conditions: vec![],
	}
}

fn alice() -> MemoryScope {
	MemoryScope::Personal(PersonalOwner::Subject("alice".into()))
}

fn at(minutes: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(1_766_000_000, 0).unwrap() + chrono::Duration::minutes(minutes)
}

/// One fact that a Run of Alice learned.
async fn learned(store: &Store, topic: &str, text: &str, minutes: i64) -> (Uuid, Uuid, Uuid) {
	seed_structured_episode(
		store,
		&alice(),
		topic,
		text,
		"run",
		at(minutes),
		None,
		None,
		false,
	)
	.await
}

async fn withdraw(store: &Store, source: Uuid, kind: SourceRevocationKind) {
	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	fences::withdraw(&mut tx, TENANT, source, kind)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

async fn supersessions(store: &Store, actor: &Actor) -> Vec<SupersessionView> {
	rooted(async |outside| {
		list_supersessions(
			outside,
			store,
			actor.clone(),
			ListSupersessionsQuery {
				include_undone: false,
				include_shadow: false,
			},
		)
		.await
	})
	.await
	.unwrap()
	.supersessions
}

/// How many rows of a table are left.
macro_rules! left {
	($store:expr, $row:ty) => {{
		let tenancy = TenancyScope::tenant(TENANT).unwrap();
		let mut tx = $store.pool.begin(&tenancy).await.unwrap();
		let rows = <$row>::objects()
			.filter(<$row>::field_tenant().eq(TENANT))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		rows.len()
	}};
}

async fn route(store: &Store, owner: &str, by: &str, node: &NodeName) {
	let maintenance = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = store.pool.begin(&maintenance).await.unwrap();
	MemoryDreamingRoutes::objects()
		.insert_with_executor(
			&mut *tx,
			&MemoryDreamingRoutes {
				id: Uuid::new_v4(),
				tenant: TENANT.into(),
				owner: owner.into(),
				revision: 1,
				enabled: true,
				selection: Some(json!({}).into()),
				payer: Some(json!({}).into()),
				daily_calls: 8,
				deferral: None,
				configured_by: Some(by.into()),
				configured_node: Some(node.as_str().into()),
				reconciliation_mode: "shadow".into(),
				next_reconciliation: None,
			},
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_structured_episode(
	store: &Store,
	scope: &MemoryScope,
	topic_path: &str,
	text: &str,
	source_kind: &str,
	effective_at: DateTime<Utc>,
	canonical_source_key: Option<&str>,
	origin_node: Option<&str>,
	restricted: bool,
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
				metadata: json!({"third_party_restricted": restricted}).into(),
			},
		)
		.await
		.unwrap();
	let fact_id = episode_fact_id(source_id, 1, scope, 0, text);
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
		"third_party_restricted": restricted,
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
	let scope = alice();
	let (_, _, old) = learned(&fx.store, "topics/auth.md", "API timeout is 30 seconds", 0).await;
	let (new_src, _, new) = learned(
		&fx.store,
		"topics/timeouts.md",
		"API timeout is 60 seconds",
		10,
	)
	.await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/auth.md")
			.await
			.unwrap()
			.contains("30 seconds")
	);

	let judge = StubJudge::new(vec![supersede(new, old)]);
	let counts = cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(counts.supersessions, 1);
	// The old topic has no other fact.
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

	// A verdict in force needs no second call.
	cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(judge.calls(), 1);

	withdraw(&fx.store, new_src, SourceRevocationKind::Deletion).await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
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
	let scope = alice();
	let topic = "topics/style.md";
	let (_, _, old) = learned(&fx.store, topic, "Use tabs for indentation", 0).await;
	let (_, _, new) = learned(&fx.store, topic, "Use spaces for indentation", 5).await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	let judge = StubJudge::new(vec![supersede(new, old)]);
	cycle(&fx.store, &scope, false, &judge, None).await;

	// Only Alice sees and undoes what concerns her Personal memory.
	let listed = supersessions(&fx.store, &fx.alice).await;
	assert_eq!(listed.len(), 1);
	let id = listed[0].id;
	assert!(supersessions(&fx.store, &fx.other).await.is_empty());
	assert!(
		rooted(async |outside| {
			undo_supersession(outside, &fx.store, fx.other.clone(), id).await
		})
		.await
		.is_err()
	);
	let undone =
		rooted(async |outside| undo_supersession(outside, &fx.store, fx.alice.clone(), id).await)
			.await
			.unwrap();
	assert_eq!(undone.pinned_fact_id, old);
	let body = load_live_topic_body(&fx.store, &scope, topic)
		.await
		.unwrap();
	assert!(body.contains("Use tabs for indentation"));
	assert!(body.contains("Use spaces for indentation"));

	// A paraphrased rival cannot replace the pinned fact.
	let (_, _, third) = learned(&fx.store, topic, "Always indent with 4 spaces", 10).await;
	let rival = StubJudge::new(vec![supersede(third, old)]);
	let counts = cycle(&fx.store, &scope, false, &rival, None).await;
	assert_eq!((rival.calls(), counts.supersessions), (1, 0));
	assert!(
		load_live_topic_body(&fx.store, &scope, topic)
			.await
			.unwrap()
			.contains("Use tabs for indentation")
	);

	// Without the pin the same pair is compared again.
	let cleared = rooted(async |outside| {
		clear_undo_pin(outside, &fx.store, fx.alice.clone(), undone.pin_id).await
	})
	.await
	.unwrap();
	assert_eq!(cleared.fact_id, old);
	let counts = cycle(&fx.store, &scope, false, &rival, None).await;
	assert_eq!((rival.calls(), counts.supersessions), (2, 1));
}

/// Three topics hold an old statement, its paraphrase and what replaced both.
/// The verdict names only the old statement.
#[rstest]
#[case::lost_basis(false)]
#[case::undone(true)]
#[tokio::test]
async fn a_verdict_rebuilds_every_topic_that_its_class_reaches(
	#[future] database: DatabaseFixture,
	#[case] undo: bool,
) {
	let fx = setup(database.await).await;
	let scope = alice();
	let (_, _, old) = learned(&fx.store, "topics/auth.md", "Timeout is 30 seconds", 0).await;
	let (_, _, same) = learned(&fx.store, "topics/http.md", "Wait 30 s at most", 5).await;
	let (new_src, _, new) = learned(&fx.store, "topics/new.md", "Timeout is 60 seconds", 10).await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();

	let judge = StubJudge::new(vec![duplicate(same, old), supersede(new, old)]);
	let counts = cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(counts.supersessions, 2);
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	for path in ["topics/auth.md", "topics/http.md"] {
		assert!(
			load_live_topic_body(&fx.store, &scope, path)
				.await
				.is_none(),
			"{path} keeps a replaced statement"
		);
	}

	if undo {
		let id = supersessions(&fx.store, &fx.alice)
			.await
			.into_iter()
			.find(|view| view.winner_fact_id == new)
			.unwrap()
			.id;
		rooted(async |outside| undo_supersession(outside, &fx.store, fx.alice.clone(), id).await)
			.await
			.unwrap();
	} else {
		withdraw(&fx.store, new_src, SourceRevocationKind::Deletion).await;
	}
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	let body = load_live_topic_body(&fx.store, &scope, "topics/http.md")
		.await
		.expect("the topic of the representative comes back");
	assert!(body.contains("Wait 30 s at most"));
}

#[rstest]
#[tokio::test]
async fn an_undo_protects_the_fact_from_a_verdict_against_its_duplicate(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = alice();
	let (_, _, same) = learned(&fx.store, "topics/http.md", "Wait 30 s at most", 0).await;
	let (_, _, kept) = learned(&fx.store, "topics/auth.md", "Timeout is 30 seconds", 5).await;
	let (_, _, new) = learned(&fx.store, "topics/new.md", "Timeout is 60 seconds", 10).await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	let judge = StubJudge::new(vec![
		duplicate(kept, same),
		supersede(new, kept),
		supersede(new, same),
	]);
	let counts = cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(counts.supersessions, 3);

	let id = supersessions(&fx.store, &fx.alice)
		.await
		.into_iter()
		.find(|view| view.winner_fact_id == new && view.loser_fact_id == kept)
		.unwrap()
		.id;
	let undone =
		rooted(async |outside| undo_supersession(outside, &fx.store, fx.alice.clone(), id).await)
			.await
			.unwrap();
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/auth.md")
			.await
			.expect("a pinned fact stays in its topic")
			.contains("Timeout is 30 seconds")
	);

	// Without the pin, the verdict against the duplicate reaches it again.
	rooted(async |outside| {
		clear_undo_pin(outside, &fx.store, fx.alice.clone(), undone.pin_id).await
	})
	.await
	.unwrap();
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	assert!(
		load_live_topic_body(&fx.store, &scope, "topics/auth.md")
			.await
			.is_none()
	);
}

#[rstest]
#[tokio::test]
async fn erasure_purges_supersessions_pins_states_and_verified_counter_evidence(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = alice();
	let topic = "topics/ops.md";
	let (old_src, old_doc, old) =
		learned(&fx.store, topic, "Manual deploy only, except hotfixes", 0).await;
	let (new_src, _, new) = learned(&fx.store, topic, "Automated deploy enabled", 5).await;
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();

	let tenancy = TenancyScope::tenant(TENANT).unwrap();
	let amendment_id = Uuid::new_v4();
	{
		let mut tx = fx.store.pool.begin(&tenancy).await.unwrap();
		let topic_doc = MemoryDocument::objects()
			.filter(MemoryDocument::field_tenant().eq(TENANT))
			.filter(MemoryDocument::field_virtual_path().eq(topic))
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
					cleared_at: None,
					cleared_by: None,
					inherited_provenance: Vec::new().into(),
					erased_at: None,
				},
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	// The judge says nothing about the old fact and the confirmation, so that
	// pair stays open.
	let judge = StubJudge::new(vec![
		ModelDecision::Supersede {
			winner_fact_id: new,
			loser_fact_id: old,
			reason_code: ReasonCode::ExplicitReversal,
			confidence_millionths: 950_000,
			loser_conditions: vec![ConditionCheck {
				quoted_span: "except hotfixes".into(),
				covered_or_overridden: true,
			}],
		},
		ModelDecision::VerifiedConflict {
			amendment_id,
			fact_id: new,
			reason_code: ReasonCode::VerifiedConflict,
			confidence_millionths: 920_000,
		},
	]);
	let counts = cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(
		(
			counts.supersessions,
			counts.counter_evidence,
			counts.unresolved
		),
		(1, 1, 1)
	);
	let body = load_live_topic_body(&fx.store, &scope, topic)
		.await
		.unwrap();
	assert!(body.contains("Always require manual approval"), "{body}");
	assert!(body.contains("reason verified_conflict"), "{body}");

	let id = supersessions(&fx.store, &fx.alice).await[0].id;
	rooted(async |outside| undo_supersession(outside, &fx.store, fx.alice.clone(), id).await)
		.await
		.unwrap();
	assert_eq!(left!(fx.store, MemoryFactUndoPin), 1);

	withdraw(&fx.store, old_src, SourceRevocationKind::Erasure).await;
	assert_eq!(left!(fx.store, MemoryFactSupersession), 0);
	assert_eq!(left!(fx.store, MemoryFactSupersessionSource), 0);
	assert_eq!(left!(fx.store, MemoryFactUndoPin), 0, "pin of {old_doc}");
	assert_eq!(left!(fx.store, MemoryReconciliationState), 0);
	// This one names only the other fact.
	assert_eq!(left!(fx.store, MemoryVerifiedCounterEvidence), 1);

	withdraw(&fx.store, new_src, SourceRevocationKind::Erasure).await;
	assert_eq!(left!(fx.store, MemoryVerifiedCounterEvidence), 0);
}

#[rstest]
#[tokio::test]
async fn a_newer_version_holds_the_pair_and_enforcement_replaces_a_shadow_verdict(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let scope = alice();
	let topic = "topics/drive.md";
	let mut facts = vec![];
	for (text, minutes) in [("Retry count is 3", 0), ("Retry count is 5", 5)] {
		facts.push(
			seed_structured_episode(
				&fx.store,
				&scope,
				topic,
				text,
				"drive",
				at(minutes),
				Some("drive:spec"),
				None,
				false,
			)
			.await
			.2,
		);
	}
	test_root(async |outside| phase2::sweep_tenant(outside, &fx.store.pool, TENANT).await)
		.await
		.unwrap();
	let judge = StubJudge::new(vec![supersede(facts[1], facts[0])]);

	// Nobody pays for a verdict on a replaced text.
	let held = cycle(&fx.store, &scope, false, &judge, Some("drive:spec")).await;
	assert_eq!((held.supersessions, held.deferred), (0, 1));
	assert_eq!(judge.calls(), 0);

	let shadow = cycle(&fx.store, &scope, true, &judge, None).await;
	assert_eq!(shadow.supersessions, 1);
	assert!(supersessions(&fx.store, &fx.alice).await.is_empty());
	let body = load_live_topic_body(&fx.store, &scope, topic)
		.await
		.unwrap();
	assert!(body.contains("Retry count is 3") && body.contains("Retry count is 5"));

	let enforced = cycle(&fx.store, &scope, false, &judge, None).await;
	assert_eq!(enforced.supersessions, 1);
	assert_eq!(left!(fx.store, MemoryFactSupersession), 1);
	let body = load_live_topic_body(&fx.store, &scope, topic)
		.await
		.unwrap();
	assert!(!body.contains("Retry count is 3") && body.contains("Retry count is 5"));
}

#[rstest]
#[tokio::test]
async fn a_tenant_compares_only_shareable_facts_and_keeps_differences_between_nodes(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	let mut facts = vec![];
	for (node, text, minutes, restricted) in [
		(&fx.node_a, "Quote approval above 1M", 0, false),
		(&fx.node_b, "Quote approval above 500K", 10, false),
		(&fx.node_b, "Partner quotes go to Carol", 20, true),
	] {
		facts.push(
			seed_structured_episode(
				&fx.store,
				&MemoryScope::Node(node.clone()),
				"topics/approval.md",
				text,
				"drive",
				at(minutes),
				Some(&format!("drive:{text}")),
				Some(node.as_str()),
				restricted,
			)
			.await
			.2,
		);
	}
	let judge = StubJudge::new(vec![supersede(facts[1], facts[0])]);

	// A Tenant that does not learn from its Nodes compares nothing of theirs.
	cycle(&fx.store, &MemoryScope::Tenant, false, &judge, None).await;
	assert_eq!(judge.calls(), 0);

	route(&fx.store, "tenant", "admin", &fx.node_a).await;
	let counts = cycle(&fx.store, &MemoryScope::Tenant, false, &judge, None).await;
	assert_eq!((counts.supersessions, counts.unresolved), (0, 1));
	let mut shown = judge.shown.lock().unwrap().pop().unwrap();
	shown.sort();
	assert_eq!(
		shown,
		["Quote approval above 1M", "Quote approval above 500K"]
	);
}

#[rstest]
#[tokio::test]
async fn every_route_gets_one_turn_in_an_interval_and_keeps_its_node(
	#[future] database: DatabaseFixture,
) {
	let fx = setup(database.await).await;
	route(&fx.store, "subject:alice", "alice", &fx.node_b).await;
	route(&fx.store, "tenant", "admin", &fx.node_b).await;
	route(&fx.store, "default", "admin", &fx.node_b).await;
	let claim = async || {
		rooted(async |outside| dreaming::claim_reconciliations(outside, &fx.store, 1).await)
			.await
			.unwrap()
	};
	let mut claimed = vec![];
	for _ in 0..2 {
		let turn = claim().await;
		assert_eq!(turn.len(), 1);
		claimed.extend(turn);
	}
	assert!(claim().await.is_empty());
	claimed.sort_by(|a, b| b.principal.cmp(&a.principal));
	assert_eq!(claimed[0].scope, alice());
	assert_eq!(
		(claimed[1].scope.clone(), claimed[1].principal.as_str()),
		(MemoryScope::Tenant, "admin")
	);
	// Its Agents were approved there, not on the default Node.
	assert!((claimed.iter()).all(|route| route.node.as_ref() == Some(&fx.node_b)));
}
