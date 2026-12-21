//! Usage Records are dispatched under the worker lease and completed at most once.
use super::*;
use aidash_domain::projection::ProjectionVersion;
use aidash_domain::provider::estimate::{
	ByteEstimate, CALIBRATION_WINDOW, EstimateSnapshot, FRAMING_RESERVE, TokenEncoding,
};
use aidash_domain::provider::usage::{
	ProviderCost, ProviderIdentity, ReportedUsage, ShadowEstimate, UsageDispatch, UsageOutcome,
	UsagePurpose,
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
	i64,
	String,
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

/// 200 bytes of basis, a 10-token output reservation and the framing reserve:
/// a 1,234-token byte estimate.
const BYTES: ByteEstimate = ByteEstimate {
	basis: 200,
	media: 0,
	output: 10,
	framing: FRAMING_RESERVE,
	tokenized: None,
};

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
		shadow_estimates: vec![],
		estimate: EstimateSnapshot::conservative(0).request_estimate(&BYTES),
		calibration_sample: false,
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
		before_tokens: dispatch.estimate.tokens,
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
		1234,
		"bytes".into(),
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
	// A duplicate insert fails in its own transaction. The Usage Record
	// still settles and charges exactly once below.
	use aidash_domain::provider::cache::{Diagnostic, Previous};
	let diagnostic = Diagnostic {
		snapshot: Default::default(),
		evidence: Default::default(),
	};
	assert!(matches!(
		store
			.previous_cache_request(&ACME, run.id, completed.attempt, UsagePurpose::Main, None)
			.await
			.unwrap(),
		Previous::First
	));
	// Both Runs exist and there is no earlier witness. Neither a foreign
	// key nor a duplicate can mask an ownership check that was skipped.
	let second_thread = store
		.create_thread(&ACME, "alice", "Other usage")
		.await
		.unwrap();
	let second_task = store
		.create_task(&ACME, second_thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	let second = common::local_run(&store, &ACME, &second_task, &agent).await;
	assert_ne!(run.id, second.id);
	// A missing dispatch is distinct from an owned first request, even
	// when the supplied Run itself exists in the correct Tenant.
	for (owner, attempt) in [(second.id, completed.attempt), (run.id, Uuid::new_v4())] {
		assert!(
			store
				.previous_cache_request(&ACME, owner, attempt, UsagePurpose::Main, None)
				.await
				.is_err()
		);
	}
	assert!(
		store
			.record_cache_diagnostic(&ACME, second.id, completed.attempt, &diagnostic)
			.await
			.is_err()
	);
	let other = aidash_application::tenancy::TenancyScope::tenant("unrelated").unwrap();
	assert!(
		store
			.record_cache_diagnostic(&other, run.id, completed.attempt, &diagnostic)
			.await
			.is_err()
	);
	assert!(
		store
			.previous_cache_request(&other, run.id, completed.attempt, UsagePurpose::Main, None)
			.await
			.is_err()
	);
	store
		.record_cache_diagnostic(&ACME, run.id, completed.attempt, &diagnostic)
		.await
		.unwrap();
	assert!(
		store
			.record_cache_diagnostic(&ACME, run.id, completed.attempt, &diagnostic)
			.await
			.is_err()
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
		1234,
		"bytes".to_owned(),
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

	// An outage can park a Run more than once without reaching the
	// adapter. Keep these attempts on the ledger but look past both
	// when linking the next real request to the last 120 input tokens.
	for _ in 0..2 {
		let parked = dispatch(token);
		store
			.record_usage_dispatch(&ACME, &run, token, &parked)
			.await
			.unwrap();
		assert!(
			store
				.complete_usage_record(&ACME, &run, parked.attempt, &UsageOutcome::not_dispatched())
				.await
				.unwrap()
		);
		assert_eq!(
			usage_row(&store, parked.attempt).await,
			unreported("rejected", Some("not_dispatched"), true)
		);
	}

	// An attempt left dispatched by a crash becomes unknown at the next dispatch.
	let interrupted = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &interrupted)
		.await
		.unwrap();
	let Previous::Known(previous) = store
		.previous_cache_request(&ACME, run.id, interrupted.attempt, UsagePurpose::Main, None)
		.await
		.unwrap()
	else {
		panic!("missing previous request");
	};
	assert_eq!(previous.attempt, completed.attempt);
	assert_eq!((previous.input, previous.output), (Some(120), Some(30)));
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

	assert!(matches!(
		store
			.previous_cache_request(&ACME, run.id, rejected.attempt, UsagePurpose::Main, None)
			.await
			.unwrap(),
		Previous::Gap
	));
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
	let mut authority = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *authority,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::KeyShare,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)))
			.to_owned(),
	)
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

/// Failure delivery can save a terminal Run before a dispatched inference
/// records its outcome. No later lease or dispatch will recover that attempt.
#[rstest::rstest]
#[tokio::test]
async fn terminal_failure_closes_only_unsettled_run_usage(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let mut run = leased_run(&store, token).await;
	let settled = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &settled)
		.await
		.unwrap();
	let reported = ReportedUsage {
		input_tokens: Some(120),
		output_tokens: Some(30),
		..Default::default()
	};
	assert!(
		store
			.complete_usage_record(
				&ACME,
				&run,
				settled.attempt,
				&UsageOutcome::Completed(reported)
			)
			.await
			.unwrap()
	);
	let original = usage_row(&store, settled.attempt).await;
	let interrupted = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &interrupted)
		.await
		.unwrap();
	assert_eq!(
		usage_row(&store, interrupted.attempt).await,
		unreported("dispatched", None, false)
	);

	run.state = aidash_server::domain::RunState::Failed(aidash_server::domain::TerminalState {});
	store
		.save_run(&ACME, &run, token, "execution.failed")
		.await
		.unwrap();

	assert_eq!(
		usage_row(&store, interrupted.attempt).await,
		unreported("unknown", None, true)
	);
	assert_eq!(usage_row(&store, settled.attempt).await, original);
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
			.table(Alias::new("run_leases"))
			.value_expr(
				Alias::new("until"),
				Expr::cust("CURRENT_TIMESTAMP - INTERVAL '1 SECOND'"),
			)
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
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

/// A tokenized estimate is stored under its own confidence, which the
/// database check admits since execution/0034 (#276).
#[rstest::rstest]
#[tokio::test]
async fn usage_records_admit_tokenized_estimates(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let tokenized = UsageDispatch {
		estimate: EstimateSnapshot::tokenized(4, TokenEncoding::O200kBase, None).request_estimate(
			&ByteEstimate {
				tokenized: Some(50),
				..BYTES
			},
		),
		..dispatch(token)
	};

	// Act
	store
		.record_usage_dispatch(&ACME, &run, token, &tokenized)
		.await
		.unwrap();

	// Assert
	let sql = Query::select()
		.columns([
			Alias::new("estimator"),
			Alias::new("estimate_confidence"),
			Alias::new("estimated_tokens"),
		])
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(tokenized.attempt)))
		.to_string(PostgresQueryBuilder);
	let row = sqlx::query_as::<_, (String, String, i64)>(&sql)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		row,
		(
			"tokenized".into(),
			"tokenized".into(),
			50 + 10 + FRAMING_RESERVE as i64
		)
	);
	cleanup(store, &url, &schema).await;
}

/// byte basis, output reservation, ratio, upstream model, calibration sample.
type EstimateParts = (Option<i64>, Option<i64>, Option<i64>, Option<String>, bool);

async fn estimate_parts(store: &Store, attempt: Uuid) -> EstimateParts {
	let sql = Query::select()
		.columns([
			Alias::new("byte_basis"),
			Alias::new("output_reservation"),
			Alias::new("estimate_ratio_ppm"),
			Alias::new("upstream_model"),
			Alias::new("calibration_sample"),
		])
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(attempt)))
		.to_string(PostgresQueryBuilder);
	sqlx::query_as::<_, EstimateParts>(&sql)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn sample_columns(store: &Store) -> Vec<String> {
	let sql = Query::select()
		.column(Alias::new("column_name"))
		.from((Alias::new("information_schema"), Alias::new("columns")))
		.and_where(Expr::col(Alias::new("table_schema")).eq(Expr::cust("current_schema()")))
		.and_where(
			Expr::col(Alias::new("table_name")).eq(Expr::value("estimate_calibration_samples")),
		)
		.order_by(Alias::new("column_name"), reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar::<_, String>(&sql)
		.fetch_all(store.pool.fixture_driver())
		.await
		.unwrap()
}

/// Only a complete calibration-sample attempt becomes a Deployment-wide
/// sample, and the sample carries no Run, Tenant or attempt identifier
/// (ADR 0017).
#[rstest::rstest]
#[tokio::test]
async fn complete_sample_attempts_record_anonymous_calibration_samples(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let calibrated = UsageDispatch {
		estimate: EstimateSnapshot::calibrated(4, 250_000, 20).request_estimate(&BYTES),
		calibration_sample: true,
		..dispatch(token)
	};
	let excluded = dispatch(token);
	let rejected = UsageDispatch {
		calibration_sample: true,
		..dispatch(token)
	};
	let reported = ReportedUsage {
		input_tokens: Some(60),
		output_tokens: Some(5),
		..Default::default()
	};

	// Act
	for (attempt, outcome) in [
		(&calibrated, UsageOutcome::Completed(reported.clone())),
		(&excluded, UsageOutcome::Completed(reported.clone())),
		(
			&rejected,
			UsageOutcome::Rejected {
				class: "context_overflow".into(),
			},
		),
	] {
		store
			.record_usage_dispatch(&ACME, &run, token, attempt)
			.await
			.unwrap();
		assert!(
			store
				.complete_usage_record(&ACME, &run, attempt.attempt, &outcome)
				.await
				.unwrap()
		);
	}

	// Assert
	assert_eq!(
		estimate_parts(&store, calibrated.attempt).await,
		(
			Some(200),
			Some(10),
			Some(250_000),
			Some("vendor/model".into()),
			true
		)
	);
	assert_eq!(
		estimate_parts(&store, excluded.attempt).await,
		(
			Some(200),
			Some(10),
			None,
			Some("vendor/model".into()),
			false
		)
	);
	let samples = store
		.calibration_samples("vendor/model", ProjectionVersion::Native.number())
		.await
		.unwrap();
	assert_eq!(
		samples,
		vec![aidash_domain::provider::estimate::CalibrationSample {
			byte_basis: 200,
			prompt_tokens: 60,
		}]
	);
	assert!(
		store
			.calibration_samples("vendor/model", 2)
			.await
			.unwrap()
			.is_empty()
	);
	assert_eq!(
		sample_columns(&store).await,
		[
			"byte_basis",
			"completed_at",
			"id",
			"projection_version",
			"prompt_tokens",
			"upstream_model"
		]
	);
	cleanup(store, &url, &schema).await;
}

/// Each key keeps only its newest calibration window, newest first.
#[rstest::rstest]
#[tokio::test]
async fn calibration_samples_keep_only_the_newest_window_per_key(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let extra = 5;
	let complete = async |upstream_model: &str, prompt_tokens: u64| {
		let attempt = UsageDispatch {
			upstream_model: upstream_model.into(),
			calibration_sample: true,
			..dispatch(token)
		};
		store
			.record_usage_dispatch(&ACME, &run, token, &attempt)
			.await
			.unwrap();
		let reported = ReportedUsage {
			input_tokens: Some(prompt_tokens),
			..Default::default()
		};
		assert!(
			store
				.complete_usage_record(
					&ACME,
					&run,
					attempt.attempt,
					&UsageOutcome::Completed(reported)
				)
				.await
				.unwrap()
		);
	};
	for tokens in 1..=(CALIBRATION_WINDOW + extra) as u64 {
		complete("vendor/model", tokens).await;
	}
	// Another key is pruned on its own.
	complete("other/model", 7).await;

	// Act
	let samples = store
		.calibration_samples("vendor/model", ProjectionVersion::Native.number())
		.await
		.unwrap();

	// Assert
	assert_eq!(samples.len(), CALIBRATION_WINDOW);
	assert_eq!(
		samples
			.iter()
			.map(|sample| sample.prompt_tokens)
			.collect::<Vec<_>>(),
		((extra as u64 + 1)..=(CALIBRATION_WINDOW + extra) as u64)
			.rev()
			.collect::<Vec<_>>()
	);
	assert_eq!(
		store
			.calibration_samples("other/model", ProjectionVersion::Native.number())
			.await
			.unwrap()
			.len(),
		1
	);
	cleanup(store, &url, &schema).await;
}

/// Auxiliary calls retain their independent terminal write, and cannot add
/// calibration samples. Facts survive at-most-once completion and export intact.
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
	let snapshot = EstimateSnapshot::calibrated(3, 250_000, 20);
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
		shadow_estimates: vec![ShadowEstimate {
			snapshot,
			estimate: snapshot.request_estimate(&BYTES),
		}],
		calibration_sample: true, // The persistence boundary enforces main-only calibration.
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
			bool,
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
			Some(serde_json::to_value(&auxiliary.shadow_estimates).unwrap()),
			false,
			None
		)
	);
	assert!(
		store
			.calibration_samples("vendor/model", ProjectionVersion::Native.number())
			.await
			.unwrap()
			.is_empty()
	);
	assert_eq!(
		usage_row(&store, main.attempt).await,
		unreported("dispatched", None, false)
	);
	cleanup(store, &url, &schema).await;
}

// Use the registered command so this also exercises the production joins
// and the same CLI used by the offline evaluator and operators.
async fn diagnostics(args: &[&str], stdin: Option<String>) -> serde_json::Value {
	use tokio::io::AsyncWriteExt as _;
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aidash"));
	command
		.arg("diagnostics")
		.args(args)
		.env_clear()
		.env("TOKIO_WORKER_THREADS", "2")
		.kill_on_drop(true)
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped());
	let mut child = command.spawn().unwrap();
	if let Some(text) = stdin {
		let mut pipe = child.stdin.take().unwrap();
		pipe.write_all(text.as_bytes()).await.unwrap();
	}
	let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
		.await
		.unwrap()
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	serde_json::from_slice(&output.stdout).unwrap()
}

async fn cache_report(store: &Store, filter: serde_json::Value) -> serde_json::Value {
	let query = diagnostics(&["cache", "--filter", &filter.to_string()], None).await;
	let mut tx = store.pool.begin(&ACME).await.unwrap();
	let rows: Vec<serde_json::Value> =
		aidash_server::database::native::query_scalar(query["cache"].as_str().unwrap())
			.scalar_all(&mut *tx)
			.await
			.unwrap();
	tx.rollback().await.unwrap();
	let input = rows
		.iter()
		.map(|row| format!("{row}\n"))
		.collect::<String>();
	for key in [
		"digest",
		"instructions",
		"snapshot",
		"cache_identity",
		"session",
	] {
		assert!(!input.contains(key));
	}
	diagnostics(&["cache", "--reduce"], Some(input)).await
}

/// Evaluation diagnostics execute against the migrated schema, preserve unknown
/// costs and recovery evidence, and obey the caller's Tenant RLS scope.
#[rstest::rstest]
#[tokio::test]
async fn evaluation_export_keeps_usage_and_recovery_without_private_context(
	#[future(awt)]
	#[from(super::management::management_process)]
	_process_slot: tokio::sync::SemaphorePermit<'static>,
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let token = Uuid::new_v4();
	let mut run = leased_run(&store, token).await;
	run.context.legacy_summary = "private prompt must never leave diagnostics".into();
	run.context.compactions = 3;
	run.context.recovery.window_permille = 750;
	run.context.recovery.overflow_attempts = 2;
	run.context.recovery.overflow_request_tokens = Some(7000);
	run.context.estimate.demoted = true;
	let context = serde_json::to_value(&run.context).unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(Alias::new("context"), Expr::value(context))
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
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
	let document = diagnostics(&["evaluation"], None).await;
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
	assert_eq!(recovery["overflow_attempts"], 2);
	assert_eq!(recovery["window_permille"], 750);
	assert_eq!(recovery["estimator_demoted"], true);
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
	#[from(super::management::management_process)]
	_process_slot: tokio::sync::SemaphorePermit<'static>,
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
	let document = diagnostics(&["evaluation"], None).await;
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
			.table(Alias::new("run_leases"))
			.value_expr(
				Alias::new("until"),
				Expr::value(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH),
			)
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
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

/// Distinct Memory operations can share a model and Run while requiring
/// different instructions. A missing diagnostic still breaks the chain.
#[rstest::rstest]
#[tokio::test]
async fn cache_history_compares_each_memory_role_to_its_own_previous_attempt(
	#[future(awt)]
	#[from(store)]
	fixture: StoreFixture,
) {
	use aidash_domain::{
		model_call::{Dispatch, Purpose},
		provider::cache::{Diagnostic, MemoryRole, Previous, Snapshot},
	};
	let (store, _, _) = fixture.parts();
	let worker = Uuid::new_v4();
	let run = leased_run(&store, worker).await;
	let mut attempts = Vec::new();
	for role in [
		MemoryRole::Extract,
		MemoryRole::Rerank,
		MemoryRole::Extract,
		MemoryRole::Extract,
	] {
		let call = UsageDispatch {
			model_call: Some(Dispatch::new(Purpose::MemoryRole, &Default::default()).unwrap()),
			purpose: UsagePurpose::Auxiliary,
			..dispatch(worker)
		};
		store
			.record_usage_dispatch(&ACME, &run, worker, &call)
			.await
			.unwrap();
		let previous = store
			.previous_memory_request(&ACME, run.id, call.attempt, role)
			.await
			.unwrap();
		match attempts.len() {
			0 | 1 => assert!(matches!(previous, Previous::First)),
			2 => assert!(matches!(previous, Previous::Known(b) if b.attempt == attempts[0])),
			_ => assert!(matches!(previous, Previous::Gap)),
		}
		if attempts.len() < 2 {
			store
				.record_cache_diagnostic(
					&ACME,
					run.id,
					call.attempt,
					&Diagnostic {
						snapshot: Snapshot {
							memory_role: Some(role),
							..Default::default()
						},
						evidence: Default::default(),
					},
				)
				.await
				.unwrap();
		}
		attempts.push(call.attempt);
	}
}

/// Time advances only inside this fixture schema. Usage remains authoritative
/// after both retention boundaries. The daily row has no linkable witness.
#[rstest::rstest]
#[tokio::test]
async fn cache_evidence_rolls_up_once_and_expires_independently_of_usage(
	#[future(awt)]
	#[from(super::management::management_process)]
	_process_slot: tokio::sync::SemaphorePermit<'static>,
	#[future(awt)]
	#[from(store)]
	fixture: StoreFixture,
) {
	use aidash_domain::provider::cache::{
		Cause, DAILY_DAYS, DETAIL_DAYS, Diagnostic, Evidence, Totals,
	};
	use chrono::{Duration, Utc};

	async fn bodies(store: &Store, table: &str, run: Uuid) -> Vec<serde_json::Value> {
		let sql = Query::select()
			.column(Alias::new("body"))
			.from(Alias::new(table))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder);
		sqlx::query_scalar(&sql)
			.fetch_all(store.pool.fixture_driver())
			.await
			.unwrap()
	}
	let (store, url, schema) = fixture.parts();
	let token = Uuid::new_v4();
	let run = leased_run(&store, token).await;
	let attempt = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &attempt)
		.await
		.unwrap();
	let mut diagnostic = Diagnostic {
		snapshot: Default::default(),
		evidence: Evidence {
			cause: Cause::Compaction,
			previous: Some(Uuid::new_v4()),
			previous_input_tokens: Some(20000),
			lost_tokens: Some(8000),
			eligible_tokens: Some(12000),
			reused_tokens: Some(6000),
			required_bytes: Some(100),
			preserved_bytes: Some(100),
			..Default::default()
		},
	};
	diagnostic.snapshot.summary_bytes = 47;
	store
		.record_cache_diagnostic(&ACME, run.id, attempt.attempt, &diagnostic)
		.await
		.unwrap();
	assert!(
		store
			.complete_usage_record(
				&ACME,
				&run,
				attempt.attempt,
				&UsageOutcome::Completed(ReportedUsage {
					input_tokens: Some(21000),
					cache_read_tokens: Some(6000),
					..Default::default()
				})
			)
			.await
			.unwrap()
	);
	let usage = usage_row(&store, attempt.attempt).await;
	let filter = json!({"run":run.id,"model":attempt.model_id,"version":attempt.model_version,
        "agent":run.agent_id,"purpose":"main"});
	let report = cache_report(&store, filter.clone()).await;
	assert_eq!(report["overall"]["attempts"], 1);
	assert_eq!(report["overall"]["reuse"]["rate"], 0.5);
	assert_eq!(report["overall"]["previous_input"]["rate"], 0.3);
	assert_eq!(report["overall"]["hit"]["denominator"], 21000);
	assert_eq!(report["overall"]["summary_bytes"], 47);
	assert_eq!(
		cache_report(&store, json!({"run":run.id,"purpose":"summary"})).await["overall"]["attempts"],
		0
	);
	let now = Utc::now();
	assert_eq!(
		store
			.prune_cache_diagnostics(now + Duration::days(DETAIL_DAYS - 1))
			.await
			.unwrap(),
		0
	);
	assert_eq!(bodies(&store, "cache_diagnostics", run.id).await.len(), 1);
	let later = now + Duration::days(DETAIL_DAYS + 1);
	assert_eq!(store.prune_cache_diagnostics(later).await.unwrap(), 1);
	assert_eq!(store.prune_cache_diagnostics(later).await.unwrap(), 0);
	assert!(bodies(&store, "cache_diagnostics", run.id).await.is_empty());
	let rows = bodies(&store, "cache_daily", run.id).await;
	assert_eq!(rows.len(), 1);
	let totals: Totals = serde_json::from_value(rows[0].clone()).unwrap();
	assert_eq!(totals.attempts, 1);
	assert_eq!(totals.summary_bytes, 47);
	assert_eq!(totals.lost_tokens[&Cause::Compaction], 8000);
	assert_eq!(totals.reuse.report(99).rate, Some(0.5));
	assert_eq!(cache_report(&store, filter.clone()).await, report);
	assert_eq!(totals.hit.report(95).denominator, 21000);
	assert_eq!(totals.preservation.report(100).rate, Some(1.0));
	for field in ["digest", "history", "session", "snapshot", "previous"] {
		assert!(!rows[0].to_string().contains(field));
	}
	// A late provider refusal contradicts the local flag. Dropping the
	// witness at expiry must not turn the refusal into a free attempt.
	let rejected = dispatch(token);
	store
		.record_usage_dispatch(&ACME, &run, token, &rejected)
		.await
		.unwrap();
	diagnostic.evidence = Evidence {
		pre_dispatch_rejection: true,
		input_upper_bound: Some(0),
		..Default::default()
	};
	store
		.record_cache_diagnostic(&ACME, run.id, rejected.attempt, &diagnostic)
		.await
		.unwrap();
	assert!(
		store
			.complete_usage_record(
				&ACME,
				&run,
				rejected.attempt,
				&UsageOutcome::Rejected {
					class: "provider_rejected".into()
				},
			)
			.await
			.unwrap()
	);
	let mixed = cache_report(&store, filter.clone()).await;
	assert_eq!(mixed["overall"]["attempts"], 2);
	assert_eq!(mixed["overall"]["diagnostics"], 1);
	assert_eq!(mixed["overall"]["pre_dispatch_rejections"], 0);
	assert_eq!(mixed["overall"]["hit"]["unknown"], 1);
	assert!(mixed["overall"]["hit"]["lower_bound"].is_null());
	assert!(mixed["overall"]["summary_bytes"].is_null());
	assert_eq!(store.prune_cache_diagnostics(later).await.unwrap(), 1);
	assert_eq!(cache_report(&store, filter).await, mixed);
	store
		.prune_cache_diagnostics(now + Duration::days(DAILY_DAYS + 1))
		.await
		.unwrap();
	assert!(bodies(&store, "cache_daily", run.id).await.is_empty());
	assert_eq!(usage_row(&store, attempt.attempt).await, usage);
	// A late write cannot recreate an expired witness from a retained
	// Usage Record, even when there is no longer a duplicate key.
	sqlx::query(
		&Query::update()
			.table(Alias::new("inference_usage"))
			.value_expr(
				Alias::new("created_at"),
				Expr::value(now - Duration::days(DETAIL_DAYS + 1)),
			)
			.and_where(Expr::col("attempt_id").eq(Expr::value(rejected.attempt)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		store
			.record_cache_diagnostic(&ACME, run.id, rejected.attempt, &diagnostic)
			.await
			.is_err()
	);
	assert!(bodies(&store, "cache_diagnostics", run.id).await.is_empty());
	cleanup(store, &url, &schema).await;
}
