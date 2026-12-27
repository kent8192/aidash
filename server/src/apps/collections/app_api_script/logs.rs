//! `writeLog` (#1657 d14).
use crate::apps::collections::data_flows::open_app_output;
use crate::apps::registry::repositories::script_tools::append_log;
use crate::authorization::identity::SubjectIdentity;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_domain::app_api::AppCallerScope;
use async_graphql::{InputObject, Json, SimpleObject};
use chrono::Utc;
use serde_json::{Value, json};

const MAX_MESSAGE_BYTES: usize = 8192;
const MAX_FIELDS_BYTES: usize = 8192;

/// GraphQL input for `writeLog`.
#[derive(Debug, Clone, InputObject)]
pub struct WriteLogInput {
	pub level: String,
	pub message: String,
	pub fields: Option<Json<Value>>,
}

/// GraphQL projection for `writeLog`.
#[derive(Debug, Clone, SimpleObject)]
pub struct WriteLogResultObject {
	/// Whether the line was kept with a Script tool call. Only a running call
	/// has a log, and a full one keeps no more lines.
	pub recorded: bool,
	pub timestamp: String,
}

/// Resolves `writeLog`. The line belongs to the call whose command sent it.
pub async fn write_log(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: WriteLogInput,
) -> Result<WriteLogResultObject> {
	let level = input.level.trim().to_ascii_lowercase();
	if !matches!(level.as_str(), "debug" | "info" | "warn" | "error") {
		return Err(Error::Invalid(format!(
			"unsupported log level '{level}'; expected debug, info, warn, or error"
		)));
	}
	if input.message.is_empty()
		|| input.message.len() > MAX_MESSAGE_BYTES
		|| input.message.contains('\0')
	{
		return Err(Error::Invalid(format!(
			"log message must be 1..={MAX_MESSAGE_BYTES} bytes without NUL"
		)));
	}
	if input
		.fields
		.as_ref()
		.is_some_and(|Json(fields)| fields.to_string().len() > MAX_FIELDS_BYTES)
	{
		return Err(Error::Invalid(format!(
			"log fields may have at most {MAX_FIELDS_BYTES} bytes of JSON"
		)));
	}
	let timestamp = Utc::now().to_rfc3339();
	let recorded = match (scope.invocation_id, scope.run_id) {
		(Some(invocation), Some(run)) => {
			let entry = json!({
				"ts": timestamp,
				"level": level,
				"message": input.message,
				"fields": input.fields.map_or_else(|| json!({}), |Json(fields)| fields),
			});
			let mut access = crate::database::native::Open::with(outside, async |opening| {
				open_app_output(&opening, &f.store, identity, scope, None).await
			})
			.await?;
			let kept =
				append_log(&mut **access.tx, &identity.tenant, (invocation, run), entry).await;
			access.finish(kept).await?
		}
		_ => false,
	};
	// Script text stays out of the server's own log, which other Tenants'
	// operators may read.
	tracing::debug!(
		invocation_id = ?scope.invocation_id,
		run_id = ?scope.run_id,
		%level,
		recorded,
		"script log line"
	);
	Ok(WriteLogResultObject {
		recorded,
		timestamp,
	})
}
