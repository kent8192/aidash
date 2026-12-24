//! File tools share current authority, immutable content and generation-bound search cursors.
pub mod documents;
pub mod stored;

use super::pod::files as pod_files;
use crate::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{self, ManifestFile},
		files::{Action, FileScopePort, ScratchSource},
		pod_operations::{PodAdmission, PodContext},
	},
};
use aidash_domain::capabilities::extraction::{
	PAGE_IMAGE_DPI, PAGE_IMAGE_MEDIA_TYPE, PageTarget, PageView,
};
use aidash_domain::{
	RunMetadata,
	capabilities::{
		errors::CapabilityError,
		files::*,
		operations::{FileScope, MountedFile as FileEntry},
		sessions::Area,
	},
	model::ModelConfig,
	provider::ContentPart,
	registry::{AgentConfig, EntityRef},
};
use serde_json::{Value, json};
use stored::{Attempt, StoredAnswer, StoredQuery};
use uuid::Uuid;
pub(crate) fn files(area: &Area) -> Result<Vec<FileEntry>> {
	Ok(serde_json::from_value(area.manifest.clone())?)
}
/// The Reference record a Reference file of the Area was taken from. A malformed
/// id names no record, so such a file is never usable.
fn reference_of(file: &FileEntry) -> Option<Uuid> {
	file.is_reference_file().then(|| {
		file.provenance["id"]
			.as_str()
			.and_then(|id| id.parse().ok())
			.unwrap_or_else(Uuid::nil)
	})
}
/// An Area holds a Reference file only while its record can be used: the manifest
/// keeps the entry after a revocation, so the file tools check the record (ADR 0114).
pub(crate) async fn require_usable(scope: &mut dyn FileScopePort, file: &FileEntry) -> Result<()> {
	let Some(id) = reference_of(file) else {
		return Ok(());
	};
	if scope.unusable_references(&[id]).await?.is_empty() {
		Ok(())
	} else {
		Err(Error::NotFound(format!(
			"reference unavailable: {}",
			file.path
		)))
	}
}
pub async fn settings(scope: &mut dyn FileScopePort, run: &RunMetadata) -> Result<AgentConfig> {
	let entry = scope
		.entry(
			&EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			"agent.execute",
		)
		.await?;
	scope.check_pinned(&entry).await?;
	Ok(AgentConfig::from_snapshot(scope.binding_snapshot()?)?)
}
pub async fn output_file(
	scope: &mut dyn FileScopePort,
	area: &Area,
	id: Uuid,
) -> Result<FileEntry> {
	let row: Option<(String, i64, String)> = scope.output(area, id).await?;
	let (digest, size, kind) = row.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
	Ok(FileEntry {
		file_id: id,
		path: id.to_string(),
		digest,
		size: size as u64,
		scope: FileScope::Working,
		media_type: match kind.as_str() {
			"output" => "text/plain; charset=utf-8",
			"display" => "image/png",
			_ => "application/octet-stream",
		}
		.into(),
		provenance: json!({"kind":kind,"area_id":area.id}),
	})
}
/// Current authority to invoke the Run's bound operation `name` with `input`,
/// narrowed by its Binding. The admitted definition must be unchanged.
async fn admit(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	name: &str,
	input: Value,
) -> Result<Value> {
	settings(scope, run).await?;
	let binding = scope.binding_snapshot()?.operation(name)?.clone();
	if binding.identity.registry_deployment != scope.local_node() {
		if aidash_domain::tool::concurrency::pod_file_call(name, &input) {
			return Err(scratch_access_denied(
				run.id,
				"the Binding belongs to a different Registry Deployment",
			));
		}
		return Err(Error::Forbidden);
	}
	let current = scope
		.entry(&binding.identity.local(), "registry.read")
		.await?;
	scope.check_pinned(&current).await?;
	if aidash_domain::registry::rules::digest(&serde_json::to_value(&current)?) != binding.digest {
		return Err(Error::Conflict(
			"admitted Binding definition changed".into(),
		));
	}
	let mut input = input;
	binding.narrow.apply(&mut input)?;
	scope
		.require(
			&scope.resource(
				"tool",
				&binding.identity.resource_id(),
				crate::authorization::catalog::attributes(&current),
			),
			"tool.invoke",
		)
		.await?;
	Ok(input)
}
/// The same admission a bound tool call passes before dispatch: current
/// settings, the Run's Binding, the pin and the definition digest, then
/// `tool.invoke` with the Binding's narrowing applied. A Live preview start
/// must pass it exactly as a Shell operation does (ADR 0034).
pub async fn admit_tool(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	name: &str,
	input: Value,
) -> Result<Value> {
	admit(scope, run, name, input).await
}

pub async fn invoke(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	name: &str,
	input: Value,
	key: &str,
) -> Result<Invocation> {
	if matches!(
		name,
		"file_save" | "file_remove" | "file_copy" | "file_share"
	) {
		return Err(Error::NotFound(format!("retired file tool: {name}")));
	}
	let scratch_run =
		aidash_domain::tool::concurrency::pod_file_call(name, &input).then_some(run.id);
	let input = admit(scope, run, name, input)
		.await
		.map_err(scratch_check(scratch_run, "tool admission failed"))?;
	let mut area = scope
		.for_run(run)
		.await
		.map_err(scratch_check(scratch_run, "Working Area access was denied"))?;
	// Tools on the Scratch Space reach the Run's Execution Pod (#745).
	let scratch = aidash_domain::tool::concurrency::scratch_file_read(name, &input);
	// A Run without a Task Layer reads the Space Base, and a named Task's Layer
	// is read in place: neither places a Layer or a Pod for this Run (#1384).
	if scratch && matches!(name, "file_read" | "file_search") {
		let named = input["task"].as_str().map(str::to_owned);
		// Checked before anything is read: the read itself runs with the
		// Run's transaction released (ADR 0255 §4), and this call is then
		// made again, which checks it once more before answering.
		require_scratch_read(scope, run, &area).await?;
		let query = ScratchQuery::of(name, &input, scope.limits()?)?;
		if let ScratchSource::Elsewhere {
			mut value,
			read,
			unfolded,
		} = scope
			.scratch_source(run, named.as_deref(), &query)
			.await
			.map_err(scratch_check(
				scratch_run,
				"Scratch source access was denied",
			))? {
			value["read"] = read;
			if !unfolded.is_empty() {
				value["unfolded"] = json!(unfolded);
			}

			return Ok(Invocation::Complete(envelope(scope, &area, key, value)?));
		}
	}
	let pod = if scratch || POD_TOOLS.contains(&name) {
		scope.pod(run).await.map_err(scratch_check(
			scratch_run,
			"Execution Pod access was denied",
		))?
	} else {
		None
	};
	if pod.is_none() && (scratch || POD_TOOLS.contains(&name)) {
		return Err(Error::Conflict(
			"RUNTIME_UNAVAILABLE: this Deployment runs no Execution Pods".into(),
		));
	}
	if let Some(pod) = pod.as_ref()
		&& aidash_domain::tool::concurrency::pod_file_call(name, &input)
	{
		let prepared = prepare_pod_file(outside, scope, run, &area, name, &input).await?;
		return match prepared {
			Prepared::Replay(value) => {
				Ok(Invocation::Complete(envelope(scope, &area, key, value)?))
			}
			Prepared::Call(operation) => Ok(Invocation::Pod(Box::new(DeferredPodFile {
				operation,
				access: PodFileAccess {
					area,
					pod: pod.clone(),
					run_id: run.id,
					policy_revision: scope.policy_revision(),
				},
				input,
			}))),
		};
	}
	let result = match (name, pod.as_ref()) {
		("process_list", Some(pod)) => {
			return Ok(Invocation::Pod(Box::new(DeferredPodFile {
				operation: PodFile::ProcessList,
				access: PodFileAccess {
					area,
					pod: pod.clone(),
					run_id: run.id,
					policy_revision: scope.policy_revision(),
				},
				input,
			})));
		}
		("process_log", Some(pod)) => {
			let log_input = parse(input.clone())?;
			return Ok(Invocation::Pod(Box::new(DeferredPodFile {
				operation: PodFile::ProcessLog(log_input),
				access: PodFileAccess {
					area,
					pod: pod.clone(),
					run_id: run.id,
					policy_revision: scope.policy_revision(),
				},
				input,
			})));
		}
		("process_stop", Some(pod)) => {
			let stop_input = parse(input.clone())?;
			return Ok(Invocation::Pod(Box::new(DeferredPodFile {
				operation: PodFile::ProcessStop(stop_input),
				access: PodFileAccess {
					area,
					pod: pod.clone(),
					run_id: run.id,
					policy_revision: scope.policy_revision(),
				},
				input,
			})));
		}
		_ => match dispatch(scope, run, name, &mut area, legacy_input(name, input), key).await? {
			Dispatched::Done(result) => result,
			Dispatched::DrawPage => return Ok(Invocation::DrawPage),
			Dispatched::Read(query) => return Ok(Invocation::Read(query)),
		},
	};
	Ok(Invocation::Complete(envelope(scope, &area, key, result)?))
}
/// Tools that exist only with Execution Pods (#745).
const POD_TOOLS: &[&str] = &["apply_patch", "process_list", "process_log", "process_stop"];
/// The fields a caller left null are absent.
fn without_nulls(mut input: Value) -> Value {
	if let Some(object) = input.as_object_mut() {
		object.retain(|_, value| !value.is_null());
	}
	input
}
/// A `file_read` or `file_search` call in the 1.0.1 schema, as the Working Area
/// tools read it: the nullable fields that schema added are absent when null,
/// and an omitted `representation` reads text.
fn legacy_input(name: &str, input: Value) -> Value {
	if !matches!(name, "file_read" | "file_search") {
		return input;
	}
	let mut input = without_nulls(input);
	if name == "file_read"
		&& let Some(object) = input.as_object_mut()
	{
		object
			.entry("representation")
			.or_insert_with(|| json!("text"));
	}
	input
}
fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T> {
	serde_json::from_value(without_nulls(input)).map_err(|e| Error::Invalid(e.to_string()))
}
pub(crate) enum Prepared<T> {
	Replay(Value),
	Call(T),
}

pub enum Invocation {
	DrawPage,
	/// Answer this with no transaction open, then make the call again.
	Read(Box<StoredQuery>),
	Complete(Envelope),
	Pod(Box<DeferredPodFile>),
}

enum PodFile {
	Read(ScratchRead, usize),
	Search(ScratchSearch, crate::ports::capabilities::files::Limits),
	Patch {
		patch: String,
		key: Uuid,
		digest: String,
		claim: Uuid,
		apply: bool,
	},
	ProcessList,
	ProcessLog(super::pod::processes::ProcessLog),
	ProcessStop(super::pod::processes::ProcessStop),
}

struct PodFileAccess {
	pod: PodContext,
	area: Area,
	run_id: Uuid,
	policy_revision: i64,
}

pub fn scratch_access_denied(run: Uuid, check: &'static str) -> Error {
	tracing::warn!(%run, check, "Scratch Space access denied");
	Error::ScratchAccessDenied(check)
}

fn scratch_check(run: Option<Uuid>, check: &'static str) -> impl FnOnce(Error) -> Error {
	move |error| match (run, error) {
		(Some(run), Error::Forbidden | Error::ForbiddenBecause(_)) => {
			scratch_access_denied(run, check)
		}
		(_, error) => error,
	}
}

pub fn scratch_policy_changed(run: Uuid, name: &str) -> Error {
	scratch_context_changed(run, name, "the Tenant policy")
}

fn scratch_context_changed(run: Uuid, name: &str, moved: &str) -> Error {
	tracing::warn!(%run, name, moved, "Scratch Space result withheld at settlement");
	let advice = match name {
		"apply_patch" => {
			"The patch may already have been applied. Check the affected files before retrying."
		}
		"file_search" => "No results were returned. Submit the search again.",
		_ => "No content was returned. Submit the read again.",
	};
	Error::Conflict(format!(
		"SCRATCH_CONTEXT_CHANGED: {moved} changed while {name} ran. {advice}"
	))
}

impl PodFileAccess {
	async fn recheck(
		&self,
		outside: &mut crate::OutsideTx,
		scope: &mut dyn FileScopePort,
		run: &RunMetadata,
		name: &str,
		input: Value,
	) -> Result<Area> {
		if run.id != self.run_id {
			return Err(Error::Forbidden);
		}
		if scope.policy_revision() != self.policy_revision {
			return Err(scratch_policy_changed(run.id, name));
		}
		admit(scope, run, name, input)
			.await
			.map_err(scratch_check(Some(run.id), "tool admission failed"))?;
		let area = scope.for_run(run).await.map_err(scratch_check(
			Some(run.id),
			"Working Area access was denied",
		))?;
		let pod = scope
			.recheck_pod(outside, run)
			.await
			.map_err(scratch_check(
				Some(run.id),
				"Execution Pod access was denied",
			))?;
		let moved = match &pod {
			None => Some("the Run's Execution Pod"),
			Some(pod) if !pod.settings.same_pod(&self.pod.settings) => {
				Some("the Execution Pod settings")
			}
			// Runner credentials are reissued for the same Run and Scratch Space.
			Some(pod) if pod.credential.is_some() != self.pod.credential.is_some() => {
				Some("the Execution Pod credential")
			}
			Some(_)
				if area.id != self.area.id
					|| area.generation != self.area.generation
					|| area.epoch != self.area.epoch =>
			{
				Some("the Working Area")
			}
			Some(_) => None,
		};
		if let Some(moved) = moved {
			return Err(scratch_context_changed(run.id, name, moved));
		}
		Ok(area)
	}
}

pub struct DeferredPodFile {
	operation: PodFile,
	access: PodFileAccess,
	input: Value,
}

enum PodFileResult {
	Read(Value),
	Process(Value),
	Patch {
		value: Value,
		key: Uuid,
		digest: String,
		claim: Uuid,
	},
}

pub struct CompletedPodFile {
	result: PodFileResult,
	access: PodFileAccess,
	input: Value,
}

async fn prepare_pod_file(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &Area,
	name: &str,
	input: &Value,
) -> Result<Prepared<PodFile>> {
	Ok(Prepared::Call(match name {
		"file_read" => {
			require_scratch_read(scope, run, area).await?;
			PodFile::Read(parse(input.clone())?, scope.limits()?.read_bytes)
		}
		"file_search" => {
			require_scratch_read(scope, run, area).await?;
			PodFile::Search(parse(input.clone())?, scope.limits()?)
		}
		"apply_patch" => {
			let key: Uuid = serde_json::from_value(input["idempotency_key"].clone())
				.map_err(|_| Error::Invalid("idempotency_key must be a UUID".into()))?;
			let patch = input["patch"]
				.as_str()
				.ok_or_else(|| Error::Invalid("patch must be a string".into()))?
				.to_owned();
			let digest =
				aidash_domain::registry::rules::digest(&json!(["scratch_patch", run.id, patch]));
			require_scratch_write(scope, run, area).await?;
			let (claim, apply) = match scope.cached(key, &digest).await? {
				Some(value) if value.is_string() => (serde_json::from_value(value)?, false),
				Some(value) => return Ok(Prepared::Replay(value)),
				None => {
					aidash_domain::capabilities::patch::parse(&patch)?;
					if aidash_domain::capabilities::patch::parse_delete_only(&patch).is_err()
						&& let Some(pending) = scope.storage_write_hold(outside, run).await?
					{
						return Err(Error::TaskPodCapacityPending(pending));
					}
					// Under the request's advisory lock, reserve the principal's key.
					// A string UUID is the pending claim; the completed result is an object.
					let claim = Uuid::new_v4();
					scope.cache(key, &digest, &json!(claim)).await?;
					(claim, true)
				}
			};
			PodFile::Patch {
				patch,
				key,
				digest,
				claim,
				apply,
			}
		}
		_ => unreachable!("Scratch Space file tool"),
	}))
}

async fn require_scratch_read(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &Area,
) -> Result<()> {
	scope
		.authorize(area, "file.read")
		.await
		.map_err(scratch_check(Some(run.id), "file.read was denied"))
}

async fn require_scratch_write(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &Area,
) -> Result<()> {
	scope
		.authorize(area, "file.write")
		.await
		.map_err(scratch_check(Some(run.id), "file.write was denied"))?;
	if run.phase.is_terminal() || run.control != aidash_domain::RunControl::Active {
		return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
	}
	Ok(())
}

impl DeferredPodFile {
	/// Run the Pod calls with the authority and Working Area transactions released.
	pub async fn execute(
		self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
	) -> Result<CompletedPodFile> {
		let Self {
			operation,
			access,
			input,
		} = self;
		let pod = &access.pod;
		// Every Scratch Space read says what it read (#1384 decision 4).
		let own = || json!({"source": "own_task_layer", "task": run.task_id});
		let result = match operation {
			PodFile::Read(read, bytes) => PodFileResult::Read({
				let mut value = pod_files::read(outside, pod, read, bytes)
					.await
					.map_err(stale_read)?;
				value["read"] = own();
				value
			}),
			// The Runner stops at the slice and answers with a cursor; it never refuses for time.
			PodFile::Search(search, limits) => PodFileResult::Read({
				let mut value = pod_files::search(outside, pod, search, limits)
					.await
					.map_err(stale_read)?;
				value["read"] = own();
				value
			}),
			PodFile::Patch {
				patch,
				key,
				digest,
				claim,
				apply,
			} => PodFileResult::Patch {
				value: pod_files::patch(outside, pod, &run.id.to_string(), patch, claim, apply)
					.await?,
				key,
				digest,
				claim,
			},
			PodFile::ProcessList => PodFileResult::Process(
				super::pod::processes::list(outside, pod, &run.id.to_string()).await?,
			),
			PodFile::ProcessLog(input) => PodFileResult::Process(
				super::pod::processes::log(outside, pod, &run.id.to_string(), input).await?,
			),
			PodFile::ProcessStop(input) => PodFileResult::Process(
				super::pod::processes::stop(outside, pod, &run.id.to_string(), input).await?,
			),
		};
		Ok(CompletedPodFile {
			result,
			access,
			input,
		})
	}
}

/// One `file_read` or `file_search` of a Scratch Space tree that is not the
/// Run's own Layer, for whoever draws it outside the Run's transaction.
#[derive(Clone, Debug)]
pub struct ScratchQuery(Query);

#[derive(Clone, Debug)]
enum Query {
	Read(ScratchRead, usize),
	Search(ScratchSearch, crate::ports::capabilities::files::Limits),
}

impl ScratchQuery {
	/// The query of a call to the tool `name`.
	pub fn of(
		name: &str,
		input: &Value,
		limits: crate::ports::capabilities::files::Limits,
	) -> Result<Self> {
		Ok(Self(match name {
			"file_read" => Query::Read(parse(input.clone())?, limits.read_bytes),
			"file_search" => Query::Search(parse(input.clone())?, limits),
			_ => {
				return Err(Error::Invalid(format!(
					"{name} reads no Scratch Space tree"
				)));
			}
		}))
	}

	/// Answer the query from the tree or live Pod behind `context`, which is
	/// only inspected: nothing is placed or started for it. Reads blobs or
	/// calls the Runner; the caller holds no transaction.
	pub async fn run(&self, outside: &mut crate::OutsideTx, context: &PodContext) -> Result<Value> {
		let context = PodContext {
			admission: Some(std::sync::Arc::new(InspectionOnly)),
			..context.clone()
		};
		match &self.0 {
			Query::Read(read, bytes) => {
				pod_files::read(outside, &context, read.clone(), *bytes).await
			}
			Query::Search(search, limits) => {
				pod_files::search(outside, &context, search.clone(), *limits).await
			}
		}
		.map_err(stale_read)
	}
}

/// A read of another Task may inspect its live Pod, but cannot start one
/// or adopt a replacement generation on that Task's behalf.
struct InspectionOnly;

#[async_trait::async_trait]
impl PodAdmission for InspectionOnly {
	async fn ensure(
		&self,
		_: &mut crate::OutsideTx,
		_: &PodContext,
	) -> execution_pod::Result<execution_pod::PodReceipt> {
		Err(stale_task_read().into())
	}
}

fn stale_task_read() -> Error {
	Error::StaleTaskPodRead
}

/// A stale fenced read has no effects to recover. Finish this invocation
/// with a recoverable tool result so the Run can use a current placement or
/// verify an already published attachment.
fn stale_read(error: Error) -> Error {
	use crate::ports::capabilities::execution_pod::{ExecutionPodErrorCode, PodOutage};
	if let Error::Port(source) = &error
		&& source
			.downcast_ref::<PodOutage>()
			.is_some_and(|outage| outage.code == ExecutionPodErrorCode::StaleGeneration)
	{
		return stale_task_read();
	}
	error
}

impl CompletedPodFile {
	/// Recheck the Run's authority before disclosing bytes or committing results.
	pub async fn settle(
		self,
		outside: &mut crate::OutsideTx,
		scope: &mut dyn FileScopePort,
		run: &RunMetadata,
		name: &str,
		key: &str,
	) -> Result<Envelope> {
		let area = self
			.access
			.recheck(outside, scope, run, name, self.input)
			.await?;
		let value = match self.result {
			PodFileResult::Read(value) => {
				require_scratch_read(scope, run, &area).await?;
				value
			}
			PodFileResult::Process(value) => value,
			PodFileResult::Patch {
				value,
				key,
				digest,
				claim,
			} => {
				require_scratch_write(scope, run, &area).await?;
				match scope.cached(key, &digest).await? {
					Some(previous) if previous == json!(claim) => {
						scope.complete_patch(key, &digest, claim, &value).await?;
						value
					}
					Some(previous) if previous.is_object() => previous,
					_ => return Err(Error::Conflict("PATCH_CLAIM_CHANGED".into())),
				}
			}
		};
		envelope(scope, &area, key, value)
	}
}
/// What a tool of the Working Area came to under the Run's authority.
enum Dispatched {
	Done(Value),
	DrawPage,
	Read(Box<StoredQuery>),
}

/// A page the caller must draw first is a missing value.
impl From<Option<Value>> for Dispatched {
	fn from(page: Option<Value>) -> Self {
		page.map_or(Self::DrawPage, Self::Done)
	}
}

impl From<Attempt<Value>> for Dispatched {
	fn from(attempt: Attempt<Value>) -> Self {
		match attempt {
			Attempt::Done(value) => Self::Done(value),
			Attempt::Read(query) => Self::Read(query),
		}
	}
}

/// The answer the owner of the Run's authority drew for `planned`, or the plan
/// for it to draw.
async fn settle_read(scope: &mut dyn FileScopePort, planned: Attempt<Value>) -> Result<Dispatched> {
	let query = match planned {
		Attempt::Done(value) => return Ok(Dispatched::Done(value)),
		Attempt::Read(query) => query,
	};
	Ok(match scope.stored(&query)? {
		Some(StoredAnswer::Value(value)) => Dispatched::Done(value),
		Some(StoredAnswer::Files(_)) | None => Dispatched::Read(query),
	})
}

/// Reference reads, capability admission and Runner command control.
async fn dispatch(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	name: &str,
	area: &mut Area,
	input: Value,
	key: &str,
) -> Result<Dispatched> {
	Ok(match name {
		"code_interpreter" | "shell" | "document_read" | "document_create" => {
			let (kind, input) = match name {
				"shell" => (super::pod::SHELL, input),
				"code_interpreter" => (super::pod::PYTHON, input),
				_ => {
					let command = parse::<documents::Convert>(input)?.command(name)?;
					("document", serde_json::to_value(command)?)
				}
			};
			// Commands run only in the Execution Pod of the Run's Scratch Space (#745).
			let pod = scope.pod(run).await?.ok_or_else(|| {
				Error::Conflict("RUNTIME_UNAVAILABLE: no isolated runner configured".into())
			})?;
			let action = Action::PodCommand {
				kind,
				scratch_space_id: pod.scratch_space_id().to_owned(),
			};
			scope.execute(action, area, input, key).await?.into()
		}
		"outbound_get" => scope
			.execute(Action::Outbound, area, input, key)
			.await?
			.into(),
		"skill_list" | "skill_load" | "skill_read" => scope
			.execute(Action::Skill(name), area, input, key)
			.await?
			.into(),
		"shell_poll" | "shell_cancel" | "python_poll" | "python_cancel" | "document_poll"
		| "document_cancel" => scope
			.execute(
				Action::Control {
					kind: match name {
						"python_poll" | "python_cancel" => super::pod::PYTHON,
						"document_poll" | "document_cancel" => "document",
						_ => super::pod::SHELL,
					},
					cancel: name.ends_with("_cancel"),
				},
				area,
				input,
				key,
			)
			.await?
			.into(),
		"file_read" if !input["attachment_id"].is_null() => {
			if !scope
				.binding_snapshot()?
				.supports_thread_attachment_selection()
			{
				return Err(Error::Forbidden);
			}
			let mut input = input;
			let fields = input.as_object_mut().ok_or(Error::Forbidden)?;
			if fields.contains_key("file_id")
				|| fields.contains_key("scope")
				|| fields.contains_key("path")
				|| fields.contains_key("drive")
			{
				return Err(Error::Invalid(
					"provide only the attachment_id selector".into(),
				));
			}
			let id = fields.remove("attachment_id").ok_or(Error::Forbidden)?;
			fields.insert("file_id".into(), id);
			let input: FileRead =
				serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
			if !matches!(input.representation, Representation::PageImage) {
				return Err(Error::Invalid(
					"use page_image to open an attachment by location".into(),
				));
			}
			admit(
				scope,
				run,
				"thread_read",
				json!({"kind":"attachment","id":input.file_id,"representation":"model_input"}),
			)
			.await?;
			let target = requested_page(&input, &run_model(scope, run).await?)?;
			scope
				.attachment_page(input.file_id, input.expected_digest.as_deref(), &target)
				.await?
				.into()
		}
		"file_read" if input["scope"] == "reference_documents" => {
			let mut input = input;
			if let Some(object) = input.as_object_mut() {
				object.remove("scope");
			}
			let selection: FileRead =
				serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
			if matches!(selection.representation, Representation::ModelInput) {
				return Err(Error::Invalid(
					"REPRESENTATION_UNAVAILABLE: a Reference Document is read as text, metadata or a page image"
						.into(),
				));
			}
			let documents = reference_documents(scope, run, area).await?;
			if matches!(selection.representation, Representation::PageImage) {
				return Ok(page_image(scope, run, &documents, selection, true)
					.await?
					.into());
			}
			let planned = stored::read(scope, &documents, selection).await?;
			settle_read(scope, planned).await?
		}
		"file_read" => {
			let selection: FileRead =
				serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
			let config = settings(scope, run).await?;
			let mut references = area.clone();
			references.manifest = json!(scope.bound_references(&config).await?);
			if matches!(selection.representation, Representation::PageImage) {
				return Ok(page_image(scope, run, &references, selection, false)
					.await?
					.into());
			}
			if matches!(selection.representation, Representation::ModelInput) {
				let file = files(&references)?
					.into_iter()
					.find(|file| file.file_id == selection.file_id)
					.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
				ContentPart::modality_for_media_type(&file.media_type)?;
				run_model(scope, run)
					.await?
					.require_media_types([file.media_type.as_str()])?;
			}
			let planned = stored::read(scope, &references, selection).await?;
			settle_read(scope, planned).await?
		}
		"file_search" => {
			let selection: FileSearch =
				serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
			if selection.scope == FileScope::ReferenceDocuments {
				let documents = reference_documents(scope, run, area).await?;
				// As for Reference files: the search returns at its slice with a
				// cursor (#1168 decision 10); this only ends a stalled read.
				let stalled = 2 * scope.limits()?.search_seconds;
				return tokio::time::timeout(std::time::Duration::from_secs(stalled), async {
					// Their text is in the database, read under this authority.
					match stored::search(scope, &documents, selection).await? {
						Attempt::Done(value) => Ok(value),
						Attempt::Read(query) => query.run_in(scope).await,
					}
				})
				.await
				.map_err(|_| {
					Error::Invalid(format!(
						"SEARCH_STALLED: a Reference Document did not answer within {stalled} s; retry"
					))
				})?
				.map(Dispatched::Done);
			}
			if selection.scope != FileScope::References {
				return Err(Error::Invalid(
					"Unsupported search scope. Use scratch, references or reference_documents. For example, {\"scope\":\"scratch\",\"mode\":\"path\",\"query\":\"\"}.".into(),
				));
			}
			let config = settings(scope, run).await?;
			let mut references = area.clone();
			references.manifest = json!(scope.bound_references(&config).await?);
			let planned = stored::search(scope, &references, selection).await?;
			settle_read(scope, planned).await?
		}
		_ => return Err(Error::Forbidden),
	})
}
/// The model the Run uses: its Task Model when one was selected, else its
/// Agent version's model, as the admitted Binding snapshot pinned them.
async fn run_model(scope: &mut dyn FileScopePort, _run: &RunMetadata) -> Result<ModelConfig> {
	scope
		.binding_snapshot()?
		.model()
		.ok_or_else(|| Error::NotFound("the Run has no model".into()))
}
/// Build the same model-facing response for every document source. A text-only
/// read has no media selection and explicitly names what could not be verified.
pub fn document_view(
	target: &PageTarget,
	view: PageView,
	selection: impl FnOnce(String) -> aidash_domain::media::PageImageSelection,
) -> Value {
	let page = target.page;
	match view {
		PageView::Sheets(sheets) => json!({"sheets":sheets}),
		PageView::Image(image) => {
			json!({"page":page,"visual":target.visual,"page_count":image.page_count,
            "image":{"media_type":PAGE_IMAGE_MEDIA_TYPE,"size":image.size,"digest":image.digest,"dpi":PAGE_IMAGE_DPI},
            "selection":selection(image.digest.clone())})
		}
		PageView::Text {
			content,
			truncated,
			page_count,
		} => json!({"page":page,"visual":target.visual,"page_count":page_count,
            "text":content,"truncated":truncated,"visual_details_verified":false,
            "notice": if content.is_empty() {"Reading this page requires a model with image input."} else {"Only extracted text is available. Identify visual details you could not verify."}}),
	}
}

fn requested_page(input: &FileRead, model: &ModelConfig) -> Result<PageTarget> {
	if input.offset.is_some() || input.max_bytes.is_some() {
		return Err(Error::Invalid("a page image has no byte range".into()));
	}
	Ok(PageTarget::new(
		input.page,
		input.visual.clone().unwrap_or_default(),
		model.require_media_types([PAGE_IMAGE_MEDIA_TYPE]).is_err(),
	)?)
}

async fn page_image(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &Area,
	input: FileRead,
	private: bool,
) -> Result<Option<Value>> {
	let file = files(area)?
		.into_iter()
		.find(|file| file.file_id == input.file_id)
		.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
	if input
		.expected_digest
		.as_ref()
		.is_some_and(|digest| digest != &file.digest)
	{
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	let target = requested_page(&input, &run_model(scope, run).await?)?;
	let (digest, view) = if private {
		let Some((original, view)) = scope.render_reference_document_page(&file, &target).await?
		else {
			return Ok(None);
		};
		(original.digest, view)
	} else {
		require_usable(scope, &file).await?;
		(
			file.digest.clone(),
			match scope.render_page(&file, &target).await? {
				Some(view) => view,
				None => return Ok(None),
			},
		)
	};
	let source = private.then(|| aidash_domain::media::ReferenceDocumentSource {
		agent_id: run.agent_id.clone(),
		agent_version: run.agent_version.clone(),
	});
	let mut result = document_view(&target, view, |page_image| {
		aidash_domain::media::PageImageSelection {
			page_image,
			page: target.page,
			origin: match source {
				Some(source) => aidash_domain::media::PageImageOrigin::ReferenceDocument {
					path: file.path.clone(),
					source,
				},
				None => aidash_domain::media::PageImageOrigin::Reference {
					path: file.path.clone(),
				},
			},
			visual: (target.visual != Default::default()).then(|| target.visual.clone()),
			source_digest: digest,
		}
	});
	result["metadata"] = json!(file);
	Ok(Some(result))
}

/// The Run's Reference Documents as an Area manifest, under the Run's current
/// settings: only Runs of the Agent version whose Sources hold them see them.
async fn reference_documents(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	area: &Area,
) -> Result<Area> {
	settings(scope, run).await?;
	let mut documents = area.clone();
	documents.manifest = json!(scope.reference_documents(run).await?);
	Ok(documents)
}
/// Shape a tool result as the Envelope Agents read.
pub fn envelope(
	scope: &mut dyn FileScopePort,
	area: &Area,
	key: &str,
	mut result: Value,
) -> Result<Envelope> {
	let operation_id = result
		.get_mut("operation_id")
		.map(Value::take)
		.and_then(|v| v.as_str().map(str::to_owned))
		.unwrap_or_else(|| key.to_owned());
	let status = result
		.get_mut("status")
		.map(Value::take)
		.and_then(|v| v.as_str().map(str::to_owned))
		.unwrap_or_else(|| "completed".into());
	let generation = result["generation"].as_i64().unwrap_or(area.generation);
	let revision = result["revision"].as_i64().unwrap_or(area.revision);
	if let Some(object) = result.as_object_mut() {
		for field in [
			"operation_id",
			"status",
			"policy_revision",
			"area_id",
			"generation",
			"revision",
		] {
			object.remove(field);
		}
		if let Some(error) = object.get_mut("error") {
			*error = serde_json::to_value(CapabilityError::stored(error))?;
		}
	}
	Ok(Envelope {
		operation_id,
		status,
		policy_revision: scope.policy_revision(),
		area_id: area.id,
		generation,
		revision,
		result,
	})
}
/// The Scratch Space files a message attaches. Each is named by its size and
/// digest here and read part by part as it is sent, so no file is held whole
/// (#1168); what arrives must match the digest.
pub struct MessageFiles {
	pub pod: PodContext,
	pub files: Vec<(FileEntry, ManifestFile)>,
}
impl MessageFiles {
	/// The bytes of file `index` from `offset`, at most one Runner part.
	pub async fn part(
		&self,
		outside: &mut crate::OutsideTx,
		index: usize,
		offset: u64,
	) -> Result<Vec<u8>> {
		let (_, file) = self
			.files
			.get(index)
			.ok_or_else(|| Error::Invalid("message file index out of range".into()))?;
		pod_files::read_part(outside, &self.pod, file, offset).await
	}
}
/// Check the receipt and resolve the Execution Pod for a message's Scratch Space
/// files while inside the authority transaction. Call [`snapshot_message_files`]
/// after releasing the transaction.
pub async fn prepare_message_files_once(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	key: Uuid,
	digest: &str,
	committed: bool,
) -> Result<Option<PodContext>> {
	if scope.cached(key, digest).await?.is_some() || committed {
		return Ok(None);
	}
	if !settings(scope, run).await?.core_capabilities.files {
		return Err(Error::Forbidden);
	}
	let pod = scope
		.pod(run)
		.await?
		.ok_or_else(|| Error::Conflict("RUNTIME_UNAVAILABLE: no Execution Pod".into()))?;
	Ok(Some(pod))
}

/// Name each requested Scratch Space file for a message outside any database
/// transaction.
pub async fn snapshot_message_files(
	outside: &mut crate::OutsideTx,
	pod: PodContext,
	paths: &[String],
) -> Result<MessageFiles> {
	// No count or size cap: Tenant storage bounds the attachments these become
	// (#1168 decision 12).
	let mut files = Vec::with_capacity(paths.len());
	for path in paths {
		let file = pod_files::snapshot_file(outside, &pod, path).await?;
		// The first part tells an image by its signature.
		let head = if file.size == 0 {
			Vec::new()
		} else {
			pod_files::read_part(outside, &pod, &file, 0).await?
		};
		let entry = FileEntry {
			file_id: Uuid::new_v4(),
			path: path.clone(),
			digest: file.sha256.clone(),
			size: file.size,
			scope: FileScope::Received,
			// Generated media and saved HTML open by type in File preview.
			media_type: aidash_domain::provider::generated_file_media_type(path, &head)
				.unwrap_or("application/octet-stream")
				.into(),
			provenance: json!({"kind":"scratch", "scratch_space_id":pod.scratch_space_id()}),
		};
		files.push((entry, file));
	}
	Ok(MessageFiles { pod, files })
}
#[cfg(test)]
mod tests;
