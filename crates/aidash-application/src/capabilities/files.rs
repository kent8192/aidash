//! File tools share current authority, immutable content and generation-bound search cursors.
use aidash_domain::ForbiddenReason;
pub mod documents;

use super::pod::files as pod_files;
use crate::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{self, ManifestFile},
		files::{Action, FileScopePort, PatchClaims, PendingPatch, ScratchSource, VerifiedFile},
		pod_operations::{PodAdmission, PodContext},
	},
};
use aidash_domain::capabilities::extraction::{
	PAGE_IMAGE_DPI, PAGE_IMAGE_MEDIA_TYPE, PageTarget, PageView,
};
use aidash_domain::tool::ReceiptRefusal;
use aidash_domain::{
	RunMetadata,
	capabilities::{
		errors::CapabilityError,
		faults::{Moved, OversizedResult, PodCause, PodEnd, PodFault, RuntimeGap, SearchSource},
		files::*,
		operations::{FileScope, MountedFile as FileEntry},
		sessions::Area,
	},
	model::ModelConfig,
	provider::ContentPart,
	registry::{AgentConfig, EntityRef},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::collections::BTreeSet;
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
		Err(PodFault::ReferenceUnavailable {
			path: file.path.clone(),
		}
		.into())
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
	let (digest, size, kind) = row.ok_or_else(|| PodFault::FileUnavailable)?;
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
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let current = scope
		.entry(&binding.identity.local(), "registry.read")
		.await?;
	scope.check_pinned(&current).await?;
	if aidash_domain::registry::rules::digest(&serde_json::to_value(&current)?) != binding.digest {
		return Err(PodFault::BindingChanged.into());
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
		return Err(PodFault::RetiredFileTool { name: name.into() }.into());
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
		return Err(PodFault::RuntimeUnavailable {
			gap: RuntimeGap::NoExecutionPods,
		}
		.into());
	}
	if let Some(pod) = pod.as_ref()
		&& aidash_domain::tool::concurrency::pod_file_call(name, &input)
	{
		let prepared = prepare_pod_file(scope, run, &area, name, &input).await?;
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
			Some(result) => result,
			None => return Ok(Invocation::DrawPage),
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
	serde_json::from_value(without_nulls(input)).map_err(unreadable)
}
/// The arguments did not decode. The decoder's words are quoted.
fn unreadable(error: serde_json::Error) -> Error {
	PodFault::InputUnreadable {
		words: error.to_string(),
	}
	.into()
}
pub(crate) enum Prepared<T> {
	Replay(Value),
	Call(T),
}

pub enum Invocation {
	DrawPage,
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
		pending: PendingPatch,
		/// Storage writes are held: only the receipt of an earlier dispatch is
		/// looked up.
		held: Option<crate::CapacityPending>,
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
	scratch_context_changed(run, name, Moved::TenantPolicy)
}

fn scratch_context_changed(run: Uuid, name: &str, moved: Moved) -> Error {
	tracing::warn!(%run, name, ?moved, "Scratch Space result withheld at settlement");
	PodFault::ScratchContextChanged {
		moved,
		tool: name.into(),
	}
	.into()
}

impl PodFileAccess {
	async fn recheck(
		&self,
		scope: &mut dyn FileScopePort,
		run: &RunMetadata,
		name: &str,
		input: Value,
	) -> Result<Area> {
		if run.id != self.run_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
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
		let pod = scope.recheck_pod(run).await.map_err(scratch_check(
			Some(run.id),
			"Execution Pod access was denied",
		))?;
		let moved = match &pod {
			None => Some(Moved::ExecutionPod),
			Some(pod) if !pod.settings.same_pod(&self.pod.settings) => Some(Moved::PodSettings),
			// Runner credentials are reissued for the same Run and Scratch Space.
			Some(pod) if pod.credential.is_some() != self.pod.credential.is_some() => {
				Some(Moved::PodCredential)
			}
			Some(_)
				if area.id != self.area.id
					|| area.generation != self.area.generation
					|| area.epoch != self.area.epoch =>
			{
				Some(Moved::WorkingArea)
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
		pending: PendingPatch,
	},
	/// A patch that may have changed files and has no result to record.
	Unsettled(PodEnd),
}

pub struct CompletedPodFile {
	result: PodFileResult,
	access: PodFileAccess,
	input: Value,
}

async fn prepare_pod_file(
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
				.map_err(|_| PodFault::IdempotencyKeyNotUuid)?;
			let patch = input["patch"]
				.as_str()
				.ok_or_else(|| PodFault::PatchNotText)?
				.to_owned();
			let digest =
				aidash_domain::registry::rules::digest(&json!(["scratch_patch", run.id, patch]));
			require_scratch_write(scope, run, area).await?;
			let pending = match scope.cached(key, &digest).await? {
				Some(row) => match PendingPatch::from_row(&row)? {
					Some(pending) => Some(pending),
					None => return Ok(Prepared::Replay(row)),
				},
				None => {
					aidash_domain::capabilities::patch::parse(&patch)?;
					None
				}
			};
			// A resumed claim can write too, so a storage hold covers it.
			let held = if aidash_domain::capabilities::patch::parse_delete_only(&patch).is_err() {
				scope.storage_write_hold(run).await?
			} else {
				None
			};
			// Nothing was sent for a claim without a volume: there is no receipt
			// to look up, and it waits like a new patch.
			if let Some(hold) = &held
				&& pending.as_ref().is_none_or(|claim| claim.volume.is_none())
			{
				return Err(Error::TaskPodCapacityPending(hold.clone()));
			}
			let pending = match pending {
				Some(pending) => pending,
				None => {
					// Under the request's advisory lock, reserve the principal's key.
					let pending = PendingPatch {
						claim: Uuid::new_v4(),
						volume: None,
					};
					scope.cache(key, &digest, &pending.row()).await?;
					pending
				}
			};
			PodFile::Patch {
				patch,
				key,
				digest,
				pending,
				held,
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
		return Err(PodFault::RunNotActive.into());
	}
	Ok(())
}

impl DeferredPodFile {
	/// Run the Pod calls with the authority and Working Area transactions released.
	pub async fn execute(
		self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
		claims: &dyn PatchClaims,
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
				mut pending,
				held,
			} => {
				// The volume is recorded before the first send, so a retry can
				// tell a missing receipt from a volume that was replaced.
				let sent_before = pending.volume.is_some();
				let volume = match pending.volume.take() {
					Some(volume) => volume,
					None => {
						let volume = pod_files::volume(outside, pod).await?;
						claims
							.record_volume(key, &digest, pending.claim, volume)
							.await?
					}
				};
				pending.volume = Some(volume.clone());
				let outcome = pod_files::patch(
					outside,
					pod,
					&run.id.to_string(),
					patch,
					pod_files::PatchDispatch {
						claim: pending.claim,
						volume,
						sent_before,
						held,
					},
				)
				.await?;
				match outcome {
					pod_files::PatchOutcome::Applied(value) => PodFileResult::Patch {
						value,
						key,
						digest,
						pending,
					},
					pod_files::PatchOutcome::Unsettled(end) => PodFileResult::Unsettled(end),
				}
			}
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
				return Err(PodFault::NoScratchTree { name: name.into() }.into());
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
	/// Recheck the Run's authority before disclosing bytes or committing results. A call that
	/// changed something cannot be answered as refused: a refusal of the recheck becomes an
	/// `uncertain` receipt, and a pending claim stays pending.
	pub async fn settle(
		self,
		scope: &mut dyn FileScopePort,
		run: &RunMetadata,
		name: &str,
		key: &str,
	) -> Result<Envelope> {
		let acted = matches!(
			self.result,
			PodFileResult::Patch { .. } | PodFileResult::Unsettled(_)
		) || name == "process_stop";
		let admitted = self.access.area.clone();
		match self.disclose(scope, run, name, key).await {
			Err(error) if acted && error.is_refusal() => {
				let end = PodEnd::ResultWithheld {
					words: error.to_string(),
				};
				envelope(scope, &admitted, key, end.receipt(key))
			}
			disclosed => disclosed,
		}
	}

	async fn disclose(
		self,
		scope: &mut dyn FileScopePort,
		run: &RunMetadata,
		name: &str,
		key: &str,
	) -> Result<Envelope> {
		let area = self.access.recheck(scope, run, name, self.input).await?;
		let value = match self.result {
			PodFileResult::Read(value) => {
				require_scratch_read(scope, run, &area).await?;
				value
			}
			PodFileResult::Process(value) => value,
			PodFileResult::Unsettled(end) => end.receipt(key),
			PodFileResult::Patch {
				value,
				key: claim,
				digest,
				pending,
			} => {
				require_scratch_write(scope, run, &area).await?;
				match scope.cached(claim, &digest).await? {
					Some(previous) if previous == pending.row() => {
						scope
							.complete_patch(claim, &digest, &pending, &value)
							.await?;
						value
					}
					Some(previous) if PendingPatch::from_row(&previous)?.is_none() => previous,
					_ => PodEnd::PatchClaimChanged.receipt(key),
				}
			}
		};
		envelope(scope, &area, key, value)
	}
}
/// Reference reads, capability admission and Runner command control.
async fn dispatch(
	scope: &mut dyn FileScopePort,
	run: &RunMetadata,
	name: &str,
	area: &mut Area,
	input: Value,
	key: &str,
) -> Result<Option<Value>> {
	Ok(Some(match name {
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
			let pod = scope
				.pod(run)
				.await?
				.ok_or_else(|| PodFault::RuntimeUnavailable {
					gap: RuntimeGap::NoIsolatedRunner,
				})?;
			let action = Action::PodCommand {
				kind,
				scratch_space_id: pod.scratch_space_id().to_owned(),
			};
			scope.execute(action, area, input, key).await?
		}
		"outbound_get" => scope.execute(Action::Outbound, area, input, key).await?,
		"skill_list" | "skill_load" | "skill_read" => {
			scope.execute(Action::Skill(name), area, input, key).await?
		}
		"shell_poll" | "shell_cancel" | "python_poll" | "python_cancel" | "document_poll"
		| "document_cancel" => {
			scope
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
		}
		"file_read" if !input["attachment_id"].is_null() => {
			if !scope
				.binding_snapshot()?
				.supports_thread_attachment_selection()
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
			}
			let mut input = input;
			let fields = input
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("attachment_copy input must be an object".into()))?;
			if fields.contains_key("file_id")
				|| fields.contains_key("scope")
				|| fields.contains_key("path")
				|| fields.contains_key("drive")
			{
				return Err(PodFault::AttachmentSelectorNotAlone.into());
			}
			let id = fields
				.remove("attachment_id")
				.ok_or_else(|| Error::Invalid("attachment_copy needs attachment_id".into()))?;
			fields.insert("file_id".into(), id);
			let input: FileRead = serde_json::from_value(input).map_err(unreadable)?;
			if !matches!(input.representation, Representation::PageImage) {
				return Err(PodFault::AttachmentNeedsPageImage.into());
			}
			admit(
				scope,
				run,
				"thread_read",
				json!({"kind":"attachment","id":input.file_id,"representation":"model_input"}),
			)
			.await?;
			let target = requested_page(&input, &run_model(scope, run).await?)?;
			return scope
				.attachment_page(input.file_id, input.expected_digest.as_deref(), &target)
				.await;
		}
		"file_read" if input["scope"] == "reference_documents" => {
			let mut input = input;
			if let Some(object) = input.as_object_mut() {
				object.remove("scope");
			}
			let selection: FileRead = serde_json::from_value(input).map_err(unreadable)?;
			if matches!(selection.representation, Representation::ModelInput) {
				return Err(PodFault::ReferenceDocumentAsModelInput.into());
			}
			let documents = reference_documents(scope, run, area).await?;
			if matches!(selection.representation, Representation::PageImage) {
				return page_image(scope, run, &documents, selection, true).await;
			}
			read(scope, &documents, selection).await?
		}
		"file_read" => {
			let selection: FileRead = serde_json::from_value(input).map_err(unreadable)?;
			let config = settings(scope, run).await?;
			let mut references = area.clone();
			references.manifest = json!(scope.bound_references(&config).await?);
			if matches!(selection.representation, Representation::PageImage) {
				return page_image(scope, run, &references, selection, false).await;
			}
			if matches!(selection.representation, Representation::ModelInput) {
				let file = files(&references)?
					.into_iter()
					.find(|file| file.file_id == selection.file_id)
					.ok_or_else(|| PodFault::FileUnavailable)?;
				ContentPart::modality_for_media_type(&file.media_type)?;
				run_model(scope, run)
					.await?
					.require_media_types([file.media_type.as_str()])?;
			}
			read(scope, &references, selection).await?
		}
		"file_search" => {
			let selection: FileSearch = serde_json::from_value(input).map_err(unreadable)?;
			if selection.scope == FileScope::ReferenceDocuments {
				let documents = reference_documents(scope, run, area).await?;
				// As for Reference files: the search returns at its slice with a
				// cursor (#1168 decision 10); this only ends a stalled read.
				let stalled = 2 * scope.limits()?.search_seconds;
				return tokio::time::timeout(
					std::time::Duration::from_secs(stalled),
					search(scope, &documents, selection),
				)
				.await
				.map_err(|_| PodFault::SearchStalled {
					source: SearchSource::ReferenceDocument,
					seconds: stalled,
				})?
				.map(Some);
			}
			if selection.scope != FileScope::References {
				return Err(PodFault::UnsupportedSearchScope.into());
			}
			let config = settings(scope, run).await?;
			let mut references = area.clone();
			references.manifest = json!(scope.bound_references(&config).await?);
			// The search returns at its slice with a cursor. This guard only ends a
			// search whose file stopped answering mid-read, after twice the slice.
			let stalled = 2 * scope.limits()?.search_seconds;
			tokio::time::timeout(
				std::time::Duration::from_secs(stalled),
				search(scope, &references, selection),
			)
			.await
			.map_err(|_| PodFault::SearchStalled {
				source: SearchSource::ReferenceFile,
				seconds: stalled,
			})??
		}
		_ => return Err(Error::Internal("unknown file operation".into())),
	}))
}
/// The model the Run uses: its Task Model when one was selected, else its
/// Agent version's model, as the admitted Binding snapshot pinned them.
async fn run_model(scope: &mut dyn FileScopePort, _run: &RunMetadata) -> Result<ModelConfig> {
	scope
		.binding_snapshot()?
		.model()
		.ok_or_else(|| PodFault::NoRunModel.into())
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
		return Err(PodFault::PageImageWithByteRange.into());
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
		.ok_or_else(|| PodFault::FileUnavailable)?;
	if input
		.expected_digest
		.as_ref()
		.is_some_and(|digest| digest != &file.digest)
	{
		return Err(PodFault::FileChanged.into());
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
pub async fn read(scope: &mut dyn FileScopePort, area: &Area, input: FileRead) -> Result<Value> {
	let file = files(area)?
		.into_iter()
		.find(|f| f.file_id == input.file_id)
		.ok_or_else(|| PodFault::FileUnavailable)?;
	require_usable(scope, &file).await?;
	if input
		.expected_digest
		.as_ref()
		.is_some_and(|digest| digest != &file.digest)
	{
		return Err(PodFault::FileChanged.into());
	}
	if matches!(input.representation, Representation::ModelInput) {
		if input.expected_digest.as_deref() != Some(file.digest.as_str())
			|| input.offset.is_some()
			|| input.max_bytes.is_some()
		{
			return Err(PodFault::ModelInputNeedsDigest.into());
		}
		// No size is checked beforehand: a provider that refuses the size says so
		// as `provider_input_too_large` (#1168 decision 12).
		ContentPart::modality_for_media_type(&file.media_type)?;
		return Ok(json!({"metadata":file,"digest":file.digest,"truncated":false}));
	}
	if matches!(input.representation, Representation::Metadata) {
		return Ok(json!({"metadata":file,"digest":file.digest,"truncated":false}));
	}
	if matches!(input.representation, Representation::PageImage)
		|| input.page.is_some()
		|| input.visual.is_some()
	{
		return Err(PodFault::PageImageFromOtherSource.into());
	}
	let requested = input.offset.unwrap_or(0);
	let offset = requested.min(usize::try_from(file.size).unwrap_or(usize::MAX));
	let read_start = offset.saturating_sub(3);
	// A larger request reads the Run's most; `truncated` and `next_offset` say
	// where the rest starts (#1168 decision 9).
	let read_bytes = scope.limits()?.read_bytes;
	let limit = input.max_bytes.unwrap_or(read_bytes).min(read_bytes);
	if limit == 0 {
		return Err(PodFault::InvalidReadRange.into());
	}
	let read_limit = limit.saturating_add(offset - read_start);
	let bytes = if file.scope == FileScope::ReferenceDocuments {
		scope
			.reference_document_range(&file, read_start as u64, read_limit as u64)
			.await?
	} else {
		let mut object = tokio::time::timeout(
			std::time::Duration::from_secs(scope.limits()?.search_seconds),
			scope.open(&file),
		)
		.await
		.map_err(|_| PodFault::ReadTimeLimit)??;
		object
			.read_range(read_start as u64, read_limit as u64)
			.await?
	};
	let mut start = offset - read_start;
	if start > bytes.len() {
		return Err(PodFault::FileChanged.into());
	}
	while !super::projection::boundary(&bytes, start) {
		start -= 1;
	}
	let offset = read_start + start;
	let bytes = &bytes[start..bytes.len().min(start.saturating_add(limit))];
	let text = match std::str::from_utf8(bytes) {
		Ok(text) => text,
		Err(error) if error.error_len().is_none() => {
			std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| {
				Error::Internal("file text did not decode up to its valid length".into())
			})?
		}
		Err(_) => {
			return Err(PodFault::NotUtf8AtOffset.into());
		}
	};
	let end = offset + text.len();
	if end == offset && (offset as u64) < file.size {
		return Err(PodFault::ReadBudget.into());
	}
	let mut result = json!({"content":text,"metadata":file,"digest":file.digest,"encoding":"utf8","next_offset":((end as u64)<file.size).then_some(end),"truncated":(end as u64)<file.size});
	if offset != requested {
		result["input_correction"] = json!({"field":"offset","requested":requested,"used":offset});
	}
	Ok(result)
}
pub async fn search(
	scope: &mut dyn FileScopePort,
	area: &Area,
	input: FileSearch,
) -> Result<Value> {
	// Without a limit a page holds as many results as its bytes allow.
	let limit = input.limit.unwrap_or(usize::MAX);
	// An empty query lists paths; only path mode has a meaning for it.
	if (input.query.is_empty() && !matches!(input.mode, SearchMode::Path))
		|| input.query.len() > 1024
		|| limit == 0
	{
		return Err(PodFault::InvalidSearchBudget.into());
	}
	if let Some(path) = &input.path {
		aidash_domain::registry::rules::validate_path(path)?;
	}
	let pattern = match input.mode {
		SearchMode::Regex => Some(
			regex::RegexBuilder::new(&input.query)
				.size_limit(65536)
				.build()
				.map_err(|_| PodFault::InvalidRegex)?,
		),
		_ => None,
	};
	let hash = aidash_domain::registry::rules::digest(&json!([
		input.query,
		input.mode,
		input.scope,
		input.path,
		&area.manifest
	]));
	let mut cursor = match input
		.cursor
		.as_deref()
		.filter(|value| !value.trim().is_empty())
	{
		Some(encoded) if encoded.len() <= 2048 => serde_json::from_slice::<Cursor>(
			&URL_SAFE_NO_PAD
				.decode(encoded)
				.map_err(|_| PodFault::InvalidCursor)?,
		)
		.map_err(|_| PodFault::InvalidCursor)?,
		Some(_) => return Err(PodFault::InvalidCursor.into()),
		None => Cursor {
			area: area.id,
			generation: area.generation,
			revision: area.revision,
			query: hash.clone(),
			file: 0,
			line: 0,
		},
	};
	if cursor.area != area.id
		|| cursor.generation != area.generation
		|| cursor.revision != area.revision
		|| cursor.query != hash
	{
		return Err(PodFault::StaleCursor.into());
	}
	let files = files(area)?;
	// A Reference file revoked after the Area was given it drops out of the search
	// and the rest stay searchable. One query covers the whole Reference set.
	let revoked = if input.scope == FileScope::References {
		let ids = files.iter().filter_map(reference_of).collect::<Vec<_>>();
		if ids.is_empty() {
			BTreeSet::new()
		} else {
			scope.unusable_references(&ids).await?
		}
	} else {
		BTreeSet::new()
	};
	let started = std::time::Instant::now();
	// Return what was found when the slice ends, with a cursor to continue.
	// Always make some progress first.
	let limits = scope.limits()?;
	let budget = std::time::Duration::from_secs(limits.search_seconds);
	let page_budget = limits.search_bytes.saturating_sub(2768);
	let mut page_bytes = 0;
	let mut scanned = false;
	let mut matches = vec![];
	let mut unavailable: Vec<Value> = vec![];
	'files: while cursor.file < files.len() {
		if scanned && started.elapsed() > budget {
			break;
		}
		let file = &files[cursor.file];
		if serde_json::to_value(file.scope)? != serde_json::to_value(input.scope)?
			|| input.path.as_ref().is_some_and(|path| {
				file.path != *path && !file.path.starts_with(&format!("{path}/"))
			}) || reference_of(file).is_some_and(|id| revoked.contains(&id))
		{
			cursor.file += 1;
			cursor.line = 0;
			continue;
		}
		let mut reader: Box<dyn VerifiedFile> = if matches!(input.mode, SearchMode::Path) {
			Box::new(MemoryReader {
				bytes: file.path.as_bytes().to_vec(),
				offset: 0,
			})
		} else {
			scope.open(file).await?
		};
		let mut exhausted = true;
		let mut index = 0;
		loop {
			let line = match bounded_line(&mut *reader).await {
				Ok(Some(line)) => line,
				Ok(None) => break,
				// A file with a very long line, such as minified JSON, must not
				// stop a search of everything else.
				Err(Error::ToolRefused(refusal))
					if matches!(
						*refusal,
						ReceiptRefusal::Pod(PodCause::Refused(PodFault::SearchLineLimit))
					) && input.path.as_deref() != Some(&file.path) =>
				{
					// A full page must not lose what it found: stop here with a cursor, and
					// the next page, which starts empty, reports this file and moves on.
					let item = json!({"file_id":file.file_id,"error":"SEARCH_LINE_LIMIT"});
					let bytes = page_bytes + item.to_string().len() + 1;
					if matches.len() + unavailable.len() >= limit || bytes > page_budget {
						cursor.line = index;
						exhausted = false;
						break;
					}
					page_bytes = bytes;
					unavailable.push(item);
					scanned = true;
					break;
				}
				Err(error) => return Err(error),
			};
			let index = {
				let current = index;
				index += 1;
				current
			};
			if index < cursor.line {
				continue;
			}
			let Ok(line) = std::str::from_utf8(&line) else {
				if input.path.as_deref() == Some(&file.path) {
					return Err(PodFault::SearchedFileNotUtf8.into());
				}
				let item = json!({"file_id":file.file_id,"error":"REPRESENTATION_UNAVAILABLE"});
				let bytes = page_bytes + item.to_string().len() + 1;
				if matches.len() + unavailable.len() >= limit || bytes > page_budget {
					cursor.line = index;
					exhausted = false;
					break;
				}
				page_bytes = bytes;
				scanned = true;
				unavailable.push(item);
				break;
			};
			if scanned && index % 64 == 0 && started.elapsed() > budget {
				cursor.line = index;
				break 'files;
			}
			scanned = true;
			let found = pattern
				.as_ref()
				.map_or_else(|| line.contains(&input.query), |p| p.is_match(line));
			if found {
				let mut end = line.len().min(512);
				while !line.is_char_boundary(end) {
					end -= 1;
				}
				let item = json!({"file_id":file.file_id,"path":file.path,"digest":file.digest,"location":{"line":index+1,"source":file.provenance},"snippet":&line[..end]});
				let byte_count = page_bytes + item.to_string().len() + 1;
				if matches.len() + unavailable.len() >= limit || byte_count > page_budget {
					if matches.is_empty() && unavailable.is_empty() {
						return Err(PodFault::SearchResultTooLarge {
							result: OversizedResult::ConfiguredMatch,
						}
						.into());
					}
					cursor.line = index;
					exhausted = false;
					break;
				}
				page_bytes = byte_count;
				matches.push(item);
			}
			cursor.line = index + 1;
		}
		if !exhausted {
			break;
		}
		cursor.file += 1;
		cursor.line = 0;
	}
	let next = (cursor.file < files.len()).then(|| {
		URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("cursor serialization"))
	});
	Ok(
		json!({"matches":matches,"unavailable":unavailable,"truncated":next.is_some(),"next_cursor":next}),
	)
}
async fn bounded_line(reader: &mut dyn VerifiedFile) -> Result<Option<Vec<u8>>> {
	let mut output = vec![];
	loop {
		let bytes = reader.fill_buf().await?;
		if bytes.is_empty() {
			return Ok((!output.is_empty()).then_some(output));
		}
		let end = bytes.iter().position(|b| *b == b'\n');
		let count = end.map_or(bytes.len(), |n| n + 1);
		if output.len() + count > 65536 {
			return Err(PodFault::SearchLineLimit.into());
		}
		output.extend_from_slice(&bytes[..count]);
		reader.consume(count);
		if end.is_some() {
			output.pop();
			return Ok(Some(output));
		}
	}
}
struct MemoryReader {
	bytes: Vec<u8>,
	offset: usize,
}
#[async_trait::async_trait]
impl VerifiedFile for MemoryReader {
	async fn read_range(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>> {
		let offset = usize::try_from(offset).map_err(|_| PodFault::InvalidReadRange)?;
		if offset > self.bytes.len() {
			return Err(PodFault::InvalidReadRange.into());
		}
		Ok(
			self.bytes[offset..self.bytes.len().min(offset.saturating_add(limit as usize))]
				.to_vec(),
		)
	}
	async fn fill_buf(&mut self) -> Result<&[u8]> {
		Ok(&self.bytes[self.offset..])
	}
	fn consume(&mut self, count: usize) {
		self.offset = self.bytes.len().min(self.offset + count);
	}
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
			.ok_or_else(|| PodFault::MessageFileIndex)?;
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
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	let pod = scope
		.pod(run)
		.await?
		.ok_or_else(|| PodFault::RuntimeUnavailable {
			gap: RuntimeGap::NoExecutionPod,
		})?;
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
