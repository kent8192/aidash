//! #1846, #1849 E2E: the Pilot Gate of a queue with more than ten items, driven
//! by the real worker, evaluation loop and HTTP API (ADR 0253 Section 4).
use super::*;
use std::{
	collections::BTreeSet,
	sync::atomic::{AtomicBool, Ordering},
};

/// The results a recipient was told of, in the order of their notices.
fn delivery_refs(body: &Value) -> Vec<Uuid> {
	let text = body["messages"].to_string();
	let mut found = Vec::new();
	for tail in text.split("delivery_ref: ").skip(1) {
		if let Some(id) = tail.get(..36).and_then(|id| Uuid::parse_str(id).ok())
			&& !found.contains(&id)
		{
			found.push(id);
		}
	}
	found
}

/// Answer the boundary, the recipient of every result: once `accepts` is set, it
/// reads and accepts each result it was told of. Everything else is `serve`d.
fn accepting(
	plan: Shared,
	accepts: Arc<AtomicBool>,
) -> impl FnMut(&Value) -> Option<Value> + Send + 'static {
	let mut rest = serve(plan);
	let mut read = BTreeSet::new();
	let mut accepted = BTreeSet::new();
	move |body| {
		let decides = body["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "queue_delivery_decide")
		});
		if !decides || !accepts.load(Ordering::SeqCst) {
			return rest(body);
		}
		if let Some(reply) =
			required_read(body).or_else(|| catch_up_reply(body, "Waiting for the items."))
		{
			return Some(reply);
		}
		for id in delivery_refs(body) {
			if read.insert(id) {
				return Some(call("queue_delivery_read", json!({"delivery_ref": id})));
			}
			if accepted.insert(id) {
				return Some(call(
					"queue_delivery_decide",
					json!({
						"delivery_ref": id,
						"expected_version": 0,
						"decision": "accept",
						"explanation": "The text is the result I need."
					}),
				));
			}
		}
		rest(body)
	}
}

async fn evaluations(s: &Scenario, times: usize) {
	for _ in 0..times {
		evaluate(s).await;
	}
}

async fn events(s: &Scenario, kind: &str) -> i64 {
	count(
		s,
		&format!(
			"SELECT count(*) FROM events WHERE thread_id = '{}' AND kind = '{kind}'",
			s.thread
		),
	)
	.await
}

async fn told_conductor(s: &Scenario, about: &str) -> usize {
	aidash_server::database::test_root(async |outside| {
		s.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, s.run)
			.await
	})
	.await
	.unwrap()
	.iter()
	.filter(|input| input.content.contains(about))
	.count()
}

/// Eleven items, one at a time. The first is the sample. Its success starts
/// nothing: the other ten wait until the recipient accepted what it received.
#[rstest::rstest]
#[tokio::test]
async fn ten_items_wait_until_the_recipient_accepts_the_first_result(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (s, plan) =
		open_gated_queue(&fixture, queue_document(11), Some(1), Plan::default(), None).await;
	let accepts = Arc::new(AtomicBool::new(false));
	s.respond_with(accepting(plan.clone(), accepts.clone()));
	let q = queue(&s).await;
	assert_eq!(items_in(&q, "running"), ["i01"], "{q}");
	assert_eq!(q["pilot"]["status"], "sampling", "{q}");

	settled(&s, 1).await;
	evaluations(&s, 3).await;
	let q = queue(&s).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (0, 10), "{q}");
	assert_eq!(q["pilot"]["status"], "unverifiable", "{q}");
	let worked = plan.lock().unwrap().work_calls.clone();
	assert_eq!(
		worked.keys().collect::<Vec<_>>(),
		["i01"],
		"no bulk item reached the provider"
	);

	accepts.store(true, Ordering::SeqCst);
	let q = tick_until_queue(&s, "every item completed", |q| {
		assert!(n(q, "running") <= 1, "one item at a time: {q}");
		n(q, "completed") == 11
	})
	.await;
	assert_eq!(q["pilot"]["status"], "verified", "{q}");
	assert_eq!(events(&s, "work_queue.pilot_verified").await, 1);
}

/// Three samples end without a result, so nothing starts and the Conductor hears
/// how to go on. A person's waiver on the HTTP API starts the waiting items.
#[rstest::rstest]
#[tokio::test]
async fn three_failed_samples_need_a_decision_and_a_persons_waiver_starts_the_rest(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in ["i01", "i02", "i03"] {
		plan.judge
			.insert(id.into(), VecDeque::from([say(IMPOSSIBLE)]));
	}
	let (s, _) = open_gated_queue(&fixture, queue_document(11), Some(1), plan, None).await;
	let q = tick_until_queue(&s, "an open Intervention", |q| {
		assert!(n(q, "running") <= 1, "{q}");
		q["pilot"]["status"] == "intervention"
	})
	.await;
	assert_eq!(items_in(&q, "failed"), ["i01", "i02", "i03"], "{q}");
	evaluations(&s, 3).await;
	let q = queue(&s).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (0, 8), "{q}");
	assert_eq!(told_conductor(&s, "needs a decision").await, 1);

	let decide = async |epoch: u64| {
		common::request(
			&s.app,
			&s.token,
			"POST",
			&format!("/api/threads/{}/queues/{QUEUE}/pilot", s.thread),
			json!({"epoch": epoch, "decision": "waive", "reason": "I read the failed pages."}),
		)
		.await
	};
	let epoch = q["pilot"]["epoch"].as_u64().unwrap();
	let (status, refused) = decide(epoch + 1).await;
	assert_eq!(status, 409, "{refused}");
	let (status, waived) = decide(epoch).await;
	assert_eq!(status, 200, "{waived}");
	evaluate(&s).await;
	let q = settled(&s, 8).await;
	assert_eq!(q["pilot"]["status"], "waived", "{q}");
	assert_eq!(n(&q, "failed"), 3, "{q}");
}
