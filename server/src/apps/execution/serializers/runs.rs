//! API response contracts.
use crate::{Error, Result, store::Invocation};
use aidash_application::ports::authorization::run_details::{InspectionCursor, InspectionPage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, JsonSchema)]
pub struct RunDetailsQuery {
	/// Offset for other diagnostics and legacy Stint and Model Call paging.
	#[serde(default)]
	pub offset: u64,
	/// Continue the Stint stream with the value of `next_stints_after`.
	/// When either cursor is supplied, only streams with supplied cursors advance.
	pub stints_after: Option<String>,
	/// Continue the Model Call stream with the value of `next_model_calls_after`.
	pub model_calls_after: Option<String>,
}

impl RunDetailsQuery {
	pub(crate) fn into_page(self) -> Result<InspectionPage> {
		Ok(InspectionPage {
			offset: self.offset,
			stints_after: self.stints_after.as_deref().map(parse_cursor).transpose()?,
			model_calls_after: self
				.model_calls_after
				.as_deref()
				.map(parse_cursor)
				.transpose()?,
		})
	}
}

fn parse_cursor(cursor: &str) -> Result<InspectionCursor> {
	let invalid = || Error::Invalid("invalid execution inspection cursor".into());
	let (started_at, id) = cursor.split_once(',').ok_or_else(invalid)?;
	Ok(InspectionCursor {
		started_at: started_at.parse().map_err(|_| invalid())?,
		id: id.parse().map_err(|_| invalid())?,
	})
}

pub(crate) fn format_cursor(cursor: InspectionCursor) -> String {
	format!("{},{}", cursor.started_at.to_rfc3339(), cursor.id)
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct RunDetails {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention: Option<aidash_domain::intervention::Summary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention_detail: Option<String>,
	/// A memory deletion notice reached the Run's Context Journal.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub memory_notice_received: Option<bool>,
	/// Why the Context Journal can no longer be inspected here, after its events
	/// were archived, expired or erased. An erased Run shows no context or calls.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub journal_state: Option<aidash_domain::context::lifecycle::JournalState>,
	/// Original provider-owned activity, newest first, paged by inspection offset.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub provider_tool_activity: Vec<aidash_domain::tool::provider_tools::Activity>,
	/// Metadata-only gateway requests, paged with the inspection offset.
	#[serde(default)]
	pub egress_requests: Vec<aidash_domain::egress::RequestRecord>,
	/// Host connections that waited for their Egress fair share.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub egress_waits: Vec<aidash_application::ports::authorization::run_details::EgressWait>,
	/// Up to 100 Stints without calls and the owners of up to 100 Model Calls, in
	/// start order. A Stint with calls can span call pages. When merging pages,
	/// merge its `model_calls` by ID and retain calls from earlier pages.
	#[serde(default)]
	pub stints: Vec<aidash_domain::model_call::Stint>,
	/// Cursor for the next page of Stints without calls, when more are available.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub next_stints_after: Option<String>,
	/// Cursor for the next page of Model Calls, when more are available.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub next_model_calls_after: Option<String>,
	pub run: crate::domain::RunInspection,
	/// The tool call a paused Run stopped on, present only when the caller may decline it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub declinable_call: Option<aidash_domain::run_state::DeclinableCall>,
	pub invocations: Vec<Invocation>,
	pub memory: Option<aidash_domain::memory::Binding>,
	/// Each current route lists MIME types accepted together by the run model.
	pub media_input_routes: Vec<Vec<String>>,
}

/// The pages one input asked a Run to read.
#[derive(Serialize, JsonSchema)]
pub struct RunUrlIntent {
	/// `task` for the input that started or queued the Run, `run_message`
	/// for a later message steering it.
	pub input: UrlIntentInput,
	pub pages: Vec<String>,
	pub requested_by: String,
	pub requested_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UrlIntentInput {
	Task,
	RunMessage,
}
