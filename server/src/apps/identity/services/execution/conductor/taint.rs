//! Who may report, confirm and waive a Deliverable Taint, and which Conductor
//! hears about it (ADR 0253 Sections 3 and 5.5, #1510).

use super::{Access, plan};
use crate::{
	Error, Result,
	apps::{
		execution::repositories::settlement::terminal::attempt_in,
		workspaces::repositories::{card_work::Silence, goals, lineage},
	},
	database::native,
	store::Store,
};
use aidash_domain::agent_result::{NoticeText, QueueNotice};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{
	ForbiddenReason, Run,
	settlement::{
		DeliverableBinding, DeliverableId, LineageGraph, NonEmptyReason, TaintDispute, TaintId,
		TaintRecord, TaintTarget, TaintTrigger, TaintWaiver, WaiverOperation,
	},
};
use chrono::Utc;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Names the event that confirmed a dispute. One dispute is confirmed once.
const CONFIRMATION_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0253_0000_7000_8000_0000_0000_0001);

/// The Conductor Run that works on `root_task` now. An ended Root has none, even
/// while its Run is still being closed, so news about its Deliverables never
/// writes to its Thread.
pub(super) async fn conductor_of_root(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	root_task: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(root_task)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(
				Expr::col("task_id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").eq(Expr::value(root_task)))
						.and_where(Expr::col("status").is_not_in([
							"COMPLETED",
							"FAILED",
							"CANCELLED",
							"ABANDONED",
						]))
						.to_owned(),
				),
			)
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// A Deliverable Taint as one reader may see it. That a Deliverable is tainted
/// concerns everyone who uses it. Who asked for the correction, in which Task
/// and with which words belongs to the readers of that Task (ADR 0189).
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum TaintView {
	Whole(Box<TaintRecord>),
	SourceHidden {
		taint_id: TaintId,
		deliverable_id: DeliverableId,
		recorded_at: chrono::DateTime<Utc>,
		source_hidden: bool,
	},
}

impl TaintView {
	fn hidden(taint: &TaintRecord) -> Self {
		Self::SourceHidden {
			taint_id: taint.taint_id,
			deliverable_id: taint.deliverable_id,
			recorded_at: taint.recorded_at,
			source_hidden: true,
		}
	}
}

/// What of `taints` this reader may see. `whole_plan` is a reader who is shown
/// every entry of the plan, so only a source outside it is checked.
pub(crate) async fn taint_views(
	access: &mut Access,
	graph: &LineageGraph,
	taints: impl IntoIterator<Item = &TaintRecord>,
	whole_plan: bool,
	silence: &mut Silence,
) -> Result<Vec<TaintView>> {
	let mut readable = BTreeMap::new();
	let mut views = Vec::new();
	for taint in taints {
		let source = match &taint.trigger {
			TaintTrigger::HumanCorrectionRequest {
				correction_task_id, ..
			}
			| TaintTrigger::HumanCorrectionDeliverable { correction_task_id } => Some(*correction_task_id),
			TaintTrigger::ConductorConfirmedDispute { dispute_id, .. } if !whole_plan => {
				match graph.disputes().get(dispute_id).and_then(reporting_task) {
					Some(task) => Some(task),
					None => {
						views.push(TaintView::hidden(taint));
						continue;
					}
				}
			}
			TaintTrigger::ConductorReplaceInvalidation { .. } if !whole_plan => {
				views.push(TaintView::hidden(taint));
				continue;
			}
			TaintTrigger::ConductorConfirmedDispute { .. }
			| TaintTrigger::ConductorReplaceInvalidation { .. }
			| TaintTrigger::ConfirmedDigestMismatch { .. } => None,
		};
		let shown = match source {
			None => true,
			Some(task) => reads(access, &mut readable, task, silence).await?,
		};
		views.push(if shown {
			TaintView::Whole(Box::new(taint.clone()))
		} else {
			TaintView::hidden(taint)
		});
	}
	Ok(views)
}

/// The disputes a reader who is not shown the whole plan may see: those whose
/// reporting Task they can read.
pub(crate) async fn visible_disputes(
	access: &mut Access,
	disputes: Vec<TaintDispute>,
	silence: &mut Silence,
) -> Result<Vec<TaintDispute>> {
	let mut readable = BTreeMap::new();
	let mut shown = Vec::new();
	for dispute in disputes {
		if let Some(task) = reporting_task(&dispute)
			&& reads(access, &mut readable, task, silence).await?
		{
			shown.push(dispute);
		}
	}
	Ok(shown)
}

fn reporting_task(dispute: &TaintDispute) -> Option<Uuid> {
	Uuid::parse_str(&dispute.reported_by_task).ok()
}

async fn reads(
	access: &mut Access,
	known: &mut BTreeMap<Uuid, bool>,
	task: Uuid,
	silence: &mut Silence,
) -> Result<bool> {
	if let Some(shown) = known.get(&task) {
		return Ok(*shown);
	}
	let shown = silence.task_id(access, task).await?;
	known.insert(task, shown);
	Ok(shown)
}

/// Tell the Conductor of `root_task` once per `key`, in the transaction that
/// recorded what it is about.
pub(crate) async fn wake_root(
	tx: &mut native::Transaction,
	store: &Store,
	root_task: Uuid,
	texts: &[NoticeText],
	key: String,
) -> Result<()> {
	let Some(conductor) = conductor_of_root(&mut **tx, root_task).await? else {
		return Ok(());
	};
	let key = format!("{}{key}", aidash_domain::run_input::TEAM_NOTICE_PREFIX);
	super::work_queues::notify_run_caused(store, tx, conductor, texts, key, None).await
}

/// The Root whose Deliverables `run` works with.
async fn owning_root(access: &mut Access, run: &Run) -> Result<Uuid> {
	let tenant = access.identity.tenant.clone();
	lineage::owning_root_task_id_of_thread_in(&mut **access.tx, &tenant, run.thread_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			ForbiddenReason::ThreadVisibilityDenied,
		))
}

/// The Root that `run` conducts now. Only its live Conductor decides about its
/// Deliverables; the role is read in the transaction that records the decision.
pub(super) async fn conducted_root(access: &mut Access, run: &Run) -> Result<Uuid> {
	let root = owning_root(access, run).await?;
	if run.agent_id != aidash_domain::tool::conductor::ID
		|| conductor_of_root(&mut **access.tx, root).await? != Some(run.id)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	Ok(root)
}

fn conductor_name(run: &Run) -> String {
	format!("conductor:{}", run.id)
}

fn reason(input: &Value) -> Result<NonEmptyReason> {
	NonEmptyReason::parse(input["reason"].as_str().unwrap_or_default())
		.map_err(|_| Error::ToolRefused(CallRefusal::ReasonMissing.refused()))
}

/// The names under which a consumer knows one of its inputs.
fn names_of(graph: &LineageGraph, id: DeliverableId) -> Vec<String> {
	let mut names = vec![id.as_uuid().to_string()];
	for binding in graph.bindings_for(id) {
		names.extend(match binding {
			DeliverableBinding::DriveVersion {
				normalized_path, ..
			} => Some(normalized_path.clone()),
			DeliverableBinding::Folded { path, .. }
			| DeliverableBinding::SpaceFile { path, .. } => Some(path.clone()),
			DeliverableBinding::ThreadAttachment { attachment_id, .. } => {
				Some(attachment_id.to_string())
			}
			DeliverableBinding::WorkQueueDelivery { .. }
			| DeliverableBinding::ConsumerVerified { .. }
			| DeliverableBinding::OutsideVersion { .. } => None,
		});
	}
	names.dedup();
	names
}

/// The input of `inputs` that `wanted` names. A refusal lists what the caller
/// was given, which it knows already.
fn named_input(
	graph: &LineageGraph,
	inputs: &BTreeSet<DeliverableId>,
	wanted: &str,
) -> Result<DeliverableId> {
	let wanted = wanted.trim().trim_end_matches('/');
	let matches: Vec<DeliverableId> = inputs
		.iter()
		.copied()
		.filter(|id| {
			names_of(graph, *id)
				.iter()
				.any(|name| name.trim_start_matches('/') == wanted.trim_start_matches('/'))
		})
		.collect();
	match matches.as_slice() {
		[one] => Ok(*one),
		[] if inputs.is_empty() => Err(Error::ToolRefused(CallRefusal::NoRecordedInput.refused())),
		_ => {
			let known: Vec<String> = inputs
				.iter()
				.map(|id| names_of(graph, *id).join(" = "))
				.collect();
			Err(Error::ToolRefused(
				CallRefusal::InputNotExactlyOne {
					words: known.join("; "),
				}
				.refused(),
			))
		}
	}
}

/// `report_invalid_input`: a Participant disputes one input of its own current
/// attempt. The report holds nobody and reaches the Conductor once.
pub(crate) async fn report_invalid_input(
	access: &mut Access,
	store: &Store,
	run: &Run,
	input: &Value,
	key: &str,
) -> Result<Value> {
	let root = owning_root(access, run).await?;
	let tenant = access.identity.tenant.clone();
	let task = goals::task(&mut **access.tx, run.task_id, false).await?;
	let consumers = lineage::consumer_keys_in(&mut **access.tx, &tenant, root, &task).await?;
	let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root).await?;
	let inputs: BTreeSet<DeliverableId> = consumers
		.iter()
		.flat_map(|consumer| graph.current_inputs(consumer))
		.collect();
	let deliverable_id = named_input(&graph, &inputs, input["input"].as_str().unwrap_or_default())?;
	let attempt = attempt_in(&mut **access.tx, &task, Some(run.id))
		.await?
		.id()
		.ok_or_else(|| Error::Conflict("This Task has no running attempt.".into()))?;
	let dispute = TaintDispute {
		dispute_id: Uuid::new_v5(&run.id, format!("invalid-input:{key}").as_bytes()),
		deliverable_id,
		reported_by_task: task.id.to_string(),
		reported_by_attempt: attempt,
		reason: reason(input)?,
		reported_at: Utc::now(),
	};
	if lineage::record_dispute_in(&mut **access.tx, &tenant, root, &dispute).await? {
		store
			.event(
				access.tx.native_mut(),
				Some(run.thread_id),
				"deliverable.input_disputed",
				json!({
					"dispute_id": dispute.dispute_id,
					"deliverable_id": deliverable_id,
					"task_id": task.id,
					"run_id": run.id,
				}),
			)
			.await?;
		wake_root(
			access.tx.native_mut(),
			store,
			root,
			&[QueueNotice::TaintDisputed {
				task_title: task.title.to_string(),
				inputs: names_of(&graph, deliverable_id).join(" = "),
				dispute: dispute.dispute_id,
				reason: dispute.reason.as_str().to_owned(),
			}
			.into()],
			format!("taint-dispute:{}", dispute.dispute_id),
		)
		.await?;
	}
	Ok(json!({"dispute_id": dispute.dispute_id, "deliverable_id": deliverable_id}))
}

/// `taint_confirm`: the Conductor turns a report into a Deliverable Taint. The
/// next pass over each Work Queue holds its unstarted consumers.
pub(crate) async fn confirm(
	access: &mut Access,
	store: &Store,
	run: &Run,
	input: &Value,
) -> Result<Value> {
	let root = conducted_root(access, run).await?;
	let dispute_id: Uuid = serde_json::from_value(input["dispute_id"].clone())
		.map_err(|_| Error::ToolRefused(CallRefusal::DisputeIdMissing.refused()))?;
	let tenant = access.identity.tenant.clone();
	let record = lineage::confirm_dispute_in(
		&mut **access.tx,
		&tenant,
		root,
		Uuid::new_v5(&CONFIRMATION_NAMESPACE, dispute_id.as_bytes()),
		dispute_id,
		&conductor_name(run),
		&reason(input)?,
		Utc::now(),
	)
	.await?;
	store
		.event(
			access.tx.native_mut(),
			Some(run.thread_id),
			"deliverable.taint_confirmed",
			json!({
				"taint_id": record.taint_id,
				"dispute_id": dispute_id,
				"deliverable_id": record.deliverable_id,
				"confirmed_by": conductor_name(run),
			}),
		)
		.await?;
	let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root).await?;
	Ok(json!({
		"taint_id": record.taint_id,
		"deliverable_id": record.deliverable_id,
		"affected_consumers": graph.affected_consumers(),
	}))
}

/// One use of a tainted input that `taint_waive` accepts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaivedUse {
	taint_id: TaintId,
	operation: WaiverOperation,
	#[serde(default)]
	task: Option<String>,
	#[serde(default)]
	queue: Option<String>,
	#[serde(default)]
	item: Option<String>,
	#[serde(default)]
	pinned_input: Option<DeliverableId>,
}

impl WaivedUse {
	fn target(&self, consumer: String) -> TaintTarget {
		match self.operation {
			WaiverOperation::Dispatch => TaintTarget::Task { task_id: consumer },
			WaiverOperation::ReuseDeliverable => TaintTarget::DeliverableReuse {
				consumer_task_id: consumer,
			},
			WaiverOperation::CompleteParent => TaintTarget::ParentCompletion {
				parent_task_id: consumer,
			},
		}
	}
}

/// The lineage name of the consumer `used` means, and what that consumer takes in
/// now.
async fn consumer_of(
	access: &mut Access,
	run: &Run,
	root: Uuid,
	graph: &LineageGraph,
	used: &WaivedUse,
) -> Result<(String, BTreeSet<DeliverableId>)> {
	let incomplete = || Error::ToolRefused(CallRefusal::ConsumerNotNamed.refused());
	if used.operation == WaiverOperation::CompleteParent {
		if used.task.is_some() || used.queue.is_some() || used.item.is_some() {
			return Err(incomplete());
		}
		let tenant = access.identity.tenant.clone();
		let current =
			plan::current_deliverables(&mut **access.tx, &tenant, root, run.thread_id).await?;
		return Ok((root.to_string(), current));
	}
	let (plan, subnodes) = plan::stored_plan_and_subnodes(&mut **access.tx, run.thread_id).await?;
	let (thread, queue, item) = match (&used.task, &used.queue, &used.item) {
		(Some(task), None, None) => {
			let mut inputs = graph.current_inputs(task);
			if let Some(entry) = plan.entries.get(task) {
				inputs.extend(
					entry
						.task
						.dependencies
						.iter()
						.flat_map(|dep| dep.consumed_deliverables.iter().copied()),
				);
			}
			return Ok((task.clone(), inputs));
		}
		(task, Some(queue), Some(item)) => {
			let threads: Vec<Uuid> = match task {
				Some(task) => subnodes.get(task).copied().into_iter().collect(),
				None => subnodes.into_values().chain([run.thread_id]).collect(),
			};
			let mut found = Vec::new();
			for thread in threads {
				let Some(state) = super::saved(access, thread).await? else {
					continue;
				};
				if state
					.state
					.queues
					.get(queue)
					.is_some_and(|known| known.state.items.contains_key(item))
				{
					found.push(
						state
							.stream
							.as_ref()
							.map_or(thread, |stream| stream.subnode),
					);
				}
			}
			match found.as_slice() {
				[thread] => (*thread, queue, item),
				[] => return Err(Error::NotFound("Work Queue Item not found".into())),
				_ => {
					return Err(Error::ToolRefused(CallRefusal::ItemTeamAmbiguous.refused()));
				}
			}
		}
		_ => return Err(incomplete()),
	};
	let tenant = access.identity.tenant.clone();
	let inputs = lineage::work_queue_inputs_in(
		&mut **access.tx,
		&tenant,
		root,
		graph,
		thread,
		queue,
		std::slice::from_ref(item),
	)
	.await?;
	Ok((
		lineage::work_queue_consumer_key(thread, queue, item),
		inputs.values().flat_map(|inputs| inputs.ids()).collect(),
	))
}

/// `taint_waive`: accept taints for exactly the uses named. Every use becomes
/// its own bound waiver; one bad entry refuses the whole call. The periodic pass
/// over the Work Queues then ends the holds that are waived.
pub(crate) async fn waive(
	access: &mut Access,
	store: &Store,
	run: &Run,
	input: &Value,
) -> Result<Value> {
	let root = conducted_root(access, run).await?;
	let reason = reason(input)?;
	let uses: Vec<WaivedUse> = serde_json::from_value(input["uses"].clone()).map_err(|error| {
		Error::ToolRefused(
			CallRefusal::UsesUnreadable {
				words: error.to_string(),
			}
			.refused(),
		)
	})?;
	if uses.is_empty() {
		return Err(Error::ToolRefused(CallRefusal::UsesEmpty.refused()));
	}
	let tenant = access.identity.tenant.clone();
	let graph = lineage::load_graph_in(&mut **access.tx, &tenant, root).await?;
	let waived_at = Utc::now();
	let mut waivers = Vec::new();
	for used in &uses {
		let (consumer, inputs) = consumer_of(access, run, root, &graph, used).await?;
		let pinned: Vec<DeliverableId> = match used.pinned_input {
			// Work that was refused before it started has recorded no input yet,
			// so the lineage check of the waiver is the one that counts here.
			Some(pinned) if inputs.is_empty() || inputs.contains(&pinned) => vec![pinned],
			Some(_) => {
				return Err(Error::ToolRefused(
					CallRefusal::InputNotTakenNow {
						words: consumer.to_string(),
					}
					.refused(),
				));
			}
			None => inputs
				.into_iter()
				.filter(|id| graph.reaches(used.taint_id, *id))
				.collect(),
		};
		if pinned.is_empty() {
			return Err(Error::ToolRefused(
				CallRefusal::TaintReachesNoInput {
					words: format!("{} {consumer}", used.taint_id.as_uuid()),
				}
				.refused(),
			));
		}
		waivers.extend(pinned.into_iter().map(|pinned_input| TaintWaiver {
			taint_id: used.taint_id,
			target: used.target(consumer.clone()),
			operation: used.operation,
			pinned_input,
			reason: reason.clone(),
			waived_by: conductor_name(run),
			waived_at,
		}));
	}
	lineage::record_waivers_in(&mut **access.tx, &tenant, root, &waivers).await?;
	store
		.event(
			access.tx.native_mut(),
			Some(run.thread_id),
			"deliverable.taint_waived",
			json!({"waivers": waivers}),
		)
		.await?;
	Ok(json!({"waived": waivers}))
}
