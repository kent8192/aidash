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
fn closing_capture_spools_to_disk_drops_media_and_handles_spool_full_and_abort() {
	use aidash_domain::model::WireApi;
	use serde_json::json;
	let dir = std::env::temp_dir().join(format!("aidash-progress-spool-{}", Uuid::new_v4()));
	let spool = WorkerSpool::new(dir.clone(), 4096).unwrap();
	let buffer = ProgressBuffer::new(Instant::now()).with_spool_capture(
		true,
		spool.clone(),
		"tenant-a".into(),
	);
	let plain = json!({"messages":[{"role":"user","content":"image_url is just text"}]});
	let encoded = plain.to_string();
	let mut sink = buffer
		.begin_request_capture(WireApi::Chat, "openrouter", None, encoded.len() as u64)
		.expect("spool capture opens");
	sink.write_chunk(encoded.as_bytes()).unwrap();
	sink.finish().unwrap();
	assert_eq!(buffer.take_request().unwrap().body, encoded);
	assert_eq!(spool.snapshot().used_bytes, 0);

	// Abort cleans up spool file and releases reservation immediately.
	let aborted = buffer
		.begin_request_capture(WireApi::Chat, "openrouter", None, 100)
		.expect("spool capture opens");
	assert_eq!(spool.snapshot().used_bytes, 100);
	aborted.abort();
	assert_eq!(spool.snapshot().used_bytes, 0);
	assert!(buffer.take_captured_request().is_none());

	// Spool exhaustion returns None so ordinary inference never fails.
	assert!(
		buffer
			.begin_request_capture(WireApi::Chat, "openrouter", None, 8192)
			.is_none()
	);

	// Media-bearing retries clear previous captures.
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
	assert_eq!(spool.snapshot().used_bytes, 0);
	let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refusal_stops_a_batch_already_taken_by_the_flusher() {
	use std::sync::atomic::{AtomicBool, Ordering};
	struct DropFlag(Arc<AtomicBool>);
	impl Drop for DropFlag {
		fn drop(&mut self) {
			self.0.store(true, Ordering::SeqCst);
		}
	}
	struct WaitingWriter {
		buffer: Arc<ProgressBuffer>,
		dropped: Arc<AtomicBool>,
	}
	#[async_trait::async_trait]
	impl aidash_application::ports::execution::InferenceProgressWriter for WaitingWriter {
		async fn append(&self, _: &[InferenceProgress]) -> aidash_application::Result<()> {
			let _guard = DropFlag(Arc::clone(&self.dropped));
			self.buffer.close();
			std::future::pending::<()>().await;
			unreachable!("aborted progress append must not resume after refusal close")
		}
	}
	let buffer = Arc::new(ProgressBuffer::new(Instant::now()));
	let dropped = Arc::new(AtomicBool::new(false));
	buffer.offer(InferenceProgress::Text {
		text: "pending".into(),
	});
	buffer.finish();
	let writer: Arc<dyn aidash_application::ports::execution::InferenceProgressWriter> =
		Arc::new(WaitingWriter {
			buffer: Arc::clone(&buffer),
			dropped: Arc::clone(&dropped),
		});
	let flush_buf = Arc::clone(&buffer);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async move |outside| {
			flush_buf
				.flush_with(
					outside,
					Uuid::now_v7(),
					InferenceAttemptId::new(),
					writer,
					None,
				)
				.await;
		},
	))
	.await;
	assert!(buffer.pending().closed);
	assert!(
		dropped.load(Ordering::SeqCst),
		"aborted append child must be physically joined before flush_with returns"
	);
}

#[tokio::test]
async fn idle_close_ends_flusher_promptly_and_drops_later_offers() {
	use std::sync::atomic::{AtomicUsize, Ordering};
	struct CountingWriter(AtomicUsize);
	#[async_trait::async_trait]
	impl aidash_application::ports::execution::InferenceProgressWriter for CountingWriter {
		async fn append(&self, _: &[InferenceProgress]) -> aidash_application::Result<()> {
			self.0.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}
	}
	let buffer = Arc::new(ProgressBuffer::new(Instant::now()));
	let writer = Arc::new(CountingWriter(AtomicUsize::new(0)));
	let flush_buf = Arc::clone(&buffer);
	let flush_writer: Arc<dyn aidash_application::ports::execution::InferenceProgressWriter> =
		writer.clone();
	let handle = tokio::spawn(async move {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| {
				flush_buf
					.flush_with(
						outside,
						Uuid::now_v7(),
						InferenceAttemptId::new(),
						flush_writer,
						None,
					)
					.await;
			},
		))
		.await;
	});
	// Give the flusher a moment to enter its idle FLUSH_INTERVAL wait.
	tokio::time::sleep(std::time::Duration::from_millis(25)).await;
	buffer.close();
	tokio::time::timeout(std::time::Duration::from_millis(500), handle)
		.await
		.expect("idle flusher must exit promptly on close")
		.unwrap();
	buffer.offer(InferenceProgress::Text {
		text: "after-idle-close".into(),
	});
	assert!(buffer.pending().items.is_empty());
	assert_eq!(writer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn close_at_pre_append_barrier_prevents_writer_invocation() {
	use std::sync::atomic::{AtomicUsize, Ordering};
	struct CountingWriter(AtomicUsize);
	#[async_trait::async_trait]
	impl aidash_application::ports::execution::InferenceProgressWriter for CountingWriter {
		async fn append(&self, _: &[InferenceProgress]) -> aidash_application::Result<()> {
			self.0.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}
	}
	let buffer = Arc::new(ProgressBuffer::new(Instant::now()));
	let writer = Arc::new(CountingWriter(AtomicUsize::new(0)));
	let entered = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	buffer.pause_before_append_once(Arc::clone(&entered), Arc::clone(&release));
	buffer.offer(InferenceProgress::Text {
		text: "taken-before-refusal".into(),
	});
	buffer.finish();
	let flush_buf = Arc::clone(&buffer);
	let flush_writer: Arc<dyn aidash_application::ports::execution::InferenceProgressWriter> =
		writer.clone();
	let handle = tokio::spawn(async move {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| {
				flush_buf
					.flush_with(
						outside,
						Uuid::now_v7(),
						InferenceAttemptId::new(),
						flush_writer,
						None,
					)
					.await;
			},
		))
		.await;
	});
	tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
		.await
		.expect("append child must reach pre-append barrier after batch take");
	buffer.close();
	release.notify_one();
	tokio::time::timeout(std::time::Duration::from_secs(2), handle)
		.await
		.expect("flusher must exit promptly after pre-append refusal")
		.unwrap();
	assert!(buffer.pending().closed);
	assert_eq!(
		writer.0.load(Ordering::SeqCst),
		0,
		"closing at the pre-append barrier must prevent any writer invocation"
	);
}
