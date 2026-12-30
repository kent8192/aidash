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

#[test]
fn an_extraction_gets_30_s_a_page_plus_its_start_allowance() {
	// A 630-page book gets 120 + 630 x 30 s with no operator setting.
	assert_eq!(
		extraction_command(630),
		("python -I /opt/aidash/extract.py 18990".to_owned(), 19_020)
	);
	assert_eq!(count_command().1, 120);
	assert_eq!(document_seconds(1), 150);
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
fn an_operation_request_declares_its_output() {
	let command =
		render_command(&PageTarget::new(Some(3), VisualOptions::default(), false).unwrap());
	assert_eq!(command, "/opt/aidash/aidash-sandbox-tools render 3");
	let body = OperationRequest {
		operation: Uuid::from_u128(1),
		area: Uuid::from_u128(2),
		digest: "intent",
		code: &command,
		seconds: 600,
		file: Uuid::from_u128(3),
		size: 10,
		file_digest: "f",
		outputs: &[PAGE_IMAGE_OUTPUT],
		work_units: 1,
		release_on_ack: true,
	}
	.body();
	assert_eq!(body["outputs"], json!(["page.png"]));
	assert_eq!(body["work_units"], 1);
	assert_eq!(body["release_on_ack"], true);
	assert_eq!(body["files"][0]["path"], "original");
	assert_eq!(body["kind"], "shell");
}
