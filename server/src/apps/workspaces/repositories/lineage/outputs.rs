//! What an attempt makes, recorded in the transaction that commits it (ADR 0253
//! Section 3).
//!
//! Every ID follows from the producing attempt and the place, so a replayed
//! commit finds its own rows and a Node and its Home name the same Deliverable.

use super::{
	KIND_BINDING, KIND_CONFIRMED_RESULT, KIND_DERIVATION, KIND_PRODUCED, LineageEvent,
	append_events_in, consumer_keys_in, load_graph_in, owning_root_task_id_of_thread_in,
};
use crate::{
	Result,
	apps::execution::repositories::settlement::terminal::attempt_in,
	database::{native, query_as},
};
use aidash_domain::{
	Message, Task,
	deliverable::{Completion, OutsideVersion},
	settlement::{
		AttemptId, ConfirmedResult, DeliverableBinding, DeliverableId, DeliverableKind,
		LineageGraph, ProducedDeliverable, Sha256Digest,
	},
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Where one output was committed.
#[derive(Debug, Clone)]
pub(crate) enum Place {
	Drive {
		drive_id: Uuid,
		version: i64,
		path: String,
	},
	/// A file the Task changed in its Task Layer. Its parent folds it later.
	TaskLayer {
		path: String,
	},
	/// As a [`Self::TaskLayer`] file, of a Task that folds into the Space Base.
	SpaceBase {
		space_id: Uuid,
		path: String,
	},
	Attachment {
		thread_id: Uuid,
		attachment_id: Uuid,
	},
	Outside(OutsideVersion),
}

#[derive(Debug, Clone)]
pub(crate) struct Output {
	pub place: Place,
	/// Absent only for what Aidash does not hold itself.
	pub digest: Option<String>,
	pub bytes: Option<u64>,
}

impl Output {
	fn id(&self, attempt: AttemptId) -> Result<DeliverableId> {
		let digest = self.digest.as_deref().unwrap_or_default();
		let locator = match &self.place {
			Place::Drive {
				drive_id,
				version,
				path,
			} => format!("drive:{drive_id}:{version}:{path}"),
			Place::TaskLayer { path } | Place::SpaceBase { path, .. } => {
				layer_locator(digest, path)
			}
			Place::Attachment { attachment_id, .. } => format!("attachment:{attachment_id}"),
			Place::Outside(version) => format!("outside:{}", serde_json::to_string(version)?),
		};
		Ok(DeliverableId::of_output(attempt, &locator))
	}

	fn produced(&self, attempt: AttemptId, task: Uuid) -> Result<ProducedDeliverable> {
		Ok(ProducedDeliverable::new(
			self.id(attempt)?,
			attempt,
			task.to_string(),
			match &self.place {
				Place::Drive { .. } => DeliverableKind::DriveFile,
				Place::TaskLayer { .. } | Place::SpaceBase { .. } => {
					DeliverableKind::TaskLayerOutput
				}
				Place::Attachment { .. } => DeliverableKind::ThreadAttachment,
				Place::Outside(_) => DeliverableKind::OutsideReference,
			},
			self.digest
				.as_deref()
				.map(Sha256Digest::parse)
				.transpose()?,
			self.bytes,
		)?)
	}

	/// The Deliverable a Thread Attachment already is in `graph`.
	pub(crate) fn known_in(&self, graph: &LineageGraph) -> Option<DeliverableId> {
		let Place::Attachment { attachment_id, .. } = &self.place else {
			return None;
		};
		graph.produced().keys().copied().find(|id| {
			graph.bindings_for(*id).iter().any(|binding| {
				matches!(
					binding,
					DeliverableBinding::ThreadAttachment { attachment_id: bound, .. }
						if bound == attachment_id
				)
			})
		})
	}

	/// The Deliverables of `attempt` that hold the same content of the same file
	/// at another place. One is this output itself; several are published copies
	/// that nothing tells apart.
	///
	/// A publication keeps the path below its destination, so the published path
	/// ends with the whole path in the layer. The copy that adds the fewest
	/// folders fits best, which keeps equal files of different folders apart.
	fn same_file(&self, graph: &LineageGraph, attempt: AttemptId) -> BTreeSet<DeliverableId> {
		let Some(digest) = self.digest.as_deref() else {
			return BTreeSet::new();
		};
		let layer_file = |path: &str| {
			let id = DeliverableId::of_output(attempt, &layer_locator(digest, path));
			graph.produced().contains_key(&id).then_some(id)
		};
		// A Task Layer file has no binding of its own; its ID names its path.
		let (path, commit) = match &self.place {
			Place::TaskLayer { path } | Place::SpaceBase { path, .. } => {
				if let Some(id) = layer_file(path) {
					return BTreeSet::from([id]);
				}
				(path.as_str(), None)
			}
			Place::Drive {
				drive_id,
				version,
				path,
			} => {
				let mut end = Some(path.as_str());
				while let Some(candidate) = end {
					if let Some(id) = layer_file(candidate) {
						return BTreeSet::from([id]);
					}
					end = candidate.split_once('/').map(|(_, rest)| rest);
				}
				(path.as_str(), Some((*drive_id, *version)))
			}
			Place::Attachment { .. } | Place::Outside(_) => return BTreeSet::new(),
		};
		let mut fitting: BTreeMap<usize, BTreeSet<DeliverableId>> = BTreeMap::new();
		for made in graph.produced_by(attempt) {
			if made.digest().map(Sha256Digest::as_str) != Some(digest) {
				continue;
			}
			let bindings = graph.bindings_for(made.id());
			// Two paths of one commit are two files.
			let added = bindings
				.iter()
				.map(|binding| match binding {
					DeliverableBinding::DriveVersion {
						drive_id,
						version,
						normalized_path,
						..
					} => (commit != Some((*drive_id, *version)))
						.then(|| folders_added(normalized_path, path))
						.flatten(),
					_ => None,
				})
				.min_by_key(|added| added.unwrap_or(usize::MAX))
				.flatten();
			if let Some(added) = added {
				fitting.entry(added).or_default().insert(made.id());
			}
		}
		fitting.into_values().next().unwrap_or_default()
	}

	/// The location, when the commit that made the output already fixed one.
	fn binding(&self, produced: &ProducedDeliverable) -> Option<DeliverableBinding> {
		let deliverable_id = produced.id();
		match &self.place {
			Place::Drive {
				drive_id,
				version,
				path,
			} => Some(DeliverableBinding::DriveVersion {
				deliverable_id,
				drive_id: *drive_id,
				version: *version,
				normalized_path: path.clone(),
				digest: produced.digest()?.clone(),
			}),
			Place::TaskLayer { .. } => None,
			Place::SpaceBase { space_id, path } => Some(DeliverableBinding::SpaceFile {
				deliverable_id,
				space_id: *space_id,
				path: path.clone(),
				digest: produced.digest()?.clone(),
			}),
			Place::Attachment {
				thread_id,
				attachment_id,
			} => Some(DeliverableBinding::ThreadAttachment {
				deliverable_id,
				thread_id: *thread_id,
				attachment_id: *attachment_id,
				digest: produced.digest()?.clone(),
			}),
			Place::Outside(version) => Some(DeliverableBinding::OutsideVersion {
				deliverable_id,
				version: version.clone(),
			}),
		}
	}
}

/// The locator of an item's whole result. An attempt has one.
const ITEM_RESULT: &str = "queue_item_result";

/// One file of a settled item, where its consumer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemFile {
	pub deliverable: DeliverableId,
	pub digest: Sha256Digest,
	pub place: DeliverableBinding,
}

/// Everything one settled Work Queue item handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemResult {
	pub deliverable: DeliverableId,
	pub digest: Sha256Digest,
	pub files: Vec<ItemFile>,
}

/// The digest of an item's result: its text and each file with its content. A
/// consumer that read the same files computes the same digest.
pub(crate) fn item_result_digest<'a>(
	text: &str,
	files: impl IntoIterator<Item = (DeliverableId, &'a Sha256Digest)>,
) -> Result<Sha256Digest> {
	use sha2::{Digest as _, Sha256};
	let files: BTreeMap<Uuid, &str> = files
		.into_iter()
		.map(|(id, digest)| (id.as_uuid(), digest.as_str()))
		.collect();
	let mut hasher = Sha256::new();
	hasher.update(Sha256::digest(text.as_bytes()));
	for (id, digest) in files {
		hasher.update(format!("\n{id}:{digest}"));
	}
	Ok(Sha256Digest::parse(&format!("{:x}", hasher.finalize()))?)
}

/// Record the whole result of the Item Task `item`, made from the files a
/// consumer can read. It belongs to the item's own attempt, so the settlement
/// that follows lists it.
pub(crate) async fn record_item_result_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	item: Uuid,
	attempt: AttemptId,
	text: &str,
) -> Result<()> {
	let Some(task) = local_task(&mut *tx, item).await? else {
		return Ok(());
	};
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(());
	};
	let id = DeliverableId::of_output(attempt, ITEM_RESULT);
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	if graph.produced().contains_key(&id) {
		return Ok(());
	}
	let handed = handed_over_in(&mut *tx, &graph, item).await?;
	let files = readable(&graph, handed);
	let digest = item_result_digest(
		text,
		files.iter().map(|file| (file.deliverable, &file.digest)),
	)?;
	let produced = ProducedDeliverable::new(
		id,
		attempt,
		item.to_string(),
		DeliverableKind::QueueItemResult,
		Some(digest),
		None,
	)?;
	let mut events = vec![LineageEvent::new(
		KIND_PRODUCED,
		id.as_uuid(),
		Some(id),
		&produced,
	)?];
	let mut inputs = inputs_in(&mut *tx, tenant, root, &task, &graph).await?;
	inputs.extend(files.iter().map(|file| file.deliverable));
	if !inputs.is_empty() {
		let derivation = super::DerivationPayload {
			derived: id,
			inputs,
		};
		events.push(LineageEvent::of_content(
			KIND_DERIVATION,
			Some(id),
			&derivation,
		)?);
	}
	append_events_in(tx, tenant, root, events).await
}

/// The result recorded for the Item Task `item`. `None` for an item that settled
/// before results were recorded.
pub(crate) async fn item_result_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	item: Uuid,
) -> Result<Option<ItemResult>> {
	let id = DeliverableId::of_output(AttemptId::for_queue_item(item), ITEM_RESULT);
	let Some(digest) = graph.produced().get(&id).and_then(|made| made.digest()) else {
		return Ok(None);
	};
	// The result is also derived from what the item took in, which is not its
	// own work.
	let mut workers: BTreeSet<String> = participants_of(tx, item)
		.await?
		.iter()
		.map(Uuid::to_string)
		.collect();
	workers.insert(item.to_string());
	let own = graph
		.derived_from(id)
		.filter(|id| workers.contains(graph.produced()[id].producer_task()));
	Ok(Some(ItemResult {
		deliverable: id,
		digest: digest.clone(),
		files: readable(graph, own),
	}))
}

/// The Deliverables that lie where another Run can read them. What an item left
/// in its own Task Layer was not handed over.
fn readable(graph: &LineageGraph, ids: impl IntoIterator<Item = DeliverableId>) -> Vec<ItemFile> {
	ids.into_iter()
		.filter_map(|id| {
			let place = graph.bindings_for(id).iter().find(|binding| {
				matches!(
					binding,
					DeliverableBinding::DriveVersion { .. }
						| DeliverableBinding::SpaceFile { .. }
						| DeliverableBinding::ThreadAttachment { .. }
				)
			})?;
			Some(ItemFile {
				deliverable: id,
				digest: place.digest()?.clone(),
				place: place.clone(),
			})
		})
		.collect()
}

/// How many leading folders one of the paths has more than the other, when they
/// are otherwise equal.
fn folders_added(a: &str, b: &str) -> Option<usize> {
	let (long, short) = if a.len() < b.len() { (b, a) } else { (a, b) };
	let added = long.strip_suffix(short)?;
	(added.is_empty() || added.ends_with('/')).then(|| added.matches('/').count())
}

fn layer_locator(digest: &str, path: &str) -> String {
	format!("layer:{digest}:{path}")
}

/// The Task when it lives in this database. A Drive also takes files from Runs
/// whose Task another Node holds; that Node records them.
async fn local_task(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Option<Task>> {
	query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await
}

/// Record what `task` produced on its current attempt, where each output is, and
/// what it was made from. `run` is the Run that committed it, when one did.
pub(crate) async fn record_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Option<Uuid>,
	outputs: &[Output],
) -> Result<Vec<DeliverableId>> {
	if outputs.is_empty() {
		return Ok(Vec::new());
	}
	let Some(task) = local_task(&mut *tx, task).await? else {
		return Ok(Vec::new());
	};
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(Vec::new());
	};
	let Some(attempt) = attempt_in(&mut *tx, &task, run).await?.id() else {
		return Ok(Vec::new());
	};
	let mut graph = load_graph_in(&mut *tx, tenant, root).await?;
	let inputs = inputs_in(&mut *tx, tenant, root, &task, &graph).await?;
	let folded = folded_by_path(&graph, task.id);
	let mut ids = Vec::with_capacity(outputs.len());
	let mut events = Vec::new();
	for output in outputs {
		let produced = output.produced(attempt, task.id)?;
		let id = produced.id();
		let from_children: BTreeSet<DeliverableId> = match &output.place {
			Place::TaskLayer { path } | Place::SpaceBase { path, .. } => folded
				.get(path.as_str())
				.into_iter()
				.flatten()
				.copied()
				.collect(),
			_ => BTreeSet::new(),
		};
		if graph.produced().contains_key(&id) {
			ids.push(id);
			continue;
		}
		// The same file at another place is the same Deliverable: a correction of
		// the published version then reaches whoever used it elsewhere.
		let same = output.same_file(&graph, attempt);
		if same.len() == 1
			&& let Some(known) = same.first().copied()
			&& (from_children.is_empty()
				|| graph
					.record_derivation(known, from_children.clone())
					.is_ok())
		{
			ids.push(known);
			let made = graph.produced()[&known].clone();
			if let Some(binding) = output.binding(&made)
				&& !graph.bindings_for(known).contains(&binding)
			{
				events.push(LineageEvent::of_content(
					KIND_BINDING,
					Some(known),
					&binding,
				)?);
				graph.record_binding(binding)?;
			}
			if !from_children.is_empty() {
				let derivation = super::DerivationPayload {
					derived: known,
					inputs: from_children,
				};
				events.push(LineageEvent::of_content(
					KIND_DERIVATION,
					Some(known),
					&derivation,
				)?);
			}
			continue;
		}
		ids.push(id);
		events.push(LineageEvent::new(
			KIND_PRODUCED,
			id.as_uuid(),
			Some(id),
			&produced,
		)?);
		graph.record_produced(produced.clone())?;
		if let Some(binding) = output.binding(&produced) {
			events.push(LineageEvent::of_content(KIND_BINDING, Some(id), &binding)?);
			graph.record_binding(binding)?;
		}
		let mut from = inputs.clone();
		from.extend(from_children);
		// A copy of several published files is wrong when one of them is.
		from.extend(same);
		if matches!(output.place, Place::Attachment { .. }) {
			// An attachment is a snapshot of a file the attempt may have
			// committed before.
			from.extend(
				graph
					.produced_by(attempt)
					.into_iter()
					.filter(|made| made.id() != id && made.digest() == produced.digest())
					.map(ProducedDeliverable::id),
			);
		}
		if !from.is_empty() {
			graph.record_derivation(id, from.clone())?;
			let derivation = super::DerivationPayload {
				derived: id,
				inputs: from,
			};
			events.push(LineageEvent::of_content(
				KIND_DERIVATION,
				Some(id),
				&derivation,
			)?);
		}
	}
	append_events_in(tx, tenant, root, events).await?;
	Ok(ids)
}

/// What the Task's work took in: its own pins, those of the Work Queue item it
/// works for, and those of the Task Plan entry whose team it belongs to.
async fn inputs_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root: Uuid,
	task: &Task,
	graph: &LineageGraph,
) -> Result<BTreeSet<DeliverableId>> {
	if graph.consumptions().is_empty() {
		return Ok(BTreeSet::new());
	}
	Ok(consumer_keys_in(tx, tenant, root, task)
		.await?
		.iter()
		.flat_map(|key| graph.current_inputs(key))
		.collect())
}

/// Child results by the path they were folded to in the layer of `parent`.
fn folded_by_path(graph: &LineageGraph, parent: Uuid) -> BTreeMap<String, Vec<DeliverableId>> {
	let mut folded: BTreeMap<String, Vec<DeliverableId>> = BTreeMap::new();
	for id in graph.produced().keys() {
		for binding in graph.bindings_for(*id) {
			if let DeliverableBinding::Folded {
				parent_task_id,
				path,
				..
			} = binding && *parent_task_id == parent
			{
				folded.entry(path.clone()).or_default().push(*id);
			}
		}
	}
	folded
}

/// Bind the files of `child` that its parent just folded into its own layer.
/// `digests` names the content the child had at each path.
pub(crate) async fn record_folded_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	child: Uuid,
	digests: &BTreeMap<String, String>,
) -> Result<()> {
	let Some(child) = local_task(&mut *tx, child).await? else {
		return Ok(());
	};
	let Some(parent) = child.parent_id else {
		return Ok(());
	};
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, child.thread_id).await?
	else {
		return Ok(());
	};
	let Some(attempt) = attempt_in(&mut *tx, &child, None).await?.id() else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	let mut events = Vec::new();
	for (path, digest) in digests {
		let output = Output {
			place: Place::TaskLayer { path: path.clone() },
			digest: Some(digest.clone()),
			bytes: None,
		};
		// A file the child did not change was no output of the child.
		for id in output.same_file(&graph, attempt) {
			let binding = DeliverableBinding::Folded {
				deliverable_id: id,
				parent_task_id: parent,
				thread_id: child.thread_id,
				path: path.clone(),
				digest: Sha256Digest::parse(digest)?,
			};
			events.push(LineageEvent::of_content(KIND_BINDING, Some(id), &binding)?);
		}
	}
	append_events_in(tx, tenant, root, events).await
}

/// Thread Attachments and Outside Versions of a completion. Its Drive files and
/// its Task Layer files were recorded when they were committed.
pub(crate) async fn record_completion_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Option<Uuid>,
	completion: &Completion,
) -> Result<()> {
	let mut outputs = attachments_in(&mut *tx, &completion.attachments).await?;
	outputs.extend(
		completion
			.deliverable
			.outside_versions
			.iter()
			.map(|version| Output {
				place: Place::Outside(version.clone()),
				digest: None,
				bytes: None,
			}),
	);
	record_in(tx, tenant, task, run, &outputs).await?;
	Ok(())
}

pub(crate) async fn attachments_in(
	tx: &mut dyn TransactionExecutor,
	ids: &[Uuid],
) -> Result<Vec<Output>> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	attachments_where(
		tx,
		Expr::col("id").is_in(ids.iter().copied().map(Expr::value)),
	)
	.await
}

/// The files of one Message.
pub(crate) async fn message_attachments_in(
	tx: &mut dyn TransactionExecutor,
	message: Uuid,
) -> Result<Vec<Output>> {
	attachments_where(tx, Expr::col("message_id").eq(Expr::value(message))).await
}

async fn attachments_where(
	tx: &mut dyn TransactionExecutor,
	which: reinhardt::query::SimpleExpr,
) -> Result<Vec<Output>> {
	native::query(
		&Query::select()
			.columns(["id", "thread_id", "sha256", "size_bytes"].map(Alias::new))
			.from(Alias::new("channel_attachments"))
			.and_where(which)
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| {
		Ok(Output {
			place: Place::Attachment {
				thread_id: row.try_get("thread_id")?,
				attachment_id: row.try_get("id")?,
			},
			digest: Some(row.try_get("sha256")?),
			bytes: u64::try_from(row.try_get::<i64>("size_bytes")?).ok(),
		})
	})
	.collect()
}

/// The Tasks in which the Participants of an Item Task work.
async fn participants_of(tx: &mut dyn TransactionExecutor, item: Uuid) -> Result<Vec<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("work_queue_item_task_id").eq(Expr::value(item)))
			.and_where(Expr::col("id").ne(Expr::value(item)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await
}

/// Everything `task` handed over so far on its current attempt. The work of an
/// Item Task is done by its Participants, so theirs belongs to it.
pub(crate) async fn handed_over_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	task: Uuid,
) -> Result<BTreeSet<DeliverableId>> {
	let Some(source) = local_task(&mut *tx, task).await? else {
		return Ok(BTreeSet::new());
	};
	let participants = participants_of(&mut *tx, task).await?;
	let mut attempts: Vec<AttemptId> = attempt_in(&mut *tx, &source, None)
		.await?
		.id()
		.into_iter()
		.collect();
	for participant in participants {
		if let Some(participant) = local_task(&mut *tx, participant).await? {
			attempts.extend(attempt_in(&mut *tx, &participant, None).await?.id());
		}
	}
	Ok(attempts
		.into_iter()
		.flat_map(|attempt| graph.produced_by(attempt))
		.map(ProducedDeliverable::id)
		.collect())
}

/// What `message` hands over of the work of `attempt`. A completion hands over
/// all of it. An earlier Message that carries files hands over those files, which
/// the caller resolves; one without files can only be about what existed when it
/// was written.
async fn written_about_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root: Uuid,
	graph: &LineageGraph,
	message: &Message,
	attempt: AttemptId,
) -> Result<BTreeSet<DeliverableId>> {
	let made: BTreeSet<DeliverableId> = graph
		.produced_by(attempt)
		.into_iter()
		.map(ProducedDeliverable::id)
		.collect();
	if message.completion.is_some() || made.is_empty() {
		return Ok(made);
	}
	let existed: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("deliverable_id"))
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("root_task_id").eq(Expr::value(root)))
			.and_where(Expr::col("event_kind").eq(Expr::value(KIND_PRODUCED)))
			.and_where(Expr::col("created_at").lte(Expr::value(message.created_at)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	let existed: BTreeSet<Uuid> = existed.into_iter().collect();
	Ok(made
		.into_iter()
		.filter(|id| existed.contains(&id.as_uuid()))
		.collect())
}

/// The Deliverables a Message stands for: the set fixed by its confirmation, or
/// what the attempt that wrote it handed over with it.
pub(crate) async fn handed_over_by_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	message: &Message,
) -> Result<BTreeSet<DeliverableId>> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, message.thread_id).await?
	else {
		return Ok(BTreeSet::new());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	if let Some(confirmed) = graph.confirmed_result(message.id) {
		return Ok(confirmed.deliverables.clone());
	}
	let Some((_, attempt)) = producer_in(&mut *tx, message).await? else {
		return Ok(BTreeSet::new());
	};
	if message.completion.is_none() {
		let attached = message_attachments_in(&mut *tx, message.id).await?;
		if !attached.is_empty() {
			// A file nobody recorded yet stands for the output it is a copy of.
			let made = graph.produced_by(attempt);
			return Ok(attached
				.iter()
				.flat_map(|file| match file.known_in(&graph) {
					Some(id) => vec![id],
					None => made
						.iter()
						.filter(|made| {
							made.digest().map(Sha256Digest::as_str) == file.digest.as_deref()
						})
						.map(|made| made.id())
						.collect(),
				})
				.collect());
		}
	}
	written_about_in(tx, tenant, root, &graph, message, attempt).await
}

/// Fix which Deliverables a confirmed Message hands over. The first confirmation
/// decides; a later one of the same Message changes nothing.
pub(crate) async fn confirm_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	message: &Message,
	confirmed_by: &str,
) -> Result<()> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, message.thread_id).await?
	else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	if graph.confirmed_result(message.id).is_some() {
		return Ok(());
	}
	let deliverables = match producer_in(&mut *tx, message).await? {
		Some((task, attempt)) => {
			// A Message that is no completion can carry files of its own.
			let attached = match &message.completion {
				Some(_) => Vec::new(),
				None => message_attachments_in(&mut *tx, message.id).await?,
			};
			if attached.is_empty() {
				written_about_in(&mut *tx, tenant, root, &graph, message, attempt).await?
			} else {
				let (known, new): (Vec<_>, Vec<_>) = attached
					.into_iter()
					.partition(|file| file.known_in(&graph).is_some());
				let mut ids: BTreeSet<DeliverableId> = known
					.iter()
					.filter_map(|file| file.known_in(&graph))
					.collect();
				ids.extend(record_in(&mut *tx, tenant, task, message.run_id, &new).await?);
				ids
			}
		}
		None => BTreeSet::new(),
	};
	let result = ConfirmedResult {
		message_id: message.id,
		confirmed_by: confirmed_by.to_owned(),
		deliverables,
	};
	let event = LineageEvent::new(KIND_CONFIRMED_RESULT, message.id, None, &result)?;
	append_events_in(tx, tenant, root, vec![event]).await
}

/// The Task behind a Message and the attempt that wrote it. A completion names
/// its attempt through its ID, so a later resume does not change the answer.
async fn producer_in(
	tx: &mut dyn TransactionExecutor,
	message: &Message,
) -> Result<Option<(Uuid, AttemptId)>> {
	let task = match (&message.completion, message.run_id) {
		(Some(completion), _) => Some(completion.task_id),
		(None, Some(run)) => {
			native::query_scalar(
				&Query::select()
					.column(Alias::new("task_id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
		}
		(None, None) => None,
	};
	let Some(task) = task else {
		return Ok(None);
	};
	if message.completion.is_some()
		&& let Some(run) = message.run_id
	{
		let context: Option<Value> = native::query_scalar(
			&Query::select()
				.column(Alias::new("context"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let last = context
			.and_then(|context| context["completion_attempt"].as_u64())
			.and_then(|attempt| u32::try_from(attempt).ok())
			.unwrap_or_default();
		if let Some(attempt) = (0..=last).rev().find(|attempt| {
			Completion::message_id(task, &Completion::run_key(run, *attempt)) == message.id
		}) {
			return Ok(Some((task, AttemptId::for_run(run, attempt))));
		}
	}
	let Some(row) = local_task(&mut *tx, task).await? else {
		return Ok(None);
	};
	Ok(attempt_in(tx, &row, message.run_id)
		.await?
		.id()
		.map(|attempt| (task, attempt)))
}

/// What the settlement of `attempt` lists as its output.
pub(crate) async fn manifest_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	attempt: AttemptId,
) -> Result<Vec<ProducedDeliverable>> {
	let Some(task) = local_task(&mut *tx, task).await? else {
		return Ok(Vec::new());
	};
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(Vec::new());
	};
	let graph = load_graph_in(tx, tenant, root).await?;
	Ok(graph.produced_by(attempt).into_iter().cloned().collect())
}

/// Take over the manifest another Node froze, so the Home's lineage knows the
/// Deliverables its own Tasks consume.
pub(crate) async fn adopt_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	manifest: &[ProducedDeliverable],
) -> Result<()> {
	if manifest.is_empty() {
		return Ok(());
	}
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	let inputs = inputs_in(&mut *tx, tenant, root, task, &graph).await?;
	let mut events = Vec::new();
	for produced in manifest {
		let id = produced.id();
		if graph.produced().contains_key(&id) {
			continue;
		}
		events.push(LineageEvent::new(
			KIND_PRODUCED,
			id.as_uuid(),
			Some(id),
			produced,
		)?);
		if !inputs.is_empty() {
			let derivation = super::DerivationPayload {
				derived: id,
				inputs: inputs.clone(),
			};
			events.push(LineageEvent::of_content(
				KIND_DERIVATION,
				Some(id),
				&derivation,
			)?);
		}
	}
	append_events_in(tx, tenant, root, events).await
}
