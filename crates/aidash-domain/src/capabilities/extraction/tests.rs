use super::*;
use base64::Engine as _;

fn observed(summary: Value) -> Value {
	let stdout = base64::engine::general_purpose::STANDARD.encode(summary.to_string());
	json!({"status":"completed","stdout":stdout,"truncated":false,
		"files":[{"path":"extracted.txt","size":12,"object_id":"a".repeat(64),"digest":"a".repeat(64)}]})
}

#[test]
fn a_summary_and_its_output_file_are_read_from_a_terminal_operation() {
	// Arrange
	let observed = observed(
		json!({"state":"ready","output":"extracted.txt","bytes":12,"page_count":600,
			"pages_without_text":[2],"skipped_pages":[7]}),
	);

	// Act
	let summary: Summary = summary(&observed).unwrap();
	let file = output_file(&observed, summary.output.as_deref().unwrap()).unwrap();

	// Assert
	assert_eq!(summary.page_count, Some(600));
	assert_eq!(summary.pages_without_text, vec![2]);
	assert_eq!(summary.skipped_pages, vec![7]);
	assert_eq!(file.size, 12);
	assert!(output_file(&observed, "page.png").is_none());
}

#[test]
fn a_truncated_summary_is_not_trusted() {
	let mut observed = observed(json!({"state":"ready"}));
	observed["truncated"] = json!(true);
	assert!(summary::<Summary>(&observed).is_none());
}
