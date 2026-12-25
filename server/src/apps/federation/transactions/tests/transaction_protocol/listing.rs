use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
use std::sync::atomic::{AtomicUsize, Ordering};

#[rstest::rstest]
#[tokio::test]
async fn listing_checks_peers_concurrently_and_preserves_order_and_denials(
	#[future(awt)] pair: Pair,

	fault_signals: FaultSignals,
) {
	use aidash_server::authorization::{Authorization, peer::write};
	let (a, mut b, mut manifest, _, _) = pair;
	let app_a = a.application.clone();
	let app_b = b.application.clone();
	let (_, token, task_a) = common::bootstrap(&a.f, &app_a, "http://localhost:1").await;
	let (_, _, task_b) = common::bootstrap(&b.f, &app_b, "http://localhost:1").await;
	let auth = Authorization {
		pool: b.f.store.control_pool.clone(),
	};
	let credential = test_root(async |outside| auth.credentials(outside, "acme").await)
		.await
		.unwrap()
		.into_iter()
		.find(|c| c.subject == "alice")
		.unwrap();
	write(&b.f, "acme", b.mapping(&a, credential.id, true, 0))
		.await
		.unwrap();
	for (index, thread) in [
		aidash_server::database::test_root(async |outside| {
			a.f.store.task(outside, &TEST_FIXTURE, task_a).await
		})
		.await
		.unwrap()
		.thread_id,
		aidash_server::database::test_root(async |outside| {
			b.f.store.task(outside, &TEST_FIXTURE, task_b).await
		})
		.await
		.unwrap()
		.thread_id,
	]
	.into_iter()
	.enumerate()
	{
		manifest.participants[index].mutations =
			vec![aidash_server::transactions::Mutation::ThreadTitle {
				thread_id: thread,
				expected_revision: 0,
				title: "Title".into(),
			}];
	}
	let mut expected = Vec::new();
	for _ in 0..12 {
		manifest.id = Uuid::new_v4();
		seed_existing_scoped_transaction(&a, &manifest, &[&a, &b]).await;
		let (status, body) =
			common::request(&app_a, &token, "POST", "/api/transactions", json!(manifest)).await;
		assert_eq!(status, 202, "{body}");
		expected.push(json!(manifest.id));
	}
	expected.reverse();
	b.stop().await;
	let active = fault_signals.active;
	let peak = fault_signals.peak;
	let observed = peak.clone();
	// Delay actual peer authorization responses, without replacing its decision.
	let app = aidash_server::routes()
		.into_server()
		.with_di_context(b.application.context.clone())
		.with_middleware(ClosureMiddleware(
			move |request: reinhardt::Request, next: Arc<dyn reinhardt::Handler>| {
				let active = active.clone();
				let peak = observed.clone();
				async move {
					let check = request.uri.path() == "/federation/v0.1/transactions/access";
					if check {
						peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
						tokio::time::sleep(std::time::Duration::from_millis(100)).await;
					}
					let response = next.handle(request).await.unwrap();
					if check {
						active.fetch_sub(1, Ordering::SeqCst);
					}
					response
				}
			},
		));
	b.serve(Arc::new(app)).await;
	let (status, rows) =
		common::request(&app_a, &token, "GET", "/api/transactions", Value::Null).await;
	assert_eq!(status, 200, "{rows}");
	let actual: Vec<_> = rows
		.as_array()
		.unwrap()
		.iter()
		.map(|row| row["id"].clone())
		.collect();
	assert_eq!(actual, expected);
	let concurrency = peak.load(Ordering::SeqCst);
	test_root(async |outside| auth.revoke_credential(outside, "acme", credential.id).await)
		.await
		.unwrap();
	let (status, rows) =
		common::request(&app_a, &token, "GET", "/api/transactions", Value::Null).await;
	assert_eq!(status, 200, "{rows}");
	assert_eq!(
		rows,
		json!([]),
		"revoked remote authority must hide every row"
	);
	a.cleanup().await;
	b.cleanup().await;
	assert!(
		(2..=8).contains(&concurrency),
		"peer checks must be bounded and concurrent, observed {concurrency}"
	);
}

#[path = "admission.rs"]
mod admission;
