//! Admission, disclosure and initialization share one transaction across HTTP and workers.
use crate::{Error, Result, ports::capabilities::sessions::SessionScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunMetadata, Task,
	capabilities::sessions::{
		Area, REMOTE_HOME, SessionStatus, received_scope_matches, reusable_context,
	},
	registry::AgentConfig,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub async fn load(scope: &mut dyn SessionScope, id: Uuid) -> Result<Area> {
	let area = scope
		.load(id)
		.await?
		.ok_or_else(|| Error::NotFound("working area unavailable".into()))?;
	authorize(scope, &area, "file.read").await?;
	Ok(area)
}
pub async fn authorize(scope: &mut dyn SessionScope, area: &Area, action: &str) -> Result<()> {
	if area.is_remote_home() {
		return authorize_remote(scope, area, action).await;
	}
	let thread = scope.thread(area.thread_id).await?;
	scope.set_context(thread.attributes.clone());
	if area.tenant != scope.tenant() || area.owner != scope.principal() {
		return Err(Error::NotFound("working area unavailable".into()));
	}
	let resource = scope.resource(
		"working_area",
		area.id,
		json!({"owner":area.owner,"agent_id":area.agent_id,"thread_id":area.thread_id}),
	);
	scope.require(&thread, "thread.read").await?;
	scope
		.require(&resource, action)
		.await
		.map_err(|_| Error::NotFound("working area unavailable".into()))?;
	authorize_sources(scope, area.thread_id, &area.constraints).await
}
/// An Area this Node keeps for Runs executing here for another Home. The Home's Thread is
/// not on this Node, so there is no `thread.read` to ask: the Run's admission, which every
/// worker lease and recheck has just checked (the Home's `thread.read` and `task.execute`,
/// the Peer Mapping, the grant's expiry), stands in for it. What remains is the Area's own:
/// its Tenant, its owner (the Home person, who must be on the caller's chain) and the
/// Tenant's policy on the Area. Another person's Run, or a local Run, never reaches it.
async fn authorize_remote(scope: &mut dyn SessionScope, area: &Area, action: &str) -> Result<()> {
	if area.tenant != scope.tenant() || !scope.subjects().contains(&area.owner) {
		return Err(Error::NotFound("working area unavailable".into()));
	}
	let resource = scope.resource(
		"working_area",
		area.id,
		json!({"owner":area.owner,"agent_id":area.agent_id,"thread_id":area.thread_id}),
	);
	scope
		.require(&resource, action)
		.await
		.map_err(|_| Error::NotFound("working area unavailable".into()))?;
	authorize_sources(scope, area.thread_id, &area.constraints).await
}
pub async fn authorize_sources(
	scope: &mut dyn SessionScope,
	thread: Uuid,
	constraints: &Value,
) -> Result<()> {
	let mut references = Vec::new();
	for source in constraints
		.as_array()
		.ok_or_else(|| Error::Conflict("invalid area constraints".into()))?
	{
		match source["kind"].as_str() {
			Some("message") => {
				scope
					.message(thread, serde_json::from_value(source["id"].clone())?)
					.await?
			}
			Some("reference_text") => {
				scope
					.agent(&serde_json::from_value(source["agent"].clone())?)
					.await?
			}
			// An Area given a Reference file holds nothing of it until it copies it.
			Some("reference_bound") => {}
			// Which Home the Area serves is a fact of its key, not a source to authorize.
			Some(REMOTE_HOME) => {}
			Some("reference") => references.push(serde_json::from_value(source["id"].clone())?),
			Some("received_scope") => {
				let owner = source["owner"].as_str().ok_or_else(|| {
					Error::Internal("stored received scope source holds no owner".into())
				})?;
				let agent = source["agent"].as_str().ok_or_else(|| {
					Error::Internal("stored received scope source holds no agent".into())
				})?;
				if !received_scope_matches(scope.subjects(), owner, agent) {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
			}
			_ => {
				return Err(Error::Internal(
					"stored session source has an unknown kind".into(),
				));
			}
		}
	}
	// One query: an Area can hold a whole Reference set, and this runs on every file tool call.
	if !references.is_empty() {
		scope.references(&references).await?;
	}
	Ok(())
}
pub async fn for_run(scope: &mut dyn SessionScope, run: &RunMetadata) -> Result<Area> {
	let id = scope
		.run_binding(run.id)
		.await?
		.ok_or_else(|| Error::NotFound("working area unavailable".into()))?;
	let area = load(scope, id).await?;
	if area.agent_id != run.agent_id
		|| area.thread_id != run.thread_id
		|| area.home_node != run.home_node
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(area)
}
pub async fn context_authority(scope: &mut dyn SessionScope, run: &RunMetadata) -> Result<()> {
	let area = scope
		.context_area(run.id)
		.await?
		.ok_or_else(|| Error::NotFound("working area unavailable".into()))?;
	authorize(scope, &area, "file.read").await?;
	if !reusable_context(&area.state) {
		return Err(Error::Conflict(
			"AREA_UNAVAILABLE: retained context cannot be reused".into(),
		));
	}
	Ok(())
}
pub async fn prepare_admission(
	scope: &mut dyn SessionScope,
	task: &Task,
	config: &AgentConfig,
	_agent_id: &str,
) -> Result<Option<Uuid>> {
	if !config.core_capabilities.enabled() {
		return Ok(None);
	}
	if !scope.admission()? {
		return Err(Error::Conflict(
			"CAPABILITIES_DISABLED: enable the Node's execution profile before admitting core work"
				.into(),
		));
	}
	scope.lock_thread(task.thread_id).await?;
	Ok(Some(task.thread_id))
}
pub async fn admit(
	scope: &mut dyn SessionScope,
	task: &Task,
	run_id: Uuid,
	thread: Option<Uuid>,
	config: &AgentConfig,
	agent_id: &str,
) -> Result<()> {
	let Some(thread) = thread else {
		return Ok(());
	};
	debug_assert_eq!(thread, task.thread_id);
	let mut area = scope.ensure_area(task, agent_id).await?;
	area.require_kind(false)?;
	authorize(scope, &area, "file.read").await?;
	scope.pin(run_id, &mut area, config).await?;
	scope.bind(run_id, &area, true).await
}
/// Prepare a Working Area thread for a direct External Agent seat without an
/// internal `AgentConfig` or Aidash model (ADR 0252).
pub async fn prepare_external_admission(
	scope: &mut dyn SessionScope,
	task: &Task,
) -> Result<Option<Uuid>> {
	if !scope.admission()? {
		return Ok(None);
	}
	scope.lock_thread(task.thread_id).await?;
	Ok(Some(task.thread_id))
}
/// Bind a Working Area for a direct External Agent seat without pinning Aidash
/// Reference files or Skills (ADR 0252).
pub async fn admit_external(
	scope: &mut dyn SessionScope,
	task: &Task,
	run_id: Uuid,
	thread: Option<Uuid>,
	agent_id: &str,
) -> Result<()> {
	let Some(thread) = thread else {
		return Ok(());
	};
	debug_assert_eq!(thread, task.thread_id);
	let area = scope.ensure_area(task, agent_id).await?;
	area.require_kind(false)?;
	authorize(scope, &area, "file.read").await?;
	scope.bind(run_id, &area, true).await
}
pub async fn initialize(
	scope: &mut dyn SessionScope,
	run: &RunMetadata,
	config: &AgentConfig,
) -> Result<()> {
	let initialized = scope
		.initialized(run.id)
		.await?
		.ok_or_else(|| Error::NotFound("working area unavailable".into()))?;
	if initialized {
		return Ok(());
	}
	let mut area = for_run(scope, run).await?;
	// Recheck after acquiring the area lock so simultaneous callers pin only once.
	if !scope.initialized_locked(run.id).await? {
		scope.pin(run.id, &mut area, config).await?;
		scope.mark_initialized(run.id).await?;
	}
	Ok(())
}
/// Bind the Run on its receiving Node once.
pub async fn initialize_remote(
	scope: &mut dyn SessionScope,
	run: &RunMetadata,
	owner: &str,
	config: &AgentConfig,
) -> Result<()> {
	match scope.initialized(run.id).await? {
		Some(true) => return Ok(()),
		Some(false) => {}
		None => {
			let mut area = scope.ensure_remote_area(run, owner).await?;
			// The Area lock serializes joins, including two entries for
			// this Run around an expired worker lease.
			if scope.initialized(run.id).await?.is_some() {
				return initialize(scope, run, config).await;
			}
			area.require_kind(true)?;
			authorize(scope, &area, "file.read").await?;
			scope.pin(run.id, &mut area, config).await?;
			scope.bind(run.id, &area, true).await?;
		}
	}
	initialize(scope, run, config).await
}
pub async fn status(scope: &mut dyn SessionScope, area: &Area) -> Result<SessionStatus> {
	let last = scope.last(area).await?;
	Ok(SessionStatus {
		area_id: area.id,
		last_run_id: last.as_ref().map(|r| r.0),
		last_agent_version: last.map(|r| r.1),
		active_run_id: scope.active_run(area).await?,
	})
}
pub async fn cached(
	scope: &mut dyn SessionScope,
	key: Uuid,
	digest: &str,
) -> Result<Option<Value>> {
	match scope.previous(key).await? {
		Some((old, _)) if old != digest => Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into())),
		Some((_, result)) => Ok(Some(result)),
		None => Ok(None),
	}
}
pub async fn cache(
	scope: &mut dyn SessionScope,
	key: Uuid,
	digest: &str,
	result: &Value,
) -> Result<()> {
	scope.cache(key, digest, result).await
}
