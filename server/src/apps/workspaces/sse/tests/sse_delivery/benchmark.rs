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
fn delta(before: &Value, after: &Value, name: &str) -> i64 {
	after[name].as_i64().unwrap() - before[name].as_i64().unwrap()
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
