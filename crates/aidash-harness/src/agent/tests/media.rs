use super::*;
use aidash_application::execution::media::route_selected_renditions;
use aidash_domain::{
	media::{MediaReference, ScratchImageSelection, ThreadAttachmentSelection},
	projection::native::{native_context, record_evidence_with_media},
};

pub(super) type Resolver = fn(&[ModelMedia]) -> Result<Vec<ContentPart>>;

fn model() -> ModelConfig {
	model_with_routes(&[&["mp3"], &["image/png", "wav"]])
}

fn model_with_routes(routes: &[&[&str]]) -> ModelConfig {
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
		"media_routes":routes.iter().map(|formats|route(formats)).collect::<Vec<_>>()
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
			4 => ("photo.jpg", "image/jpeg", b"\xff\xd8\xffC"),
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
	let (tool, parts) = match &selection {
		ModelMedia::PageImage(_) => ("file_read", Vec::new()),
		ModelMedia::ScratchImage(image) => (
			"file_read",
			vec![ContentPart::Text(format!(
				"Selected Scratch Space image: {}",
				image.scratch_path
			))],
		),
		_ => (
			"thread_read",
			resolve(std::slice::from_ref(&selection)).unwrap(),
		),
	};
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
			name: tool.into(),
			arguments: json!({}),
		},
		result: json!({"status":"completed"}),
		media: Some(Box::new(media_history::reference(selection, &parts))),
	});
}

async fn inference(
	context: &mut Context,
	model: &ModelConfig,
	selections: &[ModelMedia],
	resolver: Resolver,
) -> Result<Value> {
	let backend = fixture_with(|state| state.media_resolver = Some(resolver)).backend;
	infer_with_backend(context, model, selections, backend).await
}

async fn infer_with_backend(
	context: &mut Context,
	model: &ModelConfig,
	selections: &[ModelMedia],
	backend: Backend,
) -> Result<Value> {
	let (request, _) = prepare_media(context, model, selections, backend).await?;
	Ok(request.input_body())
}

async fn prepare_media(
	context: &mut Context,
	model: &ModelConfig,
	selections: &[ModelMedia],
	backend: Backend,
) -> Result<(ModelRequest, media_history::Replay)> {
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut batch = resolve_model_input_media(
				outside,
				&backend,
				Some(&backend),
				selections,
				&[],
				model,
			)
			.await?;
			let mut request = ModelRequest {
				context: ModelContext::Native(native_context(context, &Value::Null)),
				input_format: aidash_domain::provider::InputFormat::for_model(model),
				..Default::default()
			};
			let pending = media_history::bind_new(
				context,
				selections,
				&mut batch,
				&mut request,
				usize::MAX,
				model,
			);
			let replay = media_history::replay(
				outside,
				context,
				Some(&backend),
				model,
				&pending,
				&mut request,
			)
			.await?;
			Ok((request, replay))
		},
	))
	.await
}

fn after_read<'a>(body: &'a Value, id: &str) -> &'a [Value] {
	let messages = body["messages"].as_array().unwrap();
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
	let first = inference(&mut context, &model, &[attachment(2)], resolve)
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
	let next = pending.stale(&mut context, &mut 0);
	let messages = inference(&mut context, &model, &next.selected_media, resolve)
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
#[case::audio_first(&[1, 2], model())]
#[case::image_first(&[2, 1], model())]
#[case::competing_routes(&[4, 1, 2], model_with_routes(&[
	&["image/jpeg", "mp3"],
	&["image/png", "mp3"],
	&["image/jpeg", "image/png", "wav"],
]))]
#[tokio::test]
async fn the_shared_wav_route_survives_the_next_inference(
	#[case] ids: &[u128],
	#[case] model: ModelConfig,
) {
	let mut context = Context::default();
	let mut selections = Vec::new();
	for &id in ids {
		selections.push(attachment(id));
		let parts = resolve(&selections).unwrap();
		selections = route_selected_renditions(&model, &selections, &parts).unwrap();
		read(&mut context, selections.last().unwrap().clone());
	}
	let first = inference(&mut context, &model, &selections, resolve)
		.await
		.unwrap();
	for (index, &item) in ids.iter().enumerate() {
		let part = &after_read(&first, &format!("read-{}", index * 2 + 1))[1];
		if item == 1 {
			assert_eq!(part["input_audio"]["format"], "wav");
		} else {
			assert_eq!(part["type"], "image_url");
		}
	}
	let mut restored: Context = serde_json::from_value(json!(context)).unwrap();
	let replay = inference(&mut restored, &model, &[], resolve)
		.await
		.unwrap();
	assert_eq!(replay, first);
}

/// Audio read by an earlier step stays in the history over either API, in the
/// user message right after its result. OpenRouter Responses takes it since
/// ADR 0251.
#[rstest]
#[case::chat(None, "messages", "tool_call_id")]
#[case::responses(Some(aidash_domain::model::WireApi::Responses), "input", "call_id")]
#[tokio::test]
async fn retained_audio_is_replayed_over_either_api(
	#[case] wire_api: Option<aidash_domain::model::WireApi>,
	#[case] items: &str,
	#[case] result_id: &str,
) {
	let mut model = model();
	model.wire_api = wire_api;
	let mut context = Context::default();
	read(&mut context, attachment(1));
	let backend = fixture_with(|state| state.media_resolver = Some(resolve)).backend;
	let (request, _) = prepare_media(&mut context, &model, &[], backend)
		.await
		.unwrap();
	// `model_input_body` encodes Responses for a Plan Connection, which puts
	// media inside the result; an OpenRouter route does not.
	let body = match wire_api {
		Some(_) => {
			aidash_domain::provider::responses::encoded_openrouter_input_body(&request).unwrap()
		}
		None => request.input_body(),
	};
	let sent = body[items].as_array().unwrap();
	let result = sent
		.iter()
		.rposition(|item| item[result_id] == "read-1")
		.unwrap();
	assert_eq!(sent[result + 1]["role"], "user", "{body}");
	let audio = |item: &Value| {
		item["content"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|part| part["type"] == "input_audio")
			.count()
	};
	assert_eq!(audio(&sent[result + 1]), 1, "{body}");
	assert_eq!(
		body.to_string().matches(r#""type":"input_audio""#).count(),
		1
	);
}

#[derive(Clone, Copy)]
pub(super) enum Scratch {
	Version(&'static str),
	Interrupted,
}

#[async_trait]
impl aidash_application::ports::execution::media::SelectedMediaScope for Scratch {
	async fn scratch_snapshot(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		path: &str,
		_: u64,
	) -> Result<(String, Vec<u8>)> {
		assert_eq!(path, "plot.png");
		let Scratch::Version(version) = self else {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		};
		Ok((
			(*version).into(),
			[b"\x89PNG\r\n\x1a\n".as_slice(), version.as_bytes()].concat(),
		))
	}

	async fn current_files(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<aidash_domain::media::SelectedFile>> {
		unreachable!()
	}
	async fn read(&mut self, _: Uuid) -> Result<Vec<u8>> {
		unreachable!()
	}
	async fn thread_attachment(
		&mut self,
		_outside: &mut aidash_application::OutsideTx,
		_: &ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>> {
		unreachable!()
	}
}

#[tokio::test]
async fn overwritten_scratch_image_keeps_only_the_new_pixels_at_the_new_read() {
	let image = |version: &str| {
		ModelMedia::ScratchImage(ScratchImageSelection {
			scratch_path: "plot.png".into(),
			expected_digest: version.into(),
		})
	};
	let backend = |snapshot| fixture_with(|state| state.scratch = Some(snapshot)).backend;
	let model = model();
	let mut context = Context::default();
	read(&mut context, image("A"));
	let first = infer_with_backend(
		&mut context,
		&model,
		&[image("A")],
		backend(Scratch::Version("A")),
	)
	.await
	.unwrap();
	let original = &after_read(&first, "read-1")[1]["image_url"]["url"];
	assert_eq!(original, "data:image/png;base64,iVBORw0KGgpB");
	for (pending, snapshot) in [
		(vec![image("A")], Scratch::Version("B")),
		(vec![], Scratch::Interrupted),
	] {
		assert!(
			matches!(infer_with_backend(&mut context, &model, &pending, backend(snapshot)).await, Err(Error::Conflict(reason)) if reason == "FILE_CHANGED")
		);
	}
	read(&mut context, image("B"));
	let next = infer_with_backend(
		&mut context,
		&model,
		&[image("B")],
		backend(Scratch::Version("B")),
	)
	.await
	.unwrap();
	let old = after_read(&next, "read-1");
	assert_eq!(old.len(), 1);
	assert!(
		old[0]["text"]
			.as_str()
			.unwrap()
			.contains("plot.png: image no longer available")
	);
	let new = after_read(&next, "read-3");
	assert_eq!(new.len(), 2);
	assert_eq!(
		new[1]["image_url"]["url"],
		"data:image/png;base64,iVBORw0KGgpC"
	);
	assert!(!next.to_string().contains(original.as_str().unwrap()));
}

#[tokio::test]
async fn only_lost_access_and_missing_sources_become_unavailable() {
	let mut context = Context::default();
	read(&mut context, attachment(2));
	let mut run = async |resolver: Resolver| inference(&mut context, &model(), &[], resolver).await;
	use aidash_domain::coordination::team::TeamToolRefusal;
	let missing: [Resolver; 4] = [
		|_| {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		},
		|_| Err(Error::NotFound("file unavailable".into())),
		// A page image of an attachment that left the Run's Thread.
		|_| {
			Err(Error::ToolRefused(
				TeamToolRefusal::RecordOutsideThread {
					words: "The attachment is not in this Thread.".into(),
				}
				.refused(),
			))
		},
		|_| {
			Err(Error::ToolRefused(
				TeamToolRefusal::RecordInCreatorThread.refused(),
			))
		},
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
	assert!(matches!(
		run(|_| Err(Error::ToolRefused(TeamToolRefusal::TeamStopped.refused()))).await,
		Err(Error::ToolRefused(_))
	));
}

#[tokio::test]
async fn same_named_human_attachments_keep_their_run_message_labels() {
	use aidash_application::context::offload;
	let mut context = Context::default();
	let mut pinned = json!({"run_messages":[
		{"seq":7, "text":"First message ".repeat(100)},
		{"content":{"seq":9, "text":"Second message ".repeat(100)}}
	]});
	let references = [(7, 2), (9, 3)].map(|(seq, id)| {
		(
			seq,
			MediaReference {
				selection: attachment(id),
				name: "sample.png".into(),
				audio: false,
				unavailable: false,
				format: None,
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
	media_history::bind_new(
		&mut context,
		&[],
		&mut batch,
		&mut first,
		usize::MAX,
		&model(),
	);
	let replay = inference(&mut context, &model(), &[], resolve)
		.await
		.unwrap();
	let first = first.input_body();
	assert_eq!(replay, first);
	// The first request delivered this history, so offload may now reduce it.
	context.journal.inferred_through = context.journal.head;

	let batch = offload::batch(&mut context, 1024, 500, 0, 0, 1, |ctx| {
		serde_json::to_vec(&ctx.history).unwrap().len()
	});
	assert!(!batch.ranges.is_empty());
	let mut restored: Context = serde_json::from_value(json!(context)).unwrap();
	let replay = inference(&mut restored, &model(), &[], resolve)
		.await
		.unwrap();
	let markers = restored
		.events()
		.filter_map(|event| match event {
			ContextEvent::Evidence { items } => Some(items),
			_ => None,
		})
		.flatten()
		.filter(|item| offload::is_marker(&item.content))
		.count();
	assert_eq!(markers, 2);
	let pairs = |body: &Value| {
		body["messages"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|message| message["content"].as_array())
			.flatten()
			.filter(|part| {
				part["type"] == "image_url"
					|| part["text"]
						.as_str()
						.is_some_and(|label| label.contains("sample.png"))
			})
			.cloned()
			.collect::<Vec<_>>()
	};
	let expected = pairs(&first);
	assert_eq!(expected.len(), 4);
	assert_ne!(expected[1], expected[3]);
	assert_eq!(pairs(&replay), expected);
}

#[rstest]
#[case::one(aidash_domain::projection::rollout::ImageCap::One, 512_000, 1)]
#[case::two(aidash_domain::projection::rollout::ImageCap::Two, 512_000, 2)]
#[case::four(aidash_domain::projection::rollout::ImageCap::Four, 512_000, 4)]
#[case::eight(aidash_domain::projection::rollout::ImageCap::Eight, 512_000, 8)]
#[case::four_in_a_small_window(aidash_domain::projection::rollout::ImageCap::Four, 128_000, 4)]
#[case::eight_in_a_small_window(aidash_domain::projection::rollout::ImageCap::Eight, 128_000, 8)]
#[tokio::test]
async fn recent_image_limit_only_charges_older_selections(
	#[case] cap: aidash_domain::projection::rollout::ImageCap,
	#[case] window: usize,
	#[case] retained: usize,
) {
	use aidash_domain::projection::rollout::{Features, Pin};
	let mut context = Context {
		native_revision: ProjectionVersion::NativeV4,
		cache_pin: Some(Pin {
			features: Features {
				images: Some(cap),
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		}),
		..Default::default()
	};
	// Only the count bounds the history. No token estimate of an image can
	// lower it, whatever the window (ADR 0245).
	let mut route = model();
	route.context_window = window;
	for n in 0..retained + 2 {
		read(&mut context, attachment(10 + n as u128));
	}
	let last = attachment(11 + retained as u128);
	let body = inference(&mut context, &route, &[last], resolve)
		.await
		.unwrap();
	let images = |v: &Value| v.to_string().matches("\"type\":\"image_url\"").count();
	assert_eq!(images(&body), retained + 1);
	assert_eq!(
		after_read(&body, &format!("read-{}", 2 * retained + 3))[1]["type"],
		"image_url"
	);
	let revoked = inference(&mut context, &route, &[], |_| {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
	})
	.await
	.unwrap();
	assert_eq!(images(&revoked), 0);
	assert!(!revoked.to_string().contains("base64,"));
}

fn page_input(page: u32) -> (ModelMedia, ContentPart) {
	use aidash_domain::{media::PageImageSelection, provider::EncodedImageBuilder};
	let mut png = EncodedImageBuilder::new("image/png").unwrap();
	png.push(b"\x89PNG\r\n\x1a\n").unwrap();
	png.push(&page.to_be_bytes()).unwrap();
	let part = png.finish().unwrap();
	let ContentPart::EncodedImage { sha256, .. } = &part else {
		unreachable!()
	};
	let selection = ModelMedia::PageImage(PageImageSelection {
		visual: None,

		page_image: sha256.clone(),
		page,
		origin: aidash_domain::media::PageImageOrigin::Drive {
			node: "able-oak-abcd1234".into(),
			path: "input/book.pdf".into(),
			entry_id: Uuid::from_u128(7),
		},
		source_digest: "a".repeat(64),
	});
	(selection, part)
}

fn resolve_page(selections: &[ModelMedia]) -> Result<Vec<ContentPart>> {
	let [ModelMedia::PageImage(page)] = selections else {
		unreachable!()
	};
	let (version, part) = page_input(page.page);
	if selections[0] != version {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(vec![
		ContentPart::Text(format!(
			"Page {} of {}",
			page.page,
			page.origin.source_ref()
		)),
		part,
	])
}

// A sliding cap rewrites an early item on every subsequent page. Count
// actual changes in the encoded message array, including a worker restart.
#[rstest::rstest]
#[case::one("1", 512_000, 1, 23)]
#[case::two("2", 512_000, 2, 22)]
#[case::four("4", 512_000, 4, 10)]
#[case::eight("8", 512_000, 8, 6)]
#[case::four_in_a_small_window("4", 160_000, 4, 10)]
#[case::eight_in_a_small_window("8", 128_000, 8, 6)]
#[tokio::test]
async fn sequential_pages_limit_prefix_rewrites_without_exceeding_the_image_budget(
	#[case] cap: &str,
	#[case] window: usize,
	#[case] limit: usize,
	#[case] batched_rewrites: usize,
) {
	let mut route = model();
	route.context_window = window;
	for batched in [false, true] {
		let mut features = json!({"images":cap, "rendering":true});
		if batched {
			features["batch_image_eviction"] = json!(true);
		}
		let mut context = Context {
			native_revision: ProjectionVersion::NativeV5,
			cache_pin: Some(
				serde_json::from_value(json!({
					"features": features, "salt_version": 1,
				}))
				.unwrap(),
			),
			..Default::default()
		};
		let mut previous = vec![];
		let mut rewrites = 0;
		for page in 1..=25 {
			if page == 13 {
				context = serde_json::from_value(json!(context)).unwrap();
			}
			let (selection, _) = page_input(page);
			read(&mut context, selection.clone());
			let backend = fixture_with(|s| s.media_resolver = Some(resolve_page)).backend;
			let (request, replay) = prepare_media(&mut context, &route, &[selection], backend)
				.await
				.unwrap();
			let delivered = media_history::accepted_page_images(&request)
				.into_iter()
				.map(|value| value.page)
				.collect::<Vec<_>>();
			assert!(delivered.len() <= limit + 1);
			assert!(delivered.len() >= if page > 1 { 2 } else { 1 });
			assert_eq!(
				delivered,
				(page + 1 - delivered.len() as u32..=page).collect::<Vec<_>>()
			);
			let messages = request.input_body()["messages"].as_array().unwrap().clone();
			let rewritten = !messages.starts_with(&previous);
			assert_eq!(
				rewritten,
				context.media_replay.left_out_through != replay.state.left_out_through,
				"page {page}"
			);
			rewrites += usize::from(rewritten);
			previous = messages;
			context.media_replay = replay.state;
		}
		assert_eq!(
			rewrites,
			if batched {
				batched_rewrites
			} else {
				24 - limit
			}
		);
		let revoked = inference(&mut context, &route, &[], |_| {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		})
		.await
		.unwrap();
		assert!(!revoked.to_string().contains("base64,"));
	}
}

#[tokio::test]
async fn a_batch_at_the_image_cap_leaves_intervening_audio_in_place() {
	use aidash_domain::projection::rollout::{Features, ImageCap, Pin};
	let mut context = Context {
		native_revision: ProjectionVersion::NativeV4,
		cache_pin: Some(Pin {
			features: Features {
				images: Some(ImageCap::Four),
				batch_image_eviction: true,
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		}),
		..Default::default()
	};
	let mut route = model();
	route.context_window = 512_000;
	for id in [10, 1, 11, 12, 13, 14] {
		read(&mut context, attachment(id));
	}
	let body = inference(&mut context, &route, &[], resolve).await.unwrap();
	assert_eq!(after_read(&body, "read-1").len(), 1);
	assert_eq!(
		after_read(&body, "read-3")[1]["input_audio"]["format"],
		"wav"
	);
	assert_eq!(
		body.to_string().matches("\"type\":\"image_url\"").count(),
		4
	);
}

/// The route limit and the image cap run out at the same image. The route limit
/// evicts a quarter of the history, so it wins over a cap that evicts one image.
#[tokio::test]
async fn an_image_over_both_limits_is_evicted_by_the_route_limit() {
	use aidash_domain::projection::rollout::{Features, ImageCap, Pin};
	let mut context = Context {
		native_revision: ProjectionVersion::NativeV4,
		cache_pin: Some(Pin {
			features: Features {
				images: Some(ImageCap::Four),
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		}),
		..Default::default()
	};
	for id in 10..15 {
		read(&mut context, attachment(id));
	}
	let images = async |context: &mut Context, limit| {
		let mut route = model();
		route.max_images_per_request = limit;
		let body = inference(context, &route, &[], resolve).await.unwrap();
		body.to_string().matches("\"type\":\"image_url\"").count()
	};
	assert_eq!(images(&mut context.clone(), None).await, 4);
	assert_eq!(images(&mut context, Some(4)).await, 3);
}

#[tokio::test]
async fn cache_image_pilot_compacts_pages_keeps_notes_and_rechecks_the_original_version() {
	use aidash_domain::{
		context::recovery::{InputRejection, RejectedInput},
		projection::rollout::{Features, ImageCap, Pin},
	};
	let mut context = Context {
		native_revision: ProjectionVersion::NativeV5,
		cache_pin: Some(Pin {
			features: Features {
				rendering: true,
				images: Some(ImageCap::Four),
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		}),
		..Default::default()
	};
	let (page1, _) = page_input(1);
	let (page2, _) = page_input(2);
	read(&mut context, page1.clone());
	let first = inference(
		&mut context,
		&model(),
		std::slice::from_ref(&page1),
		resolve_page,
	)
	.await
	.unwrap();
	read(&mut context, page2.clone());
	let second = inference(&mut context, &model(), &[page2], resolve_page)
		.await
		.unwrap();
	let first_pixels = &after_read(&first, "read-1")[1];
	assert_eq!(after_read(&first, "read-1"), after_read(&second, "read-1"));
	assert_ne!(first_pixels, &after_read(&second, "read-3")[1]);
	context.push(ContextEvent::Assistant {
		epoch: 5,
		calls: vec![],
		reasoning: None,
		provider_activity: vec![],
		text: "Note for page 2: the table continues from page 1.".into(),
	});

	// The provider rejected this projection. Recovery removes every older
	// image before it reduces anything else (ADR 0245).
	context.recovery.rejected.push(RejectedInput {
		cause: InputRejection::ContextOverflow,
		shape: Default::default(),
	});
	let backend = fixture_with(|s| s.media_resolver = Some(resolve_page)).backend;
	let mut request = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		..Default::default()
	};
	let replay =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				media_history::replay(
					outside,
					&context,
					Some(&backend),
					&model(),
					&Default::default(),
					&mut request,
				)
				.await
			},
		))
		.await
		.unwrap();
	assert!(media_history::accepted_page_images(&request).is_empty());
	assert!(replay.state.left_out_through.is_some());
	context.media_replay = replay.state;
	context.recovery.inference_accepted();
	let mut context: Context = serde_json::from_value(json!(context)).unwrap();
	// The end of recovery alone must never put old pixels back on the wire.
	let compacted = inference(&mut context, &model(), &[], |_| {
		panic!("a compacted source must not be reread")
	})
	.await
	.unwrap();
	for (id, page) in [("read-1", 1), ("read-3", 2)] {
		let omission = after_read(&compacted, id);
		assert_eq!(omission.len(), 1);
		let label = omission[0]["text"].as_str().unwrap();
		assert!(label.contains(&format!(
			"Page {page} of Drive able-oak-abcd1234:input/book.pdf"
		)));
		assert!(label.contains("read the page again"));
	}
	assert!(compacted.to_string().contains("Note for page 2"));
	assert!(!compacted.to_string().contains("base64,"));
	read(&mut context, page1.clone());
	let denied = inference(&mut context, &model(), std::slice::from_ref(&page1), |_| {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
	})
	.await;
	assert!(matches!(
		denied,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged
		))
	));
	let reread = inference(&mut context, &model(), &[page1], resolve_page)
		.await
		.unwrap();
	assert_eq!(&after_read(&reread, "read-6")[1], first_pixels);
	assert_eq!(reread.to_string().matches("base64,").count(), 1);
	let revoked = inference(&mut context, &model(), &[], |_| {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
	})
	.await
	.unwrap();
	assert!(!revoked.to_string().contains("base64,"));
	assert!(
		after_read(&revoked, "read-6")[0]["text"]
			.as_str()
			.unwrap()
			.contains("no longer available")
	);
}

#[tokio::test]
async fn a_missing_image_source_changes_the_authorization_boundary() {
	let mut context = Context::default();
	read(&mut context, attachment(2));
	let backend = fixture_with(|state| {
		state.media_resolver = Some(|_| Err(Error::NotFound("expired version".into())));
	})
	.backend;
	let mut request = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		..Default::default()
	};
	let route = model();
	let report =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				media_history::replay(
					outside,
					&context,
					Some(&backend),
					&route,
					&Default::default(),
					&mut request,
				)
				.await
			},
		))
		.await
		.unwrap();
	assert!(!request.input_body().to_string().contains("base64,"));
	assert_eq!(report.omissions.unavailable.len(), 1);
	assert!(report.omissions.unsupported.is_empty());
}

fn remote_image(items: &[ModelMedia]) -> Result<Vec<ContentPart>> {
	use aidash_domain::media::{MediaHandle, MediaRendition, MediaSource};
	let [ModelMedia::ThreadAttachment(selection)] = items else {
		panic!("one remote attachment")
	};
	Ok(vec![
		ContentPart::Text("Selected Thread Attachment: sample.png".into()),
		ContentPart::Handle(Box::new(MediaHandle {
			media_type: "image/png".into(),
			size_bytes: 69,
			sha256: selection.expected_digest.clone(),
			source: MediaSource::RemoteAttachment {
				selection: selection.clone(),
			},
			rendition: MediaRendition::Original,
			anchor: None,
		})),
	])
}

#[rstest]
#[case::selected(true)]
#[case::history(false)]
#[tokio::test]
async fn plan_refresh_after_remote_mapping_loss_rebuilds_without_a_second_media_send(
	#[case] selected: bool,
) {
	use aidash_application::ports::execution::media::RemoteAttachmentChanged;
	let mut fixture = thinking(fixture_with(|state| {
		state.plan_connection = true;
		state.media_resolver = Some(remote_image);
		state.refresh_media = Some(|_| {
			Ok(vec![ContentPart::Text(
				"Thread Attachment unavailable".into(),
			)])
		});
	}));
	let mut item = attachment(2);
	if let ModelMedia::ThreadAttachment(selection) = &mut item {
		selection.expected_digest = "a".repeat(64);
	}
	read(&mut fixture.run.context, item.clone());
	if selected {
		fixture.run.state = RunState::Thinking(ThinkingState {
			selected_media: vec![item],
			..Default::default()
		});
	}
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(
		matches!(&error, Error::Port(source) if source.is::<RemoteAttachmentChanged>()),
		"{error:?}"
	);
	assert_eq!(fixture.backend.0.requests.lock().unwrap().len(), 1);
	assert!(fixture.backend.calls().contains(&"reservation.abort"));
	{
		let usage = fixture.backend.0.usage.lock().unwrap();
		assert_eq!(usage.len(), 1);
		assert!(matches!(usage[0].1, Some(UsageOutcome::Rejected { .. })));
	}
	advance_sources(&mut fixture).await.unwrap();
	let requests = fixture.backend.0.requests.lock().unwrap();
	assert_eq!(requests.len(), 2);
	assert!(matches!(
		requests[0].content_parts.as_slice(),
		[_, ContentPart::Handle(_)]
	));
	assert!(
		matches!(requests[1].content_parts.as_slice(),[ContentPart::Text(label)] if label.contains("sample.png: image no longer available"))
	);
	assert_ne!(
		requests[0].inference_digest(),
		requests[1].inference_digest()
	);
	let usage = fixture.backend.0.usage.lock().unwrap();
	assert_eq!(usage.len(), 2);
	assert_ne!(usage[0].0.attempt, usage[1].0.attempt);
	assert!(matches!(usage[1].1, Some(UsageOutcome::Completed(_))));
}

#[tokio::test]
async fn plan_refresh_refuses_a_substituted_attachment_even_with_the_same_digest() {
	let mut fixture = thinking(fixture_with(|state| {
		state.plan_connection = true;
		state.media_resolver = Some(remote_image);
		state.refresh_media = Some(|items| {
			let mut changed = items.to_vec();
			let ModelMedia::ThreadAttachment(selection) = &mut changed[0] else {
				unreachable!()
			};
			selection.attachment_id = Uuid::from_u128(999);
			remote_image(&changed)
		});
	}));
	let mut item = attachment(2);
	if let ModelMedia::ThreadAttachment(selection) = &mut item {
		selection.expected_digest = "a".repeat(64);
	}
	read(&mut fixture.run.context, item);
	assert!(matches!(
		advance_sources(&mut fixture).await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed
		))
	));
	assert_eq!(fixture.backend.0.requests.lock().unwrap().len(), 1);
}
