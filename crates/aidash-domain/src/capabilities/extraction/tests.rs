use super::*;

#[test]
fn a_document_gets_30_s_a_page_plus_its_start_allowance() {
	// A 630-page book gets 120 + 630 x 30 s with no operator setting.
	assert_eq!(document_seconds(630), 19_020);
	assert_eq!(document_seconds(1), 150);
	assert_eq!(document_seconds(0), DOCUMENT_START_SECONDS);
}

#[test]
fn extraction_accepts_parser_results_and_rejects_transient_and_removed_states() {
	for state in [
		"ready",
		"non_extractable",
		"encrypted",
		"expanded_size_limit",
	] {
		assert!(state_supported(state), "{state}");
	}
	for state in [
		"page_limit",
		"text_limit",
		"file_limit",
		"output_limit",
		"running",
		"unknown",
	] {
		assert!(!state_supported(state), "{state}");
	}
}

#[test]
fn a_page_target_names_one_page_or_one_cell_range() {
	let sheet = |cell_range: Option<&str>| VisualOptions {
		sheet: Some("Q3".into()),
		cell_range: cell_range.map(Into::into),
		..VisualOptions::default()
	};
	let page = PageTarget::new(Some(3), VisualOptions::default(), false).unwrap();
	assert_eq!((page.page, page.text_only), (3, false));
	assert_eq!(
		PageTarget::new(None, sheet(Some("A1:C9")), false)
			.unwrap()
			.page,
		1
	);
	let list = VisualOptions {
		list_sheets: true,
		..VisualOptions::default()
	};
	assert!(
		PageTarget::new(None, list.clone(), false)
			.unwrap()
			.text_only
	);

	for (page, visual) in [
		(None, VisualOptions::default()),
		(Some(0), VisualOptions::default()),
		(Some(1), list),
		(Some(1), sheet(Some("A1:C9"))),
		(None, sheet(Some(""))),
	] {
		assert!(PageTarget::new(page, visual, false).is_err());
	}
}
