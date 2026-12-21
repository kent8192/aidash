use super::page_images::delivered_page_images;
use super::*;
use crate::{
	media::{
		MediaKey, MediaOmission, MediaReference, ModelMedia, PageImageSelection,
		ScratchImageSelection,
	},
	projection::native::{NativeContext, native_context},
	provider::{ContentPart, ModelContext, ModelRequest, ToolCall},
};
use serde_json::json;

fn page(path: &str, page: u32, source_digest: &str, page_image: &str) -> PageImageSelection {
	PageImageSelection {
		visual: None,
		thread_attachment: None,
		page_image: page_image.into(),
		page,
		source_path: path.into(),
		source_digest: source_digest.into(),
		drive_entry: None,
		reference_document: None,
	}
}

fn push_page_tool(context: &mut Context, call_id: &str, selection: PageImageSelection) -> MediaKey {
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: context.journal.head as i64 + 1,
		text: String::new(),
		calls: vec![call_id.into()],
		reasoning: None,
	});
	let name = format!("Page {} of {}", selection.page, selection.source_path);
	context.push(ContextEvent::Tool {
		call: ToolCall {
			id: call_id.into(),
			name: "file_read".into(),
			arguments: json!({"path": selection.source_path, "page": selection.page, "representation": "page_image"}),
		},
		result: json!({"status": "completed"}),
		media: Some(Box::new(MediaReference {
			selection: ModelMedia::PageImage(selection),
			name,
			audio: false,
			unavailable: false,
			format: None,
		})),
	});
	context.history.last().unwrap().media().next().unwrap().key
}

fn image_part() -> ContentPart {
	ContentPart::Image {
		media_type: "image/png".into(),
		bytes: b"\x89PNG\r\n\x1a\nfixture".to_vec(),
	}
}

fn encoded_image_part() -> ContentPart {
	ContentPart::EncodedImage {
		media_type: "image/png".into(),
		base64: "iVBORw0KGgo=".into(),
		size: 8,
		sha256: "abc".into(),
	}
}

#[test]
fn captures_only_real_images_keyed_by_media_anchors_in_native_history() {
	let mut context = Context::default();
	let delivered_page = page("docs/report.pdf", 1, "doc-v1", "img-1");
	let encoded_page = page("docs/report.pdf", 2, "doc-v1", "img-2");
	let unavailable_page = page("docs/report.pdf", 3, "doc-v1", "img-3");
	let omitted_page = page("docs/report.pdf", 4, "doc-v1", "img-4");

	let k1 = push_page_tool(&mut context, "c1", delivered_page.clone());
	let k2 = push_page_tool(&mut context, "c2", encoded_page.clone());
	let k3 = push_page_tool(&mut context, "c3", unavailable_page.clone());
	let _k4 = push_page_tool(&mut context, "c4", omitted_page);

	// Non-page media with a real image must not be recorded as a page image.
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 100,
		text: String::new(),
		calls: vec!["c5".into()],
		reasoning: None,
	});
	context.push(ContextEvent::Tool {
		call: ToolCall {
			id: "c5".into(),
			name: "file_read".into(),
			arguments: json!({"path": "plot.png"}),
		},
		result: json!({"status": "completed"}),
		media: Some(Box::new(MediaReference {
			selection: ModelMedia::ScratchImage(ScratchImageSelection {
				scratch_path: "plot.png".into(),
				expected_digest: "scratch-1".into(),
			}),
			name: "plot.png".into(),
			audio: false,
			unavailable: false,
			format: None,
		})),
	});
	let k5 = context.history.last().unwrap().media().next().unwrap().key;

	// An anchor absent from native.history (e.g. folded/offloaded) must not count.
	let orphan_key = MediaKey { seq: 999, index: 0 };

	let request = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		content_parts: vec![
			ContentPart::Text("Page 1 of docs/report.pdf".into()),
			image_part(),
			ContentPart::Text("Page 2 of docs/report.pdf".into()),
			encoded_image_part(),
			ContentPart::Text(
				MediaReference {
					selection: ModelMedia::PageImage(unavailable_page),
					name: "Page 3 of docs/report.pdf".into(),
					audio: false,
					unavailable: false,
					format: None,
				}
				.omission_text(MediaOmission::Unavailable),
			),
			ContentPart::Text("plot.png".into()),
			image_part(),
			// Unanchored real image and orphaned anchor image must not count.
			image_part(),
			image_part(),
		],
		media_anchors: [
			(k1, 0..2),
			(k2, 2..4),
			(k3, 4..5),
			(k5, 5..7),
			(orphan_key, 8..9),
		]
		.into(),
		..Default::default()
	};

	assert_eq!(
		delivered_page_images(&request),
		vec![delivered_page, encoded_page]
	);
}

#[test]
fn ignores_sampling_requests_and_out_of_bounds_ranges() {
	let mut context = Context::default();
	let selection = page("docs/a.pdf", 1, "doc-1", "img-1");
	let key = push_page_tool(&mut context, "c1", selection);

	let out_of_bounds = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		content_parts: vec![image_part()],
		media_anchors: [(key, 0..5)].into(),
		..Default::default()
	};
	assert!(delivered_page_images(&out_of_bounds).is_empty());

	let sampling = ModelRequest {
		context: ModelContext::Sampling(crate::provider::SamplingContext {
			sampling_messages: vec![],
		}),
		content_parts: vec![image_part()],
		media_anchors: [(key, 0..1)].into(),
		..Default::default()
	};
	assert!(delivered_page_images(&sampling).is_empty());

	let empty_native = ModelRequest {
		context: ModelContext::Native(NativeContext {
			standalone: false,
			attachments: vec![],
			history: vec![],
			volatile: "{}".into(),
			harness: None,
			revision: Default::default(),
			run_message_summary: None,
		}),
		content_parts: vec![image_part()],
		media_anchors: [(key, 0..1)].into(),
		..Default::default()
	};
	assert!(delivered_page_images(&empty_native).is_empty());
}

#[test]
fn accepted_page_images_keep_distinct_versions_in_last_delivery_order() {
	let mut context = Context::default();
	let p1_v1 = page("docs/a.pdf", 1, "v1", "img-v1");
	let p1_v2 = page("docs/a.pdf", 1, "v2", "img-v2");
	let p2_v1 = page("docs/a.pdf", 2, "v1", "img-p2");

	context.record_accepted_page_images(&[p1_v1.clone(), p2_v1.clone(), p1_v1.clone()]);
	assert_eq!(
		context.accepted_page_images,
		vec![p2_v1.clone(), p1_v1.clone()]
	);

	// Re-delivering p2_v1 and adding p1_v2 deduplicates p2_v1 and keeps both v1 and v2.
	context.record_accepted_page_images(&[p2_v1.clone(), p1_v2.clone()]);
	assert_eq!(context.accepted_page_images, vec![p1_v1, p2_v1, p1_v2]);
}

#[test]
fn later_deliveries_and_omissions_do_not_displace_work_queue_evidence() {
	let mut context = Context::default();
	let first = page("docs/a.pdf", 1, "v1", "img-v1");
	let key = push_page_tool(&mut context, "original", first.clone());
	context.record_accepted_page_images(std::slice::from_ref(&first));
	context.media_replay.omit_through(key, &Default::default());

	// A single later request exceeds the former 256-image limit on both
	// per-request extraction and the Run's evidence.
	let mut request = ModelRequest::default();
	for n in 1..=257 {
		let id = format!("later-{n}");
		let image = page("docs/many.pdf", n, "doc", &id);
		let key = push_page_tool(&mut context, &id, image);
		let index = request.content_parts.len();
		request.content_parts.push(image_part());
		request.media_anchors.insert(key, index..index + 1);
	}
	request.context = ModelContext::Native(native_context(&context, &Value::Null));
	context.record_accepted_page_images(&delivered_page_images(&request));
	let restored: Context = serde_json::from_value(json!(context)).unwrap();
	assert!(!restored.media_replay.retains(key));
	assert_eq!(restored.accepted_page_images.first(), Some(&first));
	assert_eq!(restored.accepted_page_images.len(), 258);
	assert_eq!(restored.accepted_page_images[1].page, 1);
	assert_eq!(restored.accepted_page_images.last().unwrap().page, 257);
}

#[test]
fn stale_response_skips_omitted_trailing_pages_but_keeps_deferrals_and_fresh_reads() {
	let mut context = Context::default();
	let delivered = page("docs/a.pdf", 1, "v1", "img-1");
	let omitted = page("docs/a.pdf", 2, "v1", "img-2");
	let deferred = page("docs/a.pdf", 3, "v1", "img-3");
	push_page_tool(&mut context, "delivered", delivered.clone());
	let key = push_page_tool(&mut context, "omitted", omitted.clone());
	push_page_tool(&mut context, "deferred", deferred.clone());
	context
		.media_replay
		.omitted
		.push((key, MediaOmission::Limit));
	let mut restored: Context = serde_json::from_value(json!(context)).unwrap();

	// The saved selection still names a trailing item which the projection
	// omitted. A correction must not convert that omission into a deferral.
	let pending = crate::run_state::ToolCallState {
		inferred_selected_media: vec![ModelMedia::PageImage(delivered)],
		deferred_selected_media: vec![ModelMedia::PageImage(deferred.clone())],
		selected_media: vec![ModelMedia::PageImage(omitted.clone())],
		..Default::default()
	};
	let retry = pending.stale(&mut restored, &mut 0);
	assert_eq!(
		retry.selected_media,
		[ModelMedia::PageImage(deferred.clone())]
	);

	// Reading the same immutable source again creates a distinct anchor.
	push_page_tool(&mut restored, "reread", omitted.clone());
	let retry = pending.stale(&mut restored, &mut 0);
	assert_eq!(
		retry.selected_media,
		[
			ModelMedia::PageImage(deferred),
			ModelMedia::PageImage(omitted)
		]
	);
	assert!(!restored.media_replay.retains(key));
}

#[test]
fn accepted_page_images_preserve_serde_defaults_round_trip_and_omit_from_inspection() {
	let legacy_json = json!({
		"summary": "",
		"run_message_summary": "",
		"run_message_summary_seq": 0,
		"media_inferred_seq": 0,
		"history": [],
		"usage": null,
		"compactions": 0,
		"message_read_coverage": {},
		"message_inference_coverage": {}
	});
	let mut context: Context = serde_json::from_value(legacy_json).unwrap();
	assert!(context.accepted_page_images.is_empty());
	let empty_saved = serde_json::to_value(&context).unwrap();
	assert!(empty_saved.get("accepted_page_images").is_none());

	let delivered = page("docs/secret.pdf", 3, "sha-src", "sha-img");
	context.record_accepted_page_images(std::slice::from_ref(&delivered));

	let saved = serde_json::to_value(&context).unwrap();
	let reloaded: Context = serde_json::from_value(saved).unwrap();
	assert_eq!(reloaded.accepted_page_images, vec![delivered]);

	let inspected = serde_json::to_value(reloaded.inspection()).unwrap();
	assert!(inspected.get("accepted_page_images").is_none());
	assert!(!inspected.to_string().contains("docs/secret.pdf"));
}
