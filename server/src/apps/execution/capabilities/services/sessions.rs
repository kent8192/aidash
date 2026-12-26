//! Native entry points adapt session DTOs to shared application authority and workflows.
use super::contracts::{Area, SessionStatus};
pub(crate) use crate::apps::execution::repositories::sessions::{locked_area, select};
use crate::{
	Result,
	authorization::access::Access,
	domain::{Run, Task},
	registry::AgentConfig,
	store::Store,
};
use aidash_application::capabilities::sessions::{self as application};
use serde_json::Value;
use uuid::Uuid;
pub(crate) async fn load(access: &mut Access, id: Uuid) -> Result<Area> {
	application::load(&mut crate::bootstrap::session_scope(None, access), id)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub(crate) async fn authorize(access: &mut Access, area: &Area, action: &str) -> Result<()> {
	application::authorize(
		&mut crate::bootstrap::session_scope(None, access),
		&area.into(),
		action,
	)
	.await
	.map_err(Into::into)
}
/// Execution-owned read gate: a core run stays visible only while its working area grants
/// `file.read` to the caller; runs without a core area are unaffected.
///
/// Checking the Area moves the context to the Area's Thread; the reader's own context is
/// restored afterwards. Under a Run's inherited authority the context is the Thread the
/// Run may reach, so a producer's Area in a Subnode's Thread must not leave the reader
/// confined there for the rest of its walk (#1058).
pub(crate) async fn run_area_readable(access: &mut Access, run: Uuid) -> Result<bool> {
	if let Some(readable) = access.read_lookups.area(run) {
		return Ok(readable);
	}
	let reader = access.context.clone();
	let readable = area_readable(access, run).await;
	access.context = reader;
	let readable = readable?;
	access.read_lookups.remember_area(run, readable);
	Ok(readable)
}

async fn area_readable(access: &mut Access, run: Uuid) -> Result<bool> {
	let Some(area) = crate::apps::execution::repositories::sessions::run_area(access, run).await?
	else {
		return Ok(true);
	};
	let Some(area) = area else {
		return Ok(false);
	};
	// A Run executing here for another Home is visible through its admission; its receiving
	// Area never was a reason to hide it, and only the Home person's chain may use the Area.
	if area.constraints.as_array().is_some_and(|sources| {
		sources
			.iter()
			.any(|source| source["kind"] == aidash_domain::capabilities::sessions::REMOTE_HOME)
	}) {
		return Ok(true);
	}
	if access.read_lookups.walking() {
		let messages: Vec<_> = area
			.constraints
			.as_array()
			.into_iter()
			.flatten()
			.filter(|source| source["kind"] == "message")
			.filter_map(|source| serde_json::from_value(source["id"].clone()).ok())
			.map(|id| (area.thread_id, "message".to_owned(), id))
			.collect();
		access.prepare_read_sources(&messages).await?;
	}
	match authorize(access, &area, "file.read").await {
		Ok(()) => Ok(true),
		Err(crate::Error::ForbiddenBecause(_) | crate::Error::NotFound(_)) => Ok(false),
		Err(error) => Err(error),
	}
}
pub(crate) async fn for_run(access: &mut Access, run: &Run) -> Result<Area> {
	application::for_run(
		&mut crate::bootstrap::session_scope(None, access),
		&run.metadata(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub(crate) async fn context_authority(
	access: &mut Access,
	run: impl Into<crate::domain::RunMetadata>,
) -> Result<()> {
	application::context_authority(
		&mut crate::bootstrap::session_scope(None, access),
		&run.into(),
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn prepare_admission(
	store: &Store,
	access: &mut Access,
	task: &Task,
	config: &AgentConfig,
	agent_id: &str,
) -> Result<Option<Uuid>> {
	application::prepare_admission(
		&mut crate::bootstrap::session_scope(Some(store), access),
		task,
		config,
		agent_id,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn admit(
	store: &Store,
	access: &mut Access,
	task: &Task,
	run_id: Uuid,
	thread: Option<Uuid>,
	config: &AgentConfig,
	agent_id: &str,
) -> Result<()> {
	application::admit(
		&mut crate::bootstrap::session_scope(Some(store), access),
		task,
		run_id,
		thread,
		config,
		agent_id,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn prepare_external_admission(
	store: &Store,
	access: &mut Access,
	task: &Task,
) -> Result<Option<Uuid>> {
	application::prepare_external_admission(
		&mut crate::bootstrap::session_scope(Some(store), access),
		task,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn admit_external(
	store: &Store,
	access: &mut Access,
	task: &Task,
	run_id: Uuid,
	thread: Option<Uuid>,
	agent_id: &str,
) -> Result<()> {
	application::admit_external(
		&mut crate::bootstrap::session_scope(Some(store), access),
		task,
		run_id,
		thread,
		agent_id,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn initialize(
	store: &Store,
	access: &mut Access,
	run: &Run,
	config: &AgentConfig,
) -> Result<()> {
	application::initialize(
		&mut crate::bootstrap::session_scope(Some(store), access),
		&run.metadata(),
		config,
	)
	.await
	.map_err(Into::into)
}
/// Bind the receiving Working Area of a Run executing here for another Home, and pin its Agent
/// version's Reference set into it (ADR 0139). The Home person owning it is the one the Run's
/// Delegated Run Scratch Space belongs to. The Area is keyed on the Home Thread, as a local Area
/// is on its Thread (#1008), so follow-up Runs in the same Home Thread for the same Agent and
/// person reuse it.
pub(crate) async fn initialize_remote(
	store: &Store,
	access: &mut Access,
	run: &Run,
	config: &AgentConfig,
) -> Result<()> {
	let metadata = run.metadata();
	let owner =
		crate::apps::workspaces::repositories::scratch::remote_person(access, &metadata).await?;
	application::initialize_remote(
		&mut crate::bootstrap::session_scope(Some(store), access),
		&metadata,
		&owner,
		config,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn status(access: &mut Access, area: &Area) -> Result<SessionStatus> {
	application::status(
		&mut crate::bootstrap::session_scope(None, access),
		&area.into(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub(crate) async fn cached(access: &mut Access, key: Uuid, digest: &str) -> Result<Option<Value>> {
	application::cached(
		&mut crate::bootstrap::session_scope(None, access),
		key,
		digest,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn cache(
	access: &mut Access,
	key: Uuid,
	digest: &str,
	result: &Value,
) -> Result<()> {
	application::cache(
		&mut crate::bootstrap::session_scope(None, access),
		key,
		digest,
		result,
	)
	.await
	.map_err(Into::into)
}
/// A copy into a Run's Scratch Space: the Run, and the arguments it was called with.
pub(crate) struct CopyCall {
	pub run: Uuid,
	pub arguments: String,
}
/// Keep the result of `call` under `key`.
pub(crate) async fn cache_copy(
	access: &mut Access,
	key: Uuid,
	digest: &str,
	call: &CopyCall,
	result: &Value,
) -> Result<()> {
	cache(
		access,
		key,
		digest,
		&serde_json::json!({"run": call.run, "arguments": call.arguments, "result": result}),
	)
	.await
}
/// What [`cache_copy`] kept, for a call admitted with the same `digest`.
pub(crate) async fn cached_copy(
	access: &mut Access,
	key: Uuid,
	digest: &str,
) -> Result<Option<Value>> {
	Ok(cached(access, key, digest)
		.await?
		.map(|mut record| record["result"].take()))
}
/// What an earlier attempt of `call` kept under `key`. A retry answers it before any check can
/// refuse, since a refusal would say that nothing was written (ADR 0258). Another Run, or other
/// arguments, find nothing here and go through every check.
pub(crate) async fn completed_copy(
	access: &mut Access,
	key: Uuid,
	call: &CopyCall,
) -> Result<Option<Value>> {
	let record = crate::apps::execution::repositories::sessions::recorded(access, key).await?;
	Ok(record
		.filter(|record| {
			record["run"] == serde_json::json!(call.run)
				&& record["arguments"] == serde_json::json!(call.arguments)
		})
		.map(|mut record| record["result"].take()))
}
#[cfg(test)]
fn received_scope_matches(subjects: &[String], owner: &str, agent: &str) -> bool {
	aidash_domain::capabilities::sessions::received_scope_matches(subjects, owner, agent)
}
#[cfg(test)]
#[path = "../tests/services_sessions_tests.rs"]
mod tests;
