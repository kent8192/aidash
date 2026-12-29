use super::*;
use crate::registry::{Bookmark, knowledge::visible_documents};
use rstest::rstest;

fn document(name: &str, text: &str) -> ReferenceDocument {
	serde_json::from_value(json!({"name":name,"media_type":"text/plain","text":text})).unwrap()
}

fn book(name: &str, size: u64, pages: u32) -> ReferenceDocument {
	let mut document: ReferenceDocument =
		serde_json::from_value(json!({"name":name,"media_type":"application/pdf"})).unwrap();
	document.text_size = Some(size);
	document.text_digest = Some("digest".into());
	document.pages = Some(pages);
	document
}

#[rstest]
#[case::small_quota(8_000, 2_000, 2_000)]
#[case::large_quota(400_000, FULL_LOAD_BYTES, 100_000)]
fn budgets_come_from_the_stable_prefix_quota(
	#[case] quota: usize,
	#[case] full_below: usize,
	#[case] contents: usize,
) {
	assert_eq!(
		Budget::from_stable_quota(quota),
		Budget {
			full_below,
			contents
		}
	);
}

#[test]
fn a_small_set_is_sent_exactly_as_before() {
	let documents = vec![document("a.txt", "alpha"), document("b.txt", "beta")];
	let listed = Listed::all("source", "1.0.0", documents.clone());
	let budget = Budget::from_stable_quota(400_000);
	assert!(may_load_full(&listed, &budget));
	assert_eq!(
		render(&listed, &budget).unwrap(),
		visible_documents(&documents).unwrap()
	);
}

#[test]
fn the_threshold_is_strict() {
	let documents = vec![document("a.txt", "alpha")];
	let full = visible_documents(&documents).unwrap();
	let size = full.to_string().len();
	let listed = Listed::all("source", "1.0.0", documents);
	let below = Budget {
		full_below: size + 1,
		contents: 10_000,
	};
	assert_eq!(render(&listed, &below).unwrap(), full);
	let at = Budget {
		full_below: size,
		contents: 10_000,
	};
	let contents = render(&listed, &at).unwrap();
	assert!(contents["table_of_contents"].is_array());
	assert!(!may_load_full(&listed, &at));
}

#[test]
fn a_stored_text_that_is_not_loaded_is_never_sent_whole() {
	let listed = Listed::all("source", "1.0.0", vec![book("tiny.pdf", 4, 1)]);
	let budget = Budget::from_stable_quota(400_000);
	assert!(may_load_full(&listed, &budget));
	let value = render(&listed, &budget).unwrap();
	assert!(value["table_of_contents"].is_array());
	let mut loaded = listed.clone();
	loaded[0].document.text = "text".into();
	assert!(render(&loaded, &budget).unwrap().is_array());
}

#[test]
fn a_large_set_lists_each_document_on_one_line() {
	let mut first = book("Strategy.pdf", 400_000, 312);
	first.bookmarks = vec![
		Bookmark {
			title: "Part 1".into(),
			page: 5,
			level: 0,
		},
		Bookmark {
			title: "1.1 Detail".into(),
			page: 6,
			level: 1,
		},
		Bookmark {
			title: "Part 2".into(),
			page: 140,
			level: 0,
		},
	];
	let listed = Listed::all(
		"source",
		"1.0.0",
		vec![first, book("Notes.pdf", 20_000, 10)],
	);
	let budget = Budget::from_stable_quota(400_000);
	assert!(!may_load_full(&listed, &budget));
	let value = render(&listed, &budget).unwrap();
	assert_eq!(value["documents"], 2);
	assert!(value.get("omitted").is_none());
	let lines = value["table_of_contents"].as_array().unwrap();
	assert_eq!(
		lines[0],
		format!(
			"{} | Strategy.pdf | 312 pages | 400000 bytes | bookmarks: Part 1 (p. 5); Part 2 (p. 140)",
			listed[0].file_id()
		)
	);
	assert!(lines[1].as_str().unwrap().contains("Notes.pdf | 10 pages"));
	let example = value["instruction"]
		.as_str()
		.unwrap()
		.split_once("file_read ")
		.unwrap()
		.1
		.split_whitespace()
		.next()
		.unwrap()
		.replace("<file_id>", &listed[0].file_id().to_string());
	let read: crate::capabilities::files::FileRead = serde_json::from_str(&example).unwrap();
	assert_eq!(read.file_id, listed[0].file_id());
	assert_eq!(
		read.scope,
		crate::capabilities::operations::FileScope::ReferenceDocuments
	);
	assert_eq!(
		read.representation,
		crate::capabilities::files::Representation::Text
	);
	// The same set renders the same bytes on every step.
	assert_eq!(
		render(&listed, &budget).unwrap().to_string(),
		value.to_string()
	);
}

#[test]
fn a_table_of_contents_that_would_pass_its_budget_says_what_it_leaves_out() {
	let listed = Listed::all(
		"source",
		"1.0.0",
		(0..200)
			.map(|index| book(&format!("book-{index:03}.pdf"), 100_000, 300))
			.collect(),
	);
	let budget = 4_000;
	let value = contents(&listed, budget);
	assert!(value.to_string().len() <= budget);
	let shown = value["table_of_contents"].as_array().unwrap().len();
	assert!(shown > 0 && shown < 200);
	assert_eq!(value["omitted"], 200 - shown);
	let hint = value["list_omitted"].as_str().unwrap();
	assert!(hint.starts_with(&format!("{} more documents", 200 - shown)));
	assert!(hint.contains("\"scope\":\"reference_documents\",\"mode\":\"path\",\"query\":\"\""));
}

#[test]
fn file_ids_name_one_document_of_one_source_version() {
	let id = file_id("source", "1.0.0", 0);
	assert_eq!(id, file_id("source", "1.0.0", 0));
	assert_ne!(id, file_id("source", "1.0.0", 1));
	assert_ne!(id, file_id("source", "1.0.1", 0));
	assert_ne!(id, file_id("other", "1.0.0", 0));
}

#[test]
fn images_are_listed_by_name_without_a_file_id() {
	let image: ReferenceDocument = serde_json::from_value(
		json!({"name":"chart.png","media_type":"image/png","image_digest":"d","image_size":3}),
	)
	.unwrap();
	let listed = Listed::all("source", "1.0.0", vec![image]);
	assert_eq!(line(&listed[0]), "chart.png | image");
	assert_eq!(listed[0].extracted_bytes(), 0);
}
