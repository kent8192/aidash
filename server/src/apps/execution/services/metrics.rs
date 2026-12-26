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
	#[serde(default)]
	orphans_deleted: u64,
}

impl CapacitySample {
	fn record_orphans(&self, previous: &mut u64) {
		// The Runner reports a process total. A decrease starts a new series.
		let delta = self
			.orphans_deleted
			.checked_sub(*previous)
			.unwrap_or(self.orphans_deleted);
		metrics::counter!("aidash_task_pod_orphans_deleted_total").increment(delta);
		*previous = self.orphans_deleted;
	}
}

async fn sample_runner(runner: Option<aidash_integrations::runner::RunnerHttp>) {
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	let Some(runner) = runner else {
		return std::future::pending::<()>().await;
	};
	let mut previous_orphans = 0;
	let mut tick = tokio::time::interval(Duration::from_secs(15));
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		tick.tick().await;
		let sample = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				runner
					.request(outside, "GET", "/v2/capacity-metrics", None)
					.await
			}),
		)
		.await
		.ok()
		.and_then(|value| serde_json::from_value::<CapacitySample>(value).ok());
		let Some(sample) = sample else {
			metrics::gauge!("aidash_runner_capacity_sample_available").set(0.0);
			continue;
		};
		metrics::gauge!("aidash_runner_capacity_sample_available").set(1.0);
		sample.record_orphans(&mut previous_orphans);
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
		let Ok((rows, parked)) = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				use crate::apps::execution::repositories::outages;
				let reason = DeploymentScopeReason::UsageSampling;
				let rows = outages::list(outside, &pool, reason).await?;
				let parked = outages::parked_counts(outside, &pool, reason).await?;
				Result::<_>::Ok((rows, parked))
			}),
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
			metrics::gauge!("aidash_outage_parked_runs", "kind"=>kind)
				.set(*parked.get(kind).unwrap_or(&0) as f64);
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
	let _ = crate::database::provider_io::try_isolated_root(move |child| {
		Box::pin(async move {
			let mut group = aidash_application::TaskGroup::new();
			group.spawn(child, sample_runner(runner));
			group.spawn(child, sample_outages(outage_pool));
			group.spawn(child, async move {
				loop {
					sample_pools(&pools);
					if tokio::time::timeout(POOL_SAMPLE, stopping.recv())
						.await
						.is_ok()
					{
						return;
					}
				}
			});
			let _ = group.join_first().await;
		})
	})
	.await;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use metrics_exporter_prometheus::PrometheusBuilder;

	#[test]
	fn orphan_counter_survives_duplicate_samples_and_runner_restart() {
		let recorder = PrometheusBuilder::new().build_recorder();
		let mut previous = 0;
		metrics::with_local_recorder(&recorder, || {
			for total in [None, Some(3), Some(3), Some(5), Some(1)] {
				let mut sample = serde_json::json!({
					"unavailable": {}, "oldest_seconds": {}, "crashes_last_hour": {},
					"max_crashes_last_hour": 0, "sampled": 0, "over_memory": 0
				});
				if let Some(total) = total {
					sample["orphans_deleted"] = total.into();
				}
				let sample: CapacitySample = serde_json::from_value(sample).unwrap();
				sample.record_orphans(&mut previous);
			}
		});
		assert!(
			recorder
				.handle()
				.render()
				.lines()
				.any(|line| line == "aidash_task_pod_orphans_deleted_total 6")
		);
	}
}
