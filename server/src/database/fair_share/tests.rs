use super::*;
use futures_util::poll;
use reinhardt::StatusCode;
use serde_json::Value;

const FIRST: Uuid = Uuid::from_u128(1);
const SECOND: Uuid = Uuid::from_u128(2);
const THIRD: Uuid = Uuid::from_u128(3);
const OTHER: Uuid = Uuid::from_u128(4);

async fn occupy(pool: &Arc<FairShare>, workspace: Uuid, count: usize) -> Vec<Permit> {
	let mut permits = Vec::new();
	for _ in 0..count {
		permits.push(pool.acquire(Some(workspace), None).await.unwrap());
	}
	permits
}

#[tokio::test]
async fn a_new_workspace_gets_the_next_work_slot_when_the_previous_one_filled_the_pool() {
	let pool = Arc::new(FairShare::new(10));
	let mut held = occupy(&pool, FIRST, 10).await;
	let mut first = Box::pin(pool.acquire(Some(FIRST), None));
	let mut second = Box::pin(pool.acquire(Some(SECOND), None));
	assert!(poll!(&mut first).is_pending());
	assert!(poll!(&mut second).is_pending());

	drop(held.pop());

	let std::task::Poll::Ready(Ok(second_permit)) = poll!(&mut second) else {
		panic!("the second Workspace should get the released slot");
	};
	assert!(poll!(&mut first).is_pending());
	drop(second_permit);
	assert!(poll!(&mut first).is_ready());
}

#[tokio::test]
async fn cancelling_a_batch_releases_its_last_borrow_and_skips_a_cancelled_waiter() {
	let pool = Arc::new(FairShare::new(2));
	let mut batch = Box::pin(pool.operation(Some(FIRST), async {
		let owner = pool.borrow().await.unwrap();
		let _sibling = pool.borrow().await.unwrap();
		drop(owner);
		// An issued sibling is still protected after its parent stops working.
		std::future::pending::<()>().await;
	}));
	assert!(poll!(&mut batch).is_pending());
	{
		let state = pool.state.lock().unwrap();
		assert_eq!(state.used, 1);
		assert_eq!(state.holders.get(&FIRST), Some(&1));
	}
	let _other = occupy(&pool, OTHER, 1).await;
	let mut cancelled = Box::pin(pool.acquire(Some(SECOND), None));
	let mut waiting = Box::pin(pool.acquire(Some(THIRD), None));
	assert!(poll!(&mut cancelled).is_pending());
	assert!(poll!(&mut waiting).is_pending());
	drop(cancelled);
	drop(batch);
	let std::task::Poll::Ready(Ok(_next)) = poll!(&mut waiting) else {
		panic!("a dropped owner or waiter kept a free slot");
	};
	let state = pool.state.lock().unwrap();
	assert!(state.lanes.is_empty());
	assert!(!state.holders.contains_key(&FIRST));
	assert_eq!(state.used, 2);
}

#[tokio::test]
async fn an_operation_between_transactions_must_rejoin_admission() {
	let pool = Arc::new(FairShare::new(2));
	pool.operation(Some(FIRST), async {
		drop(pool.borrow().await.unwrap());
		let mut other = occupy(&pool, OTHER, 2).await;
		let mut next = Box::pin(pool.borrow());
		assert!(poll!(&mut next).is_pending());
		assert_eq!(pool.state.lock().unwrap().used, 2);
		drop(other.pop());
		let std::task::Poll::Ready(Ok(_owner)) = poll!(&mut next) else {
			panic!("the owner should use the newly free connection");
		};
		assert_eq!(pool.state.lock().unwrap().used, 2);
	})
	.await;
	let state = pool.state.lock().unwrap();
	assert_eq!(state.used, 0);
	assert!(state.holders.is_empty());
}

#[tokio::test(start_paused = true)]
async fn fair_share_wait_returns_503_with_the_current_share() {
	let pool = Arc::new(FairShare::new(10));
	let first = occupy(&pool, FIRST, 8).await;
	let _second = occupy(&pool, SECOND, 1).await;
	let _system = pool.acquire(None, None).await.unwrap();
	let start = tokio::time::Instant::now();

	let error = pool
		.acquire(Some(FIRST), None)
		.await
		.err()
		.expect("over-share wait expires");
	let response = crate::Error::from(error).http_response();
	let body: Value = serde_json::from_slice(&response.body).unwrap();

	assert_eq!(start.elapsed(), Duration::from_secs(10));
	assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(body["code"], FAIR_SHARE_CODE);
	let message = body["error"].as_str().unwrap();
	assert!(message.contains("Work pool has 10 connections"));
	assert!(message.contains("this Workspace's share is 5"));
	drop(first);
}

#[tokio::test]
async fn pressure_stays_active_until_usage_falls_below_seventy_percent() {
	let pool = Arc::new(FairShare::new(10));
	let mut first = occupy(&pool, FIRST, 7).await;
	let _second = occupy(&pool, SECOND, 1).await;
	// At 80%, the over-share Workspace can still take the next free slot.
	let ninth = pool.acquire(Some(FIRST), None).await.unwrap();
	first.push(ninth);
	drop(first.pop());

	let mut pending = Box::pin(pool.acquire(Some(FIRST), None));
	assert!(poll!(&mut pending).is_pending());
	drop(first.pop());
	assert!(poll!(&mut pending).is_pending());
	drop(first.pop());
	assert!(matches!(poll!(&mut pending), std::task::Poll::Ready(Ok(_))));
}

#[tokio::test]
async fn a_two_borrow_operation_does_not_wait_at_a_share_of_one() {
	let pool = Arc::new(FairShare::new(6));
	let _others = [
		occupy(&pool, FIRST, 2).await,
		occupy(&pool, SECOND, 1).await,
		occupy(&pool, THIRD, 1).await,
	];
	pool.operation(Some(OTHER), async {
		let authority = pool.borrow().await.unwrap();
		// Five of six connections are now held by four Workspaces. An independent
		// operation for this one must wait even though one connection is free.
		let independent = pool.acquire(Some(OTHER), None);
		tokio::pin!(independent);
		assert!(poll!(&mut independent).is_pending());

		let nested = pool.borrow();
		tokio::pin!(nested);
		let std::task::Poll::Ready(Ok(vector_read)) = poll!(&mut nested) else {
			panic!("a read in the admitted operation must reach the free connection");
		};
		drop(vector_read);
		assert!(poll!(&mut independent).is_pending());
		drop(authority);
		assert!(matches!(
			poll!(&mut independent),
			std::task::Poll::Ready(Ok(_))
		));
	})
	.await;
}

#[tokio::test]
async fn a_full_pool_refuses_continuations_without_waiting_or_overbooking() {
	let pool = Arc::new(FairShare::new(2));
	let _other = occupy(&pool, OTHER, 1).await;
	pool.operation(Some(FIRST), async {
		let authority = pool.borrow().await.unwrap();
		let mut continuation = Box::pin(pool.borrow());
		let std::task::Poll::Ready(Err(error)) = poll!(&mut continuation) else {
			panic!("the owner must get pressure back before waiting for itself");
		};
		assert_eq!(error.database_error().unwrap().code(), Some(POOL_BUSY_CODE));
		assert_eq!(pool.state.lock().unwrap().used, 2);
		drop(authority);
		drop(pool.borrow().await.unwrap());
	})
	.await;
	assert_eq!(pool.state.lock().unwrap().used, 1);
}
