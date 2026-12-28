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
