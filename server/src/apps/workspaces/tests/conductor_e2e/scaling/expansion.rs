//! #1673. Hold two real model replies through a heartbeat, then race both
//! Participant Passes with the evaluation that doubles the window to 16.
use super::*;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::atomic::{AtomicBool, Ordering},
	time::Duration,
};
use tokio::{
	sync::{Semaphore, mpsc},
	task::JoinSet,
};

#[derive(Default)]
struct LeaseObservations {
	active: BTreeMap<Uuid, (Uuid, chrono::DateTime<Utc>)>,
	renewed: BTreeSet<Uuid>,
	absent: BTreeSet<Uuid>,
	expired: BTreeSet<Uuid>,
}

impl LeaseObservations {
	fn observe(
		&mut self,
		runs: &BTreeMap<String, Run>,
		leases: &BTreeMap<Uuid, (Option<Uuid>, Option<chrono::DateTime<Utc>>)>,
	) {
		let now = Utc::now();
		for run in runs.values() {
			assert_eq!(run.recovery.lease_recoveries, 0, "recovery for {}", run.id);
			match leases[&run.id] {
				(None, None) => {
					self.absent.insert(run.id);
					self.active.remove(&run.id);
				}
				(Some(owner), Some(until)) => {
					if until <= now {
						self.expired.insert(run.id);
					}
					if let Some((prior, previous)) = self.active.insert(run.id, (owner, until))
						&& prior == owner && previous < until
					{
						self.renewed.insert(run.id);
					}
				}
				_ => panic!("incomplete lease metadata on {}", run.id),
			}
		}
		assert!(
			self.expired.is_empty(),
			"expired leases: {:?}",
			self.expired
		);
	}
}

async fn prepare_expansion(s: &Scenario) -> chrono::DateTime<Utc> {
	grow_to_eight(s).await;
	let q = folded_queue(s).await;
	let mut now = q.last_evaluated_at.unwrap();
	let next = q.state.scaler.round_started_at.unwrap() + Span::seconds(60);
	while now + Span::seconds(5) < next {
		now += Span::seconds(5);
		evaluate_at(s, now).await;
	}
	let q = queue(s).await;
	assert_eq!(
		(n(&q, "current_concurrency"), n(&q, "running")),
		(8, 8),
		"{q}"
	);
	next
}

fn hold_first_two(s: &Scenario, gate: Arc<Semaphore>) -> mpsc::Receiver<String> {
	let (tx, rx) = mpsc::channel(2);
	let mut held = BTreeSet::new();
	s.before_reply(move |body| {
		if held.len() == 2 {
			return None;
		}
		let text = body.to_string();
		let item = item_of(&text)?;
		if !held.insert(item.clone()) {
			return None;
		}
		let gate = gate.clone();
		let tx = tx.clone();
		Some(Box::pin(async move {
			tx.send(item).await.unwrap();
			gate.acquire().await.unwrap().forget();
		}))
	});
	rx
}

/// Two workers that step until `stop`. Each is a task of its own, since a task
/// has only one `OutsideTx` at a time.
fn two_workers(s: &Scenario, stop: &Arc<AtomicBool>) -> JoinSet<()> {
	let mut workers = JoinSet::new();
	for _ in 0..2 {
		let (harness, stop) = (worker(s), stop.clone());
		workers.spawn(async move {
			while !stop.load(Ordering::Acquire) {
				tick(&harness).await;
			}
		});
	}
	workers
}

#[rstest::rstest]
#[tokio::test]
async fn participant_passes_and_an_eight_to_sixteen_expansion_keep_renewing(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (s, plan) = open_queue(&fixture, 32, None).await;
	assert!(s.runtime.store.step_admission.steps() >= 2);
	let next = prepare_expansion(&s).await;
	let initial = queue(&s).await;
	for item in items_in(&initial, "running") {
		plan.lock().unwrap().work.insert(
			item.clone(),
			VecDeque::from([call("pass", json!({"content":format!("Verified {item}.")}))]),
		);
	}
	let gate = Arc::new(Semaphore::new(0));
	let mut arrived = hold_first_two(&s, gate.clone());
	let publications = publication::Publications::default();
	let _subscriber = publications.observe();
	let stopping = Arc::new(AtomicBool::new(false));
	let mut observations = LeaseObservations::default();
	observations.observe(&item_runs(&s, &initial).await, &lease_clocks(&s).await);
	let control = async {
		let items = [arrived.recv().await.unwrap(), arrived.recv().await.unwrap()];
		assert_ne!(items[0], items[1]);
		loop {
			let runs = item_runs(&s, &initial).await;
			observations.observe(&runs, &lease_clocks(&s).await);
			if items
				.iter()
				.all(|id| observations.renewed.contains(&runs[id].id))
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
		// A real claim updated the two Runs on wall time. Prepare the fixture
		// for the simulated round boundary before either reply can return.
		// Leave lease_owner, the lease clock and the heartbeat clock untouched.
		refresh_due_runs(&s, next).await;
		// Both HTTP replies are pending at this point. Let the real Tasks
		// advance concurrently with dispatch. Keep evaluating if the Card is
		// busy. No user edit, synthetic receipt or manual re-submission.
		gate.add_permits(2);
		work_queue_evaluation_pass(&s.runtime, next).await.unwrap();
		let mut now = next;
		loop {
			let replay = folded_queue(&s).await;
			let card = queue(&s).await;
			let runs = item_runs(&s, &card).await;
			observations.observe(&runs, &lease_clocks(&s).await);
			assert_eq!(n(&card, "failed"), 0);
			assert_eq!(n(&card, "cancelled"), 0);
			if n(&card, "current_concurrency") == 16
				&& runs.len() >= 16
				&& items.iter().all(|id| {
					replay.executions[id]
						.history
						.iter()
						.any(|event| event.operation == "pass")
				}) {
				stopping.store(true, Ordering::Release);
				return items;
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
			now += Span::seconds(5);
			evaluate_at(&s, now).await;
		}
	};
	let mut workers = two_workers(&s, &stopping);
	let (items, ()) = tokio::time::timeout(Duration::from_secs(180), async {
		tokio::join!(Box::pin(control), async {
			while let Some(ended) = workers.join_next().await {
				ended.unwrap();
			}
		})
	})
	.await
	.expect("the two Participants, their renewals and all new dispatches must progress");
	let replay = folded_queue(&s).await;
	observations.observe(
		&item_runs(&s, &queue(&s).await).await,
		&lease_clocks(&s).await,
	);
	assert_eq!(replay.state.scaler.current_limit, 16);
	for id in items {
		let count = replay.executions[&id]
			.history
			.iter()
			.filter(|event| event.operation == "pass")
			.count();
		assert_eq!(count, 1, "Pass receipt for {id}");
	}
	let retries: u32 = replay
		.state
		.items
		.values()
		.map(|item| item.attempts.saturating_sub(1))
		.sum();
	println!(
		"AIDASH_EXPANSION {}",
		json!({
			"absent": observations.absent.len(),
			"expired": observations.expired.len(),
			"renewed": observations.renewed.len(),
			"item_retries": retries,
		})
	);
	assert!(observations.renewed.len() >= 2);
	assert_eq!(retries, 0);
	publications.assert_before_renewal(s.runtime.config.lease_seconds);
}
