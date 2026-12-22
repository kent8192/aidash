//! What an attempt makes, recorded in the transaction that commits it (ADR 0253
//! Section 3).
//!
//! Every ID follows from the producing attempt and the place, so a replayed
//! commit finds its own rows and a Node and its Home name the same Deliverable.

use super::{
	KIND_BINDING, KIND_CONFIRMED_RESULT, KIND_DERIVATION, KIND_HANDED_OVER, KIND_PRODUCED,
	LineageEvent, append_events_in, consumer_keys_in, load_graph_in,
	owning_root_task_id_of_thread_in,
};
use crate::{
	Result,
	apps::{
		execution::repositories::settlement::terminal::attempt_in,
		workspaces::{models::ChannelAttachment, repositories::scratch},
	},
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
	/// A file of the Task's sandbox that it attached to a Thread: the file its
	/// layer or its Space Base has at `path`, at one more place.
	Sandbox {
		space_id: Option<Uuid>,
		path: String,
		thread_id: Uuid,
		attachment_id: Uuid,
	},
	/// A Thread Attachment that no Task took from its sandbox.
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
	fn outside(version: &OutsideVersion) -> Self {
		Self {
			place: Place::Outside(version.clone()),
			digest: None,
			bytes: None,
		}
	}

	fn id(&self, attempt: AttemptId) -> Result<DeliverableId> {
		let digest = self.digest.as_deref().unwrap_or_default();
		let locator = match &self.place {
			Place::Drive {
				drive_id,
				version,
				path,
			} => format!("drive:{drive_id}:{version}:{path}"),
			Place::TaskLayer { path }
			| Place::SpaceBase { path, .. }
			| Place::Sandbox { path, .. } => layer_locator(digest, path),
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
				Place::TaskLayer { .. } | Place::SpaceBase { .. } | Place::Sandbox { .. } => {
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
			Place::TaskLayer { path }
			| Place::SpaceBase { path, .. }
			| Place::Sandbox { path, .. } => {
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
		if let Some(own) = fitting.into_values().next() {
			return own;
		}
		// A file the Task did not change is the one its Space Base holds.
		let Place::Sandbox {
			space_id: Some(space),
			path,
			..
		} = &self.place
		else {
			return BTreeSet::new();
		};
		graph
			.produced()
			.keys()
			.copied()
			.filter(|id| {
				graph.bindings_for(*id).iter().any(|binding| {
					matches!(
						binding,
						DeliverableBinding::SpaceFile { space_id, path: at, digest: held, .. }
							if space_id == space && at == path && held.as_str() == digest
					)
				})
			})
			.collect()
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
			}
			| Place::Sandbox {
				thread_id,
				attachment_id,
				..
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

/// One file of a settled item and every place a consumer may read it at. A copy
/// of an attachment has its own place, and not every consumer can read each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemFile {
	pub deliverable: DeliverableId,
	pub digest: Sha256Digest,
	/// Never empty. Places that keep the bytes they were given come first.
	pub places: Vec<DeliverableBinding>,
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
			let mut places: Vec<DeliverableBinding> = graph
				.bindings_for(id)
				.iter()
				.filter(|binding| {
					matches!(
						binding,
						DeliverableBinding::DriveVersion { .. }
							| DeliverableBinding::SpaceFile { .. }
							| DeliverableBinding::ThreadAttachment { .. }
					)
				})
				.cloned()
				.collect();
			// A Space Base changes in place; the other two never do.
			places.sort_by_key(|place| matches!(place, DeliverableBinding::SpaceFile { .. }));
			Some(ItemFile {
				deliverable: id,
				digest: places.first()?.digest()?.clone(),
				places,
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
			Place::TaskLayer { path }
			| Place::SpaceBase { path, .. }
			| Place::Sandbox { path, .. } => folded
				.get(path.as_str())
				.into_iter()
				.flatten()
				.copied()
				.collect(),
			_ => BTreeSet::new(),
		};
		// The same file at another place is the same Deliverable: a correction of
		// the published version then reaches whoever used it elsewhere.
		let same = output.same_file(&graph, attempt);
		let known = if graph.produced().contains_key(&id) {
			Some(id)
		} else {
			same.first().copied().filter(|_| same.len() == 1)
		};
		let from_children: BTreeSet<DeliverableId> = match known {
			Some(known) => {
				let made_from: BTreeSet<_> = graph.derived_from(known).collect();
				from_children.difference(&made_from).copied().collect()
			}
			None => from_children,
		};
		let linked = known.is_none_or(|known| {
			from_children.is_empty()
				|| graph
					.record_derivation(known, from_children.clone())
					.is_ok()
		});
		// What was made before the child's file cannot come from it. Its own ID
		// stands; another place of it becomes an output of its own.
		if let Some(known) = known.filter(|known| linked || *known == id) {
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
			if linked && !from_children.is_empty() {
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
	// An attachment that names its Deliverable was recorded when it was made.
	let mut outputs: Vec<Output> = attached_in(&mut *tx, &completion.attachments)
		.await?
		.into_iter()
		.filter(|file| file.deliverable.is_none())
		.map(|file| file.output)
		.collect();
	let unnamed = outputs.len();
	outputs.extend(
		completion
			.deliverable
			.outside_versions
			.iter()
			.map(Output::outside),
	);
	let ids = record_in(&mut *tx, tenant, task, run, &outputs).await?;
	for (output, id) in outputs[..unnamed].iter().zip(ids) {
		if let Place::Attachment { attachment_id, .. } = &output.place {
			ChannelAttachment::set_deliverable_in(&mut *tx, *attachment_id, id).await?;
		}
	}
	Ok(())
}

/// A Thread Attachment and the Deliverable its row names.
struct Attached {
	output: Output,
	deliverable: Option<DeliverableId>,
}

impl Attached {
	/// The Deliverable this file is in `graph`.
	fn known_in(&self, graph: &LineageGraph) -> Option<DeliverableId> {
		self.deliverable
			.filter(|id| graph.produced().contains_key(id))
	}
}

async fn attached_in(tx: &mut dyn TransactionExecutor, ids: &[Uuid]) -> Result<Vec<Attached>> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	native::query(
		&Query::select()
			.columns(["id", "thread_id", "sha256", "size_bytes", "deliverable_id"].map(Alias::new))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| {
		Ok(Attached {
			output: Output {
				place: Place::Attachment {
					thread_id: row.try_get("thread_id")?,
					attachment_id: row.try_get("id")?,
				},
				digest: Some(row.try_get("sha256")?),
				bytes: u64::try_from(row.try_get::<i64>("size_bytes")?).ok(),
			},
			deliverable: row
				.try_get::<Option<Uuid>>("deliverable_id")?
				.map(DeliverableId::from_uuid),
		})
	})
	.collect()
}

/// A file a Task took from its sandbox to attach it to a Thread.
pub(crate) struct AttachedFile<'a> {
	pub task: Uuid,
	/// The Run that attached it, when it runs on this Node.
	pub run: Option<Uuid>,
	/// The path in the sandbox, which names the file apart from equal ones.
	pub path: &'a str,
	pub digest: &'a str,
	pub bytes: u64,
	pub thread: Uuid,
	pub attachment: Uuid,
}

/// Give a new Thread Attachment the Deliverable it is a copy of, while the path
/// it was taken from is known. The row keeps it, and so does every copy.
pub(crate) async fn record_attached_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	file: &AttachedFile<'_>,
) -> Result<()> {
	let Some(task) = local_task(&mut *tx, file.task).await? else {
		return Ok(());
	};
	let space_id = match scratch::thread_space_id(&mut *tx, tenant, task.thread_id).await {
		Ok(id) => Some(id),
		Err(crate::Error::NotFound(_)) => None,
		Err(error) => return Err(error),
	};
	let output = Output {
		place: Place::Sandbox {
			space_id,
			path: file.path.to_owned(),
			thread_id: file.thread,
			attachment_id: file.attachment,
		},
		digest: Some(file.digest.to_owned()),
		bytes: Some(file.bytes),
	};
	let ids = record_in(&mut *tx, tenant, task.id, file.run, &[output]).await?;
	match ids.first() {
		Some(id) => ChannelAttachment::set_deliverable_in(tx, file.attachment, *id).await,
		None => Ok(()),
	}
}

/// The Deliverables of the attachments that `task` passes on. One that no Task
/// made becomes the output of `task`, which vouches for it from now on.
pub(crate) async fn carried_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	graph: &LineageGraph,
	task: Uuid,
	attachments: &[Uuid],
) -> Result<BTreeSet<DeliverableId>> {
	let mut carried = BTreeSet::new();
	for file in attached_in(&mut *tx, attachments).await? {
		if let Some(known) = file.known_in(graph) {
			carried.insert(known);
			continue;
		}
		let Place::Attachment { attachment_id, .. } = file.output.place else {
			continue;
		};
		for id in record_in(&mut *tx, tenant, task, None, &[file.output]).await? {
			ChannelAttachment::set_deliverable_in(&mut *tx, attachment_id, id).await?;
			carried.insert(id);
		}
	}
	Ok(carried)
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

/// The Drive files of `attempt` that `text` writes out by their whole path, each
/// in the newest version the attempt committed.
fn named_in(graph: &LineageGraph, attempt: AttemptId, text: &str) -> Vec<DeliverableId> {
	let mut newest: BTreeMap<(Uuid, &str), (i64, DeliverableId)> = BTreeMap::new();
	for made in graph.produced_by(attempt) {
		for binding in graph.bindings_for(made.id()) {
			if let DeliverableBinding::DriveVersion {
				drive_id,
				version,
				normalized_path,
				..
			} = binding && names(text, normalized_path)
			{
				let known = newest
					.entry((*drive_id, normalized_path.as_str()))
					.or_insert((*version, made.id()));
				if *version > known.0 {
					*known = (*version, made.id());
				}
			}
		}
	}
	newest.into_values().map(|(_, id)| id).collect()
}

/// Whether `text` writes `path` out. A longer path or name around it is another
/// file. Text in a script without spaces may touch the path.
fn names(text: &str, path: &str) -> bool {
	let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/');
	text.match_indices(path).any(|(at, _)| {
		let before = text[..at].chars().next_back();
		let mut after = text[at + path.len()..].chars();
		let next = after.next();
		!before.is_some_and(|c| part(c) || c == '.')
			&& !next.is_some_and(|c| {
				part(c) || (c == '.' && after.next().is_some_and(|c| c.is_ascii_alphanumeric()))
			})
	})
}

/// Write down that `message` hands `deliverables` over, in the transaction that
/// creates the Message or lands its Fold. Every later reader uses this set.
async fn hand_over_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root: Uuid,
	message: Uuid,
	deliverables: impl IntoIterator<Item = DeliverableId>,
) -> Result<()> {
	let events = deliverables
		.into_iter()
		.map(|deliverable_id| {
			LineageEvent::new(
				KIND_HANDED_OVER,
				message,
				Some(deliverable_id),
				&super::HandoverPayload {
					message_id: message,
					deliverable_id,
				},
			)
		})
		.collect::<Result<Vec<_>>>()?;
	append_events_in(tx, tenant, root, events).await
}

/// Hand over the Drive files that a new Message of `run` names. Its attachments
/// follow with [`hand_over_attachments_in`]. A Message that names nothing hands
/// nothing over: what else the Run made is not its subject.
pub(crate) async fn hand_over_named_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	message: &Message,
	run: Uuid,
) -> Result<()> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, message.thread_id).await?
	else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	if graph.produced().is_empty() {
		return Ok(());
	}
	let task: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(task) = task else {
		return Ok(());
	};
	let Some(task) = local_task(&mut *tx, task).await? else {
		return Ok(());
	};
	let Some(attempt) = attempt_in(&mut *tx, &task, Some(run)).await?.id() else {
		return Ok(());
	};
	let named = named_in(&graph, attempt, &message.content);
	hand_over_in(tx, tenant, root, message.id, named).await
}

/// Hand over `attachments`, which were just linked to `message` of `thread`. A
/// copy is one more place of the Deliverable its row names. A file no Task made,
/// such as an upload of a person, is no Deliverable.
pub(crate) async fn hand_over_attachments_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	message: Uuid,
	attachments: &[Uuid],
) -> Result<()> {
	let mut files = attached_in(&mut *tx, attachments).await?;
	files.retain(|file| file.deliverable.is_some());
	if files.is_empty() {
		return Ok(());
	}
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, thread).await? else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	let mut handed = Vec::with_capacity(files.len());
	let mut events = Vec::new();
	for file in files {
		let Some(made) = file.deliverable.and_then(|id| graph.produced().get(&id)) else {
			continue;
		};
		if let Some(binding) = file.output.binding(made)
			&& !graph.bindings_for(made.id()).contains(&binding)
		{
			events.push(LineageEvent::of_content(
				KIND_BINDING,
				Some(made.id()),
				&binding,
			)?);
		}
		handed.push(made.id());
	}
	append_events_in(&mut *tx, tenant, root, events).await?;
	hand_over_in(tx, tenant, root, message, handed).await
}

/// Hand over what a Completion Message publishes: its attachments, its Drive and
/// Outside Versions and, for an Item Task, the result of the item. The Fold adds
/// the files of the Task Layer itself.
pub(crate) async fn hand_over_completion_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	attempt: AttemptId,
	completion: &Completion,
) -> Result<()> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(());
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	let mut handed: BTreeSet<DeliverableId> = attached_in(&mut *tx, &completion.attachments)
		.await?
		.iter()
		.filter_map(|file| file.known_in(&graph))
		.collect();
	for version in &completion.deliverable.outside_versions {
		handed.insert(Output::outside(version).id(attempt)?);
	}
	handed.insert(DeliverableId::of_output(attempt, ITEM_RESULT));
	handed.retain(|id| graph.produced().contains_key(id));
	let published = |binding: &DeliverableBinding| {
		matches!(
			binding,
			DeliverableBinding::DriveVersion { drive_id, version, normalized_path, .. }
				if completion.deliverable.drive_versions.iter().any(|published| {
					published.drive_id == *drive_id
						&& published.version == *version
						&& published.paths.contains(normalized_path)
				})
		)
	};
	if !completion.deliverable.drive_versions.is_empty() {
		handed.extend(
			graph
				.produced()
				.keys()
				.filter(|id| graph.bindings_for(**id).iter().any(published)),
		);
	}
	hand_over_in(tx, tenant, root, completion.message_id, handed).await
}

/// Record the files that the Fold of `task` published and hand them over with
/// its completion, which may have been written before.
pub(crate) async fn record_published_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	message: Option<Uuid>,
	files: &[Output],
) -> Result<()> {
	let ids = record_in(&mut *tx, tenant, task.id, None, files).await?;
	let Some(message) = message else {
		return Ok(());
	};
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(());
	};
	hand_over_in(tx, tenant, root, message, ids).await
}

/// The Deliverables `message` stands for, as it was written.
pub(crate) async fn handed_over_by_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	message: &Message,
) -> Result<BTreeSet<DeliverableId>> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, message.thread_id).await?
	else {
		return Ok(BTreeSet::new());
	};
	let graph = load_graph_in(tx, tenant, root).await?;
	Ok(graph.handed_over(message.id))
}

/// Record who confirmed a Message, with what it handed over until then. The
/// first confirmation counts; a later one of the same Message changes nothing.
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
	let result = ConfirmedResult {
		message_id: message.id,
		confirmed_by: confirmed_by.to_owned(),
		deliverables: graph.handed_over(message.id),
	};
	let event = LineageEvent::new(KIND_CONFIRMED_RESULT, message.id, None, &result)?;
	append_events_in(tx, tenant, root, vec![event]).await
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
