//! Pod-time allocation receipts (ADR 0085): the capability worker delivers a
//! Runner's allocation receipt only when the whole receipt checks out against
//! the Runner's journal identity, and acknowledges exactly what it delivered.
use super::*;
use sha2::Digest as _;

fn canonical(value: Value) -> Value {
	match value {
		Value::Object(values) => Value::Object(
			values
				.into_iter()
				.collect::<std::collections::BTreeMap<_, _>>()
				.into_iter()
				.map(|(key, value)| (key, canonical(value)))
				.collect(),
		),
		Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
		value => value,
	}
}

/// A receipt for one Pod allocation, with the digest the Runner signs.
fn receipt(instance: Uuid) -> Value {
	let pod = Uuid::new_v4();
	let mut receipt = json!({
		"protocol":"aidash-allocation/1","allocation_id":pod,"runner_instance":instance,
		"tenant":"acme","area_id":Uuid::new_v4(),"epoch":1,"operation_id":Uuid::new_v4(),
		"started_at":"2026-11-29T10:00:00Z","ended_at":"2026-11-29T10:05:00Z",
		"evidence":{"pod_uid":pod,"start_time":"2026-11-29T10:00:00Z",
			"containers":[{"name":"main","finished_at":"2026-11-29T10:05:00Z"}]},
	});
	let digest = format!(
		"{:x}",
		sha2::Sha256::digest(serde_json::to_vec(&canonical(receipt.clone())).unwrap())
	);
	receipt["digest"] = json!(digest);
	receipt
}

#[derive(Debug, Clone, Copy)]
enum Receipt {
	Valid,
	Tampered,
	OtherJournal,
	RestartedRunner,
}

#[rstest::rstest]
#[case::a_valid_receipt_is_acknowledged(Receipt::Valid)]
#[case::a_tampered_receipt_is_not(Receipt::Tampered)]
#[case::a_receipt_from_another_journal_is_not(Receipt::OtherJournal)]
#[case::a_replaced_runner_instance_is_accepted_under_adr_0278(Receipt::RestartedRunner)]
#[tokio::test]
async fn a_pod_time_receipt_is_acknowledged_only_when_it_checks_out(
	#[case] kind: Receipt,
	#[future] pod: Pod,
) {
	let p = pod.await;
	let instance = Uuid::new_v4();
	let mut allocation = receipt(instance);
	{
		let mut runner = p.runner.lock();
		runner.instance = Some(instance);
		match kind {
			Receipt::Valid => {}
			Receipt::Tampered => allocation["ended_at"] = json!("2026-11-29T11:00:00Z"),
			Receipt::OtherJournal => runner.page_instance = Some(Uuid::new_v4()),
			Receipt::RestartedRunner => {}
		}
		runner.allocations.push(allocation.clone());
	}
	if matches!(kind, Receipt::RestartedRunner) {
		// The Deployment pinned the journal of the Runner before its restart.
		sqlx::query(
			"INSERT INTO runner_allocation_journals (deployment, runner_instance, pinned_at) VALUES ($1, $2, now())",
		)
		.bind(p.f.store.deployment.as_str())
		.bind(Uuid::new_v4())
		.execute(p.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}

	let _worker = CapabilityWorker::start(&p);
	let read_pages = || {
		p.runner
			.worker
			.all_calls()
			.into_iter()
			.filter(|call| call.url.starts_with("/v1/allocations/receipts"))
			.count()
	};
	let ack_count = || {
		p.runner
			.worker
			.all_calls()
			.into_iter()
			.filter(|call| call.url.ends_with("/ack"))
			.count()
	};
	let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
	while read_pages() < 1 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"the worker reads receipts"
		);
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	if matches!(kind, Receipt::Valid | Receipt::RestartedRunner) {
		while ack_count() < 1 {
			assert!(
				tokio::time::Instant::now() < deadline,
				"the worker acknowledges a valid receipt"
			);
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	} else {
		// A page the worker refused is retried on a backoff, so wait for the
		// rejected sweep to show that no acknowledgement follows.
		tokio::time::sleep(Duration::from_millis(500)).await;
	}

	let acks: Vec<_> = p
		.runner
		.worker
		.all_calls()
		.into_iter()
		.filter(|call| call.url.ends_with("/ack"))
		.collect();
	let confirmed: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM runner_allocation_journals WHERE runner_instance = $1",
	)
	.bind(instance)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap_or(-1);
	match kind {
		Receipt::Valid | Receipt::RestartedRunner => {
			assert_eq!(acks.len(), 1, "{acks:?}");
			assert_eq!(
				acks[0].url,
				format!(
					"/v1/allocations/{}/ack",
					allocation["allocation_id"].as_str().unwrap()
				)
			);
			let body: Value = acks[0].body_json().unwrap();
			assert_eq!(
				body,
				json!({"instance":instance,"digest":allocation["digest"]})
			);
			assert!(p.runner.lock().allocations.is_empty());
			assert_eq!(confirmed, 1, "the active Runner instance is recorded");
		}
		Receipt::Tampered => {
			assert!(acks.is_empty(), "{acks:?}");
			assert_eq!(p.runner.lock().allocations.len(), 1);
		}
		Receipt::OtherJournal => {
			assert!(acks.is_empty(), "{acks:?}");
			assert_eq!(confirmed, 0, "a mismatched page instance is never recorded");
			assert_eq!(p.runner.lock().allocations.len(), 1);
		}
	}
	p.close().await;
}
