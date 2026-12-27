use super::*;

const DEADLINE: Duration = Duration::from_secs(30);

#[tokio::test(start_paused = true)]
async fn only_a_request_that_took_a_place_outlasts_the_deadline() {
	let places = Places::new(128);
	let work = |waits: bool, seconds: u64| async move {
		if waits {
			admit("a").unwrap();
			admit("a").unwrap();
		}
		tokio::time::sleep(Duration::from_secs(seconds)).await;
	};
	assert!(places.answer(DEADLINE, work(false, 31)).await.is_none());
	assert!(places.answer(DEADLINE, work(true, 600)).await.is_some());
	assert!(places.answer(DEADLINE, work(true, 631)).await.is_none());
	assert!(places.taken.lock().unwrap().is_empty());
}

#[test]
fn one_tenant_cannot_take_the_places_of_another() {
	let places = Places::new(16);
	let own: Vec<_> = (0..2).map(|_| places.take("a").unwrap()).collect();
	assert!(matches!(places.take("a"), Err(Error::Unavailable(_))));
	let other = places.take("b").unwrap();
	drop(own);
	assert!(places.take("a").is_ok());
	drop(other);
	assert!(places.taken.lock().unwrap().is_empty());
}

#[test]
fn waiting_requests_leave_half_of_the_pool() {
	let places = Places::new(16);
	let taken: Vec<_> = (0..8)
		.map(|tenant| places.take(&tenant.to_string()).unwrap())
		.collect();
	assert!(places.take("late").is_err());
	drop(taken);
	assert!(places.take("late").is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_request_keeps_its_place_until_it_ends() {
	let places = Places::new(8);
	let answer = places.answer(DEADLINE, async {
		admit("a").unwrap();
		tokio::time::sleep(Duration::from_secs(60)).await;
		places.take("a").is_err()
	});
	assert_eq!(answer.await, Some(true));
	assert!(places.take("a").is_ok());
}

#[test]
fn work_outside_a_request_needs_no_place() {
	assert!(admit("a").is_ok());
}
