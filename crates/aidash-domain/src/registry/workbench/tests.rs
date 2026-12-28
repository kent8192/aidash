use super::*;
use rstest::{fixture, rstest};
#[fixture]
fn entry() -> Entry {
	serde_json::from_value(json!({"id":"managed","version":"1.0.0","kind":"agent","name":{},"description":{},"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"","bindings":[],"remove_default":[]}})).unwrap()
}
#[rstest]
fn release_note_limit_counts_utf8_bytes(entry: Entry) {
	let notes = "é".repeat(4096);
	assert!(check_content(&entry, &[], &notes).is_ok());
	assert_eq!(
		check_content(&entry, &[], &(notes + "a")).unwrap_err(),
		Error::Invalid("release notes exceed 8 KiB".into())
	);
}
#[rstest]
fn malformed_agent_config_is_invalid(mut entry: Entry) {
	// An empty config is a valid Agent now that the model is optional (#1154).
	entry.config = json!({"instructions": "Work", "unknown_field": true});
	assert!(matches!(
		check_content(&entry, &[], ""),
		Err(Error::Invalid(_))
	));
}
#[rstest]
fn document_changes_invalidate_previous_sharing_acknowledgement() {
	let documents = json!([{ "id":"doc","text":"old" }]);
	let share = Some((true, digest(&documents)));
	assert!(current_share(&documents, share.clone()).is_some());
	assert!(current_share(&json!([{ "id":"doc","text":"new" }]), share).is_none());
}
