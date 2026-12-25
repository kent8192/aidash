use super::*;
use rstest::{fixture, rstest};
#[fixture]
fn request() -> ModelRequest {
	ModelRequest {
		provider_tools: vec![],
		instructions: "system".into(),
		context: json!({"text":"東京"}).into(),
		tools: vec![],
		max_output_tokens: Some(12),
		response_format: None,
		media_anchors: Default::default(),
		content_parts: vec![
			ContentPart::Text("abc".into()),
			ContentPart::Image {
				media_type: "image/png".into(),
				bytes: b"abc".to_vec(),
			},
			ContentPart::Audio {
				format: "wav".into(),
				bytes: b"abc".to_vec(),
			},
		],
		cache_scope: None,
		cache_breakpoints: false,
		cache_ttl: None,
		tool_choice_none: false,
		in_history_exposure: false,
		routing_run: None,
		input_format: Default::default(),
	}
}

#[rstest]
fn admission_fingerprint_uses_native_metadata_and_ordered_media_hashes(request: ModelRequest) {
	let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
	let expected = json!({"request":{"instructions":"system","context":{"standalone":true,"attachments":[],"history":[],"volatile":"{\"text\":\"東京\"}"},"tools":[],"max_output_tokens":12},
        "media":[{"text":abc},{"media_type":"image/png","digest":abc},{"format":"wav","digest":abc}]});
	assert_eq!(
		request.inference_digest(),
		crate::registry::rules::digest(&expected)
	);
	assert!(
		serde_json::to_value(request)
			.unwrap()
			.get("content_parts")
			.is_none()
	);
}
#[rstest]
#[case::instructions("instructions")]
#[case::context("context")]
#[case::output_budget("output")]
#[case::media_bytes("bytes")]
#[case::media_order("order")]
#[case::media_duplicate("duplicate")]
#[case::media_type("type")]
#[case::input_format("input_format")]
fn every_admitted_request_or_media_change_has_a_distinct_identity(
	mut request: ModelRequest,
	#[case] change: &str,
) {
	let before = request.inference_digest();
	match change {
		"input_format" => {
			let mut metadata = serde_json::to_value(&request).unwrap();
			metadata["input_format"] = json!("responses");
			let parts = std::mem::take(&mut request.content_parts);
			request = serde_json::from_value(metadata).unwrap();
			request.content_parts = parts;
		}
		"instructions" => request.instructions.push('!'),
		"context" => request.context = ModelContext::native_data(&json!({"text":"changed"})),
		"output" => request.max_output_tokens = Some(13),
		"bytes" => request.content_parts[0] = ContentPart::Text("abcd".into()),
		"order" => request.content_parts.swap(0, 1),
		"duplicate" => request.content_parts.push(request.content_parts[0].clone()),
		"type" => {
			request.content_parts[1] = ContentPart::Image {
				media_type: "image/jpeg".into(),
				bytes: b"abc".to_vec(),
			}
		}
		_ => panic!("unknown change"),
	}
	assert_ne!(request.inference_digest(), before);
}
/// OpenRouter's Responses API takes audio (ADR 0251); the plan adapter refuses
/// it before any request.
#[test]
fn responses_admission_accepts_audio_and_refuses_an_unsupported_format() {
	let mut request = ModelRequest {
		input_format: InputFormat::Responses,
		..Default::default()
	};
	request.content_parts.push(ContentPart::Audio {
		format: "wav".into(),
		bytes: b"RIFF0000WAVE".to_vec(),
	});
	request.validate().unwrap();
	request.response_format = Some(json!({"type":"unsupported"}));
	assert!(
		request
			.validate()
			.unwrap_err()
			.to_string()
			.contains("unsupported response format")
	);
}
