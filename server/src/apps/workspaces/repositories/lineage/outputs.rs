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
		workspaces::models::ChannelAttachment,
	},
	database::{native, query_as},
};
use aidash_domain::{
	Message, Task,
	deliverable::{Completion, DriveVersionRef, OutsideVersion},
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

/// A Space Base as a Task Layer took it: with the files that Folds had published up
/// to a position in the lineage log.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct SpaceBaseAt {
	pub space_id: Uuid,
	pub seq: i64,
}

/// The file a Drive file was published from. The publisher names it; nothing is
/// worked out from similar paths or equal content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
	/// A file of the Task's sandbox, with the content it had when it was staged.
	Sandbox {
		path: String,
		digest: String,
		bytes: Option<u64>,
		/// As in [`Place::Sandbox`].
		unchanged_in: Option<SpaceBaseAt>,
	},
	/// A Thread Attachment. Its row names its Deliverable.
	Attachment(Uuid),
}

/// Where one output was committed.
#[derive(Debug, Clone)]
pub(crate) enum Place {
	Drive {
		drive_id: Uuid,
		version: i64,
		path: String,
		/// Absent when the publisher read the content from no file it can name.
		source: Option<Source>,
	},
	/// A file the Task changed in its Task Layer. Its parent folds it later.
	TaskLayer {
		path: String,
	},
	/// As a [`Self::TaskLayer`] file, of a Task that folds into the Space Base.
	SpaceBase {
		space_id: Uuid,
		path: String,
		/// As in [`Self::Sandbox`], when the Task wrote the content that was there.
		unchanged_in: Option<SpaceBaseAt>,
	},
	/// A file of the Task's sandbox: the one its layer or its Space Base has at
	/// `path`. `attached` is the Thread and the Attachment it was copied to.
	Sandbox {
		path: String,
		attached: Option<(Uuid, Uuid)>,
		/// The Space Base the Task started from, when its own layer left the file as
		/// it is there. The host compares the two; equal content of any other time
		/// is another file.
		unchanged_in: Option<SpaceBaseAt>,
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
	pub(crate) fn outside(version: &OutsideVersion) -> Self {
		Self {
			place: Place::Outside(version.clone()),
			digest: None,
			bytes: None,
		}
	}

	/// The path in the Task's sandbox of the file this output is. A Drive file
	/// that a merge gave other content is another file than its source.
	fn sandbox_path(&self) -> Option<&str> {
		match &self.place {
			Place::TaskLayer { path }
			| Place::SpaceBase { path, .. }
			| Place::Sandbox { path, .. } => Some(path),
			Place::Drive {
				source: Some(Source::Sandbox { path, digest, .. }),
				..
			} if self.digest.as_ref() == Some(digest) => Some(path),
			Place::Drive { .. } | Place::Attachment { .. } | Place::Outside(_) => None,
		}
	}

	/// The Space Base this file still is the file of, and its path there.
	fn unchanged_in(&self) -> Option<(SpaceBaseAt, &str)> {
		let base = match &self.place {
			Place::SpaceBase { unchanged_in, .. }
			| Place::Sandbox { unchanged_in, .. }
			| Place::Drive {
				source: Some(Source::Sandbox { unchanged_in, .. }),
				..
			} => (*unchanged_in)?,
			_ => return None,
		};
		Some((base, self.sandbox_path()?))
	}

	/// The sandbox file a merge changed before this Drive file was committed.
	fn merged_from(&self) -> Option<Self> {
		match &self.place {
			Place::Drive {
				source:
					Some(Source::Sandbox {
						path,
						digest,
						bytes,
						unchanged_in,
					}),
				..
			} if self.digest.as_ref() != Some(digest) => Some(Self {
				place: Place::Sandbox {
					path: path.clone(),
					attached: None,
					unchanged_in: *unchanged_in,
				},
				digest: Some(digest.clone()),
				bytes: *bytes,
			}),
			_ => None,
		}
	}

	/// The Thread Attachment this output is a copy of.
	fn attachment(&self) -> Option<Uuid> {
		match &self.place {
			Place::Drive {
				source: Some(Source::Attachment(id)),
				..
			} => Some(*id),
			Place::Attachment { attachment_id, .. } => Some(*attachment_id),
			_ => None,
		}
	}

	fn id(&self, attempt: AttemptId) -> Result<DeliverableId> {
		let digest = self.digest.as_deref().unwrap_or_default();
		let locator = match &self.place {
			Place::TaskLayer { path }
			| Place::SpaceBase { path, .. }
			| Place::Sandbox { path, .. } => return Ok(sandbox_file_id(attempt, digest, path)),
			Place::Drive {
				drive_id,
				version,
				path,
				..
			} => match self.sandbox_path() {
				Some(path) => return Ok(sandbox_file_id(attempt, digest, path)),
				None => format!("drive:{drive_id}:{version}:{path}"),
			},
			Place::Attachment { attachment_id, .. } => format!("attachment:{attachment_id}"),
			Place::Outside(version) => format!("outside:{}", serde_json::to_string(version)?),
		};
		Ok(DeliverableId::of_output(attempt, &locator))
	}

	/// Resolve retained notes by their exact pinned version within this Task.
	/// The existing graph also covers ledgers written before note-time recording.
	fn prior_outside(&self, graph: &LineageGraph, task: Uuid) -> Option<DeliverableId> {
		let Place::Outside(version) = &self.place else {
			return None;
		};
		let task = task.to_string();
		graph
			.produced()
			.values()
			.find(|made| {
				made.producer_task()==task && graph.bindings_for(made.id()).iter().any(|binding| {
matches!(binding, DeliverableBinding::OutsideVersion { version: saved, .. } if saved == version)
})
			})
			.map(ProducedDeliverable::id)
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

	/// The location, when the commit of `attempt` already fixed one.
	fn binding(
		&self,
		produced: &ProducedDeliverable,
		attempt: AttemptId,
	) -> Option<DeliverableBinding> {
		let deliverable_id = produced.id();
		match &self.place {
			Place::Drive {
				drive_id,
				version,
				path,
				..
			} => Some(DeliverableBinding::DriveVersion {
				deliverable_id,
				published_by: attempt,
				drive_id: *drive_id,
				version: *version,
				normalized_path: path.clone(),
				digest: produced.digest()?.clone(),
			}),
			Place::TaskLayer { .. } | Place::Sandbox { attached: None, .. } => None,
			Place::SpaceBase { space_id, path, .. } => Some(DeliverableBinding::SpaceFile {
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
				attached: Some((thread_id, attachment_id)),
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
/// consumer can read, whoever made them. The result keeps that set: its digest
/// is of these files, and [`item_result`] names the same ones. It belongs to the
/// item's own attempt, so the settlement that follows lists it.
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
	for file in &files {
		events.push(handed_over(id.as_uuid(), file.deliverable)?);
	}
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

/// Deterministic DeliverableId for the combined result of a Work Queue Item Task.
pub(crate) fn item_result_id(item: Uuid) -> DeliverableId {
	DeliverableId::of_output(AttemptId::for_queue_item(item), ITEM_RESULT)
}

/// Collect any independent Deliverables produced by a Delivery Follow-up Task
/// (`task` / `run_id`), link each to `original` via an immutable `CorrectiveLink`
/// (ADR 0253 & ADR 0274), and return their `DeliverableId`s without modifying the
/// original `DeliverableId` or `Task Settlement`.
pub(crate) async fn record_follow_up_additions_in(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: &Task,
	run_id: Uuid,
	original: DeliverableId,
	defect_reason: &str,
) -> Result<BTreeSet<DeliverableId>> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut **tx, tenant, task.thread_id).await?
	else {
		return Ok(BTreeSet::new());
	};
	let graph = load_graph_in(&mut **tx, tenant, root).await?;
	let task_attempt = AttemptId::for_task(task.id, 0);
	let run_attempt = AttemptId::for_run(run_id, 0);
	let candidates: BTreeSet<DeliverableId> = graph
		.produced()
		.values()
		.filter(|p| {
			let attempt = p.producer_attempt();
			(attempt == task_attempt || attempt == run_attempt) && p.id() != original
		})
		.map(ProducedDeliverable::id)
		.collect();
	if candidates.is_empty() || !graph.produced().contains_key(&original) {
		return Ok(BTreeSet::new());
	}
	let defect = super::format_reason_or_default(defect_reason, "Delivery follow-up amendment");
	let mut validator = graph.clone();
	let mut additions = BTreeSet::new();
	for amendment in candidates {
		let link = aidash_domain::settlement::CorrectiveLink {
			original,
			amendment,
			defect: defect.clone(),
		};
		if validator.record_corrective_link(link.clone()).is_err() {
			continue;
		}
		super::record_corrective_link_in(&mut **tx, tenant, root, &link).await?;
		additions.insert(amendment);
	}
	Ok(additions)
}

/// The result recorded for the Item Task `item`, with the files it was made from.
/// `None` for an item that settled before results were recorded.
pub(crate) fn item_result(graph: &LineageGraph, item: Uuid) -> Option<ItemResult> {
	let id = item_result_id(item);
	let digest = graph.produced().get(&id)?.digest()?.clone();
	Some(ItemResult {
		deliverable: id,
		digest,
		files: readable(graph, graph.handed_over(id.as_uuid())),
	})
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

/// The Deliverable that the file at `path` in the sandbox of `attempt` is, with
/// this content. The path is part of it: equal files of two folders are two.
fn sandbox_file_id(attempt: AttemptId, digest: &str, path: &str) -> DeliverableId {
	DeliverableId::of_output(attempt, &format!("layer:{digest}:{path}"))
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
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	let copied: Vec<Uuid> = outputs.iter().filter_map(Output::attachment).collect();
	let mut recorder = Recorder {
		attempt,
		task: task.id,
		base_files: base_files_in(&mut *tx, tenant, outputs).await?,
		inputs: inputs_in(&mut *tx, tenant, root, &task, &graph).await?,
		folded: folded_by_path(&graph, task.id),
		attachments: attached_in(&mut *tx, &copied)
			.await?
			.into_iter()
			.filter_map(|file| Some((file.output.attachment()?, file.deliverable?)))
			.collect(),
		graph,
		events: Vec::new(),
	};
	let ids = outputs
		.iter()
		.map(|output| recorder.record(output))
		.collect::<Result<Vec<_>>>()?;
	append_events_in(tx, tenant, root, recorder.events).await?;
	Ok(ids)
}

/// The last file that a Fold published into `space_id`, as a position in the log.
/// Whoever holds the Space learns from it which Folds its Base rests on. Files that
/// return to a Space Base are published again, so the same version at the same
/// position means that nothing was published in between.
pub(crate) async fn last_space_file_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space_id: Uuid,
) -> Result<Option<i64>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("event_kind").eq(Expr::value(KIND_BINDING)))
			.and_where(Expr::cust("payload->>'stage'").eq(Expr::value("space_file")))
			.and_where(Expr::cust("payload->>'space_id'").eq(Expr::value(space_id.to_string())))
			.order_by(Alias::new("seq"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// The paths of `space_id` that Folds published after `seq`, or ever. A file may have
/// its old content again and still be another one.
pub(crate) async fn space_files_since(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space_id: Uuid,
	seq: Option<i64>,
) -> Result<BTreeSet<String>> {
	let mut query = Query::select();
	query
		.distinct()
		.expr(Expr::cust("payload->>'path'"))
		.from(Alias::new("workspace_deliverable_lineage_events"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("event_kind").eq(Expr::value(KIND_BINDING)))
		.and_where(Expr::cust("payload->>'stage'").eq(Expr::value("space_file")))
		.and_where(Expr::cust("payload->>'space_id'").eq(Expr::value(space_id.to_string())));
	if let Some(seq) = seq {
		query.and_where(Expr::col("seq").gt(Expr::value(seq)));
	}
	let paths: Vec<String> = native::query_scalar(&query.to_string(PostgresQueryBuilder))
		.scalar_all(tx)
		.await?;
	Ok(paths.into_iter().collect())
}

/// For each file that a Task left as its Space Base has it, the binding of the last
/// Fold that wrote its path before the Task took that Base.
async fn base_files_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	outputs: &[Output],
) -> Result<BTreeMap<(SpaceBaseAt, String), DeliverableBinding>> {
	let sources: Vec<Output> = outputs.iter().filter_map(Output::merged_from).collect();
	let mut wanted: BTreeMap<SpaceBaseAt, BTreeSet<&str>> = BTreeMap::new();
	for (base, path) in outputs
		.iter()
		.chain(&sources)
		.filter_map(Output::unchanged_in)
	{
		wanted.entry(base).or_default().insert(path);
	}
	let mut files = BTreeMap::new();
	for (base, paths) in wanted {
		let written: Vec<serde_json::Value> = native::query_scalar(
			&Query::select()
				.column(Alias::new("payload"))
				.from(Alias::new("workspace_deliverable_lineage_events"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("event_kind").eq(Expr::value(KIND_BINDING)))
				.and_where(Expr::cust("payload->>'stage'").eq(Expr::value("space_file")))
				.and_where(
					Expr::cust("payload->>'space_id'").eq(Expr::value(base.space_id.to_string())),
				)
				.and_where(Expr::cust("payload->>'path'").is_in(paths.into_iter().map(Expr::value)))
				.and_where(Expr::col("seq").lte(Expr::value(base.seq)))
				.order_by(Alias::new("seq"), reinhardt::query::Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		for binding in written {
			let binding: DeliverableBinding = serde_json::from_value(binding)?;
			if let DeliverableBinding::SpaceFile { path, .. } = &binding {
				files.insert((base, path.clone()), binding);
			}
		}
	}
	Ok(files)
}

/// The outputs of one attempt on their way into the log.
struct Recorder {
	attempt: AttemptId,
	task: Uuid,
	/// See [`base_files_in`].
	base_files: BTreeMap<(SpaceBaseAt, String), DeliverableBinding>,
	inputs: BTreeSet<DeliverableId>,
	folded: BTreeMap<String, Vec<DeliverableId>>,
	/// The Deliverables that the rows of the copied Attachments name.
	attachments: BTreeMap<Uuid, DeliverableId>,
	graph: LineageGraph,
	events: Vec<LineageEvent>,
}

impl Recorder {
	/// Record `output` and return its Deliverable. A copy of a file that has one
	/// is another place of it: a correction then reaches whoever used it there.
	fn record(&mut self, output: &Output) -> Result<DeliverableId> {
		// A merged file is made from the one the Task published.
		let source = match output.merged_from() {
			Some(source) => Some(self.record(&source)?),
			None => None,
		};
		let mut from_children: BTreeSet<DeliverableId> = output
			.sandbox_path()
			.and_then(|path| self.folded.get(path))
			.into_iter()
			.flatten()
			.copied()
			.collect();
		let id = output.id(self.attempt)?;
		let known = if self.graph.produced().contains_key(&id) {
			Some(id)
		} else if let Some(prior) = output.prior_outside(&self.graph, self.task) {
			Some(prior)
		} else if let Some(named) = self.named_by_attachment(output) {
			Some(named)
		} else if from_children.is_empty() {
			self.base_file(output)
		} else {
			None
		};
		if let Some(known) = known {
			let made = self.graph.produced()[&known].clone();
			self.bind(output, &made)?;
			let made_from: BTreeSet<_> = self.graph.derived_from(known).collect();
			from_children.retain(|child| !made_from.contains(child));
			// What was made before the child's file cannot come from it.
			if !from_children.is_empty()
				&& self
					.graph
					.record_derivation(known, from_children.clone())
					.is_ok()
			{
				self.derived(known, from_children)?;
			}
			self.hand_on(&made)?;
			return Ok(known);
		}
		let produced = output.produced(self.attempt, self.task)?;
		self.events.push(LineageEvent::new(
			KIND_PRODUCED,
			id.as_uuid(),
			Some(id),
			&produced,
		)?);
		self.graph.record_produced(produced.clone())?;
		self.bind(output, &produced)?;
		let mut from = self.inputs.clone();
		from.extend(from_children);
		from.extend(source);
		if !from.is_empty() {
			self.graph.record_derivation(id, from.clone())?;
			self.derived(id, from)?;
		}
		Ok(id)
	}

	/// The Deliverable that the row of the copied Attachment names.
	fn named_by_attachment(&self, output: &Output) -> Option<DeliverableId> {
		let named = *self.attachments.get(&output.attachment()?)?;
		let made = self.graph.produced().get(&named)?;
		(made.digest().map(Sha256Digest::as_str) == output.digest.as_deref()).then_some(named)
	}

	/// The file of the Space Base that the Task left as it was. One that another
	/// Card published is none of this log.
	fn base_file(&self, output: &Output) -> Option<DeliverableId> {
		let (base, path) = output.unchanged_in()?;
		let binding = self.base_files.get(&(base, path.to_owned()))?;
		let known = self
			.graph
			.produced()
			.contains_key(&binding.deliverable_id());
		let same = binding.digest().map(Sha256Digest::as_str) == output.digest.as_deref();
		(known && same).then(|| binding.deliverable_id())
	}

	fn bind(&mut self, output: &Output, made: &ProducedDeliverable) -> Result<()> {
		if let Some(binding) = output.binding(made, self.attempt)
			&& !self.graph.bindings_for(made.id()).contains(&binding)
		{
			self.events.push(LineageEvent::of_content(
				KIND_BINDING,
				Some(made.id()),
				&binding,
			)?);
			self.graph.record_binding(binding)?;
		}
		Ok(())
	}

	fn derived(&mut self, derived: DeliverableId, inputs: BTreeSet<DeliverableId>) -> Result<()> {
		let derivation = super::DerivationPayload { derived, inputs };
		self.events.push(LineageEvent::of_content(
			KIND_DERIVATION,
			Some(derived),
			&derivation,
		)?);
		Ok(())
	}

	/// Note that this attempt hands over a file that another one made. What it
	/// made itself names the attempt already.
	fn hand_on(&mut self, made: &ProducedDeliverable) -> Result<()> {
		let carrier = self.attempt.as_uuid();
		if made.producer_attempt() != self.attempt
			&& !self.graph.handed_over(carrier).contains(&made.id())
		{
			self.events.push(handed_over(carrier, made.id())?);
			self.graph.record_handover(carrier, made.id())?;
		}
		Ok(())
	}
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
		let id = sandbox_file_id(attempt, digest, path);
		// A file the child did not change was no output of the child.
		if !graph.produced().contains_key(&id) {
			continue;
		}
		let binding = DeliverableBinding::Folded {
			deliverable_id: id,
			parent_task_id: parent,
			thread_id: child.thread_id,
			path: path.clone(),
			digest: Sha256Digest::parse(digest)?,
		};
		events.push(LineageEvent::of_content(KIND_BINDING, Some(id), &binding)?);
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
	let files = attached_in(&mut *tx, &completion.attachments).await?;
	let outputs: Vec<Output> = files
		.iter()
		.map(|file| file.output.clone())
		.chain(
			completion
				.deliverable
				.outside_versions
				.iter()
				.map(Output::outside),
		)
		.collect();
	let ids = record_in(&mut *tx, tenant, task, run, &outputs).await?;
	for (file, id) in files.iter().zip(ids) {
		file.name_in(&mut *tx, id).await?;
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

	/// Let the row name `id`, the Deliverable the file was recorded as.
	async fn name_in(&self, tx: &mut dyn TransactionExecutor, id: DeliverableId) -> Result<()> {
		match self.output.attachment() {
			Some(attachment) if self.deliverable != Some(id) => {
				ChannelAttachment::set_deliverable_in(tx, attachment, id).await
			}
			_ => Ok(()),
		}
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
	/// As in [`Place::Sandbox`]. A file of another Node has none: its layer is there.
	pub unchanged_in: Option<SpaceBaseAt>,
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
	let output = Output {
		place: Place::Sandbox {
			path: file.path.to_owned(),
			attached: Some((file.thread, file.attachment)),
			unchanged_in: file.unchanged_in,
		},
		digest: Some(file.digest.to_owned()),
		bytes: Some(file.bytes),
	};
	let ids = record_in(&mut *tx, tenant, file.task, file.run, &[output]).await?;
	match ids.first() {
		Some(id) => ChannelAttachment::set_deliverable_in(tx, file.attachment, *id).await,
		None => Ok(()),
	}
}

/// The Deliverables of the attachments that `task` passes on, and hands over by
/// doing so. One that no Task made becomes the output of `task`, which vouches
/// for it from now on.
pub(crate) async fn carried_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	graph: &LineageGraph,
	task: Uuid,
	attachments: &[Uuid],
) -> Result<BTreeSet<DeliverableId>> {
	let mut carried = BTreeSet::new();
	for file in attached_in(&mut *tx, attachments).await? {
		carried.extend(file.known_in(graph));
		let output = std::slice::from_ref(&file.output);
		for id in record_in(&mut *tx, tenant, task, None, output).await? {
			file.name_in(&mut *tx, id).await?;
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

/// The current attempts that did the work of `task`. The work of an Item Task is
/// done by its Participants, so theirs belongs to it.
async fn attempts_of(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<Vec<AttemptId>> {
	let Some(source) = local_task(&mut *tx, task).await? else {
		return Ok(Vec::new());
	};
	let mut attempts: Vec<AttemptId> = attempt_in(&mut *tx, &source, None)
		.await?
		.id()
		.into_iter()
		.collect();
	for participant in participants_of(&mut *tx, task).await? {
		if let Some(participant) = local_task(&mut *tx, participant).await? {
			attempts.extend(attempt_in(&mut *tx, &participant, None).await?.id());
		}
	}
	Ok(attempts)
}

/// Everything `task` made so far on its current attempt.
pub(crate) async fn made_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	task: Uuid,
) -> Result<BTreeSet<DeliverableId>> {
	Ok(attempts_of(tx, task)
		.await?
		.into_iter()
		.flat_map(|attempt| graph.produced_by(attempt))
		.map(ProducedDeliverable::id)
		.collect())
}

/// The Deliverables that `attachments` and the files of `drive_versions` are,
/// whoever made them.
pub(crate) async fn published_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	attachments: &[Uuid],
	drive_versions: &[DriveVersionRef],
) -> Result<BTreeSet<DeliverableId>> {
	let mut published: BTreeSet<DeliverableId> = attached_in(tx, attachments)
		.await?
		.iter()
		.filter_map(|file| file.known_in(graph))
		.collect();
	let in_version = |binding: &DeliverableBinding| {
		matches!(
			binding,
			DeliverableBinding::DriveVersion { drive_id, version, normalized_path, .. }
				if drive_versions.iter().any(|published| {
					published.drive_id == *drive_id
						&& published.version == *version
						&& published.paths.contains(normalized_path)
				})
		)
	};
	if !drive_versions.is_empty() {
		published.extend(
			graph
				.produced()
				.keys()
				.filter(|id| graph.bindings_for(**id).iter().any(in_version)),
		);
	}
	Ok(published)
}

/// What `completion` of `task` answers for: all that the current attempt made, and
/// every file the completion publishes or attaches, whoever made it. A file of
/// another Task that the attempt only passed on in an earlier Message is left out
/// on purpose. It went to whoever that Message was for, whose own work rests on it.
/// Retained Outside Versions keep the attempt that first declared them.
pub(crate) async fn completed_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	task: Uuid,
	completion: &Completion,
) -> Result<BTreeSet<DeliverableId>> {
	let mut all = made_in(&mut *tx, graph, task).await?;
	all.extend(
		completion
			.deliverable
			.outside_versions
			.iter()
			.filter_map(|version| Output::outside(version).prior_outside(graph, task)),
	);
	all.extend(
		published_in(
			tx,
			graph,
			&completion.attachments,
			&completion.deliverable.drive_versions,
		)
		.await?,
	);
	Ok(all)
}

/// Everything `task` handed over so far on its current attempt: what it made, and
/// the files of others that it published, attached or passed on.
pub(crate) async fn handed_over_in(
	tx: &mut dyn TransactionExecutor,
	graph: &LineageGraph,
	task: Uuid,
) -> Result<BTreeSet<DeliverableId>> {
	Ok(attempts_of(tx, task)
		.await?
		.into_iter()
		.flat_map(|attempt| of_attempt(graph, attempt))
		.collect())
}

/// What `attempt` made or handed on.
fn of_attempt(graph: &LineageGraph, attempt: AttemptId) -> BTreeSet<DeliverableId> {
	let mut all = graph.handed_over(attempt.as_uuid());
	all.extend(
		graph
			.produced_by(attempt)
			.into_iter()
			.map(ProducedDeliverable::id),
	);
	all
}

/// The Drive files that `attempt` published and `text` writes out by their whole
/// path, each in the newest version of this attempt. Another one may have
/// published a file of this attempt again, or other content at the path: that is
/// not what the text is about. A path published to several Drives names none.
fn named_in(graph: &LineageGraph, attempt: AttemptId, text: &str) -> Vec<DeliverableId> {
	fn drive_files(
		graph: &LineageGraph,
		id: DeliverableId,
	) -> impl Iterator<Item = (AttemptId, Uuid, i64, &str)> {
		graph
			.bindings_for(id)
			.iter()
			.filter_map(|binding| match binding {
				DeliverableBinding::DriveVersion {
					published_by,
					drive_id,
					version,
					normalized_path,
					..
				} => Some((*published_by, *drive_id, *version, normalized_path.as_str())),
				_ => None,
			})
	}
	// The files of others count here too: a text that names one of them does not
	// name a file of this attempt whose path is a part of that one.
	let written = written_paths(
		text,
		graph
			.produced()
			.keys()
			.flat_map(|id| drive_files(graph, *id))
			.map(|(_, _, _, path)| path)
			.collect(),
	);
	let mut newest: BTreeMap<&str, BTreeMap<Uuid, (i64, DeliverableId)>> = BTreeMap::new();
	for id in graph.produced().keys().copied() {
		for (publisher, drive, version, path) in drive_files(graph, id) {
			if publisher != attempt || !written.contains(path) {
				continue;
			}
			let known = newest
				.entry(path)
				.or_default()
				.entry(drive)
				.or_insert((version, id));
			if version > known.0 {
				*known = (version, id);
			}
		}
	}
	newest
		.into_values()
		.filter(|drives| drives.len() == 1)
		.flat_map(BTreeMap::into_values)
		.map(|(_, id)| id)
		.collect()
}

/// Which of `paths` `text` writes out as a whole. An occurrence does not count when it
/// lies inside that of a longer known path, whether or not the longer one counts
/// itself. One that only runs into it is another path. A path with
/// spaces counts in quotes or code marks only, as nobody can tell otherwise where
/// it begins.
fn written_paths<'a>(text: &str, paths: BTreeSet<&'a str>) -> BTreeSet<&'a str> {
	let mut found: Vec<(std::ops::Range<usize>, &str)> = Vec::new();
	for path in paths.into_iter().filter(|path| !path.is_empty()) {
		let first = path.chars().next().map_or(1, char::len_utf8);
		let mut from = 0;
		while let Some(at) = text[from..].find(path) {
			let start = from + at;
			found.push((start..start + path.len(), path));
			from = start + first;
		}
	}
	let stands_alone = |span: &std::ops::Range<usize>, path: &str| {
		let before = text[..span.start].chars().next_back();
		let rest = &text[span.end..];
		is_marked(before, rest.chars().next())
			|| !path.contains(char::is_whitespace)
				&& !before.is_some_and(in_path)
				&& ends_path(rest)
	};
	found
		.iter()
		.filter(|(span, path)| {
			stands_alone(span, path)
				&& !found.iter().any(|(other, _)| {
					other != span && other.start <= span.start && span.end <= other.end
				})
		})
		.map(|(_, path)| *path)
		.collect()
}

/// Whether what lies between the two characters is in quotes or code marks.
fn is_marked(before: Option<char>, after: Option<char>) -> bool {
	matches!(
		(before, after),
		(Some('"'), Some('"'))
			| (Some('\''), Some('\''))
			| (Some('`'), Some('`'))
			| (Some('\u{201c}'), Some('\u{201d}'))
			| (Some('\u{2018}'), Some('\u{2019}'))
			| (Some('\u{ab}'), Some('\u{bb}'))
			| (Some('\u{2039}'), Some('\u{203a}'))
			| (Some('\u{300c}'), Some('\u{300d}'))
			| (Some('\u{300e}'), Some('\u{300f}'))
	)
}

/// Whether a path may continue with `c`. File names use every script, so only
/// spaces, quotes, brackets and the punctuation between words end one. A text
/// without spaces puts a path in quotes or brackets.
fn in_path(c: char) -> bool {
	!(c.is_whitespace()
		|| c.is_control()
		|| matches!(
			c,
			'"' | '\'' | '`' | '*' | '|' | ',' | ';' | ':' | '!' | '?'
				| '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
				| '\u{2018}'..='\u{201f}' | '\u{2039}' | '\u{203a}' | '\u{ab}' | '\u{bb}'
				| '\u{2026}' | '\u{3001}' | '\u{3002}' | '\u{3008}'..='\u{3011}'
				| '\u{3014}'..='\u{301b}' | '\u{ff01}' | '\u{ff08}' | '\u{ff09}'
				| '\u{ff0c}' | '\u{ff1a}' | '\u{ff1b}' | '\u{ff1f}' | '\u{ff3b}'
				| '\u{ff3d}' | '\u{ff5b}'..='\u{ff5d}'
		))
}

/// Whether a path that `rest` follows is over. A full stop may end the sentence.
fn ends_path(rest: &str) -> bool {
	!rest
		.trim_start_matches('.')
		.chars()
		.next()
		.is_some_and(in_path)
}

/// `carrier` hands `deliverable_id` over. It is a Message, an attempt that hands
/// on what another one made, or the result of a Work Queue item.
fn handed_over(carrier: Uuid, deliverable_id: DeliverableId) -> Result<LineageEvent> {
	LineageEvent::new(
		KIND_HANDED_OVER,
		carrier,
		Some(deliverable_id),
		&super::HandoverPayload {
			carrier,
			deliverable_id,
		},
	)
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
		.map(|deliverable| handed_over(message, deliverable))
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
	let Some(attempt) = attempt_of_run_in(&mut *tx, run).await? else {
		return Ok(());
	};
	let named = named_in(&graph, attempt, &message.content);
	hand_over_in(tx, tenant, root, message.id, named).await
}

/// The attempt that `run` works for, when its Task lives in this database.
async fn attempt_of_run_in(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<Option<AttemptId>> {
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
		return Ok(None);
	};
	let Some(task) = local_task(&mut *tx, task).await? else {
		return Ok(None);
	};
	Ok(attempt_in(tx, &task, Some(run)).await?.id())
}

/// Hand over `attachments`, which were just linked to `message` of `thread`. A
/// copy is one more place of the Deliverable its row names. A file no Task made,
/// such as an upload of a person, is no Deliverable. The attempt that wrote the
/// Message hands the files over too, whoever made them.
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
		// The place of an attachment names no publisher.
		if let Some(binding) = file.output.binding(made, made.producer_attempt())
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
	let author: Option<Uuid> = native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(message)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	.flatten();
	if let Some(run) = author
		&& let Some(attempt) = attempt_of_run_in(&mut *tx, run).await?
	{
		let carrier = attempt.as_uuid();
		let known = graph.handed_over(carrier);
		for id in &handed {
			if graph.produced()[id].producer_attempt() != attempt && !known.contains(id) {
				events.push(handed_over(carrier, *id)?);
			}
		}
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
	let mut handed = published_in(
		&mut *tx,
		&graph,
		&completion.attachments,
		&completion.deliverable.drive_versions,
	)
	.await?;
	// A received manifest carries the producing identity. Its pinned
	// location travels on the completion. Link only the exact pair.
	let mut bindings = Vec::new();
	let task_id = task.id.to_string();
	for version in &completion.deliverable.outside_versions {
		let output = Output::outside(version);
		if let Some(prior) = output.prior_outside(&graph, task.id) {
			handed.insert(prior);
			continue;
		}
		// A failed attempt can have a frozen output but no Completion
		// carrying its location. Verify the whole original manifest entry
		// against this version before giving it its first binding.
		for made in graph.produced().values().filter(|made| {
			made.kind() == DeliverableKind::OutsideReference
				&& made.producer_task() == task_id
				&& graph.bindings_for(made.id()).is_empty()
		}) {
			let producer = made.producer_attempt();
			if &output.produced(producer, task.id)? != made {
				continue;
			}
			let id = made.id();
			if handed.insert(id)
				&& let Some(binding) = output.binding(made, producer)
			{
				bindings.push(LineageEvent::of_content(KIND_BINDING, Some(id), &binding)?);
			}
			break;
		}
	}
	if !bindings.is_empty() {
		append_events_in(&mut *tx, tenant, root, bindings).await?;
	}
	handed.insert(DeliverableId::of_output(attempt, ITEM_RESULT));
	handed.retain(|id| graph.produced().contains_key(id));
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

/// The receiver has no local Task for this Run. Only its durable note
/// ledger can name the outputs this attempt produced.
pub(crate) fn receiver_manifest(
	task: Uuid,
	attempt: AttemptId,
	versions: &[OutsideVersion],
) -> Result<Vec<ProducedDeliverable>> {
	let mut produced = BTreeMap::new();
	for version in versions {
		let output = Output::outside(version).produced(attempt, task)?;
		produced.insert(output.id(), output);
	}
	Ok(produced.into_values().collect())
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
