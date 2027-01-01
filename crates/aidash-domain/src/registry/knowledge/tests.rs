use super::*;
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
		Some("03867aea70acaf4c5dce37a76cf5a04dab1716d6ff70bf03761c439daa8be984")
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
fn reference_set_validates_every_image_before_it_can_be_stored() {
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
fn visible_references_list_images_by_name_without_their_bytes() {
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
fn image_bytes_are_kept_separate_from_the_reference_metadata() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let png = b"\x89PNG\r\n\x1a\nprivate-image-bytes";
	let documents: Vec<ReferenceDocument> = serde_json::from_value(serde_json::json!([
		{"name":"first.png","media_type":"image/png","data_base64":STANDARD.encode(png)},
		{"name":"second.png","media_type":"image/png","data_base64":STANDARD.encode(png)}
	]))
	.unwrap();
	let (metadata, bytes) = canonical_documents(&documents).unwrap();
	assert!(metadata.iter().all(|doc| doc.data_base64.is_none()));
	assert_eq!(bytes[0]["data_base64"], STANDARD.encode(png));
	assert_eq!(bytes[0]["media_type"], "image/png");
	assert_eq!(bytes[0]["size"], png.len());
	assert_eq!(
		bytes[0]["sha256"],
		"963901f0df514bf3c0a03ab9d1de8adfd70ad53f86bf0ef246ac6edcc64d0561"
	);
	assert_eq!(
		metadata[0].image_digest.as_deref(),
		bytes[0]["sha256"].as_str()
	);
}

fn document(value: serde_json::Value) -> ReferenceDocument {
	serde_json::from_value(value).unwrap()
}

#[test]
fn private_image_documents_are_found_before_a_copy() {
	use serde_json::json;
	for (documents, images) in [
		(
			json!([{"media_type": "text/plain"}, {"media_type": "image/png"}]),
			true,
		),
		(
			json!([{"media_type": "text/plain", "data_base64": "AAEC"}]),
			true,
		),
		(
			json!([{"media_type": "text/plain", "data_base64": null}]),
			false,
		),
		(json!([]), false),
		(json!({"media_type": "image/png"}), false),
	] {
		assert_eq!(contains_images(&documents), images, "{documents}");
	}
}

#[test]
fn an_uploaded_document_waits_for_its_text_and_an_uploaded_image_does_not() {
	use serde_json::json;
	let original = json!({"digest": "a".repeat(64), "size": 9});
	let pdf = json!({"name": "a.pdf", "media_type": "application/pdf", "original": original});
	let documents = [
		document(json!({"name": "note.txt", "media_type": "text/plain", "text": "a"})),
		document(pdf.clone()),
		document(json!({"name": "a.png", "media_type": "image/png", "original": original})),
	];
	assert_eq!(
		documents.each_ref().map(awaits_extraction),
		[false, true, false]
	);
	let started = new_extractions(&documents);
	assert_eq!(
		started
			.iter()
			.map(|new| (new.document_index, new.state))
			.collect::<Vec<_>>(),
		[
			(1, extraction::ExtractionState::Extracting),
			(2, extraction::ExtractionState::Ready)
		]
	);
	assert_eq!(started[0].media_type, "application/pdf");
	assert_eq!(started[0].original.size, 9);

	validate_with_originals(&[document(pdf.clone())], &[0]).unwrap();
	for (field, value) in [
		("text", json!("early")),
		("pages", json!(3)),
		("bookmarks", json!([{"title": "a", "page": 1}])),
		("media_type", json!("application/zip")),
	] {
		let mut early = pdf.clone();
		early[field] = value;
		let refused = validate_with_originals(&[document(early)], &[0]).unwrap_err();
		assert!(
			refused.to_string().contains("uploaded reference document"),
			"{field}: {refused}"
		);
	}
}

#[test]
fn a_text_document_may_not_hide_nul_or_an_unreadable_type() {
	use serde_json::json;
	for (field, value, message) in [
		("text", json!("a\u{0}"), "NUL"),
		("name", json!("  "), "name"),
		("name", json!("n".repeat(256)), "name"),
		("media_type", json!("application/zip"), "use PDF"),
		("text_size", json!(1), "read-only"),
		("image_size", json!(1), "read-only"),
	] {
		let mut raw = json!({"name": "a.txt", "media_type": "text/plain", "text": "a"});
		raw[field] = value;
		let refused = validate(&[document(raw)]).unwrap_err().to_string();
		assert!(refused.contains(message), "{field}: {refused}");
	}
	assert_eq!(digest(&json!(null)).len(), 64);
	assert_ne!(digest(&json!(null)), digest(&json!("")));
}
