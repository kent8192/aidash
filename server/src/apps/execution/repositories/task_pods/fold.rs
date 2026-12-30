//! Return eligible upper entries to the current Space Base at Task completion.
//!
//! The transaction that completes a Task reads only the database: either
//! nothing is left to fold, or it marks the Layer `fold_pending` and asks for
//! the copy and the Checkpoint Tree the Fold reads. [`complete_pending`]
//! folds a marked Layer: one transaction plans, the blobs are read, merged
//! and staged with no transaction open, and another records the result while
//! the inputs still hold (ADR 0255 §1b, §2c).
use super::{
	materialize::read::{self, ReadyTree, TreeStatus},
	publication::{Draft, NewVersion, Staged, contended, sha},
	snapshot::{self, VerifiedSpool},
	*,
};
use crate::apps::execution::repositories::{
	blob_fencing::staging::Purpose,
	settlement::terminal::{self, Ending},
};
use crate::apps::{
	execution::{
		models::{subnode_journal::batch, task_pods::LayerCheckpoint},
		repositories::work_queue_signals,
	},
	workspaces::{
		models::Message,
		repositories::{
			goals,
			lineage::outputs::{self, Output, Place, SpaceBaseAt},
		},
	},
};
use crate::authorization::execution::conductor::{self, work_queues};
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	native::Transaction,
	provider_io,
};
use aidash_domain::agent_result::{CompletionNotice, PodNotice, RetryBase};
pub(super) mod final_children;
pub(crate) mod gate;
pub(crate) mod verification;
use aidash_application::{
	ports::blob_store::BlobStore, scratch::space_base::LayerPatch, tenancy::TenancyScope,
};
use aidash_domain::scratch::fold::children::FinalChildren;
use aidash_domain::scratch::fold::{
	FoldIgnores, FoldResult, FoldScope, MAX_BYTES, exceeds_limit, file_directory_conflict,
	regenerable,
};
use aidash_domain::{
	Task,
	capabilities::Digest,
	deliverable::Completion,
	merge::{self, ContentLoader, Resolution},
	scratch::lifecycle::{Checkpoint, CheckpointState, MaterializationState, Slot},
	settlement::{AttemptEvidence, AttemptId},
};
use reinhardt::query::{
	ColumnRef, Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	sync::{LazyLock, Mutex, PoisonError},
};
use tokio::{
	io::AsyncReadExt as _,
	sync::{Notify, watch},
};

pub(super) type Files = BTreeMap<String, Digest>;

/// How often a Fold is computed again after its inputs changed.
const FOLDS: usize = 3;

pub(super) async fn load_base(
	store: &Store,
	tenant: &str,
	digest: &str,
	size: u64,
) -> Result<Files> {
	let blobs = store.capabilities.blob_store().await?;
	load_base_with(blobs.as_ref(), tenant, digest, size).await
}

pub(super) async fn load_base_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: &str,
	size: u64,
) -> Result<Files> {
	provider_io::require_no_transaction("Space Base manifest read");
	let manifest = aidash_application::scratch::space_base::read_manifest(
		blobs,
		tenant,
		digest
			.parse()
			.map_err(|_| Error::Invalid("invalid Space Base digest".into()))?,
		size,
	)
	.await?;
	Ok(manifest.files().map(|(p, d)| (p.to_owned(), d)).collect())
}

pub(super) async fn blob(
	store: &Store,
	tenant: &str,
	digest: Digest,
	limit: u64,
) -> Result<Vec<u8>> {
	let blobs = store.capabilities.blob_store().await?;
	blob_with(blobs.as_ref(), tenant, digest, limit).await
}

/// Content shorter than this is hashed on the calling task.
const INLINE_HASH: usize = 64 * 1024;

pub(super) async fn blob_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
	limit: u64,
) -> Result<Vec<u8>> {
	provider_io::require_no_transaction("Task Layer blob read");
	let mut bytes = Vec::new();
	blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound("missing Fold content".into()))?
		.take(limit + 1)
		.read_to_end(&mut bytes)
		.await?;
	if bytes.len() as u64 > limit {
		return Err(Error::Invalid("Fold input exceeds its size limit".into()));
	}
	// A Fold input may be gigabytes; hashing one inline would stop every other
	// task of this worker thread.
	let (found, bytes) = if bytes.len() < INLINE_HASH {
		(sha(&bytes), bytes)
	} else {
		tokio::task::spawn_blocking(move || (sha(&bytes), bytes))
			.await
			.map_err(|error| Error::Internal(format!("hashing Fold content stopped: {error}")))?
	};
	if found != digest {
		return Err(Error::Conflict("Task Layer content digest mismatch".into()));
	}
	Ok(bytes)
}

pub(super) struct Loaded(pub(super) BTreeMap<String, Vec<u8>>);
impl ContentLoader for Loaded {
	type Error = Error;
	fn load(&self, digest: &str) -> Result<&[u8]> {
		self.0
			.get(digest)
			.map(Vec::as_slice)
			.ok_or_else(|| Error::NotFound("missing Fold merge input".into()))
	}
}

fn work_path(path: &str) -> Option<&str> {
	if path == "work" {
		Some("")
	} else {
		path.strip_prefix("work/")
	}
}

/// A member of an upper, as its archive or its Upper manifest describes it.
trait Member {
	/// Whether the lower shows through below this member.
	fn merges(&self) -> bool;
}

impl Member for snapshot::Entry {
	fn merges(&self) -> bool {
		matches!(self, Self::Directory)
	}
}

/// A member under `work/` as an Upper manifest records it.
#[derive(Clone, Copy, Debug)]
enum Entry {
	File { digest: Digest, size: u64 },
	Deleted,
	Opaque,
	Directory,
	Unsupported,
}

impl Member for Entry {
	fn merges(&self) -> bool {
		matches!(self, Self::Directory)
	}
}

/// The members a Task physically wrote under `work/`.
#[derive(Default)]
struct Upper {
	entries: BTreeMap<String, Entry>,
	ctimes: BTreeMap<String, i64>,
}

impl Upper {
	fn of(manifest: &BTreeMap<String, serde_json::Value>) -> Result<Self> {
		let mut upper = Self::default();
		for (path, item) in manifest {
			let Some(path) = work_path(path) else {
				continue;
			};
			let invalid = || Error::Invalid(format!("invalid Upper manifest entry work/{path}"));
			let entry = match item["kind"].as_str() {
				Some("file") => Entry::File {
					digest: item["digest"]
						.as_str()
						.and_then(|digest| digest.parse().ok())
						.ok_or_else(invalid)?,
					size: item["size"].as_u64().ok_or_else(invalid)?,
				},
				Some("directory") => Entry::Directory,
				Some("opaque") => Entry::Opaque,
				Some("deleted") => Entry::Deleted,
				Some("symlink" | "fifo" | UNSUPPORTED_KIND) => Entry::Unsupported,
				_ => return Err(invalid()),
			};
			if let Some(ctime) = item["ctime_ns"].as_i64() {
				upper.ctimes.insert(path.to_owned(), ctime);
			}
			upper.entries.insert(path.to_owned(), entry);
		}
		Ok(upper)
	}

	/// Write `changes` over it, as the Pod that installs the patch does: it
	/// deletes files, leaves another member in the place of one and finds none
	/// below a link.
	fn install(
		&mut self,
		changes: &BTreeMap<String, Option<Digest>>,
		sizes: &HashMap<Digest, u64>,
	) {
		for (path, digest) in changes {
			let entry = match digest {
				Some(digest) => Entry::File {
					digest: *digest,
					size: sizes[digest],
				},
				None => {
					let linked = parents(path)
						.any(|above| matches!(self.entries.get(above), Some(Entry::Unsupported)));
					match self.entries.get(path) {
						None | Some(Entry::File { .. } | Entry::Deleted) if !linked => {
							Entry::Deleted
						}
						_ => continue,
					}
				}
			};
			self.entries.insert(path.clone(), entry);
			self.ctimes.remove(path);
		}
	}
}

/// What `layout` shows in place of the base file `work/<path>`: another member
/// there, or a link above it. Only a Layer that resumed its own copy inherits
/// such a member; the base of a child already shows what its layout does.
fn replacement<'a>(
	layout: &'a BTreeMap<String, serde_json::Value>,
	path: &str,
) -> Option<(&'a str, Entry)> {
	let member = format!("work/{path}");
	let at = |member: &str| {
		let (member, item) = layout.get_key_value(member)?;
		let entry = match item["kind"].as_str()? {
			"directory" | "opaque" => Entry::Directory,
			"symlink" | "fifo" => Entry::Unsupported,
			_ => return None,
		};
		Some((work_path(member)?, entry))
	};
	parents(&member)
		.filter_map(at)
		.find(|(_, entry)| matches!(entry, Entry::Unsupported))
		.or_else(|| at(&member))
}

/// Whether the file `work/<path>` of a Layer's base lies hidden under another
/// member of its inherited `layout`.
pub(super) fn replaced(layout: &BTreeMap<String, serde_json::Value>, path: &str) -> bool {
	replacement(layout, path).is_some()
}

/// The folders above `path`, from the outermost.
fn parents(path: &str) -> impl Iterator<Item = &str> {
	path.match_indices('/').map(|(end, _)| &path[..end])
}

fn hidden<E: Member>(entries: &BTreeMap<String, E>, path: &str) -> bool {
	std::iter::once("")
		.chain(parents(path))
		.any(|above| entries.get(above).is_some_and(|entry| !entry.merges()))
}

async fn ignore_rules(
	draft: &Draft,
	children: &FinalChildren,
	ancestor: &Files,
	entries: &BTreeMap<String, Entry>,
	thread: &str,
) -> Result<FoldIgnores> {
	let mut rules = FoldIgnores::default();
	let names: BTreeSet<_> = ancestor
		.keys()
		.chain(entries.keys())
		.chain(children.edits.keys())
		.filter(|p| p.starts_with(thread) && p.ends_with("/.gitignore") && !regenerable(p))
		.collect();
	for path in names {
		let digest = if let Some(edit) = children.edits.get(path) {
			let Some(digest) = edit else { continue };
			*digest
		} else {
			match entries.get(path) {
				Some(Entry::File { digest, size }) if *size <= 1 << 20 => *digest,
				Some(Entry::File { .. }) => {
					return Err(Error::Invalid("Task .gitignore exceeds 1 MiB".into()));
				}
				None if !hidden(entries, path) => ancestor[path],
				_ => continue,
			}
		};
		let bytes = draft.read(digest, 1 << 20).await?;
		let (dir, _) = path.rsplit_once('/').unwrap();
		rules
			.add(dir, &bytes)
			.map_err(|e| Error::Invalid(e.to_string()))?;
	}
	Ok(rules)
}

fn changes(
	scope: &FoldScope,
	ancestor: &Files,
	entries: &BTreeMap<String, Entry>,
	rules: &FoldIgnores,
) -> BTreeMap<String, Entry> {
	let mut changes = BTreeMap::new();
	for path in ancestor.keys().filter(|p| {
		scope.includes(p)
			&& hidden(entries, p)
			&& !p
				.match_indices('/')
				.any(|(i, _)| matches!(entries.get(&p[..i]), Some(Entry::Unsupported)))
	}) {
		changes.insert(path.clone(), Entry::Deleted);
	}
	for (p, e) in entries.iter().filter(|(p, _)| scope.includes(p)) {
		match e {
			Entry::Directory | Entry::Opaque if !ancestor.contains_key(p) => {
				changes.remove(p);
			}
			Entry::Directory | Entry::Opaque => {
				changes.insert(p.clone(), Entry::Deleted);
			}
			_ => {
				changes.insert(p.clone(), *e);
			}
		}
	}
	// An Item Output Folder Folds whole (#1846): no ignore rule drops its files.
	changes.retain(|p, _| scope.item_output(p) || !rules.ignored(p));
	changes
}

/// What a Fold reads, as one transaction saw it.
struct Inputs {
	/// Reviewed or verified candidates must never silently overwrite a concurrent edit.
	strict_merge: bool,
	task: Task,
	layer: Uuid,
	source: Source,
	/// The Layer's own base.
	lower: SpaceBaseVersion,
	/// The current Space Base.
	prior: SpaceBaseVersion,
	/// The Space Base a root Task's starting snapshot was built over, when
	/// that is not the Layer's base.
	space_ancestor: Option<SpaceBaseVersion>,
	/// That Space Base with the Folds it rests on.
	rests_on: Option<SpaceBaseAt>,
	/// The paths that Folds published since; none for a child, which publishes
	/// nothing to the Space.
	published_since: BTreeSet<String>,
	inherited: Option<SpaceBaseVersion>,
	children: Vec<stint::ChildInput>,
	agents: BTreeSet<String>,
	/// Why what the Layer wrote is gone, when no copy of it was saved.
	forfeited: Option<Forfeit>,
}

/// What the Layer itself wrote.
enum Source {
	/// The upper of its saved copy.
	Saved {
		tree: Box<ReadyTree>,
		uninstalled: Option<LayerPatch>,
		/// The saved patch a read of the released Layer lays over its base.
		patch: Option<SpaceBaseVersion>,
	},
	/// The Layer has no volume and no copy: the patch it would restore.
	Patch(SpaceBaseVersion),
	/// Nothing: only completed children's results are folded.
	Nothing,
}

impl Source {
	fn same(&self, other: &Self) -> bool {
		match (self, other) {
			(
				Self::Saved {
					tree,
					uninstalled,
					patch,
				},
				Self::Saved {
					tree: other,
					uninstalled: other_uninstalled,
					patch: other_patch,
				},
			) => {
				tree.checkpoint == other.checkpoint
					&& tree.upper_manifest.id == other.upper_manifest.id
					&& uninstalled == other_uninstalled
					&& patch.as_ref().map(|v| v.id) == other_patch.as_ref().map(|v| v.id)
			}
			(Self::Patch(patch), Self::Patch(other)) => patch.id == other.id,
			(Self::Nothing, Self::Nothing) => true,
			_ => false,
		}
	}
}

impl Inputs {
	fn same(&self, other: &Self) -> bool {
		let id = |version: &Option<SpaceBaseVersion>| version.as_ref().map(|v| v.id);
		self.task.id == other.task.id
			&& self.layer == other.layer
			&& self.source.same(&other.source)
			&& self.lower.id == other.lower.id
			&& self.prior.id == other.prior.id
			&& id(&self.space_ancestor) == id(&other.space_ancestor)
			// The same version returns after other Folds, but not the same files.
			&& self.rests_on == other.rests_on
			&& self.published_since == other.published_since
			&& id(&self.inherited) == id(&other.inherited)
			&& stint::same_children(&self.children, &other.children)
			&& self.agents == other.agents
			&& self.forfeited == other.forfeited
	}
}

/// A computed Fold, valid for the inputs it was computed from.
struct Folded {
	inputs: Inputs,
	/// Added to the report of the Completion Message.
	report: Vec<CompletionNotice>,
	/// Whether the Task's own changes and its children's results were taken.
	result: FoldResult,
	published: Option<Published>,
	/// What was not published: conflicting versions and ineligible edits.
	retained: Option<(NewVersion, i64)>,
	children: Vec<stint::ChildFold>,
	staged: Option<Staged>,
}

impl Folded {
	fn outcome_delta(&self) -> aidash_domain::threads::kanban::CardFileDeltaSummary {
		self.published
			.as_ref()
			.map(|p| p.delta.clone())
			.unwrap_or_default()
	}
}

/// The files after a Fold: the next Space Base, or a child's result.
struct Published {
	delta: aidash_domain::threads::kanban::CardFileDeltaSummary,
	version: NewVersion,
	/// The physical bytes each accepted path was read from.
	receipt: serde_json::Value,
	/// Each accepted path that still has a file, as an output of the Task.
	outputs: Vec<Output>,
}

/// What merging the eligible changes came to.
enum Merged {
	Files {
		published: Box<Published>,
		/// The paths that were taken.
		accepted: BTreeSet<String>,
		/// The paths that were not, each with its reason.
		conflicts: Vec<String>,
	},
	/// The changes could not be evaluated or are too many: none was taken.
	Refused(String),
}

/// Merge the eligible changes over the current files and add what results to
/// `draft`. What was left out is also said in `report`.
async fn publish(
	outside: &mut aidash_application::OutsideTx,
	draft: &mut Draft,
	inputs: &Inputs,
	upper: &Upper,
	ancestor: &Files,
	children: &FinalChildren,
	report: &mut Vec<CompletionNotice>,
) -> Result<Merged> {
	let task = &inputs.task;
	let entries = &upper.entries;
	let scope = FoldScope::new(
		task.thread_id,
		task.started_by_duty,
		inputs.agents.iter().map(String::as_str),
	);
	let rules =
		match ignore_rules(draft, children, ancestor, entries, &scope.thread_directory).await {
			Ok(rules) => rules,
			Err(Error::Invalid(reason)) => {
				report.push(CompletionNotice::GitignoreUnreadable {
					error: reason.clone(),
				});
				return Ok(Merged::Refused(format!(
					"Task Layer retained: .gitignore could not be evaluated ({reason})."
				)));
			}
			Err(error) => return Err(error),
		};
	// Files the Task wrote outside the Fold Scope are not published; name them
	// in the Completion Message instead of dropping them silently (#1448).
	let not_folded = scope.not_folded(
		entries
			.iter()
			.filter(|(_, e)| matches!(e, Entry::File { .. }))
			.map(|(p, _)| p.as_str()),
		children,
		&rules,
	);
	let mut changes = changes(&scope, ancestor, entries, &rules);
	let sizes =
		final_children::sizes(outside, draft, children.edits.values().flatten().copied()).await?;
	for (p, edit) in &children.edits {
		if scope.includes(p) && (scope.item_output(p) || !rules.ignored(p)) {
			let change = match edit {
				Some(digest) => Entry::File {
					digest: *digest,
					size: sizes[digest],
				},
				None => Entry::Deleted,
			};
			changes.insert(p.clone(), change);
		}
	}
	changes.retain(|p, _| !children.blocked(p));
	let bytes = changes.values().fold(0u64, |n, e| match e {
		Entry::File { size, .. } => n.saturating_add(*size),
		_ => n,
	});
	if exceeds_limit(bytes, changes.len()) {
		let reason = "Task Layer Fold exceeded 2 GiB or 50,000 files. Publish to the Drive or use the Shared Directory instead.";
		report.push(CompletionNotice::FoldLimit);
		return Ok(Merged::Refused(reason.into()));
	}
	let mut current = if task.parent_id.is_some() {
		ancestor.clone()
	} else {
		draft.files(&inputs.prior).await?
	};
	// When a root Task (such as a Work Queue item) started from another Task's
	// unfolded Layer, `ancestor` tracks its starting snapshot while
	// `space_ancestor_id` records the Space Base that snapshot was built over.
	let space_ancestor = match &inputs.space_ancestor {
		Some(version) => Some(draft.files(version).await?),
		None => None,
	};
	let merge_ancestor = space_ancestor.as_ref().unwrap_or(ancestor);
	let mut delta = aidash_domain::threads::kanban::CardFileDeltaSummary::default();
	let mut accepted = BTreeSet::new();
	// Files the Task wrote with the content they had before. Nobody published those of
	// the first set meanwhile; those of the second are files of others now, maybe with
	// the same content again.
	let mut kept = BTreeSet::new();
	let mut overtaken = BTreeSet::new();
	let mut conflicts = Vec::new();
	let mut receipt = BTreeMap::new();
	// Apply deletions before file/directory replacements.
	let mut changes: Vec<_> = changes.into_iter().collect();
	changes.sort_by_key(|(_, e)| !matches!(e, Entry::Deleted));
	for (p, entry) in changes {
		if aidash_domain::registry::rules::validate_path(&p).is_err() {
			conflicts.push(format!("{p:?} (invalid_path)"));
			continue;
		}
		let base = merge_ancestor.get(&p).copied();
		let theirs = current.get(&p).copied();
		if matches!(entry, Entry::File { .. }) && file_directory_conflict(&current, &p) {
			conflicts.push(format!("{p} (file_directory)"));
			continue;
		}
		let ours = match entry {
			Entry::File { digest, size } => {
				// A child's result passed this check when the child was folded.
				if scope.plugin_data(&p) && !children.edits.contains_key(&p) {
					if size > aidash_domain::agent_plugin::stdio_session::MAX_PACKED_DATA_BYTES {
						conflicts.push(format!("{p} (plugin_data_too_large)"));
						continue;
					}
					let bytes = draft.read(digest, size).await?;
					if aidash_domain::agent_plugin::stdio_session::unpack_data(&bytes).is_none() {
						conflicts.push(format!("{p} (invalid_plugin_data)"));
						continue;
					}
				}
				Some(digest)
			}
			Entry::Deleted => None,
			_ => {
				conflicts.push(format!("{p} (unsupported_file_type)"));
				continue;
			}
		};
		let mut loaded = Loaded(BTreeMap::new());
		let last_writer =
			!inputs.strict_merge && (p.starts_with("shared/") || scope.plugin_data(&p));
		if ours == base {
			if theirs == base && !inputs.published_since.contains(&p) {
				kept.insert(p.clone());
			} else if !last_writer {
				overtaken.insert(p.clone());
			}
		}
		if !last_writer
			&& base != ours
			&& theirs != base
			&& ours != theirs
			&& let (Some(b), Some(o), Some(t)) = (base, ours, theirs)
		{
			for d in [b, o, t] {
				loaded
					.0
					.insert(d.to_string(), draft.read(d, MAX_BYTES).await?);
			}
		}
		let result = if last_writer {
			Resolution::TakeOurs
		} else {
			merge::merge_path(
				&p,
				base.map(|d| d.to_string()).as_deref(),
				ours.map(|d| d.to_string()).as_deref(),
				theirs.map(|d| d.to_string()).as_deref(),
				None,
				&loaded,
			)?
		};
		if !matches!(result, Resolution::Conflict(_)) {
			accepted.insert(p.clone());
			// The running preview may still edit the physical upper. Its receipt
			// must match the observed parent bytes, even if a child changed them.
			if !children.edits.contains_key(&p) || entries.contains_key(&p) {
				let physical = if children.edits.contains_key(&p) {
					children.prior.get(&p).copied()
				} else {
					ours
				};
				receipt.insert(
					p.clone(),
					serde_json::json!({
						"digest": physical.map(|d|d.to_string()),
						"ctime_ns": upper.ctimes.get(&p),
					}),
				);
			}
		}
		// Compare the actual merged bytes to the target this Fold saw. A
		// conflict, a retained target and an identical write change nothing.
		let after = match result {
			Resolution::TakeOurs => ours,
			Resolution::Merged(bytes) => Some(draft.add(bytes)),
			Resolution::Conflict(c) => {
				conflicts.push(format!(
					"{p} ({})",
					serde_json::to_value(c.kind)?.as_str().unwrap()
				));
				continue;
			}
			_ => continue,
		};
		if after != theirs {
			crate::apps::workspaces::repositories::outcome::add_delta(
				&mut delta,
				&p,
				None,
				theirs.is_some(),
				after.is_some(),
			);
			if let Some(digest) = after {
				current.insert(p, digest);
			} else {
				current.remove(&p);
			}
		}
	}
	let outputs = accepted
		.difference(&overtaken)
		.filter_map(|path| {
			let digest = current.get(path)?.to_string();
			Some(Output {
				place: match task.parent_id {
					Some(_) => Place::TaskLayer { path: path.clone() },
					None => Place::SpaceBase {
						space_id: inputs.prior.scratch_space_id,
						path: path.clone(),
						unchanged_in: inputs.rests_on.filter(|_| kept.contains(path)),
					},
				},
				digest: Some(digest),
				bytes: None,
			})
		})
		.collect();
	let version = draft.version(current)?;
	if !conflicts.is_empty() {
		report.push(CompletionNotice::Conflicts {
			conflicts: conflicts.clone(),
		});
	}
	report.extend(
		aidash_domain::scratch::fold::not_folded_notice(&not_folded).map(CompletionNotice::Files),
	);
	Ok(Merged::Files {
		published: Box::new(Published {
			delta,
			version,
			receipt: serde_json::to_value(receipt)?,
			outputs,
		}),
		accepted,
		conflicts,
	})
}

/// Read, merge and stage a Fold with no transaction open.
async fn compute(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	inputs: Inputs,
) -> Result<Folded> {
	let mut draft = Draft::new(store, tenant).await?;
	let ancestor = draft.files(&inputs.lower).await?;
	let manifest = match &inputs.source {
		Source::Saved { tree, .. } => read::upper_manifest(draft.blobs(), tenant, tree).await?,
		Source::Patch(_) | Source::Nothing => BTreeMap::new(),
	};
	let mut report = Vec::new();
	let mut folds = Vec::new();
	let mut left_out = Vec::new();
	// What the Layer itself changed over the tree its archive is restored on.
	let mut own = BTreeMap::new();
	let children = if inputs.children.is_empty() && !matches!(inputs.source, Source::Patch(_)) {
		FinalChildren::default()
	} else {
		let (before, special) = match &inputs.source {
			Source::Saved { uninstalled, .. } => {
				let work = effective_work(
					&draft,
					&ancestor,
					inputs.inherited.as_ref(),
					&manifest,
					uninstalled.as_ref(),
				)
				.await?;
				(work.files, work.special)
			}
			Source::Patch(patch) => {
				recovered_work(
					&draft,
					ancestor.clone(),
					Some(patch),
					inputs.inherited.as_ref(),
				)
				.await?
			}
			Source::Nothing => (ancestor.clone(), BTreeSet::new()),
		};
		let mut after = before.clone();
		let (merged, conflicts) =
			stint::merge_children(&mut draft, &inputs.children, &mut after, &special).await?;
		report.extend(
			merged
				.iter()
				.filter_map(|fold| fold.notice.clone())
				.map(CompletionNotice::Files),
		);
		folds = merged;
		left_out.extend(conflicts.iter().map(|conflict| {
			format!(
				"{} ({}) of child Task {}",
				conflict.path, conflict.kind, conflict.child
			)
		}));
		let baseline = if let Source::Saved { patch, .. } = &inputs.source {
			let (restored, _) =
				recovered_work(&draft, ancestor.clone(), patch.as_ref(), None).await?;
			own = aidash_domain::scratch::fold::children::diff(&restored, &before);
			before
		} else {
			ancestor.clone()
		};
		FinalChildren::from_views(baseline, &after, conflicts)
	};
	let mut upper = Upper::of(&manifest)?;
	if let Some(inherited) = &inputs.inherited
		&& let Some(layout) = inherited_layout(&draft, inherited).await?
	{
		for (path, entry) in ancestor
			.keys()
			.filter_map(|path| replacement(&layout, path))
		{
			upper.entries.entry(path.to_owned()).or_insert(entry);
		}
	}
	if let Source::Saved {
		uninstalled: Some(patch),
		..
	} = &inputs.source
	{
		let changes = uninstalled_changes(&draft, patch).await?;
		let sizes =
			final_children::sizes(outside, &draft, changes.values().flatten().copied()).await?;
		upper.install(&changes, &sizes);
	}
	let merged = publish(
		outside,
		&mut draft,
		&inputs,
		&upper,
		&ancestor,
		&children,
		&mut report,
	)
	.await?;
	let (published, accepted, result) = match merged {
		Merged::Files {
			published,
			accepted,
			conflicts,
		} => {
			left_out.extend(conflicts);
			let result = if left_out.is_empty() {
				FoldResult::Published
			} else {
				FoldResult::Conflict(left_out.join("; "))
			};
			(Some(*published), accepted, result)
		}
		Merged::Refused(reason) => (None, BTreeSet::new(), FoldResult::Refused(reason)),
	};
	// Its children's files are taken all the same.
	let result = match inputs.forfeited {
		Some(why) => {
			let reason = why.reason();
			report.push(why.report());
			let rest = result.withheld().map(|rest| format!("{reason} {rest}"));
			FoldResult::Refused(rest.unwrap_or(reason))
		}
		None => result,
	};
	let retained = final_children::retain(outside, children, &mut draft, &accepted, own).await?;
	let staged = if draft.is_empty() {
		None
	} else {
		// Every other file the new versions name belongs to a version the
		// inputs name, and those are the same rows when this is recorded.
		Some(
			draft
				.stage(
					Purpose::Fold,
					BTreeSet::new(),
					"a folded file is not stored",
				)
				.await?,
		)
	};
	Ok(Folded {
		inputs,
		report,
		result,
		published,
		retained,
		children: folds,
		staged,
	})
}

/// The saved copy a Fold reads: `copy`, which the completion asked for, or a
/// later one. An earlier copy lacks what the Task wrote since (#2710). `None`
/// while that copy is still to come, and for a Layer a person discarded.
fn selected(rows: &lifecycle::Rows, copy: Uuid) -> Result<Option<LayerCheckpoint>> {
	if awaiting_ensured_claim(&rows.layer, rows.pod.as_ref()) {
		return Ok(None);
	}
	kept(rows, |slot| slot.copy_since(copy))
}

/// The saved copy that holds all a Layer holds. `None` while a sandbox may
/// still write to it, and for a Layer a person discarded.
fn resting(rows: &lifecycle::Rows) -> Result<Option<LayerCheckpoint>> {
	kept(rows, Slot::resting_copy)
}

/// The row that tells what the copy `choose` picks holds ([`boot_patch::whole`]).
/// None for a Layer a person discarded.
fn kept(
	rows: &lifecycle::Rows,
	choose: impl Fn(&Slot) -> Option<&Checkpoint>,
) -> Result<Option<LayerCheckpoint>> {
	if rows.layer.discarded {
		return Ok(None);
	}
	let slot = lifecycle::slot_of(rows)?;
	let found = choose(&slot).and_then(|copy| copy.id);
	rows.checkpoints
		.iter()
		.find(|row| Some(row.id) == found)
		.map(|copy| boot_patch::whole(&rows.checkpoints, copy).cloned())
		.transpose()
}

/// Whether a sandbox is known to have mounted the volume `layer` has. A volume
/// that is only asked for has no claim yet, and nothing was written to it.
fn mounted(layer: &TaskLayer) -> bool {
	layer.has_volume && layer.claim_uid.is_some()
}

/// Whether a volume without a saved copy can still give one. A Layer that lost
/// an earlier volume and started afresh has a new one to copy once a sandbox
/// mounted it.
fn awaits_copy(layer: &TaskLayer) -> bool {
	mounted(layer) && !layer.discarded
}

/// Whether `layer` has an ensured live volume whose `claim_uid` has not yet
/// been recorded. Until `PodStarted` supplies the claim or the Pod ends
/// without one, a Fold must wait rather than settling the Layer empty.
fn awaiting_ensured_claim(layer: &TaskLayer, pod: Option<&TaskPod>) -> bool {
	layer.has_volume
		&& layer.claim_uid.is_none()
		&& !layer.discarded
		&& pod.is_some_and(|p| {
			p.ensured_at.is_some() && PodState::parse(&p.state).is_some_and(PodState::live)
		})
}

/// Why what a Layer wrote is gone without a saved copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forfeit {
	Discarded,
	Vanished,
}

impl Forfeit {
	/// The reason the [`FoldResult`] keeps.
	fn reason(self) -> String {
		let why = match self {
			Self::Discarded => "its Task Layer was discarded before it could be saved",
			Self::Vanished => "its Task Layer's volume vanished before it could be saved",
		};
		format!("Task Layer lost: {NOT_FOLDED} because {why}.")
	}

	/// What the Completion Message reports.
	fn report(self) -> CompletionNotice {
		match self {
			Self::Discarded => CompletionNotice::LayerDiscarded,
			Self::Vanished => CompletionNotice::LayerVanished,
		}
	}
}

/// Why what `layer` wrote will never be folded, when it has no saved copy.
/// `None` when nothing was lost: no sandbox used it, or only its completed
/// children wrote anything.
fn forfeited(layer: &TaskLayer) -> Option<Forfeit> {
	if layer.discarded {
		Some(Forfeit::Discarded)
	} else if layer.lost && !mounted(layer) {
		Some(Forfeit::Vanished)
	} else {
		None
	}
}

/// The Layers of `parent`'s completed children whose own Fold has not
/// settled. Their results are still to come, so `parent`'s Fold waits.
pub(super) async fn unfolded_children(
	tx: &mut Transaction,
	space: Uuid,
	parent: Uuid,
) -> Result<Vec<TaskLayer>> {
	let completed = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
		.and_where(Expr::col("status").eq("COMPLETED"))
		.to_owned();
	let ids = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("fold_pending").eq(true))
			.and_where(Expr::col("task_id").in_subquery(completed))
			.order_by("id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	TaskLayer::objects()
		.filter(TaskLayer::field_id().is_in(ids))
		.order_by(&["id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(|error| DbError::from(error).into())
}

/// The completed children of `parent` that could not hand over all their
/// files, each named with the reason. A child is answered once: to the next
/// Stint of `parent`, which can still make up for it, or else to what settles
/// `parent`'s own Fold. The caller holds the Space, under which a Fold ends.
pub(super) async fn take_failed_children(
	tx: &mut Transaction,
	parent: Uuid,
) -> Result<Vec<(Uuid, String)>> {
	let children = crate::database::native::query_as::<(Uuid, String)>(
		&Query::select()
			.columns(["id", "completion_key"])
			.from("tasks")
			.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
			.and_where(Expr::col("status").eq("COMPLETED"))
			.and_where(Expr::col("completion_key").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "completion_key"])
	.fetch_all(&mut **tx)
	.await?;
	if children.is_empty() {
		return Ok(Vec::new());
	}
	let messages: Vec<_> = children
		.iter()
		.map(|(task, key)| Completion::message_id(*task, key))
		.collect();
	Message::take_withheld_folds(&mut **tx, &messages).await
}

/// How a child that could not hand over all its files is named.
pub(crate) fn withheld_child((child, reason): (Uuid, String)) -> PodNotice {
	PodNotice::ChildWithheld { child, reason }
}

/// What a completing Task leaves to its Fold.
#[derive(Debug, Default)]
pub(crate) struct Completing {
	/// Whether a Fold is left to run. It records what it comes to itself.
	pub(crate) pending: bool,
	/// The children that could not hand over all their files, when nothing else
	/// is left to fold.
	pub(crate) failed_children: Vec<(Uuid, String)>,
}

impl Completing {
	const PENDING: Self = Self {
		pending: true,
		failed_children: Vec::new(),
	};

	/// Nothing is left to fold for `task`.
	async fn settled(tx: &mut Transaction, task: Uuid) -> Result<Self> {
		Ok(Self {
			pending: false,
			failed_children: take_failed_children(tx, task).await?,
		})
	}
}

/// Settle a completing Task's Layer from the database alone, inside the
/// transaction that completes the Task. With nothing to fold this changes
/// no Layer; otherwise the Layer is left `fold_pending` with its copy and
/// Checkpoint Tree asked for, and [`complete_pending`] folds it. The copy is
/// asked for as `message`, the Completion Message, by which the Fold finds it.
pub(crate) async fn complete(
	store: &Store,
	tx: &mut Transaction,
	task: &Task,
	message: Uuid,
) -> Result<Completing> {
	if remote_with(&store.deployment, tx, task.id).await? {
		return Ok(Completing::default());
	}
	// Completion holds the Task row. Serialize with Stint starts, participant
	// clears, placement, and other publications before reading any pending result.
	let (mut locked, tenant, space) = Locked::thread_space_in(tx, task.thread_id).await?;
	let tx = locked.tx();
	let waiting = stint::pending(tx, space, task.id).await?;
	let unfolded = unfolded_children(tx, space, task.id).await?;
	let found = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task.id))
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let rows = match found {
		Some(layer) => lifecycle::load(tx, layer.id).await?,
		None => None,
	};
	let Some(rows) = rows else {
		let Some(child) = waiting.first().or(unfolded.first()) else {
			return Completing::settled(tx, task.id).await;
		};
		// A parent may have delegated all work without ever provisioning a
		// Pod. A Space without a current base folds over the one its child
		// started from.
		let (ancestor, base) = match bases::current_version(&mut **tx, space).await? {
			Some(version) => (SpaceAncestor::current(tx, &version).await?, version),
			None => {
				let ancestor = SpaceAncestor::of(child);
				(ancestor, stint::version(tx, ancestor.id).await?)
			}
		};
		let mut logical = new_layer(
			Uuid::new_v4(),
			&tenant,
			space,
			task.id,
			ancestor,
			&base,
			None,
			0,
		);
		logical.fold_pending = true;
		lifecycle::insert_without_volume(tx, logical).await?;
		return Ok(Completing::PENDING);
	};
	let saved = selected(&rows, message)?;
	let lifecycle::Rows { mut layer, pod, .. } = rows;
	let copying = saved.is_none() && awaits_copy(&layer);
	let awaiting_claim = saved.is_none() && awaiting_ensured_claim(&layer, pod.as_ref());
	let pending = saved.is_some()
		|| copying
		|| awaiting_claim
		|| !waiting.is_empty()
		|| !unfolded.is_empty()
		|| (!mounted(&layer) && layer.patch_version_id.is_some())
		|| (saved.is_none() && forfeited(&layer).is_some());
	if layer.fold_pending != pending {
		layer.fold_pending = pending;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	if let Some(saved) = saved {
		if saved.materialization_state == MaterializationState::NotRequested.as_str() {
			inherit::request(tx, layer.id, saved.id).await?;
		}
	} else if copying {
		inherit::request_fresh_copy(tx, &layer, message).await?;
	}
	if pending {
		Ok(Completing::PENDING)
	} else {
		Completing::settled(tx, task.id).await
	}
}

/// What the Completion Message says when a Task's own changes were not folded.
/// Only for people: a Work Queue reads the [`FoldResult`].
pub(crate) const NOT_FOLDED: &str = "its changes were not folded";

/// Whether `task` is a Work Queue item's own Task. Its item is released only
/// after its Fold (ADR 0209, ADR 0211), so whoever ends the Fold settles it.
pub(crate) async fn settles_item(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	Ok(work_queue_signals::queue_item_root(tx, task).await? == Some(task))
}

/// Take the right to write the Card that the Work Queue item of `task` belongs to,
/// before the Space: a Participant that completes takes both in this order, and
/// [`settle_item`] writes the Card at the end. It asks for the Card and its
/// Thread again then, which is no wait because they are held (ADR 0256). No other
/// Fold writes a Card.
async fn lock_item_card(tx: &mut Transaction, task: Uuid) -> Result<()> {
	if !settles_item(tx, task).await? {
		return Ok(());
	}
	if let Some(card) = work_queues::card_of_task_in(&mut **tx, task).await? {
		// A Card that is gone has nothing to write, which settling finds as well.
		conductor::settlement::lock_card_thread(tx, card).await?;
	}
	Ok(())
}

/// Settle the Work Queue item of `task` in the transaction that ended its
/// Fold, from the Completion Message as the Fold left it.
async fn settle_item(store: &Store, tx: &mut Transaction, task: &Task) -> Result<()> {
	if !settles_item(tx, task.id).await? {
		return Ok(());
	}
	let Some(completion) = recorded_completion(tx, task.id).await? else {
		return Ok(());
	};
	settle_item_as(store, tx, task, &completion).await
}

/// Settle the Work Queue item of `task` as `completion` reads now that its
/// Fold ended: first the attempt, which the completing transaction left open
/// for this (ADR 0253 Section 1), then the item in its queue.
pub(crate) async fn settle_item_as(
	store: &Store,
	tx: &mut Transaction,
	task: &Task,
	completion: &Completion,
) -> Result<()> {
	let adopted = match &completion.verdict {
		Some(verdict) => {
			let detail = goals::detail(&mut **tx, task).await?;
			let record = detail
				.verdicts
				.last()
				.filter(|record| {
					Some(&record.goal) == task.goal.as_ref() && &record.judgment == verdict
				})
				.ok_or_else(|| {
					Error::Conflict("the completed item's Goal verdict is not adopted".into())
				})?;
			Some(record.adopt(AttemptId::for_queue_item(task.id), detail.revision())?)
		}
		None => None,
	};
	let ending = Ending {
		evidence: AttemptEvidence {
			completion: Some(completion),
			adopted,
			fold_conflict: work_queues::fold_conflict(completion).is_some(),
			..AttemptEvidence::default()
		},
		message: Some(completion.message_id),
		..Ending::default()
	};
	terminal::settle_folded_item_in(&mut **tx, task, &ending).await?;
	work_queues::settle_in_tx(store, tx, task, Some(completion)).await
}

/// The Completion Message `task` ended with. A reopened Task that completed
/// again keeps its earlier ones, which say what those completions came to.
async fn completion_message(tx: &mut Transaction, task: Uuid) -> Result<Option<Uuid>> {
	let key = crate::database::native::query_scalar::<Option<String>>(
		&Query::select()
			.column("completion_key")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	Ok(key.map(|key| Completion::message_id(task, &key)))
}

/// The Completion Message of `task`, which completed.
async fn completed_message(tx: &mut Transaction, task: Uuid) -> Result<Uuid> {
	completion_message(tx, task)
		.await?
		.ok_or_else(|| Error::Internal(format!("completed Task {task} names no completion")))
}

/// Record what `task`'s Fold came to on the completion it ended with.
async fn record_on_completion(
	tx: &mut Transaction,
	task: Uuid,
	report: &[CompletionNotice],
	result: &FoldResult,
) -> Result<()> {
	let message = completed_message(tx, task).await?;
	Message::record_fold(&mut **tx, message, report, result).await
}

/// The completion `task` ended with, as its Completion Message reads now.
async fn recorded_completion(tx: &mut Transaction, task: Uuid) -> Result<Option<Completion>> {
	let Some(message) = completion_message(tx, task).await? else {
		return Ok(None);
	};
	Message::objects()
		.filter(Message::field_id().eq(message))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.map(|message| message.into_completion(task))
		.transpose()
}

/// The completion of a Work Queue item's Task whose Fold will never end,
/// because its Layer was cleared or wiped first. `None` while the Fold is
/// pending. The Completion Message then says that nothing was folded.
pub(crate) async fn lost(tx: &mut Transaction, task: &Task) -> Result<Option<Completion>> {
	if task.status != aidash_domain::TaskStatus::Completed
		|| !TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(task.id))
			.filter(TaskLayer::field_fold_pending().eq(true))
			.limit(1)
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.is_empty()
	{
		return Ok(None);
	}
	let reason = format!("Task Layer removed: {NOT_FOLDED} because it was cleared first.");
	record_on_completion(
		tx,
		task.id,
		&[CompletionNotice::LayerCleared],
		&FoldResult::Refused(reason),
	)
	.await?;
	recorded_completion(tx, task.id).await
}

/// Fold a Task's Layer right after its completion committed, when what the
/// Fold reads is already there, and answer the completion as it then stands.
/// The completion stands whatever happens here: a Fold that cannot run
/// now stays pending for maintenance.
pub(crate) async fn settle_completed(
	store: &Store,
	scope: &TenancyScope,
	task: Uuid,
	message: Uuid,
) -> Option<Completion> {
	let (store, scope) = (store.clone(), scope.clone());
	provider_io::try_isolated_root(move |outside| {
		Box::pin(async move {
			wake_checkpoint_work();
			if let Err(error) = settle_now(outside, &store, &scope, task).await {
				report_deferred(&error, task);
			}
			match settled_completion(outside, &store, &scope, task, message).await {
				Ok(completion) => completion,
				Err(error) => {
					tracing::warn!(%error, %task, "Completion Message read failed");
					None
				}
			}
		})
	})
	.await
	.unwrap_or_else(|error| {
		// The step is stopping; maintenance folds the pending Layer.
		tracing::debug!(%error, %task, "Fold after completion was not admitted");
		None
	})
}

async fn settle_now(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	task: Uuid,
) -> Result<()> {
	let mut tx = store.control_pool.begin_with(outside, scope).await?;
	let pending = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_fold_pending().eq(true))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	for layer in pending {
		crate::database::sweep::bounded(Box::pin(complete_pending(outside, store, layer.id)))
			.await?;
	}
	Ok(())
}

async fn settled_completion(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	task: Uuid,
	id: Uuid,
) -> Result<Option<Completion>> {
	let mut tx = store.control_pool.begin_with(outside, scope).await?;
	let message = Message::objects()
		.filter(Message::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	message
		.map(|message| message.into_completion(task))
		.transpose()
}

/// Concurrent Fold workers per server process. One Fold that waits for
/// storage leaves the other worker to every other Layer.
pub(crate) const WORKERS: usize = 2;

/// How long an idle Fold worker waits before looking again.
const IDLE: std::time::Duration = std::time::Duration::from_secs(2);

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Wake the Fold workers: a pending Fold may have what it reads.
pub(crate) fn wake() {
	WAKE.notify_waiters();
}

/// The Layers this process's Fold workers fold now.
static ACTIVE: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());

/// One worker's hold on a Layer's Fold, so that the others take the next one
/// instead of computing the same files again.
pub(super) struct Folding(Uuid);

impl Folding {
	/// `None` while another worker of this process folds `layer`.
	pub(super) fn start(layer: Uuid) -> Option<Self> {
		// The lock is given back before a hold exists: dropping one takes it.
		let started = ACTIVE
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(layer);
		started.then(|| Self(layer))
	}
}

impl Drop for Folding {
	fn drop(&mut self) {
		ACTIVE
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.0);
	}
}

/// One Fold worker loop. Folds run here and right after their Task's own
/// completion, never on the Materializer, the Layer outbox or maintenance:
/// their blob transfers must not hold up another Space's trees, Pods or
/// releases (ADR 0255 §3b).
pub(crate) async fn worker(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	stopping: watch::Receiver<bool>,
) -> aidash_application::Result<()> {
	let mut repeats = aidash_application::repeats::Repeats::new();
	while !*stopping.borrow() {
		// Registered before the pass, so that a wake during it is not lost.
		let mut woken = std::pin::pin!(WAKE.notified());
		woken.as_mut().enable();
		match super::events::folds(outside, store).await {
			Ok(()) => repeats.recover("layer_folds"),
			Err(error) if crate::database::sweep::busy(&error) || contended(&error) => {}
			Err(error) => repeats.warn(
				"layer_folds",
				&error.repeat_key(),
				&error,
				"Task Layer Fold failed",
			),
		}
		outside.require_disposed("the next pass")?;
		let _ = tokio::time::timeout(IDLE, woken).await;
	}
	Ok(())
}

/// Log a Fold left for maintenance: contention quietly, a fault aloud.
fn report_deferred(error: &Error, owner: Uuid) {
	if crate::database::sweep::busy(error) || contended(error) {
		tracing::debug!(%error, %owner, "Task Layer Fold deferred");
	} else {
		tracing::warn!(%error, %owner, "Task Layer Fold failed; maintenance retries it");
	}
}

/// Fold a completed Task's Layer once its saved copy's Checkpoint Tree, or
/// its loss, is known (#1735). A no-op while the tree is being prepared.
/// Runs outside any transaction.
pub(crate) async fn complete_pending(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	layer_id: Uuid,
) -> Result<()> {
	provider_io::require_no_transaction("Task Layer Fold");
	let scope = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
	);
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	let Some(initial) = layer.filter(|layer| layer.fold_pending) else {
		return Ok(());
	};
	let tenant = initial.tenant.as_str();
	let mut folded: Option<Folded> = None;
	for _ in 0..=FOLDS {
		let step = Box::pin(attempt(outside, store, &initial, folded.as_ref())).await;
		let computed = folded.take();
		let retry = computed.is_some();
		if let Some(staged) = computed.and_then(|folded| folded.staged) {
			staged.release().await;
		}
		match step {
			Ok(Step::Settled) => return Ok(()),
			Ok(Step::NoBase) => {
				bases::ensure(outside, store, tenant, initial.scratch_space_id).await?;
			}
			Ok(Step::Fold(inputs)) => {
				folded = Some(Box::pin(compute(outside, store, tenant, *inputs)).await?)
			}
			Err(error) if retry && (contended(&error) || batch::conflicted(&error)) => {}
			Err(error) => return Err(error),
		}
	}
	if let Some(staged) = folded.and_then(|folded| folded.staged) {
		staged.release().await;
	}
	Err(Error::TransactionPending)
}

enum Step {
	/// Folded, refused, or waiting for something that asks again.
	Settled,
	/// The Space has no base yet.
	NoBase,
	/// The Layer folds these inputs, or other ones than were computed.
	Fold(Box<Inputs>),
}

async fn capture(
	tx: &mut Transaction,
	task: Task,
	layer: &TaskLayer,
	source: Source,
	prior: SpaceBaseVersion,
	waiting: &[TaskLayer],
	forfeited: Option<Forfeit>,
) -> Result<Inputs> {
	let space = layer.scratch_space_id;
	let tenant = layer.tenant.as_str();
	let space_ancestor = match layer.space_ancestor_id {
		Some(id) if task.parent_id.is_none() && id != layer.base_version_id => {
			Some(stint::version(tx, id).await?)
		}
		_ => None,
	};
	let published_since = if task.parent_id.is_none() {
		outputs::space_files_since(&mut **tx, tenant, space, layer.space_ancestor_seq).await?
	} else {
		BTreeSet::new()
	};
	let inherited = match layer.inherited_version_id {
		Some(id) => Some(stint::version(tx, id).await?),
		None => None,
	};
	let agents = crate::database::native::query_scalar::<String>(
		&Query::select()
			.distinct()
			.column("agent_id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?
	.into_iter()
	.collect();
	Ok(Inputs {
		strict_merge: false,
		layer: layer.id,
		source,
		lower: stint::version(tx, layer.base_version_id).await?,
		prior,
		space_ancestor,
		rests_on: unchanged::space_base_at(layer),
		published_since,
		inherited,
		children: stint::child_inputs(tx, waiting).await?,
		agents,
		task,
		forfeited,
	})
}

async fn attempt(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	initial: &TaskLayer,
	folded: Option<&Folded>,
) -> Result<Step> {
	let tenant = initial.tenant.as_str();
	let space = initial.scratch_space_id;
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	lock_item_card(&mut tx, initial.task_id).await?;
	if let Some(staged) = folded.and_then(|folded| folded.staged.as_ref()) {
		staged.lock(&mut tx).await?;
	}
	let mut locked = Locked::space(tx, tenant, space).await?;
	let tx = locked.tx();
	let Some(task) = lock_order::queries::query_optional_record::<Task>(
		&mut **tx,
		LockResource::Tasks,
		vec![LockKey::Uuid(initial.task_id)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(initial.task_id)))
			.to_owned(),
	)
	.await?
	else {
		return Ok(Step::Settled);
	};
	// A competing worker may have consumed the Fold or handed the Layer
	// over. Protect the entire slot, including the newest saved checkpoint,
	// before choosing a copy or consuming any pending children.
	let Some(rows) = lifecycle::load(tx, initial.id).await? else {
		return Ok(Step::Settled);
	};
	if rows.layer.task_id != task.id
		|| !rows.layer.fold_pending
		|| rows.layer.scratch_space_id != space
		|| rows.layer.tenant != tenant
		|| task.status != aidash_domain::TaskStatus::Completed
	{
		return Ok(Step::Settled);
	}
	if !unfolded_children(tx, space, task.id).await?.is_empty() {
		return Ok(Step::Settled);
	}
	let waiting = stint::pending(tx, space, task.id).await?;
	let message = completed_message(tx, task.id).await?;
	let layer = &rows.layer;
	let saved = selected(&rows, message)?;
	let forfeited = forfeited(layer).filter(|_| saved.is_none());
	let source = match saved {
		Some(saved) => match read::tree_of(&mut **tx, saved.id)
			.await?
			.ok_or(Error::TransactionPending)?
		{
			TreeStatus::Ready(tree) => Source::Saved {
				uninstalled: boot_patch::uninstalled(layer, &tree)?,
				tree: Box::new(tree),
				patch: match layer.patch_version_id {
					Some(id) => Some(stint::version(tx, id).await?),
					None => None,
				},
			},
			TreeStatus::NotRequested => {
				inherit::request(tx, layer.id, saved.id).await?;
				locked.commit().await?;
				wake_checkpoint_work();
				return Ok(Step::Settled);
			}
			TreeStatus::Pending | TreeStatus::QuotaBlocked => return Ok(Step::Settled),
			TreeStatus::Failed(error) => {
				let error = format!("{}: {}", error.kind.as_str(), error.detail);
				let reason = format!(
					"Task Layer retained: {NOT_FOLDED} because its saved checkpoint cannot be read ({error})."
				);
				let report = CompletionNotice::CheckpointUnreadable { error };
				refuse(tx, &task, rows.layer, &waiting, report, reason).await?;
				settle_item(store, tx, &task).await?;
				locked.commit().await?;
				notify_parent(&task);
				return Ok(Step::Settled);
			}
		},
		None if awaits_copy(layer) => {
			inherit::request_fresh_copy(tx, layer, message).await?;
			locked.commit().await?;
			wake_checkpoint_work();
			return Ok(Step::Settled);
		}
		None if awaiting_ensured_claim(layer, rows.pod.as_ref()) => {
			return Ok(Step::Settled);
		}
		None => match layer.patch_version_id.filter(|_| !mounted(layer)) {
			Some(id) => Source::Patch(stint::version(tx, id).await?),
			None if waiting.is_empty() => {
				if let Some(why) = forfeited {
					refuse(tx, &task, rows.layer, &waiting, why.report(), why.reason()).await?;
				} else {
					settle_empty(tx, space, &task, rows).await?;
					record_result(tx, &task, Vec::new(), FoldResult::Published).await?;
				}
				settle_item(store, tx, &task).await?;
				locked.commit().await?;
				notify_parent(&task);
				return Ok(Step::Settled);
			}
			None => Source::Nothing,
		},
	};
	let Some(prior) = bases::current_version(&mut **tx, space).await? else {
		return Ok(Step::NoBase);
	};
	let inputs = capture(tx, task, layer, source, prior, &waiting, forfeited).await?;
	let Some(folded) = folded.filter(|folded| folded.inputs.same(&inputs)) else {
		return Ok(Step::Fold(Box::new(inputs)));
	};
	record(tx, tenant, space, rows, waiting, folded).await?;
	settle_item(store, tx, &inputs.task).await?;
	locked.commit().await?;
	notify_parent(&inputs.task);
	Ok(Step::Settled)
}

/// A settled child may be what its parent's own Fold waits for.
fn notify_parent(task: &Task) {
	if task.parent_id.is_some() {
		wait_release::notify();
		wake();
	}
}

/// Record on the Completion Message what `task`'s Fold came to, counting the
/// children that could not hand over all their files.
async fn record_result(
	tx: &mut Transaction,
	task: &Task,
	mut report: Vec<CompletionNotice>,
	own: FoldResult,
) -> Result<()> {
	let failed = take_failed_children(tx, task.id).await?;
	report.extend(
		failed
			.iter()
			.cloned()
			.map(|child| CompletionNotice::Files(withheld_child(child))),
	);
	let result = own.with_children(&failed);
	record_on_completion(tx, task.id, &report, &result).await
}

/// End a pending Fold that has nothing left to fold. A Layer that only stood
/// for the Task's completed children goes with it.
async fn settle_empty(
	tx: &mut Transaction,
	space: Uuid,
	task: &Task,
	rows: lifecycle::Rows,
) -> Result<()> {
	let lifecycle::Rows {
		mut layer,
		pod,
		checkpoints,
		..
	} = rows;
	let logical = pod.is_none()
		&& checkpoints.is_empty()
		&& !layer.has_volume
		&& layer.result_version_id.is_none()
		&& layer.retained_version_id.is_none();
	if logical {
		locks::before_delete(&mut **tx, space, task.id).await?;
		TaskLayer::objects()
			.delete_with_executor(&mut **tx, layer.id)
			.await
			.map_err(DbError::from)?;
		return bases::collect_versions(&mut **tx, space).await;
	}
	layer.fold_pending = false;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// End a Fold that will never have a copy to read (ADR 0255 §3c). A saved
/// checkpoint stays saved, the Layer and its children's results stay where
/// they are, and the Completion Message reports why nothing was folded.
async fn refuse(
	tx: &mut Transaction,
	task: &Task,
	mut layer: TaskLayer,
	waiting: &[TaskLayer],
	report: CompletionNotice,
	reason: String,
) -> Result<()> {
	layer.fold_pending = false;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	if !waiting.is_empty() {
		stint::park_pending(&mut **tx, task).await?;
	}
	record_result(tx, task, vec![report], FoldResult::Refused(reason)).await
}

/// Record a computed Fold whose inputs still hold.
async fn record(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	rows: lifecycle::Rows,
	waiting: Vec<TaskLayer>,
	folded: &Folded,
) -> Result<()> {
	let lifecycle::Rows { mut layer, pod, .. } = rows;
	let task = &folded.inputs.task;
	if pod.is_none() {
		// A logical parent can be collected during this Fold. Protect its
		// checkpoint and capture cascades before publishing the result.
		locks::before_delete(&mut **tx, space, task.id).await?;
	}
	if let Some(staged) = &folded.staged {
		staged.promote(tx).await?;
	}
	layer.fold_pending = false;
	if let Some(Published {
		version, receipt, ..
	}) = &folded.published
	{
		if let Some(parent) = task.parent_id {
			layer.result_version_id = Some(version.record(tx, tenant, space).await?.id);
			// A parent that ended takes the result only while its own Fold
			// still waits for it.
			if inspection::task_info(&mut **tx, parent, false)
				.await?
				.is_some_and(|(_, status)| status.is_terminal())
				&& !folding(tx, space, parent).await?
			{
				layer.result_parked = Some(true);
			}
			layer.last_active_at = Utc::now();
		} else {
			// Swapping collects unreferenced versions, so the retained one is
			// recorded after it.
			let prior = Some(folded.inputs.prior.clone());
			bases::swap(tx, tenant, space, prior, version).await?;
		}
		layer.cleanup_receipt = Some(reinhardt::db::orm::Json(receipt.clone()));
	}
	if let Some((version, bytes)) = &folded.retained {
		layer.retained_version_id = Some(version.record(tx, tenant, space).await?.id);
		layer.retained_bytes = Some(*bytes);
	} else if final_children::archived(&layer) {
		// An earlier Task's Fold kept this archive before it handed the Layer
		// over. Its edits would show over the newer work.
		layer.retained_version_id = None;
		layer.retained_bytes = None;
	}
	stint::consume_children(tx, waiting, &folded.children, true).await?;
	// After the children's files, which these may be made from.
	if let Some(published) = &folded.published {
		let message = completion_message(tx, task.id).await?;
		outputs::record_published_in(&mut **tx, tenant, task, message, &published.outputs).await?;
		if task.parent_id.is_none()
			&& let Some(message) = message
		{
			Message::record_card_delta(
				&mut **tx,
				message,
				&folded.outcome_delta(),
				folded.inputs.prior.id,
			)
			.await?;
		}
	}
	// A Layer row a Pod row still names stays; the machines release it. One
	// whose work is gone stays too, so that a read of it can say so.
	if pod.is_none()
		&& layer.retained_version_id.is_none()
		&& layer.result_version_id.is_none()
		&& folded.inputs.forfeited.is_none()
	{
		TaskLayer::objects()
			.delete_with_executor(&mut **tx, layer.id)
			.await
			.map_err(DbError::from)?;
	} else {
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	record_result(tx, task, folded.report.clone(), folded.result.clone()).await?;
	bases::collect_versions(&mut **tx, space).await
}

/// Whether `task` completed and its own Fold has not settled.
pub(super) async fn folding(tx: &mut Transaction, space: Uuid, task: Uuid) -> Result<bool> {
	Ok(!TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_fold_pending().eq(true))
		.limit(1)
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.is_empty())
}

/// Ask `layer` for an on-demand copy and name the checkpoint that answers
/// it: the new copy, or the capture already in flight that the request
/// coalesced into. `None` when the Layer cannot be asked (ADR 0255 §3c).
pub(super) async fn request_copy_if_needed(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<Option<Uuid>> {
	let applied = lifecycle::apply(
		tx,
		layer.id,
		&Event::CopyNeeded { id: Uuid::new_v4() },
		Utc::now(),
	)
	.await?;
	Ok(applied.and_then(|applied| {
		applied
			.rows
			.checkpoints
			.iter()
			.rev()
			.find(|row| row.state == CheckpointState::Pending.as_str() && row.requested)
			.map(|row| row.id)
	}))
}

/// Require the reviewed Layer's exact image. There is no Space Base fallback.
pub(super) async fn judgment_base(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	pin: judgment::Pin,
) -> Result<ChildBase> {
	let layer = locked_source(locked.tx(), space, pin.task, Some(pin.layer))
		.await?
		.ok_or(Error::TransactionPending)?;
	if !pin.matches(&layer) {
		return Err(Error::TransactionPending);
	}
	if layer.has_volume || layer.restore.is_some() {
		let selected = inherit::choose(locked.tx(), None, &layer).await?;
		if selected.as_ref().map(|r| r.id) != pin.checkpoint || selected.is_none() {
			return Err(Error::TransactionPending);
		}
		return match inherit::from_layer(locked, tenant, space, task, &layer, None).await? {
			inherit::Inherited::Adopted {
				work,
				inherited,
				space_ancestor,
			} => Ok(Ok((
				captured_ancestor(&layer, space_ancestor),
				work,
				Some(inherited),
				None,
			))),
			inherit::Inherited::Wait(wait) => Ok(Err(wait)),
			inherit::Inherited::Unsaved => Err(Error::TransactionPending),
		};
	}
	let work = match inherit::recovered(locked, tenant, space, &layer).await? {
		Ok(Some(work)) => work,
		Ok(None) => return Err(Error::TransactionPending),
		Err(wait) => return Ok(Err(wait)),
	};
	let inherited = match layer.inherited_version_id {
		Some(id) => Some(stint::version(locked.tx(), id).await?),
		None => None,
	};
	Ok(Ok((SpaceAncestor::of(&layer), work, inherited, None)))
}

fn retried(base: RetryBase) -> Option<PodNotice> {
	Some(PodNotice::RetryBase { base })
}

type ChildBase = std::result::Result<
	(
		SpaceAncestor,
		SpaceBaseVersion,
		Option<SpaceBaseVersion>,
		Option<PodNotice>,
	),
	PlacementWait,
>;

/// The Space Base under a copy of `layer`. A Rebase since the capture may have
/// moved the Layer to another one. While it lies over the same version, the
/// Layer knows the last Fold that brought that version back.
fn captured_ancestor(layer: &TaskLayer, captured: Option<SpaceAncestor>) -> SpaceAncestor {
	let now = SpaceAncestor::of(layer);
	captured
		.filter(|captured| captured.id != now.id)
		.unwrap_or(now)
}

/// Build the private work manifest over the parent's pinned ancestor. New Tasks
/// reference this detached version and never promote it to current for the Space.
///
/// A retry of the same logical Node Task — a Topology re-apply, a hand-off
/// retry or the recovery path — creates a new Task under the same parent. It
/// continues from the previous attempt's last verified Layer tree instead of
/// the parent's empty base (#1374). The returned sentence is recorded as a
/// Stint notice so the retry states where its tree came from.
pub(super) async fn child_base(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	base: SpaceBaseVersion,
) -> Result<ChildBase> {
	let deployment = locked
		.deployment()
		.cloned()
		.ok_or_else(|| Error::Invalid("missing DeploymentId in Locked".into()))?;
	let tx = locked.tx();
	let current = SpaceAncestor::current(tx, &base).await?;
	let parent = crate::database::native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column("parent_id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	let Some(parent) = parent else {
		// A Work Queue item is a Root Task that starts from the Layer of the
		// Participant that enqueued it (#1386). It still Folds into the Space
		// Base: only what the item itself wrote lies above that snapshot.
		if let Some(source) = super::layer_source(tx, task).await?
			&& !remote_with(&deployment, tx, task).await?
		{
			return snapshot_of(locked, tenant, space, task, source, base, true).await;
		}
		return Ok(Ok((current, base, None, None)));
	};
	if remote_with(&deployment, tx, task).await? {
		return Ok(Ok((current, base, None, None)));
	}
	match retry_source(tx, task, parent, space).await? {
		RetrySource::None => {}
		RetrySource::Gone(predecessor) => {
			// A released volume (#1384 decision 6) left its tree stored.
			if let Some(layer) = locked_source(tx, space, predecessor, None).await? {
				inspection::require_complete(&layer)?;
				let recovered = match inherit::recovered(locked, tenant, space, &layer).await? {
					Ok(version) => version,
					Err(wait) => return Ok(Err(wait)),
				};
				if let Some(version) = recovered {
					let tx = locked.tx();
					let inherited = match layer.inherited_version_id {
						Some(id) => Some(stint::version(tx, id).await?),
						None => None,
					};
					return Ok(Ok((
						SpaceAncestor::of(&layer),
						version,
						inherited,
						retried(RetryBase::ReleasedTree),
					)));
				}
			}
			return Ok(Ok((
				current,
				base,
				None,
				retried(RetryBase::NoLayer { predecessor }),
			)));
		}
		RetrySource::Layer(found) => {
			let (source_pod, layer) = *found;
			inspection::require_complete(&layer)?;
			match inherit::from_layer(locked, tenant, space, task, &layer, Some(&source_pod))
				.await?
			{
				inherit::Inherited::Adopted {
					work,
					inherited,
					space_ancestor: captured,
				} => {
					return Ok(Ok((
						captured_ancestor(&layer, captured),
						work,
						Some(inherited),
						retried(RetryBase::PreviousLayer),
					)));
				}
				inherit::Inherited::Wait(wait) => return Ok(Err(wait)),
				inherit::Inherited::Unsaved => {}
			}
			let recovered = match inherit::recovered(locked, tenant, space, &layer).await? {
				Ok(version) => version,
				Err(wait) => return Ok(Err(wait)),
			};
			if let Some(version) = recovered {
				return Ok(Ok((
					SpaceAncestor::of(&layer),
					version,
					None,
					retried(RetryBase::LastCheckpoint),
				)));
			}
			return Ok(Ok((current, base, None, retried(RetryBase::Unreadable))));
		}
	}
	// A retried/reopened child Participant whose predecessor's Pod was released
	// records `layer_source(task)` via `hand_over`. Continue from that tree
	// instead of resetting to the parent Item Task's initial base.
	if let Some(source) = super::layer_source(locked.tx(), task).await? {
		return snapshot_of(locked, tenant, space, task, source, base, true).await;
	}
	// A host-owned Item Task never acquires a Pod. Under the Space lock,
	// materialize its base once, so later reviewers see the same input even
	// if the submitter has changed files since the first Reader started.
	let tx = locked.tx();
	if let Some(source) = super::layer_source(tx, parent).await? {
		if let Some(layer) = locked_source(tx, space, parent, None).await? {
			let version = stint::version(tx, layer.base_version_id).await?;
			let inherited = match layer.inherited_version_id {
				Some(id) => Some(stint::version(tx, id).await?),
				None => None,
			};
			return Ok(Ok((SpaceAncestor::of(&layer), version, inherited, None)));
		}
		let (ancestor, version, inherited, notice) =
			match snapshot_of(locked, tenant, space, task, source, base, true).await? {
				Ok(values) => values,
				Err(wait) => return Ok(Err(wait)),
			};
		let logical = new_layer(
			Uuid::new_v4(),
			tenant,
			space,
			parent,
			ancestor,
			&version,
			inherited.as_ref(),
			0,
		);
		lifecycle::insert_without_volume(locked.tx(), logical).await?;
		return Ok(Ok((ancestor, version, inherited, notice)));
	}
	snapshot_of(locked, tenant, space, task, parent, base, false).await
}

/// Placement already owns the Space and the Pod ledger. A live source,
/// a retained tree and a logical Item Layer are all required inputs. Yield
/// before any Runner snapshot or blob read if the source is being updated.
async fn locked_source(
	tx: &mut Transaction,
	space: Uuid,
	owner: Uuid,
	id: Option<Uuid>,
) -> Result<Option<TaskLayer>> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
		.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
		.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(owner)));
	let key = if let Some(id) = id {
		query.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(id)));
		LockKey::Uuid(id)
	} else {
		LockKey::All
	};
	query.order_by("id", reinhardt::query::Order::Asc);
	Ok(lock_order::queries::query_all_models(
		&mut **tx,
		LockResource::ExecutionTaskLayers,
		vec![key],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		query,
		Some("id"),
	)
	.await?
	.pop())
}

/// The tree `task` inherits from `source`'s Layer: the Checkpoint Tree of
/// its pinned or newest saved checkpoint, over the Space ancestor that Layer
/// started from. Without a Layer for `source` the new Layer starts from
/// `base`. A Work Queue item (`announce`) says where its tree came from, so
/// an item that starts empty because its enqueuer had no Layer knows it.
async fn snapshot_of(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	source: Uuid,
	base: SpaceBaseVersion,
	announce: bool,
) -> Result<ChildBase> {
	let tx = locked.tx();
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(source)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|pod| pod.layer_id.is_some());
	let id = pod.as_ref().and_then(|p| p.layer_id);
	let layer = locked_source(tx, space, source, id).await?;
	if id.is_some() && layer.is_none() {
		return Err(Error::Conflict("Task Pod source Layer changed".into()));
	}
	let layer = layer.filter(|layer| !layer.discarded);
	if let (Some(source_pod), Some(source_layer)) = (pod.as_ref(), layer.as_ref()) {
		let unfolded_copy = !source_layer.has_volume
			&& source_layer.result_version_id.is_none()
			&& source_layer.retained_version_id.is_none();
		if source_layer.has_volume || unfolded_copy {
			match inherit::from_layer(locked, tenant, space, task, source_layer, Some(source_pod))
				.await?
			{
				inherit::Inherited::Adopted {
					work,
					inherited,
					space_ancestor,
				} => {
					return Ok(Ok((
						captured_ancestor(source_layer, space_ancestor),
						work,
						Some(inherited),
						announce
							.then(|| retried(RetryBase::SourceSnapshot { from: source }))
							.flatten(),
					)));
				}
				inherit::Inherited::Wait(wait) => return Ok(Err(wait)),
				inherit::Inherited::Unsaved => {}
			}
		}
	}
	// A released Layer (#1384 decision 6) or a volume that has not claimed a
	// mount yet is read from its stored tree.
	if let Some(layer) = layer {
		let recovered = match inherit::recovered(locked, tenant, space, &layer).await? {
			Ok(version) => version,
			Err(wait) => return Ok(Err(wait)),
		};
		let tx = locked.tx();
		let version = match recovered {
			Some(version) => Some(version),
			None if !layer.has_volume || layer.inherited_version_id.is_some() => {
				Some(stint::version(tx, layer.base_version_id).await?)
			}
			None => None,
		};
		if let Some(version) = version {
			let inherited = match layer.inherited_version_id {
				Some(id) => Some(stint::version(tx, id).await?),
				None => None,
			};
			return Ok(Ok((
				SpaceAncestor::of(&layer),
				version,
				inherited,
				retried(RetryBase::SourceReleasedTree { from: source }),
			)));
		}
	}
	Ok(Ok((
		SpaceAncestor::current(locked.tx(), &base).await?,
		base,
		None,
		announce
			.then(|| retried(RetryBase::SourceWithoutLayer { from: source }))
			.flatten(),
	)))
}

/// The latest terminal sibling that a Node handoff of this Task retries: same
/// parent, same admitted path and Goal. A Topology re-apply creates a new Task
/// rather than reopening the failed one.
enum RetrySource {
	/// The Task is not a Node handoff retry.
	None,
	/// A previous terminal attempt exists but its Layer or Pod is gone.
	Gone(Uuid),
	/// The previous attempt's Layer is still present. Boxed so this Source stays
	/// smaller than the records it carries.
	Layer(Box<(TaskPod, TaskLayer)>),
}

async fn retry_source(
	tx: &mut Transaction,
	task: Uuid,
	parent: Uuid,
	space: Uuid,
) -> Result<RetrySource> {
	let handoff = crate::database::native::query_scalar::<Option<serde_json::Value>>(
		&Query::select()
			.column("node_handoff")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	let Some(handoff) = handoff else {
		return Ok(RetrySource::None);
	};
	let candidates = crate::database::native::query_as::<(Uuid, Option<serde_json::Value>)>(
		&Query::select()
			.column("id")
			.column("node_handoff")
			.from("tasks")
			.and_where(Expr::cust(
				"parent_id = $1 AND id <> $2 AND status IN ('FAILED', 'CANCELLED', 'ABANDONED') AND node_handoff IS NOT NULL",
			))
			.order_by("created_at", Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "node_handoff"])
	.bind(parent)
	.bind(task)
	.fetch_all(&mut **tx)
	.await?;
	let predecessor = candidates.into_iter().find_map(|(id, candidate)| {
		let candidate = candidate?;
		(candidate.get("path") == handoff.get("path")
			&& candidate.get("goal") == handoff.get("goal"))
		.then_some(id)
	});
	let Some(predecessor) = predecessor else {
		return Ok(RetrySource::None);
	};
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(predecessor)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(RetrySource::Gone(predecessor));
	};
	let Some(layer_id) = pod.layer_id else {
		return Ok(RetrySource::Gone(predecessor));
	};
	let layer = locked_source(tx, space, predecessor, Some(layer_id))
		.await?
		.ok_or_else(|| Error::Conflict("Task Pod source Layer changed".into()))?;
	Ok(RetrySource::Layer(Box::new((pod, layer))))
}

/// Lay the changes a recorded patch version carries over `work`.
pub(super) async fn apply_patch(
	draft: &Draft,
	patch: &SpaceBaseVersion,
	work: &mut Files,
) -> Result<()> {
	lay(work, patch_changes(draft, patch).await?);
	Ok(())
}

/// What a recorded patch version does to each path: the file it writes there,
/// or `None` where it deletes one.
pub(super) async fn patch_changes(
	draft: &Draft,
	patch: &SpaceBaseVersion,
) -> Result<BTreeMap<String, Option<Digest>>> {
	let manifest = draft.files(patch).await?;
	changes_of(draft.blobs(), draft.tenant(), &manifest).await
}

/// [`patch_changes`] of a patch a Pod has not installed.
async fn uninstalled_changes(
	draft: &Draft,
	patch: &LayerPatch,
) -> Result<BTreeMap<String, Option<Digest>>> {
	let (blobs, tenant) = (draft.blobs(), draft.tenant());
	let manifest = load_base_with(blobs, tenant, &patch.digest, patch.manifest_bytes).await?;
	changes_of(blobs, tenant, &manifest).await
}

async fn changes_of(
	blobs: &dyn BlobStore,
	tenant: &str,
	manifest: &Files,
) -> Result<BTreeMap<String, Option<Digest>>> {
	let Some(paths) = manifest.get("paths.json") else {
		return Ok(BTreeMap::new());
	};
	let changes: BTreeMap<String, Option<String>> =
		serde_json::from_slice(&blob_with(blobs, tenant, *paths, MAX_BYTES).await?)?;
	changes
		.into_iter()
		.map(|(path, digest)| {
			let digest = digest.map(|digest| {
				digest
					.parse()
					.map_err(|_| Error::Invalid("invalid Task Layer patch digest".into()))
			});
			Ok((path, digest.transpose()?))
		})
		.collect()
}

fn lay(files: &mut Files, changes: BTreeMap<String, Option<Digest>>) {
	for (path, digest) in changes {
		match digest {
			Some(digest) => files.insert(path, digest),
			None => files.remove(&path),
		};
	}
}

/// The layout an inherited snapshot version restores, if it records one.
async fn inherited_layout(
	draft: &Draft,
	inherited: &SpaceBaseVersion,
) -> Result<Option<BTreeMap<String, serde_json::Value>>> {
	let manifest = draft.files(inherited).await?;
	let Some(layout) = manifest.get("layout.json") else {
		return Ok(None);
	};
	Ok(Some(serde_json::from_slice(
		&draft.read(*layout, MAX_BYTES).await?,
	)?))
}

/// The paths of an inherited layout that no merged file may replace.
fn special_paths(layout: &BTreeMap<String, serde_json::Value>) -> impl Iterator<Item = &str> {
	layout.iter().filter_map(|(path, item)| {
		work_path(path).filter(|_| {
			matches!(
				item["kind"].as_str(),
				Some("opaque" | "symlink" | "fifo" | "deleted")
			)
		})
	})
}

/// The work of a Layer that kept no upper: `work`, its base, with its saved
/// patch laid over it, and the paths no merged file may replace.
pub(super) async fn recovered_work(
	draft: &Draft,
	mut work: Files,
	patch: Option<&SpaceBaseVersion>,
	inherited: Option<&SpaceBaseVersion>,
) -> Result<(Files, BTreeSet<String>)> {
	if let Some(patch) = patch {
		apply_patch(draft, patch, &mut work).await?;
	}
	let layout = match inherited {
		Some(inherited) => inherited_layout(draft, inherited)
			.await?
			.unwrap_or_default(),
		None => BTreeMap::new(),
	};
	let special = special_paths(&layout).map(str::to_owned).collect();
	Ok((work, special))
}

/// The work a Layer with a kept upper shows.
pub(super) struct Work {
	/// With the patch the upper lacks.
	pub files: Files,
	/// Without it: what the upper alone shows over its lower.
	pub kept: Files,
	/// Whether the upper lacks a patch, so `files` has its changes.
	pub patched: bool,
	/// Paths no merged file may replace.
	pub special: BTreeSet<String>,
}

/// Lay an Upper manifest over `lower`, the files the Layer mounts now, and
/// then the patch the upper lacks, as the next mount installs it.
pub(super) async fn effective_work(
	draft: &Draft,
	lower: &Files,
	inherited: Option<&SpaceBaseVersion>,
	upper: &BTreeMap<String, serde_json::Value>,
	uninstalled: Option<&LayerPatch>,
) -> Result<Work> {
	let Upper { entries, .. } = Upper::of(upper)?;
	let mut special = BTreeSet::new();
	let mut kept = lower.clone();
	if let Some(inherited) = inherited {
		let layout = inherited_layout(draft, inherited)
			.await?
			.ok_or_else(|| Error::Invalid("missing child snapshot layout".into()))?;
		kept.retain(|path, _| !replaced(&layout, path));
		special.extend(
			special_paths(&layout)
				.filter(|p| !entries.contains_key(*p) && !hidden(&entries, p))
				.map(str::to_owned),
		);
	}
	special.extend(
		entries
			.iter()
			.filter(|(_, e)| matches!(e, Entry::Unsupported | Entry::Opaque | Entry::Deleted))
			.map(|(p, _)| p.clone()),
	);
	for (path, entry) in &entries {
		if matches!(entry, Entry::File { .. }) {
			aidash_domain::registry::rules::validate_path(path)?;
		}
	}
	kept.retain(|p, _| !hidden(&entries, p) && !entries.contains_key(p));
	kept.extend(entries.iter().filter_map(|(p, entry)| match entry {
		Entry::File { digest, .. } => Some((p.clone(), *digest)),
		_ => None,
	}));
	let mut files = kept.clone();
	if let Some(patch) = uninstalled {
		lay(&mut files, uninstalled_changes(draft, patch).await?);
	}
	Ok(Work {
		files,
		kept,
		patched: uninstalled.is_some(),
		special,
	})
}

/// One distinct file of an acquired release: its range in the release's
/// single archive spool.
pub(super) struct AcquiredBlob {
	pub digest: Digest,
	pub offset: u64,
	pub size: u64,
}

/// A release read from one verified archive spool (ADR 0255 section 4). Its
/// files are ranges of that spool, one per distinct digest; nothing holds a
/// file descriptor per file.
pub(super) struct AcquiredRelease {
	pub work: Files,
	pub layout: BTreeMap<String, serde_json::Value>,
	pub spool: VerifiedSpool,
	pub files: HashMap<Digest, AcquiredBlob>,
}

/// The work files of a base manifest and the layout of an inherited
/// snapshot version, each given as `(manifest digest, manifest bytes)`: the
/// physical inputs a capture derives from (ADR 0255 §2b).
pub(super) async fn load_release_inputs_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	base: (&str, u64),
	inherited: Option<(&str, u64)>,
) -> Result<(Files, BTreeMap<String, serde_json::Value>)> {
	let mut work = load_base_with(blobs, tenant, base.0, base.1).await?;
	let mut layout = BTreeMap::new();
	if let Some((digest, bytes)) = inherited {
		let members = load_base_with(blobs, tenant, digest, bytes).await?;
		let id = members
			.get("layout.json")
			.ok_or_else(|| Error::Invalid("missing child snapshot layout".into()))?;
		layout = serde_json::from_slice(&blob_with(blobs, tenant, *id, MAX_BYTES).await?)?;
		work.retain(|path, _| !replaced(&layout, path));
	}
	Ok((work, layout))
}

/// Lay a patch over the work files and the restore layout of a tree that lacks
/// it. The next mount finds what a Pod installing the patch there would leave.
pub(super) async fn apply_uninstalled_patch_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	patch: &LayerPatch,
	work: &mut Files,
	layout: &mut BTreeMap<String, serde_json::Value>,
) -> Result<()> {
	let manifest = load_base_with(blobs, tenant, &patch.digest, patch.manifest_bytes).await?;
	let changes = changes_of(blobs, tenant, &manifest).await?;
	let now = Utc::now().timestamp();
	let fresh = |kind: &str, mode: u32| {
		serde_json::json!({
			"kind": kind, "mode": mode, "uid": 0, "gid": 0, "xattrs": {}, "mtime": now,
		})
	};
	// A Pod deletes first, so a file may take the place of a folder.
	for path in changes.iter().filter(|(_, d)| d.is_none()).map(|(p, _)| p) {
		let member = format!("work/{path}");
		// Another member in the place of the file stays, and nothing is left
		// to delete in a folder that is gone.
		if layout
			.get(&member)
			.is_none_or(|entry| matches!(entry["kind"].as_str(), Some("file" | "deleted")))
			&& parents(&member).all(|above| layout.get(above).is_none_or(is_folder))
		{
			layout.insert(member, serde_json::json!({"kind": "deleted"}));
		}
	}
	for (path, digest) in changes.iter().filter_map(|(p, d)| Some((p, d.as_ref()?))) {
		let member = format!("work/{path}");
		for above in parents(&member) {
			if let Some(entry) = layout.get_mut(above)
				&& !is_folder(entry)
			{
				*entry = fresh("opaque", 0o755);
			}
		}
		if layout.get(&member).is_some_and(is_folder) {
			let below = format!("{member}/");
			layout.retain(|path, _| !path.starts_with(&below));
		}
		let entry = layout.entry(member).or_default();
		if entry["kind"] != "file" {
			*entry = fresh("file", 0o644);
		}
		entry["digest"] = serde_json::json!(digest.to_string());
	}
	lay(work, changes);
	Ok(())
}

fn is_folder(entry: &serde_json::Value) -> bool {
	matches!(entry["kind"].as_str(), Some("directory" | "opaque"))
}

/// The layout kind of a member a Checkpoint Tree records but cannot restore.
pub(super) const UNSUPPORTED_KIND: &str = "unsupported";

fn finish_layout_member(
	p: &str,
	member_entry: snapshot::Entry,
	mut meta: serde_json::Value,
	file_digest: Option<Digest>,
	work: &mut Files,
	layout: &mut BTreeMap<String, serde_json::Value>,
) -> Result<()> {
	let kind = match member_entry {
		snapshot::Entry::File { .. } => {
			let d = file_digest.ok_or(Error::Internal("a folded file has no digest".into()))?;
			if let Some(expected) = meta.get("digest").and_then(|v| v.as_str()) {
				let expected: Digest = expected
					.parse()
					.map_err(|_| Error::Invalid("invalid snapshot member digest".into()))?;
				if expected != d {
					return Err(Error::Conflict("Task Layer member digest mismatch".into()));
				}
			}
			meta["digest"] = serde_json::json!(d.to_string());
			if let Some(path) = p.strip_prefix("work/") {
				work.insert(path.to_string(), d);
			}
			"file"
		}
		snapshot::Entry::Directory => "directory",
		snapshot::Entry::Opaque => "opaque",
		snapshot::Entry::Deleted => "deleted",
		snapshot::Entry::Unsupported if meta["symlink"].is_string() => "symlink",
		snapshot::Entry::Unsupported if meta["fifo"] == true => "fifo",
		// A Checkpoint Tree keeps every physical member; the readers that
		// restore it refuse the path (ADR 0255 §2b).
		snapshot::Entry::Unsupported => UNSUPPORTED_KIND,
	};
	meta["kind"] = serde_json::json!(kind);
	layout.insert(p.to_owned(), meta);
	Ok(())
}

/// The refusal of a member no restore can recreate.
pub(super) fn cannot_represent(path: &str) -> Error {
	Error::Conflict(format!("Child snapshot cannot represent {path}"))
}

/// Lay one archive's members over the work files and layout it was captured
/// on: the derivation behind a Checkpoint Tree (ADR 0255 §2b). Each distinct
/// file range is hashed once.
pub(super) async fn derive_release(
	spool: VerifiedSpool,
	members: BTreeMap<String, snapshot::Member>,
	mut work: Files,
	mut layout: BTreeMap<String, serde_json::Value>,
) -> Result<AcquiredRelease> {
	let entries: BTreeMap<_, _> = members.iter().map(|(p, m)| (p.clone(), m.entry)).collect();
	layout.retain(|p, _| !hidden(&entries, p) && !entries.contains_key(p));
	work.retain(|p, _| {
		let key = format!("work/{p}");
		!hidden(&entries, &key) && !entries.contains_key(&key)
	});
	// Hardlinks share a range: each distinct range is hashed once.
	let digests = spool
		.digests(members.values().filter_map(|member| match member.entry {
			snapshot::Entry::File { offset, size } => Some((offset, size)),
			_ => None,
		}))
		.await?;
	let mut files = HashMap::new();
	for (p, member) in members {
		aidash_domain::registry::rules::validate_path(&p)?;
		let file_digest = if let snapshot::Entry::File { offset, size } = member.entry {
			let d = digests[&(offset, size)];
			files.entry(d).or_insert(AcquiredBlob {
				digest: d,
				offset,
				size,
			});
			Some(d)
		} else {
			None
		};
		finish_layout_member(
			&p,
			member.entry,
			member.metadata,
			file_digest,
			&mut work,
			&mut layout,
		)?;
	}
	Ok(AcquiredRelease {
		work,
		layout,
		spool,
		files,
	})
}

fn uncompressed_restore_bytes(
	base: &Files,
	layout: &BTreeMap<String, serde_json::Value>,
	changes: &BTreeMap<String, Option<Digest>>,
	sizes: &HashMap<Digest, u64>,
) -> Result<i64> {
	let mut total = 0u64;
	for digest in changes.values().flatten() {
		let size = sizes
			.get(digest)
			.copied()
			.ok_or_else(|| Error::NotFound(format!("missing patch object {digest} size")))?;
		total = total
			.checked_add(size)
			.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
	}

	let opaque_work: Vec<&str> = layout
		.iter()
		.filter(|(name, item)| {
			item["kind"].as_str() == Some("opaque")
				&& (*name == "work" || name.starts_with("work/"))
		})
		.map(|(name, _)| name.as_str())
		.collect();

	let mut seen_inherited = BTreeSet::new();
	for (name, item) in layout {
		if item["kind"].as_str() != Some("file") {
			continue;
		}
		if let Some(rel) = name.strip_prefix("work/") {
			if changes.contains_key(rel) {
				continue;
			}
			let Some(base_digest) = base.get(rel).copied() else {
				continue;
			};
			let is_hardlink = item
				.get("hardlink")
				.and_then(|v| v.as_str())
				.is_some_and(|first| {
					seen_inherited.contains(first)
						&& first
							.strip_prefix("work/")
							.and_then(|f_rel| base.get(f_rel))
							.copied() == Some(base_digest)
				});
			if !is_hardlink {
				let size = sizes.get(&base_digest).copied().ok_or_else(|| {
					Error::NotFound(format!("missing base object {base_digest} size"))
				})?;
				total = total
					.checked_add(size)
					.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
			}
			seen_inherited.insert(name.as_str());
			continue;
		}
		let digest: Digest = item["digest"]
			.as_str()
			.and_then(|s| s.parse().ok())
			.ok_or_else(|| Error::Invalid("missing inherited file digest".into()))?;
		let is_hardlink = item
			.get("hardlink")
			.and_then(|v| v.as_str())
			.is_some_and(|first| {
				seen_inherited.contains(first)
					&& layout.get(first).is_some_and(|first_item| {
						first_item["kind"].as_str() == Some("file")
							&& first_item["digest"].as_str() == item["digest"].as_str()
					})
			});
		if !is_hardlink {
			let size = sizes.get(&digest).copied().ok_or_else(|| {
				Error::NotFound(format!("missing inherited object {digest} size"))
			})?;
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
		}
		seen_inherited.insert(name.as_str());
	}

	// `inherited_lower` copies subtrees of `base` under opaque `work/` directories.
	for (rel, base_digest) in base {
		let work_key = format!("work/{rel}");
		if seen_inherited.contains(work_key.as_str()) {
			continue;
		}
		let under_opaque = opaque_work.iter().any(|opaque| {
			*opaque == "work"
				|| work_key == *opaque
				|| work_key
					.strip_prefix(opaque)
					.is_some_and(|rest| rest.starts_with('/'))
		});
		if under_opaque {
			let size = sizes.get(base_digest).copied().ok_or_else(|| {
				Error::NotFound(format!("missing opaque base object {base_digest} size"))
			})?;
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
		}
	}

	i64::try_from(total).map_err(|_| Error::Invalid("restore size overflow".into()))
}

/// What a Layer without a volume restores when nothing is laid over its
/// base, as one transaction saw it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum RestoreSource {
	/// Known from the database, or known to be unknown.
	Bytes(Option<i64>),
	/// A folded or retained version, whose files are added up.
	Version(Box<SpaceBaseVersion>),
}

/// Where the uncompressed restore size of a released or ended Layer comes
/// from. A saved copy's size is the one its Checkpoint Tree verified; until
/// the tree is ready the archive's stored size stands in for it. No archive
/// is read.
pub(super) async fn restore_source(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<RestoreSource> {
	if let Some(retained) = layer.retained_bytes {
		return Ok(RestoreSource::Bytes(Some(retained)));
	}
	if let Some(id) = layer.retained_version_id.or(layer.result_version_id) {
		return Ok(RestoreSource::Version(Box::new(
			stint::version(tx, id).await?,
		)));
	}
	let checkpoints = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let saved = checkpoints
		.iter()
		.filter(|row| row.state == CheckpointState::Saved.as_str() && row.digest.is_some())
		.filter(|row| layer.stint_delta.is_none() || row.digest == layer.stint_delta)
		.max_by_key(|row| (row.ended_at, row.id));
	if let Some(bytes) = saved
		.filter(|row| row.materialization_state == MaterializationState::Ready.as_str())
		.and_then(|row| row.restore_uncompressed_bytes)
	{
		return Ok(RestoreSource::Bytes(Some(bytes)));
	}
	let archive = layer
		.stint_delta
		.clone()
		.or_else(|| saved.and_then(|row| row.digest.clone()));
	if let Some(digest) = archive {
		let size = crate::database::native::query_scalar::<i64>(
			&Query::select()
				.column("size")
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(layer.tenant.clone()))
				.and_where(Expr::col("digest").eq(digest))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		return Ok(RestoreSource::Bytes(size));
	}
	let never_ran = layer.last_stint_id.is_none() && checkpoints.is_empty();
	Ok(RestoreSource::Bytes(never_ran.then_some(0)))
}

/// The uncompressed restore size in bytes of a Layer without a volume that
/// mounts `base`, the snapshot it inherited and `changes` over them. `None`
/// when no durable size information is available.
pub(super) async fn restore_bytes(
	outside: &mut aidash_application::OutsideTx,
	draft: &Draft,
	source: &RestoreSource,
	base: &Files,
	inherited: Option<&SpaceBaseVersion>,
	changes: &BTreeMap<String, Option<Digest>>,
) -> Result<Option<i64>> {
	if inherited.is_some() || !changes.is_empty() {
		let layout = match inherited {
			Some(inherited) => match inherited_layout(draft, inherited).await {
				Ok(Some(layout)) => layout,
				Ok(None) | Err(_) => return Ok(None),
			},
			None => BTreeMap::new(),
		};
		let needed = base
			.values()
			.copied()
			.chain(changes.values().flatten().copied())
			.chain(layout.values().filter_map(|item| {
				(item["kind"].as_str() == Some("file"))
					.then(|| item["digest"].as_str()?.parse().ok())
					.flatten()
			}))
			.collect();
		let sizes = blob_sizes(outside, draft, needed).await?;
		return uncompressed_restore_bytes(base, &layout, changes, &sizes).map(Some);
	}
	let version = match source {
		RestoreSource::Bytes(bytes) => return Ok(*bytes),
		RestoreSource::Version(version) => version,
	};
	let Ok(files) = draft.files(version).await else {
		return Ok(None);
	};
	let sizes = blob_sizes(outside, draft, files.values().copied().collect()).await?;
	let mut total = 0u64;
	for digest in files.values() {
		let Some(size) = sizes.get(digest) else {
			return Ok(None);
		};
		total = total
			.checked_add(*size)
			.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
	}
	i64::try_from(total)
		.map(Some)
		.map_err(|_| Error::Invalid("restore size overflow".into()))
}

/// The size of each of `digests`: from the draft or the catalogue, else
/// measured by streaming the object. One that cannot be read is left out.
pub(super) async fn blob_sizes(
	outside: &mut aidash_application::OutsideTx,
	draft: &Draft,
	digests: BTreeSet<Digest>,
) -> Result<HashMap<Digest, u64>> {
	let mut sizes = draft.sizes(outside, digests.iter().copied()).await?;
	for digest in digests {
		if !sizes.contains_key(&digest)
			&& let Ok(size) =
				snapshot::stream_verified_blob(draft.blobs(), draft.tenant(), digest).await
		{
			sizes.insert(digest, size);
		}
	}
	Ok(sizes)
}

async fn remote_with(
	deployment: &aidash_domain::nodes::DeploymentId,
	tx: &mut Transaction,
	task: Uuid,
) -> Result<bool> {
	let Some(node) =
		crate::apps::federation::remote::models::Delegation::node_for_task(&mut **tx, task).await?
	else {
		return Ok(false);
	};
	let thread_node = crate::database::native::query_scalar::<String>(
		&Query::select()
			.column(("threads", "node"))
			.from("tasks")
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	Ok(!aidash_domain::nodes::is_home(
		&node,
		deployment.as_str(),
		&thread_node,
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// On a runtime of one thread the other task runs only if hashing gives the
	/// thread up.
	#[tokio::test(flavor = "current_thread")]
	async fn hashing_large_content_lets_other_tasks_run() {
		use std::sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		};
		let blobs = aidash_application::ports::blob_store::memory::MemoryBlobStore::default();
		let bytes = vec![7_u8; 8 << 20];
		let digest = sha(&bytes);
		blobs
			.put_if_absent(
				"acme",
				digest,
				bytes.len() as u64,
				Box::pin(std::io::Cursor::new(bytes.clone())),
			)
			.await
			.unwrap();
		let ran = Arc::new(AtomicBool::new(false));
		let other = ran.clone();
		tokio::spawn(async move { other.store(true, Ordering::SeqCst) });
		assert!(!ran.load(Ordering::SeqCst));
		let read = blob_with(&blobs, "acme", digest, MAX_BYTES).await.unwrap();
		assert!(ran.load(Ordering::SeqCst));
		assert_eq!(read, bytes);
	}

	/// Laid over a tree that lacks it, a patch leaves there what the Pod that
	/// installs it leaves on the volume: files under it keep their metadata, a
	/// file it writes takes the place of any other member, and it deletes files
	/// only.
	#[tokio::test]
	async fn a_patch_laid_over_a_tree_leaves_what_its_pod_would() {
		use serde_json::json;
		let blobs = aidash_application::ports::blob_store::memory::MemoryBlobStore::default();
		let put = async |bytes: Vec<u8>| {
			let digest = sha(&bytes);
			blobs
				.put_if_absent(
					"acme",
					digest,
					bytes.len() as u64,
					Box::pin(std::io::Cursor::new(bytes)),
				)
				.await
				.unwrap();
			digest
		};
		let (old, new) = (Digest::from_bytes([1; 32]), Digest::from_bytes([2; 32]));
		let written = ["edited", "made/deep", "pipe/now", "tree"];
		let mut paths: BTreeMap<&str, Option<String>> =
			written.map(|path| (path, Some(new.to_string()))).into();
		paths.extend(["folder", "gone", "link/below", "tree/leaf"].map(|path| (path, None)));
		let paths = put(serde_json::to_vec(&paths).unwrap()).await;
		let manifest = aidash_domain::scratch::space_base::SpaceBaseManifest::new(Files::from([(
			"paths.json".to_owned(),
			paths,
		)]))
		.unwrap()
		.canonical_bytes();
		let patch = LayerPatch {
			id: Uuid::nil(),
			manifest_bytes: manifest.len() as u64,
			digest: put(manifest).await.to_string(),
		};
		let file = |mode: u32, digest: Digest| json!({"kind": "file", "mode": mode, "digest": digest.to_string()});
		let mut work: Files = ["edited", "gone", "tree/leaf"]
			.map(|path| (path.to_owned(), old))
			.into();
		let mut layout: BTreeMap<String, serde_json::Value> = [
			("work/edited", file(0o755, old)),
			("work/folder", json!({"kind": "opaque"})),
			("work/gone", file(0o644, old)),
			(
				"work/link",
				json!({"kind": "symlink", "symlink": "elsewhere"}),
			),
			("work/pipe", json!({"kind": "fifo"})),
			("work/tree", json!({"kind": "directory"})),
			("work/tree/leaf", file(0o644, old)),
		]
		.map(|(path, member)| (path.to_owned(), member))
		.into();

		apply_uninstalled_patch_with(&blobs, "acme", &patch, &mut work, &mut layout)
			.await
			.unwrap();

		assert_eq!(
			work,
			Files::from(written.map(|path| (path.to_owned(), new))),
			"exactly the files a command finds"
		);
		let kinds: Vec<(&str, &str)> = layout
			.iter()
			.map(|(path, member)| (path.as_str(), member["kind"].as_str().unwrap()))
			.collect();
		assert_eq!(
			kinds,
			[
				("work/edited", "file"),
				("work/folder", "opaque"),
				("work/gone", "deleted"),
				("work/link", "symlink"),
				("work/made/deep", "file"),
				("work/pipe", "opaque"),
				("work/pipe/now", "file"),
				("work/tree", "file"),
			]
		);
		assert_eq!(layout["work/edited"], file(0o755, new));
		for path in ["work/made/deep", "work/tree"] {
			let made = &layout[path];
			assert_eq!(made["digest"], json!(new.to_string()), "{path}");
			assert_eq!(made["mode"], 0o644, "{path}");
			assert_eq!(
				(&made["uid"], &made["gid"]),
				(&json!(0), &json!(0)),
				"{path}"
			);
		}
	}

	#[test]
	fn nested_ignores_and_whiteouts_only_remove_owned_files() {
		let thread = Uuid::new_v4();
		let scope = FoldScope::new(thread, None, std::iter::empty());
		let dir = format!("threads/{thread}");
		let old = Digest::from_bytes([1; 32]);
		let ancestor = Files::from([
			(format!("{dir}/removed/file"), old),
			(format!("{dir}/link/prior"), old),
			("shared/prior".into(), old),
		]);
		let file = Entry::File {
			digest: old,
			size: 10,
		};
		let entries = BTreeMap::from([
			(format!("{dir}/removed"), Entry::Deleted),
			(format!("{dir}/link"), Entry::Unsupported),
			(format!("{dir}/ignored.log"), file),
			(format!("{dir}/sub/accepted.log"), file),
			(format!("{dir}/sub/ignored.log"), file),
			// An Item Output Folder Folds whole, ignored names included (#1846).
			(format!("{dir}/queues/pages/p-01/page.log"), file),
			(format!("{dir}/queues/pages/p-01/node_modules/cache"), file),
			("shared/prior".into(), Entry::Deleted),
			("shared/target/item".into(), file),
			("etc/service".into(), file),
		]);
		let mut rules = FoldIgnores::default();
		rules.add(&dir, b"*.log").unwrap();
		rules.add(&format!("{dir}/sub"), b"!accepted.log").unwrap();
		let selected = changes(&scope, &ancestor, &entries, &rules);
		assert!(matches!(
			selected.get(&format!("{dir}/removed/file")),
			Some(Entry::Deleted)
		));
		assert!(matches!(selected.get("shared/prior"), Some(Entry::Deleted)));
		assert!(selected.contains_key(&format!("{dir}/sub/accepted.log")));
		for item_output in ["page.log", "node_modules/cache"] {
			let path = format!("{dir}/queues/pages/p-01/{item_output}");
			assert!(selected.contains_key(&path), "{path}");
		}
		for excluded in [
			format!("{dir}/link/prior"),
			format!("{dir}/ignored.log"),
			format!("{dir}/sub/ignored.log"),
			"shared/target/item".into(),
			"etc/service".into(),
		] {
			assert!(!selected.contains_key(&excluded), "{excluded}");
		}
	}

	#[test]
	fn opaque_work_root_folds_only_owned_missing_paths_as_deletions() {
		let thread = Uuid::new_v4();
		let scope = FoldScope::new(thread, None, std::iter::empty());
		let owned = format!("threads/{thread}/removed");
		let digest = Digest::from_bytes([1; 32]);
		let ancestor = Files::from([(owned.clone(), digest), ("unrelated/config".into(), digest)]);
		let entries = BTreeMap::from([(work_path("work").unwrap().to_owned(), Entry::Opaque)]);
		let changed = changes(&scope, &ancestor, &entries, &FoldIgnores::default());
		assert_eq!(changed.len(), 1);
		assert!(matches!(changed.get(&owned), Some(Entry::Deleted)));
		assert!(work_path("work-old/entry").is_none());
	}
}
