//! Which media a request may carry, how each kind is framed, and what
//! identifies it.
use super::*;
use crate::media::{MediaHandle, MediaRendition, MediaSource};
use serde_json::json;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
const WAV: &[u8] = b"RIFF\0\0\0\0WAVEdata";

fn handle(media_type: &str) -> ContentPart {
	ContentPart::Handle(Box::new(MediaHandle {
		media_type: media_type.into(),
		size_bytes: 9,
		sha256: "a".repeat(64),
		source: MediaSource::ScratchSpace {
			scratch_path: "/scratch/file".into(),
		},
		rendition: MediaRendition::Original,
		anchor: None,
	}))
}

fn encoded() -> ContentPart {
	let mut builder = EncodedImageBuilder::new("image/png").unwrap();
	builder.push(PNG).unwrap();
	builder.finish().unwrap()
}

fn request(parts: Vec<ContentPart>) -> ModelRequest {
	ModelRequest {
		content_parts: parts,
		..Default::default()
	}
}

#[rstest::rstest]
#[case("audio/x-wav", WAV, Some("wav"))]
#[case("audio/mpeg", b"ID3\x04", Some("mp3"))]
// An MPEG-1 Layer III frame without an ID3 tag.
#[case("audio/mpeg", b"\xff\xfb\x90\x00", Some("mp3"))]
#[case::reserved_bitrate("audio/mpeg", b"\xff\xfb\xf0\x00", None)]
#[case("audio/x-m4a", b"\0\0\0\x20ftypM4A ", Some("m4a"))]
#[case("audio/aac", b"\xff\xf1\x50", Some("aac"))]
#[case("audio/ogg", b"OggS\0", Some("ogg"))]
#[case("audio/webm", b"\x1a\x45\xdf\xa3", Some("webm"))]
#[case("audio/x-flac", b"fLaC\0", Some("flac"))]
#[case::other_container("audio/flac", b"OggS\0", None)]
#[case::empty("audio/ogg", b"", None)]
fn audio_is_accepted_only_with_its_own_signature(
	#[case] media_type: &str,
	#[case] bytes: &[u8],
	#[case] format: Option<&str>,
) {
	assert_eq!(
		validate_media_header(media_type, bytes).is_ok(),
		format.is_some()
	);
	let part = ContentPart::from_media(media_type, bytes.to_vec());
	assert_eq!(
		part.ok().as_ref().and_then(ContentPart::route_format),
		format
	);
}

#[test]
fn an_unsupported_media_type_is_refused_before_its_bytes_are_read() {
	for media_type in ["video/mp4", "image/svg+xml", ""] {
		assert!(ContentPart::format_for_media_type(media_type).is_err());
		assert!(ContentPart::modality_for_media_type(media_type).is_err());
		assert!(validate_media_header(media_type, PNG).is_err());
	}
	assert!(validate_image("image/svg+xml", b"<svg/>").is_err());
	assert!(validate_audio_format("midi", b"MThd").is_err());
	assert!(EncodedImageBuilder::new("audio/wav").is_err());
}

#[test]
fn a_generated_file_is_typed_by_its_signature_and_then_its_name() {
	// The name lies; the bytes do not.
	assert_eq!(generated_file_media_type("a.txt", PNG), Some("image/png"));
	assert_eq!(
		generated_file_media_type("a.txt", b"GIF89a"),
		Some("image/gif")
	);
	assert_eq!(
		generated_file_media_type("a", b"\xff\xd8\xff"),
		Some("image/jpeg")
	);
	assert_eq!(
		generated_file_media_type("a", b"RIFF\0\0\0\0WEBP"),
		Some("image/webp")
	);
	for (names, media_type) in [
		(&["site/index.HTML", "a.htm"][..], Some("text/html")),
		(&["a.xhtml"], Some("application/xhtml+xml")),
		(&["a.svg"], Some("image/svg+xml")),
		(&["a.css"], Some("text/css")),
		(&["a.js", "a.mjs"], Some("text/javascript")),
		(&["a.json"], Some("application/json")),
		(&["a.md", "a.markdown"], Some("text/markdown")),
		(&["a.b.csv"], Some("text/csv")),
		(&["a.pdf"], Some("application/pdf")),
		(&["a.mp4", "a.m4v"], Some("video/mp4")),
		(&["a.webm"], Some("video/webm")),
		(&["a.ogv"], Some("video/ogg")),
		(&["a.mov"], Some("video/quicktime")),
		(&["a.wav"], Some("audio/wav")),
		(&["a.mp3"], Some("audio/mpeg")),
		(&["a.m4a"], Some("audio/mp4")),
		(&["a.aac"], Some("audio/aac")),
		(&["a.ogg", "a.oga", "a.opus"], Some("audio/ogg")),
		(&["a.flac"], Some("audio/flac")),
		(&["a.exe", "README", ".html", "dir.html/file", ""], None),
	] {
		for name in names {
			assert_eq!(generated_file_media_type(name, b""), media_type, "{name}");
		}
	}
}

#[test]
fn each_part_reports_its_memory_its_payload_and_its_route() {
	let image = ContentPart::from_media("image/png", PNG.to_vec()).unwrap();
	let audio = ContentPart::from_media("audio/wav", WAV.to_vec()).unwrap();
	let text = ContentPart::Text("note".into());
	let base64 = PNG.len().div_ceil(3) * 4;
	for (part, memory, payload, format, is_image) in [
		(&text, 0, 0, None, false),
		(&handle("image/webp"), 0, 9, Some("image/webp"), true),
		(&handle("audio/mpeg"), 0, 9, Some("mp3"), false),
		(&image, PNG.len(), PNG.len() as u64, Some("image/png"), true),
		// Its base64 text is what the worker holds, its decoded size what is sent.
		(
			&encoded(),
			base64,
			PNG.len() as u64,
			Some("image/png"),
			true,
		),
		(&audio, WAV.len(), WAV.len() as u64, Some("wav"), false),
	] {
		assert_eq!(part.memory_bytes(), memory);
		assert_eq!(part.payload_bytes(), payload);
		assert_eq!(part.route_format(), format);
		assert_eq!(part.is_image(), is_image);
		part.validate().unwrap();
		// A frame keeps the shape of the sent part without its payload.
		let (sent, frame) = (part.openrouter(), part.part_frame());
		assert_eq!(sent["type"], frame["type"]);
		if payload > 0 {
			assert!(!frame.to_string().contains("iVBOR"));
			assert!(frame.to_string().len() <= sent.to_string().len());
		}
	}
}

#[test]
fn the_same_image_has_one_digest_however_it_is_held() {
	let raw = ContentPart::from_media("image/png", PNG.to_vec()).unwrap();
	let digest = |part: ContentPart| request(vec![part]).inference_digest();
	assert_eq!(digest(raw), digest(encoded()));
	assert_ne!(digest(handle("image/png")), digest(handle("image/webp")));
	assert_ne!(digest(handle("audio/wav")), digest(handle("audio/mpeg")));
	let audio = ContentPart::from_media("audio/wav", WAV.to_vec()).unwrap();
	let text = || ContentPart::Text("a".into());
	assert_ne!(
		request(vec![audio.clone(), text()]).inference_digest(),
		request(vec![text(), audio]).inference_digest()
	);
}

#[test]
fn the_streamed_metadata_digest_equals_the_digest_of_the_whole_value() {
	let tool = crate::tool::provider_tools::declaration("openrouter:datetime").unwrap();
	let mut full = request(vec![]);
	full.instructions = "Work".into();
	full.in_history_exposure = true;
	full.input_format = InputFormat::Responses;
	full.max_output_tokens = Some(7);
	full.tool_choice_none = true;
	full.response_format = Some(json!({"type": "json_object"}));
	full.cache_breakpoints = true;
	full.cache_ttl = Some(cache::ResolvedCacheTtl::OneHour);
	full.provider_tools = vec![crate::tool::provider_tools::PinnedTool {
		tool_type: tool.tool_type.into(),
		binding: tool.defaults(),
	}];
	for request in [full, request(vec![])] {
		assert_eq!(
			request.source_request_digest().unwrap(),
			crate::registry::rules::digest(&serde_json::to_value(&request).unwrap())
		);
	}
}

#[test]
fn a_request_is_refused_for_tools_named_twice_and_a_ttl_without_breakpoints() {
	let tool = crate::tool::provider_tools::declaration("openrouter:datetime").unwrap();
	let pinned = crate::tool::provider_tools::PinnedTool {
		tool_type: tool.tool_type.into(),
		binding: tool.defaults(),
	};
	let refused = |request: ModelRequest| request.validate().unwrap_err().to_string();
	request(vec![]).validate().unwrap();
	let mut twice = request(vec![]);
	twice.provider_tools = vec![pinned.clone(), pinned];
	assert!(refused(twice).contains("duplicate Provider tool"));
	let mut ttl = request(vec![]);
	ttl.cache_ttl = Some(cache::ResolvedCacheTtl::FiveMinutes);
	assert!(refused(ttl).contains("cache TTL requires"));
	let mut sampling = request(vec![]);
	sampling.context = ModelContext::Sampling(SamplingContext {
		sampling_messages: vec![],
	});
	sampling.cache_breakpoints = true;
	assert!(refused(sampling).contains("Run step request"));
	let broken = ContentPart::Image {
		media_type: "image/png".into(),
		bytes: b"no".to_vec(),
	};
	assert!(refused(request(vec![broken])).contains("file signature"));
}

#[test]
fn cache_markers_are_found_in_message_parts_only() {
	let body = |part: Value| json!({"messages": [{"content": "text"}, {"content": [part]}]});
	assert_eq!(cache_control(), json!({"type": "ephemeral"}));
	for (body, marked, extended) in [
		(json!({}), false, false),
		(body(json!({"text": "a"})), false, false),
		(body(json!({"cache_control": cache_control()})), true, false),
		(
			body(json!({"cache_control":
				cache_control_for(Some(cache::ResolvedCacheTtl::OneHour))})),
			true,
			true,
		),
	] {
		assert_eq!(has_breakpoints(&body), marked, "{body}");
		assert_eq!(has_extended_cache_ttl(&body), extended, "{body}");
	}
}

#[test]
fn nul_is_removed_from_every_kind_of_kept_reasoning() {
	for reasoning in [
		reasoning::Reasoning::ChatDetails {
			details: vec![json!({"text": "a\u{0}", "b\u{0}": 1})],
		},
		reasoning::Reasoning::Responses {
			items: vec![json!(["a\u{0}"])],
		},
		reasoning::Reasoning::ChatText {
			field: serde_json::from_value(json!("reasoning")).unwrap(),
			text: "a\u{0}".into(),
		},
	] {
		let mut response = ModelResponse {
			reasoning: Some(reasoning),
			..Default::default()
		};
		assert_eq!(response.sanitize_for_storage(), 0);
		let stored = serde_json::to_string(&response).unwrap();
		assert!(!stored.contains("\\u0000"), "{stored}");
		assert!(stored.contains('\u{FFFD}'), "{stored}");
	}
}
