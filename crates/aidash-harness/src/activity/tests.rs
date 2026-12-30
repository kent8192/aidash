use super::*;
use rstest::rstest;
use uuid::Uuid;

fn told(name: &str, arguments: Value, result: Value) -> (Option<String>, Value, NewContent) {
	let notes = (name == "memory_lookup").then_some((2, true));
	let call = Answered {
		kind: RunActivityKind::ToolCall,
		call_id: "call-1",
		name,
		arguments: &arguments,
		result: &result,
		source_bytes: None,
		notes,
		started_at: DateTime::UNIX_EPOCH,
	};
	let (summary, content) = seen(&call);
	assert_eq!(content.tool_call_id.as_deref(), Some("call-1"));
	(status(&result), Value::Object(summary.payload()), content)
}

/// The Agent reads that its command was carried out. People read whether it succeeded.
#[rstest]
#[case::succeeded(json!({"exit_code": 0, "stdout": "ok\n", "stderr": ""}), "done", "ok\n")]
#[case::failed(json!({"exit_code": 101, "stdout": "one", "stderr": "two"}), "failed", "one\ntwo")]
#[case::killed(json!({"exit_code": null, "status": "timed_out", "stdout": "one\n"}), "failed", "one\n")]
fn a_command_shows_why_it_ran_and_how_it_ended(
	#[case] data: Value,
	#[case] expected: &str,
	#[case] output: &str,
) {
	let arguments = json!({
		"command": "cargo test\necho done", "cwd": "crates/a", "description": "Run the unit tests"
	});
	let (status, summary, content) = told(
		"shell",
		arguments,
		json!({"status": "done", "data": data.clone()}),
	);
	assert_eq!(status.as_deref(), Some(expected));
	assert_eq!(summary["tool_name"], "shell");
	assert_eq!(summary["tool_call_id"], "call-1");
	assert_eq!(summary["description"], "Run the unit tests");
	assert_eq!(summary["command_preview"], "cargo test");
	assert_eq!(
		summary.get("exit_code"),
		data.get("exit_code").filter(|code| !code.is_null())
	);
	assert_eq!(
		content.input.as_deref(),
		Some("# cwd: crates/a\ncargo test\necho done")
	);
	assert_eq!(content.output.as_deref(), Some(output));
}

#[test]
fn a_refusal_shows_its_reason() {
	let (status, summary, content) = told(
		"code_interpreter",
		json!({"code": "print(1)"}),
		json!({"status": "rejected", "error": {"code": "no_runner", "message": "No Runner is free"}}),
	);
	assert_eq!(status.as_deref(), Some("rejected"));
	assert!(has_failed("rejected") && !has_failed("done"));
	assert_eq!(summary["command_preview"], "print(1)");
	assert_eq!(content.input.as_deref(), Some("print(1)"));
	assert!(content.output.unwrap().contains("No Runner is free"));
}

#[test]
fn a_change_to_a_file_is_a_diff() {
	let (_, summary, content) = told(
		"apply_patch",
		json!({"path": "src/a.rs", "old_text": "one\ntwo\n", "new_text": "one\n2\n3\n"}),
		json!({"status": "done", "data": {"replacements": 1}}),
	);
	assert_eq!(
		summary,
		json!({
			"tool_name": "apply_patch", "tool_call_id": "call-1", "path": "src/a.rs",
			"added_lines": 2, "removed_lines": 1
		})
	);
	let diff = content.diff.unwrap();
	for line in ["src/a.rs", "-two", "+2", "+3"] {
		assert!(diff.contains(line), "{line}: {diff}");
	}
	assert_eq!(content.input.as_deref(), Some("src/a.rs"));
	assert!(content.output.unwrap().contains("replacements"));
}

#[rstest]
#[case::text(json!({"content": "a\nb\n"}), "+a", Some(2))]
#[case::bytes(json!({"content_base64": "AAAA"}), "Binary content, 3 bytes", None)]
fn a_saved_file_shows_what_was_written(
	#[case] mut arguments: Value,
	#[case] shown: &str,
	#[case] added: Option<u64>,
) {
	arguments["path"] = json!("notes/a.md");
	let file = Uuid::new_v4();
	arguments["file_id"] = json!(file);
	let (_, summary, content) = told(
		"file_save",
		arguments,
		json!({"status": "done", "data": {"file_id": file, "version": 3}}),
	);
	assert_eq!(summary["added_lines"].as_u64(), added);
	assert!(content.diff.unwrap().contains(shown));
	assert_eq!(content.sources, [SharedSource::File(file.into())].into());
	let input = content.input.unwrap();
	assert!(input.contains("notes/a.md") && !input.contains("content"));
}

/// Its texts have to go when a person withdraws the version.
#[test]
fn a_step_names_the_artifact_version_whose_bytes_it_holds() {
	let artifact = Uuid::new_v4();
	let version = ArtifactVersionRef {
		artifact_id: artifact.into(),
		version: 2,
	};
	let (_, summary, content) = told(
		"artifact_publish",
		json!({"name": "report.md", "content": "# Report"}),
		json!({"status": "done", "data": {"id": artifact, "version": 2}}),
	);
	assert_eq!(content.sources, [SharedSource::Artifact(version)].into());
	assert_eq!(
		(&summary["artifact_id"], &summary["version"]),
		(&json!(artifact), &json!(2))
	);
	assert!(content.diff.unwrap().contains("# Report"));

	let (_, _, content) = told(
		"file_read",
		json!({"artifact_id": artifact, "version": 2}),
		json!({"status": "done", "data": {"content": "# Report"}}),
	);
	assert_eq!(content.sources, [SharedSource::Artifact(version)].into());
	assert_eq!(content.output.as_deref(), Some("# Report"));
}

/// A note stays in the Memory. What a lookup found is told by its number alone.
#[test]
fn a_lookup_never_shows_the_notes_it_found() {
	let (_, summary, content) = told(
		"memory_lookup",
		json!({"query": "OCR"}),
		json!({"status": "done", "data": {
			"notes": [{"title": "Scanner", "body": "Use 300 dpi"}, {"title": "b", "body": "c"}],
			"has_more": true
		}}),
	);
	assert_eq!(
		summary,
		json!({
			"tool_name": "memory_lookup", "tool_call_id": "call-1", "query": "OCR",
			"note_count": 2, "has_more": true
		})
	);
	assert_eq!((content.diff, content.output), (None, None));
	assert!(!content.input.unwrap().contains("Scanner"));
}

#[test]
fn a_summary_stays_short() {
	let mut summary = Summary::new(Some("find"));
	let locations: Vec<_> = (0..8)
		.map(|_| json!({"path": "é".repeat(4_000), "line": 1}))
		.collect();
	summary.set("locations", json!(locations));
	summary.line("query", Some("first\nsecond"));
	let payload = summary.payload();
	assert_eq!(payload["query"], "first");
	assert!(payload.get("locations").is_none());
	assert!(json!(payload).to_string().len() <= MAX_SUMMARY_BYTES);
}

/// One answer can hold the text of several Files and Artifacts.
#[test]
fn a_call_remembers_every_source_it_names() {
	let (file, other, artifact) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let (_, _, content) = told(
		"file_search",
		json!({"query": "a", "file_id": file}),
		json!({"status": "done", "data": {"hits": [
			{"file_id": other, "text": "one"},
			{"artifact_id": artifact, "version": 2, "text": "two"},
			{"artifact_id": artifact, "text": "of no version"},
		]}}),
	);
	let version = ArtifactVersionRef {
		artifact_id: artifact.into(),
		version: 2,
	};
	assert_eq!(
		content.sources,
		[
			SharedSource::File(file.into()),
			SharedSource::File(other.into()),
			SharedSource::Artifact(version),
		]
		.into()
	);
}
