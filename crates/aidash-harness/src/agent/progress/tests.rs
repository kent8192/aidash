//! Stored progress items stay within the per-item bound for any text.
use super::*;
use rstest::rstest;

#[rstest]
#[case::plain("a")]
#[case::multibyte("界")]
#[case::escaped("\"")]
#[case::control("\u{1}")]
fn split_text_keeps_every_serialized_item_within_the_bound(#[case] unit: &str) {
	// Arrange
	let text = unit.repeat(3 * MAX_PROGRESS_ITEM_BYTES / unit.len());
	// Act
	let batch = bounded(vec![InferenceProgress::Text { text: text.clone() }]);
	// Assert
	assert!(batch.len() > 1);
	assert!(batch.iter().all(|item| {
		serde_json::to_vec(item).unwrap().len() + STORAGE_SLACK <= MAX_PROGRESS_ITEM_BYTES
	}));
	let joined: String = batch
		.iter()
		.map(|item| match item {
			InferenceProgress::Text { text } => text.as_str(),
			InferenceProgress::ToolCall { .. } => unreachable!("only text was offered"),
		})
		.collect();
	assert_eq!(joined, text);
}

#[rstest]
fn offers_merge_until_the_pending_bound_then_drop() {
	// Arrange
	let buffer = ProgressBuffer::new(Instant::now());
	let chunk = "x".repeat(1024);
	// Act
	for _ in 0..2 * MAX_PENDING_BYTES / chunk.len() {
		buffer.offer(InferenceProgress::Text {
			text: chunk.clone(),
		});
	}
	// Assert
	let pending = buffer.pending();
	assert_eq!(pending.bytes, MAX_PENDING_BYTES);
	assert_eq!(
		pending
			.items
			.iter()
			.map(InferenceProgress::weight)
			.sum::<usize>(),
		MAX_PENDING_BYTES
	);
	assert!(pending.items.len() < MAX_PENDING_BYTES / chunk.len());
}

#[rstest]
fn withheld_text_is_not_streamed_but_tool_progress_is() {
	// Arrange: text that is not the Run's answer.
	let buffer = ProgressBuffer::withholding_text(Instant::now(), true);
	// Act
	buffer.offer(InferenceProgress::Text {
		text: "A sampling reply".into(),
	});
	buffer.offer(InferenceProgress::ToolCall {
		index: 0,
		id: Some("call-0".into()),
		name: Some("file_read".into()),
		argument_bytes: 12,
	});
	// Assert
	let pending = buffer.pending();
	assert_eq!(pending.items.len(), 1);
	assert!(matches!(
		pending.items[0],
		InferenceProgress::ToolCall { .. }
	));
}

#[test]
fn closing_capture_drops_media_including_on_a_retry() {
	use aidash_domain::model::WireApi;
	use serde_json::json;
	let buffer = ProgressBuffer::new(Instant::now()).with_request_capture(true);
	let plain = json!({"messages":[{"role":"user","content":"image_url is just text"}]});
	buffer.offer_request(WireApi::Chat, "openrouter", &plain, None);
	assert_eq!(buffer.take_request().unwrap().body, plain.to_string());
	for part in [
		json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}),
		json!({"type":"input_audio","input_audio":{"data":"AA==","format":"wav"}}),
	] {
		buffer.offer_request(WireApi::Chat, "openrouter", &plain, None);
		let body = json!({"messages":[
			{"role":"user","content":[part]},
			{"role":"tool","tool_call_id":"read","content":"text"}
		]});
		buffer.offer_request(WireApi::Chat, "openrouter", &body, None);
		assert!(buffer.take_request().is_none());
	}
}
