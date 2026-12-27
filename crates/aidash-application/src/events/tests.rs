use super::*;
use crate::{
	Error,
	task_group::{ExpectedVisibilityEpoch, check_expected_epoch},
};
use aidash_domain::Event;
use async_trait::async_trait;
use rstest::{fixture, rstest};
use serde_json::json;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use uuid::Uuid;

struct Outbox {
	events: Vec<Event>,
	state: Arc<Publication>,
}
#[derive(Default)]
struct Publication {
	held: AtomicBool,
	finished: Mutex<Vec<(Uuid, Option<String>)>>,
	lose_claim: bool,
	/// The epoch a finish finds, when it is not the claim's.
	moved_to: Option<i64>,
}
const CLAIMED: i64 = 7;
struct Batch {
	events: Vec<Event>,
	state: Arc<Publication>,
}
impl Drop for Batch {
	fn drop(&mut self) {
		self.state.held.store(false, Ordering::SeqCst);
	}
}
#[async_trait]
impl EventOutbox for Outbox {
	async fn claim(&self, _outside: &mut crate::OutsideTx) -> Result<Box<dyn EventOutboxBatch>> {
		self.state.held.store(true, Ordering::SeqCst);
		Ok(Box::new(Batch {
			events: self.events.clone(),
			state: self.state.clone(),
		}))
	}
}
#[async_trait]
impl EventOutboxBatch for Batch {
	fn publication_pool_size(&self) -> usize {
		4
	}
	fn events(&self) -> Vec<Event> {
		self.events.clone()
	}
	fn expected_epoch(&self) -> Option<ExpectedVisibilityEpoch> {
		Some(ExpectedVisibilityEpoch(CLAIMED))
	}
	async fn finish(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
		error: Option<String>,
	) -> Result<bool> {
		assert!(self.state.held.load(Ordering::SeqCst));
		// As a database transaction does, on whichever task it runs.
		if check_expected_epoch(self.state.moved_to.unwrap_or(CLAIMED)).is_err() {
			return Err(Error::VisibilityChanged);
		}
		self.state.finished.lock().unwrap().push((id, error));
		Ok(!self.state.lose_claim)
	}
}
struct Publisher {
	failing: Option<Uuid>,
	pending: Option<AtomicUsize>,
}
#[async_trait]
impl EventPublisher for Publisher {
	async fn publish(&self, event: &Event) -> Result<()> {
		if let Some(started) = &self.pending {
			started.fetch_add(1, Ordering::SeqCst);
			return std::future::pending().await;
		}
		if self.failing == Some(event.id) {
			Err(Error::upstream(
				crate::upstream::Service::Nats,
				"publish event",
				"broker unavailable",
			))
		} else {
			Ok(())
		}
	}
}
#[fixture]
fn outbox() -> Outbox {
	Outbox {
		events: (1..=2)
			.map(|sequence| Event {
				sequence,
				id: Uuid::new_v4(),
				node: None,
				thread_id: None,
				kind: "fixture".into(),
				data: json!({"sequence":sequence}),
				created_at: "2026-10-02T00:00:00Z".parse().unwrap(),
			})
			.collect(),
		state: Arc::new(Publication::default()),
	}
}
#[rstest]
#[tokio::test]
async fn one_failed_event_is_retained_while_later_events_are_published(outbox: Outbox) {
	// Arrange
	let failed = outbox.events[0].id;
	let publisher = Arc::new(Publisher {
		failing: Some(failed),
		pending: None,
	});
	// Act
	let count = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| publish(outside, &outbox, publisher).await,
	))
	.await
	.unwrap();
	// Assert
	assert_eq!(count, 1);
	let finished = outbox.state.finished.lock().unwrap();
	assert!(finished.contains(&(failed, Some("broker unavailable".into()))));
	assert!(finished.contains(&(outbox.events[1].id, None)));
	assert_eq!(finished.len(), 2);
	assert!(!outbox.state.held.load(Ordering::SeqCst));
}
#[rstest]
#[tokio::test]
async fn a_batch_whose_epoch_has_passed_records_nothing(mut outbox: Outbox) {
	Arc::get_mut(&mut outbox.state).unwrap().moved_to = Some(CLAIMED + 1);
	let publisher = Arc::new(Publisher {
		failing: None,
		pending: None,
	});
	let count = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| publish(outside, &outbox, publisher).await,
	))
	.await
	.unwrap();
	assert_eq!(count, 0);
	assert!(outbox.state.finished.lock().unwrap().is_empty());
	assert!(!outbox.state.held.load(Ordering::SeqCst));
}

#[rstest]
#[tokio::test]
async fn stale_claim_acknowledgements_are_not_counted_as_publication(mut outbox: Outbox) {
	Arc::get_mut(&mut outbox.state).unwrap().lose_claim = true;
	let publisher = Arc::new(Publisher {
		failing: None,
		pending: None,
	});
	let count = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| publish(outside, &outbox, publisher).await,
	))
	.await
	.unwrap();
	assert_eq!(count, 0);
	assert_eq!(outbox.state.finished.lock().unwrap().len(), 2);
}
#[rstest]
#[tokio::test]
async fn publication_leaves_half_the_pool_free_and_releases_visibility_on_cancellation(
	mut outbox: Outbox,
) {
	let mut third = outbox.events[1].clone();
	third.id = Uuid::new_v4();
	third.sequence += 1;
	outbox.events.push(third);
	let publisher = Arc::new(Publisher {
		failing: None,
		pending: Some(AtomicUsize::new(0)),
	});
	let state = Arc::clone(&outbox.state);
	let work_publisher = Arc::clone(&publisher);
	let mut work = Box::pin(crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| publish(outside, &outbox, work_publisher).await,
	)));
	assert!(futures_util::poll!(work.as_mut()).is_pending());
	tokio::time::timeout(std::time::Duration::from_secs(2), async {
		while publisher.pending.as_ref().unwrap().load(Ordering::SeqCst) < 2 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("two publication children should start");
	assert_eq!(
		publisher.pending.as_ref().unwrap().load(Ordering::SeqCst),
		2
	);
	assert!(state.held.load(Ordering::SeqCst));
	drop(work);
	tokio::time::timeout(std::time::Duration::from_secs(2), async {
		while state.held.load(Ordering::SeqCst) {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("cancelled publication children should drop batch visibility");
	assert!(!state.held.load(Ordering::SeqCst));
	assert!(state.finished.lock().unwrap().is_empty());
}

struct Receiver {
	calls: Arc<Mutex<Vec<&'static str>>>,
	inserted: bool,
	fail: bool,
}
struct Delivery {
	id: Option<Uuid>,
	calls: Arc<Mutex<Vec<&'static str>>>,
}
#[async_trait]
impl EventDelivery for Delivery {
	fn event_id(&self) -> Option<Uuid> {
		self.id
	}
	async fn acknowledge(self: Box<Self>) -> Result<()> {
		self.calls.lock().unwrap().push("ack");
		Ok(())
	}
	async fn discard(self: Box<Self>) -> Result<()> {
		self.calls.lock().unwrap().push("discard");
		Ok(())
	}
}
struct Subscription(Option<Delivery>);
#[async_trait]
impl EventSubscription for Subscription {
	async fn next(&mut self) -> Result<Box<dyn EventDelivery>> {
		Ok(Box::new(self.0.take().expect("one delivery")))
	}
}
#[async_trait]
impl EventInbox for Receiver {
	async fn receive(&self, _outside: &mut crate::OutsideTx, _id: Uuid) -> Result<bool> {
		self.calls.lock().unwrap().push("commit");
		if self.fail {
			Err(Error::Internal("inbox unavailable".into()))
		} else {
			Ok(self.inserted)
		}
	}
}
impl EventWakeup for Receiver {
	fn wake(&self) {
		self.calls.lock().unwrap().push("wake");
	}
}
#[rstest]
#[case::new_event(true,vec!["commit","wake","ack"])]
#[case::duplicate(false,vec!["commit","ack"])]
#[tokio::test]
async fn inbox_commit_precedes_wakeup_and_acknowledgement(
	#[case] inserted: bool,
	#[case] expected: Vec<&str>,
) {
	let receiver = Receiver {
		calls: Arc::new(Mutex::new(vec![])),
		inserted,
		fail: false,
	};
	let mut subscription = Subscription(Some(Delivery {
		id: Some(Uuid::new_v4()),
		calls: receiver.calls.clone(),
	}));
	crate::OutsideTx::test_root(async |outside| {
		receive(outside, &receiver, &mut subscription, &receiver).await
	})
	.await
	.unwrap();
	assert_eq!(*receiver.calls.lock().unwrap(), expected);
}
#[rstest]
#[tokio::test]
async fn malformed_envelopes_are_discarded_without_an_inbox_write() {
	let receiver = Receiver {
		calls: Arc::new(Mutex::new(vec![])),
		inserted: true,
		fail: false,
	};
	let mut subscription = Subscription(Some(Delivery {
		id: None,
		calls: receiver.calls.clone(),
	}));
	crate::OutsideTx::test_root(async |outside| {
		receive(outside, &receiver, &mut subscription, &receiver).await
	})
	.await
	.unwrap();
	assert_eq!(*receiver.calls.lock().unwrap(), ["discard"]);
}
#[rstest]
#[tokio::test]
async fn an_uncommitted_inbox_never_wakes_or_acknowledges() {
	let receiver = Receiver {
		calls: Arc::new(Mutex::new(vec![])),
		inserted: true,
		fail: true,
	};
	let mut subscription = Subscription(Some(Delivery {
		id: Some(Uuid::new_v4()),
		calls: receiver.calls.clone(),
	}));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| receive(
			outside,
			&receiver,
			&mut subscription,
			&receiver
		)
		.await)
		.await,
		Err(Error::Internal(_))
	));
	assert_eq!(*receiver.calls.lock().unwrap(), ["commit"]);
}
