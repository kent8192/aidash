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
fn states_round_trip_their_stored_names() {
	for state in [
		ExtractionState::Extracting,
		ExtractionState::Ready,
		ExtractionState::Failed,
		ExtractionState::Cancelled,
	] {
		assert_eq!(ExtractionState::parse(state.as_str()), Some(state));
	}
	assert_eq!(ExtractionState::parse("pending"), None);
}

#[test]
fn waits_double_from_a_minute_to_at_most_an_hour() {
	let delays: Vec<u64> = (0..9).map(retry_delay_seconds).collect();
	assert_eq!(delays, [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]);
	for waits in [62, 64, u32::MAX] {
		assert_eq!(retry_delay_seconds(waits), 3600, "{waits}");
	}
}

#[test]
fn only_waiting_extractions_are_cancelled_and_failed_ones_are_not_retried() {
	assert!(cancellable(ExtractionState::Extracting));
	for state in [
		ExtractionState::Ready,
		ExtractionState::Failed,
		ExtractionState::Cancelled,
	] {
		assert!(!cancellable(state), "{state:?}");
	}
	assert!(retriable(ExtractionState::Extracting));
	assert!(retriable(ExtractionState::Cancelled));
	assert!(!retriable(ExtractionState::Ready));
	assert!(!retriable(ExtractionState::Failed));
}

#[test]
fn a_cancelled_document_names_the_refusal_before_a_waiting_one() {
	assert_eq!(Unsettled::default().refusal(), None);
	let waiting = Unsettled {
		extracting: 2,
		cancelled: 0,
	}
	.refusal()
	.unwrap();
	assert!(
		waiting.starts_with("REFERENCE_DOCUMENTS_EXTRACTING: 2 "),
		"{waiting}"
	);
	let cancelled = Unsettled {
		extracting: 2,
		cancelled: 1,
	}
	.refusal()
	.unwrap();
	assert!(
		cancelled.starts_with("REFERENCE_DOCUMENTS_CANCELLED: the extraction of 1 "),
		"{cancelled}"
	);
}
