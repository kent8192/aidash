//! ADR 0211 storage and participant read-back verification for work-queue items.

use crate::apps::execution::{
	capabilities::models::CoreOperations,
	models::{
		context_journal::{RunContextEvent, RunContextJournal},
		task_pods::{TaskLayer, TaskPod},
	},
	repositories::task_pods::{
		self,
		view::{SavedTree, SavedTreeKey, TaskLayerFileLookup, TreeRequest, Unserved, saved_tree},
	},
};
use crate::apps::identity::services::execution::conductor::Federation;
use crate::apps::workspaces::repositories::scratch;
use crate::authorization::access::Access;
use crate::{Error, Result};
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime as _, FileManifestRequest,
};
use aidash_domain::agent_result::{AgentStatus, Recorded, payload};
use aidash_domain::capabilities::faults::files_may_differ;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	Run,
	capabilities::Digest,
	context::ContextEvent,
	registry::{
		bindings::BindingSnapshot,
		rules::{digest as canonical_digest, validate_path},
	},
	scratch::lifecycle::{LayerState, PodState},
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Outcome of verifying a `File` or `ReadBack` requirement against `/work`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) enum Check {
	/// File metadata was confirmed (never includes file contents).
	Verified(Value),
	/// Confirmed absent, or path is undeclared, directory, symlink, or invalid.
	Missing,
	/// File exists with verified metadata, but participant read-back is missing or stale.
	Unread,
	/// Host could not verify rights, locality, Task Layer, or Runner state right now.
	Unavailable,
	/// The placement or saved tree changed since its files were read outside locks, or a
	/// checkpoint is still settling. A later evaluation can read the files.
	Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedFile {
	version: String,
	sha256: String,
	size: u64,
	source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StorageProbe {
	Found(VerifiedFile),
	Missing,
	Unavailable,
	Stale,
	/// The Runner could not answer now. It says nothing about the file.
	Retryable(String),
}

pub(in super::super) struct LivePodTarget {
	tenant: String,
	binding: aidash_application::scratch::space_base::TaskPlacement,
	rel: String,
}

/// A read of one Task's files, planned under the judge's authority and made
/// with no transaction open.
pub(in super::super) enum FileTarget {
	/// The Runner answers for a live Pod.
	Pod(Box<LivePodTarget>),
	/// The stored tree of a Layer no Pod serves.
	Saved {
		tree: Box<SavedTree>,
		paths: BTreeSet<String>,
	},
	/// The tree of a saved copy that has to be built before it can be read.
	Request(TreeRequest),
	/// Observed Task Layer diff against its baseline Space Base version.
	Diff {
		run_id: Uuid,
		proof: task_pods::view::LayerDiffKey,
		plan: Box<task_pods::view::LayerDiffPlan>,
	},
}

// This is read-only evidence, never a Task Layer transition. A new placement
// cannot use an old Pod's answer, even when generation numbers coincide.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ManifestKey {
	space: Uuid,
	layer: Uuid,
	pod: Uuid,
	pod_generation: u64,
	task: Uuid,
	task_generation: u64,
	path: String,
}

impl ManifestKey {
	fn new(binding: &aidash_application::scratch::space_base::TaskPlacement, path: &str) -> Self {
		Self {
			space: binding.scratch_space_id,
			layer: binding.layer_id,
			pod: binding.fence.pod_id,
			pod_generation: binding.fence.pod_generation.get(),
			task: binding.fence.task_id,
			task_generation: binding.fence.task_generation.get(),
			path: path.to_owned(),
		}
	}
}

/// The files read outside the judge's transaction.
#[derive(Default)]
pub(crate) struct FetchedFiles {
	pods: BTreeMap<ManifestKey, StorageProbe>,
	/// The digest of each path read from a saved tree, `None` when the tree
	/// has no such file. The whole tree is `None` when it is not readable.
	saved: BTreeMap<SavedTreeKey, Option<BTreeMap<String, Option<Digest>>>>,
	/// Observed Task Layer diffs keyed by `(run_id, proof)` so adoption
	/// rejects stale or replaced placements/saved trees.
	diffs: BTreeMap<(Uuid, task_pods::view::LayerDiffKey), task_pods::view::LayerDiff>,
}

/// Outcome of revalidating an observed Task Layer diff at evidence adoption.
pub(super) enum DiffCheck {
	Found(task_pods::view::LayerDiff),
	Empty,
	Unavailable,
	Stale,
}

/// What a saved tree holds at a path.
#[derive(Debug, PartialEq, Eq)]
enum SavedFile {
	Found(Digest),
	Missing,
	Unavailable,
	/// The tree or the path was not read.
	Stale,
}

impl FetchedFiles {
	/// A missing answer for the current placement invalidates this judgment.
	/// It says nothing about whether the file exists on the new Pod.
	fn pod(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		path: &str,
	) -> StorageProbe {
		self.pods
			.get(&ManifestKey::new(binding, path))
			.cloned()
			.unwrap_or(StorageProbe::Stale)
	}

	/// The same for a saved tree: only the tree the Layer shows now counts.
	fn saved(&self, tree: &SavedTreeKey, path: &str) -> SavedFile {
		match self.saved.get(tree) {
			None => SavedFile::Stale,
			Some(None) => SavedFile::Unavailable,
			Some(Some(files)) => match files.get(path) {
				None => SavedFile::Stale,
				Some(None) => SavedFile::Missing,
				Some(Some(digest)) => SavedFile::Found(*digest),
			},
		}
	}

	fn has_diff(&self, run_id: Uuid) -> bool {
		self.diffs.keys().any(|(id, _)| *id == run_id)
	}
}

#[derive(Debug, Clone)]
pub(super) struct JournalRecord {
	pub(super) seq: u64,
	pub(super) event: ContextEvent,
	created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct WriteOperationInfo {
	state: OperationState,
	updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadBackSummary {
	read_count: usize,
	last_read_seq: u64,
}

/// Verify a submitted `/work` file (`participant_read == false`) or participant read-back
/// (`participant_read == true`) for `run` using the caller's existing judging authority.
pub(in super::super) async fn check(
	f: &Federation,
	access: &mut Access,
	run: &Run,
	path: &str,
	participant_read: bool,
	files: &FetchedFiles,
) -> Result<Check> {
	let Some(rel) = normalize_work_path(path) else {
		return Ok(Check::Missing);
	};
	let Some(space_id) = verify_access(f, access, run).await? else {
		return Ok(Check::Unavailable);
	};
	let file = match inspect_work_file(f, access, run, space_id, &rel, files).await? {
		StorageProbe::Found(file) => file,
		StorageProbe::Missing => return Ok(Check::Missing),
		StorageProbe::Unavailable => return Ok(Check::Unavailable),
		StorageProbe::Stale => return Ok(Check::Stale),
		StorageProbe::Retryable(message) => {
			return Err(Error::upstream(
				aidash_application::upstream::Service::Runner,
				"file_manifest",
				message,
			));
		}
	};
	if !participant_read {
		return Ok(Check::Verified(verified_metadata(
			&rel,
			&file,
			run.task_id,
			run.id,
			None,
		)));
	}
	let Some(entries) = load_journal_entries(access, run).await? else {
		return Ok(Check::Unavailable);
	};
	let ops = load_write_operations(access, run).await?;
	let Some(summary) = verify_participant_read_back(
		run.task_id,
		run.context.binding_snapshot.as_deref(),
		&rel,
		&file,
		&entries,
		&ops,
	) else {
		return Ok(Check::Unread);
	};
	Ok(Check::Verified(verified_metadata(
		&rel,
		&file,
		run.task_id,
		run.id,
		Some(&summary),
	)))
}

/// Only inspect submitted files an eligible Run actually read in this item's output directory.
/// A file path in prose alone is never a request to go searching the working area.
pub(super) fn observed_paths(run: &Run, output_dir: &str) -> std::collections::BTreeSet<String> {
	let prefix = output_dir.trim_start_matches("/work/");
	run.context
		.events()
		.filter_map(|event| {
			let ContextEvent::Tool { call, result, .. } = event else {
				return None;
			};
			let result = payload(result);
			if resolve_operation(run.context.binding_snapshot.as_deref(), &call.name) != "file_read"
				|| result["read"]["source"] != "own_task_layer"
			{
				return None;
			}
			let path = normalize_work_path(
				result["path"]
					.as_str()
					.or_else(|| call.arguments["path"].as_str())?,
			)?;
			path.starts_with(prefix).then_some(path)
		})
		.collect()
}

/// Normalize a `/work`-relative or `/work/...` path, rejecting directories, traversal, and other roots.
fn normalize_work_path(raw: &str) -> Option<String> {
	if raw.is_empty() || raw.ends_with('/') {
		return None;
	}
	let stripped = if let Some(after_slash) = raw.strip_prefix('/') {
		after_slash.strip_prefix("work/")?
	} else {
		raw.strip_prefix("work/").unwrap_or(raw)
	};
	if stripped.is_empty() || stripped.contains('\\') {
		return None;
	}
	validate_path(stripped).ok()?;
	Some(stripped.to_owned())
}

async fn verify_access(f: &Federation, access: &mut Access, run: &Run) -> Result<Option<Uuid>> {
	if !run.is_local(f.store.deployment.as_str()) {
		return Ok(None);
	}
	if !access.run_visible(run.metadata()).await? {
		return Ok(None);
	}
	if !access.allowed(run.thread_id, "thread.read").await? {
		return Ok(None);
	}
	let tenant = access.identity.tenant.clone();
	if run_revoked(&mut **access.tx, &tenant, run.id).await? {
		return Ok(None);
	}
	let mut services = scratch::NativeScratchServices {
		policy: &f.config.scratch_policy,
	};
	let (space_id, starter) = match services.run_binding_metadata(access, &run.metadata()).await {
		Ok(binding) => binding,
		Err(aidash_application::Error::ForbiddenBecause(_)) => return Ok(None),
		Err(error) => return Err(error.into()),
	};
	let Some(space) = scratch::hold_for_use(&mut **access.tx, &tenant, space_id).await? else {
		return Ok(None);
	};
	Ok((space.node == run.node && space.may_use(&starter)).then_some(space_id))
}

pub(in super::super) async fn run_revoked(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
) -> Result<bool> {
	let sql = Query::select()
		.column(Alias::new("run_id"))
		.from(Alias::new("egress_run_revocations"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
		.to_string(PostgresQueryBuilder);
	Ok(crate::database::native::query_scalar::<Uuid>(&sql)
		.scalar_optional(tx)
		.await?
		.is_some())
}

async fn load_pod_and_layer(
	access: &mut Access,
	tenant: &str,
	space_id: Uuid,
	task_id: Uuid,
) -> Result<(Option<TaskPod>, Option<TaskLayer>)> {
	let err = reinhardt::core::exception::Error::from;
	let pods = TaskPod::objects()
		.filter(TaskPod::field_tenant().eq(tenant.to_owned()))
		.filter(TaskPod::field_scratch_space_id().eq(space_id))
		.filter(TaskPod::field_task_id().eq(Some(task_id)))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(err)?;
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
		.filter(TaskLayer::field_scratch_space_id().eq(space_id))
		.filter(TaskLayer::field_task_id().eq(task_id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(err)?;
	let pod = pods.into_iter().max_by_key(|p| {
		(
			matches!(p.state.as_str(), "running" | "provisioning"),
			p.generation,
		)
	});
	let layer = layers.into_iter().max_by_key(|l| l.task_generation);
	Ok((pod, layer))
}

/// Whether nothing may read `layer`'s files any more.
fn withdrawn(layer: &TaskLayer) -> bool {
	layer.discarded || layer.discarded_at.is_some() || layer.thread_deleted
}

/// Whether `pod` is stopping on a volume whose final copy is still to come.
/// Until then its processes may write, and no saved copy is the newest one.
fn draining(pod: Option<&TaskPod>, layer: &TaskLayer) -> bool {
	pod.is_some_and(|pod| pod.state == PodState::Draining.as_str())
		&& layer.has_volume
		&& !layer.lost
		&& layer.state != LayerState::Unsaved.as_str()
		&& layer.result_version_id.is_none()
		&& layer.retained_version_id.is_none()
}

pub(super) async fn plan_run_diff(
	f: &Federation,
	access: &mut Access,
	run: &Run,
) -> Result<Option<FileTarget>> {
	let Some(space_id) = verify_access(f, access, run).await? else {
		return Ok(None);
	};
	let tenant = access.identity.tenant.clone();
	Ok(
		match task_pods::view::plan_layer_diff(
			access.tx.native_mut(),
			&f.store,
			&tenant,
			space_id,
			run.task_id,
		)
		.await?
		{
			Some(task_pods::view::PlannedLayerDiff::Diff(plan)) => Some(FileTarget::Diff {
				run_id: run.id,
				proof: plan.proof(),
				plan: Box::new(plan),
			}),
			Some(task_pods::view::PlannedLayerDiff::Request(request)) => {
				Some(FileTarget::Request(request))
			}
			None => None,
		},
	)
}

/// Revalidate Scratch membership, Run visibility, and exact Task Layer proof
/// under the current `access` before adopting a prefetched diff.
pub(super) async fn check_run_diff(
	f: &Federation,
	access: &mut Access,
	run: &Run,
	files: &FetchedFiles,
) -> Result<DiffCheck> {
	let had_diff = files.has_diff(run.id);
	let Some(space_id) = verify_access(f, access, run).await? else {
		return Ok(if had_diff {
			DiffCheck::Unavailable
		} else {
			DiffCheck::Empty
		});
	};
	let tenant = access.identity.tenant.clone();
	match task_pods::view::plan_layer_diff(
		access.tx.native_mut(),
		&f.store,
		&tenant,
		space_id,
		run.task_id,
	)
	.await?
	{
		Some(task_pods::view::PlannedLayerDiff::Diff(plan)) => {
			let key = (run.id, plan.proof());
			Ok(match files.diffs.get(&key) {
				Some(diff) => DiffCheck::Found(diff.clone()),
				None => DiffCheck::Stale,
			})
		}
		Some(task_pods::view::PlannedLayerDiff::Request(_)) | None => Ok(if had_diff {
			DiffCheck::Stale
		} else {
			DiffCheck::Empty
		}),
	}
}

/// Name the files a judgment reads, using the database alone.
pub(in super::super) async fn plan_files(
	f: &Federation,
	access: &mut Access,
	run: &Run,
	paths: &[String],
) -> Result<Vec<FileTarget>> {
	let paths: BTreeSet<String> = paths
		.iter()
		.filter_map(|raw| normalize_work_path(raw))
		.collect();
	if paths.is_empty() {
		return Ok(Vec::new());
	}
	let Some(space_id) = verify_access(f, access, run).await? else {
		return Ok(Vec::new());
	};
	let tenant = access.identity.tenant.clone();
	let (pod, layer) = load_pod_and_layer(access, &tenant, space_id, run.task_id).await?;
	if layer.as_ref().is_some_and(withdrawn) {
		return Ok(Vec::new());
	}
	if !pod
		.as_ref()
		.is_some_and(|p| matches!(p.state.as_str(), "running" | "provisioning"))
	{
		let Some(layer) = layer else {
			return Ok(Vec::new());
		};
		if draining(pod.as_ref(), &layer) {
			return Ok(Vec::new());
		}
		return Ok(match saved_tree(access.tx.native_mut(), &layer).await? {
			Ok(tree) => vec![FileTarget::Saved {
				tree: Box::new(tree),
				paths,
			}],
			Err(Unserved::Pending(Some(request))) => vec![FileTarget::Request(request)],
			Err(Unserved::Pending(None) | Unserved::Answer(_)) => Vec::new(),
		});
	}
	if f.store.capabilities.0.runner.is_none() {
		return Ok(Vec::new());
	}
	let binding = match task_pods::existing(&mut **access.tx, space_id, run.task_id).await {
		Ok(binding) => binding,
		Err(
			Error::NotFound(_)
			| Error::Conflict(_)
			| Error::ForbiddenBecause(_)
			| Error::Unavailable(_),
		) => {
			return Ok(Vec::new());
		}
		Err(error) => return Err(error),
	};
	Ok(paths
		.into_iter()
		.map(|rel| {
			FileTarget::Pod(Box::new(LivePodTarget {
				tenant: tenant.clone(),
				binding: binding.clone(),
				rel,
			}))
		})
		.collect())
}

/// The paths to read from each saved tree. Participants of one item can share
/// a tree and each ask for other files of it.
fn by_tree<T>(
	targets: impl IntoIterator<Item = (SavedTreeKey, T, BTreeSet<String>)>,
) -> BTreeMap<SavedTreeKey, (T, BTreeSet<String>)> {
	let mut trees = BTreeMap::new();
	for (key, tree, paths) in targets {
		trees
			.entry(key)
			.or_insert_with(|| (tree, BTreeSet::new()))
			.1
			.extend(paths);
	}
	trees
}

/// Read the planned files from the Runner and the object store. The caller
/// holds no transaction.
pub(in super::super) async fn fetch_files(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	targets: Vec<FileTarget>,
) -> Result<FetchedFiles> {
	crate::database::provider_io::require_no_transaction("judge file evidence");
	let mut fetched = FetchedFiles::default();
	let mut saved = Vec::new();
	for target in targets {
		match target {
			FileTarget::Pod(target) => {
				let key = ManifestKey::new(&target.binding, &target.rel);
				if let std::collections::btree_map::Entry::Vacant(entry) = fetched.pods.entry(key) {
					entry.insert(inspect_live_pod(outside, f, *target).await?);
				}
			}
			FileTarget::Saved { tree, paths } => saved.push((tree.key(), tree, paths)),
			FileTarget::Request(request) => request.ask(outside, &f.store).await?,
			FileTarget::Diff {
				run_id,
				proof,
				plan,
			} => {
				let diff = task_pods::view::compute_layer_diff(outside, &f.store, *plan).await?;
				fetched.diffs.insert((run_id, proof), diff);
			}
		}
	}
	for (key, (tree, paths)) in by_tree(saved) {
		let found = tree.digests(&f.store, &paths).await?;
		fetched.saved.insert(
			key,
			found.map(|found| {
				paths
					.into_iter()
					.map(|path| {
						let digest = found.get(&path).copied();
						(path, digest)
					})
					.collect()
			}),
		);
	}
	Ok(fetched)
}

async fn inspect_work_file(
	f: &Federation,
	access: &mut Access,
	run: &Run,
	space_id: Uuid,
	rel: &str,
	files: &FetchedFiles,
) -> Result<StorageProbe> {
	let tenant = access.identity.tenant.clone();
	let (pod, layer) = load_pod_and_layer(access, &tenant, space_id, run.task_id).await?;

	if pod.is_none() && layer.is_none() {
		return Ok(StorageProbe::Missing);
	}
	if layer.as_ref().is_some_and(withdrawn) {
		return Ok(StorageProbe::Unavailable);
	}
	if let Some(pod) = pod.as_ref()
		&& matches!(pod.state.as_str(), "running" | "provisioning")
	{
		if f.store.capabilities.0.runner.is_none() {
			return Ok(StorageProbe::Unavailable);
		}
		let binding = match task_pods::existing(&mut **access.tx, space_id, run.task_id).await {
			Ok(binding) => binding,
			// The Pod or its Layer has just been replaced or is being saved.
			Err(Error::NotFound(_)) => return Ok(StorageProbe::Stale),
			Err(Error::Conflict(_) | Error::ForbiddenBecause(_) | Error::Unavailable(_)) => {
				return Ok(StorageProbe::Unavailable);
			}
			Err(error) => return Err(error),
		};
		return Ok(files.pod(&binding, rel));
	}
	let Some(layer) = layer.as_ref() else {
		return Ok(StorageProbe::Unavailable);
	};
	if draining(pod.as_ref(), layer) {
		return Ok(StorageProbe::Stale);
	}
	let lookup = match saved_tree(access.tx.native_mut(), layer).await? {
		Err(Unserved::Answer(answer)) => answer,
		Err(Unserved::Pending(_)) => return Ok(StorageProbe::Stale),
		Ok(tree) => match files.saved(&tree.key(), rel) {
			SavedFile::Found(digest) => tree.stat(&mut **access.tx, digest).await?,
			SavedFile::Missing => TaskLayerFileLookup::Missing,
			SavedFile::Unavailable => TaskLayerFileLookup::Unavailable,
			SavedFile::Stale => return Ok(StorageProbe::Stale),
		},
	};
	match lookup {
		TaskLayerFileLookup::Found {
			version,
			sha256,
			size,
		} => Ok(StorageProbe::Found(VerifiedFile {
			version,
			sha256,
			size,
			source: "task_layer",
		})),
		TaskLayerFileLookup::Missing => Ok(StorageProbe::Missing),
		TaskLayerFileLookup::Unavailable => Ok(StorageProbe::Unavailable),
	}
}

async fn inspect_live_pod(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	target: LivePodTarget,
) -> Result<StorageProbe> {
	let LivePodTarget {
		tenant,
		binding,
		rel,
	} = target;
	let space_id = binding.scratch_space_id;
	let pod_generation = binding.fence.pod_generation;
	let layer_gen = binding.fence.task_generation;
	let rel = rel.as_str();
	let runner = match task_pods::bound_runner(&f.store, &tenant, binding).await {
		Ok(runner) => runner,
		Err(
			Error::NotFound(_)
			| Error::Conflict(_)
			| Error::ForbiddenBecause(_)
			| Error::Unavailable(_)
			| Error::Invalid(_),
		) => return Ok(StorageProbe::Unavailable),
		Err(error) => return Err(error),
	};
	let manifest = match runner
		.file_manifest(
			outside,
			&FileManifestRequest {
				scratch_space_id: space_id.to_string(),
				root: rel.to_owned(),
				ignore_files: Vec::new(),
				exclude: Vec::new(),
				include: Vec::new(),
				max_files: Some(2),
				after: None,
				missing_ok: true,
			},
		)
		.await
	{
		Ok(result) => result,
		Err(error) => return Ok(classify_manifest_error(&error)),
	};
	if manifest.skipped_symlinks.iter().any(|p| p == rel) {
		return Ok(StorageProbe::Missing);
	}
	let Some(file) = manifest.files.into_iter().find(|entry| entry.path == rel) else {
		return Ok(StorageProbe::Missing);
	};
	Ok(StorageProbe::Found(VerifiedFile {
		version: format!("pod:{pod_generation}:{layer_gen}:{}", file.sha256),
		sha256: file.sha256,
		size: file.size,
		source: "task_pod",
	}))
}

fn classify_manifest_error(error: &ExecutionPodError) -> StorageProbe {
	use ExecutionPodErrorCode as Code;
	let (code, message, call) = match error {
		ExecutionPodError::Transport(error) => return StorageProbe::Retryable(error.to_string()),
		ExecutionPodError::Remote {
			code,
			message,
			call,
		} => (code, message, call),
	};
	match code {
		Code::FileNotFound | Code::InvalidPath => StorageProbe::Missing,
		// This Pod no longer serves the Layer. Its successor or copy will.
		Code::StaleGeneration
		| Code::PodUnavailable
		| Code::PodUpdating
		| Code::PodInterrupted
		| Code::TerminationUnconfirmed => StorageProbe::Stale,
		Code::QueueFull | Code::Timeout | Code::Interrupted | Code::RunnerUnavailable => {
			StorageProbe::Retryable(format!("{code}: {message}"))
		}
		// These also answer 503, but do not pass by themselves.
		Code::ImageMissing
		| Code::ImageUnauthorized
		| Code::ImagePull
		| Code::CrashLoop
		| Code::Unschedulable
		| Code::NodeLost
		| Code::NodeCacheFull
		| Code::ChangeLogUnavailable
		| Code::StartupTimeout
		| Code::StartupFailed
		| Code::VolumeAttachFailed
		| Code::VolumeMountFailed
		| Code::AdmissionUnverified => StorageProbe::Unavailable,
		_ if call.as_ref().is_some_and(|call| call.status == 503) => {
			StorageProbe::Retryable(format!("{code}: {message}"))
		}
		_ => StorageProbe::Unavailable,
	}
}

pub(super) async fn load_journal_entries(
	access: &mut Access,
	run: &Run,
) -> Result<Option<Vec<JournalRecord>>> {
	// A retained projection cannot replace expired execution evidence.
	match RunContextJournal::require_events(
		&mut **access.tx,
		run.id,
		crate::database::lock_order::LockMode::Share,
	)
	.await
	{
		Err(Error::JournalExpired) => return Ok(None),
		other => {
			other?;
		}
	}
	let tenant = access.identity.tenant.clone();
	let err = reinhardt::core::exception::Error::from;
	let rows = RunContextEvent::objects()
		.filter(RunContextEvent::field_tenant().eq(tenant))
		.filter(RunContextEvent::field_run_id().eq(run.id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(err)?;

	let mut by_seq: BTreeMap<u64, JournalRecord> = BTreeMap::new();
	for row in rows {
		let Ok(seq) = u64::try_from(row.seq) else {
			return Ok(None);
		};
		if canonical_digest(&row.event.0) != row.digest {
			return Ok(None);
		}
		let Ok(event) = serde_json::from_value::<ContextEvent>(row.event.0) else {
			return Ok(None);
		};
		by_seq.insert(
			seq,
			JournalRecord {
				seq,
				event,
				created_at: Some(row.created_at),
			},
		);
	}
	for entry in &run.context.history {
		by_seq.entry(entry.seq).or_insert_with(|| JournalRecord {
			seq: entry.seq,
			event: entry.event.clone(),
			created_at: None,
		});
	}
	Ok(Some(by_seq.into_values().collect()))
}

async fn load_write_operations(access: &mut Access, run: &Run) -> Result<Vec<WriteOperationInfo>> {
	let tenant = access.identity.tenant.clone();
	let err = reinhardt::core::exception::Error::from;
	let rows = CoreOperations::objects()
		.filter(CoreOperations::field_tenant().eq(tenant))
		.filter(CoreOperations::field_run_id().eq(run.id))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(err)?;
	rows.into_iter()
		.filter(|op| {
			matches!(
				op.kind.as_str(),
				"shell" | "code_interpreter" | "document_create"
			)
		})
		.map(|op| {
			Ok(WriteOperationInfo {
				state: op.state.parse()?,
				updated_at: op.updated_at,
			})
		})
		.collect()
}

fn verify_participant_read_back(
	task_id: Uuid,
	snapshot: Option<&BindingSnapshot>,
	rel: &str,
	file: &VerifiedFile,
	entries: &[JournalRecord],
	ops: &[WriteOperationInfo],
) -> Option<ReadBackSummary> {
	let mut ranges: Vec<(u64, &[u8])> = Vec::new();
	let mut zero_byte_read = false;
	let mut read_count = 0usize;
	let mut last_read_seq = None;
	let mut last_read_at: Option<DateTime<Utc>> = None;

	for record in entries {
		let ContextEvent::Tool { call, result, .. } = &record.event else {
			continue;
		};
		let op = resolve_operation(snapshot, &call.name);
		// A rejected call changed nothing. A write still says so when the files it was read
		// from are gone or may differ (#2188). One that failed or whose outcome is unknown is
		// an error with no `data`, which `invalidates_read` reads as no change, so its status
		// decides first.
		let rejected = Recorded::read(result)
			.is_some_and(|recorded| recorded.status() == AgentStatus::Rejected);
		let files_differ = match op.as_str() {
			"apply_patch" | "attachment_copy" | "drive_copy" | "document_create" => {
				files_may_differ(result)
			}
			_ => false,
		};
		let result = payload(result);
		if files_differ
			|| (!rejected && invalidates_read(op.as_str(), &call.arguments, result, rel))
		{
			ranges.clear();
			zero_byte_read = false;
			read_count = 0;
			last_read_seq = None;
			last_read_at = None;
			continue;
		}
		if op != "file_read" {
			continue;
		}
		let Some(chunk) = extract_read_chunk(task_id, &call.arguments, result, rel, file) else {
			continue;
		};
		if file.size == 0 {
			if chunk.zero_length {
				zero_byte_read = true;
				read_count += 1;
				last_read_seq = Some(record.seq);
				last_read_at = record.created_at;
			}
		} else if let Some(span) = chunk.span {
			ranges.push((span.0, result.get("content")?.as_str()?.as_bytes()));
			read_count += 1;
			last_read_seq = Some(record.seq);
			last_read_at = record.created_at;
		}
	}

	let seq = last_read_seq?;
	if has_concurrent_or_later_write(ops, last_read_at) {
		return None;
	}
	if file.size == 0 {
		if !zero_byte_read || format!("{:x}", Sha256::digest([])) != file.sha256 {
			return None;
		}
	} else if !read_matches(&mut ranges, file) {
		return None;
	}
	Some(ReadBackSummary {
		read_count,
		last_read_seq: seq,
	})
}

fn has_concurrent_or_later_write(
	ops: &[WriteOperationInfo],
	last_read_at: Option<DateTime<Utc>>,
) -> bool {
	ops.iter().any(|op| {
		if matches!(
			op.state,
			OperationState::Submitted
				| OperationState::Running
				| OperationState::Cancelling
				| OperationState::Uncertain
		) {
			return true;
		}
		if op.state == OperationState::Prepared {
			return false;
		}
		last_read_at.is_some_and(|read_at| op.updated_at > read_at)
	})
}

fn resolve_operation(snapshot: Option<&BindingSnapshot>, call_name: &str) -> String {
	if let Some(snapshot) = snapshot {
		let matched = snapshot
			.bindings
			.iter()
			.find(|binding| binding.alias.as_deref() == Some(call_name))
			.or_else(|| {
				snapshot.bindings.iter().find(|binding| {
					binding.alias.is_none()
						&& (binding.definition.id == call_name
							|| binding.identity.id.strip_prefix("aidash.") == Some(call_name))
				})
			});
		if let Some(binding) = matched {
			if let Some(op) = binding
				.definition
				.config
				.get("operation")
				.and_then(Value::as_str)
			{
				return op.to_owned();
			}
			let stripped = binding
				.identity
				.id
				.strip_prefix("aidash.")
				.unwrap_or(&binding.identity.id);
			return stripped.to_owned();
		}
	}
	call_name
		.strip_prefix("aidash.")
		.unwrap_or(call_name)
		.to_owned()
}

fn invalidates_read(op: &str, arguments: &Value, result: &Value, rel: &str) -> bool {
	if ContextEvent::is_elided_result(result) || ContextEvent::is_withheld_result(result) {
		return false;
	}
	match op {
		"apply_patch" => {
			// `files_may_differ` has already judged a patch that did not succeed.
			if !result["error"].is_null() {
				return false;
			}
			let Some(changed) = result.get("changed").and_then(Value::as_array) else {
				return true;
			};
			changed.iter().any(|entry| {
				entry
					.as_str()
					.and_then(normalize_work_path)
					.is_none_or(|p| p == rel)
			})
		}
		"drive_copy" | "attachment_copy" => {
			if !result["error"].is_null() {
				return false;
			}
			if matches!(
				result.get("status").and_then(Value::as_str),
				Some("refused" | "failed")
			) {
				return false;
			}
			result
				.get("path")
				.or_else(|| arguments.get("path"))
				.and_then(Value::as_str)
				.and_then(normalize_work_path)
				.is_none_or(|p| p == rel)
		}
		"document_create" => {
			if !result["error"].is_null() {
				return false;
			}
			arguments
				.get("output")
				.and_then(Value::as_str)
				.and_then(normalize_work_path)
				.is_none_or(|p| p == rel)
		}
		"shell" | "shell_poll" | "code_interpreter" | "code_interpreter_poll" => {
			// A command's own result can report that it was refused before it ran.
			let pre_dispatch_refusal = result
				.get("error")
				.and_then(|e| e.get("code"))
				.and_then(Value::as_str)
				.is_some_and(|code| {
					matches!(code, "INVALID_INPUT" | "FORBIDDEN" | "POLICY_REFUSED")
				});
			!pre_dispatch_refusal
		}
		_ => false,
	}
}

struct ReadChunk {
	span: Option<(u64, u64)>,
	zero_length: bool,
}

fn extract_read_chunk(
	task_id: Uuid,
	arguments: &Value,
	result: &Value,
	rel: &str,
	file: &VerifiedFile,
) -> Option<ReadChunk> {
	if !result["error"].is_null()
		|| ContextEvent::is_elided_result(result)
		|| ContextEvent::is_withheld_result(result)
		|| result["contract"] == "aidash.context.offloaded-result/1"
		|| result.get("metadata").is_some_and(|m| !m.is_null())
	{
		return None;
	}
	if !is_non_scratch_target(arguments, task_id) {
		return None;
	}
	if !matches!(
		arguments.get("representation").and_then(Value::as_str),
		None | Some("text")
	) {
		return None;
	}
	let read_tag = result.get("read")?;
	if read_tag.get("source").and_then(Value::as_str) != Some("own_task_layer") {
		return None;
	}
	let expected_task = task_id.to_string();
	if let Some(read_task) = read_tag.get("task").and_then(Value::as_str)
		&& read_task != expected_task
	{
		return None;
	}
	let read_path = result
		.get("path")
		.and_then(Value::as_str)
		.or_else(|| arguments.get("path").and_then(Value::as_str))
		.and_then(normalize_work_path)?;
	if read_path != rel {
		return None;
	}
	if result.get("size").and_then(Value::as_u64) != Some(file.size) {
		return None;
	}
	if let Some(digest) = arguments.get("expected_digest").and_then(Value::as_str)
		&& !digest.eq_ignore_ascii_case(&file.sha256)
	{
		return None;
	}
	if let Some(digest) = result.get("digest").and_then(Value::as_str)
		&& !digest.eq_ignore_ascii_case(&file.sha256)
	{
		return None;
	}
	let content = result.get("content").and_then(Value::as_str)?;
	let offset = effective_offset(arguments, result);
	if file.size == 0 {
		let ok = offset == 0
			&& content.is_empty()
			&& result.get("truncated").and_then(Value::as_bool) != Some(true);
		return Some(ReadChunk {
			span: None,
			zero_length: ok,
		});
	}
	let byte_len = content.len() as u64;
	if byte_len == 0 || offset >= file.size {
		return None;
	}
	let end = offset.saturating_add(byte_len).min(file.size);
	Some(ReadChunk {
		span: Some((offset, end)),
		zero_length: false,
	})
}

fn is_non_scratch_target(arguments: &Value, task_id: Uuid) -> bool {
	for forbidden_key in ["drive", "file_id", "attachment_id", "area_id", "thread_id"] {
		if arguments.get(forbidden_key).is_some_and(|v| !v.is_null()) {
			return false;
		}
	}
	if !matches!(
		arguments.get("scope").and_then(Value::as_str),
		None | Some("scratch")
	) {
		return false;
	}
	if let Some(task) = arguments.get("task").and_then(Value::as_str)
		&& task != task_id.to_string()
	{
		return false;
	}
	true
}

fn effective_offset(arguments: &Value, result: &Value) -> u64 {
	if result
		.get("input_correction")
		.and_then(|c| c.get("field"))
		.and_then(Value::as_str)
		== Some("offset")
		&& let Some(used) = result
			.get("input_correction")
			.and_then(|c| c.get("used"))
			.and_then(Value::as_u64)
	{
		return used;
	}
	arguments.get("offset").and_then(Value::as_u64).unwrap_or(0)
}

/// Stream the union of confirmed ranges in file order. Equal size alone does
/// not establish that a participant saw the bytes submitted for this item.
fn read_matches(ranges: &mut [(u64, &[u8])], file: &VerifiedFile) -> bool {
	ranges.sort_by_key(|(start, _)| *start);
	let mut digest = Sha256::new();
	let mut position = 0u64;
	for &(start, bytes) in ranges.iter() {
		let end = start.saturating_add(bytes.len() as u64);
		if start > position || end > file.size {
			return false;
		}
		if end > position {
			digest.update(&bytes[(position - start) as usize..]);
			position = end;
		}
	}
	position == file.size && format!("{:x}", digest.finalize()) == file.sha256
}

fn verified_metadata(
	rel: &str,
	file: &VerifiedFile,
	task_id: Uuid,
	run_id: Uuid,
	read_back: Option<&ReadBackSummary>,
) -> Value {
	let mut metadata = json!({
		"path": rel,
		"size": file.size,
		"digest": file.sha256,
		"version": file.version,
		"source": file.source,
		"task_id": task_id,
		"run_id": run_id,
		"verified_by": if read_back.is_some() { "participant" } else { "host" },
	});
	if let Some(summary) = read_back {
		metadata["read_back"] = json!({
			"run_id": run_id,
			"read_count": summary.read_count,
			"bytes_covered": file.size,
			"last_read_seq": summary.last_read_seq,
		});
	}
	metadata
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::AgentResult;
	use aidash_domain::capabilities::faults::{PodEnd, PodFault};
	use aidash_domain::provider::ToolCall;

	fn sample_file(size: u64) -> VerifiedFile {
		VerifiedFile {
			version: format!("v1:{size}"),
			sha256: format!(
				"{:x}",
				Sha256::digest(match size {
					0 => "",
					4 => "abcd",
					5 => "hello",
					10 => "0123456789",
					11 => "hello world",
					_ => "sample",
				})
			),
			size,
			source: "task_pod",
		}
	}

	#[test]
	fn participants_that_share_a_saved_tree_each_get_their_files() {
		let shared = (Uuid::new_v4(), [None; 5]);
		let other = (shared.0, [Some(Uuid::new_v4()), None, None, None, None]);
		let paths = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
		let trees = by_tree([
			(shared, "shared", paths(&["a.txt"])),
			(other, "patched", paths(&["a.txt"])),
			(shared, "shared again", paths(&["a.txt", "b.txt"])),
		]);
		assert_eq!(trees.len(), 2, "each tree is read once");
		assert_eq!(trees[&shared], ("shared", paths(&["a.txt", "b.txt"])));
		assert_eq!(trees[&other], ("patched", paths(&["a.txt"])));
	}

	#[test]
	fn judgment_rechecks_the_placement_before_using_prefetched_file_evidence() {
		use aidash_application::scratch::space_base::TaskPlacement;
		use aidash_domain::scratch::execution_pod::ExecutionFence;
		use std::num::NonZeroU64;
		let original = TaskPlacement {
			fence: ExecutionFence {
				pod_id: Uuid::new_v4(),
				task_id: Uuid::new_v4(),
				pod_generation: NonZeroU64::MIN,
				task_generation: NonZeroU64::MIN,
			},
			scratch_space_id: Uuid::new_v4(),
			layer_id: Uuid::new_v4(),
			capacity: Default::default(),
			reservation: None,
			base_manifest: "a".repeat(64),
			patch: None,
			inherited: None,
			manifest_bytes: 0,
		};
		let mut files = FetchedFiles::default();
		let path = "shared/answer.txt";
		let file = StorageProbe::Found(sample_file(5));
		files
			.pods
			.insert(ManifestKey::new(&original, path), file.clone());
		assert_eq!(files.pod(&original, path), file);
		assert_eq!(
			files.pod(&original, "shared/other.txt"),
			StorageProbe::Stale
		);
		for change in [
			(|p: &mut TaskPlacement| p.scratch_space_id = Uuid::new_v4()) as fn(&mut TaskPlacement),
			|p| p.layer_id = Uuid::new_v4(),
			|p| p.fence.pod_id = Uuid::new_v4(),
			|p| p.fence.task_id = Uuid::new_v4(),
			|p| p.fence.pod_generation = NonZeroU64::new(2).unwrap(),
			|p| p.fence.task_generation = NonZeroU64::new(2).unwrap(),
		] {
			let mut current = original.clone();
			change(&mut current);
			assert_eq!(files.pod(&current, path), StorageProbe::Stale);
		}
	}

	#[test]
	fn judgment_uses_only_the_saved_tree_it_prefetched() {
		let digest = Digest::from_bytes(Sha256::digest(b"kept").into());
		let tree = (
			Uuid::new_v4(),
			[Some(Uuid::new_v4()), None, None, None, None],
		);
		let gone = (Uuid::new_v4(), [None; 5]);
		let mut files = FetchedFiles::default();
		files.saved.insert(
			tree,
			Some(BTreeMap::from([
				("kept.txt".to_owned(), Some(digest)),
				("absent.txt".to_owned(), None),
			])),
		);
		files.saved.insert(gone, None);

		assert_eq!(files.saved(&tree, "kept.txt"), SavedFile::Found(digest));
		assert_eq!(files.saved(&tree, "absent.txt"), SavedFile::Missing);
		assert_eq!(files.saved(&tree, "unread.txt"), SavedFile::Stale);
		assert_eq!(files.saved(&gone, "kept.txt"), SavedFile::Unavailable);
		assert_eq!(
			files.saved(&(tree.0, [None; 5]), "kept.txt"),
			SavedFile::Stale
		);
	}

	fn tool_record(seq: u64, name: &str, arguments: Value, result: Value) -> JournalRecord {
		JournalRecord {
			seq,
			event: ContextEvent::Tool {
				call: ToolCall {
					id: format!("call-{seq}"),
					name: name.into(),
					arguments,
				},
				result,
				media: None,
			},
			created_at: None,
		}
	}

	fn tool_record_at(
		seq: u64,
		name: &str,
		arguments: Value,
		result: Value,
		at: DateTime<Utc>,
	) -> JournalRecord {
		let mut record = tool_record(seq, name, arguments, result);
		record.created_at = Some(at);
		record
	}

	fn assistant_record(seq: u64, text: &str) -> JournalRecord {
		JournalRecord {
			seq,
			event: ContextEvent::Assistant {
				provider_activity: Vec::new(),
				epoch: 1,
				text: text.into(),
				calls: Vec::new(),
				reasoning: None,
			},
			created_at: None,
		}
	}

	#[test]
	fn normalize_work_path_accepts_work_files_and_rejects_directories_and_foreign_roots() {
		assert_eq!(
			normalize_work_path("queues/ocr/p1/out.txt").as_deref(),
			Some("queues/ocr/p1/out.txt")
		);
		assert_eq!(
			normalize_work_path("/work/queues/ocr/p1/out.txt").as_deref(),
			Some("queues/ocr/p1/out.txt")
		);
		assert_eq!(
			normalize_work_path("work/queues/ocr/p1/out.txt").as_deref(),
			Some("queues/ocr/p1/out.txt")
		);
		assert_eq!(normalize_work_path(""), None);
		assert_eq!(normalize_work_path("/work"), None);
		assert_eq!(normalize_work_path("/work/"), None);
		assert_eq!(normalize_work_path("queues/ocr/"), None);
		assert_eq!(normalize_work_path("/etc/passwd"), None);
		assert_eq!(normalize_work_path("../secret.txt"), None);
		assert_eq!(normalize_work_path("queues/../secret.txt"), None);
	}

	#[test]
	fn single_full_read_back_succeeds_for_own_task_layer() {
		let task_id = Uuid::new_v4();
		let file = sample_file(11);
		let entries = vec![tool_record(
			1,
			"file_read",
			json!({"path": "queues/q1/out.txt"}),
			json!({
				"path": "queues/q1/out.txt",
				"content": "hello world",
				"encoding": "utf-8",
				"size": 11,
				"truncated": false,
				"read": {"source": "own_task_layer", "task": task_id},
			}),
		)];
		let summary =
			verify_participant_read_back(task_id, None, "queues/q1/out.txt", &file, &entries, &[])
				.expect("full read-back should succeed");
		assert_eq!(summary.read_count, 1);
		assert_eq!(summary.last_read_seq, 1);
	}

	#[test]
	fn multi_range_reads_combine_when_covering_all_bytes() {
		let task_id = Uuid::new_v4();
		let file = sample_file(10);
		let entries = vec![
			tool_record(
				1,
				"file_read",
				json!({"path": "out.txt", "offset": 0, "max_bytes": 6}),
				json!({
					"path": "out.txt",
					"content": "012345",
					"size": 10,
					"truncated": true,
					"next_offset": 6,
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
			tool_record(
				2,
				"file_read",
				json!({"path": "out.txt", "offset": 5, "max_bytes": 5}),
				json!({
					"path": "out.txt",
					"content": "56789",
					"size": 10,
					"truncated": false,
					"input_correction": {"field": "offset", "used": 5},
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
		];
		let summary = verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &[])
			.expect("overlapping ranges covering [0..10] should pass");
		assert_eq!(summary.read_count, 2);
		assert_eq!(summary.last_read_seq, 2);
	}

	#[test]
	fn gapped_multi_range_read_remains_unread() {
		let task_id = Uuid::new_v4();
		let file = sample_file(10);
		let entries = vec![
			tool_record(
				1,
				"file_read",
				json!({"path": "out.txt", "offset": 0}),
				json!({
					"path": "out.txt",
					"content": "0123",
					"size": 10,
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
			tool_record(
				2,
				"file_read",
				json!({"path": "out.txt", "offset": 5}),
				json!({
					"path": "out.txt",
					"content": "56789",
					"size": 10,
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
		];
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &[]).is_none()
		);
	}

	#[test]
	fn zero_length_file_requires_explicit_empty_read() {
		let task_id = Uuid::new_v4();
		let file = sample_file(0);
		assert!(
			verify_participant_read_back(task_id, None, "empty.txt", &file, &[], &[]).is_none()
		);

		let entries = vec![tool_record(
			3,
			"file_read",
			json!({"path": "empty.txt"}),
			json!({
				"path": "empty.txt",
				"content": "",
				"size": 0,
				"truncated": false,
				"read": {"source": "own_task_layer", "task": task_id},
			}),
		)];
		let summary =
			verify_participant_read_back(task_id, None, "empty.txt", &file, &entries, &[])
				.expect("explicit zero-length read should pass");
		assert_eq!(summary.read_count, 1);
	}

	#[test]
	fn prose_claim_metadata_read_and_non_own_task_layer_reads_do_not_count() {
		let task_id = Uuid::new_v4();
		let other_task_id = Uuid::new_v4();
		let file = sample_file(5);
		let entries = vec![
			assistant_record(1, "I verified and read out.txt in full: hello"),
			tool_record(
				2,
				"file_read",
				json!({"path": "out.txt", "representation": "metadata"}),
				json!({
					"path": "out.txt",
					"metadata": {"scratch_path": "out.txt", "size": 5},
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
			tool_record(
				3,
				"file_read",
				json!({"path": "out.txt"}),
				json!({
					"path": "out.txt",
					"content": "hello",
					"size": 5,
					"read": {"source": "space_base"},
				}),
			),
			tool_record(
				4,
				"file_read",
				json!({"path": "out.txt", "task": other_task_id}),
				json!({
					"path": "out.txt",
					"content": "hello",
					"size": 5,
					"read": {"source": "task_layer", "task": other_task_id},
				}),
			),
			tool_record(
				5,
				"file_read",
				json!({"path": "out.txt"}),
				json!({
					"path": "out.txt",
					"content": "hell!",
					"size": 5,
					"digest": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
		];
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &[]).is_none()
		);
	}

	#[test]
	fn write_after_read_invalidates_until_reread_while_unrelated_patch_preserves_coverage() {
		let task_id = Uuid::new_v4();
		let file = sample_file(5);
		let entries = vec![
			tool_record(
				1,
				"file_read",
				json!({"path": "out.txt"}),
				json!({
					"path": "out.txt",
					"content": "hello",
					"size": 5,
					"read": {"source": "own_task_layer", "task": task_id},
				}),
			),
			tool_record(
				2,
				"apply_patch",
				json!({"patch": "..."}),
				json!({"changed": ["other.txt"]}),
			),
		];
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &[]).is_some(),
			"unrelated patch should not invalidate read-back"
		);

		let mut invalidated = entries.clone();
		invalidated.push(tool_record(
			3,
			"apply_patch",
			json!({"patch": "..."}),
			json!({"changed": ["out.txt"]}),
		));
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &invalidated, &[])
				.is_none(),
			"patch touching out.txt must invalidate prior read"
		);

		// A patch the server cannot account for may have changed any file, or
		// the whole volume was replaced (#2188).
		for failure in [
			json!(AgentResult::uncertain(&PodEnd::PatchReceiptMissing)),
			json!(AgentResult::rejected(&PodFault::VolumeChangedBeforePatch)),
		] {
			let mut unknown = entries.clone();
			unknown.push(tool_record(
				3,
				"apply_patch",
				json!({"patch": "..."}),
				failure.clone(),
			));
			assert!(
				verify_participant_read_back(task_id, None, "out.txt", &file, &unknown, &[])
					.is_none(),
				"{failure} must invalidate prior read"
			);
		}

		// A write the Runner stopped midway may have taken the file's name.
		for (op, arguments) in [
			("attachment_copy", json!({"path": "out.txt"})),
			("drive_copy", json!({"path": "out.txt"})),
			("document_create", json!({"output": "out.txt"})),
		] {
			let mut unsettled = entries.clone();
			unsettled.push(tool_record(
				3,
				op,
				arguments,
				json!(AgentResult::uncertain(&PodEnd::WriteHelperFailed {
					words: "exec dropped".into()
				})),
			));
			assert!(
				verify_participant_read_back(task_id, None, "out.txt", &file, &unsettled, &[])
					.is_none(),
				"an unsettled {op} must invalidate prior read"
			);
		}

		let mut shell_invalidated = entries;
		shell_invalidated.push(tool_record(
			3,
			"shell",
			json!({"command": "echo world > out.txt"}),
			json!({"status": "completed", "exit_code": 0}),
		));
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &shell_invalidated, &[])
				.is_none(),
			"shell execution after read must invalidate prior read"
		);
		shell_invalidated.push(tool_record(
			4,
			"file_read",
			json!({"path": "out.txt"}),
			json!({
				"path": "out.txt",
				"content": "world",
				"size": 5,
				"read": {"source": "own_task_layer", "task": task_id},
			}),
		));
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &shell_invalidated, &[])
				.is_none(),
			"same-length wrong bytes cannot establish read-back"
		);
		let file = VerifiedFile {
			sha256: format!("{:x}", Sha256::digest(b"world")),
			..file
		};
		assert_eq!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &shell_invalidated, &[])
				.map(|s| s.last_read_seq),
			Some(4)
		);
	}

	#[test]
	fn later_or_running_write_operation_invalidates_read_back() {
		let task_id = Uuid::new_v4();
		let file = sample_file(5);
		let read_time = Utc::now();
		let entries = vec![tool_record_at(
			1,
			"file_read",
			json!({"path": "out.txt"}),
			json!({
				"path": "out.txt",
				"content": "hello",
				"size": 5,
				"read": {"source": "own_task_layer", "task": task_id},
			}),
			read_time,
		)];
		let later_op = vec![WriteOperationInfo {
			state: OperationState::Completed,
			updated_at: read_time + chrono::Duration::seconds(1),
		}];
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &later_op)
				.is_none()
		);
		let active_op = vec![WriteOperationInfo {
			state: OperationState::Running,
			updated_at: read_time - chrono::Duration::seconds(5),
		}];
		assert!(
			verify_participant_read_back(task_id, None, "out.txt", &file, &entries, &active_op)
				.is_none()
		);
	}

	#[test]
	fn aliased_tools_resolve_through_binding_snapshot() {
		let task_id = Uuid::new_v4();
		let file = sample_file(4);
		let snapshot: BindingSnapshot = serde_json::from_value(json!({
			"schema_version": 1,
			"agent": {"registry_deployment": "aidash://local", "id": "worker", "version": "1.0.0"},
			"remote": false,
			"bindings": [{
				"identity": {"registry_deployment": "aidash://local", "id": "aidash.file_read", "version": "1.0.0"},
				"definition": {
					"id": "aidash.file_read",
					"version": "1.0.0",
					"kind": "tool",
					"name": {"en": "Read"},
					"description": {"en": "Read"},
					"config": {"operation": "file_read"}
				},
				"digest": "d1",
				"origin": "default",
				"alias": "scratch_read_alias",
				"narrow": {},
				"installation": null,
				"provider_contract_digest": null,
				"provider_implementation": null,
				"excluded_reason": null
			}],
			"definitions": []
		}))
		.expect("valid binding snapshot");
		let entries = vec![tool_record(
			1,
			"scratch_read_alias",
			json!({"path": "out.txt"}),
			json!({
				"path": "out.txt",
				"content": "abcd",
				"size": 4,
				"read": {"source": "own_task_layer", "task": task_id},
			}),
		)];
		assert!(
			verify_participant_read_back(task_id, Some(&snapshot), "out.txt", &file, &entries, &[])
				.is_some()
		);
	}

	#[test]
	fn verified_metadata_never_contains_file_content() {
		let task_id = Uuid::new_v4();
		let run_id = Uuid::new_v4();
		let file = sample_file(12);
		let meta = verified_metadata(
			"queues/q1/out.txt",
			&file,
			task_id,
			run_id,
			Some(&ReadBackSummary {
				read_count: 1,
				last_read_seq: 4,
			}),
		);
		assert_eq!(meta["path"], "queues/q1/out.txt");
		assert_eq!(meta["size"], 12);
		assert_eq!(meta["digest"], file.sha256);
		assert_eq!(meta["version"], file.version);
		assert_eq!(meta["task_id"], task_id.to_string());
		assert_eq!(meta["run_id"], run_id.to_string());
		assert_eq!(meta["verified_by"], "participant");
		assert!(meta.get("content").is_none());
		assert!(meta.get("preview").is_none());
		assert!(meta.get("bytes").is_none());
	}

	#[test]
	fn classify_manifest_error_defers_pod_teardown_and_holds_permanent_errors() {
		use aidash_application::ports::capabilities::execution_pod::RunnerCall;

		let remote = |code: ExecutionPodErrorCode, status: u16, detail: Option<Value>| {
			ExecutionPodError::Remote {
				code,
				message: "test runner error".into(),
				call: Some(Box::new(RunnerCall {
					route: "/v3/tasks/t/files/manifest".into(),
					status,
					task_id: None,
					pod_id: None,
					pod_generation: None,
					task_generation: None,
					trace_id: None,
					detail,
				})),
			}
		};

		for code in [
			ExecutionPodErrorCode::FileNotFound,
			ExecutionPodErrorCode::InvalidPath,
		] {
			assert_eq!(
				classify_manifest_error(&remote(code, 404, None)),
				StorageProbe::Missing
			);
		}

		for (code, status, detail) in [
			(
				ExecutionPodErrorCode::StaleGeneration,
				409,
				Some(json!({"reason": "pod_ended"})),
			),
			(ExecutionPodErrorCode::PodUnavailable, 503, None),
			(ExecutionPodErrorCode::PodUpdating, 503, None),
			(ExecutionPodErrorCode::PodInterrupted, 409, None),
			(ExecutionPodErrorCode::TerminationUnconfirmed, 409, None),
		] {
			assert_eq!(
				classify_manifest_error(&remote(code.clone(), status, detail)),
				StorageProbe::Stale,
				"expected Stale for {code} ({status})"
			);
		}

		for (code, status) in [
			(ExecutionPodErrorCode::Timeout, 409),
			(ExecutionPodErrorCode::Interrupted, 409),
			(ExecutionPodErrorCode::QueueFull, 503),
			(ExecutionPodErrorCode::RunnerUnavailable, 503),
			(ExecutionPodErrorCode::Unknown("transient_503".into()), 503),
		] {
			assert!(
				matches!(
					classify_manifest_error(&remote(code.clone(), status, None)),
					StorageProbe::Retryable(_)
				),
				"expected Retryable for {code} ({status})"
			);
		}
		assert!(matches!(
			classify_manifest_error(&ExecutionPodError::Transport(
				aidash_application::Error::upstream(
					aidash_application::upstream::Service::Runner,
					"file_manifest",
					"connection reset",
				)
			)),
			StorageProbe::Retryable(_)
		));

		for (code, status) in [
			(ExecutionPodErrorCode::ImageMissing, 503),
			(ExecutionPodErrorCode::ImageUnauthorized, 503),
			(ExecutionPodErrorCode::ImagePull, 503),
			(ExecutionPodErrorCode::CrashLoop, 503),
			(ExecutionPodErrorCode::Unschedulable, 503),
			(ExecutionPodErrorCode::NodeLost, 503),
			(ExecutionPodErrorCode::NodeCacheFull, 503),
			(ExecutionPodErrorCode::ChangeLogUnavailable, 503),
			(ExecutionPodErrorCode::StartupTimeout, 503),
			(ExecutionPodErrorCode::VolumeAttachFailed, 503),
			(ExecutionPodErrorCode::VolumeMountFailed, 503),
			(ExecutionPodErrorCode::AdmissionUnverified, 503),
			(ExecutionPodErrorCode::StartupFailed, 503),
			(ExecutionPodErrorCode::InvalidRequest, 400),
			(ExecutionPodErrorCode::FileProtocolMismatch, 409),
			(ExecutionPodErrorCode::RunnerProtocolMismatch, 409),
			(ExecutionPodErrorCode::RunnerInternalError, 500),
			(ExecutionPodErrorCode::Unknown("permanent".into()), 409),
		] {
			assert_eq!(
				classify_manifest_error(&remote(code.clone(), status, None)),
				StorageProbe::Unavailable,
				"expected Unavailable for {code} ({status})"
			);
		}
	}
}
