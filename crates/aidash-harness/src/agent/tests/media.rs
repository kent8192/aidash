use super::*;
use aidash_application::execution::media::route_selected_renditions;
use aidash_domain::{
	media::{MediaReference, ThreadAttachmentSelection},
	projection::native::{native_context, record_evidence_with_media},
};

pub(super) type Resolver = fn(&[ModelMedia]) -> Result<Vec<ContentPart>>;

fn model() -> ModelConfig {
	let now = chrono::Utc::now();
	let route = |formats: &[&str]| {
		json!({
			"tag":formats[0], "formats":formats, "source":"test",
			"verified_at":now - chrono::Duration::hours(1),
			"expires_at":now + chrono::Duration::hours(1)
		})
	};
	serde_json::from_value(json!({
		"provider":"openrouter","model_id":"fixture","endpoint":"https://example.com",
		"context_window":128000,"provider_max_output_tokens":4096,"cost":{},
		"modalities":["text","image","audio"],
		"media_routes":[route(&["mp3"]),route(&["image/png","wav"])]
	}))
	.unwrap()
}

fn attachment(id: u128) -> ModelMedia {
	ModelMedia::ThreadAttachment(ThreadAttachmentSelection {
		attachment_id: Uuid::from_u128(id),
		message_id: Uuid::from_u128(id + 10),
		expected_digest: "digest".into(),
		wav: false,
	})
}

fn resolve(selections: &[ModelMedia]) -> Result<Vec<ContentPart>> {
	let mut parts = Vec::new();
	for selection in selections {
		let ModelMedia::ThreadAttachment(item) = selection else {
			unreachable!()
		};
		let (name, mime, bytes): (_, _, &[u8]) = match item.attachment_id.as_u128() {
			1 if item.wav => ("sound.mp3", "audio/wav", b"RIFF\x04\0\0\0WAVE"),
			1 => ("sound.mp3", "audio/mpeg", b"ID3fixture"),
			2 => ("sample.png", "image/png", b"\x89PNG\r\n\x1a\nA"),
			_ => ("sample.png", "image/png", b"\x89PNG\r\n\x1a\nB"),
		};
		parts.push(ContentPart::Text(format!(
			"Selected Thread Attachment: {name}"
		)));
		parts.push(ContentPart::from_media(mime, bytes.to_vec())?);
	}
	Ok(parts)
}

fn read(context: &mut Context, selection: ModelMedia) {
	let epoch = context.history.len() as i64 + 1;
	let id = format!("read-{epoch}");
	let parts = resolve(std::slice::from_ref(&selection)).unwrap();
	context.push(ContextEvent::Assistant {
		epoch,
		calls: vec![id.clone()],
		text: String::new(),
		provider_activity: vec![],
		reasoning: None,
	});
	context.push(ContextEvent::Tool {
		call: ToolCall {
			id,
			name: "thread_read".into(),
			arguments: json!({}),
		},
		result: json!({"status":"completed"}),
		media: Some(Box::new(media_history::reference(selection, &parts))),
	});
}

async fn inference(
	context: &Context,
	model: &ModelConfig,
	selections: &[ModelMedia],
	resolver: Resolver,
) -> Result<Value> {
	let backend = fixture_with(|state| state.media_resolver = Some(resolver)).backend;
	let mut batch =
		resolve_model_input_media(&backend, Some(&backend), selections, &[], 128000, model).await?;
	let mut request = ModelRequest {
		context: ModelContext::Native(native_context(context, &Value::Null)),
		..Default::default()
	};
	let pending = media_history::bind_new(context, selections, &mut batch, &mut request);
	media_history::replay(
		context,
		Some(&backend),
		model,
		&pending,
		128000,
		&mut request,
	)
	.await?;
	Ok(request.input_body()["messages"].take())
}

fn after_read<'a>(messages: &'a Value, id: &str) -> &'a [Value] {
	let messages = messages.as_array().unwrap();
	let read = messages
		.iter()
		.position(|message| message["tool_call_id"] == id)
		.unwrap();
	assert_eq!(messages[read + 1]["role"], "user");
	messages[read + 1]["content"].as_array().unwrap()
}

#[tokio::test]
async fn correction_after_a_second_read_gives_the_new_image_priority() {
	let mut model = model();
	model.max_images_per_request = Some(1);
	let mut context = Context::default();
	read(&mut context, attachment(2));
	let first = inference(&context, &model, &[attachment(2)], resolve)
		.await
		.unwrap();
	let first_image = &after_read(&first, "read-1")[1];
	assert_eq!(first_image["type"], "image_url");
	read(&mut context, attachment(3));
	let pending = ToolCallState {
		inferred_selected_media: vec![attachment(2)],
		selected_media: vec![attachment(3)],
		..Default::default()
	};
	let next = stale_media_pending(&mut context, &pending, &mut 0);
	let messages = inference(&context, &model, &next.selected_media, resolve)
		.await
		.unwrap();
	assert!(
		after_read(&messages, "read-1")[0]["text"]
			.as_str()
			.unwrap()
			.contains("read it again to see it")
	);
	assert_eq!(after_read(&messages, "read-1").len(), 1);
	assert_eq!(after_read(&messages, "read-3")[1]["type"], "image_url");
	assert_ne!(&after_read(&messages, "read-3")[1], first_image);
}

#[rstest]
#[case([1, 2])]
#[case([2, 1])]
#[tokio::test]
async fn the_shared_wav_route_survives_the_next_inference(#[case] ids: [u128; 2]) {
	let mut context = Context::default();
	let model = model();
	let mut selections = Vec::new();
	for id in ids {
		selections.push(attachment(id));
		let parts = resolve(&selections).unwrap();
		selections = route_selected_renditions(&model, &selections, &parts).unwrap();
		read(&mut context, selections.last().unwrap().clone());
	}
	let first = inference(&context, &model, &selections, resolve)
		.await
		.unwrap();
	for (id, item) in ["read-1", "read-3"].into_iter().zip(ids) {
		let part = &after_read(&first, id)[1];
		if item == 1 {
			assert_eq!(part["input_audio"]["format"], "wav");
		} else {
			assert_eq!(part["type"], "image_url");
		}
	}
	let replay = inference(&context, &model, &[], resolve).await.unwrap();
	assert_eq!(replay, first);
}

#[tokio::test]
async fn only_lost_access_and_missing_sources_become_unavailable() {
	let mut context = Context::default();
	read(&mut context, attachment(2));
	let run = async |resolver: Resolver| inference(&context, &model(), &[], resolver).await;
	let missing: [Resolver; 2] = [
		|_| Err(Error::Forbidden),
		|_| Err(Error::NotFound("file unavailable".into())),
	];
	for resolver in missing {
		let messages = run(resolver).await.unwrap();
		assert!(
			after_read(&messages, "read-1")[0]["text"]
				.as_str()
				.unwrap()
				.contains("sample.png: image no longer available")
		);
	}
	assert!(
		matches!(run(|_| Err(Error::Conflict("OBJECT_INTEGRITY".into()))).await,
		Err(Error::Conflict(reason)) if reason == "OBJECT_INTEGRITY")
	);
	assert!(
		matches!(run(|_| Err(Error::Unavailable("temporary".into()))).await,
		Err(Error::Unavailable(reason)) if reason == "temporary")
	);
}

#[tokio::test]
async fn same_named_human_attachments_keep_their_run_message_labels() {
	let mut context = Context::default();
	let mut pinned = json!({"run_messages":[{"seq":7},{"content":{"seq":9}}]});
	let references = [(7, 2), (9, 3)].map(|(seq, id)| {
		(
			seq,
			MediaReference {
				selection: attachment(id),
				name: "sample.png".into(),
				audio: false,
			},
		)
	});
	record_evidence_with_media(&mut context, &mut pinned, 0, &references);
	let mut parts = resolve(&[attachment(2), attachment(3)]).unwrap();
	for (group, (seq, _)) in parts.chunks_mut(2).zip(&references) {
		group[0] = ContentPart::Text(format!("Run message {seq} attachment: sample.png"));
	}
	let mut batch = ResolvedMedia {
		parts,
		human_references: references.into(),
		selected_part_count: 0,
		through_seq: Some(9),
		defer_selected: false,
		defer_human: false,
	};
	let mut first = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		..Default::default()
	};
	media_history::bind_new(&context, &[], &mut batch, &mut first);
	let replay = inference(&context, &model(), &[], resolve).await.unwrap();
	assert_eq!(replay, first.input_body()["messages"]);
}
