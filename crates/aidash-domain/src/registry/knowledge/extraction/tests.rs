use super::*;

#[test]
fn only_the_document_itself_fails_its_extraction() {
	let details = ExtractionDetails {
		pages: Some(3),
		skipped_pages: vec![2],
		..Default::default()
	};
	assert_eq!(
		settle(Attempt::Extracted {
			text: "one\0\x0ctwo".into(),
			details: details.clone(),
		}),
		Settlement::Ready {
			text: "one\x0ctwo".into(),
			details,
		}
	);
	assert_eq!(
		settle(Attempt::Unreadable("encrypted".into())),
		Settlement::Failed("encrypted".into())
	);
	assert_eq!(
		settle(Attempt::Unavailable("runner_disk_full".into())),
		Settlement::Retry("runner_disk_full".into())
	);
}

#[test]
fn waits_double_from_a_minute_to_at_most_an_hour() {
	let delays: Vec<u64> = (0..9).map(retry_delay_seconds).collect();
	assert_eq!(delays, [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]);
	for waits in [62, 64, u32::MAX] {
		assert_eq!(retry_delay_seconds(waits), 3600, "{waits}");
	}
}
