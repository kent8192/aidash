use super::*;
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
};
use tokio::sync::Notify;

#[derive(Default)]
struct FakeBackendState {
	started_specs: Vec<AppPodSpec>,
	ready_endpoints: HashMap<AppPodKey, String>,
	stopped_calls: Vec<(AppPodKey, Duration)>,
	fail_start: HashMap<AppPodKey, String>,
	fail_stop_once: HashMap<AppPodKey, String>,
}

struct StartGate {
	entered: Notify,
	release: Notify,
}

#[derive(Clone, Default)]
struct FakeBackend {
	state: Arc<Mutex<FakeBackendState>>,
	start_gate: Arc<Mutex<Option<(AppPodKey, Arc<StartGate>)>>>,
}

impl FakeBackend {
	fn set_ready(&self, key: &AppPodKey, endpoint: impl Into<String>) {
		self.state
			.lock()
			.unwrap()
			.ready_endpoints
			.insert(key.clone(), endpoint.into());
	}

	fn set_not_ready(&self, key: &AppPodKey) {
		self.state.lock().unwrap().ready_endpoints.remove(key);
	}

	fn set_fail_stop_once(&self, key: &AppPodKey, reason: impl Into<String>) {
		self.state
			.lock()
			.unwrap()
			.fail_stop_once
			.insert(key.clone(), reason.into());
	}

	fn set_start_gate(&self, key: AppPodKey, gate: Arc<StartGate>) {
		*self.start_gate.lock().unwrap() = Some((key, gate));
	}

	fn set_fail_start(&self, key: &AppPodKey, reason: impl Into<String>) {
		self.state
			.lock()
			.unwrap()
			.fail_start
			.insert(key.clone(), reason.into());
	}

	fn start_count(&self, key: &AppPodKey) -> usize {
		self.state
			.lock()
			.unwrap()
			.started_specs
			.iter()
			.filter(|spec| &spec.key == key)
			.count()
	}

	fn total_start_count(&self) -> usize {
		self.state.lock().unwrap().started_specs.len()
	}

	fn started_specs(&self) -> Vec<AppPodSpec> {
		self.state.lock().unwrap().started_specs.clone()
	}

	fn stopped_calls(&self) -> Vec<(AppPodKey, Duration)> {
		self.state.lock().unwrap().stopped_calls.clone()
	}
}

impl AppPodBackend for FakeBackend {
	async fn start_pod(&self, spec: &AppPodSpec) -> Result<()> {
		let gate = {
			let guard = self.start_gate.lock().unwrap();
			guard
				.as_ref()
				.filter(|(gated_key, _)| gated_key == &spec.key)
				.map(|(_, gate)| Arc::clone(gate))
		};
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
		}
		let mut state = self.state.lock().unwrap();
		state.started_specs.push(spec.clone());
		if let Some(reason) = state.fail_start.get(&spec.key) {
			return Err(Error::Unavailable(reason.clone()));
		}
		Ok(())
	}

	async fn probe_ready(&self, key: &AppPodKey) -> Result<Option<String>> {
		Ok(self.state.lock().unwrap().ready_endpoints.get(key).cloned())
	}

	async fn stop_pod(&self, key: &AppPodKey, timeout: Duration) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		state.stopped_calls.push((key.clone(), timeout));
		if let Some(reason) = state.fail_stop_once.remove(key) {
			return Err(Error::Unavailable(reason));
		}
		Ok(())
	}
}

fn manager(backend: FakeBackend) -> AppPodManager<FakeBackend> {
	AppPodManager::new(
		backend,
		AppPodRuntimeConfig::new("registry.example/aidash-app-pod:v1", "/packages"),
	)
}

fn assert_secure_spec(spec: &AppPodSpec) {
	assert_eq!(spec.runtime_class, "gvisor");
	assert!(spec.read_only_root_filesystem);
	assert!(spec.package_read_only);
	assert_eq!(spec.uid, 10_000);
	assert_eq!(spec.gid, 10_000);
	assert!(!spec.allow_privilege_escalation);
	assert_eq!(
		spec.egress.allowed_hosts,
		vec!["api.aidash.internal".to_owned()]
	);
	assert!(!spec.egress.allow_external_services);
}

#[tokio::test]
async fn tenant_isolation_never_shares_pods_across_tenants() {
	let backend = FakeBackend::default();
	let key_a = AppPodKey::new("tenant-a", "collection", "1.0.0");
	let key_b = AppPodKey::new("tenant-b", "collection", "1.0.0");
	backend.set_ready(&key_a, "http://pod-a:8080");
	backend.set_ready(&key_b, "http://pod-b:8080");
	let mgr = manager(backend.clone());
	let t0 = Instant::now();

	// Two requests for the same Tenant+app+version reuse one pod across Placements and viewers.
	let first = mgr.ensure_started(&key_a, false, t0).await.unwrap();
	let second = mgr
		.ensure_started(&key_a, false, t0 + Duration::from_secs(1))
		.await
		.unwrap();
	assert_eq!(first, second);
	assert_eq!(backend.start_count(&key_a), 1);

	// The same app and version in another Tenant gets its own isolated pod.
	mgr.ensure_started(&key_b, false, t0).await.unwrap();
	assert_eq!(backend.start_count(&key_b), 1);
	assert_eq!(backend.total_start_count(), 2);
	assert_eq!(
		mgr.serving_endpoint(&key_a).as_deref(),
		Some("http://pod-a:8080")
	);
	assert_eq!(
		mgr.serving_endpoint(&key_b).as_deref(),
		Some("http://pod-b:8080")
	);

	// Withdrawing Tenant A leaves Tenant B unaffected.
	mgr.withdraw_version("tenant-a", "collection", "1.0.0", t0)
		.await
		.unwrap();
	assert_eq!(mgr.serving_endpoint(&key_a), None);
	assert_eq!(
		mgr.serving_endpoint(&key_b).as_deref(),
		Some("http://pod-b:8080")
	);
	for spec in backend.started_specs() {
		assert_secure_spec(&spec);
	}
}

#[tokio::test]
async fn concurrent_starts_coalesce_to_one_backend_start() {
	let backend = FakeBackend::default();
	let key = AppPodKey::new("tenant-a", "reports", "2.0.0");
	let gate = Arc::new(StartGate {
		entered: Notify::new(),
		release: Notify::new(),
	});
	backend.set_start_gate(key.clone(), Arc::clone(&gate));
	backend.set_ready(&key, "http://reports:8080");
	let mgr = Arc::new(manager(backend.clone()));
	let t0 = Instant::now();

	let mgr_first = Arc::clone(&mgr);
	let key_first = key.clone();
	let first = tokio::spawn(async move { mgr_first.ensure_started(&key_first, false, t0).await });
	gate.entered.notified().await;

	let second = mgr
		.ensure_started(&key, false, t0 + Duration::from_secs(1))
		.await
		.unwrap();
	assert_eq!(second, AppPodState::Starting { started_at: t0 });

	gate.release.notify_one();
	let first_state = first.await.unwrap().unwrap();
	assert_eq!(
		first_state,
		AppPodState::Ready {
			endpoint: "http://reports:8080".to_owned(),
			started_at: t0,
			last_used_at: t0,
			always_on: false,
		}
	);
	assert_eq!(backend.start_count(&key), 1);

	// Pre-warming an already-ready pod does not bump last_used_at.
	let warmed = mgr
		.ensure_started(&key, false, t0 + Duration::from_secs(30))
		.await
		.unwrap();
	assert_eq!(warmed, first_state);
	assert_eq!(backend.start_count(&key), 1);
}

#[tokio::test]
async fn readiness_times_out_at_120_seconds() {
	let backend = FakeBackend::default();
	let key = AppPodKey::new("tenant-a", "slow", "1.0.0");
	let mgr = manager(backend.clone());
	let t0 = Instant::now();

	let initial = mgr.ensure_started(&key, false, t0).await.unwrap();
	assert_eq!(initial, AppPodState::Starting { started_at: t0 });

	let before_deadline = mgr.tick(t0 + Duration::from_secs(119)).await;
	assert!(before_deadline.readiness_timed_out.is_empty());
	assert_eq!(
		mgr.state(&key),
		Some(AppPodState::Starting { started_at: t0 })
	);
	assert!(backend.stopped_calls().is_empty());

	let at_deadline = mgr.tick(t0 + READINESS_TIMEOUT).await;
	assert_eq!(at_deadline.readiness_timed_out, vec![key.clone()]);
	assert_eq!(
		mgr.state(&key),
		Some(AppPodState::Failed {
			reason: "readiness timeout after 120s".to_owned(),
		})
	);
	assert_eq!(backend.stopped_calls(), vec![(key, Duration::ZERO)]);
}

#[tokio::test]
async fn version_switch_starts_new_before_draining_old_for_60_seconds() {
	let backend = FakeBackend::default();
	let v1 = AppPodKey::new("tenant-a", "collection", "1.0.0");
	let v2 = AppPodKey::new("tenant-a", "collection", "2.0.0");
	backend.set_ready(&v1, "http://v1:8080");
	let mgr = manager(backend.clone());
	let t0 = Instant::now();

	mgr.ensure_started(&v1, false, t0).await.unwrap();
	assert_eq!(mgr.serving_endpoint(&v1).as_deref(), Some("http://v1:8080"));

	// New version is not ready yet; old version must stay Ready.
	let t1 = t0 + Duration::from_secs(10);
	let outcome = mgr
		.switch_serving_version("tenant-a", "collection", "1.0.0", "2.0.0", false, t1)
		.await
		.unwrap();
	assert_eq!(
		outcome,
		SwitchOutcome::Pending {
			new_state: AppPodState::Starting { started_at: t1 },
		}
	);
	assert_eq!(mgr.serving_endpoint(&v1).as_deref(), Some("http://v1:8080"));
	assert!(backend.stopped_calls().is_empty());

	// Once v2 becomes ready on tick, v1 enters a 60s drain.
	let t2 = t1 + Duration::from_secs(5);
	backend.set_ready(&v2, "http://v2:8080");
	let ready_tick = mgr.tick(t2).await;
	assert_eq!(ready_tick.became_ready, vec![v2.clone()]);
	assert_eq!(
		ready_tick.switches_completed,
		vec![(v1.clone(), v2.clone())]
	);
	assert_eq!(
		mgr.state(&v1),
		Some(AppPodState::Draining {
			endpoint: "http://v1:8080".to_owned(),
			drain_deadline: t2 + DRAIN_TIMEOUT,
		})
	);
	assert_eq!(mgr.serving_endpoint(&v1), None);
	assert_eq!(mgr.serving_endpoint(&v2).as_deref(), Some("http://v2:8080"));

	// Still draining at 59s; reaped and stopped at 60s.
	let before_drain = mgr.tick(t2 + Duration::from_secs(59)).await;
	assert!(before_drain.drained_reaped.is_empty());
	assert!(backend.stopped_calls().is_empty());

	let after_drain = mgr.tick(t2 + DRAIN_TIMEOUT).await;
	assert_eq!(after_drain.drained_reaped, vec![v1.clone()]);
	assert_eq!(mgr.state(&v1), Some(AppPodState::Stopped));
	assert_eq!(backend.stopped_calls(), vec![(v1, Duration::ZERO)]);
}

#[tokio::test]
async fn version_switch_keeps_old_ready_when_new_times_out_and_handles_immediate_ready() {
	let backend = FakeBackend::default();
	let v1 = AppPodKey::new("tenant-a", "board", "1.0.0");
	let v_fail = AppPodKey::new("tenant-a", "board", "1.5.0");
	let v2 = AppPodKey::new("tenant-a", "board", "2.0.0");
	let v3 = AppPodKey::new("tenant-a", "board", "3.0.0");
	backend.set_ready(&v1, "http://v1:8080");
	backend.set_fail_start(&v_fail, "image pull failed");
	backend.set_ready(&v3, "http://v3:8080");
	let mgr = manager(backend.clone());
	let t0 = Instant::now();

	mgr.ensure_started(&v1, false, t0).await.unwrap();
	let start_err = mgr
		.switch_serving_version("tenant-a", "board", "1.0.0", "1.5.0", false, t0)
		.await
		.unwrap_err();
	assert!(matches!(start_err, Error::Unavailable(_)));
	assert!(matches!(
		mgr.state(&v_fail),
		Some(AppPodState::Failed { .. })
	));
	assert_eq!(mgr.serving_endpoint(&v1).as_deref(), Some("http://v1:8080"));

	let pending = mgr
		.switch_serving_version("tenant-a", "board", "1.0.0", "2.0.0", false, t0)
		.await
		.unwrap();
	assert!(matches!(pending, SwitchOutcome::Pending { .. }));

	let timeout_report = mgr.tick(t0 + READINESS_TIMEOUT).await;
	assert_eq!(timeout_report.readiness_timed_out, vec![v2.clone()]);
	assert!(matches!(mgr.state(&v2), Some(AppPodState::Failed { .. })));
	assert_eq!(mgr.serving_endpoint(&v1).as_deref(), Some("http://v1:8080"));

	// Switching to an already-ready target drains v1 immediately.
	let switched = mgr
		.switch_serving_version(
			"tenant-a",
			"board",
			"1.0.0",
			"3.0.0",
			false,
			t0 + READINESS_TIMEOUT,
		)
		.await
		.unwrap();
	assert_eq!(
		switched,
		SwitchOutcome::Switched {
			new_endpoint: "http://v3:8080".to_owned(),
			drained_old: true,
		}
	);
	assert!(matches!(mgr.state(&v1), Some(AppPodState::Draining { .. })));

	// Switching to the same version does not drain it.
	let noop = mgr
		.switch_serving_version(
			"tenant-a",
			"board",
			"3.0.0",
			"3.0.0",
			false,
			t0 + READINESS_TIMEOUT,
		)
		.await
		.unwrap();
	assert_eq!(
		noop,
		SwitchOutcome::Switched {
			new_endpoint: "http://v3:8080".to_owned(),
			drained_old: false,
		}
	);
}

#[tokio::test]
async fn withdraw_stops_within_60s_with_no_fallback_and_retries_failed_stop() {
	let backend = FakeBackend::default();
	let v1 = AppPodKey::new("tenant-a", "market-app", "1.0.0");
	let v2 = AppPodKey::new("tenant-a", "market-app", "2.0.0");
	backend.set_ready(&v1, "http://v1:8080");
	backend.set_ready(&v2, "http://v2:8080");
	let mgr = manager(backend.clone());
	let t0 = Instant::now();

	mgr.ensure_started(&v2, false, t0).await.unwrap();
	backend.set_fail_stop_once(&v2, "transient runner error");

	let err = mgr
		.withdraw_version("tenant-a", "market-app", "2.0.0", t0)
		.await
		.unwrap_err();
	assert!(matches!(err, Error::Unavailable(_)));
	assert!(mgr.is_withdrawn(&v2));
	assert_eq!(mgr.serving_endpoint(&v2), None);
	assert_eq!(mgr.state(&v2), Some(AppPodState::Stopped));
	// No automatic fallback starts v1.
	assert_eq!(backend.start_count(&v1), 0);
	assert_eq!(mgr.state(&v1), None);

	// Restarting or switching to a withdrawn version is refused.
	assert!(matches!(
		mgr.ensure_started(&v2, false, t0).await,
		Err(Error::Refused(_))
	));
	assert!(matches!(
		mgr.switch_serving_version("tenant-a", "market-app", "1.0.0", "2.0.0", false, t0)
			.await,
		Err(Error::Refused(_))
	));

	// Next tick retries stop with the remaining portion of the 60s withdrawal window.
	let retry_report = mgr.tick(t0 + Duration::from_secs(15)).await;
	assert!(retry_report.stop_errors.is_empty());
	assert_eq!(
		backend.stopped_calls(),
		vec![
			(v2.clone(), WITHDRAW_STOP_TIMEOUT),
			(v2, Duration::from_secs(45)),
		]
	);
}

#[tokio::test]
async fn concurrent_withdraw_during_start_does_not_resurrect_pod() {
	let backend = FakeBackend::default();
	let key = AppPodKey::new("tenant-a", "race", "1.0.0");
	let gate = Arc::new(StartGate {
		entered: Notify::new(),
		release: Notify::new(),
	});
	backend.set_start_gate(key.clone(), Arc::clone(&gate));
	backend.set_ready(&key, "http://race:8080");
	let mgr = Arc::new(manager(backend.clone()));
	let t0 = Instant::now();

	let mgr_start = Arc::clone(&mgr);
	let key_start = key.clone();
	let start_task =
		tokio::spawn(async move { mgr_start.ensure_started(&key_start, false, t0).await });
	gate.entered.notified().await;

	mgr.withdraw_version("tenant-a", "race", "1.0.0", t0)
		.await
		.unwrap();
	gate.release.notify_one();

	let start_result = start_task.await.unwrap();
	assert!(matches!(start_result, Err(Error::Refused(_))));
	assert!(mgr.is_withdrawn(&key));
	assert_eq!(mgr.serving_endpoint(&key), None);
	assert_eq!(mgr.state(&key), Some(AppPodState::Stopped));
}

#[tokio::test]
async fn lru_eviction_skips_starting_and_draining_and_evicts_always_on_last() {
	let backend = FakeBackend::default();
	let starting = AppPodKey::new("tenant-a", "starting", "1.0.0");
	let draining_old = AppPodKey::new("tenant-a", "draining", "1.0.0");
	let draining_new = AppPodKey::new("tenant-a", "draining", "2.0.0");
	let always_on_old = AppPodKey::new("tenant-a", "pinned", "1.0.0");
	let normal_a = AppPodKey::new("tenant-a", "normal-a", "1.0.0");
	let normal_b = AppPodKey::new("tenant-a", "normal-b", "1.0.0");

	backend.set_not_ready(&starting);
	backend.set_ready(&draining_old, "http://drain-old:8080");
	backend.set_ready(&draining_new, "http://drain-new:8080");
	backend.set_ready(&always_on_old, "http://pinned:8080");
	backend.set_ready(&normal_a, "http://normal-a:8080");
	backend.set_ready(&normal_b, "http://normal-b:8080");

	let mgr = manager(backend);
	let t0 = Instant::now();
	let unit = 100 * 1024 * 1024;

	mgr.ensure_started(&starting, false, t0).await.unwrap();
	mgr.ensure_started(&draining_old, false, t0).await.unwrap();
	mgr.switch_serving_version("tenant-a", "draining", "1.0.0", "2.0.0", false, t0)
		.await
		.unwrap();
	mgr.ensure_started(&always_on_old, true, t0 + Duration::from_secs(1))
		.await
		.unwrap();
	mgr.ensure_started(&normal_a, false, t0 + Duration::from_secs(10))
		.await
		.unwrap();
	mgr.ensure_started(&normal_b, false, t0 + Duration::from_secs(20))
		.await
		.unwrap();

	for key in [
		&starting,
		&draining_new,
		&always_on_old,
		&normal_a,
		&normal_b,
	] {
		mgr.set_memory_bytes(key, unit);
	}
	assert!(mgr.record_request(&draining_new, t0 + Duration::from_secs(30)));
	assert!(!mgr.record_request(&starting, t0 + Duration::from_secs(30)));
	assert!(!mgr.record_request(&draining_old, t0 + Duration::from_secs(30)));

	// Even when always_on_old is the oldest Ready pod, normal pods are evicted first.
	assert_eq!(
		mgr.evict_for_room(0, t0 + Duration::from_secs(40)),
		Vec::<AppPodKey>::new()
	);
	assert_eq!(
		mgr.evict_for_room(unit, t0 + Duration::from_secs(40)),
		vec![normal_a.clone()]
	);
	assert_eq!(
		mgr.evict_for_room(unit + 1, t0 + Duration::from_secs(40)),
		vec![normal_a.clone(), normal_b.clone()]
	);
	// After non-always_on pods are exhausted, draining_new is next, always_on_old is last.
	assert_eq!(
		mgr.evict_for_room(u64::MAX, t0 + Duration::from_secs(40)),
		vec![
			normal_a.clone(),
			normal_b.clone(),
			draining_new.clone(),
			always_on_old.clone(),
		]
	);

	// Updating normal_a with a newer request flips the LRU order.
	assert!(mgr.record_request(&normal_a, t0 + Duration::from_secs(50)));
	// Passing an earlier timestamp never regresses last_used_at.
	assert!(mgr.record_request(&normal_a, t0 + Duration::from_secs(5)));
	assert_eq!(
		mgr.evict_for_room(unit, t0 + Duration::from_secs(60)),
		vec![normal_b.clone()]
	);

	// evict() refuses non-Ready pods and stops Ready pods.
	assert!(!mgr.evict(&starting, Duration::ZERO, t0).await.unwrap());
	assert!(!mgr.evict(&draining_old, Duration::ZERO, t0).await.unwrap());
	assert!(mgr.evict(&normal_b, Duration::ZERO, t0).await.unwrap());
	assert_eq!(mgr.state(&normal_b), Some(AppPodState::Stopped));
}

#[tokio::test]
async fn no_idle_timeout_and_no_fixed_pod_count_cap() {
	let backend = FakeBackend::default();
	let mgr = manager(backend.clone());
	let t0 = Instant::now();
	let mut keys = Vec::new();

	// Exceed the rejected #1658 caps (20 pods, 5 always-on apps per Tenant).
	for idx in 0..33 {
		let always_on = idx < 8;
		let key = AppPodKey::new("tenant-a", format!("app-{idx}"), "1.0.0");
		backend.set_ready(&key, format!("http://app-{idx}:8080"));
		let state = mgr.ensure_started(&key, always_on, t0).await.unwrap();
		assert!(matches!(state, AppPodState::Ready { .. }));
		keys.push(key);
	}
	assert_eq!(mgr.pod_count(), 33);

	let thirty_days_later = t0 + Duration::from_secs(30 * 24 * 60 * 60);
	let report = mgr.tick(thirty_days_later).await;
	assert!(report.drained_reaped.is_empty());
	assert!(report.readiness_timed_out.is_empty());
	assert!(backend.stopped_calls().is_empty());
	for key in keys {
		assert!(matches!(mgr.state(&key), Some(AppPodState::Ready { .. })));
	}
}

#[test]
fn pod_spec_enforces_gvisor_readonly_nonroot_and_api_only_egress() {
	let key = AppPodKey::new("tenant-a", "collection", "1.0.0");
	let spec = app_pod_spec(
		key.clone(),
		"registry.example/app-pod:1",
		"/packages/tenant-a/collection/1.0.0",
		"api.aidash.internal",
	)
	.unwrap();
	assert_eq!(spec.key, key);
	assert_secure_spec(&spec);

	for bad_host in [
		"",
		"example.com",
		"169.254.169.254",
		"api.aidash.internal:443",
		"api.aidash.internal.evil.test",
	] {
		assert!(
			matches!(
				app_pod_spec(
					key.clone(),
					"registry.example/app-pod:1",
					"/packages/tenant-a/collection/1.0.0",
					bad_host,
				),
				Err(Error::Invalid(_))
			),
			"expected {bad_host:?} to be rejected"
		);
	}

	assert!(matches!(
		app_pod_spec(key.clone(), "  ", "/packages/a", "api.aidash.internal"),
		Err(Error::Invalid(_))
	));
	assert!(matches!(
		app_pod_spec(key, "registry/img:1", "", "api.aidash.internal"),
		Err(Error::Invalid(_))
	));

	for bad_key in [
		AppPodKey::new("", "app", "1.0.0"),
		AppPodKey::new("tenant", "../app", "1.0.0"),
		AppPodKey::new("tenant", "app", ".."),
		AppPodKey::new("tenant\\evil", "app", "1.0.0"),
	] {
		assert!(matches!(
			app_pod_spec(
				bad_key,
				"registry/img:1",
				"/packages/a",
				"api.aidash.internal"
			),
			Err(Error::Invalid(_))
		));
	}
}
