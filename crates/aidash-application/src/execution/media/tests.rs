use super::*;
use crate::ports::execution::media::MediaAttachment;
use aidash_domain::ForbiddenReason;
use aidash_domain::media::ModelMedia;
use aidash_domain::model::MediaRouteEvidence;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use rstest::{fixture, rstest};
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
fn attachment(filename: &str, media_type: &str, content: Vec<u8>) -> MediaAttachment {
	MediaAttachment {
		id: id(99),
		filename: filename.into(),
		media_type: media_type.into(),
		sha256: format!("{:x}", Sha256::digest(&content)),
		size_bytes: content.len() as i64,
		content,
	}
}
fn image() -> MediaAttachment {
	attachment(
		"saved.png",
		"image/png",
		b"\x89PNG\r\n\x1a\nfixture".to_vec(),
	)
}
fn audio() -> MediaAttachment {
	attachment("saved.mp3", "audio/mpeg", b"ID3fixture".to_vec())
}
fn routes(formats: Vec<String>) -> MediaRouteEvidence {
	MediaRouteEvidence {
		compression_opt_out: None,
		tag: "approved-route".into(),
		formats,
		source: "saved evidence".into(),
		verified_at: Utc::now() - Duration::hours(1),
		expires_at: Utc::now() + Duration::hours(1),
	}
}
#[fixture]
fn model() -> ModelConfig {
	ModelConfig {
		provider: "openrouter".into(),
		model_id: "saved-model".into(),
		endpoint: "https://provider.example/api".into(),
		provider_credential: None,
		plan_connection: None,
		wire_api: None,
		request_timeout_secs: None,
		streaming: None,
		stream_stall_timeout_secs: None,
		reasoning_effort: None,
		context_window: 128000,
		compaction_threshold: None,
		provider_max_output_tokens: Some(8192),
		max_images_per_request: None,
		modalities: vec!["text".into(), "image".into(), "audio".into()],
		media_routes: vec![routes(vec!["image/png".into(), "mp3".into()])],
		provider_route: None,
		cost: json!({}),
		cache_mode: None,

		reasoning_passback: None,
		model_family: None,
	}
}

#[rstest]
fn attachment_selection_checks_modality_routes_and_wav_fallback(mut model: ModelConfig) {
	assert!(!thread_attachment_wav(&model, "image/png").unwrap());
	model.media_routes = vec![routes(vec!["wav".into()])];
	assert!(thread_attachment_wav(&model, "audio/mpeg").unwrap());
	model.media_routes[0].expires_at = Utc::now() - Duration::seconds(1);
	assert!(
		matches!(thread_attachment_wav(&model, "audio/mpeg"), Err(Error::Invalid(message)) if message.contains("audio/mpeg") && message.contains("current route"))
	);
	model.modalities = vec!["text".into()];
	let error = thread_attachment_wav(&model, "audio/ogg").unwrap_err();
	assert!(
		matches!(error, Error::Invalid(message) if message == "this model cannot read audio/ogg through any current route")
	);
}

#[rstest]
fn selected_audio_uses_wav_when_only_a_shared_route_accepts_it(mut model: ModelConfig) {
	model.media_routes = vec![
		routes(vec!["mp3".into()]),
		routes(vec!["image/png".into(), "wav".into()]),
	];
	let audio = ModelMedia::ThreadAttachment(aidash_domain::media::ThreadAttachmentSelection {
		attachment_id: id(4),
		message_id: id(5),
		expected_digest: "digest".into(),
		wav: false,
	});
	let image = ModelMedia::ThreadAttachment(aidash_domain::media::ThreadAttachmentSelection {
		attachment_id: id(6),
		message_id: id(5),
		expected_digest: "digest".into(),
		wav: false,
	});
	let audio_parts = vec![
		ContentPart::Text("audio".into()),
		ContentPart::Audio {
			format: "mp3".into(),
			bytes: vec![],
		},
	];
	let image_parts = vec![
		ContentPart::Text("image".into()),
		ContentPart::Image {
			media_type: "image/png".into(),
			bytes: vec![],
		},
	];
	for reversed in [false, true] {
		let selections = if reversed {
			vec![image.clone(), audio.clone()]
		} else {
			vec![audio.clone(), image.clone()]
		};
		let parts = if reversed {
			[image_parts.clone(), audio_parts.clone()].concat()
		} else {
			[audio_parts.clone(), image_parts.clone()].concat()
		};
		let selected = route_selected_renditions(&model, &selections, &parts).unwrap();
		assert!(selected.iter().any(|item| matches!(item, ModelMedia::ThreadAttachment(value) if value.attachment_id == id(4) && value.wav)));
		assert!(selected.iter().any(|item| matches!(item, ModelMedia::ThreadAttachment(value) if value.attachment_id == id(6) && !value.wav)));

		let audio_index = usize::from(reversed);
		let recorded = if reversed {
			&selected[audio_index]
		} else {
			&audio
		};
		let replayed = replay_wav(&model, recorded, &audio_parts, &["image/png"])
			.unwrap_or_else(|| recorded.clone());
		assert_eq!(replayed, selected[audio_index]);
		assert!(replay_wav(&model, &audio, &audio_parts, &[]).is_none());
	}
}
#[derive(Default)]
struct Scope {
	rows: BTreeMap<Uuid, Vec<MediaAttachment>>,
	calls: Vec<(&'static str, Uuid)>,
	denied: Option<Uuid>,
	fail: Option<Uuid>,
	wav_size: Option<usize>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		rows: BTreeMap::from([(id(1), vec![image(), audio()])]),
		..Scope::default()
	}
}
#[async_trait]
impl MediaAttachments for Scope {
	async fn attachments(&mut self, thread: Uuid, message: Uuid) -> Result<Vec<MediaAttachment>> {
		assert_eq!(thread, id(10));
		self.calls.push(("attachments", message));
		if self.fail == Some(message) {
			return Err(Error::Port(Box::new(std::io::Error::other(
				"attachment fault",
			))));
		}
		Ok(self.rows.get(&message).cloned().unwrap_or_default())
	}
	async fn wav_rendition(
		&mut self,
		_thread: Uuid,
		attachment: &MediaAttachment,
	) -> Result<Vec<u8>> {
		self.calls.push(("wav", attachment.id));
		let mut bytes = b"RIFF\x04\0\0\0WAVE".to_vec();
		if let Some(size) = self.wav_size {
			bytes.resize(size, 0);
		}
		Ok(bytes)
	}
}
#[async_trait]
impl AuthorizedMediaScope for Scope {
	async fn authorize_message(&mut self, thread: Uuid, message: Uuid) -> Result<()> {
		assert_eq!(thread, id(10));
		self.calls.push(("authorize", message));
		if self.denied == Some(message) {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
}
fn parts(parts: &[ContentPart]) -> Vec<Value> {
	parts
		.iter()
		.map(|part| match part {
			ContentPart::Text(text) => json!({"text":text}),
			ContentPart::Image { media_type, bytes } => json!({"image":media_type,"bytes":bytes}),
			ContentPart::EncodedImage {
				media_type, base64, ..
			} => json!({"image":media_type,"base64":base64}),
			ContentPart::Audio { format, bytes } => json!({"audio":format,"bytes":bytes}),
			ContentPart::Handle(handle) => json!({
				"handle": handle.sha256,
				"media_type": handle.media_type,
				"size_bytes": handle.size_bytes,
			}),
		})
		.collect()
}
#[rstest]
#[tokio::test]
async fn selected_messages_are_all_authorized_before_ordered_attachment_bytes(
	mut scope: Scope,
	model: ModelConfig,
) {
	scope.rows.insert(id(2), vec![audio()]);
	let output = authorized(&mut scope, id(10), &[(7, id(1)), (9, id(2))], &model)
		.await
		.unwrap();
	assert_eq!(output.through_seq, Some(9));
	assert!(!output.has_more);
	assert_eq!(
		parts(&output.parts),
		vec![
			json!({"text":"Run message 7 attachment: saved.png"}),
			json!({"image":"image/png","bytes":image().content}),
			json!({"text":"Run message 7 attachment: saved.mp3"}),
			json!({"audio":"mp3","bytes":audio().content}),
			json!({"text":"Run message 9 attachment: saved.mp3"}),
			json!({"audio":"mp3","bytes":audio().content})
		]
	);
	assert_eq!(
		scope.calls,
		vec![
			("authorize", id(1)),
			("authorize", id(2)),
			("attachments", id(1)),
			("attachments", id(2))
		]
	);
}
#[rstest]
#[tokio::test]
async fn later_message_denial_prevents_reading_any_attachment_bytes(
	mut scope: Scope,
	model: ModelConfig,
) {
	scope.denied = Some(id(2));
	assert!(matches!(
		authorized(&mut scope, id(10), &[(7, id(1)), (9, id(2))], &model,).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		scope.calls,
		vec![("authorize", id(1)), ("authorize", id(2))]
	);
}
#[rstest]
#[tokio::test]
async fn empty_message_lists_have_no_reads_or_cursor(mut scope: Scope, model: ModelConfig) {
	let output = authorized(&mut scope, id(10), &[], &model).await.unwrap();
	assert!(output.parts.is_empty());
	assert_eq!(output.through_seq, None);
	assert!(!output.has_more);
	assert!(scope.calls.is_empty());
}
#[rstest]
#[tokio::test]
async fn messages_without_media_still_advance_the_last_complete_sequence(
	mut scope: Scope,
	model: ModelConfig,
) {
	scope.rows.clear();
	let output = load(&mut scope, id(10), &[(3, id(1)), (8, id(2))], &model)
		.await
		.unwrap();
	assert!(output.parts.is_empty());
	assert_eq!(output.through_seq, Some(8));
	assert!(!output.has_more);
	assert_eq!(
		scope.calls,
		vec![("attachments", id(1)), ("attachments", id(2))]
	);
}
#[rstest]
#[tokio::test]
async fn a_message_with_more_than_eight_attachments_is_not_refused_beforehand(
	mut scope: Scope,
	model: ModelConfig,
) {
	// #1168 decision 12: no count or size is checked before the provider.
	scope.rows.insert(id(1), vec![image(); 9]);
	let output = load(&mut scope, id(10), &[(1, id(1))], &model)
		.await
		.unwrap();
	assert_eq!(output.parts.len(), 18);
	assert_eq!(output.through_seq, Some(1));
	assert!(!output.has_more);
}
#[rstest]
#[case::length(true)]
#[case::digest(false)]
#[tokio::test]
async fn immutable_attachment_integrity_is_required_even_after_a_complete_message(
	mut scope: Scope,
	model: ModelConfig,
	#[case] length: bool,
) {
	scope.rows.insert(id(1), vec![image()]);
	let mut corrupt = audio();
	if length {
		corrupt.size_bytes += 1;
	} else {
		corrupt.sha256 = "wrong".into();
	}
	scope.rows.insert(id(2), vec![corrupt]);
	let error = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.err()
		.unwrap();
	if length {
		assert!(
			matches!(error,Error::Invalid(ref message) if message=="run media input size changed")
		);
	} else {
		assert!(matches!(error,Error::Conflict(ref message) if message=="OBJECT_INTEGRITY"));
	}
	assert_eq!(scope.calls.last(), Some(&("attachments", id(2))));
}
#[rstest]
#[case::shown(true)]
#[case::not_shown(false)]
#[tokio::test]
async fn a_bad_signature_keeps_the_domain_error(
	mut scope: Scope,
	mut model: ModelConfig,
	#[case] shown: bool,
) {
	if !shown {
		model.modalities = vec!["text".into()];
	}
	scope.rows.insert(
		id(1),
		vec![attachment("saved", "image/png", b"not an image".to_vec())],
	);
	let error = load(&mut scope, id(10), &[(1, id(1))], &model)
		.await
		.err()
		.unwrap();
	assert!(matches!(
		error,
		Error::Domain(aidash_domain::Error::Invalid(_))
	));
}
#[rstest]
#[tokio::test]
async fn first_message_is_delivered_even_without_local_headroom(
	mut scope: Scope,
	model: ModelConfig,
) {
	let batch = load(&mut scope, id(10), &[(1, id(1))], &model)
		.await
		.unwrap();
	assert_eq!(batch.through_seq, Some(1));
	assert!(!batch.has_more);
	assert_eq!(scope.calls, vec![("attachments", id(1))]);
}
#[rstest]
#[tokio::test]
async fn later_message_is_deferred_whole_at_the_registered_image_cap(
	mut scope: Scope,
	mut model: ModelConfig,
) {
	model.max_images_per_request = Some(1);
	scope.rows.insert(id(1), vec![image()]);
	scope.rows.insert(id(2), vec![audio(), image()]);
	let output = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.unwrap();
	assert_eq!(output.through_seq, Some(1));
	assert!(output.has_more);
	assert_eq!(
		parts(&output.parts),
		vec![
			json!({"text":"Run message 1 attachment: saved.png"}),
			json!({"image":"image/png","bytes":image().content})
		]
	);
}
#[rstest]
#[case::absent(false)]
#[case::expired(true)]
#[tokio::test]
async fn first_message_requires_a_current_approved_route(
	mut scope: Scope,
	mut model: ModelConfig,
	#[case] expired: bool,
) {
	if expired {
		model.media_routes[0].expires_at = Utc::now() - Duration::seconds(1);
	} else {
		model.media_routes.clear();
	}
	let error = load(&mut scope, id(10), &[(1, id(1))], &model)
		.await
		.err()
		.unwrap();
	assert!(matches!(error,Error::MediaRouteUnavailable { ref model, .. } if model=="saved-model"));
}
#[rstest]
#[tokio::test]
async fn separate_format_routes_cannot_authorize_one_combined_media_batch(
	mut scope: Scope,
	mut model: ModelConfig,
) {
	scope.rows.insert(id(1), vec![image()]);
	scope.rows.insert(id(2), vec![audio()]);
	model.media_routes = vec![routes(vec!["image/png".into()]), routes(vec!["mp3".into()])];
	let output = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.unwrap();
	assert_eq!(output.through_seq, Some(1));
	assert!(output.has_more);
	assert_eq!(output.parts.len(), 2);
	assert!(matches!(&output.parts[1], ContentPart::Image { .. }));
}
#[rstest]
#[tokio::test]
async fn even_deferred_messages_keep_the_original_authorization_preflight(
	mut scope: Scope,
	mut model: ModelConfig,
) {
	model.max_images_per_request = Some(8);
	scope.rows.insert(id(1), vec![image(); 8]);
	scope.rows.insert(id(2), vec![image()]);
	// The second message exceeds the image count cap, so it waits for the next inference.
	let output = authorized(
		&mut scope,
		id(10),
		&[(1, id(1)), (2, id(2)), (3, id(3))],
		&model,
	)
	.await
	.unwrap();
	assert_eq!(output.through_seq, Some(1));
	assert!(output.has_more);
	assert_eq!(
		scope.calls,
		vec![
			("authorize", id(1)),
			("authorize", id(2)),
			("authorize", id(3)),
			("attachments", id(1)),
			("attachments", id(2))
		]
	);
}
#[rstest]
#[tokio::test]
async fn attachment_read_faults_retain_their_identity_without_partial_output(
	mut scope: Scope,
	model: ModelConfig,
) {
	scope.fail = Some(id(2));
	let Error::Port(error) = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.err()
		.unwrap()
	else {
		panic!("expected adapter fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		"attachment fault"
	);
	assert_eq!(scope.calls.last(), Some(&("attachments", id(2))));
}
use crate::ports::execution::media::SelectedMediaScope;
use aidash_domain::media::{ModelFileSelection as Selection, SelectedFile};

struct FileScope {
	files: Vec<SelectedFile>,
	content: BTreeMap<Uuid, Vec<u8>>,
	calls: Vec<(&'static str, Uuid)>,
	denied: bool,
	read_fault: Option<Uuid>,

	thread_attachments: BTreeMap<Uuid, (String, String, Vec<u8>)>,
}
#[fixture]
fn file_scope() -> FileScope {
	let records = [(id(1), image()), (id(2), audio())];
	FileScope {
		files: records
			.iter()
			.map(|(file_id, media)| SelectedFile {
				file_id: *file_id,
				path: format!("inputs/{}", media.filename),
				digest: media.sha256.clone(),
				size: media.content.len() as u64,
				media_type: media.media_type.clone(),
			})
			.collect(),
		content: records
			.into_iter()
			.map(|(file_id, media)| (file_id, media.content))
			.collect(),
		calls: vec![],
		denied: false,
		read_fault: None,

		thread_attachments: BTreeMap::new(),
	}
}
async fn selected(scope: &mut FileScope, selections: &[ModelMedia]) -> Result<Vec<ContentPart>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::selected(outside, scope, MediaRequest::Selected(selections)).await,
	))
	.await
}

fn selection(scope: &FileScope, file_id: Uuid) -> ModelMedia {
	ModelMedia::File(Selection {
		file_id,
		thread_id: None,
		area_id: None,
		expected_digest: scope
			.files
			.iter()
			.find(|file| file.file_id == file_id)
			.unwrap()
			.digest
			.clone(),
	})
}

#[rstest]
#[tokio::test]
async fn a_legacy_subnode_selection_does_not_open_any_file(mut file_scope: FileScope) {
	let ModelMedia::File(mut selected_file) = selection(&file_scope, id(1)) else {
		unreachable!();
	};
	selected_file.thread_id = Some(id(100));
	selected_file.area_id = Some(id(101));
	assert!(matches!(
		selected(&mut file_scope, &[ModelMedia::File(selected_file)]).await,
		Err(Error::NotFound(_))
	));
	assert!(file_scope.calls.is_empty());
}

#[async_trait]
impl SelectedMediaScope for FileScope {
	async fn current_files(
		&mut self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Vec<SelectedFile>> {
		self.calls.push(("snapshot", Uuid::nil()));
		if self.denied {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(self.files.clone())
		}
	}
	async fn read(&mut self, file: Uuid) -> Result<Vec<u8>> {
		self.calls.push(("read", file));
		if self.read_fault == Some(file) {
			return Err(Error::Port(Box::new(std::io::Error::other(
				"working file fault",
			))));
		}
		Ok(self.content[&file].clone())
	}
	async fn reference_document_readable(
		&mut self,
		_outside: &mut crate::OutsideTx,
		source: &aidash_domain::media::ReferenceDocumentSource,
		digest: &str,
	) -> Result<bool> {
		Ok(source.agent_id == "research"
			&& source.agent_version == "1.0.0"
			&& digest == "b".repeat(64))
	}
	async fn page_image(
		&mut self,
		_selection: &aidash_domain::media::PageImageSelection,
	) -> Result<Vec<u8>> {
		self.calls.push(("page_image", Uuid::nil()));
		Ok(image().content)
	}
	async fn thread_attachment(
		&mut self,
		_outside: &mut crate::OutsideTx,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>> {
		self.calls
			.push(("thread_attachment", selection.attachment_id));
		Ok(self
			.thread_attachments
			.get(&selection.attachment_id)
			.cloned())
	}
}

#[rstest]
#[tokio::test]
async fn selected_files_preserve_input_order_duplicates_labels_and_bytes(
	mut file_scope: FileScope,
) {
	// Arrange: a repeated reference must remain repeated in the model input.
	let selections = [
		selection(&file_scope, id(2)),
		selection(&file_scope, id(1)),
		selection(&file_scope, id(2)),
	];
	// Act.
	let output = selected(&mut file_scope, &selections).await.unwrap();
	// Assert: one authorized snapshot precedes every ordered byte read.
	assert_eq!(
		file_scope.calls,
		vec![
			("snapshot", Uuid::nil()),
			("read", id(2)),
			("read", id(1)),
			("read", id(2))
		]
	);
	assert_eq!(
		parts(&output),
		vec![
			json!({"text":"Selected file: inputs/saved.mp3"}),
			json!({"audio":"mp3","bytes":audio().content}),
			json!({"text":"Selected file: inputs/saved.png"}),
			json!({"image":"image/png","bytes":image().content}),
			json!({"text":"Selected file: inputs/saved.mp3"}),
			json!({"audio":"mp3","bytes":audio().content}),
		]
	);
}
#[rstest]
#[tokio::test]
async fn selected_empty_inputs_still_require_the_current_file_authority(mut file_scope: FileScope) {
	let output = selected(&mut file_scope, &[]).await.unwrap();
	assert!(output.is_empty());
	assert_eq!(file_scope.calls, vec![("snapshot", Uuid::nil())]);
}
#[rstest]
#[tokio::test]
async fn selected_denial_never_reads_file_bytes(mut file_scope: FileScope) {
	let selections = [selection(&file_scope, id(1))];
	file_scope.denied = true;
	assert!(matches!(
		selected(&mut file_scope, &selections).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(file_scope.calls, vec![("snapshot", Uuid::nil())]);
}
#[rstest]
#[case::first(false)]
#[case::after_valid_reference(true)]
#[tokio::test]
async fn selected_missing_file_keeps_order_and_the_original_not_found(
	mut file_scope: FileScope,
	#[case] after_valid: bool,
) {
	let mut selections = vec![];
	if after_valid {
		selections.push(selection(&file_scope, id(1)));
	}
	selections.push(ModelMedia::File(Selection {
		file_id: id(99),
		thread_id: None,
		area_id: None,
		expected_digest: "unavailable".into(),
	}));
	let error = selected(&mut file_scope, &selections).await.err().unwrap();
	assert!(matches!(error,Error::NotFound(ref message) if message == "file unavailable"));
	let mut expected = vec![("snapshot", Uuid::nil())];
	if after_valid {
		expected.push(("read", id(1)));
	}
	assert_eq!(file_scope.calls, expected);
}
#[rstest]
#[case::first(false)]
#[case::after_valid_reference(true)]
#[tokio::test]
async fn selected_changed_digest_is_rejected_before_reading_that_file(
	mut file_scope: FileScope,
	#[case] after_valid: bool,
) {
	let mut selections = vec![];
	if after_valid {
		selections.push(selection(&file_scope, id(1)));
	}
	selections.push(ModelMedia::File(Selection {
		file_id: id(2),
		thread_id: None,
		area_id: None,
		expected_digest: "stale digest".into(),
	}));
	let error = selected(&mut file_scope, &selections).await.err().unwrap();
	assert!(matches!(error,Error::Conflict(ref message) if message == "FILE_CHANGED"));
	let mut expected = vec![("snapshot", Uuid::nil())];
	if after_valid {
		expected.push(("read", id(1)));
	}
	assert_eq!(file_scope.calls, expected);
}
#[rstest]
#[tokio::test]
async fn selected_exact_byte_limit_is_inclusive(mut file_scope: FileScope) {
	let mut bytes = vec![0; 8 * 1024 * 1024];
	bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
	file_scope.files[0].size = bytes.len() as u64;
	file_scope.files[0].digest = format!("{:x}", Sha256::digest(&bytes));
	file_scope.content.insert(id(1), bytes.clone());
	let selections = [selection(&file_scope, id(1))];
	let output = selected(&mut file_scope, &selections).await.unwrap();
	assert!(
		matches!(&output[1],ContentPart::Image{media_type,bytes:actual} if media_type=="image/png" && actual==&bytes)
	);
	assert_eq!(
		file_scope.calls,
		vec![("snapshot", Uuid::nil()), ("read", id(1))]
	);
}
#[rstest]
#[tokio::test]
async fn selected_duplicate_metadata_uses_the_first_matching_saved_file(mut file_scope: FileScope) {
	let mut duplicate = file_scope.files[0].clone();
	duplicate.digest = "later duplicate digest".into();
	file_scope.files.push(duplicate);
	let selections = [ModelMedia::File(Selection {
		file_id: id(1),
		thread_id: None,
		area_id: None,
		expected_digest: "later duplicate digest".into(),
	})];
	assert!(
		matches!(selected(&mut file_scope,&selections).await,Err(Error::Conflict(ref message)) if message == "FILE_CHANGED")
	);
	assert_eq!(file_scope.calls, vec![("snapshot", Uuid::nil())]);
}
#[rstest]
#[tokio::test]
async fn selected_read_faults_keep_the_adapter_error_identity(mut file_scope: FileScope) {
	let selections = [selection(&file_scope, id(1)), selection(&file_scope, id(2))];
	file_scope.read_fault = Some(id(2));
	let Error::Port(error) = selected(&mut file_scope, &selections).await.err().unwrap() else {
		panic!("expected working file fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		"working file fault"
	);
	assert_eq!(
		file_scope.calls,
		vec![("snapshot", Uuid::nil()), ("read", id(1)), ("read", id(2))]
	);
}
#[rstest]
#[case::unsupported(true)]
#[case::invalid_signature(false)]
#[tokio::test]
async fn selected_media_rejection_keeps_the_domain_error(
	mut file_scope: FileScope,
	#[case] unsupported: bool,
) {
	let selections = [selection(&file_scope, id(1))];
	if unsupported {
		file_scope.files[0].media_type = "image/unsupported".into();
	} else {
		file_scope.content.insert(id(1), b"not an image".to_vec());
	}
	assert!(matches!(
		selected(&mut file_scope, &selections).await,
		Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	assert_eq!(
		file_scope.calls,
		vec![("snapshot", Uuid::nil()), ("read", id(1))]
	);
}

/// A 1x1 grayscale PNG.
const PIXEL: [u8; 67] = [
	137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0,
	0, 0, 58, 126, 155, 85, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 104, 0, 0, 0, 130, 0, 129,
	119, 205, 114, 182, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[rstest]
#[case::chat(false)]
#[case::plan(true)]
#[tokio::test]
async fn human_attachments_defer_at_whole_message_boundaries_for_image_caps(
	mut model: ModelConfig,
	#[case] plan: bool,
) {
	model.max_images_per_request = Some(4);
	if plan {
		model.plan_connection = Some("chatgpt".into());
	}
	let attachment = attachment(&"\"".repeat(255), "image/png", PIXEL.to_vec());
	let mut scope = Scope {
		rows: BTreeMap::from([
			(id(1), vec![attachment.clone(); 4]),
			(id(2), vec![attachment; 4]),
		]),
		..Default::default()
	};
	let batch = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.unwrap();
	assert_eq!(batch.through_seq, Some(1));
	assert!(batch.has_more);
	// Inspect the actual provider input, independently of the batching probe.
	let request = ModelRequest {
		context: aidash_domain::provider::ModelContext::Native(
			aidash_domain::projection::native::native_context(&Default::default(), &Value::Null),
		),
		media_anchors: Default::default(),
		content_parts: batch.parts,
		..Default::default()
	};
	let body = if plan {
		aidash_domain::provider::responses::encoded_input_body(&request).unwrap()
	} else {
		request.input_body()
	};
	assert_eq!(request.content_parts.len(), 8);
	assert_eq!(body.to_string().matches("data:image/png").count(), 4);
}

#[rstest]
#[tokio::test]
async fn chooses_a_common_route_and_only_renders_when_needed(
	mut scope: Scope,
	mut model: ModelConfig,
) {
	model.media_routes = vec![routes(vec!["image/png".into(), "wav".into()])];
	let batch = load(&mut scope, id(10), &[(7, id(1))], &model)
		.await
		.unwrap();
	assert_eq!(parts(&batch.parts)[3]["audio"], "wav");
	assert_eq!(
		scope
			.calls
			.iter()
			.filter(|(action, _)| *action == "wav")
			.count(),
		1
	);
	model.media_routes = vec![routes(vec!["image/png".into(), "wav".into(), "mp3".into()])];
	scope.calls.clear();
	let batch = load(&mut scope, id(10), &[(7, id(1))], &model)
		.await
		.unwrap();
	assert_eq!(parts(&batch.parts)[3]["audio"], "mp3");
	assert!(!scope.calls.iter().any(|(action, _)| *action == "wav"));
}

#[rstest]
#[tokio::test]
async fn does_not_combine_individually_supported_formats_from_different_routes(
	mut scope: Scope,
	mut model: ModelConfig,
) {
	model.media_routes = vec![routes(vec!["image/png".into()]), routes(vec!["wav".into()])];
	let batch = load(&mut scope, id(10), &[(7, id(1))], &model)
		.await
		.unwrap();
	// One route takes the image. The audio, which only the other takes, is
	// named without its content.
	let [ContentPart::Text(_), shown, ContentPart::Text(_)] = &batch.parts[..] else {
		panic!("{:?}", parts(&batch.parts));
	};
	assert!(!matches!(
		shown,
		ContentPart::Text(_) | ContentPart::Audio { .. }
	));
	assert!(!scope.calls.iter().any(|(action, _)| *action == "wav"));
}

#[rstest]
#[tokio::test]
async fn a_rendition_over_8_mib_meets_no_byte_cap(mut scope: Scope, mut model: ModelConfig) {
	// Only the provider can reject this rendition for its payload size.
	model.media_routes = vec![routes(vec!["image/png".into(), "wav".into()])];
	scope.wav_size = Some(8 * 1024 * 1024 + 1);
	let result = load(&mut scope, id(10), &[(7, id(1))], &model).await;
	assert!(
		!matches!(&result, Err(Error::Invalid(message)) if message.contains("byte limit")),
		"{:?}",
		result.as_ref().err()
	);
}

#[rstest]
#[tokio::test]
async fn selected_thread_attachment_reaches_model_input(mut file_scope: FileScope) {
	file_scope.thread_attachments.insert(
		id(99),
		("picture.png".into(), "image/png".into(), image().content),
	);
	let selection = ModelMedia::ThreadAttachment(aidash_domain::media::ThreadAttachmentSelection {
		attachment_id: id(99),
		message_id: id(33),
		expected_digest: "digest".into(),
		wav: false,
	});
	let output = selected(&mut file_scope, &[selection]).await.unwrap();
	assert_eq!(
		parts(&output),
		vec![
			json!({"text":"Selected Thread Attachment: picture.png"}),
			json!({"image":"image/png", "bytes":image().content})
		]
	);
}

#[rstest]
#[tokio::test]
async fn deleted_thread_attachment_yields_unavailable_notice(mut file_scope: FileScope) {
	let selection = ModelMedia::ThreadAttachment(aidash_domain::media::ThreadAttachmentSelection {
		attachment_id: id(99),
		message_id: id(33),
		expected_digest: "digest".into(),
		wav: false,
	});
	let result = selected(&mut file_scope, &[selection]).await.unwrap();
	assert!(
		matches!(&result[..], [ContentPart::Text(notice)] if notice.contains("Thread Attachment unavailable") && notice.contains(&id(99).to_string()))
	);
	assert_eq!(file_scope.calls, vec![("thread_attachment", id(99))]);
}

#[rstest]
fn a_text_only_model_gets_the_description_of_an_image_not_an_error(mut model: ModelConfig) {
	// Arrange
	let reader = model.clone();
	model.modalities = vec!["text".into()];

	// Act
	let text_only = describes_instead(&model, "image/png");
	let image_capable = describes_instead(&reader, "image/png");
	let audio = describes_instead(&model, "audio/mpeg");

	// Assert
	assert!(text_only);
	assert!(!image_capable);
	assert!(!audio, "audio keeps its explicit tool error");
}

fn page(source_digest: String) -> ModelMedia {
	ModelMedia::PageImage(aidash_domain::media::PageImageSelection {
		visual: None,
		page_image: "c".repeat(64),
		page: 3,
		origin: aidash_domain::media::PageImageOrigin::Reference {
			path: "references/book.pdf".into(),
		},
		source_digest,
	})
}

#[rstest]
#[tokio::test]
async fn a_page_image_of_a_bound_reference_is_sent_as_a_labelled_png(mut file_scope: FileScope) {
	let source = file_scope.files[0].digest.clone();
	file_scope.files[0].path = "references/book.pdf".into();
	let output = selected(&mut file_scope, &[page(source)]).await.unwrap();
	assert_eq!(
		parts(&output),
		vec![
			json!({"text":"Page 3 of references/book.pdf (drawn at 150 dpi)"}),
			json!({"image":"image/png","bytes":image().content}),
		]
	);
}

#[rstest]
#[tokio::test]
async fn a_reference_document_page_is_sent_only_to_runs_of_its_agent_version(
	mut file_scope: FileScope,
) {
	let ModelMedia::PageImage(mut page) = page("b".repeat(64)) else {
		unreachable!()
	};
	page.origin = aidash_domain::media::PageImageOrigin::ReferenceDocument {
		path: "references/book.pdf".into(),
		source: aidash_domain::media::ReferenceDocumentSource {
			agent_id: "other".into(),
			agent_version: "1.0.0".into(),
		},
	};
	let error = selected(&mut file_scope, &[ModelMedia::PageImage(page.clone())])
		.await
		.unwrap_err();
	assert!(matches!(error, Error::NotFound(_)), "{error:?}");
	page.origin = aidash_domain::media::PageImageOrigin::ReferenceDocument {
		path: "references/book.pdf".into(),
		source: aidash_domain::media::ReferenceDocumentSource {
			agent_id: "research".into(),
			agent_version: "1.0.0".into(),
		},
	};
	// The right Agent version, but a page of an original none of its
	// Reference Documents has.
	let mut foreign = page.clone();
	foreign.source_digest = "e".repeat(64);
	let error = selected(&mut file_scope, &[ModelMedia::PageImage(foreign)])
		.await
		.unwrap_err();
	assert!(matches!(error, Error::NotFound(_)), "{error:?}");
	assert_eq!(
		selected(&mut file_scope, &[ModelMedia::PageImage(page)])
			.await
			.unwrap()
			.len(),
		2
	);
}

#[rstest]
#[tokio::test]
async fn a_page_image_whose_reference_is_no_longer_bound_is_not_sent(mut file_scope: FileScope) {
	let error = selected(&mut file_scope, &[page("d".repeat(64))])
		.await
		.unwrap_err();
	assert!(matches!(error, Error::NotFound(_)), "{error:?}");
	assert!(
		!file_scope
			.calls
			.iter()
			.any(|(call, _)| *call == "page_image")
	);
}
#[test]
fn conversion_plans_choose_among_formats_not_files() {
	// Seventy files of one format and one of another give four plans, not 2^71.
	let formats = std::iter::repeat_n("audio/mpeg", 70).chain(std::iter::once("audio/ogg"));
	let plans = conversion_plans(formats).unwrap();
	assert_eq!(plans.len(), 4);
	assert!(plans[0].is_empty());
	assert_eq!(plans[1], std::collections::BTreeSet::from(["audio/ogg"]));
	assert_eq!(
		plans[3],
		std::collections::BTreeSet::from(["audio/mpeg", "audio/ogg"])
	);
}

#[rstest]
#[tokio::test]
async fn per_step_media_memory_bytes_cap_is_retired_under_streaming_handles(
	mut file_scope: FileScope,
) {
	// Arrange: a file declared larger than the retired 256 MiB per-step limit.
	file_scope.files[0].size = 256 * 1024 * 1024 + 1;
	let selections = [selection(&file_scope, id(1))];

	// Act: per-step MEDIA_MEMORY_BYTES is retired by ADR 0246.
	let parts = selected(&mut file_scope, &selections).await.unwrap();

	// Assert: selection succeeds without MEDIA_MEMORY refusal.
	assert_eq!(parts.len(), 2);
}

#[rstest]
#[tokio::test]
async fn registered_image_cap_defers_whole_run_messages(mut scope: Scope, mut model: ModelConfig) {
	model.max_images_per_request = Some(1);
	scope.rows.insert(id(2), vec![image()]);
	let batch = load(&mut scope, id(10), &[(1, id(1)), (2, id(2))], &model)
		.await
		.unwrap();
	assert_eq!(batch.through_seq, Some(1));
	assert!(batch.has_more);
	assert_eq!(batch.references.len(), 2);
	for (seq, reference) in &batch.references {
		assert_eq!(*seq, 1);
		assert!(matches!(
			&reference.selection,
			ModelMedia::ThreadAttachment(selection) if selection.message_id == id(1)
		));
	}
	assert_eq!(batch.parts.iter().filter(|part| part.is_image()).count(), 1);
}

/// How the metadata path finds an attachment's bytes.
#[derive(Clone, Copy, PartialEq)]
enum Held {
	/// In the row, which gives their first bytes.
	Inline,
	/// In the blob store, which is read once the batch is resolved.
	Stored,
}
/// The same attachments through the metadata path, which reads no content.
struct Metas(Scope, Held);
#[async_trait]
impl MediaAttachments for Metas {
	async fn attachments(&mut self, _: Uuid, _: Uuid) -> Result<Vec<MediaAttachment>> {
		panic!("the metadata path reads no attachment content")
	}
	async fn attachment_metas(
		&mut self,
		thread: Uuid,
		message: Uuid,
	) -> Result<Option<Vec<crate::ports::execution::media::MediaAttachmentMeta>>> {
		let rows = self.0.attachments(thread, message).await?;
		let held = self.1;
		Ok(Some(
			rows.into_iter()
				.map(|file| crate::ports::execution::media::MediaAttachmentMeta {
					id: file.id,
					filename: file.filename,
					media_type: file.media_type,
					sha256: file.sha256,
					size_bytes: file.size_bytes,
					header: (held == Held::Inline)
						.then(|| file.content.into_iter().take(12).collect()),
					source: aidash_domain::media::MediaSource::LegacyInlineAttachment {
						attachment_id: file.id,
						message_id: message,
					},
				})
				.collect(),
		))
	}
	async fn wav_rendition(&mut self, _: Uuid, _: &MediaAttachment) -> Result<Vec<u8>> {
		panic!("nothing here converts")
	}
}

#[derive(Clone, Copy)]
enum Reads {
	/// The model reads text alone.
	Text,
	/// Its one route takes audio alone.
	AudioRoute,
	/// Each route takes one of the two formats.
	SeparateRoutes,
	/// One route takes both.
	Both,
}

/// Every attachment the model is not shown becomes a reference after the
/// media, the message is delivered, and what a route takes is still shown.
/// Each media reference keeps its own label and content (#1443).
#[rstest]
#[case::text(Reads::Text, &[])]
#[case::audio_route(Reads::AudioRoute, &["saved.mp3"])]
#[case::separate_routes(Reads::SeparateRoutes, &["saved.png"])]
#[case::both(Reads::Both, &["saved.png", "saved.mp3"])]
#[tokio::test]
async fn what_the_model_is_not_shown_is_referenced_after_the_media(
	mut scope: Scope,
	mut model: ModelConfig,
	#[case] reads: Reads,
	#[case] shown: &[&str],
	#[values(None, Some(Held::Inline), Some(Held::Stored))] handles: Option<Held>,
) {
	match reads {
		Reads::Text => {
			model.modalities = vec!["text".into()];
			model.media_routes.clear();
		}
		Reads::AudioRoute => model.media_routes = vec![routes(vec!["mp3".into()])],
		Reads::SeparateRoutes => {
			model.media_routes = vec![routes(vec!["image/png".into()]), routes(vec!["mp3".into()])];
		}
		Reads::Both => {}
	}
	let document = |name: &str, media_type: &str| attachment(name, media_type, b"{}".to_vec());
	scope.rows.insert(
		id(1),
		vec![
			document("manifest.json", "application/json"),
			document("drawing.svg", "image/svg+xml"),
			image(),
			audio(),
		],
	);
	scope.rows.insert(
		id(2),
		vec![document("late.bin", "application/octet-stream")],
	);
	let messages = [(7, id(1)), (9, id(2))];
	let output = if let Some(held) = handles {
		load(&mut Metas(scope, held), id(10), &messages, &model).await
	} else {
		load(&mut scope, id(10), &messages, &model).await
	}
	.unwrap();
	assert_eq!(output.through_seq, Some(9));
	assert!(!output.has_more);
	assert_eq!(output.references.len(), shown.len());
	// Stored media the model is not shown still has its first bytes checked;
	// a file that is no media has no signature to check.
	let withheld: Vec<_> = output
		.withheld
		.iter()
		.map(|handle| handle.media_type.as_str())
		.collect();
	let unchecked: Vec<_> = [("saved.png", "image/png"), ("saved.mp3", "audio/mpeg")]
		.into_iter()
		.filter(|(name, _)| handles == Some(Held::Stored) && !shown.contains(name))
		.map(|(_, media_type)| media_type)
		.collect();
	assert_eq!(withheld, unchecked);
	let (media, notices) = output.parts.split_at(shown.len() * 2);
	for ((pair, (_, reference)), name) in media.chunks(2).zip(&output.references).zip(shown) {
		assert_eq!(reference.name, *name);
		assert!(
			matches!(&pair[0], ContentPart::Text(label) if *label == format!("Run message 7 attachment: {name}"))
		);
		assert!(!matches!(pair[1], ContentPart::Text(_)));
	}
	let notices: Vec<_> = notices
		.iter()
		.map(|part| match part {
			ContentPart::Text(text) => text.as_str(),
			_ => panic!("only references follow the media"),
		})
		.collect();
	let mut expected = vec![(7, "manifest.json"), (7, "drawing.svg")];
	expected.extend(
		["saved.png", "saved.mp3"]
			.into_iter()
			.filter(|name| !shown.contains(name))
			.map(|name| (7, name)),
	);
	expected.push((9, "late.bin"));
	assert_eq!(notices.len(), expected.len());
	for (notice, (seq, name)) in notices.iter().zip(expected) {
		assert!(
			notice.starts_with(&format!("Run message {seq} attachment: {name:?} (")),
			"{notice}"
		);
		assert!(
			notice.contains(&format!("attachment_copy id={}", id(99))),
			"{notice}"
		);
		let described = name.ends_with(".png") || name.ends_with(".svg");
		assert_eq!(
			notice.contains("Image Description"),
			described && matches!(reads, Reads::Text),
			"{notice}"
		);
	}
}
