//! Pointer-only `/_aidash/events` SSE frame builder and scope filter (#1658 d21, d38).
//!
//! Every emitted event carries only the data kind, Node, and opaque resource
//! identifier; payloads never carry Record data, titles, or secrets.
use crate::{Error, Result};
use aidash_application::preview::AppEventStream;
use aidash_domain::{app_api::AidashDataKind, nodes::NodeName};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

const MAX_POINTER_FIELD_BYTES: usize = 256;

/// One pointer-only invalidation notice eligible for `/_aidash/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataChangeNotice {
	pub id: String,
	pub kind: AidashDataKind,
	pub node: NodeName,
	pub resource_id: String,
	pub occurred_at: DateTime<Utc>,
}

fn sanitize_pointer_token(raw: &str, field: &str) -> Result<String> {
	let trimmed = raw.trim();
	if trimmed.is_empty()
		|| trimmed.len() > MAX_POINTER_FIELD_BYTES
		|| trimmed.chars().any(char::is_control)
	{
		return Err(Error::Invalid(format!(
			"SSE notice field '{field}' is empty, oversized, or contains control characters"
		)));
	}
	Ok(trimmed.to_owned())
}

/// Returns `true` only when `notice` matches the stream's declared Aidash data
/// kinds, the Placement's narrowed Node set, and the viewer's live readable Nodes.
pub fn should_deliver_notice(
	stream: &AppEventStream,
	notice: &DataChangeNotice,
	viewer_readable_nodes: &BTreeSet<NodeName>,
) -> bool {
	stream.declared_kinds.contains(&notice.kind)
		&& stream.allowed_nodes.contains(&notice.node)
		&& viewer_readable_nodes.contains(&notice.node)
}

/// Formats one validated pointer-only SSE event frame.
pub fn format_sse_frame(notice: &DataChangeNotice) -> Result<String> {
	let event_id = sanitize_pointer_token(&notice.id, "id")?;
	let resource_id = sanitize_pointer_token(&notice.resource_id, "resource_id")?;
	let event_name = notice.kind.as_str();
	let payload = json!({
		"kind": event_name,
		"node": notice.node.as_str(),
		"resource_id": resource_id,
		"occurred_at": notice.occurred_at.to_rfc3339(),
	});
	Ok(format!(
		"id: {event_id}\nevent: {event_name}\ndata: {payload}\n\n"
	))
}

/// Filters `notices` through Placement scope, Declared Effects, and live viewer
/// authority, formatting only authorized pointer-only SSE frames.
pub fn filter_notice_frames(
	stream: &AppEventStream,
	notices: &[DataChangeNotice],
	viewer_readable_nodes: &BTreeSet<NodeName>,
) -> Result<Vec<String>> {
	let mut frames = Vec::new();
	for notice in notices {
		if should_deliver_notice(stream, notice, viewer_readable_nodes) {
			frames.push(format_sse_frame(notice)?);
		}
	}
	Ok(frames)
}

#[cfg(test)]
mod tests {
	use super::*;
	use uuid::Uuid;

	fn sample_stream(node: NodeName, kinds: Vec<AidashDataKind>) -> AppEventStream {
		AppEventStream {
			preview_id: Uuid::nil(),
			placement_id: Uuid::nil(),
			app_version_id: Uuid::nil(),
			tenant: "acme".into(),
			session: Uuid::nil(),
			frame_ancestor: "https://dashboard.example".into(),
			cdn_allowlist: Vec::new(),
			subject: "alice".into(),
			declared_kinds: kinds,
			allowed_nodes: vec![node],
		}
	}

	#[test]
	fn delivers_only_declared_kinds_within_placement_and_viewer_nodes() {
		let allowed_node = NodeName::parse("alpha").unwrap();
		let other_node = NodeName::parse("beta").unwrap();
		let stream = sample_stream(allowed_node.clone(), vec![AidashDataKind::Tasks]);
		let mut readable = BTreeSet::new();
		readable.insert(allowed_node.clone());
		readable.insert(other_node.clone());

		let ok_notice = DataChangeNotice {
			id: "evt-1".into(),
			kind: AidashDataKind::Tasks,
			node: allowed_node.clone(),
			resource_id: "card-42".into(),
			occurred_at: Utc::now(),
		};
		let undeclared_kind = DataChangeNotice {
			kind: AidashDataKind::Spend,
			..ok_notice.clone()
		};
		let outside_placement = DataChangeNotice {
			node: other_node,
			..ok_notice.clone()
		};
		assert!(should_deliver_notice(&stream, &ok_notice, &readable));
		assert!(!should_deliver_notice(&stream, &undeclared_kind, &readable));
		assert!(!should_deliver_notice(
			&stream,
			&outside_placement,
			&readable
		));
		assert!(!should_deliver_notice(
			&stream,
			&ok_notice,
			&BTreeSet::new()
		));
	}

	#[test]
	fn rejects_crlf_injection_in_sse_pointer_fields() {
		let notice = DataChangeNotice {
			id: "evt-1\nevent: fake".into(),
			kind: AidashDataKind::Runs,
			node: NodeName::parse("alpha").unwrap(),
			resource_id: "run-1".into(),
			occurred_at: Utc::now(),
		};
		assert!(format_sse_frame(&notice).is_err());
	}
}
