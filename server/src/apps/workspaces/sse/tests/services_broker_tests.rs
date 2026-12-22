//! Unit tests for services::broker.
use super::*;
#[rstest::rstest]
fn only_valid_node_metadata_can_wake_observers(service: Service) {
	let mut observer = service.register(None);
	for bytes in [b"not json".as_slice(), br#"{"specversion":"1.0","source":"aidash://other","id":"00000000-0000-0000-0000-000000000001"}"#] {
		service.hint(bytes, "aidash://local");
	}
	assert_eq!(observer.take_changes().0, 0);
	service.hint(br#"{"specversion":"1.0","source":"aidash://local","id":"00000000-0000-0000-0000-000000000001","subject":null,"sequence":9223372036854775807,"dataref":"http://untrusted.invalid"}"#, "aidash://local");
	assert_eq!(observer.take_changes().0, Reasons::NOTIFICATION.0);
	assert_eq!(service.snapshot().rejected_notifications, 2);
}

#[rstest::fixture]
fn service() -> Service {
	Service::new(Settings::default())
}

#[rstest::rstest]
#[tokio::test(start_paused = true)]
async fn scheduled_certificate_rotation_is_distinct_from_losing_the_subscription(service: Service) {
	let (_stop, mut stopping) = watch::channel(false);
	let mut local_stopping = service.inner.stopping.subscribe();
	let (fault, failed) = watch::channel(false);
	let start = tokio::time::Instant::now();
	let end = service
		.listen(
			"aidash://local",
			futures_util::stream::pending(),
			failed.clone(),
			&mut stopping,
			&mut local_stopping,
		)
		.await;
	assert_eq!(end, SubscriptionEnd::Rotate);
	assert!((Duration::from_secs(40 * 60)..Duration::from_secs(3600)).contains(&start.elapsed()));

	// A transport fault during subscription setup must still trigger backoff.
	fault.send_replace(true);
	let end = service
		.listen(
			"aidash://local",
			futures_util::stream::pending(),
			failed,
			&mut stopping,
			&mut local_stopping,
		)
		.await;
	assert_eq!(end, SubscriptionEnd::Fault);
}
