//! Usage Records are dispatched under the worker lease and completed at most once.
use super::*;
use aidash_domain::projection::ProjectionVersion;
use aidash_domain::provider::usage::{
	ProviderCost, ProviderIdentity, ReportedUsage, UsageDispatch, UsageOutcome, UsagePurpose,
};
use reinhardt::query::{Alias, Expr, LockType, PostgresQueryBuilder, Query};

/// outcome, input, output, cache read, cache write, reasoning, cost, upstream cost,
/// estimated tokens, estimator, rejection class, completed.
type UsageRow = (
	String,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<i64>,
	Option<String>,
	Option<String>,
	bool,
);

async fn usage_row(store: &Store, attempt: Uuid) -> UsageRow {
	let sql = Query::select()
		.columns([
			Alias::new("outcome"),
			Alias::new("input_tokens"),
			Alias::new("output_tokens"),
			Alias::new("cache_read_tokens"),
			Alias::new("cache_write_tokens"),
			Alias::new("reasoning_tokens"),
			Alias::new("cost_nanocredits"),
			Alias::new("upstream_cost_nanocredits"),
			Alias::new("estimated_tokens"),
			Alias::new("estimator"),
			Alias::new("rejection_class"),
		])
		.expr(Expr::cust("completed_at IS NOT NULL"))
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(attempt)))
		.to_string(PostgresQueryBuilder);
	sqlx::query_as::<_, UsageRow>(&sql)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
}

fn dispatch(token: Uuid) -> UsageDispatch {
	UsageDispatch {
		attempt: Uuid::now_v7(),
		lease: token,
		response_epoch: 3,
		model_id: "model".into(),
		model_version: "1.0.0".into(),
		projection_version: ProjectionVersion::Native.number(),
		harness_contract: aidash_domain::harness_contract::HarnessContract::Structured4.number(),
		upstream_model: "vendor/model".into(),
		purpose: UsagePurpose::Main,
		model_call: None,
		requested_route: None,
		cache_identity: None,
	}
}

fn summary_attempt(
	run: &Run,
	dispatch: &UsageDispatch,
) -> aidash_domain::context::recovery::Attempt {
	use aidash_domain::context::recovery::{Attempt, Stage};
	Attempt {
		id: dispatch.attempt,
		run_id: run.id,
		stage: Stage::Summary,
		policy_version: "context-recovery/1".into(),
		provider: "summarizer@1.0.0#sha256:fixture".into(),
		source_from_seq: 1,
		source_through_seq: 1,
		base_revision: run.revision,
		observed_input_seq: run.observed_input_seq,
		before_tokens: 1234,
	}
}

async fn prepare_summary_usage(store: &Store, run: &Run, token: Uuid, dispatch: &UsageDispatch) {
	use aidash_application::ports::execution::ExecutionStore;
	let attempt = summary_attempt(run, dispatch);
	ExecutionStore::begin_compaction(
		&store.for_run((*ACME).clone()),
		run,
		token,
		&attempt,
		aidash_domain::context::recovery::SummaryAllowance {
			scope: aidash_domain::context::recovery::SummaryScope::Run,
			limit: 10,
		},
	)
	.await
	.unwrap();
}

fn unreported(outcome: &str, rejection: Option<&str>, completed: bool) -> UsageRow {
	(
		outcome.into(),
		None,
		None,
		None,
		None,
		None,
		None,
		None,
		None,
		None,
		rejection.map(Into::into),
		completed,
	)
}

#[rstest::rstest]
#[tokio::test]
async fn usage_records_complete_once_and_stale_dispatches_become_unknown(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let thread = store.create_thread(&ACME, "alice", "Usage").await.unwrap();
	let task = store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	common::local_run(&store, &ACME, &task, &agent).await;
	let token = Uuid::new_v4();
	let run = common::lease_entered_run(&store, token).await;
	let completed = dispatch(token);
	let reported = ReportedUsage {
		server_tool_use: std::collections::BTreeMap::from([("web_search_requests".into(), 2)]),
		input_tokens: Some(120),
		output_tokens: Some(30),
		cache_read_tokens: Some(100),
		cost: Some(ProviderCost {
			nanocredits: 123_400,
			upstream_nanocredits: None,
		}),
		..Default::default()
	};

	// Act / Assert: dispatch then completion writes only the reported counts.
	store
		.record_usage_dispatch(&ACME, &run, token, &completed)
		.await
		.unwrap();
	assert_eq!(
		usage_row(&store, completed.attempt).await,
		unreported("dispatched", None, false)
	);
	assert!(
		store
			.complete_usage_record(
				&ACME,
				&run,
				completed.attempt,
				&UsageOutcome::Completed(reported.clone())
			)
			.await
			.unwrap()
	);
	let key: (String, Uuid) =
		sqlx::query_as("SELECT node, card_id FROM inference_usage WHERE attempt_id = $1")
			.bind(completed.attempt)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(key, (run.node.as_str().to_owned(), thread.id));

	let expected = (
		"completed".to_owned(),
		Some(120),
		Some(30),
		Some(100),
		None,
		None,
		Some(123_400),
		None,
		None,
		None,
		None,
		true,
	);
	assert_eq!(usage_row(&store, completed.attempt).await, expected);
	let sql = Query::select()
		.column(Alias::new("server_tool_use"))
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(completed.attempt)))
		.to_string(PostgresQueryBuilder);
	let tool_use: Option<serde_json::Value> = sqlx::query_scalar(&sql)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(tool_use, Some(json!({"web_search_requests":2})));

	// Completion is at most once.
	assert!(
		!store
			.complete_usage_record(&ACME, &run, completed.attempt, &UsageOutcome::Unknown)
			.await
			.unwrap()
	);
	assert_eq!(usage_row(&store, completed.attempt).await, expected);

	// An attempt left dispatched by a crash becomes unknown at the next dispatch.
	let interrupted = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &interrupted)
		.await
		.unwrap();
	let rejected = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &rejected)
		.await
		.unwrap();
	assert_eq!(
		usage_row(&store, interrupted.attempt).await,
		unreported("unknown", None, true)
	);
	assert_eq!(usage_row(&store, completed.attempt).await, expected);
	assert!(
		!store
			.complete_usage_record(
				&ACME,
				&run,
				interrupted.attempt,
				&UsageOutcome::Completed(reported)
			)
			.await
			.unwrap()
	);
	assert_eq!(
		usage_row(&store, interrupted.attempt).await,
		unreported("unknown", None, true)
	);

	// A provider rejection keeps its class and no counts.
	assert!(
		store
			.complete_usage_record(
				&ACME,
				&run,
				rejected.attempt,
				&UsageOutcome::Rejected {
					class: "provider_rejected".into()
				}
			)
			.await
			.unwrap()
	);
	assert_eq!(
		usage_row(&store, rejected.attempt).await,
		unreported("rejected", Some("provider_rejected"), true)
	);

	// Another worker's token cannot dispatch for this Run.
	assert!(
		store
			.record_usage_dispatch(&ACME, &run, Uuid::new_v4(), &dispatch(token))
			.await
			.is_err()
	);
	cleanup(store, &url, &schema).await;
}

async fn leased_run(store: &Store, token: Uuid) -> Run {
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let thread = store.create_thread(&ACME, "alice", "Usage").await.unwrap();
	let task = store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	common::local_run(store, &ACME, &task, &agent).await;
	common::lease_entered_run(store, token).await
}

/// The worker's retained authority transaction keeps key-share locks on its Run
/// (rows it inserts reference the Run) while the attempt is dispatched. The
/// lease fence must not wait for that transaction, which only ends after
/// provider I/O starts.
#[rstest::rstest]
#[tokio::test]
async fn dispatch_does_not_wait_for_the_workers_own_run_references(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let mut authority = store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)))
			.lock(LockType::KeyShare)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *authority)
	.await
	.unwrap();
	let attempt = dispatch(token);

	// Act
	let dispatched = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		store.record_usage_dispatch(&ACME, &run, token, &attempt),
	)
	.await;

	// Assert
	dispatched
		.expect("dispatch must not wait for the authority transaction")
		.unwrap();
	authority.rollback().await.unwrap();
	assert_eq!(
		usage_row(&store, attempt.attempt).await,
		unreported("dispatched", None, false)
	);
	cleanup(store, &url, &schema).await;
}

/// A crashed worker's attempt becomes unknown when its lease is recovered, even
/// if the recovered Run never dispatches another inference.
#[rstest::rstest]
#[tokio::test]
async fn recovering_an_expired_lease_finalizes_its_dispatched_attempts(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let crashed = Uuid::new_v4();
	let run = leased_run(&store, crashed).await;
	let auxiliary = UsageDispatch {
		purpose: UsagePurpose::Summary,
		..dispatch(crashed)
	};
	prepare_summary_usage(&store, &run, crashed, &auxiliary).await;
	store
		.record_usage_dispatch(&ACME, &run, crashed, &auxiliary)
		.await
		.unwrap();
	let attempt = dispatch(crashed);
	store
		.record_usage_dispatch(&ACME, &run, crashed, &attempt)
		.await
		.unwrap();
	// A live lease is not recoverable; this also completes the recovery scan.
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	sqlx::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(
				Alias::new("lease_until"),
				Expr::cust("CURRENT_TIMESTAMP - INTERVAL '1 SECOND'"),
			)
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	// Act
	let recovered = store.lease_run(Uuid::new_v4(), 30).await.unwrap().unwrap();

	// Assert
	assert!(recovered.recovery.lease_recoveries > 0);
	assert_eq!(
		usage_row(&store, auxiliary.attempt).await,
		unreported("unknown", None, true)
	);
	assert_eq!(
		usage_row(&store, attempt.attempt).await,
		unreported("unknown", None, true)
	);
	assert!(
		!store
			.complete_usage_record(&ACME, &run, attempt.attempt, &UsageOutcome::Unknown)
			.await
			.unwrap()
	);
	cleanup(store, &url, &schema).await;
}

async fn cache_identity(store: &Store, attempt: Uuid) -> Option<String> {
	let sql = Query::select()
		.column(Alias::new("cache_identity"))
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(attempt)))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar::<_, Option<String>>(&sql)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
}

/// A salted attempt records its Stable Prefix cache identity; an unsalted
/// one leaves it unknown rather than empty (ADR 0018).
#[rstest::rstest]
#[tokio::test]
async fn usage_records_keep_the_cache_identity_of_salted_attempts(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let legacy = dispatch(token);
	let native = UsageDispatch {
		attempt: Uuid::now_v7(),
		projection_version: ProjectionVersion::Native.number(),
		cache_identity: Some("prefix-digest".into()),
		..dispatch(token)
	};

	// Act
	for attempt in [&legacy, &native] {
		store
			.record_usage_dispatch(&ACME, &run, token, attempt)
			.await
			.unwrap();
	}

	// Assert
	assert_eq!(cache_identity(&store, legacy.attempt).await, None);
	assert_eq!(
		cache_identity(&store, native.attempt).await.as_deref(),
		Some("prefix-digest")
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn summary_usage_is_independent_from_main_and_keeps_prompt_free_evidence(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let auxiliary = UsageDispatch {
		purpose: UsagePurpose::Summary,
		model_call: Some(
			aidash_domain::model_call::Dispatch::new(
				aidash_domain::model_call::Purpose::CompactionSummary,
				&aidash_domain::provider::ModelRequest {
					context: aidash_domain::provider::ModelContext::native_data(
						&serde_json::json!({"history":"private summary source"}),
					),
					..Default::default()
				},
			)
			.unwrap(),
		),
		requested_route: Some("fixture-route".into()),
		..dispatch(token)
	};
	let main = dispatch(token);
	prepare_summary_usage(&store, &run, token, &auxiliary).await;
	for attempt in [&auxiliary, &main] {
		store
			.record_usage_dispatch(&ACME, &run, token, attempt)
			.await
			.unwrap();
	}
	assert_eq!(
		usage_row(&store, auxiliary.attempt).await,
		unreported("dispatched", None, false)
	);
	let identity = ProviderIdentity {
		reported_model: Some("upstream/served".into()),
		reported_provider: Some("fixture-provider".into()),
		reported_route: Some("fixture-route".into()),
		provider_request_id: Some("provider-request-1".into()),
	};
	let usage = ReportedUsage {
		input_tokens: Some(60),
		provider_identity: Some(identity.clone()),
		..Default::default()
	};
	aidash_application::ports::execution::ExecutionStore::complete_model_call(
		&store.for_run((*ACME).clone()),
		&run,
		auxiliary.attempt,
		&UsageOutcome::Completed(usage),
		aidash_domain::model_call::Outcome::Accepted,
	)
	.await
	.unwrap();
	let summary: (Uuid, Uuid, String, String) = sqlx::query_as(
		"SELECT m.run_id, m.stint_id, m.purpose, m.outcome
		 FROM context_compaction_attempts c JOIN model_calls m ON c.model_call_id = m.id
		 JOIN inference_usage u ON u.model_call_id = m.id AND u.stint_id IS NULL
		 WHERE c.id = $1 AND u.attempt_id = $1",
	)
	.bind(auxiliary.attempt)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	let stint: Uuid =
		sqlx::query_scalar("SELECT id FROM stints WHERE run_id = $1 AND ended_at IS NULL")
			.bind(run.id)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		summary,
		(
			run.id,
			stint,
			"compaction_summary".into(),
			"accepted".into()
		)
	);
	let sql = Query::select()
		.columns(
			[
				"purpose",
				"requested_route",
				"provider_identity",
				"shadow_estimates",
				"calibration_sample",
				"cost_nanocredits",
			]
			.map(Alias::new),
		)
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col("attempt_id").eq(Expr::value(auxiliary.attempt)))
		.to_string(PostgresQueryBuilder);
	let evidence = sqlx::query_as::<
		_,
		(
			String,
			Option<String>,
			Option<serde_json::Value>,
			Option<serde_json::Value>,
			Option<bool>,
			Option<i64>,
		),
	>(&sql)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		evidence,
		(
			"summary".into(),
			Some("fixture-route".into()),
			Some(serde_json::to_value(identity).unwrap()),
			None,
			None,
			None
		)
	);
	assert_eq!(
		usage_row(&store, main.attempt).await,
		unreported("dispatched", None, false)
	);
	cleanup(store, &url, &schema).await;
}

// Compile the production query document at its owning boundary without a
// test-only visibility export from the operations app.
#[path = "../../../operations/services/diagnostics/evaluation.rs"]
mod evaluation_queries;

/// Evaluation diagnostics execute against the migrated schema, preserve unknown
/// costs and recovery evidence, and obey the caller's Tenant RLS scope.
#[rstest::rstest]
#[tokio::test]
async fn evaluation_export_keeps_usage_and_recovery_without_private_context(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let mut run = leased_run(&store, token).await;
	run.context.legacy_summary = "private prompt must never leave diagnostics".into();
	run.context.compactions = 3;
	let context = serde_json::to_value(&run.context).unwrap();
	let update = Query::update()
		.table(Alias::new("task_executions"))
		.value_expr(Alias::new("context"), Expr::value(context))
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&update)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let attempt = UsageDispatch {
		cache_identity: Some("opaque-prefix-digest".into()),
		..dispatch(token)
	};
	store
		.record_usage_dispatch(&ACME, &run, token, &attempt)
		.await
		.unwrap();
	store
		.complete_usage_record(&ACME, &run, attempt.attempt, &UsageOutcome::Unknown)
		.await
		.unwrap();
	let document = evaluation_queries::document();
	let mut exported = serde_json::Map::new();
	let mut tx = store.pool.begin(&ACME).await.unwrap();
	for (table, query) in document.as_object().unwrap() {
		let rows: Vec<serde_json::Value> =
			aidash_server::database::native::query_scalar(query.as_str().unwrap())
				.scalar_all(&mut *tx)
				.await
				.unwrap();
		exported.insert(table.clone(), serde_json::json!(rows));
	}
	tx.rollback().await.unwrap();
	let usage = &exported["inference_usage"][0];
	assert_eq!(usage["attempt_id"], serde_json::json!(attempt.attempt));
	assert_eq!(usage["outcome"], "unknown");
	assert!(usage["cost_nanocredits"].is_null());
	assert_eq!(usage["cache_identity"], "opaque-prefix-digest");
	let recovery = &exported["run_recovery"][0];
	assert_eq!(recovery["run_id"], serde_json::json!(run.id));
	assert_eq!(recovery["compactions"], 3);
	assert_eq!(recovery["overflow_attempts"], 0);
	let text = serde_json::to_string(&exported).unwrap();
	assert!(!text.contains("private prompt"));
	assert!(!text.contains(&token.to_string()));
	let unrelated = aidash_application::tenancy::TenancyScope::tenant("unrelated").unwrap();
	let mut tx = store.pool.begin(&unrelated).await.unwrap();
	for query in document.as_object().unwrap().values() {
		let rows: Vec<serde_json::Value> =
			aidash_server::database::native::query_scalar(query.as_str().unwrap())
				.scalar_all(&mut *tx)
				.await
				.unwrap();
		assert!(rows.is_empty());
	}
	tx.rollback().await.unwrap();
	cleanup(store, &url, &schema).await;
}

/// The same unavailable outcome can occur before I/O, after I/O, or in a
/// historical row with unknown dispatch state. Only the explicit false flag
/// proves that a missing provider Usage Record means no call occurred.
#[rstest::rstest]
#[tokio::test]
async fn summary_dispatch_proof_is_atomic_and_independent_from_compaction_outcome(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	use aidash_application::ports::execution::ExecutionStore;
	use aidash_domain::context::recovery::{Outcome, Settlement};
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let mut expected = std::collections::BTreeMap::new();
	let mut physical = None;
	for (historical, dispatched) in [(true, false), (false, false), (false, true)] {
		let dispatch = UsageDispatch {
			purpose: UsagePurpose::Summary,
			..dispatch(token)
		};
		prepare_summary_usage(&store, &run, token, &dispatch).await;
		if historical {
			let sql = Query::update()
				.table(Alias::new("context_compaction_attempts"))
				.value_expr(
					Alias::new("provider_dispatched"),
					Expr::value(Option::<bool>::None),
				)
				.and_where(Expr::col("id").eq(Expr::value(dispatch.attempt)))
				.to_string(PostgresQueryBuilder);
			sqlx::query(&sql)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		}
		if dispatched {
			store
				.record_usage_dispatch(&ACME, &run, token, &dispatch)
				.await
				.unwrap();
			store
				.complete_usage_record(&ACME, &run, dispatch.attempt, &UsageOutcome::Unknown)
				.await
				.unwrap();
			physical = Some(dispatch.attempt);
		}
		ExecutionStore::settle_compaction(
			&store.for_run((*ACME).clone()),
			&run,
			token,
			dispatch.attempt,
			&Settlement {
				outcome: Outcome::Unavailable,
				reason: None,
				candidate_digest: None,
				after_tokens: None,
			},
		)
		.await
		.unwrap();
		expected.insert(
			dispatch.attempt.to_string(),
			if historical { None } else { Some(dispatched) },
		);
	}
	let document = evaluation_queries::document();
	let mut tx = store.pool.begin(&ACME).await.unwrap();
	let journals: Vec<serde_json::Value> = aidash_server::database::native::query_scalar(
		document["context_compaction_attempts"].as_str().unwrap(),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	let usage: Vec<serde_json::Value> = aidash_server::database::native::query_scalar(
		document["inference_usage"].as_str().unwrap(),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(journals.len(), 3);
	for row in journals {
		assert_eq!(row["outcome"], "unavailable");
		assert_eq!(
			row["provider_dispatched"],
			serde_json::json!(expected[row["attempt_id"].as_str().unwrap()])
		);
	}
	assert_eq!(usage.len(), 1);
	assert_eq!(usage[0]["attempt_id"], serde_json::json!(physical.unwrap()));
	assert_eq!(usage[0]["outcome"], "unknown");
	// A caller cannot create a physical Summary Usage Record without its
	// matching open journal. The failed transaction retains neither row.
	let orphan = UsageDispatch {
		purpose: UsagePurpose::Summary,
		..dispatch(token)
	};
	assert!(
		store
			.record_usage_dispatch(&ACME, &run, token, &orphan)
			.await
			.is_err()
	);
	let count: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("inference_usage"))
			.and_where(Expr::col("attempt_id").eq(Expr::value(orphan.attempt)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(count, 0);
	// Only the historical unknown and the dispatched failure count. Neither
	// abandoning a lease nor discarding a stale answer starts a new interval.
	use aidash_domain::context::recovery::{SummaryAllowance, SummaryScope};
	use aidash_domain::provider::progress::{InferenceAttemptId, ProgressOutcome};
	let allowance = SummaryAllowance {
		scope: SummaryScope::UntilAccepted,
		limit: 2,
	};
	let scope = (*ACME).clone();
	let worker_store = store.for_run(scope);
	let next = summary_attempt(&run, &orphan);
	for accept in [false, true] {
		let result = worker_store
			.begin_compaction(&run, token, &next, allowance)
			.await;
		assert!(
			matches!(result, Err(aidash_application::Error::SummaryExhausted(block))
				if block.details.used == 2 && block.details.scope == SummaryScope::UntilAccepted),
			"{result:?}"
		);
		let attempt = InferenceAttemptId::new();
		store
			.start_inference(&ACME, run.id, token, attempt)
			.await
			.unwrap();
		if accept {
			// Only saving the ordinary response accepts the attempt. The
			// worker releases its lease in the same transaction.
			let mut response = run.clone();
			response.state = aidash_domain::run_state::RunState::ToolCall(Box::new(
				common::tool_call(serde_json::json!({
					"included_input_seq": run.observed_input_seq,
					"response":{"text":"accepted","tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
					"cursor":0
				})),
			));
			store
				.save_run(&ACME, &response, token, "model.completed")
				.await
				.unwrap();
		} else {
			store
				.finish_inference(&ACME, run.id, token, attempt, ProgressOutcome::Discarded)
				.await
				.unwrap();
		}
	}
	let resumed = common::lease_entered_run(&store, token).await;
	assert_eq!(resumed.id, run.id);
	let next = summary_attempt(&resumed, &orphan);
	let explicit = SummaryAllowance {
		scope: SummaryScope::Run,
		limit: 3,
	};
	assert!(
		matches!(worker_store.begin_compaction(&resumed, token, &next, explicit).await,
		Err(aidash_application::Error::SummaryExhausted(block)) if block.details.used == 3)
	);
	worker_store
		.begin_compaction(&resumed, token, &next, allowance)
		.await
		.unwrap();
	cleanup(store, &url, &schema).await;
}

async fn ledger(store: &Store) -> (i64, i64) {
	sqlx::query_as(
		"SELECT COALESCE(SUM(spent_nanocredits), 0)::bigint, COALESCE(SUM(unpriced_calls), 0)::bigint FROM budget_spend WHERE tenant = 'acme'",
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap()
}

/// A model call's reported cost, or one unpriced call, reaches the Budget
/// ledger; a Tenant Budget at its Hard Limit refuses the next dispatch with
/// its action, and raising the limit lets it through (#1012).
#[rstest::rstest]
#[tokio::test]
async fn budget_ledger_records_spend_and_a_hard_limit_refuses_dispatch(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, _url, _schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let priced = dispatch(token);
	let reported = ReportedUsage {
		cost: Some(ProviderCost {
			nanocredits: 150_000,
			upstream_nanocredits: None,
		}),
		..Default::default()
	};
	// Act: one priced call, then one whose cost no provider reported.
	store
		.record_usage_dispatch(&ACME, &run, token, &priced)
		.await
		.unwrap();
	store
		.complete_usage_record(
			&ACME,
			&run,
			priced.attempt,
			&UsageOutcome::Completed(reported),
		)
		.await
		.unwrap();
	let unpriced = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &unpriced)
		.await
		.unwrap();
	store
		.complete_usage_record(
			&ACME,
			&run,
			unpriced.attempt,
			&UsageOutcome::Completed(ReportedUsage::default()),
		)
		.await
		.unwrap();
	// Assert
	assert_eq!(ledger(&store).await, (150_000, 1));

	// Arrange: a Tenant Budget whose Hard Limit the spend has reached.
	let budget = Uuid::now_v7();
	sqlx::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 100000, 'stop', '{}', 1, now(), 'alice', now())")
		.bind(budget)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	// Act / Assert: Stop, then Sleep, refuse without recording a dispatch.
	let refused = dispatch(token);
	let stopped = store
		.record_usage_dispatch(&ACME, &run, token, &refused)
		.await
		.unwrap_err();
	assert!(
		matches!(
			stopped,
			aidash_server::Error::BudgetExhausted { stop: true, .. }
		),
		"{stopped:?}"
	);
	sqlx::query("UPDATE budgets SET on_hard_limit = 'sleep' WHERE id = $1")
		.bind(budget)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let sleeping = store
		.record_usage_dispatch(&ACME, &run, token, &refused)
		.await
		.unwrap_err();
	assert!(
		matches!(
			sleeping,
			aidash_server::Error::BudgetExhausted { stop: false, .. }
		),
		"{sleeping:?}"
	);
	let recorded: i64 =
		sqlx::query_scalar("SELECT count(*) FROM inference_usage WHERE attempt_id = $1")
			.bind(refused.attempt)
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(recorded, 0);
	// Act / Assert: a raised limit lets the same call through.
	sqlx::query("UPDATE budgets SET hard_limit_nanocredits = 1000000000 WHERE id = $1")
		.bind(budget)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	store
		.record_usage_dispatch(&ACME, &run, token, &refused)
		.await
		.unwrap();
}

/// An attempt a newer dispatch made unknown still finishes at the provider,
/// which bills it: its late completion is not written to the record, but the
/// Budget ledger takes its cost (#1012).
#[rstest::rstest]
#[tokio::test]
async fn a_late_completion_of_an_abandoned_attempt_still_reaches_the_budget_ledger(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange: a dispatched attempt that the next dispatch of its purpose
	// made unknown.
	let (store, _url, _schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let stale = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &stale)
		.await
		.unwrap();
	store
		.record_usage_dispatch(&ACME, &run, token, &dispatch(token))
		.await
		.unwrap();
	assert_eq!(usage_row(&store, stale.attempt).await.0, "unknown");
	// Act: its completion arrives after all.
	let written = store
		.complete_usage_record(
			&ACME,
			&run,
			stale.attempt,
			&UsageOutcome::Completed(ReportedUsage {
				cost: Some(ProviderCost {
					nanocredits: 70_000,
					upstream_nanocredits: None,
				}),
				..Default::default()
			}),
		)
		.await
		.unwrap();
	// Assert: the record stays unknown; the ledger has the cost.
	assert!(!written);
	assert_eq!(usage_row(&store, stale.attempt).await.0, "unknown");
	assert_eq!(ledger(&store).await, (70_000, 0));
}

#[rstest::rstest]
#[case(
	aidash_domain::model_call::Purpose::CompactionSummary,
	UsagePurpose::Summary
)]
#[case(aidash_domain::model_call::Purpose::McpSampling, UsagePurpose::Main)]
#[tokio::test]
async fn retried_model_calls_record_late_usage_once_under_the_original_owner(
	#[future(awt)]
	#[from(store)]
	fixture: StoreFixture,
	#[case] purpose: aidash_domain::model_call::Purpose,
	#[case] lane: UsagePurpose,
) {
	use aidash_application::ports::execution::ExecutionStore;
	use aidash_domain::model_call::{Dispatch, Outcome};
	let (store, _, _) = fixture.parts();
	let worker = Uuid::new_v4();
	let run = leased_run(&store, worker).await;
	let call = Dispatch::new(purpose, &Default::default())
		.unwrap()
		.with_retry_key("original-request");
	let first = UsageDispatch {
		model_call: Some(call.clone()),
		purpose: lane,
		..dispatch(worker)
	};
	if lane == UsagePurpose::Summary {
		prepare_summary_usage(&store, &run, worker, &first).await;
	}
	store
		.record_usage_dispatch(&ACME, &run, worker, &first)
		.await
		.unwrap();

	// Complete the initial recovery scan while the original lease is live.
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	sqlx::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(
				Alias::new("lease_until"),
				Expr::value(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH),
			)
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	let replacement = Uuid::new_v4();
	let recovered = common::lease_entered_run(&store, replacement).await;
	assert_eq!(recovered.id, run.id);
	assert!(recovered.recovery.lease_recoveries > run.recovery.lease_recoveries);
	assert_eq!(usage_row(&store, first.attempt).await.0, "unknown");

	let original_digest = call.request_digest.clone();
	let mut retried_call = call;
	if lane == UsagePurpose::Summary {
		// A truncated summary can retry with a smaller body under the same key.
		retried_call.request_digest = format!("sha256:{}", "1".repeat(64));
		assert_ne!(retried_call.request_digest, original_digest);
	}
	let retry = UsageDispatch {
		model_call: Some(retried_call),
		purpose: lane,
		..dispatch(replacement)
	};
	if lane == UsagePurpose::Summary {
		prepare_summary_usage(&store, &recovered, replacement, &retry).await;
	}
	store
		.record_usage_dispatch(&ACME, &recovered, replacement, &retry)
		.await
		.unwrap();
	let late = UsageOutcome::Completed(ReportedUsage {
		input_tokens: Some(5),
		cost: Some(ProviderCost {
			nanocredits: 70_000,
			upstream_nanocredits: None,
		}),
		..Default::default()
	});
	let scoped = store.for_run((*ACME).clone());
	for _ in 0..2 {
		scoped
			.complete_model_call(&run, first.attempt, &late, Outcome::Accepted)
			.await
			.unwrap();
	}
	let call_query = Query::select()
		.columns(["outcome", "usage", "request_digest"])
		.from("model_calls")
		.and_where(Expr::col("id").eq(Expr::value(first.attempt)))
		.to_string(PostgresQueryBuilder);
	let active: (Option<String>, serde_json::Value, String) = sqlx::query_as(&call_query)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		(active.0, &active.1["input_tokens"]),
		(None, &json!(5)),
		"a late attempt supplies facts without closing the retry"
	);
	assert_eq!(active.2, original_digest);
	assert_eq!(ledger(&store).await, (70_000, 0));
	let accepted = UsageOutcome::Completed(ReportedUsage {
		input_tokens: Some(10),
		cost: Some(ProviderCost {
			nanocredits: 30_000,
			upstream_nanocredits: None,
		}),
		..Default::default()
	});
	scoped
		.complete_model_call(&recovered, retry.attempt, &accepted, Outcome::Accepted)
		.await
		.unwrap();
	let attempts: Vec<Uuid> = sqlx::query_scalar(
		&Query::select()
			.column("model_call_id")
			.from("inference_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(attempts, [first.attempt, first.attempt]);
	let accepted: (String, serde_json::Value, String) = sqlx::query_as(&call_query)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(accepted.0, "accepted");
	assert_eq!(accepted.1["input_tokens"], json!(15));
	assert_eq!(ledger(&store).await, (100_000, 0));
}
