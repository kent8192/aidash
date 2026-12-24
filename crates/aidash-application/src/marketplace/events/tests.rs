use super::*;
use crate::marketplace::installations;
use crate::marketplace::installations::tests::{input, published, validation};
use aidash_domain::ForbiddenReason;
use chrono::{TimeZone, Utc};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;
fn event(kind: &str, data: serde_json::Value) -> Event {
	Event {
		sequence: 17,
		id: Uuid::nil(),
		node: None,
		thread_id: None,
		kind: kind.into(),
		data,
		created_at: Utc.timestamp_opt(1_700_000_000, 0).unwrap(),
	}
}
#[rstest]
#[tokio::test]
async fn audit_events_are_never_visible_and_do_not_read_distribution_state() {
	let mut scope = published();
	let visible = visible(
		&mut scope,
		&event("marketplace.audit", json!({"key":"package"})),
		"node",
	)
	.await
	.unwrap();
	assert!(!visible);
	assert_eq!(scope.calls, Vec::<String>::new());
}
#[rstest]
#[case::foreign_installation(json!({"installation":"private-installation","tenant":"other","revision":1}))]
#[case::missing_reference(json!({"tenant":"owner"}))]
#[tokio::test]
async fn foreign_or_unbound_events_do_not_load_installation_documents(
	#[case] data: serde_json::Value,
) {
	let mut scope = published();
	let visible = visible(&mut scope, &event("marketplace.installed", data), "node")
		.await
		.unwrap();
	assert!(!visible);
	assert_eq!(scope.calls, Vec::<String>::new());
}
#[rstest]
#[case::published("marketplace.published", true)]
#[case::shared("marketplace.distribution_changed", true)]
#[case::other("marketplace.other", false)]
#[tokio::test]
async fn recipient_frames_preserve_cursor_envelope_and_redact_legacy_publisher_subject(
	#[case] kind: &str,
	#[case] redact: bool,
) {
	// Arrange
	let mut scope = published();
	let source = event(kind, json!({"key":"package","actor":"private-subject"}));
	// Act
	let frame = frame(&mut scope, &source, "node").await.unwrap().unwrap();
	let received: serde_json::Value = serde_json::from_str(&frame).unwrap();
	// Assert
	assert_eq!(received["sequence"], 17);
	assert_eq!(received["id"], source.id.to_string());
	assert_eq!(received["type"], kind);
	assert_eq!(received["data"].get("actor").is_none(), redact);
	assert_eq!(source.data["actor"], "private-subject");
}
#[rstest]
#[tokio::test]
async fn oversized_utf8_recipient_frame_is_rejected_after_current_authorization() {
	let mut scope = published();
	let source = event(
		"marketplace.published",
		json!({"key":"package","content":"💡".repeat(16_384)}),
	);
	let result = frame(&mut scope, &source, "node").await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert!(scope.calls.iter().any(|c| c == "marketplace.read"));
}
#[rstest]
#[case::read_denied("thread.read",vec!["thread.read"])]
#[case::events_denied("thread.events",vec!["thread.read","thread.events"])]
#[case::resource_denied("thread_event_visible",vec!["thread.read","thread.events","thread_event_visible"])]
#[tokio::test]
async fn polling_applies_thread_and_event_authority_in_order(
	#[case] denied: &str,
	#[case] expected_calls: Vec<&str>,
) {
	let mut scope = published();
	scope.denied = Some(denied.into());
	let mut source = event("thread.changed", json!({}));
	source.thread_id = Some(Uuid::nil());
	let (result, _) = poll_events(&mut scope, vec![source], "node").await.unwrap();
	assert_eq!(result.len(), 0);
	assert_eq!(scope.calls, expected_calls);
}
#[rstest]
#[tokio::test]
async fn polling_keeps_event_order_and_hides_deployment_administrator_audit() {
	let mut scope = published();
	let mut thread = event("thread.changed", json!({}));
	thread.thread_id = Some(Uuid::nil());
	let (result, _) = poll_events(
		&mut scope,
		vec![
			event("marketplace.audit", json!({})),
			thread,
			event(
				"marketplace.published",
				json!({"key":"package","actor":"private-subject"}),
			),
		],
		"node",
	)
	.await
	.unwrap();
	assert_eq!(
		result.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
		vec!["thread.changed", "marketplace.published"]
	);
	assert_eq!(result[1].data, json!({"key":"package"}));
}
#[rstest]
#[case::retained_single(true, 1)]
#[case::inactive_list(false, 0)]
#[tokio::test]
async fn exact_retained_revision_remains_readable_without_following_active_alias(
	#[case] single: bool,
	#[case] expected: usize,
) {
	// Arrange: retained revision one has individual authority; selected pointer is two.
	let mut scope = published();
	let request = input(&scope);
	let installed = installations::install(&mut scope, &validation(), "package", &request, "node")
		.await
		.unwrap();
	scope
		.installations
		.get_mut(&installed.installation.id)
		.unwrap()
		.active_revision = Some(2);
	scope.calls.clear();
	// Act
	let result = registry_entries(&mut scope, vec![installed.entry], single, "node")
		.await
		.unwrap();
	// Assert: single reads retain exact content, discovery excludes inactive aliases.
	assert_eq!(result.len(), expected);
	assert_eq!(
		scope.calls.iter().any(|c| c == "selected_installation"),
		!single
	);
}
#[rstest]
#[tokio::test]
async fn state_keeps_previously_authorized_workspace_events_while_hiding_marketplace_audit() {
	let mut scope = published();
	scope.denied = Some("thread.read".into());
	let result = state_events(
		&mut scope,
		vec![
			event("thread.changed", json!({})),
			event("marketplace.audit", json!({})),
		],
		"node",
	)
	.await
	.unwrap();
	assert_eq!(
		result.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
		vec!["thread.changed"]
	);
	assert_eq!(scope.calls, Vec::<String>::new());
}

#[rstest]
#[tokio::test]
async fn the_second_filter_counts_the_events_a_node_stopped_confirming_since_the_first() {
	// Arrange: the Node that passed these events first no longer answers.
	let mut scope = published();
	scope.denied = Some("thread_event_silent".into());
	let events = (1..=3)
		.map(|_| {
			let mut event = event("thread.changed", json!({}));
			event.thread_id = Some(Uuid::nil());
			event
		})
		.collect();
	// Act
	let (visible, unconfirmed) = poll_events(&mut scope, events, "node").await.unwrap();
	// Assert
	assert!(visible.is_empty());
	assert_eq!(
		unconfirmed.into_entries(),
		vec![aidash_domain::unconfirmed::Unconfirmed {
			node: "aidash://other/silent".into(),
			kind: aidash_domain::unconfirmed::Kind::Event,
			thread_id: Uuid::nil(),
			count: 3,
		}]
	);
}
