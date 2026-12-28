use super::*;
#[test]
fn reference_matches_are_ranked_and_limited_across_sources() {
	use crate::registry::bindings::QualifiedRef;
	let source = |id: &str| QualifiedRef {
		registry_deployment: "node".into(),
		id: id.into(),
		version: "1.0.0".into(),
	};
	let item = |document_index, score| ImageMatch {
		document_index,
		score,
		name: "image".into(),
		media_type: "image/png".into(),
		size: 1,
		digest: "digest".into(),
	};
	let ranked = rank_matches(
		vec![
			(source("b"), item(0, 0.9)),
			(source("a"), item(2, 0.9)),
			(source("a"), item(1, 0.9)),
			(source("a"), item(0, 0.5)),
		],
		2,
	);
	assert_eq!(
		ranked
			.iter()
			.map(|(source, item)| (source.id.as_str(), item.document_index))
			.collect::<Vec<_>>(),
		vec![("a", 1), ("a", 2)]
	);
}

#[test]
fn reference_matches_use_only_tokens_remaining_after_thread_results() {
	let first = serde_json::json!({"name":"first.png"});
	let second = serde_json::json!({"name":"second.png"});
	let one_cost = crate::context::estimated_tokens(
		&serde_json::json!({"reference_matches":[first.clone()],"reference_truncated":false})
			.to_string(),
	);
	let (kept, truncated) = fit_reference_matches(vec![first.clone(), second], 100, 100 + one_cost);
	assert_eq!(kept, vec![first]);
	assert!(truncated);
	assert!(
		fit_reference_matches(vec![serde_json::json!({"name":"x"})], 100, 100)
			.0
			.is_empty()
	);
}
#[rstest::rstest]
fn documents_are_validated_without_size_or_count_caps() {
	let mut docs: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"personal.pdf","media_type":"application/pdf","text":"Reference data"}
	]))
	.unwrap();
	assert!(validate(&docs).is_ok());
	docs[0].name = "invalid\0name".into();
	assert!(validate(&docs).unwrap_err().to_string().contains("NUL"));
	docs[0].name = "personal.pdf".into();
	// A PDF without a text layer registers; its pages are read as images.
	docs[0].text.clear();
	assert!(validate(&docs).is_ok());
	docs[0].media_type = "text/plain".into();
	assert!(validate(&docs).is_err());
	docs[0].media_type = "application/pdf".into();
	// The 64 KiB and 8-document caps are gone (#1168).
	docs[0].text = "x".repeat(4 * 1024 * 1024);
	docs.extend((0..40).map(|index| {
		serde_json::from_value(
			serde_json::json!({"name":format!("{index}.txt"),"media_type":"text/plain","text":"y"}),
		)
		.unwrap()
	}));
	assert!(validate(&docs).is_ok());
	assert!(validate(&[]).is_err());
}

#[test]
fn bookmarks_point_at_a_page_of_the_document() {
	let mut docs: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"book.pdf","media_type":"application/pdf","text":"t","pages":10,
		 "bookmarks":[{"title":"Intro","page":1},{"title":"End","page":10,"level":1}]}
	]))
	.unwrap();
	assert!(validate(&docs).is_ok());
	docs[0].bookmarks[0].page = 11;
	assert!(validate(&docs).is_err());
	docs[0].bookmarks[0].page = 0;
	assert!(validate(&docs).is_err());
}

#[test]
fn stored_text_metadata_is_read_only_and_text_is_kept_apart() {
	let documents: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"notes.txt","media_type":"text/plain","text":"Evidence"}
	]))
	.unwrap();
	let (canonical, _) = canonical_documents(&documents).unwrap();
	assert!(canonical[0].text.is_empty());
	assert_eq!(canonical[0].text_size, Some(8));
	assert_eq!(
		canonical[0].text_digest.as_deref(),
		Some(crate::semantic::indexing::content_digest_bytes(b"Evidence").as_str())
	);
	assert!(
		validate(&canonical)
			.unwrap_err()
			.to_string()
			.contains("read-only")
	);
	let texts = stored_texts(&documents);
	assert_eq!(texts.len(), 1);
	assert_eq!(texts[0].document_index, 0);
	assert_eq!(texts[0].text, "Evidence");
	assert_eq!(Some(texts[0].sha256.clone()), canonical[0].text_digest);
	// Bookkeeping never reaches a request.
	let mut loaded = canonical[0].clone();
	loaded.text = "Evidence".into();
	loaded.original = Some(crate::registry::DocumentOriginal {
		digest: "a".repeat(64),
		size: 8,
	});
	let visible = visible_documents(&[loaded]).unwrap();
	assert!(visible[0].get("text_size").is_none());
	assert!(visible[0].get("text_digest").is_none());
	assert!(visible[0].get("original").is_none());
	assert_eq!(visible[0]["text"], "Evidence");
}

#[test]
fn a_submitted_document_names_no_upload_or_original() {
	// Only the server resolves an upload and records an original (#1168).
	for field in [
		serde_json::json!({"upload_id": uuid::Uuid::nil()}),
		serde_json::json!({"original": {"digest": "a".repeat(64), "size": 1}}),
	] {
		let mut value =
			serde_json::json!({"name":"plan.md","media_type":"text/plain","text":"plan"});
		value
			.as_object_mut()
			.unwrap()
			.extend(field.as_object().unwrap().clone());
		let document: ReferenceDocument = serde_json::from_value(value).unwrap();
		assert!(
			validate(&[document])
				.unwrap_err()
				.to_string()
				.contains("read-only")
		);
	}
}

#[test]
fn reference_images_require_valid_original_bytes_and_no_extracted_text() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let png = b"\x89PNG\r\n\x1a\nreference-image";
	let document: ReferenceDocument = serde_json::from_value(serde_json::json!({
		"name":"chart.png", "media_type":"image/png", "data_base64":STANDARD.encode(png)
	}))
	.unwrap();
	assert_eq!(
		image_bytes(&document).unwrap().as_deref(),
		Some(png.as_slice())
	);
	assert!(validate(std::slice::from_ref(&document)).is_ok());
	let mut spoofed = document.clone();
	spoofed.media_type = "image/jpeg".into();
	assert!(image_bytes(&spoofed).is_err());
	let mut mixed = document.clone();
	mixed.text = "not an image description".into();
	assert!(image_bytes(&mixed).is_err());
	let mut invalid = document;
	invalid.data_base64 = Some("%%%".into());
	assert!(image_bytes(&invalid).is_err());
}

#[test]
fn reference_set_validates_every_image_before_it_can_be_embedded() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nimage");
	let mut docs: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"good.png","media_type":"image/png","data_base64":png},
		{"name":"bad.png","media_type":"image/png","data_base64":"%%%"}
	]))
	.unwrap();
	assert!(validated_images(&docs).is_err());
	docs.pop();
	let images = validated_images(&docs).unwrap();
	assert_eq!(images.len(), 1);
	assert_eq!(images[0].document_index, 0);
}

#[test]
fn automatic_reference_context_lists_images_by_name_without_their_bytes() {
	let documents: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"notes.txt","media_type":"text/plain","text":"Evidence"},
		{"name":"photo.png","media_type":"image/png","data_base64":"c2VjcmV0"}
	]))
	.unwrap();
	let context = visible_documents(&documents).unwrap();
	assert_eq!(context[0]["text"], "Evidence");
	assert_eq!(context[1], serde_json::json!({"name":"photo.png"}));
	assert!(!context.to_string().contains("c2VjcmV0"));
}

#[test]
fn private_image_collection_ranks_only_its_own_vectors_and_never_contains_bytes() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let png = b"\x89PNG\r\n\x1a\nprivate-image-bytes";
	let documents: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"first.png","media_type":"image/png","data_base64":STANDARD.encode(png)},
		{"name":"second.png","media_type":"image/png","data_base64":STANDARD.encode(png)}
	]))
	.unwrap();
	let embedding: crate::registry::Entry = serde_json::from_value(serde_json::json!({
		"id":"embed","version":"1.0.0","kind":"embedding","name":{"en":"Embed"},"description":{"en":"Embed"},
		"config":{"provider":"openai_compatible","endpoint":"https://example.com","model":"test","model_version":"1","dimensions":2,"inputs":["text","image"]}
	})).unwrap();
	let index = ImageCollection::new(
		"agent",
		"1.0.0",
		embedding,
		&documents,
		vec![vec![1.0, 0.0], vec![0.0, 1.0]],
	)
	.unwrap();
	let matches = index.search("agent", "1.0.0", &[0.0, 1.0], 2).unwrap();
	assert_eq!(
		matches
			.iter()
			.map(|item| item.name.as_str())
			.collect::<Vec<_>>(),
		["second.png", "first.png"]
	);
	assert!(index.search("other", "1.0.0", &[0.0, 1.0], 2).is_err());
	assert!(index.search("agent", "2.0.0", &[0.0, 1.0], 2).is_err());
	let (metadata, bytes) = canonical_documents(&documents).unwrap();
	assert!(metadata.iter().all(|doc| doc.data_base64.is_none()));
	assert_eq!(bytes[0]["data_base64"], STANDARD.encode(png));
	assert_eq!(bytes[0]["media_type"], "image/png");
	assert_eq!(bytes[0]["size"], png.len());
	assert_eq!(
		bytes[0]["sha256"],
		crate::semantic::indexing::content_digest_bytes(png)
	);
	assert!(
		index
			.verify("agent", "1.0.0", &index.embedding, &metadata)
			.is_ok()
	);
	let mut changed = metadata;
	changed[0].name = "renamed.png".into();
	assert!(
		index
			.verify("agent", "1.0.0", &index.embedding, &changed)
			.is_err()
	);
	let encoded = serde_json::to_string(&index).unwrap();
	assert!(!encoded.contains("private-image-bytes"));
	assert!(!encoded.contains(&STANDARD.encode(png)));
}
