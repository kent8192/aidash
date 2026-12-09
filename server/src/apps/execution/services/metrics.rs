//! Process metrics samplers. Metrics leave through OpenTelemetry (#1428);
//! the former Prometheus `/metrics` listener is gone.
use crate::Result;
use std::time::Duration;

/// How often the database pools' use is sampled.
const POOL_SAMPLE: Duration = Duration::from_secs(5);

/// Records how many connections each named pool holds, how many of them are
/// idle and the most it may hold, so that waiting on the pool can be told apart
/// from waiting on a lock (#909).
fn sample_pools(pools: &[(&'static str, crate::database::native::Pool)]) {
	for (name, pool) in pools {
		let usage = pool.usage();
		let idle = usage.idle as f64;
		metrics::gauge!("aidash_db_pool_connections", "pool" => *name, "state" => "in_use")
			.set((f64::from(usage.open) - idle).max(0.0));
		metrics::gauge!("aidash_db_pool_connections", "pool" => *name, "state" => "idle").set(idle);
		metrics::gauge!("aidash_db_pool_max_connections", "pool" => *name)
			.set(f64::from(usage.max));
	}
}

#[derive(serde::Deserialize)]
struct CapacitySample {
	unavailable: std::collections::BTreeMap<String, u64>,
	oldest_seconds: std::collections::BTreeMap<String, f64>,
	crashes_last_hour: std::collections::BTreeMap<String, u64>,
	max_crashes_last_hour: u64,
	sampled: u64,
	over_memory: u64,
}

async fn sample_runner(runner: Option<aidash_integrations::runner::RunnerHttp>) {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	let Some(runner) = runner else {
		return std::future::pending::<()>().await;
	};
	let mut tick = tokio::time::interval(Duration::from_secs(15));
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		tick.tick().await;
		let sample = runner
			.request("GET", "/v2/capacity-metrics", None)
			.await
			.ok()
			.and_then(|value| serde_json::from_value::<CapacitySample>(value).ok());
		let Some(sample) = sample else {
			metrics::gauge!("aidash_runner_capacity_sample_available").set(0.0);
			continue;
		};
		metrics::gauge!("aidash_runner_capacity_sample_available").set(1.0);
		for reason in [
			"volume_mount_failed",
			"volume_attach_failed",
			"image_missing",
			"image_unauthorized",
			"image_pull",
			"unschedulable",
			"node_lost",
			"crash_loop",
		] {
			metrics::gauge!("aidash_scratch_space_unavailable","reason"=>reason)
				.set(*sample.unavailable.get(reason).unwrap_or(&0) as f64);
			metrics::gauge!("aidash_scratch_space_unavailable_seconds","reason"=>reason)
				.set(*sample.oldest_seconds.get(reason).unwrap_or(&0.0));
		}
		for cause in [
			"oom",
			"container_exit",
			"disk_full",
			"broken_system",
			"host_task_limit",
		] {
			metrics::gauge!("aidash_execution_pod_crashes_last_hour","cause"=>cause)
				.set(*sample.crashes_last_hour.get(cause).unwrap_or(&0) as f64);
		}
		metrics::gauge!("aidash_execution_pod_max_crashes_last_hour")
			.set(sample.max_crashes_last_hour as f64);
		metrics::gauge!("aidash_execution_pods_sampled").set(sample.sampled as f64);
		metrics::gauge!("aidash_execution_pods_over_memory_threshold")
			.set(sample.over_memory as f64);
	}
}

async fn sample_outages(pool: Option<crate::database::native::Pool>) {
	use aidash_application::tenancy::DeploymentScopeReason;
	use std::collections::BTreeMap;
	let Some(pool) = pool else {
		return std::future::pending::<()>().await;
	};
	let mut tick = tokio::time::interval(Duration::from_secs(15));
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		tick.tick().await;
		let Ok(rows) = crate::apps::execution::repositories::outages::list(
			&pool,
			DeploymentScopeReason::UsageSampling,
		)
		.await
		else {
			metrics::gauge!("aidash_outage_sample_available").set(0.0);
			continue;
		};
		metrics::gauge!("aidash_outage_sample_available").set(1.0);
		let now = chrono::Utc::now();
		for kind in [
			"Execution Pod",
			"Provider",
			"Runner",
			"MCP endpoint",
			"Node",
			"Decider",
		] {
			let mut counts = BTreeMap::new();
			let mut incidents = 0;
			let mut oldest = 0;
			for row in rows.iter().filter(|row| row.kind == kind) {
				incidents += 1;
				oldest = oldest.max((now - row.since).num_seconds());
				*counts.entry(row.reason.as_str()).or_insert(0) += row.waiting;
			}
			metrics::gauge!("aidash_outages_open", "kind"=>kind).set(incidents as f64);
			metrics::gauge!("aidash_outage_oldest_seconds", "kind"=>kind).set(oldest as f64);
			for reason in [
				"timeout",
				"transport",
				"runner_disk_full",
				"runner_unavailable",
				"version_skew",
				"startup_timeout",
				"volume_attach_failed",
				"volume_mount_failed",
				"image_pull",
				"crash_loop",
				"node_lost",
				"unschedulable",
				"pod_updating",
				"pod_unavailable",
				"rate_limit",
				"unavailable",
				"plan_allowance",
			] {
				metrics::gauge!("aidash_outage_runs_waiting", "kind"=>kind, "reason"=>reason)
					.set(*counts.get(reason).unwrap_or(&0) as f64);
			}
		}
	}
}

pub async fn run(
	outage_pool: Option<crate::database::native::Pool>,
	runner: Option<aidash_integrations::runner::RunnerHttp>,
	shutdown: reinhardt::server::ShutdownCoordinator,
	pools: Vec<(&'static str, crate::database::native::Pool)>,
) -> Result<()> {
	let mut stopping = shutdown.subscribe();
	let sampling = sample_runner(runner);
	let outages = sample_outages(outage_pool);
	tokio::pin!(sampling, outages);
	let mut sample = tokio::time::interval(POOL_SAMPLE);
	sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			_ = sample.tick() => sample_pools(&pools),
			_ = &mut outages => return Ok(()),
			_ = &mut sampling => return Ok(()),
			_ = stopping.recv() => return Ok(()),
		}
	}
}
