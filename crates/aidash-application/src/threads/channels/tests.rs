use super::*;
use crate::ports::channels::{AttachmentLink, HistoryRow, MessageContext};
use aidash_domain::ForbiddenReason;
use aidash_domain::Message;
use aidash_domain::threads::channels::{ChannelCitation, CitedFileVersion};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rstest::rstest;
use std::collections::{HashMap, HashSet, VecDeque};

fn thread() -> Uuid {
	Uuid::from_u128(1)
}
fn message(id: u128) -> Message {
	Message {
		causing_event: None,
		dedup_key: None,
		trace_id: None,
		id: Uuid::from_u128(id),
		thread_id: thread(),
		sender: "fixture".into(),
		content: "content".into(),
		completion: None,
		idempotency_key: None,
		created_at: DateTime::from_timestamp(id as i64, 0).unwrap(),
		run_id: None,
	}
}
fn metadata(id: u128) -> ChannelAttachment {
	ChannelAttachment {
		id: Uuid::from_u128(id),
		filename: format!("{id}.txt"),
		media_type: "text/plain".into(),
		size_bytes: 1,
		no_assigned_agent_can_read: false,
		description: None,
		index_state: None,
	}
}
fn attachment(key: Uuid) -> AttachmentState {
	AttachmentState {
		id: Uuid::from_u128(10),
		thread_id: thread(),
		uploaded_by: "principal".into(),
		idempotency_key: key,
		filename: "10.txt".into(),
		media_type: "text/plain".into(),
		sha256: format!("{:x}", Sha256::digest(b"x")),
		size_bytes: 1,
		content: Some(b"x".to_vec()),
		object_id: None,
		message_id: Some(Uuid::from_u128(2)),
		description: None,
	}
}
#[derive(Default)]
struct Fixture {
	calls: Vec<String>,
	denied: Option<&'static str>,
	context: Option<MessageContext>,
	links: Vec<AttachmentLink>,
	bind_order: Vec<(Uuid, i32)>,
	history: VecDeque<Vec<HistoryRow>>,
	hidden: HashSet<Uuid>,
	/// Messages whose check stops at a Node that did not answer (#770).
	silent: HashSet<Uuid>,
	silence: Option<String>,
	positions: Vec<(Uuid, i32)>,
	stored: Option<AttachmentState>,
	key: Option<String>,
	indexed: Vec<(Uuid, Vec<Uuid>)>,
	described: Option<String>,
}
impl Fixture {
	fn record(&mut self, op: &'static str) -> Result<()> {
		self.calls.push(op.into());
		if self.denied == Some(op) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
}
#[async_trait]
impl crate::ports::channels::AttachmentObjects for Fixture {
	async fn put_object(&mut self, _: &[u8], _: &str) -> Result<Uuid> {
		self.record("object.put")?;
		Ok(Uuid::from_u128(10))
	}
	async fn read_object(&mut self, _: Uuid, _: &str, _: i64) -> Result<Vec<u8>> {
		self.record("object.read")?;
		Ok(b"x".to_vec())
	}
}
impl crate::ports::authorization::visibility::RowOutcome for Fixture {
	fn begin_row(&mut self) {
		self.silence = None;
	}
	fn row_silence(&self) -> Option<String> {
		self.silence.clone()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.silence.take()
	}
}
#[async_trait]
impl ChannelScope for Fixture {
	fn sender(&self) -> String {
		"fixture".into()
	}
	fn principal(&self) -> String {
		"principal".into()
	}
	async fn message(&mut self, _: Uuid, id: Uuid) -> Result<Message> {
		self.record("message.read")?;
		Ok(message(id.as_u128()))
	}
	async fn visible(&mut self, message: &Message) -> Result<bool> {
		self.record("message.visible")?;
		if self.silent.contains(&message.id) {
			self.silence = Some("aidash://other/silent".into());
			return Ok(false);
		}
		Ok(!self.hidden.contains(&message.id))
	}
	async fn append_message(&mut self, _: Uuid, _: &str, _: &str, key: &str) -> Result<Message> {
		self.record("message.insert")?;
		self.key = Some(key.into());
		Ok(message(2))
	}
	async fn record_context(&mut self, _: Uuid, _: Uuid, digest: &str) -> Result<MessageContext> {
		self.record("message.context")?;
		Ok(self.context.clone().unwrap_or(MessageContext {
			attachment_digest: digest.into(),
		}))
	}
	async fn legacy_attachment_positions(&mut self, _: Uuid, _: Uuid) -> Result<Vec<(Uuid, i32)>> {
		self.record("attachment.legacy")?;
		Ok(self.positions.clone())
	}
	async fn attachment_links(
		&mut self,
		_: Uuid,
		_: &[Uuid],
		_: &str,
	) -> Result<Vec<AttachmentLink>> {
		self.record("attachment.lock")?;
		Ok(self.links.clone())
	}
	async fn bind_attachment(
		&mut self,
		_: Uuid,
		_: Uuid,
		id: Uuid,
		_: &str,
		position: i32,
	) -> Result<()> {
		self.record("attachment.bind")?;
		self.bind_order.push((id, position));
		Ok(())
	}
	async fn insert_attachment(
		&mut self,
		_: Uuid,
		_: &str,
		_: &AttachmentUpload<'_>,
		_: &str,
		_: AttachmentContent<'_>,
	) -> Result<Option<AttachmentState>> {
		self.record("attachment.insert")?;
		Ok(None)
	}
	async fn existing_attachment(&mut self, _: Uuid, _: &str, _: Uuid) -> Result<AttachmentState> {
		self.record("attachment.existing")?;
		Ok(self.stored.clone().unwrap())
	}
	async fn attachment(&mut self, _: Uuid, _: Uuid) -> Result<Option<AttachmentState>> {
		self.record("attachment.read")?;
		Ok(self.stored.clone())
	}
	async fn history_rows(
		&mut self,
		_: Uuid,
		_: Option<(DateTime<Utc>, Uuid)>,
	) -> Result<Vec<HistoryRow>> {
		self.record("history.read")?;
		Ok(self.history.pop_front().unwrap_or_default())
	}
	async fn message_attachments(
		&mut self,
		_: Uuid,
		ids: &[Uuid],
	) -> Result<HashMap<Uuid, Vec<ChannelAttachment>>> {
		self.record("history.attachments")?;
		Ok(ids.iter().map(|id| (*id, vec![metadata(10)])).collect())
	}
	async fn record_citations(
		&mut self,
		_: Uuid,
		_: Uuid,
		citations: &[CitedFileVersion],
	) -> Result<Vec<ChannelCitation>> {
		self.record("citations.record")?;
		Ok(citations
			.iter()
			.map(|citation| ChannelCitation {
				area_id: citation.area_id,
				file_id: citation.file_id,
				run_id: citation.run_id,
				path: format!("{}.html", citation.file_id),
				digest: Some("a".repeat(64)),
				size: Some(1),
				media_type: Some("text/html".into()),
				revision: Some(1),
				available: true,
				reason: None,
			})
			.collect())
	}
	async fn message_citations(
		&mut self,
		_: Uuid,
		ids: &[Uuid],
	) -> Result<HashMap<Uuid, Vec<ChannelCitation>>> {
		self.record("history.citations")?;
		Ok(ids.iter().map(|id| (*id, vec![])).collect())
	}
	async fn describe_attachment(
		&mut self,
		_: Uuid,
		_: Uuid,
		writer: &str,
		description: &str,
	) -> Result<()> {
		self.record("attachment.describe")?;
		assert_eq!(writer, "principal");
		self.described = Some(description.into());
		Ok(())
	}
	async fn index_attachment_images(
		&mut self,
		_: Uuid,
		message: Uuid,
		attachments: &[ChannelAttachment],
	) -> Result<()> {
		self.record("attachment.index")?;
		self.indexed
			.push((message, attachments.iter().map(|a| a.id).collect()));
		Ok(())
	}
}
fn submission<'a>(ids: &'a [Uuid]) -> MessageSubmission<'a> {
	MessageSubmission {
		content: "content",
		idempotency_key: Uuid::from_u128(100),
		attachment_ids: ids,
		citations: &[],
	}
}

#[rstest]
#[tokio::test]
async fn attachment_order_is_returned_and_bound_in_request_order() {
	let ids = [Uuid::from_u128(11), Uuid::from_u128(10)];
	let mut scope = Fixture {
		links: vec![
			AttachmentLink {
				attachment: metadata(10),
				message_id: None,
			},
			AttachmentLink {
				attachment: metadata(11),
				message_id: None,
			},
		],
		..Default::default()
	};
	let result = post(&mut scope, thread(), submission(&ids)).await.unwrap();
	assert_eq!(
		result.attachments.iter().map(|x| x.id).collect::<Vec<_>>(),
		ids
	);
	assert_eq!(scope.bind_order, vec![(ids[0], 0), (ids[1], 1)]);
	assert_eq!(
		scope.calls,
		vec![
			"message.insert",
			"message.context",
			"attachment.lock",
			"attachment.bind",
			"attachment.bind"
		]
	);
}
#[rstest]
#[tokio::test]
async fn already_linked_attachment_stops_all_binding() {
	let mut scope = Fixture {
		links: vec![AttachmentLink {
			attachment: metadata(10),
			message_id: Some(Uuid::from_u128(99)),
		}],
		..Default::default()
	};
	let result = post(&mut scope, thread(), submission(&[Uuid::from_u128(10)])).await;
	assert!(
		matches!(result,Err(Error::Conflict(ref value)) if value=="attachment is already linked to another message")
	);
	assert!(scope.bind_order.is_empty());
	assert_eq!(
		scope.calls,
		vec!["message.insert", "message.context", "attachment.lock"]
	);
}
#[rstest]
#[tokio::test]
async fn upload_replay_compares_metadata_and_content_before_returning() {
	let key = Uuid::from_u128(100);
	let mut scope = Fixture {
		stored: Some(attachment(key)),
		..Default::default()
	};
	let result = upload(
		&mut scope,
		thread(),
		AttachmentUpload {
			filename: "10.txt",
			media_type: "text/plain",
			idempotency_key: key,
			measurements: MediaMeasurements::default(),
			description: None,
		},
		b"changed",
	)
	.await;
	assert!(
		matches!(result,Err(Error::Conflict(ref value)) if value=="attachment idempotency key was reused with different content or metadata")
	);
	assert_eq!(
		scope.calls,
		vec!["attachment.insert", "attachment.existing"]
	);
}
#[rstest]
#[tokio::test]
async fn download_checks_current_message_visibility_before_returning_content() {
	let mut scope = Fixture {
		stored: Some(attachment(Uuid::from_u128(100))),
		denied: Some("message.read"),
		..Default::default()
	};
	let result = download(&mut scope, thread(), Uuid::from_u128(10)).await;
	assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	assert_eq!(scope.calls, vec!["attachment.read", "message.read"]);
}
#[rstest]
#[tokio::test]
async fn history_cursor_uses_only_visible_messages_and_pages_are_chronological() {
	let rows = (2..=6)
		.rev()
		.map(|id| HistoryRow {
			message: message(id),
		})
		.collect();
	let mut scope = Fixture {
		history: VecDeque::from([rows]),
		hidden: HashSet::from([Uuid::from_u128(6), Uuid::from_u128(4)]),
		..Default::default()
	};
	let page = history(
		&mut scope,
		thread(),
		HistoryRequest {
			before: None,
			limit: 2,
		},
	)
	.await
	.unwrap();
	assert_eq!(
		page.messages
			.iter()
			.map(|x| x.message.id)
			.collect::<Vec<_>>(),
		vec![Uuid::from_u128(3), Uuid::from_u128(5)]
	);
	assert_eq!(page.next_before, Some(Uuid::from_u128(3)));
	assert_eq!(page.messages[0].attachments[0].id, Uuid::from_u128(10));
}
#[rstest]
#[tokio::test]
async fn history_counts_the_messages_a_silent_node_left_out_and_not_the_refused_ones() {
	let rows = (2..=9)
		.rev()
		.map(|id| HistoryRow {
			message: message(id),
		})
		.collect();
	let mut scope = Fixture {
		history: VecDeque::from([rows]),
		hidden: HashSet::from([Uuid::from_u128(6), Uuid::from_u128(4)]),
		silent: HashSet::from([Uuid::from_u128(3), Uuid::from_u128(8), Uuid::from_u128(9)]),
		..Default::default()
	};
	let page = history(
		&mut scope,
		thread(),
		HistoryRequest {
			before: None,
			limit: 100,
		},
	)
	.await
	.unwrap();
	assert_eq!(
		page.messages
			.iter()
			.map(|x| x.message.id)
			.collect::<Vec<_>>(),
		vec![Uuid::from_u128(2), Uuid::from_u128(5), Uuid::from_u128(7)]
	);
	assert_eq!(
		page.unconfirmed,
		vec![aidash_domain::unconfirmed::Unconfirmed {
			node: "aidash://other/silent".into(),
			kind: aidash_domain::unconfirmed::Kind::Message,
			thread_id: thread(),
			count: 3,
		}]
	);
}
#[rstest]
#[tokio::test]
async fn an_unconfirmed_message_is_counted_on_one_page_only() {
	// Arrange: scanning newest first, 9 reads, 8 is silent, 7 reads, 6 is silent,
	// 5 reads. The first page of two ends at 7; 6 and 5 belong to the next page.
	let rows = |ids: &[u128]| {
		ids.iter()
			.map(|id| HistoryRow {
				message: message(*id),
			})
			.collect::<Vec<_>>()
	};
	let silent = HashSet::from([Uuid::from_u128(8), Uuid::from_u128(6)]);
	let mut scope = Fixture {
		history: VecDeque::from([rows(&[9, 8, 7, 6, 5]), rows(&[6, 5, 4])]),
		silent,
		..Default::default()
	};
	let request = |before| HistoryRequest { before, limit: 2 };
	// Act
	let first = history(&mut scope, thread(), request(None)).await.unwrap();
	let second = history(&mut scope, thread(), request(first.next_before))
		.await
		.unwrap();
	// Assert: 8 on the first page, 6 on the second, never 6 twice.
	assert_eq!(first.next_before, Some(Uuid::from_u128(7)));
	assert_eq!(first.unconfirmed.iter().map(|e| e.count).sum::<u64>(), 1);
	assert_eq!(second.unconfirmed.iter().map(|e| e.count).sum::<u64>(), 1);
}
#[rstest]
#[tokio::test]
async fn cited_versions_are_recorded_before_attachments() {
	let citations = [
		CitedFileVersion {
			area_id: Uuid::from_u128(20),
			file_id: Uuid::from_u128(21),
			run_id: None,
		},
		CitedFileVersion {
			area_id: Uuid::from_u128(20),
			file_id: Uuid::from_u128(22),
			run_id: None,
		},
	];
	let mut scope = Fixture::default();
	let result = post(
		&mut scope,
		thread(),
		MessageSubmission {
			content: "correct the page",
			idempotency_key: Uuid::from_u128(100),
			attachment_ids: &[],
			citations: &citations,
		},
	)
	.await
	.unwrap();
	assert_eq!(result.citations.len(), 2);
	assert_eq!(result.citations[0].file_id, citations[0].file_id);
	assert_eq!(
		scope.calls,
		vec!["message.insert", "message.context", "citations.record"]
	);
}

#[rstest]
#[tokio::test]
async fn a_denied_citation_stops_before_any_attachment_write() {
	let citations = [CitedFileVersion {
		area_id: Uuid::from_u128(20),
		file_id: Uuid::from_u128(21),
		run_id: None,
	}];
	let mut scope = Fixture {
		denied: Some("citations.record"),
		links: vec![AttachmentLink {
			attachment: metadata(10),
			message_id: None,
		}],
		..Default::default()
	};
	let result = post(
		&mut scope,
		thread(),
		MessageSubmission {
			content: "cite",
			idempotency_key: Uuid::from_u128(100),
			attachment_ids: &[Uuid::from_u128(10)],
			citations: &citations,
		},
	)
	.await;
	assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	assert_eq!(
		scope.calls,
		vec!["message.insert", "message.context", "citations.record"]
	);
	assert!(scope.bind_order.is_empty());
}

fn image_link(id: u128) -> AttachmentLink {
	let mut attachment = metadata(id);
	attachment.media_type = "image/png".into();
	attachment.filename = format!("{id}.png");
	AttachmentLink {
		attachment,
		message_id: None,
	}
}

#[rstest]
#[tokio::test]
async fn posting_an_image_enters_it_into_the_index_with_its_message() {
	// Arrange
	let ids = [Uuid::from_u128(10), Uuid::from_u128(11)];
	let mut text = metadata(11);
	text.id = Uuid::from_u128(11);
	let mut scope = Fixture {
		links: vec![
			image_link(10),
			AttachmentLink {
				attachment: text,
				message_id: None,
			},
		],
		..Default::default()
	};

	// Act
	post(&mut scope, thread(), submission(&ids)).await.unwrap();

	// Assert
	assert_eq!(scope.indexed, vec![(Uuid::from_u128(2), ids.to_vec())]);
	let bound = scope
		.calls
		.iter()
		.rposition(|call| call == "attachment.bind");
	let indexed = scope
		.calls
		.iter()
		.position(|call| call == "attachment.index");
	assert!(bound < indexed, "{:?}", scope.calls);
}

#[rstest]
#[tokio::test]
async fn posting_without_an_image_leaves_the_index_alone() {
	// Arrange
	let ids = [Uuid::from_u128(10)];
	let mut scope = Fixture {
		links: vec![AttachmentLink {
			attachment: metadata(10),
			message_id: None,
		}],
		..Default::default()
	};

	// Act
	post(&mut scope, thread(), submission(&ids)).await.unwrap();

	// Assert
	assert!(scope.indexed.is_empty());
	assert!(!scope.calls.contains(&"attachment.index".to_owned()));
}

fn image_state() -> AttachmentState {
	let mut state = attachment(Uuid::from_u128(100));
	state.media_type = "image/png".into();
	state
}

#[rstest]
#[tokio::test]
async fn only_the_writer_describes_an_image() {
	// Arrange
	let mut scope = Fixture {
		stored: Some(image_state()),
		..Default::default()
	};

	// Act
	let described = describe(&mut scope, thread(), Uuid::from_u128(10), "A red bicycle")
		.await
		.unwrap();

	// Assert
	assert_eq!(described.description.as_deref(), Some("A red bicycle"));
	assert_eq!(scope.described.as_deref(), Some("A red bicycle"));
	assert_eq!(
		scope.calls,
		vec!["attachment.read", "message.read", "attachment.describe"]
	);
}

#[rstest]
#[tokio::test]
async fn someone_else_cannot_describe_the_image() {
	// Arrange
	let mut state = image_state();
	state.uploaded_by = "someone else".into();
	let mut scope = Fixture {
		stored: Some(state),
		..Default::default()
	};

	// Act
	let result = describe(&mut scope, thread(), Uuid::from_u128(10), "A red bicycle").await;

	// Assert
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(scope.described.is_none());
}

#[rstest]
#[case("text/plain", "A note")]
#[case("image/png", " ")]
#[tokio::test]
async fn a_description_needs_an_image_and_words(#[case] media_type: &str, #[case] text: &str) {
	// Arrange
	let mut state = image_state();
	state.media_type = media_type.into();
	let mut scope = Fixture {
		stored: Some(state),
		..Default::default()
	};

	// Act
	let result = describe(&mut scope, thread(), Uuid::from_u128(10), text).await;

	// Assert
	assert!(
		matches!(result, Err(Error::Domain(_) | Error::Invalid(_))),
		"{result:?}"
	);
	assert!(scope.described.is_none());
}

#[rstest]
#[tokio::test]
async fn an_uploader_describes_an_image_before_posting_it() {
	// Arrange
	let mut state = image_state();
	state.message_id = None;
	let mut scope = Fixture {
		stored: Some(state),
		..Default::default()
	};

	// Act
	let described = describe(&mut scope, thread(), Uuid::from_u128(10), "A red bicycle")
		.await
		.unwrap();

	// Assert
	assert_eq!(described.description.as_deref(), Some("A red bicycle"));
	assert_eq!(scope.calls, vec!["attachment.read", "attachment.describe"]);
}

#[rstest]
#[tokio::test]
async fn an_unposted_upload_of_someone_else_is_not_found() {
	// Arrange
	let mut state = image_state();
	state.message_id = None;
	state.uploaded_by = "someone else".into();
	let mut scope = Fixture {
		stored: Some(state),
		..Default::default()
	};

	// Act
	let result = describe(&mut scope, thread(), Uuid::from_u128(10), "A red bicycle").await;

	// Assert
	assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
	assert!(scope.described.is_none());
}

/// ADR 0168: a finished upload is attached by its stored object; a replay is
/// recognised by its digest, without reading the bytes back.
#[rstest]
#[tokio::test]
async fn a_stored_upload_replay_compares_its_digest_without_reading_bytes() {
	let key = Uuid::from_u128(100);
	let mut scope = Fixture {
		stored: Some(attachment(key)),
		..Default::default()
	};
	let input = || AttachmentUpload {
		filename: "10.txt",
		media_type: "text/plain",
		idempotency_key: key,
		measurements: MediaMeasurements::default(),
		description: None,
	};
	let digest = format!("{:x}", Sha256::digest(b"x"));
	let same = upload_stored(
		&mut scope,
		thread(),
		input(),
		&digest,
		Uuid::from_u128(5),
		1,
	)
	.await
	.unwrap();
	assert_eq!(same.id, Uuid::from_u128(10));
	assert_eq!(
		scope.calls,
		vec!["attachment.insert", "attachment.existing"]
	);

	let changed = upload_stored(
		&mut scope,
		thread(),
		input(),
		&"0".repeat(64),
		Uuid::nil(),
		1,
	)
	.await;
	assert!(
		matches!(changed, Err(Error::Conflict(ref value)) if value == "attachment idempotency key was reused with different content or metadata")
	);
	let empty = upload_stored(&mut scope, thread(), input(), &digest, Uuid::nil(), 0).await;
	assert!(
		matches!(empty, Err(Error::Invalid(ref value)) if value == "attachment must not be empty")
	);
}
