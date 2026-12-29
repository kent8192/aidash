#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::upstream_fixtures;
use reinhardt::ServerRouter as Router;
use reinhardt::test::fixtures::server::TestServerGuard;
use upstream_fixtures::reply;
#[path = "worker_activation/review.rs"]
mod review;
#[path = "worker_activation/unblock.rs"]
mod unblock;
#[path = "worker_activation/waits.rs"]
mod waits;
use aidash_server::{
	activation::{Broker, Settings},
	federation::Federation,
};

use common::*;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use std::{
	path::PathBuf,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::{Duration, Instant},
};
use uuid::Uuid;

static PROCESS_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn a(s: &str) -> Alias {
	Alias::new(s)
}
struct Process {
	_fixture_owner: Option<Arc<PreparedActivation>>,
	child: std::process::Child,
	log: PathBuf,
	consumes: bool,
	#[cfg(target_os = "macos")]
	_binary_directory: Arc<ActivationBinary>,
}
impl Process {
	fn start(
		f: &Federation,
		url: &str,
		schema: &str,
		mode: &str,
		directory: &std::path::Path,
		mode_settings: (usize, bool),
		binary: Arc<ActivationBinary>,
	) -> Self {
		let (ordinal, delayed) = mode_settings;
		let mut database = reqwest::Url::parse(url).unwrap();
		database
			.query_pairs_mut()
			.append_pair("options", &format!("-c application_name={schema}"));
		let log = directory.join(format!("{mode}-{ordinal}.log"));
		let file = std::fs::File::create(&log).unwrap();
		let executable = &binary.executable;
		let mut cmd = std::process::Command::new(executable);
		cmd.args(native_process_args(f, mode))
			.envs(native_process_environment(
				f,
				database.as_str(),
				directory,
				mode,
				if mode == "server" { 0 } else { 2 },
			))
			.env("AIDASH_DEPLOYMENT_ID", f.config.deployment.as_str())
			.env("AIDASH_ENDPOINT", &f.config.endpoint)
			.env(
				"AIDASH_LISTEN",
				reqwest::Url::parse(&f.config.endpoint)
					.unwrap()
					.socket_addrs(|| None)
					.unwrap()[0]
					.to_string(),
			)

			.env("AIDASH_ACTIVATION_NAMESPACE", schema)
			.env("AIDASH_ACTIVATION_BOOTSTRAP", "false")
			.env("AIDASH_WORKER_SLOTS", "2")
			.env("AIDASH_ENV", "test")
			// Notice a lost message within the tests' completion budgets.
			.env("AIDASH_ACTIVATION_TEST_STATUS_MS", "500")
			.env(
				"AIDASH_ACTIVATION_TEST_AFTER_ACK_PAUSE_FILE",
				directory.join("pause-after-ack"),
			)
			.env(
				"AIDASH_ACTIVATION_TEST_PAUSE_FILE",
				directory.join("pause-consumers"),
			)
			.env("RUST_LOG", "aidash=info")
			.stdout(file.try_clone().unwrap())
			.stderr(file);
		if delayed {
			cmd.env("AIDASH_ACTIVATION_TEST_RECOVERY_MS", "60000");
		} else {
			cmd.env_remove("AIDASH_ACTIVATION_TEST_RECOVERY_MS");
		}
		Self {
			_fixture_owner: None,
			child: cmd.spawn().unwrap(),
			log,
			consumes: mode != "server",
			#[cfg(target_os = "macos")]
			_binary_directory: binary,
		}
	}
	async fn ready(&mut self) {
		let start = Instant::now();
		loop {
			let log = std::fs::read_to_string(&self.log).unwrap();
			if log.contains("activation transport ready")
				&& (!self.consumes || log.contains("activation startup recovery complete"))
			{
				break;
			}
			assert!(
				self.child.try_wait().unwrap().is_none(),
				"process exited: {log}"
			);
			assert!(
				start.elapsed() < Duration::from_secs(60),
				"startup timeout: {log}"
			);
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		// The slots of a process share one recovery pace, so the first recovery is the
		// last one before the measured windows open.
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	fn stop(&mut self) {
		let _ = std::process::Command::new("kill")
			.args(["-TERM", &self.child.id().to_string()])
			.status();
		let start = Instant::now();
		while self.child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(22)
		{
			std::thread::sleep(Duration::from_millis(20));
		}
	}
}
impl Drop for Process {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}
async fn count(f: &Federation, predicate: &str) -> i64 {
	sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("run_activations"))
			.and_where(Expr::cust(predicate))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap()
}
async fn admit_task(f: &Federation, token: &str, task: Uuid) {
	let response = f
		.client
		.clone()
		.post(format!("{}/api/tasks/{task}/claim", f.config.endpoint))
		.bearer_auth(token)
		.json(&json!({"revision":0,"agent":{"id":"activation","version":"1.0.0"}}))
		.send()
		.await
		.unwrap();
	let status = response.status();
	let value: Value = response.json().await.unwrap();
	assert!(status.is_success(), "admission: {status} {value}");
}

async fn admit(f: &Federation, token: &str, task: Uuid) -> Uuid {
	admit_task(f, token, task).await;
	// The measured notification workload must not include decoding every
	// historical Run's immutable dependency closure to identify this admission.
	sqlx::query_scalar(
		&Query::select()
			.column(a("id"))
			.from(a("task_executions"))
			.and_where(Expr::col(a("task_id")).eq(Expr::value(task)))
			.and_where(Expr::cust(format!(
				"starts_with(home_node, '{}/')",
				f.config.deployment
			)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap()
}

const ADMISSION_MAX: Duration = Duration::from_secs(3);
const WAKE_MAX: Duration = Duration::from_millis(1500);

#[derive(sqlx::FromRow)]
struct ActivationSample {
	run_id: Uuid,
	id: Uuid,
	generation: i64,
	claim_source: Option<String>,
	worker_pid: Option<i64>,
}

async fn observe_first_claim(
	f: &Federation,
	task: Uuid,
	start: Instant,
) -> (ActivationSample, Instant, Duration) {
	let query = Query::select()
		.columns([
			(a("activation"), a("run_id")),
			(a("activation"), a("id")),
			(a("activation"), a("generation")),
			(a("activation"), a("claim_source")),
			(a("activation"), a("worker_pid")),
		])
		.from_as(a("run_activations"), a("activation"))
		.join(
			reinhardt::query::JoinType::InnerJoin,
			a("task_executions"),
			Expr::col((a("activation"), a("run_id"))).equals((a("task_executions"), a("id"))),
		)
		.and_where(Expr::col((a("task_executions"), a("task_id"))).eq(Expr::value(task)))
		.order_by(
			(a("activation"), a("claimed_at")),
			reinhardt::query::Order::Asc,
		)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	let mut last_invisible = start;
	let mut wake_deadline = None;
	loop {
		let before_poll = Instant::now();
		let row: Option<ActivationSample> = sqlx::query_as(&query)
			.fetch_optional(f.store.pool.fixture_driver())
			.await
			.unwrap();
		let observed_at = Instant::now();
		if let Some(row) = row {
			// The obligation becomes visible at admission commit. Sending a poll
			// that still saw no obligation precedes that commit, even if the
			// first visible poll already sees a claim.
			let wake = observed_at.duration_since(last_invisible);
			if row.claim_source.is_some() {
				return (row, observed_at, wake);
			}
			let deadline = wake_deadline.get_or_insert(observed_at + WAKE_MAX);
			assert!(
				observed_at < *deadline,
				"no first lease within {WAKE_MAX:?} of observing admission for {}",
				row.run_id
			);
		} else {
			last_invisible = before_poll;
			assert!(
				start.elapsed() < ADMISSION_MAX,
				"activation obligation did not become visible for task {task} within {ADMISSION_MAX:?}"
			);
		}
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
}

fn sample_percentiles(samples: &[Value], field: &str) -> (f64, f64) {
	let mut timings: Vec<f64> = samples
		.iter()
		.map(|sample| sample[field].as_f64().unwrap())
		.collect();
	timings.sort_by(f64::total_cmp);
	(timings[94], timings[99])
}
/// Every obligation of the Run in generation order, for failure diagnostics.
async fn activations(f: &Federation, id: Uuid) -> Value {
	sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust(
				"COALESCE(JSONB_AGG(TO_JSONB(run_activations) ORDER BY generation), '[]'::jsonb)",
			))
			.from(a("run_activations"))
			.and_where(Expr::col(a("run_id")).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap()
}
async fn complete(f: &Federation, id: Uuid) {
	// Avoid reconstructing the full immutable context on every 20 ms poll.
	// Verify completion with the same domain read as the timeout diagnostic.
	let query = Query::select()
		.column(a("phase"))
		.from(a("task_executions"))
		.and_where(Expr::col(a("id")).eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let start = Instant::now();
	loop {
		let phase: String = sqlx::query_scalar(&query)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
		if phase == "COMPLETED" || start.elapsed() >= Duration::from_secs(20) {
			let run = aidash_server::database::test_root(async |outside| {
				f.store.run(outside, &TEST_FIXTURE, id).await
			})
			.await
			.unwrap();
			if run.phase().as_str() == "COMPLETED" {
				break;
			}
			panic!(
				"did not complete: {run:?}; activations: {}",
				activations(f, id).await
			);
		}
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_process_notifications_and_negative_control(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,

	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(separate_process_notifications_and_negative_control_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[from(activation_binary)] binary: Arc<ActivationBinary>,
	#[from(prepared_activation)]
	#[with("main", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, true)]
	server: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 0, true, true)]
	first: Process,
) {
	// rstest 0.26.1 loses `from` on mutable awaited parameters; rebind after injection.
	let mut server = server;
	let mut first = first;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let broker = prepared.broker.clone();
	let provisioned = broker.clone();
	let provider_task = prepared.provider.clone();

	let recovery_negative = count(&f, "claim_source = 'recovery'").await;
	// Keep a running worker, a live broker, and the publisher; suppress only pulls.
	std::fs::write(directory.join("pause-consumers"), b"test barrier").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	let negative = admit(&f, &token, task).await;
	tokio::time::sleep(Duration::from_secs(2)).await;
	assert!(count(&f, "published_at IS NOT NULL").await > 0);
	assert_eq!(count(&f, "claimed_at IS NOT NULL").await, 0);
	std::fs::remove_file(directory.join("pause-consumers")).unwrap();
	complete(&f, negative).await;
	assert_eq!(
		count(&f, "claim_source = 'recovery'").await,
		recovery_negative
	);
	assert!(count(&f, "claim_source = 'notification'").await > 0);
	first.stop();
	drop(first);

	// Exercise the two-slot batch before accumulating the 100 completed
	// sample Runs. All six admissions still contend for the same Worker.
	// A suspended replica cannot hoard prefetched work. The other replica must
	// drain a batch larger than its two execution slots through notifications.
	let mut busy = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (21, true), binary.clone());
	let mut available = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (22, true), binary.clone());
	busy.ready().await;
	available.ready().await;
	assert!(
		std::process::Command::new("kill")
			.args(["-STOP", &busy.child.id().to_string()])
			.status()
			.unwrap()
			.success()
	);
	let batch_recovery = count(&f, "claim_source = 'recovery'").await;
	let mut batch = Vec::new();
	for _ in 0..6 {
		batch.push(admit(&f, &token, fresh_task(&f, &token).await).await);
	}
	for id in &batch {
		complete(&f, *id).await;
	}
	for id in &batch {
		let owners: Vec<i64> = sqlx::query_scalar(
			&Query::select()
				.column(a("worker_pid"))
				.from(a("run_activations"))
				.and_where(Expr::col(a("run_id")).eq(Expr::value(*id)))
				.and_where(Expr::col(a("claimed_at")).is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert!(!owners.is_empty());
		assert!(
			owners
				.iter()
				.all(|pid| *pid == i64::from(available.child.id()))
		);
	}
	assert_eq!(count(&f, "claim_source = 'recovery'").await, batch_recovery);
	let busy_pid = busy.child.id();
	let available_pid = available.child.id();
	assert!(
		std::process::Command::new("kill")
			.args(["-CONT", &busy_pid.to_string()])
			.status()
			.unwrap()
			.success()
	);
	busy.stop();
	available.stop();
	drop((busy, available));

	let mut samples = Vec::new();
	let mut pids = Vec::new();
	// Stop starting samples after 30s, leaving time for an in-flight sample
	// before the 55s validity bound and the 60s recovery delay.
	let mut window = 0;
	while samples.len() < 100 {
		let mut one = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (window * 2 + 23, true), binary.clone());
		let mut two = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (window * 2 + 24, true), binary.clone());
		one.ready().await;
		two.ready().await;
		pids.extend([one.child.id(), two.child.id()]);
		let recovery_before = count(&f, "claim_source = 'recovery'").await;
		let window_start = Instant::now();
		let mut index = 0;
		while samples.len() < 100 && window_start.elapsed() < Duration::from_secs(30) {
			// Keep the activation workload constant: historical thread
			// observation growth is a different performance dimension.
			let task = fresh_task(&f, &token).await;
			let start = Instant::now();
			let (admission, (first_claim, observed_at, wake)) = tokio::join!(
				async {
					tokio::time::timeout(ADMISSION_MAX, admit_task(&f, &token, task))
						.await
						.unwrap_or_else(|_| {
							panic!("admission exceeded {ADMISSION_MAX:?} for task {task}")
						});
					start.elapsed()
				},
				observe_first_claim(&f, task, start),
			);
			assert_eq!(first_claim.claim_source.as_deref(), Some("notification"));
			let worker_pid = first_claim.worker_pid.unwrap();
			assert!([one.child.id() as i64, two.child.id() as i64].contains(&worker_pid));
			samples.push(json!({
				"window":window,"sample":index,"run_id":first_claim.run_id,
				"activation_id":first_claim.id,"generation":first_claim.generation,"worker_pid":worker_pid,
				"upper_bound_ms":observed_at.duration_since(start).as_secs_f64() * 1000.,
				"admission_ms":admission.as_secs_f64() * 1000.,"wake_upper_bound_ms":wake.as_secs_f64() * 1000.
			}));
			complete(&f, first_claim.run_id).await;
			index += 1;
		}
		let elapsed = window_start.elapsed();
		println!("activation window {window}: {index} samples in {elapsed:?}");
		assert!(
			elapsed < Duration::from_secs(55),
			"recovery suppression window {window} exceeded: {elapsed:?}"
		);
		assert_eq!(
			count(&f, "claim_source = 'recovery'").await,
			recovery_before
		);
		one.stop();
		two.stop();
		window += 1;
	}
	let (p95, max) = sample_percentiles(&samples, "upper_bound_ms");
	let (admission_p95, admission_max) = sample_percentiles(&samples, "admission_ms");
	let (wake_p95, wake_max) = sample_percentiles(&samples, "wake_upper_bound_ms");
	println!(
		"activation latency (p95/max): admission {admission_p95:.1}/{admission_max:.1}ms, wake {wake_p95:.1}/{wake_max:.1}ms, combined {p95:.1}/{max:.1}ms"
	);
	// Allow headroom for instrumented admission on shared runners (#1045).
	// The wake budget covers four 250ms scheduler ticks at p95 and stays
	// below the five-second re-notification interval even for the slowest Run.
	assert!(
		admission_p95 <= 2000. && admission_max <= ADMISSION_MAX.as_secs_f64() * 1000.,
		"HTTP admission p95={admission_p95:.1}ms max={admission_max:.1}ms"
	);
	assert!(
		wake_p95 <= 1000. && wake_max <= WAKE_MAX.as_secs_f64() * 1000.,
		"admission commit to first notification lease p95={wake_p95:.1}ms max={wake_max:.1}ms"
	);
	assert_eq!(
		calls.load(Ordering::SeqCst),
		107,
		"one real provider completion per admission"
	);
	assert_eq!(
		count(&f, &format!("worker_pid = {}", server.child.id())).await,
		0
	);
	std::fs::write(directory.join("notification-results.json"),serde_json::to_vec_pretty(&json!({
        "AT01":"passed","AT02":"passed with running worker consumption suppressed","AT04":{"suspended_pid":busy_pid,"executing_pid":available_pid,"batch":6},
        "server_pid":server.child.id(),"worker_pids":pids,"slots_per_worker":2,"sample_count":100,"p95_ms":p95,"max_ms":max,
        "measurement":"before HTTP admission to observed committed first lease; upper bound, monotonic time",
        "admission_p95_ms":admission_p95,"admission_max_ms":admission_max,
        "wake_upper_bound_p95_ms":wake_p95,"wake_upper_bound_max_ms":wake_max,
        "wake_measurement":"last poll started before admission commit to observed committed first lease; upper bound, monotonic time",
        "recovery_delay_ms":60000,"measured_recovery_claims":0,"provider_calls":calls.load(Ordering::SeqCst),"samples":samples
    })).unwrap()).unwrap();
	println!(
		"activation evidence: {} p95={p95:.1}ms max={max:.1}ms",
		directory.display()
	);
	server.stop();
	drop(server);
	drop(provider_task);
	provisioned
		.context
		.delete_stream(&provisioned.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

async fn post_json(f: &Federation, token: &str, path: &str, body: Value) -> Value {
	let response = f
		.client
		.clone()
		.post(format!("{}{path}", f.config.endpoint))
		.bearer_auth(token)
		.json(&body)
		.send()
		.await
		.unwrap();
	let status = response.status();
	let body: Value = response.json().await.unwrap();
	assert!(status.is_success(), "{path}: {status} {body}");
	body
}
async fn fresh_task(f: &Federation, token: &str) -> Uuid {
	let thread = post_json(
		f,
		token,
		"/api/threads",
		json!({"title":"Isolated activation","request":"Complete","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	serde_json::from_value(thread["task"]["id"].clone()).unwrap()
}
async fn wait_count(f: &Federation, predicate: &str, minimum: i64) {
	let start = Instant::now();
	while count(f, predicate).await < minimum {
		assert!(
			start.elapsed() < Duration::from_secs(8),
			"missing durable state: {predicate}"
		);
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn atomic_deadlines_duplicates_quarantine_and_input_during_active_owner(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,
	#[from(deadline_state)] _state: DeadlineState,
	#[from(atomic_deadlines_duplicates_quarantine_and_input_during_active_owner_router)]
	#[with(_state.calls.clone(), _state.blocked.clone(), _state.permits.clone())]
	_router: Arc<Router>,
	#[from(prepared_activation)]
	#[with("faults", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, true)]
	server: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 0, true, false)]
	worker: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 1, true, false)]
	peer: Process,
) {
	let mut peer = peer;
	let DeadlineState {
		calls,
		blocked,
		permits,
	} = _state;
	let mut server = server;
	let mut worker = worker;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();

	tokio::join!(worker.ready(), peer.ready());
	let pause = directory.join("pause-consumers");
	std::fs::write(&pause, b"pause").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	let run = admit(&f, &token, task).await;
	let original = count(&f, "TRUE").await;
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("control"), "PAUSED")
			.value_expr(
				a("control_source"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
			)
			.value_expr(
				a("control_revision"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
			)
			.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::activation::request_in(&mut tx, run)
		.await
		.unwrap();
	let within: i64 = aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("run_activations"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert!(within >= original + 2);
	tx.rollback().await.unwrap();
	assert_eq!(count(&f, "TRUE").await, original);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run)
			.await)
		.await
		.unwrap()
		.control
		.as_str(),
		"ACTIVE"
	);
	// Start the timer with the original notification already published and
	// consumers still paused. Otherwise broker startup races the deferral.
	wait_count(
		&f,
		&format!("run_id = '{run}' AND published_at IS NOT NULL"),
		1,
	)
	.await;
	let wake_at = chrono::Utc::now() + chrono::Duration::seconds(3);
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("phase"), "WAITING")
			.value_expr(a("revision"), Expr::col(a("revision")).add(1))
			.value_expr(
				a("pending"),
				Expr::value(common::pending(aidash_server::domain::RunState::Waiting(
					Box::new(aidash_server::domain::WaitingState::Timer {
						wake_at,
						resume: aidash_server::domain::ResumeState::Ready(Default::default()),
					}),
				))),
			)
			.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	std::fs::remove_file(&pause).unwrap();
	tokio::time::sleep(Duration::from_millis(1200)).await;
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run)
			.await)
		.await
		.unwrap()
		.lease_owner
		.is_none()
	);
	assert!(
		count(
			&f,
			&format!("run_id = '{run}' AND state = 'deferred' AND due_at > CURRENT_TIMESTAMP")
		)
		.await > 0
	);
	complete(&f, run).await;
	let first_claim: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
		&Query::select()
			.column(a("claimed_at"))
			.from(a("run_activations"))
			.and_where(Expr::col(a("run_id")).eq(Expr::value(run)))
			.and_where(Expr::col(a("claimed_at")).is_not_null())
			.order_by(a("claimed_at"), reinhardt::query::Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(first_claim.timestamp_micros() >= wake_at.timestamp_micros());
	assert_eq!(count(&f, "claim_source = 'recovery'").await, 0);
	let before = calls.load(Ordering::SeqCst);
	let row: (Uuid, i64) = sqlx::query_as(
		&Query::select()
			.columns([a("id"), a("generation")])
			.from(a("run_activations"))
			.and_where(Expr::col(a("run_id")).eq(reinhardt::query::Expr::value(run)))
			.order_by(a("generation"), reinhardt::query::Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let envelope = aidash_server::activation::Envelope {
		version: 1,
		node_id: f.config.deployment.to_string(),
		run_id: run,
		activation_id: row.0,
		generation: row.1,
	};
	// Omit broker dedup headers: every duplicate reaches the DB disposition path.
	for _ in 0..5 {
		broker
			.context
			.publish(
				broker.subject.clone(),
				serde_json::to_vec(&envelope).unwrap().into(),
			)
			.await
			.unwrap()
			.await
			.unwrap();
	}
	let mut wrong = envelope.clone();
	wrong.node_id = "aidash://other".into();
	let mut unsupported = envelope.clone();
	unsupported.version = 999;
	let mut mismatch = envelope.clone();
	mismatch.activation_id = Uuid::new_v4();
	for payload in [
		b"malformed-private-payload".to_vec(),
		serde_json::to_vec(&wrong).unwrap(),
		serde_json::to_vec(&unsupported).unwrap(),
		serde_json::to_vec(&mismatch).unwrap(),
	] {
		broker
			.context
			.publish(broker.subject.clone(), payload.into())
			.await
			.unwrap()
			.await
			.unwrap();
	}
	let start = Instant::now();
	loop {
		let quarantined: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(a("activation_quarantine"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		if quarantined == 4 {
			break;
		}
		assert!(start.elapsed() < Duration::from_secs(5));
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(calls.load(Ordering::SeqCst), before);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	// New accepted input during inference is deferred by another free worker,
	// then survives the old response's stale-inference rejection and retry.
	blocked.store(true, Ordering::SeqCst);
	let task = fresh_task(&f, &token).await;
	let active = admit(&f, &token, task).await;
	let start = Instant::now();
	while calls.load(Ordering::SeqCst) == before {
		assert!(start.elapsed() < Duration::from_secs(5));
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	post_json(
		&f,
		&token,
		&format!("/api/executions/{active}/message"),
		json!({"content":"Accepted correction","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	wait_count(
		&f,
		&format!("run_id = '{active}' AND reason = 'input' AND state = 'deferred'"),
		1,
	)
	.await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, active)
			.await)
		.await
		.unwrap()
		.observed_input_seq,
		0
	);
	blocked.store(false, Ordering::SeqCst);
	permits.add_permits(1);
	complete(&f, active).await;
	let finished = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, active).await
	})
	.await
	.unwrap();
	let seq: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("MAX(seq)"))
			.from(a("run_inputs"))
			.and_where(Expr::col(a("run_id")).eq(reinhardt::query::Expr::value(active)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(finished.observed_input_seq, seq);
	assert_eq!(
		calls.load(Ordering::SeqCst),
		before + 2,
		"stale first response must be re-inferred"
	);
	assert_eq!(count(&f, "claim_source = 'recovery'").await, 0);
	std::fs::write(directory.join("result.json"),serde_json::to_vec_pretty(&json!({"result":"passed","server_pid":server.child.id(),"worker_pid":worker.child.id(),"peer_pid":peer.child.id(),"atomic_rollback":true,"deadline_without_recovery":true,"database_duplicate_disposition":true,"quarantine_cases":4,"input_while_owned":true,"provider_calls":calls.load(Ordering::SeqCst)})).unwrap()).unwrap();
	server.stop();
	worker.stop();
	peer.stop();
	drop(peer);
	drop(server);
	drop(worker);
	drop(provider);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

// rstest injects each fixture as an argument.
#[allow(clippy::too_many_arguments)]
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broker_absence_reconnect_and_empty_storage_preserve_accepted_work(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(activation_binary)] binary: Arc<ActivationBinary>,
	#[from(outage_activation)]
	#[with(calls.clone())]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, false, false)]
	server: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 0, false, false)]
	process: Process,
) {
	let mut server = server;
	let mut process = process;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let environment = prepared.runtime.environment();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let settings = prepared.settings.clone();
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();
	let online = prepared._proxy.as_ref().unwrap().online.clone();

	let start = Instant::now();
	loop {
		if f.client
			.get(format!("{}/health", f.config.endpoint))
			.send()
			.await
			.is_ok_and(|r| r.status().is_success())
		{
			break;
		}
		assert!(server.child.try_wait().unwrap().is_none());
		assert!(process.child.try_wait().unwrap().is_none());
		assert!(start.elapsed() < Duration::from_secs(60));
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	let first = admit(&f, &token, task).await;
	complete(&f, first).await;
	assert!(count(&f, "claim_source = 'recovery'").await > 0);
	assert_eq!(count(&f, "claim_source = 'notification'").await, 0);
	online.send_replace(true);
	tokio::join!(server.ready(), process.ready());
	let second = admit(&f, &token, fresh_task(&f, &token).await).await;
	complete(&f, second).await;
	assert!(count(&f, "claim_source = 'notification'").await > 0);
	// A due row whose Run has ended is settled before it is published. Consumers
	// are paused, so only the publisher can settle it (#1203).
	let pause = directory.join("pause-consumers");
	std::fs::write(&pause, b"pause").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	sqlx::query(
		&Query::insert()
			.into_table(a("run_activations"))
			.columns([a("run_id"), a("run_revision"), a("reason"), a("tenant")])
			.from_subquery(
				Query::select()
					.column(a("id"))
					.column(a("revision"))
					.expr(Expr::value("stale_test"))
					.column(a("tenant"))
					.from(a("task_executions"))
					.and_where(Expr::col(a("id")).eq(Expr::value(first)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	wait_count(
		&f,
		&format!(
			"run_id = '{first}' AND reason = 'stale_test' AND state = 'settled' \
			 AND disposition = 'terminal' AND published_at IS NULL"
		),
		1,
	)
	.await;
	std::fs::remove_file(&pause).unwrap();
	// Transport-only storage loss. The accepted obligation remains in PostgreSQL.
	std::fs::write(&pause, b"pause").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	let third = admit(&f, &token, fresh_task(&f, &token).await).await;
	wait_count(
		&f,
		&format!("run_id = '{third}' AND published_at IS NOT NULL"),
		1,
	)
	.await;
	online.send_replace(false);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	let restored = Broker::provision(
		&environment.nats_url,
		f.config.deployment.as_str(),
		&settings,
	)
	.await
	.unwrap();
	online.send_replace(true);
	std::fs::remove_file(&pause).unwrap();
	complete(&f, third).await;
	assert_eq!(calls.load(Ordering::SeqCst), 3);
	let restored_at = Instant::now();
	loop {
		let log = std::fs::read_to_string(&process.log).unwrap();
		assert!(log.contains("fallback"));
		if log.matches("activation transport ready").count() >= 2 {
			break;
		}
		assert!(
			restored_at.elapsed() < Duration::from_secs(10),
			"transport did not revalidate after reconnection"
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	// A fresh process delays all broad recovery, proving that capacity repair
	// and retention expiry converge through durable publication alone.
	process.stop();
	drop(process);
	let mut process = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (1, true), binary.clone());
	process.ready().await;
	std::fs::write(&pause, b"pause").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	let mut stream = restored
		.context
		.get_stream(&restored.stream_name)
		.await
		.unwrap();
	let baseline = stream.info().await.unwrap().config.clone();
	// Retain one real activation, then reject further publication while workers
	// are paused. Draining must recover without manual capacity repair.
	let queued = admit(&f, &token, fresh_task(&f, &token).await).await;
	wait_count(
		&f,
		&format!("run_id = '{queued}' AND published_at IS NOT NULL"),
		1,
	)
	.await;
	// An unclaimed row keeps exactly one message: waiting past the former
	// five-second re-notification adds none (#1203).
	let held = stream.info().await.unwrap().state.messages;
	tokio::time::sleep(Duration::from_secs(6)).await;
	assert_eq!(stream.info().await.unwrap().state.messages, held);
	assert_eq!(
		count(
			&f,
			&format!(
				"run_id = '{queued}' AND state = 'pending' AND publication_epoch = 0 \
				 AND published_seq IS NOT NULL"
			)
		)
		.await,
		1
	);
	let mut full = baseline.clone();
	full.max_bytes = stream.info().await.unwrap().state.bytes as i64;
	restored.context.update_stream(full).await.unwrap();
	let rejected = restored
		.context
		.publish(restored.subject.clone(), b"capacity".as_slice().into())
		.await
		.unwrap()
		.await;
	assert!(
		rejected.is_err(),
		"DiscardNew must refuse over-capacity publication"
	);
	let fourth = admit(&f, &token, fresh_task(&f, &token).await).await;
	wait_count(
		&f,
		&format!("run_id = '{fourth}' AND publish_until IS NOT NULL"),
		1,
	)
	.await;
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, fourth)
			.await)
		.await
		.unwrap()
		.lease_owner
		.is_none()
	);
	// Let the failed publisher finish before opening the consumer slots.
	tokio::time::sleep(Duration::from_secs(1)).await;
	std::fs::remove_file(&pause).unwrap();
	wait_count(
		&f,
		&format!("run_id = '{queued}' AND claim_source = 'notification'"),
		1,
	)
	.await;
	restored
		.context
		.update_stream(baseline.clone())
		.await
		.unwrap();
	complete(&f, queued).await;
	complete(&f, fourth).await;
	assert_eq!(
		count(
			&f,
			&format!("run_id = '{fourth}' AND claim_source = 'recovery'")
		)
		.await,
		0
	);
	// Shorten only the disposable stream's retention after setup. Restore its
	// validated configuration before reconnect; never change database deadlines.
	std::fs::write(&pause, b"pause").unwrap();
	tokio::time::sleep(Duration::from_millis(150)).await;
	let fifth = admit(&f, &token, fresh_task(&f, &token).await).await;
	wait_count(
		&f,
		&format!("run_id = '{fifth}' AND published_at IS NOT NULL"),
		1,
	)
	.await;
	let mut expiring = baseline.clone();
	expiring.max_age = Duration::from_secs(1);
	expiring.duplicate_window = Duration::from_secs(1);
	restored.context.update_stream(expiring).await.unwrap();
	let expires = Instant::now();
	while stream.info().await.unwrap().state.messages != 0 {
		assert!(
			expires.elapsed() < Duration::from_secs(4),
			"message did not expire"
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, fifth)
			.await)
		.await
		.unwrap()
		.lease_owner
		.is_none()
	);
	restored.context.update_stream(baseline).await.unwrap();
	std::fs::remove_file(&pause).unwrap();
	complete(&f, fifth).await;
	assert_eq!(
		count(
			&f,
			&format!("run_id = '{fifth}' AND claim_source = 'recovery'")
		)
		.await,
		0
	);
	assert!(count(&f, &format!("run_id = '{fifth}' AND publication_epoch > 0")).await > 0);
	assert_eq!(calls.load(Ordering::SeqCst), 6);
	std::fs::write(directory.join("result.json"),serde_json::to_vec_pretty(&json!({"result":"passed","server_pid":server.child.id(),"worker_pid":process.child.id(),"broker_absent_at_startup":true,"reconnected":true,"stream_deleted_and_recreated":true,"capacity_refusal_kept_consumer_draining":true,"expired_notification_republished_without_recovery":true,"provider_calls":calls.load(Ordering::SeqCst)})).unwrap()).unwrap();
	process.stop();
	drop(process);
	server.stop();
	drop(server);
	prepared._proxy.as_ref().unwrap().task.abort();
	drop(provider);
	restored
		.context
		.delete_stream(&restored.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_ack_recovers_only_after_real_lease_expiry(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,

	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(killed_after_ack_recovers_only_after_real_lease_expiry_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[from(activation_binary)] binary: Arc<ActivationBinary>,
	#[from(prepared_activation)]
	#[with("crash", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, true)]
	server: Process,
) {
	let mut server = server;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();

	// Startup recovery runs immediately, even with the 60s test cadence.
	// Start the replacement while there is no Run to recover and keep its
	// pulls paused until the original worker has acknowledged and died.
	let replacement_directory = directory.join("replacement");
	std::fs::create_dir_all(&replacement_directory).unwrap();
	let replacement_pause = replacement_directory.join("pause-consumers");
	std::fs::write(&replacement_pause, b"crash checkpoint").unwrap();
	let mut worker = Process::start(
		&f,
		&url,
		&schema,
		"worker",
		&directory,
		(0, true),
		binary.clone(),
	);
	let mut replacement = Process::start(
		&f,
		&url,
		&schema,
		"worker",
		&replacement_directory,
		(1, true),
		binary,
	);
	tokio::join!(worker.ready(), replacement.ready());
	let recovery_window = Instant::now();

	let barrier = directory.join("pause-after-ack");
	std::fs::write(&barrier, b"crash checkpoint").unwrap();
	let id = admit(&f, &token, task).await;
	wait_count(&f, "state = 'claimed'", 1).await;
	let leased = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, id).await
	})
	.await
	.unwrap();
	let owner = leased.lease_owner.unwrap();
	let lease_until: chrono::DateTime<chrono::Utc> =
		sqlx::query_scalar("SELECT until FROM run_leases WHERE run_id = $1")
			.bind(id)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let stream = broker
		.context
		.get_stream(&broker.stream_name)
		.await
		.unwrap();
	let mut consumer: async_nats::jetstream::consumer::PullConsumer =
		stream.get_consumer("workers-v1").await.unwrap();
	let start = Instant::now();
	while consumer.info().await.unwrap().num_ack_pending != 0 {
		assert!(start.elapsed() < Duration::from_secs(3));
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	assert_eq!(calls.load(Ordering::SeqCst), 0);
	worker.child.kill().unwrap();
	worker.child.wait().unwrap();
	drop(worker);
	std::fs::remove_file(&barrier).unwrap();
	std::fs::remove_file(&replacement_pause).unwrap();
	// Keep the real lease duration. No SQL timestamp shortening hides early takeover.
	loop {
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, id).await
		})
		.await
		.unwrap();
		let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("CURRENT_TIMESTAMP"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		if now >= lease_until {
			break;
		}
		assert_eq!(current.lease_owner, Some(owner));
		assert_eq!(current.revision, leased.revision);
		assert_eq!(calls.load(Ordering::SeqCst), 0);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	complete(&f, id).await;
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	let (claimed_at, source, publication_epoch): (chrono::DateTime<chrono::Utc>, String, i64) =
		sqlx::query_as(
			&Query::select()
				.columns([a("claimed_at"), a("claim_source"), a("publication_epoch")])
				.from(a("run_activations"))
				.and_where(Expr::col(a("run_id")).eq(Expr::value(id)))
				.and_where(Expr::col(a("worker_pid")).eq(i64::from(replacement.child.id())))
				.and_where(Expr::col(a("claimed_at")).is_not_null())
				.order_by(a("claimed_at"), reinhardt::query::Order::Asc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		claimed_at >= lease_until,
		"replacement claimed at {claimed_at} before lease expiration {lease_until}"
	);
	assert_eq!(source, "notification");
	assert!(
		publication_epoch > 0,
		"the expired lease must be re-published"
	);
	assert_eq!(
		count(
			&f,
			&format!("run_id = '{id}' AND claim_source = 'recovery'")
		)
		.await,
		0,
		"broad recovery raced the lease-expiry notification after {:?}",
		recovery_window.elapsed()
	);
	std::fs::write(directory.join("result.json"),serde_json::to_vec_pretty(&json!({"result":"passed","server_pid":server.child.id(),"replacement_pid":replacement.child.id(),"crash_checkpoint":"committed lease and broker ACK before execution","original_lease_until":lease_until,"replacement_claimed_at":claimed_at,"publication_epoch":publication_epoch,"early_takeover":false,"recovery_claims":0,"provider_calls":calls.load(Ordering::SeqCst)})).unwrap()).unwrap();
	replacement.stop();
	server.stop();
	drop(replacement);
	drop(server);
	drop(provider);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::fixture]
async fn remapped_broker() -> CertifiedNats {
	// When no DNS SAN matches, NATS can still authenticate by subject DN.
	CertifiedNats::start(
		json!({
			"port":4222, "jetstream":{"store_dir":"/tmp/jetstream"},
			"authorization":{"users":[{"user":"CN=server"}]}
		}),
		false,
	)
	.await
}

#[rstest::rstest]
#[tokio::test]
async fn event_bus_rejects_an_authenticated_non_dns_mapping(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[future(awt)] remapped_broker: CertifiedNats,
) {
	let runtime = runtime.await;
	let (mut f, url, schema) = runtime.parts();
	f.config.nats_url = remapped_broker.url("server");
	assert_eq!(remapped_broker.reported_server_user().await, "CN=server");
	let result = tokio::time::timeout(
		Duration::from_secs(10),
		aidash_server::bus::EventBus::run(f.clone()),
	)
	.await
	.expect("the event bus must stop on the wrong authenticated user");
	assert!(matches!(result, Err(aidash_server::Error::Invalid(_))));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn event_bus_retries_a_dropped_connection_and_starts_consuming(
	#[from(activation_runtime)] runtime: common::RuntimeFuture,
	#[from(nats_outage_proxy)]
	#[with(runtime.clone())]
	proxy: NatsOutageFuture,
) {
	let runtime = runtime.await;
	let (mut f, url, schema) = runtime.parts();
	let proxy = proxy.await;
	let client = aidash_integrations::nats::connection::connect(&f.config.nats_url)
		.await
		.unwrap();
	let context = async_nats::jetstream::new(client);
	// Each runtime shares the fixture broker. Observe only this deployment's consumer.
	let node = Uuid::new_v4().simple();
	f.config.deployment =
		aidash_domain::nodes::DeploymentId::parse(&format!("aidash://{node}")).unwrap();
	f.config.nats_url.clone_from(&proxy.endpoint);
	let stream_name = format!("AIDASH_{node}");
	let recovered = async {
		proxy.dropped.notified().await;
		proxy.online.send_replace(true);
		loop {
			if let Ok(stream) = context.get_stream(&stream_name).await
				&& let Ok(info) = stream.consumer_info("execution").await
				&& info.num_waiting > 0
			{
				return info;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	let info = tokio::select! {
		result = aidash_server::bus::EventBus::run(f.clone()) => panic!("outage stopped event bus: {result:?}"),
		outcome = tokio::time::timeout(Duration::from_secs(20), recovered) => outcome.expect("consumer after broker recovery"),
	};
	assert_eq!(info.config.filter_subject, format!("aidash.{node}.events"));
	context.delete_stream(&stream_name).await.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_credentials_deny_server_pull_and_validate_without_resetting_consumer(
	#[future] scoped_nats: ScopedNats,
) {
	use futures_util::StreamExt;
	let fixture = scoped_nats.await;
	for identity in [
		"worker-cell-b",
		"activity",
		"memory-recovery",
		"egress-gateway",
		"preview-gateway",
	] {
		let url = fixture._container.url(identity);
		assert!(
			aidash_integrations::nats::connection::connect(&url)
				.await
				.is_err(),
			"{identity} mapped to a NATS user"
		);
	}
	let nats_operator = fixture.nats_operator.clone();
	let operator_url = fixture.operator_url.clone();
	let server_url = fixture.server_url.clone();
	let worker_url = fixture.worker_url.clone();
	let settings = fixture.settings.clone();
	let node = fixture.node;
	let stream = fixture.stream.clone();
	let subject = fixture.subject.clone();
	let next = fixture.next.clone();
	let directory = fixture.directory.clone();

	let created = nats_operator
		.consumer
		.as_ref()
		.unwrap()
		.cached_info()
		.created;
	// A stream provisioned before #1203 carries a byte and an age limit. Runtime
	// refuses it; provisioning lifts both in place and keeps the consumer.
	let mut legacy = nats_operator
		.context
		.get_stream(&stream)
		.await
		.unwrap()
		.cached_info()
		.config
		.clone();
	legacy.max_bytes = 1024 * 1024 * 1024;
	legacy.max_age = Duration::from_secs(86400);
	nats_operator.context.update_stream(&legacy).await.unwrap();
	assert!(
		Broker::connect(&operator_url, node, &settings, true)
			.await
			.is_err()
	);
	let provisioned = Broker::provision(&operator_url, node, &settings)
		.await
		.unwrap();
	let lifted = provisioned
		.context
		.get_stream(&stream)
		.await
		.unwrap()
		.cached_info()
		.config
		.clone();
	assert!(
		lifted.max_bytes <= 0,
		"byte limit kept: {}",
		lifted.max_bytes
	);
	assert_eq!(lifted.max_age, Duration::ZERO);
	assert_eq!(provisioned.consumer.unwrap().cached_info().created, created);
	let server = Broker::connect(&server_url, node, &settings, false)
		.await
		.unwrap();
	assert!(server.consumer.is_none());
	assert!(
		Broker::connect(&server_url, node, &settings, true)
			.await
			.is_err(),
		"server cannot inspect/consume the worker consumer"
	);
	assert!(
		Broker::connect(&worker_url, "aidash://another-node", &settings, true)
			.await
			.is_err()
	);
	server
		.context
		.publish(subject.clone(), b"reference-fixture".as_slice().into())
		.await
		.unwrap()
		.await
		.unwrap();
	let mut consumer = nats_operator.consumer.clone().unwrap();
	assert_eq!(consumer.info().await.unwrap().num_pending, 1);
	let denied = tokio::time::timeout(
		Duration::from_millis(300),
		server.context.client().request(
			next.clone(),
			b"{\"batch\":1,\"no_wait\":true}".as_slice().into(),
		),
	)
	.await;
	assert!(denied.is_err() || denied.unwrap().is_err());
	assert_eq!(
		consumer.info().await.unwrap().delivered.consumer_sequence,
		0,
		"server request drained a worker activation"
	);
	let worker = Broker::connect(&worker_url, node, &settings, true)
		.await
		.unwrap();
	let mut messages = worker
		.consumer
		.as_ref()
		.unwrap()
		.fetch()
		.max_messages(1)
		.messages()
		.await
		.unwrap();
	let message = messages.next().await.unwrap().unwrap();
	message.double_ack().await.unwrap();
	assert_eq!(consumer.info().await.unwrap().num_ack_pending, 0);
	std::fs::write(directory.join("result.json"),serde_json::to_vec_pretty(&json!({"result":"passed","stream":stream,"server_publish":true,"server_pull_denied":true,"worker_pull_ack":true,"other_node_denied":true,"mismatch_did_not_reset_consumer":true,"consumer_created":created.to_string()})).unwrap()).unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn startup_reconciliation_drains_all_batches(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();
	common::tenant_root_in(f.store.pool.fixture_driver(), "acme").await;
	let mut insert = Query::insert();
	insert.into_table(a("task_executions")).columns([
		a("id"),
		a("task_id"),
		a("thread_id"),
		a("home_node"),
		a("node"),
		a("agent_id"),
		a("agent_version"),
		a("control"),
		a("tenant"),
	]);
	for _ in 0..257 {
		insert.values_panic::<_, reinhardt::query::Value>([
			Uuid::new_v4().into(),
			Uuid::new_v4().into(),
			Uuid::new_v4().into(),
			aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme")
				.to_string()
				.into(),
			aidash_domain::nodes::NodeName::derived("acme")
				.to_string()
				.into(),
			"fixture".into(),
			"1.0.0".into(),
			"PAUSED".into(),
			"acme".into(),
		]);
	}
	sqlx::query(&insert.to_string(PostgresQueryBuilder))
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	// Model an upgrade from writers predating the activation table/triggers.
	sqlx::query(
		&Query::delete()
			.from_table(a("run_activations"))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let settings = Settings {
		namespace: schema.clone(),
		..Default::default()
	};
	let broker = Broker::provision(&f.config.nats_url, f.config.deployment.as_str(), &settings)
		.await
		.unwrap();
	let runtime = aidash_server::activation::Runtime::new(f.clone(), settings, false);
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let slot = f.store.run_drains.service_slot("activation");
	let task = tokio::spawn(aidash_server::database::run_owner(
		aidash_server::database::run_root(async move |outside| {
			aidash_application::task_group::run_under_drain_slot(outside, &slot, move |child| {
				Box::pin(runtime.run(child, stopping))
			})
			.await
			.unwrap_or(Ok(()))
		}),
	));
	let outcome = tokio::time::timeout(Duration::from_secs(5), async {
		while count(&f, "reason = 'reconcile'").await < 257 {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await;
	stop.send_replace(true);
	task.await.unwrap().unwrap();
	assert!(
		outcome.is_ok(),
		"startup backfill stopped before the final batch"
	);
	assert_eq!(count(&f, "reason = 'reconcile'").await, 257);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

const EMBEDDED_WORKER_CHILD_MARKER: &str = "AIDASH_EMBEDDED_WORKER_CHILD_COMPLETED";

fn embedded_worker_child_test_name() -> String {
	match module_path!().split_once("::") {
		Some((_, module)) => format!("{module}::embedded_worker_child"),
		None => "embedded_worker_child".into(),
	}
}

fn assert_embedded_worker_child_output(output: &std::process::Output) -> Result<(), String> {
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	if !output.status.success() {
		return Err(format!(
			"embedded worker child exited with {}:\n{stdout}\n{stderr}",
			output.status
		));
	}
	if !stdout.contains("1 passed; 0 failed") {
		return Err(format!(
			"embedded worker child did not execute exactly one test case:\n{stdout}\n{stderr}"
		));
	}
	if !stdout.contains(EMBEDDED_WORKER_CHILD_MARKER) {
		return Err(format!(
			"embedded worker child did not emit completion handshake:\n{stdout}\n{stderr}"
		));
	}
	Ok(())
}

#[test]
fn embedded_worker_child_selector_matches_inventory_and_rejects_bad_filter() {
	let exe = std::env::current_exe().unwrap();
	let expected = embedded_worker_child_test_name();
	let list = std::process::Command::new(&exe)
		.args(["--ignored", "--list"])
		.output()
		.unwrap();
	assert!(list.status.success());
	let listed = String::from_utf8_lossy(&list.stdout);
	assert!(
		listed
			.lines()
			.any(|line| line.trim() == format!("{expected}: test")),
		"expected `{expected}: test` in ignored inventory, got:\n{listed}"
	);

	// A bare/wrong `--exact` filter exits 0 with `0 passed`; the parent helper must reject it.
	let bad = std::process::Command::new(&exe)
		.args([
			"--exact",
			"__deliberately_nonexistent_embedded_worker_child__",
			"--ignored",
			"--nocapture",
		])
		.output()
		.unwrap();
	assert!(bad.status.success());
	let err = assert_embedded_worker_child_output(&bad)
		.expect_err("zero-test child run must be rejected");
	assert!(
		err.contains("did not execute exactly one test case"),
		"{err}"
	);
}

#[rstest::rstest]
#[case::explicit_shutdown(true)]
#[case::continuous_worker(false)]
#[tokio::test]
async fn embedded_worker_uses_dedicated_activation_broker(
	#[case] explicit_shutdown: bool,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();
	let settings = Settings {
		namespace: schema.clone(),
		..Default::default()
	};
	let broker = Broker::provision(&f.config.nats_url, f.config.deployment.as_str(), &settings)
		.await
		.unwrap();
	broker
		.context
		.publish(broker.subject.clone(), "invalid activation".into())
		.await
		.unwrap()
		.await
		.unwrap();
	let mut database = reqwest::Url::parse(&url).unwrap();
	database
		.query_pairs_mut()
		.append_pair("options", &format!("-c application_name={schema}"));
	let child_selector = embedded_worker_child_test_name();
	let output = tokio::process::Command::new(std::env::current_exe().unwrap())
		.args(["--exact", &child_selector, "--ignored", "--nocapture"])
		.env("AIDASH_ACTIVATION_CHILD_DATABASE", database.as_str())
		.env(
			"AIDASH_ACTIVATION_CHILD_UNTIL",
			explicit_shutdown.to_string(),
		)
		.env("AIDASH_ACTIVATION_NATS_URL", &f.config.nats_url)
		.env("AIDASH_ACTIVATION_NAMESPACE", &schema)
		.env("AIDASH_ACTIVATION_BOOTSTRAP", "false")
		.env_remove("AIDASH_ACTIVATION_TEST_RECOVERY_MS")
		.env_remove("AIDASH_ACTIVATION_TEST_PAUSE_FILE")
		.env_remove("AIDASH_ACTIVATION_TEST_AFTER_ACK_PAUSE_FILE")
		.kill_on_drop(true)
		.output()
		.await
		.unwrap();
	assert_embedded_worker_child_output(&output).unwrap_or_else(|err| panic!("{err}"));
	let quarantined: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("activation_quarantine"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		quarantined, 1,
		"parent database must observe the quarantined activation written by the child worker"
	);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
#[ignore = "subprocess helper: dedicated broker environment must be isolated"]
async fn embedded_worker_child(#[future(awt)] child_runtime: Federation) {
	let f = child_runtime;
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let explicit_shutdown = std::env::var("AIDASH_ACTIVATION_CHILD_UNTIL").unwrap() == "true";
	let mut worker = tokio::spawn(async move {
		if explicit_shutdown {
			harness.run_worker_until(stopping).await
		} else {
			harness.run_worker().await
		}
	});
	let outcome = tokio::time::timeout(Duration::from_secs(15), async {
		loop {
			let quarantined: i64 = sqlx::query_scalar(
				&Query::select()
					.expr(Expr::cust("COUNT(*)"))
					.from(a("activation_quarantine"))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
			if quarantined == 1 {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await;
	assert!(
		!worker.is_finished(),
		"worker exited without a shutdown request"
	);
	if explicit_shutdown {
		stop.send_replace(true);
		(&mut worker).await.unwrap().unwrap();
	} else {
		worker.abort();
		assert!(worker.await.unwrap_err().is_cancelled());
	}
	assert!(
		outcome.is_ok(),
		"embedded worker never consumed the dedicated broker notification"
	);
	assert_eq!(f.config.nats_url, "nats://127.0.0.1:1");
	println!("{EMBEDDED_WORKER_CHILD_MARKER}");
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

#[rstest::fixture]
fn activation_address() -> std::net::TcpListener {
	// Keep the port reserved while database setup and earlier process tests run.
	std::net::TcpListener::bind("127.0.0.1:0").unwrap()
}
#[rstest::fixture]
fn activation_runtime(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	activation_address: std::net::TcpListener,
) -> common::RuntimeFuture {
	use futures_util::FutureExt;
	async move {
		let mut runtime = runtime.await;
		runtime.federation.config.endpoint =
			format!("http://{}", activation_address.local_addr().unwrap());
		runtime.process_listener = Some(Arc::new(std::sync::Mutex::new(Some(activation_address))));
		runtime
	}
	.boxed()
	.shared()
}

#[rstest::fixture]
async fn child_runtime(
	#[from(reinhardt::test::fixtures::http_client)] reinhardt_http_client: reqwest::Client,
) -> Federation {
	let database = std::env::var("AIDASH_ACTIVATION_CHILD_DATABASE").unwrap();
	let node = "aidash://execution-test";
	let pool = aidash_server::database::runtime::connect(&database, 10)
		.await
		.unwrap()
		.into_postgres()
		.unwrap();
	let store = aidash_server::store::Store::from_pool(
		pool,
		aidash_domain::nodes::DeploymentId::parse(node).unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(common::fixture_cache_salt()));
	Federation {
		sandbox: Default::default(),
		registry: aidash_server::registry::Registry::new(store.pool.clone(), &store.deployment)
			.unwrap(),
		store,
		config: aidash_server::config::Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			deployment: aidash_domain::nodes::DeploymentId::parse(node).unwrap(),
			endpoint: "http://127.0.0.1:8080".into(),
			database_url: database,
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
			nats_url: "nats://127.0.0.1:1".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			demo_data: false,
			oidc: None,
			federation: true,
			deployment_key: None,
			sign_in: None,
			marketplace: aidash_server::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		},
		client: reinhardt_http_client,
		notify: Arc::new(tokio::sync::Notify::new()),
	}
}

#[rstest::fixture]
fn separate_process_notifications_and_negative_control_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {
        let calls = calls.clone(); async move {
            calls.fetch_add(1,Ordering::SeqCst);
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Activation fixture completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }
    })).into_server_router())
}
#[rstest::fixture]
fn atomic_deadlines_duplicates_quarantine_and_input_during_active_owner_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(upstream_fixtures::available)] blocked: Arc<std::sync::atomic::AtomicBool>,
	permits: Arc<tokio::sync::Semaphore>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply({
        let calls=calls.clone();let blocked=blocked.clone();let permits=permits.clone();
        move |_request: reinhardt::Request| { let calls=calls.clone();let blocked=blocked.clone();let permits=permits.clone(); async move {
            calls.fetch_add(1,Ordering::SeqCst);
            if blocked.load(Ordering::SeqCst) { permits.acquire().await.unwrap().forget(); }
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Fixture completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }}
    })).into_server_router())
}
#[rstest::fixture]
fn broker_absence_reconnect_and_empty_storage_preserve_accepted_work_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {let calls=calls.clone();async move {
        calls.fetch_add(1,Ordering::SeqCst);
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Recovered"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
    }})).into_server_router())
}
#[rstest::fixture]
fn killed_after_ack_recovers_only_after_real_lease_expiry_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {let calls=calls.clone();async move {
        calls.fetch_add(1,Ordering::SeqCst);
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Recovered once"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
    }})).into_server_router())
}

#[rstest::fixture]
fn permits() -> Arc<tokio::sync::Semaphore> {
	Arc::new(tokio::sync::Semaphore::new(0))
}
#[rstest::fixture]
fn thread_id() -> Uuid {
	Uuid::new_v4()
}

type NatsOutageFuture =
	futures_util::future::Shared<futures_util::future::BoxFuture<'static, Arc<NatsOutageProxy>>>;
struct NatsOutageProxy {
	_environment: Arc<TestEnvironment>,
	endpoint: String,
	online: tokio::sync::watch::Sender<bool>,
	dropped: Arc<tokio::sync::Notify>,
	task: tokio::task::JoinHandle<()>,
}
impl Drop for NatsOutageProxy {
	fn drop(&mut self) {
		self.task.abort();
	}
}
type NatsListenerFuture = futures_util::future::BoxFuture<'static, tokio::net::TcpListener>;
#[rstest::fixture]
fn nats_proxy_listener() -> NatsListenerFuture {
	use futures_util::FutureExt;
	async move {
		// Raw NATS frames and disconnects are the test contract; HTTP guards cannot proxy them.
		tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()
	}
	.boxed()
}
#[rstest::fixture]
fn broker_online() -> tokio::sync::watch::Sender<bool> {
	tokio::sync::watch::channel(false).0
}
#[rstest::fixture]
fn nats_outage_proxy(
	#[from(activation_runtime)] runtime: common::RuntimeFuture,
	nats_proxy_listener: NatsListenerFuture,
	broker_online: tokio::sync::watch::Sender<bool>,
) -> NatsOutageFuture {
	use futures_util::FutureExt;
	async move {
		let runtime = runtime.await;
		let environment = runtime.environment();
		let nats = reqwest::Url::parse(&environment.nats_url).unwrap();
		let upstream = format!("{}:{}", nats.host_str().unwrap(), nats.port().unwrap());
		let listener = nats_proxy_listener.await;
		let mut endpoint = nats.clone();
		endpoint
			.set_port(Some(listener.local_addr().unwrap().port()))
			.unwrap();
		let endpoint = endpoint.to_string();
		let online = broker_online;
		let mut status = online.subscribe();
		let dropped = Arc::new(tokio::sync::Notify::new());
		let report_drop = dropped.clone();
		let proxy = tokio::spawn(async move {
			// Aborting the fixture task drops this JoinSet and cancels every live bridge.
			let mut connections = tokio::task::JoinSet::new();
			loop {
				let (mut client, _) = listener.accept().await.unwrap();
				if !*status.borrow_and_update() {
					report_drop.notify_one();
					continue;
				}
				let upstream = upstream.clone();
				let mut status = status.clone();
				connections.spawn(async move {
					let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
					tokio::select! {
						_=tokio::io::copy_bidirectional(&mut client,&mut server)=>{},
						_=status.changed()=>{},
					}
				});
			}
		});
		Arc::new(NatsOutageProxy {
			_environment: environment,
			endpoint,
			online,
			dropped,
			task: proxy,
		})
	}
	.boxed()
	.shared()
}

struct ActivationBinary {
	executable: PathBuf,
	_directory: tempfile::TempDir,
}
#[rstest::fixture]
fn activation_binary(
	#[from(reinhardt::test::fixtures::temp_dir)] temp_dir: tempfile::TempDir,
) -> Arc<ActivationBinary> {
	#[cfg(target_os = "macos")]
	let executable = {
		let path = temp_dir.path().join("aidash");
		std::fs::copy(env!("CARGO_BIN_EXE_aidash"), &path)
			.expect("snapshot exact child executable on local storage");
		path
	};
	#[cfg(not(target_os = "macos"))]
	let executable = PathBuf::from(env!("CARGO_BIN_EXE_aidash"));
	Arc::new(ActivationBinary {
		executable,
		_directory: temp_dir,
	})
}
type PreparedActivationFuture =
	futures_util::future::Shared<futures_util::future::BoxFuture<'static, Arc<PreparedActivation>>>;
struct PreparedActivation {
	runtime: common::RuntimeFixture,
	_application: common::TestApplication,
	provider: Arc<TestServerGuard>,
	token: String,
	task: Uuid,
	settings: Settings,
	broker: Broker,
	directory: Arc<ActivationDirectory>,
	_serial: tokio::sync::MutexGuard<'static, ()>,
	_proxy: Option<Arc<NatsOutageProxy>>,
}
struct ActivationDirectory {
	path: PathBuf,
	_directory: tempfile::TempDir,
}
type ActivationDirectoryFuture = futures_util::future::Shared<
	futures_util::future::BoxFuture<'static, Arc<ActivationDirectory>>,
>;
#[rstest::fixture]
fn activation_directory(
	#[default("main")] label: &str,
	#[from(activation_runtime)] runtime: common::RuntimeFuture,
	#[from(reinhardt::test::fixtures::temp_dir)] temp_dir: tempfile::TempDir,
) -> ActivationDirectoryFuture {
	use futures_util::FutureExt;
	let label = label.to_owned();
	async move {
		let _runtime = runtime.await;
		let path = std::env::var_os("AIDASH_ACTIVATION_EVIDENCE_DIR")
			.map(|path| {
				if label == "main" {
					PathBuf::from(path)
				} else {
					PathBuf::from(path).join(&label)
				}
			})
			.unwrap_or_else(|| temp_dir.path().join(&label));
		std::fs::create_dir_all(&path).unwrap();
		Arc::new(ActivationDirectory {
			path,
			_directory: temp_dir,
		})
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn process_serial() -> futures_util::future::BoxFuture<'static, tokio::sync::MutexGuard<'static, ()>>
{
	use futures_util::FutureExt;
	PROCESS_TESTS.lock().boxed()
}
#[rstest::fixture]
fn outage_activation(
	#[from(upstream_fixtures::hits)] _calls: Arc<AtomicUsize>,
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,
	#[from(broker_absence_reconnect_and_empty_storage_preserve_accepted_work_router)]
	#[with(_calls.clone())]
	_router: Arc<Router>,
	#[from(nats_outage_proxy)]
	#[with(_runtime.clone())]
	_proxy: NatsOutageFuture,
	#[from(prepared_activation)]
	#[with("outage", _runtime.clone(), _router.clone(), Some(_proxy.clone()))]
	prepared: PreparedActivationFuture,
) -> PreparedActivationFuture {
	prepared
}

#[rstest::fixture]
fn prepared_activation(
	#[default("main")] label: &str,
	#[from(activation_runtime)] runtime: common::RuntimeFuture,
	#[default(Arc::new(Router::new()))] router: Arc<Router>,
	#[default(None)] proxy: Option<NatsOutageFuture>,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	application: common::ApplicationFuture,
	#[from(upstream_fixtures::provider_transport)]
	#[with(router.clone())]
	provider: upstream_fixtures::UpstreamFuture,
	#[from(activation_resources)]
	#[with(label, runtime.clone())]
	_state: ActivationResources,
) -> PreparedActivationFuture {
	let ActivationResources {
		directory,
		process_serial,
	} = _state;
	let label = label.to_owned();
	let _ = router;
	use futures_util::FutureExt;
	async move {
		let serial = process_serial.await;
		let mut runtime = runtime.await;
		let application = application.await.application;
		let provider = provider.await;
		let directory = directory.await;
		let (_, token, task) = common::bootstrap_unassigned(
			&runtime.federation,
			&application,
			&provider.url,
			false,
			label == "ordering" || label == "area",
		)
		.await;
		// Keep the measured workload fixed as release Skills and default tools
		// grow. These process scenarios only request a model reply or task_wait.
		let f = &runtime.federation;
		let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let mut agent =
			crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
		agent.id = "activation".into();
		agent.binding_normalization = None;
		agent.config["bindings"] = json!([]);
		agent.config["remove_default"] = json!(
			aidash_domain::registry::bindings::DEFAULT_TOOLS
				.iter()
				.copied()
				.filter(|name| *name != "task_wait")
				.collect::<Vec<_>>()
		);
		// The scripted model calls task_wait without loading it first.
		crate::common::expose_every_tool(f.config.deployment.as_str(), &mut agent.config);
		crate::common::register_entry(&f.registry, &tenant, agent.clone()).await;
		common::approve_agent(f, "acme", &agent).await;
		let settings = Settings {
			namespace: runtime.schema.clone(),
			..Default::default()
		};
		let broker = Broker::provision(
			&runtime.federation.config.nats_url,
			runtime.federation.config.deployment.as_str(),
			&settings,
		)
		.await
		.unwrap();
		let proxy = if let Some(proxy) = proxy {
			let proxy = proxy.await;
			runtime.federation.config.nats_url = proxy.endpoint.clone();
			Some(proxy)
		} else {
			None
		};
		Arc::new(PreparedActivation {
			runtime,
			_application: application,
			provider,
			token,
			task,
			settings,
			broker,
			directory,
			_serial: serial,
			_proxy: proxy,
		})
	}
	.boxed()
	.shared()
}
struct InitialCommand {
	command: std::process::Command,
	log: PathBuf,
	consumes: bool,
	binary: Arc<ActivationBinary>,
}
type InitialCommandFuture = futures_util::future::BoxFuture<'static, InitialCommand>;
#[rstest::fixture]
fn initial_command(
	prepared_activation: PreparedActivationFuture,
	#[default("server")] mode: &str,
	#[default(0)] ordinal: usize,
	#[default(true)] delayed: bool,
	#[from(activation_binary)] binary: Arc<ActivationBinary>,
	#[from(initial_environment)]
	#[with(prepared_activation.clone(), mode)]
	environment: InitialEnvironmentFuture,
) -> InitialCommandFuture {
	use futures_util::FutureExt;
	let mode = mode.to_owned();
	async move {
		let prepared = prepared_activation.await;
		let f = &prepared.runtime.federation;
		let schema = prepared.runtime.schema.as_str();
		let directory = prepared.directory.path.as_path();
		let mode = mode.as_str();

		let log = directory.join(format!("{mode}-{ordinal}.log"));
		let file = std::fs::File::create(&log).unwrap();
		let executable = &binary.executable;
		let mut cmd = std::process::Command::new(executable);
		cmd.args([mode])
			.envs(environment.await)
			.env("AIDASH_DEPLOYMENT_ID", f.config.deployment.as_str())
			.env("AIDASH_ENDPOINT", &f.config.endpoint)
			.env(
				"AIDASH_LISTEN",
				reqwest::Url::parse(&f.config.endpoint)
					.unwrap()
					.socket_addrs(|| None)
					.unwrap()[0]
					.to_string(),
			)

			.env("AIDASH_ACTIVATION_NAMESPACE", schema)
			.env("AIDASH_ACTIVATION_BOOTSTRAP", "false")
			.env("AIDASH_WORKER_SLOTS", "2")
			.env("AIDASH_ENV", "test")
			// Notice a lost message within the tests' completion budgets.
			.env("AIDASH_ACTIVATION_TEST_STATUS_MS", "500")
			.env(
				"AIDASH_ACTIVATION_TEST_AFTER_ACK_PAUSE_FILE",
				directory.join("pause-after-ack"),
			)
			.env(
				"AIDASH_ACTIVATION_TEST_PAUSE_FILE",
				directory.join("pause-consumers"),
			)
			.env("RUST_LOG", "aidash=info")
			.stdout(file.try_clone().unwrap())
			.stderr(file);
		if delayed {
			cmd.env("AIDASH_ACTIVATION_TEST_RECOVERY_MS", "60000");
		} else {
			cmd.env_remove("AIDASH_ACTIVATION_TEST_RECOVERY_MS");
		}
		InitialCommand {
			command: cmd,
			log,
			consumes: mode != "server",
			binary,
		}
	}
	.boxed()
}
#[rstest::fixture]
async fn initial_process(
	prepared_activation: PreparedActivationFuture,
	#[default("server")] mode: &str,
	#[default(0)] ordinal: usize,
	#[default(true)] delayed: bool,
	#[default(true)] wait_for_ready: bool,
	#[from(initial_command)]
	#[with(prepared_activation.clone(), mode, ordinal, delayed)]
	initial_command: InitialCommandFuture,
) -> Process {
	let owner = prepared_activation.await;
	let _ = (mode, ordinal, delayed);
	let InitialCommand {
		mut command,
		log,
		consumes,
		binary,
	} = initial_command.await;
	// Workers share the advertised endpoint but do not bind its HTTP listener.
	// Release the reservation only when the server is about to take it over.
	if mode != "worker" {
		owner
			.runtime
			.process_listener
			.as_ref()
			.unwrap()
			.lock()
			.unwrap()
			.take();
	}
	let mut process = Process {
		_fixture_owner: Some(owner),
		child: command.spawn().unwrap(),
		log,
		consumes,
		#[cfg(target_os = "macos")]
		_binary_directory: binary,
	};
	#[cfg(not(target_os = "macos"))]
	let _ = binary;
	if wait_for_ready {
		process.ready().await;
	}
	process
}

struct ScopedNats {
	nats_operator: Broker,
	operator_url: String,
	server_url: String,
	worker_url: String,
	settings: Settings,
	node: &'static str,
	stream: String,
	subject: String,
	next: String,
	directory: PathBuf,
	_directory: tempfile::TempDir,
	_container: CertifiedNats,
	_serial: tokio::sync::MutexGuard<'static, ()>,
}
#[rstest::fixture]
async fn scoped_nats(
	#[from(reinhardt::test::fixtures::temp_dir)] temp_dir: tempfile::TempDir,
	process_serial: futures_util::future::BoxFuture<'static, tokio::sync::MutexGuard<'static, ()>>,
) -> ScopedNats {
	// reinhardt-web#6660: no NATS fixture exposes the exact scoped JetStream permissions.

	let serial = process_serial.await;
	let name = format!("aidash-activation-permissions-{}", Uuid::new_v4().simple());
	let directory = std::env::var_os("AIDASH_ACTIVATION_EVIDENCE_DIR")
		.map(|path| PathBuf::from(path).join("permissions"))
		.unwrap_or_else(|| temp_dir.path().join("permissions"));
	std::fs::create_dir_all(&directory).unwrap();
	let settings = Settings {
		namespace: name.clone(),
		..Default::default()
	};
	let node = "aidash://permissions";
	let (stream, subject) = Broker::names(node, &settings);
	let next = format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.workers-v1");
	let container = CertifiedNats::for_cell(node, &settings.namespace).await;
	let operator_url = container.url("migration");
	let server_url = container.url("server");
	let worker_url = container.url("worker");
	let start = Instant::now();
	let nats_operator = loop {
		if let Ok(broker) = Broker::provision(&operator_url, node, &settings).await {
			break broker;
		}
		if start.elapsed() >= Duration::from_secs(10) {
			panic!("scoped NATS did not provision the activation stream");
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	};
	ScopedNats {
		nats_operator,
		operator_url,
		server_url,
		worker_url,
		settings,
		node,
		stream,
		subject,
		next,
		directory,
		_directory: temp_dir,
		_container: container,
		_serial: serial,
	}
}

type InitialEnvironmentFuture =
	futures_util::future::BoxFuture<'static, Vec<(&'static str, String)>>;
#[rstest::fixture]
fn initial_environment(
	prepared_activation: PreparedActivationFuture,
	#[default("server")] mode: &str,
) -> InitialEnvironmentFuture {
	use futures_util::FutureExt;
	let worker_count = if mode == "server" { 0 } else { 2 };
	let mode = mode.to_owned();
	async move {
		let prepared = prepared_activation.await;
		let f = &prepared.runtime.federation;
		let mut database = reqwest::Url::parse(&prepared.runtime.url).unwrap();
		database.query_pairs_mut().append_pair(
			"options",
			&format!("-c application_name={}", prepared.runtime.schema),
		);
		native_process_environment(
			f,
			database.as_str(),
			&prepared.directory.path,
			&mode,
			worker_count,
		)
	}
	.boxed()
}

struct ActivationResources {
	directory: ActivationDirectoryFuture,
	process_serial: futures_util::future::BoxFuture<'static, tokio::sync::MutexGuard<'static, ()>>,
}
#[rstest::fixture]
fn activation_resources(
	#[default("main")] label: &str,
	#[from(activation_runtime)] runtime: common::RuntimeFuture,
	#[from(activation_directory)]
	#[with(label, runtime.clone())]
	directory: ActivationDirectoryFuture,
	process_serial: futures_util::future::BoxFuture<'static, tokio::sync::MutexGuard<'static, ()>>,
) -> ActivationResources {
	let _ = (label, runtime);
	ActivationResources {
		directory,
		process_serial,
	}
}

#[derive(Clone)]
struct DeadlineState {
	calls: Arc<AtomicUsize>,
	blocked: Arc<std::sync::atomic::AtomicBool>,
	permits: Arc<tokio::sync::Semaphore>,
}
#[rstest::fixture]
fn deadline_state(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(upstream_fixtures::available)] blocked: Arc<std::sync::atomic::AtomicBool>,
	permits: Arc<tokio::sync::Semaphore>,
) -> DeadlineState {
	DeadlineState {
		calls,
		blocked,
		permits,
	}
}
