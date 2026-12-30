use super::*;

fn part(message: Uuid, whole: &[u8], offset: usize, end: usize) -> Value {
	use crate::apps::identity::serializers::remote_execution_commands::AttachmentResponse;
	use base64::Engine as _;
	let response = crate::http::json(Ok(AttachmentResponse {
		filename: "a.png".into(),
		media_type: "image/png".into(),
		message_id: message,
		size_bytes: whole.len() as i64,
		sha256: crate::apps::execution::repositories::capability_objects::digest(whole),
		offset: offset as u64,
		content_base64: base64::engine::general_purpose::STANDARD.encode(&whole[offset..end]),
		next_offset: (end < whole.len()).then_some(end as u64),
	}))
	.unwrap();
	assert_eq!(response.status, reinhardt::StatusCode::OK);
	serde_json::from_slice(&response.body).unwrap()
}

#[test]
fn remote_attachment_joins_its_parts_and_checks_the_whole() {
	// Arrange: an attachment sent in two parts (#1168 decision 13).
	let message = Uuid::from_u128(7);
	let whole: Vec<u8> = (0..MIN_ATTACHMENT_PART + 9)
		.map(|index| index as u8)
		.collect();
	let digest = crate::apps::execution::repositories::capability_objects::digest(&whole);
	let cut = MIN_ATTACHMENT_PART;
	// Act
	let parts = vec![
		decode_attachment_part(part(message, &whole, 0, cut), message, 0).unwrap(),
		decode_attachment_part(part(message, &whole, cut, whole.len()), message, cut as u64)
			.unwrap(),
	];
	// Assert
	assert_eq!(parts[0].next_offset, Some(cut as u64));
	assert_eq!(parts[1].next_offset, None);
	assert_eq!(join_attachment_parts(parts, &digest).unwrap().2, whole);
}

#[test]
fn an_attachment_availability_check_reads_an_empty_final_part() {
	let message = Uuid::from_u128(7);
	let whole = b"immutable";
	let end = whole.len();
	let reply = part(message, whole, end, end);
	let probe = decode_attachment_part(reply.clone(), message, end as u64).unwrap();
	assert!(probe.bytes.is_empty());
	assert_eq!(probe.next_offset, None);
	assert_eq!(probe.size, end as u64);
	let mut invalid = reply;
	invalid["offset"] = json!(u64::MAX);
	invalid["content_base64"] = json!("eA==");
	assert!(matches!(
		decode_attachment_part(invalid, message, u64::MAX),
		Err(Error::Conflict(_))
	));
}

#[test]
fn a_short_part_before_the_last_is_refused() {
	// Tiny parts would turn one attachment into unbounded requests.
	let message = Uuid::from_u128(7);
	let whole = vec![1_u8; MIN_ATTACHMENT_PART + 9];
	assert!(matches!(
		decode_attachment_part(part(message, &whole, 0, 9), message, 0),
		Err(Error::Conflict(_))
	));
}

#[test]
fn remote_attachment_rejects_changed_bytes_size_digest_offset_and_message() {
	let message = Uuid::from_u128(7);
	let whole = b"immutable";
	let digest = crate::apps::execution::repositories::capability_objects::digest(whole);
	let valid = part(message, whole, 0, whole.len());
	for (field, value) in [
		("size_bytes", json!(1)),
		("message_id", json!(Uuid::nil())),
		("offset", json!(3)),
		("next_offset", json!(4)),
	] {
		let mut changed = valid.clone();
		changed[field] = value;
		assert!(
			matches!(
				decode_attachment_part(changed, message, 0),
				Err(Error::Conflict(_))
			),
			"{field}"
		);
	}
	for (field, value) in [
		("sha256", json!("wrong")),
		("content_base64", json!("eA==")),
	] {
		let mut changed = valid.clone();
		changed[field] = value;
		let joined = decode_attachment_part(changed, message, 0)
			.and_then(|part| join_attachment_parts(vec![part], &digest));
		assert!(matches!(joined, Err(Error::Conflict(_))), "{field}");
	}
}

#[rstest::rstest]
fn child_task_summary_is_independent_of_child_payload_sizes() {
	let mut summary = ChildTaskSummary {
		has_pending: false,
		has_failed: false,
		..Default::default()
	};
	for status in [
		crate::domain::TaskStatus::Running,
		crate::domain::TaskStatus::Failed,
	] {
		summary.include_status(status);
	}
	assert!(summary.has_pending && summary.has_failed);
	assert!(serde_json::to_vec(&summary).unwrap().len() < 4096);
}
