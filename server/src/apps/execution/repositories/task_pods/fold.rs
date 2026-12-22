//! Return eligible upper entries to the current Space Base at Task completion.
use super::{
	snapshot::{Entry, SavedSnapshot, Snapshot},
	*,
};
use crate::apps::workspaces::repositories::lineage::outputs::{self, Output, Place};
use crate::database::native::Transaction;
mod final_children;
use aidash_domain::scratch::fold::FoldIgnores;
use aidash_domain::scratch::fold::children::FinalChildren;
use aidash_domain::{
	Task,
	capabilities::Digest,
	merge::{self, ContentLoader, Resolution},
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::{collections::BTreeMap, io::Cursor};
use tokio::io::AsyncReadExt as _;

pub(super) type Files = BTreeMap<String, Digest>;
use aidash_domain::scratch::fold::{
	FoldScope, MAX_BYTES, exceeds_limit, file_directory_conflict, regenerable,
};

use aidash_application::ports::blob_store::BlobStore;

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

pub(super) async fn blob_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
	limit: u64,
) -> Result<Vec<u8>> {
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
	if Digest::from_bytes(Sha256::digest(&bytes).into()) != digest {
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

fn hidden(entries: &BTreeMap<String, Entry>, path: &str) -> bool {
	if matches!(
		entries.get(""),
		Some(Entry::Opaque | Entry::Deleted | Entry::Unsupported | Entry::File { .. })
	) {
		return true;
	}
	path.match_indices('/').any(|(i, _)| {
		matches!(
			entries.get(&path[..i]),
			Some(Entry::Opaque | Entry::Deleted | Entry::Unsupported | Entry::File { .. })
		)
	})
}

#[allow(clippy::too_many_arguments)]
async fn ignore_rules_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	snapshot: Option<&SavedSnapshot>,
	children: &FinalChildren,
	ancestor: &Files,
	entries: &BTreeMap<String, Entry>,
	thread: &str,
) -> Result<FoldIgnores> {
	let mut rules = FoldIgnores::default();
	let names: std::collections::BTreeSet<_> = ancestor
		.keys()
		.chain(entries.keys())
		.chain(children.edits.keys())
		.filter(|p| p.starts_with(thread) && p.ends_with("/.gitignore") && !regenerable(p))
		.collect();
	for path in names {
		let bytes = if let Some(edit) = children.edits.get(path) {
			let Some(digest) = edit else { continue };
			blob_with(blobs, tenant, *digest, 1 << 20).await?
		} else {
			match entries.get(path) {
				Some(Entry::File { offset, size }) if *size <= 1 << 20 => {
					let (_, mut f) = snapshot
						.ok_or(Error::Forbidden)?
						.file(*offset, *size)
						.await?;
					let mut bytes = Vec::new();
					f.read_to_end(&mut bytes).await?;
					bytes
				}
				Some(Entry::File { .. }) => {
					return Err(Error::Invalid("Task .gitignore exceeds 1 MiB".into()));
				}
				None if !hidden(entries, path) => {
					blob_with(blobs, tenant, ancestor[path], 1 << 20).await?
				}
				_ => continue,
			}
		};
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

enum Change {
	Upper(Entry),
	Stored(Digest, u64),
}

#[allow(clippy::too_many_arguments)]
async fn publish_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	task: &Task,
	layer: &mut TaskLayer,
	snapshot: Option<&SavedSnapshot>,
	ancestor: &Files,
	children: &FinalChildren,
	message: Option<Uuid>,
	report: &mut String,
) -> Result<BTreeSet<String>> {
	let tenant = &layer.tenant;
	let members: BTreeMap<_, _> = match snapshot {
		Some(snapshot) => snapshot
			.members()
			.await?
			.into_iter()
			.filter_map(|(path, member)| work_path(&path).map(|p| (p.to_owned(), member)))
			.collect(),
		None => BTreeMap::new(),
	};
	let entries: BTreeMap<_, _> = members.iter().map(|(p, m)| (p.clone(), m.entry)).collect();
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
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
	.await?;
	let scope = FoldScope::new(
		task.thread_id,
		task.started_by_duty,
		agents.iter().map(String::as_str),
	);
	let rules = match ignore_rules_with(
		blobs,
		tenant,
		snapshot,
		children,
		ancestor,
		&entries,
		&scope.thread_directory,
	)
	.await
	{
		Ok(rules) => rules,
		Err(Error::Invalid(reason)) => {
			report.push_str(&format!(
				"\nTask Layer retained: .gitignore could not be evaluated ({reason})."
			));
			return Ok(BTreeSet::new());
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
	let mut changes: BTreeMap<_, _> = changes(&scope, ancestor, &entries, &rules)
		.into_iter()
		.map(|(p, entry)| (p, Change::Upper(entry)))
		.collect();
	let sizes = final_children::sizes(tx, tenant, children.edits.values().flatten()).await?;
	for (p, edit) in &children.edits {
		if scope.includes(p) && (scope.item_output(p) || !rules.ignored(p)) {
			let change = match edit {
				Some(d) => Change::Stored(*d, sizes[&d.to_string()] as u64),
				None => Change::Upper(Entry::Deleted),
			};
			changes.insert(p.clone(), change);
		}
	}
	changes.retain(|p, _| !children.blocked(p));
	let bytes = changes.values().fold(0u64, |n, e| match e {
		Change::Upper(Entry::File { size, .. }) | Change::Stored(_, size) => {
			n.saturating_add(*size)
		}
		_ => n,
	});
	if exceeds_limit(bytes, changes.len()) {
		report.push_str("\n\nTask Layer Fold exceeded 2 GiB or 50,000 files. Publish to the Drive or use the Shared Directory instead.");
		return Ok(BTreeSet::new());
	}
	let prior = super::base_with(blobs, tx, tenant, layer.scratch_space_id).await?;
	let mut current = if task.parent_id.is_some() {
		ancestor.clone()
	} else {
		load_base_with(blobs, tenant, &prior.digest, prior.manifest_bytes as u64).await?
	};
	// When a root Task (such as a Work Queue item) started from another Task's
	// unfolded Layer, `ancestor` tracks its starting snapshot while
	// `space_ancestor_id` records the Space Base that snapshot was built over.
	let space_ancestor = if task.parent_id.is_none()
		&& let Some(id) = layer.space_ancestor_id
		&& id != layer.base_version_id
	{
		let row = stint::version(tx, id).await?;
		Some(load_base_with(blobs, tenant, &row.digest, row.manifest_bytes as u64).await?)
	} else {
		None
	};
	let merge_ancestor = space_ancestor.as_ref().unwrap_or(ancestor);
	let mut accepted = BTreeSet::new();
	// Files the Task wrote with the content they had before. Nobody published those of
	// the first set meanwhile; those of the second are files of others now, maybe with
	// the same content again.
	let published = if task.parent_id.is_none() {
		outputs::space_files_since(
			&mut **tx,
			tenant,
			layer.scratch_space_id,
			layer.space_ancestor_seq,
		)
		.await?
	} else {
		BTreeSet::new()
	};
	let mut kept = BTreeSet::new();
	let mut overtaken = BTreeSet::new();
	let mut receipt = BTreeMap::new();
	// Apply deletions before file/directory replacements.
	let mut changes: Vec<_> = changes.into_iter().collect();
	changes.sort_by_key(|(_, e)| !matches!(e, Change::Upper(Entry::Deleted)));
	for (p, entry) in changes {
		if aidash_domain::registry::rules::validate_path(&p).is_err() {
			report.push_str(&format!("\nFold conflict: {p:?} (invalid_path)"));
			continue;
		}
		let base = merge_ancestor.get(&p).copied();
		let theirs = current.get(&p).copied();
		let mut input = None;
		if matches!(
			entry,
			Change::Upper(Entry::File { .. }) | Change::Stored(..)
		) && file_directory_conflict(&current, &p)
		{
			report.push_str(&format!("\nFold conflict: {p} (file_directory)"));
			continue;
		}
		let ours = match entry {
			Change::Stored(d, _) => Some(d),
			Change::Upper(Entry::File { offset, size }) => {
				if scope.plugin_data(&p)
					&& size > aidash_domain::agent_plugin::stdio_session::MAX_PACKED_DATA_BYTES
				{
					report.push_str(&format!("\nFold conflict: {p} (plugin_data_too_large)"));
					continue;
				}
				let (d, mut f) = snapshot.ok_or(Error::Forbidden)?.file(offset, size).await?;
				if scope.plugin_data(&p) {
					let mut bytes = Vec::new();
					f.read_to_end(&mut bytes).await?;
					if aidash_domain::agent_plugin::stdio_session::unpack_data(&bytes).is_none() {
						report.push_str(&format!("\nFold conflict: {p} (invalid_plugin_data)"));
						continue;
					}
					use tokio::io::AsyncSeekExt as _;
					f.rewind().await?;
				}
				input = Some((size, f));
				Some(d)
			}
			Change::Upper(Entry::Deleted) => None,
			_ => {
				report.push_str(&format!("\nFold conflict: {p} (unsupported_file_type)"));
				continue;
			}
		};
		let mut loaded = Loaded(BTreeMap::new());
		let last_writer = p.starts_with("shared/") || scope.plugin_data(&p);
		if ours == base {
			if theirs == base && !published.contains(&p) {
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
			for d in [b, t] {
				loaded
					.0
					.insert(d.to_string(), blob_with(blobs, tenant, d, MAX_BYTES).await?);
			}
			let bytes = if let Some((_, file)) = &mut input {
				let mut bytes = Vec::new();
				file.read_to_end(&mut bytes).await?;
				bytes
			} else {
				blob_with(blobs, tenant, o, MAX_BYTES).await?
			};
			loaded.0.insert(o.to_string(), bytes);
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
			if !children.edits.contains_key(&p) || members.contains_key(&p) {
				let physical = if children.edits.contains_key(&p) {
					children.prior.get(&p).copied()
				} else {
					ours
				};
				receipt.insert(
					p.clone(),
					serde_json::json!({
						"digest": physical.map(|d|d.to_string()),
						"ctime_ns":members.get(&p).and_then(|m|m.metadata["ctime_ns"].as_i64()),
					}),
				);
			}
		}
		match result {
			Resolution::TakeOurs => {
				if let Some(d) = ours {
					if let Some((size, file)) = input {
						bases::store_content_with(blobs, tx, tenant, d, size, Box::pin(file))
							.await?;
					}
					current.insert(p, d);
				} else {
					current.remove(&p);
				}
			}
			Resolution::Merged(bytes) => {
				let d = Digest::from_bytes(Sha256::digest(&bytes).into());
				bases::store_content_with(
					blobs,
					tx,
					tenant,
					d,
					bytes.len() as u64,
					Box::pin(Cursor::new(bytes)),
				)
				.await?;
				current.insert(p, d);
			}
			Resolution::Conflict(c) => {
				report.push_str(&format!(
					"\nFold conflict: {p} ({})",
					serde_json::to_value(c.kind)?.as_str().unwrap()
				));
			}
			_ => {}
		}
	}
	let changed = accepted
		.difference(&overtaken)
		.filter_map(|path| {
			let digest = current.get(path)?.to_string();
			Some(Output {
				place: match task.parent_id {
					Some(_) => Place::TaskLayer { path: path.clone() },
					None => Place::SpaceBase {
						space_id: layer.scratch_space_id,
						path: path.clone(),
						unchanged_in: unchanged::space_base_at(layer)
							.filter(|_| kept.contains(path)),
					},
				},
				digest: Some(digest),
				bytes: None,
			})
		})
		.collect::<Vec<_>>();
	outputs::record_published_in(&mut **tx, tenant, task, message, &changed).await?;
	let manifest = SpaceBaseManifest::new(current)?;
	if task.parent_id.is_some() {
		let version =
			bases::version_with(blobs, tx, tenant, layer.scratch_space_id, &manifest, false)
				.await?;
		layer.result_version_id = Some(version.id);
		if let Some(parent) = task.parent_id
			&& inspection::task_info(&mut **tx, parent, false)
				.await?
				.is_some_and(|(_, status)| status.is_terminal())
		{
			layer.result_parked = Some(true);
		}
		layer.last_active_at = Utc::now();
	} else {
		bases::replace_with(
			blobs,
			tx,
			tenant,
			layer.scratch_space_id,
			Some(prior),
			&manifest,
		)
		.await?;
	}
	layer.cleanup_receipt = Some(reinhardt::db::orm::Json(serde_json::to_value(receipt)?));
	if let Some(notice) = aidash_domain::scratch::fold::not_folded_notice(&not_folded) {
		report.push_str(&notice);
	}
	Ok(accepted)
}

/// `message` is the Completion Message, which hands over what this Fold
/// publishes.
pub(crate) async fn complete(
	store: &Store,
	tx: &mut Transaction,
	task: &Task,
	message: Uuid,
	report: &mut String,
) -> Result<()> {
	if remote_with(&store.deployment, tx, task.id).await? {
		return Ok(());
	}
	let blobs = store.capabilities.blob_store().await?;
	// Completion holds the Task row. Serialize with Stint starts, participant
	// clears, placement, and other publications before reading any pending result.
	let (locked, tenant, space) = Locked::thread_space_in(tx, task.thread_id).await?;
	let mut locked = locked.with_blobs(blobs);
	complete_locked(&mut locked, &tenant, space, task, Some(message), report).await
}

/// The Completion Message that `task` ended with.
async fn completion_message(tx: &mut Transaction, task: Uuid) -> Result<Option<Uuid>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	// A key is unique only inside its Thread.
	let of_task = |column: &'static str| {
		Query::select()
			.column(column)
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_owned()
	};
	crate::database::native::query_scalar(
		&Query::select()
			.column("id")
			.from("messages")
			.and_where(Expr::col("thread_id").in_subquery(of_task("thread_id")))
			.and_where(Expr::col("idempotency_key").in_subquery(of_task("completion_key")))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await
}

async fn complete_locked(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: &Task,
	message: Option<Uuid>,
	report: &mut String,
) -> Result<()> {
	let blobs = locked.blob_arc()?;
	// Lock Pods (2190) before Layers (2200) and stint::pending's child Layers
	// (2200). finalization::terminal already holds run_inbox_heads (3500) and
	// reserved (space, task.id) with NOWAIT, so keep these acquires non-blocking.
	let (pod, mut layer) = {
		use reinhardt::query::{Expr, ExprTrait as _};
		let tx = locked.tx();
		let behavior = Some(crate::database::lock_order::NonBlocking::Nowait);
		let pod: Option<TaskPod> = crate::database::lock_order::queries::query_all_models(
			&mut **tx,
			crate::database::lock_order::LockResource::ExecutionTaskPods,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			behavior,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskPod::table_name()))
				.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(task.id)))
				.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?
		.pop();
		let layer: Option<TaskLayer> = crate::database::lock_order::queries::query_all_models(
			&mut **tx,
			crate::database::lock_order::LockResource::ExecutionTaskLayers,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			behavior,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
				.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(task.id)))
				.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?
		.pop();
		(pod, layer)
	};
	let waiting = {
		let tx = locked.tx();
		stint::pending(tx, space, task.id).await?
	};
	let had_pod = pod.is_some();
	// A completion commits even if there is no saved copy yet. The outbox
	// and the maintenance pass both resume through this same locked path.
	let snapshot = if let Some(l) = &mut layer {
		let tx = locked.tx();
		let saved = Snapshot::saved_of(blobs, &mut **tx, l).await?;
		if saved.is_none() && l.has_volume && l.claim_uid.is_some() && !l.discarded && !l.lost {
			if !l.fold_pending {
				l.fold_pending = true;
				TaskLayer::objects()
					.save_with_executor(&mut **tx, l)
					.await
					.map_err(DbError::from)?;
			}
			if l.state == LayerState::Active.as_str() {
				request_copy_if_needed(tx, l).await?;
			}
			return Ok(());
		}
		saved
	} else {
		None
	};
	finish_complete(
		locked, tenant, space, task, message, had_pod, layer, waiting, snapshot, report,
	)
	.await
}

/// Complete a deferred completion Fold once the Task Layer's saved copy (or
/// terminal recovery/loss state) has landed outside Space locks (#1735).
pub(crate) async fn complete_pending(store: &Store, layer_id: Uuid) -> Result<()> {
	let Some(initial) = ({
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
		);
		let mut tx = store.control_pool.begin(&scope).await?;
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(layer_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop();
		tx.commit().await?;
		layer.filter(|l| l.fold_pending)
	}) else {
		return Ok(());
	};
	let blobs = store.capabilities.blob_store().await?;
	let tx = store
		.control_pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant(
			&initial.tenant,
		)?)
		.await?;
	let mut locked = Locked::space(tx, &initial.tenant, initial.scratch_space_id)
		.await?
		.with_blobs(blobs);
	let tenant = initial.tenant;
	let space = initial.scratch_space_id;
	let tx = locked.tx();
	use reinhardt::query::{ColumnRef, Expr, ExprTrait as _, Query};
	let Some(task): Option<Task> = crate::database::lock_order::queries::query_optional_record(
		&mut **tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(initial.task_id)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(ColumnRef::Asterisk)
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(initial.task_id)))
			.to_owned(),
	)
	.await?
	else {
		return Ok(());
	};
	// A competing worker may have consumed the Fold or handed the Layer
	// over. Protect the entire slot, including the newest saved checkpoint,
	// before choosing a digest or consuming any pending children.
	let Some(current) = lifecycle::load(tx, layer_id).await? else {
		return Ok(());
	};
	if current.layer.task_id != task.id
		|| !current.layer.fold_pending
		|| current.layer.scratch_space_id != space
		|| current.layer.tenant != tenant
		|| task.status != aidash_domain::TaskStatus::Completed
	{
		return Ok(());
	}
	let mut report = String::new();
	let message = completion_message(locked.tx(), task.id).await?;
	complete_locked(&mut locked, &tenant, space, &task, message, &mut report).await?;
	if !report.is_empty() {
		crate::apps::workspaces::models::Message::extend_completion(
			&mut **locked.tx(),
			task.thread_id,
			task.id,
			&report,
		)
		.await?;
	}
	locked.commit().await
}

#[allow(clippy::too_many_arguments)]
async fn finish_complete(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: &Task,
	message: Option<Uuid>,
	had_pod: bool,
	mut layer: Option<TaskLayer>,
	waiting: Vec<TaskLayer>,
	snapshot: Option<SavedSnapshot>,
	report: &mut String,
) -> Result<()> {
	let blobs = locked.blob_arc()?;
	let tx = locked.tx();
	let released_with_patch = layer
		.as_ref()
		.is_some_and(|l| !l.has_volume && l.patch_version_id.is_some());
	if snapshot.is_none() && waiting.is_empty() && !released_with_patch {
		if let Some(mut l) = layer
			&& l.fold_pending
		{
			l.fold_pending = false;
			TaskLayer::objects()
				.save_with_executor(&mut **tx, &l)
				.await
				.map_err(DbError::from)?;
		}
		return Ok(());
	}
	if !had_pod && layer.is_some() {
		// A logical parent can be collected during this Fold. Protect its
		// checkpoint and capture cascades before publishing the result.
		locks::before_delete(&mut **tx, space, task.id).await?;
	}
	if layer.is_none() {
		// A parent may have delegated all work without ever provisioning a Pod.
		let current = super::base_with(blobs.as_ref(), tx, tenant, space).await?;
		let ancestor = SpaceAncestor::current(tx, &current).await?;
		let logical = new_layer(
			Uuid::new_v4(),
			tenant,
			space,
			task.id,
			ancestor,
			&current,
			None,
			0,
		);
		layer = Some(lifecycle::insert_without_volume(tx, logical).await?);
	}
	let mut layer = layer.ok_or(Error::Forbidden)?;
	layer.fold_pending = false;
	let lower = stint::version(tx, layer.base_version_id).await?;
	let ancestor = load_base_with(
		blobs.as_ref(),
		tenant,
		&lower.digest,
		lower.manifest_bytes as u64,
	)
	.await?;
	let final_children = if waiting.is_empty() && !released_with_patch {
		FinalChildren::default()
	} else {
		let (before, special) = match &snapshot {
			Some(snapshot) => {
				let pending_patch = uninstalled_patch(&layer)?;
				effective_work_with(blobs.as_ref(), tx, tenant, snapshot, pending_patch.as_ref())
					.await?
			}
			None if released_with_patch => {
				recovered_work_with(blobs.as_ref(), tx, tenant, &layer, &ancestor).await?
			}
			None => (ancestor.clone(), BTreeSet::new()),
		};
		let mut after = before.clone();
		let conflicts = if waiting.is_empty() {
			Vec::new()
		} else {
			let folded = stint::children_with(
				blobs.as_ref(),
				tx,
				tenant,
				waiting,
				&mut after,
				&special,
				true,
			)
			.await?;
			for notice in folded.notices {
				report.push_str("\n\n");
				report.push_str(&notice);
			}
			folded.conflicts
		};
		let baseline = if snapshot.is_some() {
			before
		} else {
			ancestor.clone()
		};
		FinalChildren::from_views(baseline, &after, conflicts)
	};
	let accepted = publish_with(
		blobs.as_ref(),
		tx,
		task,
		&mut layer,
		snapshot.as_ref(),
		&ancestor,
		&final_children,
		message,
		report,
	)
	.await?;
	final_children::retain(final_children, blobs.as_ref(), tx, &mut layer, &accepted).await?;
	// A Layer row a Pod row still names stays; the machines release it.
	if !had_pod && layer.retained_version_id.is_none() && layer.result_version_id.is_none() {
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
	bases::collect_versions(&mut **tx, space).await?;
	Ok(())
}

pub(super) async fn request_copy_if_needed(tx: &mut Transaction, layer: &TaskLayer) -> Result<()> {
	lifecycle::apply(
		tx,
		layer.id,
		&Event::CopyNeeded { id: Uuid::new_v4() },
		Utc::now(),
	)
	.await?;
	Ok(())
}

type ChildBase = std::result::Result<
	(
		SpaceAncestor,
		SpaceBaseVersion,
		Option<SpaceBaseVersion>,
		Option<String>,
	),
	PlacementWait,
>;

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
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let blobs = locked.blob_arc()?;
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
			return snapshot_of(locked, tenant, space, source, base, true).await;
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
				if let Some(version) =
					recovered_version_with(blobs.as_ref(), tx, tenant, space, &layer).await?
				{
					let inherited = match layer.inherited_version_id {
						Some(id) => Some(stint::version(tx, id).await?),
						None => None,
					};
					return Ok(Ok((
						SpaceAncestor::of(&layer),
						version,
						inherited,
						Some("This retry continues from the previous attempt's saved tree; its Task Layer volume was released.".into()),
					)));
				}
			}
			return Ok(Ok((
				current,
				base,
				None,
				Some(format!(
					"The previous attempt's Task {predecessor} has no Task Layer left; this retry starts from an empty base."
				)),
			)));
		}
		RetrySource::Layer(found) => {
			let (_, layer) = *found;
			inspection::require_complete(&layer)?;
			let space_ancestor = SpaceAncestor::of(&layer);
			if let Some(snapshot) = Snapshot::saved_of(blobs.clone(), &mut **tx, &layer).await? {
				let (work, inherited) =
					capture_parent_with(blobs.as_ref(), tx, tenant, &snapshot).await?;
				let version = bases::version_with(
					blobs.as_ref(),
					tx,
					tenant,
					space,
					&SpaceBaseManifest::new(work)?,
					false,
				)
				.await?;
				return Ok(Ok((
					space_ancestor,
					version,
					Some(inherited),
					Some("This Task continues from the previous attempt's Task Layer.".into()),
				)));
			}
			if layer.has_volume && layer.claim_uid.is_some() && !layer.discarded && !layer.lost {
				request_copy_if_needed(tx, &layer).await?;
				return Ok(Err(PlacementWait::Checkpoint));
			}
			if let Some(version) =
				recovered_version_with(blobs.as_ref(), tx, tenant, space, &layer).await?
			{
				return Ok(Ok((
					space_ancestor,
					version,
					None,
					Some("The previous attempt's Task Layer could not be read, so this retry continues from its last verified checkpoint.".into()),
				)));
			}
			return Ok(Ok((
				current,
				base,
				None,
				Some("The previous attempt's Task Layer could not be read and has no verified checkpoint; this retry starts from an empty base.".into()),
			)));
		}
	}
	// A retried/reopened child Participant whose predecessor's Pod was released
	// records `layer_source(task)` via `hand_over`. Continue from that tree
	// instead of resetting to the parent Item Task's initial base.
	if let Some(source) = super::layer_source(tx, task).await? {
		return snapshot_of(locked, tenant, space, source, base, true).await;
	}
	// A host-owned Item Task never acquires a Pod. Under the Space lock,
	// materialize its base once, so later reviewers see the same input even
	// if the submitter has changed files since the first Reader started.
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
			match snapshot_of(locked, tenant, space, source, base, true).await? {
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
	snapshot_of(locked, tenant, space, parent, base, false).await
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
		crate::database::lock_order::LockKey::Uuid(id)
	} else {
		crate::database::lock_order::LockKey::All
	};
	query.order_by("id", reinhardt::query::Order::Asc);
	Ok(crate::database::lock_order::queries::query_all_models(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		vec![key],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
		Some("id"),
	)
	.await?
	.pop())
}

/// A detached version holding `source`'s Layer at this moment, over the Space
/// ancestor that Layer started from. Without a Layer for `source` the new Layer
/// starts from `base`. A Work Queue item (`announce`) says where its tree came
/// from, so an item that starts empty because its enqueuer had no Layer knows it.
async fn snapshot_of(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	source: Uuid,
	base: SpaceBaseVersion,
	announce: bool,
) -> Result<ChildBase> {
	let blobs = locked.blob_arc()?;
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
	if let (Some(_), Some(source_layer)) = (id, layer.as_ref()) {
		let unfolded_copy = !source_layer.has_volume
			&& source_layer.result_version_id.is_none()
			&& source_layer.retained_version_id.is_none();
		if source_layer.has_volume || unfolded_copy {
			if let Some(snapshot) =
				Snapshot::saved_of(blobs.clone(), &mut **tx, source_layer).await?
			{
				let space_ancestor = SpaceAncestor::of(source_layer);
				let (work, inherited) =
					capture_parent_with(blobs.as_ref(), tx, tenant, &snapshot).await?;
				return Ok(Ok((
					space_ancestor,
					bases::version_with(
						blobs.as_ref(),
						tx,
						tenant,
						space,
						&SpaceBaseManifest::new(work)?,
						false,
					)
					.await?,
					Some(inherited),
					announce.then(|| {
						format!("This item starts from a snapshot of Task {source}'s Task Layer.")
					}),
				)));
			}
			if source_layer.has_volume && source_layer.claim_uid.is_some() && !source_layer.lost {
				request_copy_if_needed(tx, source_layer).await?;
				return Ok(Err(PlacementWait::Checkpoint));
			}
		}
	}
	// A released Layer (#1384 decision 6) or a volume that has not claimed a
	// mount yet is read from its stored tree.
	if let Some(layer) = layer {
		let recovered = recovered_version_with(blobs.as_ref(), tx, tenant, space, &layer).await?;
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
				Some(format!(
					"This Task starts from the saved tree of Task {source}, whose Task Layer volume was released."
				)),
			)));
		}
	}
	Ok(Ok((
		SpaceAncestor::current(tx, &base).await?,
		base,
		None,
		announce.then(|| {
			format!(
				"The Task {source} this Task starts from has no Task Layer, so it starts from the Space Base."
			)
		}),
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
	use reinhardt::query::{
		Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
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

async fn apply_patch_manifest_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	manifest: &Files,
	work: &mut Files,
) -> Result<bool> {
	let mut patched = false;
	if let Some(paths) = manifest.get("paths.json") {
		let changes: BTreeMap<String, Option<String>> =
			serde_json::from_slice(&blob_with(blobs, tenant, *paths, MAX_BYTES).await?)?;
		for (path, digest) in changes {
			patched = true;
			match digest {
				Some(digest) => {
					work.insert(
						path,
						digest.parse().map_err(|_| {
							Error::Invalid("invalid Task Layer patch digest".into())
						})?,
					);
				}
				None => {
					work.remove(&path);
				}
			}
		}
	}
	Ok(patched)
}

pub(super) async fn apply_saved_patch_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
	mut work: Files,
) -> Result<(Files, bool)> {
	let mut patched = false;
	if let Some(id) = layer.patch_version_id {
		let patch = stint::version(tx, id).await?;
		let manifest =
			load_base_with(blobs, tenant, &patch.digest, patch.manifest_bytes as u64).await?;
		patched = apply_patch_manifest_with(blobs, tenant, &manifest, &mut work).await?;
	}
	Ok((work, patched))
}

pub(super) async fn recovered_work(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
	ancestor: &Files,
) -> Result<(Files, BTreeSet<String>)> {
	let blobs = store.capabilities.blob_store().await?;
	recovered_work_with(blobs.as_ref(), tx, tenant, layer, ancestor).await
}

pub(super) async fn recovered_work_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
	ancestor: &Files,
) -> Result<(Files, BTreeSet<String>)> {
	let (work, _) = apply_saved_patch_with(blobs, tx, tenant, layer, ancestor.clone()).await?;
	let mut special = BTreeSet::new();
	if let Some(id) = layer.inherited_version_id {
		let inherited = stint::version(tx, id).await?;
		let manifest = load_base_with(
			blobs,
			tenant,
			&inherited.digest,
			inherited.manifest_bytes as u64,
		)
		.await?;
		if let Some(layout) = manifest.get("layout.json") {
			let meta: BTreeMap<String, serde_json::Value> =
				serde_json::from_slice(&blob_with(blobs, tenant, *layout, MAX_BYTES).await?)?;
			for (path, item) in meta {
				if let Some(p) = work_path(&path)
					&& matches!(
						item["kind"].as_str(),
						Some("opaque" | "symlink" | "fifo" | "deleted")
					) {
					special.insert(p.to_owned());
				}
			}
		}
	}
	Ok((work, special))
}

/// The predecessor's last verified tree: its folded result, a retained result,
/// or its base with the latest observed patch applied. `None` when it never
/// wrote anything verifiable.
pub(super) async fn recovered_version(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	layer: &TaskLayer,
) -> Result<Option<SpaceBaseVersion>> {
	let blobs = store.capabilities.blob_store().await?;
	// Stow keeps the upper in the selected checkpoint, without folding it
	// into the base or installing a patch. Read exactly what resume restores.
	if layer.state == LayerState::Stowed.as_str()
		&& layer.restore.is_some()
		&& let Some(snapshot) = Snapshot::saved_of(blobs.clone(), &mut **tx, layer).await?
	{
		let (work, _) = effective_work_with(
			blobs.as_ref(),
			tx,
			tenant,
			&snapshot,
			snapshot.binding.patch.as_ref(),
		)
		.await?;
		return Ok(Some(
			bases::version_with(
				blobs.as_ref(),
				tx,
				tenant,
				space,
				&SpaceBaseManifest::new(work)?,
				false,
			)
			.await?,
		));
	}
	recovered_version_with(blobs.as_ref(), tx, tenant, space, layer).await
}

pub(super) async fn recovered_version_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	layer: &TaskLayer,
) -> Result<Option<SpaceBaseVersion>> {
	if let Some(id) = layer.result_version_id.or(layer.retained_version_id) {
		return Ok(Some(stint::version(tx, id).await?));
	}
	let lower = stint::version(tx, layer.base_version_id).await?;
	let base_files =
		load_base_with(blobs, tenant, &lower.digest, lower.manifest_bytes as u64).await?;
	let (work, patched) = apply_saved_patch_with(blobs, tx, tenant, layer, base_files).await?;
	if work.is_empty() && !patched {
		return Ok(None);
	}
	Ok(Some(
		bases::version_with(
			blobs,
			tx,
			tenant,
			space,
			&SpaceBaseManifest::new(work)?,
			false,
		)
		.await?,
	))
}

pub(super) struct AcquiredBlob {
	pub digest: Digest,
	pub size: u64,
	pub file: std::fs::File,
}

pub(super) struct AcquiredRelease {
	pub work: Files,
	pub layout: BTreeMap<String, serde_json::Value>,
	pub files: std::collections::HashMap<Digest, AcquiredBlob>,
}

async fn load_initial_release_state_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	binding: &TaskPlacement,
) -> Result<(Files, BTreeMap<String, serde_json::Value>)> {
	let work = load_base_with(
		blobs,
		tenant,
		&binding.base_manifest,
		binding.manifest_bytes,
	)
	.await?;
	let mut layout = BTreeMap::new();
	if let Some(inherited) = &binding.inherited {
		let members =
			load_base_with(blobs, tenant, &inherited.digest, inherited.manifest_bytes).await?;
		let id = members
			.get("layout.json")
			.ok_or_else(|| Error::Invalid("missing child snapshot layout".into()))?;
		layout = serde_json::from_slice(&blob_with(blobs, tenant, *id, MAX_BYTES).await?)?;
	}
	Ok((work, layout))
}

async fn apply_uninstalled_patch_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	patch: &aidash_application::scratch::space_base::LayerPatch,
	work: &mut Files,
	layout: &mut BTreeMap<String, serde_json::Value>,
) -> Result<()> {
	let manifest = load_base_with(blobs, tenant, &patch.digest, patch.manifest_bytes).await?;
	let Some(paths_digest) = manifest.get("paths.json") else {
		return Ok(());
	};
	let changes: BTreeMap<String, Option<String>> =
		serde_json::from_slice(&blob_with(blobs, tenant, *paths_digest, MAX_BYTES).await?)?;
	for (path, digest) in changes {
		let work_key = format!("work/{path}");
		match digest {
			Some(digest) => {
				let parsed: Digest = digest
					.parse()
					.map_err(|_| Error::Invalid("invalid Task Layer patch digest".into()))?;
				work.insert(path, parsed);
				let entry = layout
					.entry(work_key)
					.or_insert_with(|| serde_json::json!({"kind": "file"}));
				entry["kind"] = serde_json::json!("file");
				entry["digest"] = serde_json::json!(parsed.to_string());
			}
			None => {
				work.remove(&path);
				layout.insert(work_key, serde_json::json!({"kind": "deleted"}));
			}
		}
	}
	Ok(())
}

fn finish_layout_member(
	p: &str,
	member_entry: Entry,
	mut meta: serde_json::Value,
	file_digest: Option<Digest>,
	work: &mut Files,
	layout: &mut BTreeMap<String, serde_json::Value>,
) -> Result<()> {
	let kind = match member_entry {
		Entry::File { .. } => {
			let d = file_digest.ok_or(Error::Forbidden)?;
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
		Entry::Directory => "directory",
		Entry::Opaque => "opaque",
		Entry::Deleted => "deleted",
		Entry::Unsupported if meta["symlink"].is_string() => "symlink",
		Entry::Unsupported if meta["fifo"] == true => "fifo",
		Entry::Unsupported => {
			return Err(Error::Conflict(format!(
				"Child snapshot cannot represent {p}"
			)));
		}
	};
	meta["kind"] = serde_json::json!(kind);
	layout.insert(p.to_owned(), meta);
	Ok(())
}

pub(super) fn uninstalled_patch(
	layer: &TaskLayer,
) -> Result<Option<aidash_application::scratch::space_base::LayerPatch>> {
	let Some(patch) = layer.boot_patch.as_ref() else {
		return Ok(None);
	};
	if patch.0["installed"] == true {
		return Ok(None);
	}
	serde_json::from_value(patch.0.clone())
		.map(Some)
		.map_err(Into::into)
}

/// Acquire a Task Layer release archive from the Runner without holding any
/// database transactions or advisory locks.
pub(super) async fn acquire_release_from_snapshot_with(
	blobs: &dyn BlobStore,
	tenant: &str,
	snapshot: &SavedSnapshot,
	uninstalled_patch: Option<&aidash_application::scratch::space_base::LayerPatch>,
) -> Result<AcquiredRelease> {
	let (mut work, mut layout) =
		load_initial_release_state_with(blobs, tenant, &snapshot.binding).await?;
	let members = snapshot.members_for_release().await?;
	if !members.keys().any(|p| p.starts_with("work/"))
		&& let Some(patch) = uninstalled_patch
	{
		apply_uninstalled_patch_with(blobs, tenant, patch, &mut work, &mut layout).await?;
	}
	let entries: BTreeMap<_, _> = members.iter().map(|(p, m)| (p.clone(), m.entry)).collect();
	layout.retain(|p, _| !hidden(&entries, p) && !entries.contains_key(p));
	work.retain(|p, _| {
		let key = format!("work/{p}");
		!hidden(&entries, &key) && !entries.contains_key(&key)
	});
	let mut files = std::collections::HashMap::new();
	for (p, member) in members {
		aidash_domain::registry::rules::validate_path(&p)?;
		let file_digest = if let Entry::File { offset, size } = member.entry {
			let (d, f) = snapshot.file(offset, size).await?;
			let std_file = f.into_std().await;
			files.entry(d).or_insert(AcquiredBlob {
				digest: d,
				size,
				file: std_file,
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
		files,
	})
}

/// Persist an already-acquired release snapshot into durable storage in a short
/// transaction without holding Space locks or making Runner calls.
pub(super) async fn persist_acquired_release_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	acquired: AcquiredRelease,
) -> Result<(Files, SpaceBaseVersion)> {
	use std::io::{Seek as _, SeekFrom};
	for (_, mut blob_item) in acquired.files {
		blob_item.file.seek(SeekFrom::Start(0))?;
		let file = tokio::fs::File::from_std(blob_item.file);
		bases::store_content_with(
			blobs,
			tx,
			tenant,
			blob_item.digest,
			blob_item.size,
			Box::pin(file),
		)
		.await?;
	}
	let mut objects = Files::new();
	for member in acquired.layout.values() {
		if let Some(d) = member["digest"].as_str() {
			objects.insert(
				format!("files/{d}"),
				d.parse()
					.map_err(|_| Error::Invalid("invalid inherited blob digest".into()))?,
			);
		}
	}
	let bytes = serde_json::to_vec(&acquired.layout)?;
	let d = Digest::from_bytes(Sha256::digest(&bytes).into());
	bases::store_content_with(
		blobs,
		tx,
		tenant,
		d,
		bytes.len() as u64,
		Box::pin(Cursor::new(bytes)),
	)
	.await?;
	objects.insert("layout.json".into(), d);
	let inherited = bases::version_with(
		blobs,
		tx,
		tenant,
		space,
		&SpaceBaseManifest::new(objects)?,
		false,
	)
	.await?;
	Ok((acquired.work, inherited))
}

fn uncompressed_restore_bytes(
	base: &Files,
	layout: &BTreeMap<String, serde_json::Value>,
	patch_paths: Option<&BTreeMap<String, Option<String>>>,
	sizes: &std::collections::HashMap<Digest, u64>,
) -> Result<i64> {
	let mut total = 0u64;
	if let Some(paths) = patch_paths {
		for digest in paths.values().flatten() {
			let d: Digest = digest
				.parse()
				.map_err(|_| Error::Invalid("invalid patch digest".into()))?;
			let size = sizes
				.get(&d)
				.copied()
				.ok_or_else(|| Error::NotFound(format!("missing patch object {d} size")))?;
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
		}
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
			if patch_paths.is_some_and(|paths| paths.contains_key(rel)) {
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

/// Compute the uncompressed restore size in bytes for a released or ended Layer.
/// Returns `None` when no durable size information is available.
pub(crate) async fn compute_restore_bytes_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
) -> Result<Option<i64>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	if layer.inherited_version_id.is_some() || layer.patch_version_id.is_some() {
		let base_row = stint::version(tx, layer.base_version_id).await?;
		let base_digest: Digest = base_row
			.digest
			.parse()
			.map_err(|_| Error::Invalid("invalid base manifest digest".into()))?;
		let Ok(base_manifest) = aidash_application::scratch::space_base::read_manifest(
			blobs,
			tenant,
			base_digest,
			base_row.manifest_bytes as u64,
		)
		.await
		else {
			return Ok(None);
		};
		let base_files: Files = base_manifest
			.files()
			.map(|(p, d)| (p.to_owned(), d))
			.collect();
		let mut needed: std::collections::HashSet<Digest> = base_files.values().copied().collect();

		let layout = if let Some(inherited_id) = layer.inherited_version_id {
			let inherited_row = stint::version(tx, inherited_id).await?;
			let inherited_digest: Digest = inherited_row
				.digest
				.parse()
				.map_err(|_| Error::Invalid("invalid inherited manifest digest".into()))?;
			let Ok(inherited_manifest) = aidash_application::scratch::space_base::read_manifest(
				blobs,
				tenant,
				inherited_digest,
				inherited_row.manifest_bytes as u64,
			)
			.await
			else {
				return Ok(None);
			};
			let inherited_files: Files = inherited_manifest
				.files()
				.map(|(p, d)| (p.to_owned(), d))
				.collect();
			let Some(layout_digest) = inherited_files.get("layout.json").copied() else {
				return Ok(None);
			};
			let Ok(raw) = blob_with(blobs, tenant, layout_digest, MAX_BYTES).await else {
				return Ok(None);
			};
			let layout: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&raw)?;
			for item in layout.values() {
				if item["kind"].as_str() == Some("file")
					&& let Some(d) = item["digest"].as_str().and_then(|s| s.parse().ok())
				{
					needed.insert(d);
				}
			}
			layout
		} else {
			BTreeMap::new()
		};

		let patch_paths = if let Some(patch_id) = layer.patch_version_id {
			let patch_row = stint::version(tx, patch_id).await?;
			let patch_digest: Digest = patch_row
				.digest
				.parse()
				.map_err(|_| Error::Invalid("invalid patch manifest digest".into()))?;
			let Ok(patch_manifest) = aidash_application::scratch::space_base::read_manifest(
				blobs,
				tenant,
				patch_digest,
				patch_row.manifest_bytes as u64,
			)
			.await
			else {
				return Ok(None);
			};
			let patch_files: Files = patch_manifest
				.files()
				.map(|(p, d)| (p.to_owned(), d))
				.collect();
			let Some(paths_digest) = patch_files.get("paths.json").copied() else {
				return Ok(None);
			};
			let Ok(raw) = blob_with(blobs, tenant, paths_digest, MAX_BYTES).await else {
				return Ok(None);
			};
			let paths: BTreeMap<String, Option<String>> = serde_json::from_slice(&raw)?;
			for d in paths.values().flatten() {
				if let Ok(parsed) = d.parse() {
					needed.insert(parsed);
				}
			}
			Some(paths)
		} else {
			None
		};

		let sizes = optional_blob_sizes(blobs, tx, tenant, &needed).await?;
		return uncompressed_restore_bytes(&base_files, &layout, patch_paths.as_ref(), &sizes)
			.map(Some);
	}

	if let Some(retained) = layer.retained_bytes {
		return Ok(Some(retained));
	}
	if let Some(version_id) = layer.retained_version_id.or(layer.result_version_id) {
		let row = stint::version(tx, version_id).await?;
		let digest: Digest = row
			.digest
			.parse()
			.map_err(|_| Error::Invalid("invalid version manifest digest".into()))?;
		if let Ok(manifest) = aidash_application::scratch::space_base::read_manifest(
			blobs,
			tenant,
			digest,
			row.manifest_bytes as u64,
		)
		.await
		{
			let needed: std::collections::HashSet<Digest> =
				manifest.files().map(|(_, d)| d).collect();
			let sizes = optional_blob_sizes(blobs, tx, tenant, &needed).await?;
			let mut total = 0u64;
			for (_, d) in manifest.files() {
				let Some(&sz) = sizes.get(&d) else {
					return Ok(None);
				};
				total = total
					.checked_add(sz)
					.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
			}
			return i64::try_from(total)
				.map(Some)
				.map_err(|_| Error::Invalid("restore size overflow".into()));
		}
		return Ok(None);
	}

	let checkpoint_digest = if let Some(d) = layer.stint_delta.as_deref() {
		d.parse::<Digest>().ok()
	} else {
		crate::database::native::query_scalar::<Option<String>>(
			&Query::select()
				.column("digest")
				.from("execution_layer_checkpoints")
				.and_where(Expr::col("layer_id").eq(Expr::value(layer.id)))
				.and_where(Expr::col("state").eq("saved"))
				.order_by("ended_at", Order::Desc)
				.order_by("id", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.flatten()
		.and_then(|s| s.parse::<Digest>().ok())
	};
	if let Some(digest) = checkpoint_digest {
		if let Ok((tar_len, tar_file)) =
			snapshot::download_verified_blob(blobs, tenant, digest).await
		{
			let bytes = snapshot::tar_uncompressed_bytes(&tar_file, tar_len)?;
			return i64::try_from(bytes)
				.map(Some)
				.map_err(|_| Error::Invalid("restore size overflow".into()));
		}
		let size = crate::database::native::query_scalar::<i64>(
			&Query::select()
				.column("size")
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("digest").eq(digest.to_string()))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		return Ok(size);
	}

	if layer.last_stint_id.is_none() {
		let has_checkpoint = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("execution_layer_checkpoints")
				.and_where(Expr::col("layer_id").eq(Expr::value(layer.id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.is_some();
		if !has_checkpoint {
			return Ok(Some(0));
		}
	}
	Ok(None)
}

async fn optional_blob_sizes(
	blobs: &dyn aidash_application::ports::blob_store::BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	digests: &std::collections::HashSet<Digest>,
) -> Result<std::collections::HashMap<Digest, u64>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let keys: Vec<String> = digests.iter().map(ToString::to_string).collect();
	let mut sizes = std::collections::HashMap::new();
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(
			&Query::select()
				.columns(["digest", "size"])
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("digest").is_in(batch.iter().cloned()))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for row in rows {
			let hash: String = row.try_get("digest")?;
			let size: i64 = row.try_get("size")?;
			if size >= 0
				&& let Ok(parsed) = hash.parse()
			{
				sizes.insert(parsed, size as u64);
			}
		}
	}
	for &digest in digests {
		if !sizes.contains_key(&digest)
			&& let Ok(size) = snapshot::stream_verified_blob(blobs, tenant, digest).await
		{
			sizes.insert(digest, size);
		}
	}
	Ok(sizes)
}

async fn capture_parent_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	snapshot: &SavedSnapshot,
) -> Result<(Files, SpaceBaseVersion)> {
	let acquired = acquire_release_from_snapshot_with(blobs, tenant, snapshot, None).await?;
	persist_acquired_release_with(
		blobs,
		tx,
		tenant,
		snapshot.binding.scratch_space_id,
		acquired,
	)
	.await
}

pub(super) async fn effective_work_with(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	snapshot: &SavedSnapshot,
	uninstalled_patch: Option<&aidash_application::scratch::space_base::LayerPatch>,
) -> Result<(Files, std::collections::BTreeSet<String>)> {
	let binding = &snapshot.binding;
	let mut files = load_base_with(
		blobs,
		tenant,
		&binding.base_manifest,
		binding.manifest_bytes,
	)
	.await?;
	let entries: BTreeMap<_, _> = snapshot
		.entries()
		.await?
		.into_iter()
		.filter_map(|(p, e)| work_path(&p).map(|p| (p.to_owned(), e)))
		.collect();
	if !entries.keys().any(|p| !p.is_empty())
		&& let Some(patch) = uninstalled_patch
	{
		let manifest = load_base_with(blobs, tenant, &patch.digest, patch.manifest_bytes).await?;
		apply_patch_manifest_with(blobs, tenant, &manifest, &mut files).await?;
	}
	let mut special = std::collections::BTreeSet::new();
	if let Some(inherited) = &binding.inherited {
		let manifest =
			load_base_with(blobs, tenant, &inherited.digest, inherited.manifest_bytes).await?;
		let layout = manifest
			.get("layout.json")
			.ok_or_else(|| Error::Invalid("missing child snapshot layout".into()))?;
		let meta: BTreeMap<String, serde_json::Value> =
			serde_json::from_slice(&blob_with(blobs, tenant, *layout, MAX_BYTES).await?)?;
		for (path, item) in meta {
			if let Some(p) = work_path(&path)
				&& !entries.contains_key(p)
				&& !hidden(&entries, p)
				&& matches!(
					item["kind"].as_str(),
					Some("opaque" | "symlink" | "fifo" | "deleted")
				) {
				special.insert(p.to_owned());
			}
		}
	}
	special.extend(
		entries
			.iter()
			.filter(|(_, e)| matches!(e, Entry::Unsupported | Entry::Opaque | Entry::Deleted))
			.map(|(p, _)| p.clone()),
	);
	files.retain(|p, _| !hidden(&entries, p) && !entries.contains_key(p));
	for (p, entry) in entries {
		if let Entry::File { offset, size } = entry {
			aidash_domain::registry::rules::validate_path(&p)?;
			let (digest, input) = snapshot.file(offset, size).await?;
			bases::store_content_with(blobs, tx, tenant, digest, size, Box::pin(input)).await?;
			files.insert(p, digest);
		}
	}
	Ok((files, special))
}

async fn remote_with(
	deployment: &aidash_domain::nodes::DeploymentId,
	tx: &mut Transaction,
	task: Uuid,
) -> Result<bool> {
	use reinhardt::query::{
		Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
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
			offset: 0,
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
