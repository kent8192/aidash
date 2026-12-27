use super::{ShutdownCoordinator, spawn_metrics};
use std::time::Duration;

#[path = "../apps/execution/tests/support/isolated.rs"]
mod isolated;

#[rstest::rstest]
#[case::no_exporter(false)]
#[case::existing_recorder(true)]
#[tokio::test]
async fn metrics_service_without_otlp_respects_recorder_ownership(#[case] embedded: bool) {
	// Both the recorder and the telemetry providers are process-wide.
	if !isolated::isolated_process(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "")]).await {
		return;
	}
	assert!(crate::telemetry::should_sample_metrics());
	if embedded {
		let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
		assert!(metrics::set_global_recorder(recorder).is_ok());
	}
	crate::telemetry::initialize();
	// The compatibility entry point and process bootstrap both initialize.
	crate::telemetry::initialize();

	let timeout = Duration::from_secs(5);
	let mut tasks = aidash_runtime::Supervisor::new(timeout);
	let coordinator = ShutdownCoordinator::new(timeout);
	let shutdown = coordinator.clone();
	let (started, observed) = tokio::sync::oneshot::channel();
	spawn_metrics(&mut tasks, || async move {
		started.send(()).unwrap();
		crate::apps::execution::services::metrics::run(None, None, shutdown, vec![]).await
	});

	// A skipped service drops its sender without polling the future.
	let running = tokio::time::timeout(timeout, observed)
		.await
		.unwrap()
		.is_ok();
	assert_eq!(running, embedded);
	tasks
		.run_with_shutdown(async {}, || coordinator.shutdown())
		.await
		.unwrap();
	crate::telemetry::shutdown();
}
