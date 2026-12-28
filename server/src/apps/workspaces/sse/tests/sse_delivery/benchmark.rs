//! Deliberately opt-in, fixed-duration acceptance; failures retain raw evidence.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::Expr;
use sqlx::Executor;

async fn servers(
	fixture: &Fixture,
	dir: &Path,
	interval: u64,
	binary: &Path,
	candidate: bool,
) -> Vec<Process> {
	let mut processes = Vec::new();
	for n in 0..3 {
		let mut p = Process::start(fixture, dir, n, interval, binary);
		p.ready(fixture, candidate).await;
		processes.push(p);
	}
	processes
}
fn scope(index: usize, fixture: &Fixture) -> Option<Uuid> {
	// Nine filtered clients per Thread, plus ten all-Thread clients.
	(index < 90).then(|| fixture.threads[index % 10])
}
async fn observers(
	processes: &[Process],
	fixture: &Fixture,
) -> (Vec<RemoteStream>, mpsc::UnboundedReceiver<Received>) {
	let (send, receive) = mpsc::unbounded_channel();
	let mut streams = Vec::new();
	for n in 0..100 {
		streams.push(
			observe(
				&processes[n % 3],
				fixture,
				n,
				scope(n, fixture),
				-1,
				send.clone(),
			)
			.await,
		);
	}
	// Confirm every real HTTP body and independent notification subscriber.
	for (n, process) in processes.iter().enumerate() {
		assert_eq!(
			metric(&process.metrics().await, "aidash_sse_connections"),
			if n == 0 { 34.0 } else { 33.0 }
		);
	}
	(streams, receive)
}
async fn metrics_all(processes: &[Process]) -> Vec<String> {
	let snapshots = futures_util::future::join_all(processes.iter().map(Process::metrics)).await;
	assert_eq!(
		snapshots
			.iter()
			.map(|text| metric(text, "aidash_sse_connections"))
			.sum::<f64>(),
		100.0,
		"all observers must remain connected throughout each window"
	);
	snapshots
}
async fn prime(fixture: &Fixture, received: &mut mpsc::UnboundedReceiver<Received>) {
	for thread in &fixture.threads {
		aidash_server::database::test_root(async |outside| {
			fixture
				.f
				.store
				.emit(
					outside,
					&TEST_FIXTURE,
					Some(*thread),
					"thread.updated",
					json!({"id":thread,"warmup":true}),
				)
				.await
		})
		.await
		.unwrap();
	}
	let mut counts = [0_usize; 100];
	for observation in receive(received, 190, 10).await {
		assert_eq!(observation.data["data"]["warmup"], true);
		counts[observation.client] += 1;
	}
	for (index, count) in counts.into_iter().enumerate() {
		assert_eq!(count, if index < 90 { 1 } else { 10 });
	}
}
fn resources(processes: &[Process]) -> Value {
	let ids = processes
		.iter()
		.map(|p| p.child.id().to_string())
		.collect::<Vec<_>>()
		.join(",");
	let output = Command::new("ps")
		.args(["-p", &ids, "-o", "pid=,time=,%cpu=,rss="])
		.output()
		.unwrap();
	json!({"columns":["pid","cumulative_cpu_time","cpu_percent","rss_kib"],"ps":String::from_utf8(output.stdout).unwrap()})
}
async fn sql_counts(fixture: &Fixture) -> Value {
	let timings: Vec<(String, i64, f64, f64)> = sqlx::query_as(
		&Query::select()
			.columns(["query", "calls", "total_exec_time", "max_exec_time"].map(Alias::new))
			.from((Alias::new("public"), Alias::new("pg_stat_statements")))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let rows: Vec<_> = timings
		.iter()
		.map(|(query, calls, _, _)| (query.clone(), *calls))
		.collect();
	let mut total = 0;
	let mut events = 0;
	let mut authority = 0;
	let mut visibility = 0;
	let mut outbox = 0;
	for (query, calls) in &rows {
		total += calls;
		if query.starts_with("SELECT") && query.contains("FROM \"events\"") {
			events += calls;
		}
		if query.contains("authorization_") {
			authority += calls;
		}
		if query.contains("FROM \"atomic_gate\"") {
			visibility += calls;
		}
		if query.starts_with("UPDATE \"events\"") {
			outbox += calls;
		}
	}
	json!({"all":total,"event_reads":events,"authority_statements":authority,"visibility_statements":visibility,"outbox_statements":outbox,"rows":rows,"statement_timings":timings})
}
fn delta(before: &Value, after: &Value, name: &str) -> i64 {
	after[name].as_i64().unwrap() - before[name].as_i64().unwrap()
}
fn quantile(values: &[f64], fraction: f64) -> f64 {
	values[((values.len() as f64 * fraction).ceil() as usize).saturating_sub(1)]
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

type ScenarioFuture =
	futures_util::future::Shared<futures_util::future::BoxFuture<'static, (Arc<Fixture>, PathBuf)>>;
#[fixture]
fn scenario(
	#[default(String::from("active"))] label: String,
	#[default(Duration::from_secs(60))] interval: Duration,
	#[from(sse_fixture)]
	#[with(interval)]
	root: SseFuture,
	#[from(evidence_directory)]
	#[with(label.clone(),root.clone())]
	dir_future: DirectoryFuture,
) -> ScenarioFuture {
	let _ = (interval, label);
	async move {
		let fixture = root.await;
		let dir = dir_future.await;
		(fixture, dir)
	}
	.boxed()
	.shared()
}
#[fixture]
fn active_group(
	#[from(scenario)]
	#[with(String::from("active-0"))]
	a: ScenarioFuture,
	#[from(scenario)]
	#[with(String::from("active-1"))]
	b: ScenarioFuture,
	#[from(scenario)]
	#[with(String::from("active-2"))]
	c: ScenarioFuture,
) -> Vec<ScenarioFuture> {
	vec![a, b, c]
}
#[fixture]
fn idle_pair(
	#[default(0)] repetition: usize,
	#[from(scenario)]
	#[with(format!("idle-baseline-{repetition}"),Duration::from_secs(5))]
	baseline: ScenarioFuture,
	#[from(scenario)]
	#[with(format!("idle-candidate-{repetition}"),Duration::from_secs(5))]
	candidate: ScenarioFuture,
) -> Vec<ScenarioFuture> {
	let _ = repetition;
	vec![baseline, candidate]
}
#[fixture]
fn benchmark_roots(
	active_group: Vec<ScenarioFuture>,
	#[from(idle_pair)]
	#[with(0)]
	a: Vec<ScenarioFuture>,
	#[from(idle_pair)]
	#[with(1)]
	b: Vec<ScenarioFuture>,
	#[from(idle_pair)]
	#[with(2)]
	c: Vec<ScenarioFuture>,
) -> std::collections::VecDeque<ScenarioFuture> {
	active_group
		.into_iter()
		.chain(a)
		.chain(b)
		.chain(c)
		.collect()
}
