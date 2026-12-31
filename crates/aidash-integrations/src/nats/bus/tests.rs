use super::*;
use aidash_domain::ids::{ExecutionGeneration, GoalRevision};
use serde_json::json;
use tokio::time::{Instant, advance};

mod loopback;
use loopback::Broker;

fn scope() -> SignalScope {
	SignalScope::new("aidash://eu", "作業", "west").unwrap()
}

fn news(priority: NoticePriority) -> RunNewsSignal {
	RunNewsSignal {
		workspace_id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
		run_id: Uuid::from_u128(3),
		notice_id: Uuid::from_u128(4),
		goal_revision: GoalRevision::FIRST,
		priority,
	}
}

fn work() -> WorkReadySignal {
	WorkReadySignal {
		tenant_id: Uuid::from_u128(5),
		workspace_id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
	}
}

fn enforcement() -> EnforcementSignal {
	EnforcementSignal {
		workspace_id: Uuid::from_u128(1),
		task_id: Uuid::from_u128(2),
		run_id: Uuid::from_u128(3),
		execution_generation: ExecutionGeneration::try_from(2).unwrap(),
		cause: EnforcementCause::AccessLost,
	}
}

#[test]
fn routes_match_the_broker_utf8_vector_and_reject_foreign_or_malformed_hints() {
	let scope = scope();
	let prefix =
		"aidash.wake.v1.6bf46a5858d1fcfef483be4eda15a4ef9baed0e8e4a1c1833f5e7423cd40b111.west";
	let urgent = news(NoticePriority::Urgent);
	let workspace = urgent.workspace_id;
	let task = urgent.task_id;
	let run = urgent.run_id;
	for (event, route, fields) in [
		(
			WakeEvent::RunNews(urgent),
			format!("run.{run}"),
			json!({
				"workspace_id": workspace, "task_id": task, "run_id": run,
				"notice_id": urgent.notice_id, "priority": "urgent", "goal_revision": 1,
			}),
		),
		(
			WakeEvent::WorkReady(work()),
			"work".into(),
			json!({
				"tenant_id": work().tenant_id, "workspace_id": workspace, "task_id": task,
			}),
		),
		(
			WakeEvent::DemandChanged(DemandChangedSignal {
				workspace_id: workspace,
			}),
			"demand".into(),
			json!({"workspace_id": workspace}),
		),
		(
			WakeEvent::Enforcement(enforcement()),
			"enforce".into(),
			json!({
				"workspace_id": workspace, "task_id": task, "run_id": run,
				"execution_generation": 2, "cause": "access_lost",
			}),
		),
	] {
		let (subject, wire) = scope.encode(event).unwrap();
		assert_eq!(subject, format!("{prefix}.{route}"));
		assert_eq!(
			serde_json::from_slice::<serde_json::Value>(&wire).unwrap(),
			fields
		);
		assert_eq!(scope.decode(&subject, &wire), Some(event));
		for foreign in [
			SignalScope::new("aidash://eu2", "作業", "west"),
			SignalScope::new("aidash://eu", "作", "west"),
			SignalScope::new("aidash://eu", "作業", "east"),
		] {
			assert_eq!(foreign.unwrap().decode(&subject, &wire), None);
		}
		let mut extra = fields;
		extra["prompt"] = json!("private");
		assert_eq!(
			scope.decode(&subject, &serde_json::to_vec(&extra).unwrap()),
			None
		);
		let mut padded = wire.to_vec();
		padded.resize(MAX_SIGNAL_BYTES + 1, b' ');
		assert_eq!(scope.decode(&subject, &padded), None);
		assert_eq!(scope.decode(&subject, b"{}"), None);
	}
	let payload = serde_json::to_vec(&urgent).unwrap();
	let list = serde_json::to_vec(&[workspace]).unwrap();
	assert_eq!(scope.decode(&scope.demand_changed(), &list), None);
	assert_eq!(scope.decode(&scope.run_news(Uuid::nil()), &payload), None);
	assert!(SignalScope::new("aidash://eu", "default", "west.*").is_err());
	assert!(SignalScope::new("aidash://eu.>", "default", "west").is_err());
}

#[tokio::test(start_paused = true)]
async fn fixed_task_windows_coalesce_per_run_and_never_delay_immediate_routes() {
	let (bus, _rx, driver) =
		SignalBus::new("tls://localhost", scope(), SignalRole::Worker).unwrap();
	let (publisher, mut outbound) = Outbound::channel(driver.window);
	driver.publisher.send_replace(Some(publisher));
	let first = news(NoticePriority::Normal);
	let start = Instant::now();
	bus.publish_run_news(first);
	assert!(futures_util::poll!(Box::pin(outbound.next())).is_pending());
	advance(Duration::from_millis(20)).await;
	let latest = RunNewsSignal {
		notice_id: Uuid::from_u128(6),
		goal_revision: first.goal_revision.next().unwrap(),
		..first
	};
	let peer = RunNewsSignal {
		run_id: Uuid::from_u128(7),
		..first
	};
	let other_task = RunNewsSignal {
		task_id: Uuid::from_u128(8),
		..first
	};
	for hint in [latest, peer, other_task] {
		bus.publish_run_news(hint);
	}
	assert!(futures_util::poll!(Box::pin(outbound.next())).is_pending());

	let demand = DemandChangedSignal {
		workspace_id: first.workspace_id,
	};
	let high = news(NoticePriority::High);
	let urgent = news(NoticePriority::Urgent);
	bus.publish_run_news(high);
	bus.publish_run_news(urgent);
	bus.publish_demand_changed(demand);
	bus.publish_enforcement(enforcement());
	bus.publish_work_ready(work());
	for expected in [
		WakeEvent::RunNews(high),
		WakeEvent::RunNews(urgent),
		WakeEvent::DemandChanged(demand),
		WakeEvent::Enforcement(enforcement()),
		WakeEvent::WorkReady(work()),
	] {
		assert_eq!(outbound.next().await.event, expected);
		assert_eq!(start.elapsed(), Duration::from_millis(20));
	}

	let batch = [outbound.next().await.event, outbound.next().await.event];
	assert_eq!(start.elapsed(), Duration::from_millis(50));
	for hint in [latest, peer] {
		assert!(batch.contains(&WakeEvent::RunNews(hint)));
	}
	assert_eq!(outbound.next().await.event, WakeEvent::RunNews(other_task));
	assert_eq!(start.elapsed(), Duration::from_millis(70));
	assert!(futures_util::poll!(Box::pin(outbound.next())).is_pending());
}

#[tokio::test]
async fn full_worker_leaves_before_relay_keeps_active_listeners_and_rechecks_on_rejoin() {
	timeout(Duration::from_secs(10), async {
		let broker = Broker::new("worker.west").await;
		let scope = scope();
		let (bus, mut events, driver) =
			SignalBus::new(&broker.url, scope.clone(), SignalRole::Worker).unwrap();
		let urgent = news(NoticePriority::Urgent);
		bus.set_active_runs([urgent.run_id]);
		let task = tokio::spawn(driver.run());
		let mut peer = broker.accept().await;
		let enforce = peer.subscription(&scope.enforcement()).await;
		let run = peer.subscription(&scope.run_news(urgent.run_id)).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));

		bus.set_free_slots(2);
		let queue = format!("{} workers", scope.work_ready());
		let work_sid = peer.subscription(&queue).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		bus.set_free_slots(1);
		peer.deliver(&scope.work_ready(), &work_sid, &work()).await;
		assert_eq!(events.recv().await, Some(WakeEvent::WorkReady(work())));
		bus.set_free_slots(0);
		bus.relay_remaining_work(work());
		assert_eq!(peer.command().await, format!("UNSUB {work_sid}"));
		let payload = serde_json::to_string(&work()).unwrap();
		assert_eq!(
			peer.command().await,
			format!("PUB {} {}", scope.work_ready(), payload.len())
		);
		assert_eq!(peer.command().await, payload);

		peer.deliver(
			&scope.run_news(urgent.run_id),
			&run,
			&json!({"prompt":"invalid"}),
		)
		.await;
		peer.deliver(&scope.run_news(urgent.run_id), &run, &urgent)
			.await;
		assert_eq!(events.recv().await, Some(WakeEvent::RunNews(urgent)));
		peer.deliver(&scope.enforcement(), &enforce, &enforcement())
			.await;
		assert_eq!(
			events.recv().await,
			Some(WakeEvent::Enforcement(enforcement()))
		);
		bus.set_free_slots(1);
		let work_sid = peer.subscription(&queue).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		// The Slot returns before the driver can poll the relay request.
		bus.set_free_slots(0);
		bus.relay_remaining_work(work());
		bus.set_free_slots(1);
		assert_eq!(peer.command().await, format!("UNSUB {work_sid}"));
		assert_eq!(
			peer.command().await,
			format!("PUB {} {}", scope.work_ready(), payload.len())
		);
		assert_eq!(peer.command().await, payload);
		peer.subscription(&queue).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		bus.set_active_runs([]);
		assert_eq!(peer.command().await, format!("UNSUB {run}"));
		drop(bus);
		task.await.unwrap();
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn outage_drops_hints_then_reauthenticates_and_restores_subscriptions() {
	timeout(Duration::from_secs(12), async {
		let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
		let metrics = recorder.handle();
		let _guard = metrics::set_default_local_recorder(&recorder);
		let broker = Broker::new("worker.west").await;
		let scope = scope();
		let (bus, mut events, driver) =
			SignalBus::new(&broker.url, scope.clone(), SignalRole::Worker).unwrap();
		bus.set_free_slots(1);
		let task = tokio::spawn(driver.run());
		let mut peer = broker.accept().await;
		peer.subscription(&scope.enforcement()).await;
		peer.subscription(&format!("{} workers", scope.work_ready()))
			.await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));

		drop(peer);
		broker.refuse_retry().await;
		while !metrics.render().contains("aidash_nats_disconnects_total 1") {
			sleep(Duration::from_millis(5)).await;
		}
		bus.set_free_slots(0);
		let high = news(NoticePriority::High);
		bus.set_active_runs([high.run_id]);
		bus.publish_work_ready(work());
		bus.publish_run_news(high);
		assert!(
			metrics
				.render()
				.contains("aidash_nats_publish_failures_total 2")
		);

		let mut peer = broker.accept().await;
		peer.subscription(&scope.enforcement()).await;
		peer.subscription(&scope.run_news(high.run_id)).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		assert!(metrics.render().contains("aidash_nats_reconnects_total 1"));
		bus.publish_enforcement(enforcement());
		let payload = serde_json::to_string(&enforcement()).unwrap();
		assert_eq!(
			peer.command().await,
			format!("PUB {} {}", scope.enforcement(), payload.len())
		);
		assert_eq!(peer.command().await, payload);
		assert!(
			metrics
				.render()
				.contains("aidash_nats_signals_published_total 1")
		);
		drop(bus);
		task.await.unwrap();
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn always_on_roles_receive_their_own_broadcasts_without_worker_capacity() {
	timeout(Duration::from_secs(10), async {
		let scope = scope();
		let demand = DemandChangedSignal {
			workspace_id: work().workspace_id,
		};
		for (role, name, subject, expected) in [
			(
				SignalRole::Server,
				"server",
				scope.demand_changed(),
				WakeEvent::DemandChanged(demand),
			),
			(
				SignalRole::Egress,
				"egress-gateway.west",
				scope.enforcement(),
				WakeEvent::Enforcement(enforcement()),
			),
		] {
			let broker = Broker::new(name).await;
			let (bus, mut events, driver) =
				SignalBus::new(&broker.url, scope.clone(), role).unwrap();
			let task = tokio::spawn(driver.run());
			let mut peer = broker.accept().await;
			let sid = peer.subscription(&subject).await;
			assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
			if role == SignalRole::Server {
				peer.deliver(&subject, &sid, &demand).await;
			} else {
				peer.deliver(&subject, &sid, &enforcement()).await;
			}
			assert_eq!(events.recv().await, Some(expected));
			drop(bus);
			task.await.unwrap();
		}
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn rotation_opens_a_verified_connection_and_refreshes_demand_without_an_outage() {
	let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
	let metrics = recorder.handle();
	let _guard = metrics::set_default_local_recorder(&recorder);
	let broker = Broker::new("server").await;
	let (bus, mut events, driver) =
		SignalBus::new(&broker.url, scope(), SignalRole::Server).unwrap();
	let task = tokio::spawn(driver.run());
	let _first = timeout(Duration::from_secs(5), async {
		let mut peer = broker.accept().await;
		peer.subscription(&scope().demand_changed()).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		peer
	})
	.await
	.unwrap();

	// Jump to the maximum lifetime while the original TLS peer is still alive.
	tokio::time::pause();
	advance(Duration::from_secs(55 * 60)).await;
	tokio::time::resume();
	timeout(Duration::from_secs(5), async {
		let mut second = broker.accept().await;
		second.subscription(&scope().demand_changed()).await;
		assert_eq!(events.recv().await, Some(WakeEvent::RecheckPostgres));
		assert!(metrics.render().contains("aidash_nats_reconnects_total 1"));
		assert!(!metrics.render().contains("aidash_nats_disconnects_total"));
		drop(bus);
		task.await.unwrap();
	})
	.await
	.unwrap();
}
