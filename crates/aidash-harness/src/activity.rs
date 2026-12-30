//! What is recorded of the tools a Run calls and the Notices it reads, the same for both engines.
use aidash_application::{Result, coordination::WorkspaceState};
use aidash_domain::{
	RunAuthority,
	notice::Notice,
	run_activity::{ActivityUsage, NewActivity, RunActivityKind},
	tool::BuiltinTool,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

/// The arguments that tell which source a call read.
const SOURCE: [&str; 4] = ["file_id", "artifact_id", "version", "path"];

/// A tool call that has its answer.
pub(crate) struct Answered<'a> {
	pub kind: RunActivityKind,
	pub call_id: &'a str,
	pub name: &'a str,
	pub arguments: &'a Value,
	pub result: &'a Value,
	pub source_bytes: Option<u64>,
	pub started_at: DateTime<Utc>,
}

/// Whether a tool works on what the participants share.
pub(crate) fn concerns_the_others(name: &str) -> bool {
	use BuiltinTool as Tool;
	matches!(
		BuiltinTool::parse(name),
		Some(
			Tool::MessagePost
				| Tool::MessageRead
				| Tool::MessageSearch
				| Tool::TaskWait
				| Tool::WorkClaim
				| Tool::WorkClaimRenew
				| Tool::WorkClaimRelease
				| Tool::HelpRequest
				| Tool::AgentDiscover
				| Tool::SpecialistCreate
				| Tool::Retire
				| Tool::ArtifactPublish
				| Tool::CandidateSubmit
				| Tool::GoalPropose
				| Tool::HumanRequest
		)
	)
}

pub(crate) fn tool_call(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	call: Answered<'_>,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut payload = Map::from_iter([("tool_call_id".to_owned(), json!(call.call_id))]);
	for key in SOURCE {
		if let Some(value) = call.arguments.get(key) {
			payload.insert(key.into(), value.clone());
		}
	}
	state.record_activity(
		auth.task_id,
		auth.run_id,
		NewActivity {
			kind: call.kind,
			label: call.name.into(),
			status: call.result["status"].as_str().map(Into::into),
			started_at: call.started_at,
			finished_at: Some(now),
			usage: ActivityUsage {
				source_bytes_read: call.source_bytes.unwrap_or_default(),
				..ActivityUsage::default()
			},
			payload,
		},
	)
}

pub(crate) fn notices(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	told: &[Notice],
	now: DateTime<Utc>,
) -> Result<()> {
	for notice in told {
		let kind = serde_json::to_value(&notice.kind)?;
		let mut payload = Map::from_iter([("notice_id".to_owned(), json!(notice.id))]);
		if let Some(message) = kind.get("message_id") {
			payload.insert("message_id".into(), message.clone());
		}
		state.record_activity(
			auth.task_id,
			auth.run_id,
			NewActivity {
				kind: RunActivityKind::NoticeDelivered,
				label: kind["kind"].as_str().unwrap_or("notice").into(),
				status: None,
				started_at: now,
				finished_at: Some(now),
				usage: ActivityUsage::default(),
				payload,
			},
		)?;
	}
	Ok(())
}
