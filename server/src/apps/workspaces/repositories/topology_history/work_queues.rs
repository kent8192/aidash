//! Durable per-item delta ledger and live-access Replay reconstruction for Work Queues (ADR 0209).
use super::readable;
use crate::{
	Result,
	authorization::access::{Access, RowVisibility},
	database::native,
};
use aidash_domain::{
	Event, Message, RunMetadata, Task,
	external_agent::ProfileHoldKind,
	topology::work_queue::{
		AcpItemMetadata, ManifestEntry, ProfileHoldRecord, QueueEvent, QueueItemStatus,
		QueueParticipant, SharedOutageHold, SignInHold, WorkQueueSummary, delivery::DeliveryView,
		follow_up::FollowUpSummary,
	},
};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) const QUEUE_EVENT_KIND: &str = "topology.work_queues";
const MAX_STORED_ERROR_CHARS: usize = 512;

fn is_false(value: &bool) -> bool {
	!*value
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
	let mut chars = value.chars();
	let prefix: String = chars.by_ref().take(max_chars).collect();
	if chars.next().is_some() {
		format!("{prefix}...")
	} else {
		prefix
	}
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) {
	match value {
		Value::Null => out.extend_from_slice(b"null"),
		Value::Bool(true) => out.extend_from_slice(b"true"),
		Value::Bool(false) => out.extend_from_slice(b"false"),
		Value::Number(num) => out.extend_from_slice(num.to_string().as_bytes()),
		Value::String(s) => {
			let serialized = serde_json::to_vec(s).unwrap_or_default();
			out.extend_from_slice(&serialized);
		}
		Value::Array(items) => {
			out.push(b'[');
			for (idx, item) in items.iter().enumerate() {
				if idx > 0 {
					out.push(b',');
				}
				write_canonical_json(item, out);
			}
			out.push(b']');
		}
		Value::Object(map) => {
			out.push(b'{');
			let mut entries: Vec<(&str, &Value)> =
				map.iter().map(|(k, v)| (k.as_str(), v)).collect();
			entries.sort_by(|a, b| a.0.cmp(b.0));
			for (idx, (k, v)) in entries.into_iter().enumerate() {
				if idx > 0 {
					out.push(b',');
				}
				let serialized_key = serde_json::to_vec(k).unwrap_or_default();
				out.extend_from_slice(&serialized_key);
				out.push(b':');
				write_canonical_json(v, out);
			}
			out.push(b'}');
		}
	}
}

fn canonical_sha256(value: &Value) -> String {
	let mut buf = Vec::new();
	write_canonical_json(value, &mut buf);
	let digest = Sha256::digest(&buf);
	let mut hex = String::with_capacity(digest.len() * 2);
	for byte in digest {
		use std::fmt::Write as _;
		let _ = write!(hex, "{byte:02x}");
	}
	hex
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
enum FieldChange<T> {
	Set(T),
	Clear,
}

impl<T: Clone + PartialEq> FieldChange<T> {
	fn diff(prev: Option<&T>, next: Option<&T>) -> Option<Self> {
		match (prev, next) {
			(None, None) => None,
			(Some(a), Some(b)) if a == b => None,
			(_, Some(b)) => Some(Self::Set(b.clone())),
			(Some(_), None) => Some(Self::Clear),
		}
	}

	fn apply(&self, slot: &mut Option<T>) {
		match self {
			Self::Set(value) => *slot = Some(value.clone()),
			Self::Clear => *slot = None,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MessageTextField {
	Content,
	OutcomeReason,
	VerdictReason,
	HarnessFailure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct MessageTextRef {
	message_id: Uuid,
	field: MessageTextField,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	prefix: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	suffix: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	truncated_chars: Option<usize>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	slice_start_char: Option<usize>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	slice_len_char: Option<usize>,
}

impl MessageTextRef {
	fn apply_to_source(&self, source: &str) -> String {
		let body = if let (Some(start), Some(len)) = (self.slice_start_char, self.slice_len_char) {
			source.chars().skip(start).take(len).collect::<String>()
		} else if let Some(max_chars) = self.truncated_chars {
			truncate_chars(source, max_chars)
		} else {
			source.to_owned()
		};
		let prefix = self.prefix.as_deref().unwrap_or("");
		let suffix = self.suffix.as_deref().unwrap_or("");
		if prefix.is_empty() && suffix.is_empty() {
			body
		} else {
			format!("{prefix}{body}{suffix}")
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedQueueEvent {
	#[serde(flatten)]
	event: QueueEvent,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	reason_ref: Option<MessageTextRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct QueueCounts {
	total: usize,
	pending: usize,
	running: usize,
	waiting_outage: usize,
	completed: usize,
	failed: usize,
	fold_conflicts: usize,
	cancelled: usize,
}

impl QueueCounts {
	fn from_items(items: &[ManifestEntry]) -> Self {
		let mut counts = Self {
			total: items.len(),
			pending: 0,
			running: 0,
			waiting_outage: 0,
			completed: 0,
			failed: 0,
			fold_conflicts: 0,
			cancelled: 0,
		};
		for item in items {
			match item.status {
				QueueItemStatus::Pending => counts.pending += 1,
				QueueItemStatus::Running => counts.running += 1,
				QueueItemStatus::WaitingSignIn
				| QueueItemStatus::WaitingApiKey
				| QueueItemStatus::WaitingOutage
				| QueueItemStatus::NeedsReconciliation => {
					counts.waiting_outage += 1;
				}
				QueueItemStatus::Completed => counts.completed += 1,
				QueueItemStatus::Failed => counts.failed += 1,
				QueueItemStatus::FoldConflict => counts.fold_conflicts += 1,
				QueueItemStatus::Cancelled => counts.cancelled += 1,
			}
		}
		counts
	}

	fn from_summary(summary: &WorkQueueSummary) -> Self {
		Self {
			total: summary.total,
			pending: summary.pending,
			running: summary.running,
			waiting_outage: summary.waiting_outage,
			completed: summary.completed,
			failed: summary.failed,
			fold_conflicts: summary.fold_conflicts,
			cancelled: summary.cancelled,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ItemDelta {
	item_id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	wave: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	wave_name: Option<FieldChange<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	status: Option<QueueItemStatus>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	attempts: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	wait_reason: Option<FieldChange<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	revision: Option<FieldChange<i64>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	output_dir: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	child_task_id: Option<FieldChange<Uuid>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	error: Option<FieldChange<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	error_from_message: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	error_ref: Option<FieldChange<MessageTextRef>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	acp: Option<FieldChange<AcpItemMetadata>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	participants: Option<Vec<QueueParticipant>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	deliveries: Option<Vec<DeliveryView>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	follow_ups: Option<Vec<FollowUpSummary>>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	history_added: Vec<RecordedQueueEvent>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	history_reset: Option<Vec<RecordedQueueEvent>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	topology_hash: Option<FieldChange<String>>,
}

impl ItemDelta {
	fn is_empty(&self) -> bool {
		self.wave.is_none()
			&& self.wave_name.is_none()
			&& self.status.is_none()
			&& self.attempts.is_none()
			&& self.wait_reason.is_none()
			&& self.revision.is_none()
			&& self.output_dir.is_none()
			&& self.child_task_id.is_none()
			&& self.error.is_none()
			&& self.error_from_message.is_none()
			&& self.error_ref.is_none()
			&& self.acp.is_none()
			&& self.participants.is_none()
			&& self.deliveries.is_none()
			&& self.follow_ups.is_none()
			&& self.history_added.is_empty()
			&& self.history_reset.is_none()
			&& self.topology_hash.is_none()
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct QueueDelta {
	queue: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	current_wave: Option<FieldChange<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	current_concurrency: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	max_concurrency: Option<FieldChange<u32>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	capacity_waiting: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	circuit_broken: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	intervention_hold: Option<FieldChange<aidash_domain::topology::work_queue::InterventionHold>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	sign_in_hold: Option<FieldChange<SignInHold>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	outage_hold: Option<FieldChange<SharedOutageHold>>,
	/// The whole list, whenever it changes. Events from before it was recorded
	/// have none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	profile_holds: Option<FieldChange<Vec<ProfileHoldRecord>>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	evidence_gates_retired: Option<bool>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	counts_override: Option<FieldChange<QueueCounts>>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	items: Vec<ItemDelta>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	removed_items: Vec<String>,
}

impl QueueDelta {
	fn is_empty(&self) -> bool {
		self.current_wave.is_none()
			&& self.current_concurrency.is_none()
			&& self.max_concurrency.is_none()
			&& self.capacity_waiting.is_none()
			&& self.circuit_broken.is_none()
			&& self.intervention_hold.is_none()
			&& self.sign_in_hold.is_none()
			&& self.outage_hold.is_none()
			&& self.profile_holds.is_none()
			&& self.evidence_gates_retired.is_none()
			&& self.counts_override.is_none()
			&& self.items.is_empty()
			&& self.removed_items.is_empty()
	}
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct QueueLedgerEvent {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	conductor_run_id: Option<Uuid>,
	summary: String,
	#[serde(default, skip_serializing_if = "is_false")]
	has_failure: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	reasons: Vec<String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	topologies: BTreeMap<String, Value>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	queues: Vec<QueueDelta>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	removed_queues: Vec<String>,
}

#[derive(Clone, Debug)]
struct RecordedItem {
	item_id: String,
	wave: String,
	wave_name: Option<String>,
	status: QueueItemStatus,
	attempts: u32,
	wait_reason: Option<String>,
	revision: Option<i64>,
	output_dir: String,
	child_task_id: Option<Uuid>,
	error: Option<String>,
	error_from_message: bool,
	error_ref: Option<MessageTextRef>,
	acp: Option<AcpItemMetadata>,
	participants: Vec<QueueParticipant>,
	deliveries: Vec<DeliveryView>,
	follow_ups: Vec<FollowUpSummary>,
	history: Vec<RecordedQueueEvent>,
	topology_hash: Option<String>,
}

impl RecordedItem {
	fn blank(item_id: String) -> Self {
		Self {
			item_id,
			wave: String::new(),
			wave_name: None,
			status: QueueItemStatus::Pending,
			attempts: 0,
			wait_reason: None,
			revision: None,
			output_dir: String::new(),
			child_task_id: None,
			error: None,
			error_from_message: false,
			error_ref: None,
			acp: None,
			participants: Vec::new(),
			deliveries: Vec::new(),
			follow_ups: Vec::new(),
			history: Vec::new(),
			topology_hash: None,
		}
	}

	fn apply(&mut self, delta: &ItemDelta) {
		if let Some(wave) = &delta.wave {
			self.wave = wave.clone();
		}
		if let Some(change) = &delta.wave_name {
			change.apply(&mut self.wave_name);
		}
		if let Some(status) = delta.status {
			self.status = status;
		}
		if let Some(attempts) = delta.attempts {
			self.attempts = attempts;
		}
		if let Some(change) = &delta.wait_reason {
			change.apply(&mut self.wait_reason);
		}
		if let Some(change) = &delta.revision {
			change.apply(&mut self.revision);
		}
		if let Some(output_dir) = &delta.output_dir {
			self.output_dir = output_dir.clone();
		}
		if let Some(change) = &delta.child_task_id {
			change.apply(&mut self.child_task_id);
		}
		if let Some(change) = &delta.error {
			change.apply(&mut self.error);
		}
		if let Some(from_msg) = delta.error_from_message {
			self.error_from_message = from_msg;
		}
		if let Some(change) = &delta.error_ref {
			change.apply(&mut self.error_ref);
		}
		if let Some(change) = &delta.acp {
			change.apply(&mut self.acp);
		}
		if let Some(participants) = &delta.participants {
			self.participants = participants.clone();
		}
		if let Some(deliveries) = &delta.deliveries {
			self.deliveries = deliveries.clone();
		}
		if let Some(follow_ups) = &delta.follow_ups {
			self.follow_ups = follow_ups.clone();
		}
		if let Some(reset) = &delta.history_reset {
			self.history = reset.clone();
		} else if !delta.history_added.is_empty() {
			self.history.extend(delta.history_added.iter().cloned());
		}
		if let Some(change) = &delta.topology_hash {
			change.apply(&mut self.topology_hash);
		}
	}
}

fn recorded_holds(queue: &WorkQueueSummary) -> Option<&Vec<ProfileHoldRecord>> {
	Some(&queue.profile_holds).filter(|holds| !holds.is_empty())
}

#[derive(Clone, Debug, Default)]
struct RecordedQueue {
	queue: String,
	current_wave: Option<String>,
	current_concurrency: u32,
	max_concurrency: Option<u32>,
	capacity_waiting: bool,
	circuit_broken: bool,
	intervention_hold: Option<aidash_domain::topology::work_queue::InterventionHold>,
	sign_in_hold: Option<SignInHold>,
	outage_hold: Option<SharedOutageHold>,
	profile_holds: Option<Vec<ProfileHoldRecord>>,
	evidence_gates_retired: bool,
	counts_override: Option<QueueCounts>,
	items: BTreeMap<String, RecordedItem>,
}

impl RecordedQueue {
	fn apply(&mut self, delta: &QueueDelta) {
		if self.queue.is_empty() {
			self.queue = delta.queue.clone();
		}
		if let Some(change) = &delta.current_wave {
			change.apply(&mut self.current_wave);
		}
		if let Some(concurrency) = delta.current_concurrency {
			self.current_concurrency = concurrency;
		}
		if let Some(change) = &delta.max_concurrency {
			change.apply(&mut self.max_concurrency);
		}
		if let Some(capacity_waiting) = delta.capacity_waiting {
			self.capacity_waiting = capacity_waiting;
		}
		if let Some(circuit_broken) = delta.circuit_broken {
			self.circuit_broken = circuit_broken;
		}
		if let Some(change) = &delta.intervention_hold {
			change.apply(&mut self.intervention_hold);
		}
		if let Some(change) = &delta.sign_in_hold {
			change.apply(&mut self.sign_in_hold);
		}
		if let Some(change) = &delta.outage_hold {
			change.apply(&mut self.outage_hold);
		}
		if let Some(change) = &delta.profile_holds {
			change.apply(&mut self.profile_holds);
		}
		if let Some(retired) = delta.evidence_gates_retired {
			self.evidence_gates_retired = retired;
		}
		if let Some(change) = &delta.counts_override {
			change.apply(&mut self.counts_override);
		}
		for removed in &delta.removed_items {
			self.items.remove(removed);
		}
		for item_delta in &delta.items {
			let entry = self
				.items
				.entry(item_delta.item_id.clone())
				.or_insert_with(|| RecordedItem::blank(item_delta.item_id.clone()));
			entry.apply(item_delta);
		}
	}
}

#[derive(Default)]
struct LedgerState {
	known_topologies: BTreeSet<String>,
	topologies: BTreeMap<String, Value>,
	queues: BTreeMap<String, RecordedQueue>,
}

impl LedgerState {
	fn apply(&mut self, event: &QueueLedgerEvent, keep_topologies: bool) {
		for (hash, doc) in &event.topologies {
			self.known_topologies.insert(hash.clone());
			if keep_topologies {
				self.topologies.insert(hash.clone(), doc.clone());
			}
		}
		for removed in &event.removed_queues {
			self.queues.remove(removed);
		}
		for q_delta in &event.queues {
			let queue = self
				.queues
				.entry(q_delta.queue.clone())
				.or_insert_with(|| RecordedQueue {
					queue: q_delta.queue.clone(),
					..RecordedQueue::default()
				});
			queue.apply(q_delta);
		}
	}
}

enum SafeError {
	None,
	FromMessage(MessageTextRef),
	Inline(String),
}

struct CandidateMessage {
	id: Uuid,
	content: String,
	outcome_reason: Option<String>,
	verdict_reason: Option<String>,
	harness_failure: Option<String>,
}

impl CandidateMessage {
	fn fields(&self) -> [(MessageTextField, Option<&str>); 4] {
		[
			(MessageTextField::Content, Some(self.content.as_str())),
			(
				MessageTextField::OutcomeReason,
				self.outcome_reason.as_deref(),
			),
			(
				MessageTextField::VerdictReason,
				self.verdict_reason.as_deref(),
			),
			(
				MessageTextField::HarnessFailure,
				self.harness_failure.as_deref(),
			),
		]
	}
}

fn match_message_text(
	message_id: Uuid,
	field: MessageTextField,
	source: &str,
	target: &str,
) -> Option<MessageTextRef> {
	if source.trim().is_empty() || target.trim().is_empty() {
		return None;
	}
	if target == source {
		return Some(MessageTextRef {
			message_id,
			field,
			prefix: None,
			suffix: None,
			truncated_chars: None,
			slice_start_char: None,
			slice_len_char: None,
		});
	}
	let source_chars = source.chars().count();
	if ((target.ends_with(source) && source_chars >= 3) || source_chars >= 8)
		&& let Some(idx) = target.find(source)
	{
		let prefix = &target[..idx];
		let suffix = &target[idx + source.len()..];
		return Some(MessageTextRef {
			message_id,
			field,
			prefix: (!prefix.is_empty()).then(|| prefix.to_owned()),
			suffix: (!suffix.is_empty()).then(|| suffix.to_owned()),
			truncated_chars: None,
			slice_start_char: None,
			slice_len_char: None,
		});
	}
	if let Some(stem) = target.strip_suffix("...") {
		let stem_chars = stem.chars().count();
		if stem_chars >= 8 && source.starts_with(stem) && source_chars > stem_chars {
			return Some(MessageTextRef {
				message_id,
				field,
				prefix: None,
				suffix: None,
				truncated_chars: Some(stem_chars),
				slice_start_char: None,
				slice_len_char: None,
			});
		}
		if source_chars >= 16 {
			let probe: String = source.chars().take(16).collect();
			if let Some(idx) = stem.find(&probe) {
				let tail = &stem[idx..];
				let tail_chars = tail.chars().count();
				if source.starts_with(tail) && source_chars > tail_chars {
					let prefix = &stem[..idx];
					return Some(MessageTextRef {
						message_id,
						field,
						prefix: (!prefix.is_empty()).then(|| prefix.to_owned()),
						suffix: None,
						truncated_chars: Some(tail_chars),
						slice_start_char: None,
						slice_len_char: None,
					});
				}
			}
		}
	}
	let target_chars = target.chars().count();
	if target_chars >= 16
		&& let Some(byte_idx) = source.find(target)
	{
		let start_char = source[..byte_idx].chars().count();
		return Some(MessageTextRef {
			message_id,
			field,
			prefix: None,
			suffix: None,
			truncated_chars: None,
			slice_start_char: Some(start_char),
			slice_len_char: Some(target_chars),
		});
	}
	None
}

fn classify_message_text(candidates: &[CandidateMessage], target: &str) -> Option<MessageTextRef> {
	for candidate in candidates {
		for (field, value) in candidate.fields() {
			if let Some(source) = value
				&& let Some(matched) = match_message_text(candidate.id, field, source, target)
			{
				return Some(matched);
			}
		}
	}
	None
}

async fn load_item_messages(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	item: &ManifestEntry,
) -> Result<Vec<CandidateMessage>> {
	if item.error.is_none() && !item.history.iter().any(|ev| ev.reason.is_some()) {
		return Ok(Vec::new());
	}
	let mut task_ids: BTreeSet<Uuid> = item.participants.iter().filter_map(|p| p.task_id).collect();
	if let Some(child_id) = item.child_task_id {
		task_ids.insert(child_id);
		let child_subtasks: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("parent_id").eq(Expr::value(child_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		task_ids.extend(child_subtasks);
	}
	if task_ids.is_empty() {
		return Ok(Vec::new());
	}
	let id_exprs: Vec<_> = task_ids.iter().copied().map(Expr::value).collect();
	let id_strings: Vec<String> = task_ids.iter().map(Uuid::to_string).collect();
	let rows = native::query(
		&Query::select()
			.columns(["id", "content", "completion"].map(Alias::new))
			.from(Alias::new("messages"))
			.and_where(
				Expr::col("thread_id").in_subquery(
					Query::select()
						.column(Alias::new("thread_id"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").is_in(id_exprs))
						.to_owned(),
				),
			)
			.and_where(Expr::cust("completion ->> 'task_id'").is_in(id_strings))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;

	let mut candidates = Vec::with_capacity(rows.len());
	for row in rows {
		let id: Uuid = row.try_get("id")?;
		let content: String = row.try_get("content")?;
		let completion: Option<Value> = row.try_get("completion")?;
		let outcome_reason = completion
			.as_ref()
			.and_then(|c| c.get("outcome_reason"))
			.and_then(Value::as_str)
			.map(str::to_owned);
		let verdict_reason = completion
			.as_ref()
			.and_then(|c| c.get("verdict"))
			.and_then(|v| v.get("reason"))
			.and_then(Value::as_str)
			.map(str::to_owned);
		let harness_failure = completion
			.as_ref()
			.and_then(|c| c.get("harness_failure"))
			.and_then(Value::as_str)
			.map(str::to_owned);
		candidates.push(CandidateMessage {
			id,
			content,
			outcome_reason,
			verdict_reason,
			harness_failure,
		});
	}
	Ok(candidates)
}

fn classify_safe_error(item: &ManifestEntry, candidates: &[CandidateMessage]) -> SafeError {
	let Some(err) = item.error.as_deref() else {
		return SafeError::None;
	};
	if let Some(matched) = classify_message_text(candidates, err) {
		return SafeError::FromMessage(matched);
	}
	SafeError::Inline(truncate_chars(err, MAX_STORED_ERROR_CHARS))
}

fn classify_history(
	history: &[QueueEvent],
	candidates: &[CandidateMessage],
) -> Vec<RecordedQueueEvent> {
	history
		.iter()
		.map(|ev| {
			if let Some(reason) = ev.reason.as_deref()
				&& let Some(matched) = classify_message_text(candidates, reason)
			{
				let mut stripped = ev.clone();
				stripped.reason = None;
				return RecordedQueueEvent {
					event: stripped,
					reason_ref: Some(matched),
				};
			}
			RecordedQueueEvent {
				event: ev.clone(),
				reason_ref: None,
			}
		})
		.collect()
}

fn diff_history(
	prev: &[RecordedQueueEvent],
	next: &[RecordedQueueEvent],
) -> (Vec<RecordedQueueEvent>, Option<Vec<RecordedQueueEvent>>) {
	if next.len() >= prev.len() && &next[..prev.len()] == prev {
		(next[prev.len()..].to_vec(), None)
	} else {
		(Vec::new(), Some(next.to_vec()))
	}
}

fn diff_item(
	prev: Option<&RecordedItem>,
	next: &ManifestEntry,
	safe_error: SafeError,
	next_history: &[RecordedQueueEvent],
	known_topologies: &mut BTreeSet<String>,
	new_topologies: &mut BTreeMap<String, Value>,
) -> ItemDelta {
	let next_topo_hash = next.topology.as_ref().map(|doc| {
		let hash = canonical_sha256(doc);
		if known_topologies.insert(hash.clone()) {
			new_topologies.insert(hash.clone(), doc.clone());
		}
		hash
	});
	let (error_val, next_error_from_msg, next_error_ref) = match safe_error {
		SafeError::None => (None, false, None),
		SafeError::FromMessage(r) => (None, true, Some(r)),
		SafeError::Inline(text) => (Some(text), false, None),
	};
	match prev {
		None => ItemDelta {
			item_id: next.item_id.clone(),
			wave: Some(next.wave.clone()),
			wave_name: FieldChange::diff(None, next.wave_name.as_ref()),
			status: Some(next.status),
			attempts: (next.attempts != 0).then_some(next.attempts),
			wait_reason: FieldChange::diff(None, next.wait_reason.as_ref()),
			revision: FieldChange::diff(None, next.revision.as_ref()),
			output_dir: Some(next.output_dir.clone()),
			child_task_id: FieldChange::diff(None, next.child_task_id.as_ref()),
			error: FieldChange::diff(None, error_val.as_ref()),
			error_from_message: next_error_from_msg.then_some(true),
			error_ref: FieldChange::diff(None, next_error_ref.as_ref()),
			acp: FieldChange::diff(None, next.acp.as_ref()),
			participants: (!next.participants.is_empty()).then(|| next.participants.clone()),
			deliveries: (!next.deliveries.is_empty()).then(|| next.deliveries.clone()),
			follow_ups: (!next.follow_ups.is_empty()).then(|| next.follow_ups.clone()),
			history_added: next_history.to_vec(),
			history_reset: None,
			topology_hash: FieldChange::diff(None, next_topo_hash.as_ref()),
		},
		Some(prev) => {
			let (history_added, history_reset) = diff_history(&prev.history, next_history);
			ItemDelta {
				item_id: next.item_id.clone(),
				wave: (prev.wave != next.wave).then(|| next.wave.clone()),
				wave_name: FieldChange::diff(prev.wave_name.as_ref(), next.wave_name.as_ref()),
				status: (prev.status != next.status).then_some(next.status),
				attempts: (prev.attempts != next.attempts).then_some(next.attempts),
				wait_reason: FieldChange::diff(
					prev.wait_reason.as_ref(),
					next.wait_reason.as_ref(),
				),
				revision: FieldChange::diff(prev.revision.as_ref(), next.revision.as_ref()),
				output_dir: (prev.output_dir != next.output_dir).then(|| next.output_dir.clone()),
				child_task_id: FieldChange::diff(
					prev.child_task_id.as_ref(),
					next.child_task_id.as_ref(),
				),
				error: FieldChange::diff(prev.error.as_ref(), error_val.as_ref()),
				error_from_message: (prev.error_from_message != next_error_from_msg)
					.then_some(next_error_from_msg),
				error_ref: FieldChange::diff(prev.error_ref.as_ref(), next_error_ref.as_ref()),
				acp: FieldChange::diff(prev.acp.as_ref(), next.acp.as_ref()),
				participants: (prev.participants != next.participants)
					.then(|| next.participants.clone()),
				deliveries: (prev.deliveries != next.deliveries).then(|| next.deliveries.clone()),
				follow_ups: (prev.follow_ups != next.follow_ups).then(|| next.follow_ups.clone()),
				history_added,
				history_reset,
				topology_hash: FieldChange::diff(
					prev.topology_hash.as_ref(),
					next_topo_hash.as_ref(),
				),
			}
		}
	}
}

fn summarize_ledger_event(event: &mut QueueLedgerEvent) {
	let mut parts = Vec::new();
	let mut has_failure = false;
	let mut reasons = BTreeSet::new();

	for removed in &event.removed_queues {
		parts.push(format!("Queue {removed}: removed"));
	}
	for q in &event.queues {
		let mut details = Vec::new();
		if q.circuit_broken == Some(true) {
			has_failure = true;
			details.push("Breaker Hold".to_owned());
			reasons.insert("Breaker Hold".to_owned());
		}
		if let Some(capacity_waiting) = q.capacity_waiting {
			if capacity_waiting {
				details.push("waiting for Pod capacity".to_owned());
				reasons.insert("Waiting for Pod capacity".to_owned());
			} else {
				details.push("Pod capacity available".to_owned());
			}
		}
		if let Some(FieldChange::Set(hold)) = &q.intervention_hold {
			if hold.held {
				details.push("intervention hold".to_owned());
				if let Some(reason) = &hold.reason
					&& !reason.trim().is_empty()
				{
					reasons.insert(truncate_chars(reason, 200));
				}
			}
		} else if matches!(q.intervention_hold, Some(FieldChange::Clear)) {
			details.push("intervention hold cleared".to_owned());
		}
		if let Some(FieldChange::Set(hold)) = &q.outage_hold {
			details.push(format!("outage hold ({})", hold.dependency_scope));
			if !hold.reason.trim().is_empty() {
				reasons.insert(truncate_chars(&hold.reason, 200));
			}
		} else if matches!(q.outage_hold, Some(FieldChange::Clear)) {
			details.push("outage hold cleared".to_owned());
		}
		if let Some(FieldChange::Set(hold)) = &q.sign_in_hold {
			details.push(format!("sign-in required ({})", hold.profile.harness));
			reasons.insert(format!("Sign-in required for {}", hold.profile.harness));
		} else if matches!(q.sign_in_hold, Some(FieldChange::Clear)) {
			details.push("sign-in resumed".to_owned());
		}
		match &q.profile_holds {
			Some(FieldChange::Set(holds)) => {
				for hold in holds {
					let waits_for = match hold.kind {
						ProfileHoldKind::SignIn => "Sign-in required",
						ProfileHoldKind::ApiKey => "API key required",
						ProfileHoldKind::AllowanceOutage => "Allowance used up",
					};
					let harness = hold.profile.harness.as_str();
					details.push(format!("{} ({harness})", waits_for.to_lowercase()));
					reasons.insert(format!("{waits_for} for {harness}"));
				}
			}
			Some(FieldChange::Clear) => details.push("profile holds released".to_owned()),
			None => {}
		}
		if q.current_concurrency.is_some() || q.max_concurrency.is_some() {
			let cur = q
				.current_concurrency
				.map(|c| c.to_string())
				.unwrap_or_else(|| "-".into());
			let max = match &q.max_concurrency {
				Some(FieldChange::Set(m)) => format!("/{m}"),
				Some(FieldChange::Clear) => "/unbounded".into(),
				None => String::new(),
			};
			details.push(format!("concurrency {cur}{max}"));
		}
		if !q.items.is_empty() {
			let mut pending = 0usize;
			let mut running = 0usize;
			let mut waiting = 0usize;
			let mut completed = 0usize;
			let mut failed = 0usize;
			let mut cancelled = 0usize;
			let mut other = 0usize;
			let mut judgment_held = 0usize;
			let mut judgment_resumed = 0usize;
			let mut evidence_checked = 0usize;
			for item in &q.items {
				match item.status {
					Some(QueueItemStatus::Pending) => pending += 1,
					Some(QueueItemStatus::Running) => running += 1,
					Some(
						QueueItemStatus::WaitingSignIn
						| QueueItemStatus::WaitingApiKey
						| QueueItemStatus::WaitingOutage
						| QueueItemStatus::NeedsReconciliation,
					) => {
						waiting += 1;
					}
					Some(QueueItemStatus::Completed) => completed += 1,
					Some(QueueItemStatus::Failed | QueueItemStatus::FoldConflict) => {
						has_failure = true;
						failed += 1;
					}
					Some(QueueItemStatus::Cancelled) => cancelled += 1,
					None => other += 1,
				}
				if item
					.history_added
					.iter()
					.any(|ev| ev.event.operation == "judgment_hold")
				{
					judgment_held += 1;
				}
				if item
					.history_added
					.iter()
					.any(|ev| ev.event.operation == "judgment_resumed")
				{
					judgment_resumed += 1;
				}
				if item
					.history_added
					.iter()
					.any(|ev| ev.event.operation == "evidence_checked")
				{
					evidence_checked += 1;
				}
			}
			let mut item_parts = Vec::new();
			if running > 0 {
				item_parts.push(format!("{running} running"));
			}
			if pending > 0 {
				item_parts.push(format!("{pending} pending"));
			}
			if waiting > 0 {
				item_parts.push(format!("{waiting} waiting"));
			}
			if completed > 0 {
				item_parts.push(format!("{completed} completed"));
			}
			if failed > 0 {
				item_parts.push(format!("{failed} failed"));
			}
			if cancelled > 0 {
				item_parts.push(format!("{cancelled} cancelled"));
			}
			if other > 0 {
				item_parts.push(format!("{other} updated"));
			}
			if judgment_held > 0 {
				item_parts.push(format!("{judgment_held} judgment hold"));
			}
			if judgment_resumed > 0 {
				item_parts.push(format!("{judgment_resumed} judgment resumed"));
			}
			if evidence_checked > 0 {
				item_parts.push(format!("{evidence_checked} evidence checked"));
			}
			if !item_parts.is_empty() {
				details.push(item_parts.join(", "));
			}
		}
		if !q.removed_items.is_empty() {
			details.push(format!("{} removed", q.removed_items.len()));
		}
		if details.is_empty() {
			details.push("updated".to_owned());
		}
		parts.push(format!("Queue {}: {}", q.queue, details.join("; ")));
	}
	event.has_failure = has_failure;
	event.reasons = reasons.into_iter().collect();
	event.summary = if parts.is_empty() {
		"Work queues updated".to_owned()
	} else {
		parts.join(" | ")
	};
}

async fn latest_conductor_run_id(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	card: Uuid,
) -> Result<Option<Uuid>> {
	let root_task: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("parent_id").is_null())
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(root_task) = root_task else {
		return Ok(None);
	};
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(super::super::topology::root_execution(root_task))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
}

/// Record small safe per-item Work Queue deltas into the Card's event ledger.
pub(crate) async fn record_queues(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	card: Uuid,
	queues: Vec<WorkQueueSummary>,
) -> Result<()> {
	let prior = crate::database::native::query_scalar::<Value>(
		&crate::apps::execution::models::event_records::readable(tx)
			.await?
			.column("data")
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("kind").eq(QUEUE_EVENT_KIND))
			.order_by("sequence", Order::Asc)
			.order_by("ordinal", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;

	let mut state = LedgerState::default();
	for data in prior {
		let parsed: QueueLedgerEvent = serde_json::from_value(data)?;
		state.apply(&parsed, false);
	}

	let next_names: BTreeSet<&str> = queues.iter().map(|q| q.queue.as_str()).collect();
	let removed_queues: Vec<String> = state
		.queues
		.keys()
		.filter(|name| !next_names.contains(name.as_str()))
		.cloned()
		.collect();

	let mut new_topologies = BTreeMap::new();
	let mut queue_deltas = Vec::new();
	for next_q in &queues {
		let prev_q = state.queues.get(&next_q.queue);
		let next_counts = QueueCounts::from_summary(next_q);
		let item_counts = QueueCounts::from_items(&next_q.items);
		let next_override = (next_counts != item_counts).then_some(next_counts);

		let next_item_ids: BTreeSet<&str> =
			next_q.items.iter().map(|i| i.item_id.as_str()).collect();
		let removed_items: Vec<String> = prev_q
			.map(|pq| {
				pq.items
					.keys()
					.filter(|id| !next_item_ids.contains(id.as_str()))
					.cloned()
					.collect()
			})
			.unwrap_or_default();

		let mut item_deltas = Vec::new();
		for next_item in &next_q.items {
			let prev_item = prev_q.and_then(|pq| pq.items.get(&next_item.item_id));
			let candidates = load_item_messages(tx, next_item).await?;
			let safe_error = classify_safe_error(next_item, &candidates);
			let next_history = classify_history(&next_item.history, &candidates);
			let delta = diff_item(
				prev_item,
				next_item,
				safe_error,
				&next_history,
				&mut state.known_topologies,
				&mut new_topologies,
			);
			if !delta.is_empty() {
				item_deltas.push(delta);
			}
		}

		let q_delta = match prev_q {
			None => QueueDelta {
				queue: next_q.queue.clone(),
				current_wave: FieldChange::diff(None, next_q.current_wave.as_ref()),
				current_concurrency: (next_q.current_concurrency != 0)
					.then_some(next_q.current_concurrency),
				max_concurrency: FieldChange::diff(None, next_q.max_concurrency.as_ref()),
				capacity_waiting: next_q.capacity_waiting.then_some(true),
				circuit_broken: next_q.circuit_broken.then_some(true),
				intervention_hold: FieldChange::diff(None, next_q.intervention_hold.as_ref()),
				sign_in_hold: FieldChange::diff(None, next_q.sign_in_hold.as_ref()),
				outage_hold: FieldChange::diff(None, next_q.outage_hold.as_ref()),
				profile_holds: FieldChange::diff(None, recorded_holds(next_q)),
				evidence_gates_retired: next_q.evidence_gates_retired.then_some(true),
				counts_override: FieldChange::diff(None, next_override.as_ref()),
				items: item_deltas,
				removed_items,
			},
			Some(prev) => QueueDelta {
				queue: next_q.queue.clone(),
				current_wave: FieldChange::diff(
					prev.current_wave.as_ref(),
					next_q.current_wave.as_ref(),
				),
				current_concurrency: (prev.current_concurrency != next_q.current_concurrency)
					.then_some(next_q.current_concurrency),
				max_concurrency: FieldChange::diff(
					prev.max_concurrency.as_ref(),
					next_q.max_concurrency.as_ref(),
				),
				capacity_waiting: (prev.capacity_waiting != next_q.capacity_waiting)
					.then_some(next_q.capacity_waiting),
				circuit_broken: (prev.circuit_broken != next_q.circuit_broken)
					.then_some(next_q.circuit_broken),
				intervention_hold: FieldChange::diff(
					prev.intervention_hold.as_ref(),
					next_q.intervention_hold.as_ref(),
				),
				sign_in_hold: FieldChange::diff(
					prev.sign_in_hold.as_ref(),
					next_q.sign_in_hold.as_ref(),
				),
				outage_hold: FieldChange::diff(
					prev.outage_hold.as_ref(),
					next_q.outage_hold.as_ref(),
				),
				profile_holds: FieldChange::diff(
					prev.profile_holds.as_ref(),
					recorded_holds(next_q),
				),
				evidence_gates_retired: (prev.evidence_gates_retired
					!= next_q.evidence_gates_retired)
					.then_some(next_q.evidence_gates_retired),
				counts_override: FieldChange::diff(
					prev.counts_override.as_ref(),
					next_override.as_ref(),
				),
				items: item_deltas,
				removed_items,
			},
		};
		if prev_q.is_none() || !q_delta.is_empty() {
			queue_deltas.push(q_delta);
		}
	}

	if queue_deltas.is_empty() && removed_queues.is_empty() {
		return Ok(());
	}

	let conductor_run_id = latest_conductor_run_id(tx, card).await?;
	let mut ledger_event = QueueLedgerEvent {
		conductor_run_id,
		summary: String::new(),
		has_failure: false,
		reasons: Vec::new(),
		topologies: new_topologies,
		queues: queue_deltas,
		removed_queues,
	};
	summarize_ledger_event(&mut ledger_event);
	let data = serde_json::to_value(&ledger_event)?;
	crate::apps::execution::models::event_records::append(tx, Some(card), QUEUE_EVENT_KIND, data)
		.await?;
	Ok(())
}

/// A Card read may still see a legacy queue without ledger events. Check
/// the saved execution under the same live policy used for historical frames.
pub(crate) async fn filter_current_queues(
	access: &mut Access,
	queues: &mut [WorkQueueSummary],
) -> Result<bool> {
	filter_current_queues_inner(access, None, queues).await
}

/// Live permission filtering with an explicit Card ID so recipient checks also
/// apply when no item Task ID is present on an entry.
pub(crate) async fn filter_current_queues_for_card(
	access: &mut Access,
	card: Uuid,
	queues: &mut [WorkQueueSummary],
) -> Result<bool> {
	filter_current_queues_inner(access, Some(card), queues).await
}

async fn filter_current_queues_inner(
	access: &mut Access,
	card: Option<Uuid>,
	queues: &mut [WorkQueueSummary],
) -> Result<bool> {
	// Redact placement together with other live reasons, including when
	// task IDs remain visible but a source or cross-queue link was revoked.
	crate::apps::execution::repositories::placement::annotate(
		&mut **access.tx,
		&access.identity.tenant,
		queues,
	)
	.await?;
	let mut cache = ReplayCache::default();
	let now = Utc::now();
	for queue in queues.iter_mut() {
		let queue_name = queue.queue.clone();
		for item in &mut queue.items {
			let mut hidden = false;
			let mut tasks = BTreeMap::new();
			let mut inferred_card = card;
			if let Some(id) = item.child_task_id {
				if inferred_card.is_none() {
					inferred_card = cache.card_of_task_id(access, id).await?;
				}
				if let Some((task, true)) = cache.task_visible(access, id).await? {
					tasks.insert(id, task);
				} else {
					item.child_task_id = None;
					item.participants.clear();
					hidden = true;
				}
			}
			for participant in &mut item.participants {
				if let Some(id) = participant.task_id {
					if inferred_card.is_none() {
						inferred_card = cache.card_of_task_id(access, id).await?;
					}
					if let std::collections::btree_map::Entry::Vacant(e) = tasks.entry(id) {
						if let Some((task, true)) = cache.task_visible(access, id).await? {
							e.insert(task);
						} else {
							participant.task_id = None;
							hidden = true;
						}
					}
				}
			}
			if !hidden {
				let root_tasks: Vec<Task> = tasks.values().cloned().collect();
				let (task_or_source_denied, msg_denied) = cache
					.check_tasks_and_sources(access, &root_tasks, now)
					.await?;
				if task_or_source_denied || msg_denied {
					hidden = true;
				}
			}
			if !hidden
				&& let Some(card_id) = inferred_card
				&& !cache
					.item_link_threads_visible(access, card_id, &queue_name, &item.item_id, now)
					.await?
			{
				hidden = true;
			}
			if !hidden {
				for event in &mut item.history {
					cache.filter_judgment(access, inferred_card, event).await?;
				}
			}
			if hidden {
				item.summary = None;
				item.error = None;
				item.acp = None;
				item.wait_reason = None;
				item.history.clear();
				item.topology = None;
				item.deliveries.clear();
				item.follow_ups.clear();
				for participant in &mut item.participants {
					participant.wait_reason = None;
				}
			} else if let Some(card_id) = inferred_card {
				if !item.deliveries.is_empty() {
					let mut filtered = Vec::with_capacity(item.deliveries.len());
					for delivery in item.deliveries.drain(..) {
						if cache
							.live_recipient_visible(
								access,
								card_id,
								&queue_name,
								&item.item_id,
								&delivery.recipient,
								now,
							)
							.await?
						{
							filtered.push(delivery);
						}
					}
					item.deliveries = filtered;
				}
				if !item.follow_ups.is_empty() {
					let mut filtered = Vec::with_capacity(item.follow_ups.len());
					for fu in item.follow_ups.drain(..) {
						if cache
							.live_recipient_visible(
								access,
								card_id,
								&queue_name,
								&item.item_id,
								&fu.requester,
								now,
							)
							.await?
						{
							filtered.push(fu);
						}
					}
					item.follow_ups = filtered;
				}
			}
		}
	}
	Ok(cache.unconfirmed)
}

#[derive(Default)]
struct LiveCardRecipients {
	members: BTreeMap<String, (Uuid, Option<Uuid>)>,
	node_tasks: BTreeMap<String, Vec<Uuid>>,
	cross_queue_links: BTreeMap<(String, String, String), Vec<Uuid>>,
}

#[derive(Default)]
pub(super) struct ReplayCache {
	threads: BTreeMap<Uuid, RowVisibility>,
	runs: BTreeMap<Uuid, bool>,
	card_runs: BTreeMap<(Uuid, Uuid), Option<RunMetadata>>,
	card_run_visibles: BTreeMap<Uuid, RowVisibility>,
	tasks: BTreeMap<Uuid, Option<(Task, RowVisibility)>>,
	subtasks: BTreeMap<Uuid, Vec<Uuid>>,
	layer_sources: BTreeMap<Uuid, Option<Uuid>>,
	thread_cards: BTreeMap<Uuid, Uuid>,
	card_subthreads: BTreeMap<Uuid, Vec<(Uuid, String, DateTime<Utc>)>>,
	thread_messages: BTreeMap<Uuid, Vec<Message>>,
	task_messages: BTreeMap<Uuid, Vec<Message>>,
	message_rows: BTreeMap<Uuid, Message>,
	messages: BTreeMap<Uuid, bool>,
	pub(super) unconfirmed: bool,
	topologies_at: BTreeMap<(Uuid, i64), Option<Event>>,
	node_handoffs_at: BTreeMap<(Uuid, String, String, i64), Option<Event>>,
	live_cards: BTreeMap<Uuid, Option<LiveCardRecipients>>,
}

impl ReplayCache {
	async fn filter_judgment(
		&mut self,
		access: &mut Access,
		card: Option<Uuid>,
		event: &mut QueueEvent,
	) -> Result<()> {
		let Some(report) = event.judgment_run.as_ref() else {
			return Ok(());
		};
		let Some(card) = card else {
			event.judgment_run = None;
			return Ok(());
		};
		for tool in &report.tools {
			if let Some(id) = tool.source_run
				&& !self.run_visible(access, card, id).await?
			{
				event.judgment_run = None;
				break;
			}
			if let Some(id) = tool.target
				&& !crate::apps::drives::repository::source_visible(access, id).await?
			{
				event.judgment_run = None;
				break;
			}
		}
		Ok(())
	}
	fn disclose(&mut self, status: &RowVisibility) -> bool {
		self.unconfirmed |= matches!(status, RowVisibility::Unconfirmed(_));
		*status == RowVisibility::Visible
	}

	async fn classify_row(&mut self, access: &mut Access, outcome: Result<bool>) -> Result<bool> {
		Ok(self.disclose(&access.classify_row(outcome).await?))
	}

	async fn thread_readable(&mut self, access: &mut Access, thread: Uuid) -> Result<bool> {
		let status = self.thread_status(access, thread).await?;
		Ok(self.disclose(&status))
	}

	async fn thread_status(&mut self, access: &mut Access, thread: Uuid) -> Result<RowVisibility> {
		if let Some(status) = self.threads.get(&thread) {
			return Ok(status.clone());
		}
		access.begin_row();
		let outcome = readable(access, thread).await;
		let status = access.classify_row(outcome).await?;
		self.threads.insert(thread, status.clone());
		Ok(status)
	}

	async fn run_visible(&mut self, access: &mut Access, card: Uuid, run_id: Uuid) -> Result<bool> {
		if let Some(&visible) = self.runs.get(&run_id) {
			return Ok(visible);
		}
		let root_tasks = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("parent_id").is_null())
			.to_owned();
		let run: Option<RunMetadata> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.and_where(
					Expr::col("thread_id")
						.eq(Expr::value(card))
						.or(Expr::col("task_id").in_subquery(root_tasks)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		let visible = match run {
			Some(run) => {
				access.begin_row();
				let outcome = access.run_visible(&run).await;
				match access.classify_row(outcome).await? {
					RowVisibility::Visible => true,
					RowVisibility::Unconfirmed(_) => {
						self.unconfirmed = true;
						false
					}
					RowVisibility::Hidden => false,
				}
			}
			None => false,
		};
		self.runs.insert(run_id, visible);
		Ok(visible)
	}

	async fn task_visible(
		&mut self,
		access: &mut Access,
		task_id: Uuid,
	) -> Result<Option<(Task, bool)>> {
		Ok(self
			.task_status(access, task_id)
			.await?
			.map(|(task, status)| (task, self.disclose(&status))))
	}

	async fn check_task(&mut self, access: &mut Access, task: &Task) -> Result<RowVisibility> {
		let thread = self.thread_status(access, task.thread_id).await?;
		if thread == RowVisibility::Hidden {
			return Ok(thread);
		}
		access.begin_row();
		let outcome = access.task_visible(task).await;
		Ok(thread.and(&access.classify_row(outcome).await?))
	}

	async fn task_status(
		&mut self,
		access: &mut Access,
		task_id: Uuid,
	) -> Result<Option<(Task, RowVisibility)>> {
		if let Some(cached) = self.tasks.get(&task_id) {
			return Ok(cached.clone());
		}
		let task: Option<Task> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		let entry = match task {
			Some(task) => {
				let visible = self.check_task(access, &task).await?;
				Some((task, visible))
			}
			None => None,
		};
		self.tasks.insert(task_id, entry.clone());
		Ok(entry)
	}

	async fn subtasks_at(
		&mut self,
		access: &mut Access,
		parent_task_id: Uuid,
		at: DateTime<Utc>,
	) -> Result<Vec<(Task, bool)>> {
		let child_ids = if let Some(cached) = self.subtasks.get(&parent_task_id) {
			cached.clone()
		} else {
			let rows: Vec<Task> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("tasks"))
					.and_where(Expr::col("parent_id").eq(Expr::value(parent_task_id)))
					.order_by(Alias::new("created_at"), Order::Asc)
					.order_by(Alias::new("id"), Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;
			let mut ids = Vec::with_capacity(rows.len());
			for task in rows {
				ids.push(task.id);
				if !self.tasks.contains_key(&task.id) {
					let visible = self.check_task(access, &task).await?;
					self.tasks.insert(task.id, Some((task, visible)));
				}
			}
			self.subtasks.insert(parent_task_id, ids.clone());
			ids
		};
		let mut out = Vec::new();
		for cid in child_ids {
			if let Some((task, visible)) = self.task_visible(access, cid).await?
				&& task.created_at <= at
			{
				out.push((task, visible));
			}
		}
		Ok(out)
	}

	async fn message_visible(&mut self, access: &mut Access, msg: &Message) -> Result<bool> {
		if let Some(&cached) = self.messages.get(&msg.id) {
			return Ok(cached);
		}
		let visible = if self.thread_readable(access, msg.thread_id).await? {
			access.begin_row();
			let outcome = access.message_visible(msg).await;
			match access.classify_row(outcome).await? {
				RowVisibility::Visible => true,
				RowVisibility::Unconfirmed(_) => {
					self.unconfirmed = true;
					false
				}
				RowVisibility::Hidden => false,
			}
		} else {
			false
		};
		self.messages.insert(msg.id, visible);
		Ok(visible)
	}

	async fn task_completion_messages(
		&mut self,
		access: &mut Access,
		task: &Task,
		at: DateTime<Utc>,
	) -> Result<Vec<(Message, bool)>> {
		if !self.task_messages.contains_key(&task.id) {
			let rows: Vec<Message> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("messages"))
					.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
					.and_where(
						Expr::cust("completion ->> 'task_id'").eq(Expr::value(task.id.to_string())),
					)
					.order_by(Alias::new("created_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;
			for row in &rows {
				self.message_rows.insert(row.id, row.clone());
			}
			self.task_messages.insert(task.id, rows);
		}
		let matching: Vec<Message> = self
			.task_messages
			.get(&task.id)
			.map(|rows| {
				rows.iter()
					.filter(|msg| msg.created_at <= at)
					.cloned()
					.collect()
			})
			.unwrap_or_default();
		let mut result = Vec::with_capacity(matching.len());
		for msg in matching {
			let visible = self.message_visible(access, &msg).await?;
			result.push((msg, visible));
		}
		Ok(result)
	}

	async fn message_by_id(
		&mut self,
		access: &mut Access,
		message_id: Uuid,
	) -> Result<Option<(Message, bool)>> {
		let msg = if let Some(cached) = self.message_rows.get(&message_id) {
			cached.clone()
		} else {
			let loaded: Option<Message> = crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("messages"))
					.and_where(Expr::col("id").eq(Expr::value(message_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?;
			let Some(msg) = loaded else {
				return Ok(None);
			};
			self.message_rows.insert(message_id, msg.clone());
			msg
		};
		let mut visible = self.message_visible(access, &msg).await?;
		if visible && let Some(completion) = &msg.completion {
			visible = matches!(
				self.task_visible(access, completion.task_id).await?,
				Some((_, true))
			);
		}
		Ok(Some((msg, visible)))
	}

	async fn layer_source(&mut self, access: &mut Access, task_id: Uuid) -> Result<Option<Uuid>> {
		if let Some(&cached) = self.layer_sources.get(&task_id) {
			return Ok(cached);
		}
		let source: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("source_task_id"))
				.from(Alias::new("execution_task_layer_sources"))
				.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		self.layer_sources.insert(task_id, source);
		Ok(source)
	}

	async fn check_tasks_and_sources(
		&mut self,
		access: &mut Access,
		roots: &[Task],
		at: DateTime<Utc>,
	) -> Result<(bool, bool)> {
		let mut any_task_or_source_denied = false;
		let mut any_message_denied = false;
		let mut visited = BTreeSet::new();
		let mut queue: Vec<Task> = roots.to_vec();
		while let Some(task) = queue.pop() {
			if !visited.insert(task.id) {
				continue;
			}
			let msgs = self.task_completion_messages(access, &task, at).await?;
			if msgs.iter().any(|(_, visible)| !visible) {
				any_message_denied = true;
			}
			for (subtask, visible) in self.subtasks_at(access, task.id, at).await? {
				if visible {
					if !visited.contains(&subtask.id) {
						queue.push(subtask);
					}
				} else {
					any_task_or_source_denied = true;
				}
			}
			for &dep_id in &task.dependencies {
				if !visited.contains(&dep_id) {
					match self.task_visible(access, dep_id).await? {
						Some((dep_task, true)) => queue.push(dep_task),
						_ => any_task_or_source_denied = true,
					}
				}
			}
			if let Some(src_id) = self.layer_source(access, task.id).await?
				&& !visited.contains(&src_id)
			{
				match self.task_visible(access, src_id).await? {
					Some((src_task, true)) => queue.push(src_task),
					_ => any_task_or_source_denied = true,
				}
			}
		}
		Ok((any_task_or_source_denied, any_message_denied))
	}

	async fn task_and_deps_visible(
		&mut self,
		access: &mut Access,
		task_id: Uuid,
		at: DateTime<Utc>,
	) -> Result<bool> {
		let Some((task, true)) = self.task_visible(access, task_id).await? else {
			return Ok(false);
		};
		let (task_or_source_denied, msg_denied) =
			self.check_tasks_and_sources(access, &[task], at).await?;
		Ok(!task_or_source_denied && !msg_denied)
	}

	async fn card_of_task_id(
		&mut self,
		access: &mut Access,
		task_id: Uuid,
	) -> Result<Option<Uuid>> {
		let thread_id = if let Some(Some((task, _))) = self.tasks.get(&task_id) {
			task.thread_id
		} else {
			let loaded: Option<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("id").eq(Expr::value(task_id)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			let Some(tid) = loaded else {
				return Ok(None);
			};
			tid
		};
		if let Some(&card) = self.thread_cards.get(&thread_id) {
			return Ok(Some(card));
		}
		let mut current = thread_id;
		for _ in 0..4 {
			let parent: Option<Option<Uuid>> = native::query_scalar(
				&Query::select()
					.column(Alias::new("card_thread_id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(current)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			match parent.flatten() {
				Some(p) => current = p,
				None => break,
			}
		}
		self.thread_cards.insert(thread_id, current);
		Ok(Some(current))
	}

	async fn item_link_threads_visible(
		&mut self,
		access: &mut Access,
		card: Uuid,
		queue: &str,
		item_id: &str,
		at: DateTime<Utc>,
	) -> Result<bool> {
		let subthreads = if let Some(cached) = self.card_subthreads.get(&card) {
			cached.clone()
		} else {
			let rows = native::query(
				&Query::select()
					.columns(["id", "title", "created_at"].map(Alias::new))
					.from(Alias::new("threads"))
					.and_where(Expr::col("card_thread_id").eq(Expr::value(card)))
					.and_where(Expr::col("deleted_at").is_null())
					.order_by(Alias::new("created_at"), Order::Asc)
					.order_by(Alias::new("id"), Order::Asc)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;
			let mut loaded = Vec::with_capacity(rows.len());
			for row in rows {
				loaded.push((
					row.try_get::<Uuid>("id")?,
					row.try_get::<String>("title")?,
					row.try_get::<DateTime<Utc>>("created_at")?,
				));
			}
			self.card_subthreads.insert(card, loaded.clone());
			loaded
		};
		let prefix = format!("{queue}/{item_id}/");
		for (thread_id, title, created_at) in subthreads {
			if created_at > at || !title.starts_with(&prefix) {
				continue;
			}
			if !self.thread_readable(access, thread_id).await? {
				return Ok(false);
			}
			let msgs = if let Some(cached) = self.thread_messages.get(&thread_id) {
				cached.clone()
			} else {
				let rows: Vec<Message> = crate::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("messages"))
						.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
						.order_by(Alias::new("created_at"), Order::Asc)
						.order_by(Alias::new("id"), Order::Asc)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;
				for msg in &rows {
					self.message_rows.insert(msg.id, msg.clone());
				}
				self.thread_messages.insert(thread_id, rows.clone());
				rows
			};
			for msg in msgs {
				if msg.created_at <= at && !self.message_visible(access, &msg).await? {
					return Ok(false);
				}
			}
		}
		Ok(true)
	}

	async fn card_run(
		&mut self,
		access: &mut Access,
		card: Uuid,
		run_id: Uuid,
	) -> Result<Option<RunMetadata>> {
		if let Some(cached) = self.card_runs.get(&(card, run_id)) {
			return Ok(cached.clone());
		}
		let child_threads = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("card_thread_id").eq(Expr::value(card)))
			.to_owned();
		let run: Option<RunMetadata> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.and_where(
					Expr::col("thread_id")
						.eq(Expr::value(card))
						.or(Expr::col("thread_id").in_subquery(child_threads)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		self.card_runs.insert((card, run_id), run.clone());
		Ok(run)
	}

	async fn card_run_visible(
		&mut self,
		access: &mut Access,
		card: Uuid,
		run_id: Uuid,
	) -> Result<Option<RunMetadata>> {
		let (run, status) = self.card_run_status(access, card, run_id).await?;
		Ok(run.filter(|_| self.disclose(&status)))
	}

	async fn card_run_status(
		&mut self,
		access: &mut Access,
		card: Uuid,
		run_id: Uuid,
	) -> Result<(Option<RunMetadata>, RowVisibility)> {
		let Some(run) = self.card_run(access, card, run_id).await? else {
			return Ok((None, RowVisibility::Hidden));
		};
		let status = if let Some(cached) = self.card_run_visibles.get(&run.id) {
			cached.clone()
		} else {
			access.begin_row();
			let outcome = access.run_visible(&run).await;
			let status = access.classify_row(outcome).await?;
			self.card_run_visibles.insert(run.id, status.clone());
			status
		};
		Ok((Some(run), status))
	}

	async fn topology_event_at(
		&mut self,
		access: &mut Access,
		card: Uuid,
		sequence: i64,
	) -> Result<Option<Event>> {
		if let Some(cached) = self.topologies_at.get(&(card, sequence)) {
			return Ok(cached.clone());
		}
		let event: Option<Event> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("events"))
				.and_where(Expr::col("thread_id").eq(Expr::value(card)))
				.and_where(Expr::col("kind").eq("topology.updated"))
				.and_where(Expr::col("sequence").lte(sequence))
				.order_by(Alias::new("sequence"), Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		self.topologies_at.insert((card, sequence), event.clone());
		Ok(event)
	}

	async fn node_handoff_at(
		&mut self,
		access: &mut Access,
		card: Uuid,
		revision: &serde_json::Value,
		seat: &str,
		sequence: i64,
	) -> Result<Option<Event>> {
		let key = (card, revision.to_string(), seat.to_owned(), sequence);
		if let Some(cached) = self.node_handoffs_at.get(&key) {
			return Ok(cached.clone());
		}
		let scoped_threads = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(
				Expr::col("id")
					.eq(Expr::value(card))
					.or(Expr::col("card_thread_id").eq(Expr::value(card))),
			)
			.to_owned();
		let handoffs: Vec<Event> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("events"))
				.and_where(Expr::col("thread_id").in_subquery(scoped_threads))
				.and_where(Expr::col("kind").eq("topology.node_handoff"))
				.and_where(Expr::col("sequence").lte(sequence))
				.order_by(Alias::new("sequence"), Order::Desc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let handoff = handoffs
			.into_iter()
			.find(|event| &event.data["revision"] == revision && event.data["seat"] == seat);
		self.node_handoffs_at.insert(key, handoff.clone());
		Ok(handoff)
	}

	async fn recipient_visible_at(
		&mut self,
		access: &mut Access,
		card: Uuid,
		sequence: i64,
		at: DateTime<Utc>,
		recipient: &str,
	) -> Result<bool> {
		let Some(topo) = self.topology_event_at(access, card, sequence).await? else {
			return Ok(true);
		};
		access.begin_row();
		let topo_outcome = access.event_visible(&topo).await;
		if !self.classify_row(access, topo_outcome).await? {
			return Ok(false);
		}
		if let Some(run_id) = topo.data["runs"][recipient]
			.as_str()
			.and_then(|s| s.parse::<Uuid>().ok())
		{
			let Some(run) = self.card_run_visible(access, card, run_id).await? else {
				return Ok(false);
			};
			if !self.task_and_deps_visible(access, run.task_id, at).await? {
				return Ok(false);
			}
		}
		if !topo.data["revision"].is_null()
			&& let Ok(doc) = serde_json::from_value::<aidash_domain::topology::Topology>(
				topo.data["document"].clone(),
			) && doc.participants.iter().any(
			|p| matches!(p, aidash_domain::topology::Participant::Node { id, .. } if id == recipient),
		) {
			let rev = topo.data["revision"].clone();
			if let Some(handoff) = self
				.node_handoff_at(access, card, &rev, recipient, sequence)
				.await?
			{
				access.begin_row();
				let handoff_outcome = access.event_visible(&handoff).await;
				if !self.classify_row(access, handoff_outcome).await? {
					return Ok(false);
				}
				if let Some(task_id) = handoff.data["task_id"]
					.as_str()
					.and_then(|s| s.parse::<Uuid>().ok())
					&& !self.task_and_deps_visible(access, task_id, at).await?
				{
					return Ok(false);
				}
			}
		}
		Ok(true)
	}

	async fn live_recipient_visible(
		&mut self,
		access: &mut Access,
		card: Uuid,
		queue: &str,
		item_id: &str,
		recipient: &str,
		now: DateTime<Utc>,
	) -> Result<bool> {
		let saved_loaded = if let Some(cached) = self.live_cards.get(&card) {
			cached.is_some()
		} else {
			let saved = crate::authorization::execution::conductor::saved(access, card).await?;
			let extracted = saved.map(|saved| {
				let mut out = LiveCardRecipients::default();
				for (id, member) in saved
					.runtime
					.members
					.iter()
					.chain(saved.runtime.draining_members.iter())
				{
					out.members.insert(id.clone(), (member.task, member.run));
				}
				for (task_id, seat) in &saved.runtime.node_tasks {
					out.node_tasks
						.entry(seat.clone())
						.or_default()
						.push(*task_id);
				}
				for q_rt in saved.runtime.queues.values() {
					for (ds_item_id, exec) in &q_rt.executions {
						let Some(link) = &exec.source_link else {
							continue;
						};
						let (Some(from_q), Some(from_item)) =
							(&link.from_queue, &link.from_item_id)
						else {
							continue;
						};
						let child_task = q_rt
							.state
							.items
							.get(ds_item_id)
							.and_then(|rec| rec.child_task_id);
						for entry in &exec.entries {
							if let Some(tid) = child_task {
								out.cross_queue_links
									.entry((from_q.clone(), from_item.clone(), entry.clone()))
									.or_default()
									.push(tid);
							}
						}
						for (p_name, part) in &exec.participants {
							let tasks = out
								.cross_queue_links
								.entry((from_q.clone(), from_item.clone(), p_name.clone()))
								.or_default();
							tasks.push(part.task);
							if let Some(tid) = child_task {
								tasks.push(tid);
							}
						}
					}
				}
				out
			});
			let has_saved = extracted.is_some();
			self.live_cards.insert(card, extracted);
			has_saved
		};

		if !saved_loaded {
			return self
				.recipient_visible_at(access, card, i64::MAX, now, recipient)
				.await;
		}
		let member = self
			.live_cards
			.get(&card)
			.and_then(Option::as_ref)
			.and_then(|live| live.members.get(recipient).copied());
		// A delivery is one disclosure. Delay recording silence until all
		// recipient Tasks and the bound Run have passed their refusal checks.
		let mut gate = RowVisibility::Visible;
		if let Some((_, Some(rid))) = member {
			gate = self.card_run_status(access, card, rid).await?.1;
			if gate == RowVisibility::Hidden {
				return Ok(false);
			}
		}
		let node_tasks = self
			.live_cards
			.get(&card)
			.and_then(Option::as_ref)
			.and_then(|live| live.node_tasks.get(recipient).cloned())
			.unwrap_or_default();
		let cross_tasks = self
			.live_cards
			.get(&card)
			.and_then(Option::as_ref)
			.and_then(|live| {
				live.cross_queue_links
					.get(&(queue.to_owned(), item_id.to_owned(), recipient.to_owned()))
					.cloned()
			})
			.unwrap_or_default();
		let mut roots = Vec::new();
		for tid in member
			.map(|(id, _)| id)
			.into_iter()
			.chain(node_tasks)
			.chain(cross_tasks)
		{
			let Some((task, status)) = self.task_status(access, tid).await? else {
				return Ok(false);
			};
			gate = gate.and(&status);
			if gate == RowVisibility::Hidden {
				return Ok(false);
			}
			roots.push(task);
		}
		if !self.disclose(&gate) {
			return Ok(false);
		}
		let (denied, messages_denied) = self.check_tasks_and_sources(access, &roots, now).await?;
		Ok(!denied && !messages_denied)
	}
}

async fn resolve_message_text_ref(
	access: &mut Access,
	text_ref: &MessageTextRef,
	msg: &Message,
) -> Result<Option<String>> {
	let raw: Option<String> = match text_ref.field {
		MessageTextField::Content => Some(msg.content.clone()),
		MessageTextField::OutcomeReason => msg
			.completion
			.as_ref()
			.and_then(|c| c.outcome_reason.clone()),
		MessageTextField::VerdictReason => msg
			.completion
			.as_ref()
			.and_then(|c| c.verdict.as_ref().map(|v| v.reason.clone())),
		MessageTextField::HarnessFailure => {
			native::query_scalar(
				&Query::select()
					.expr(Expr::cust("completion ->> 'harness_failure'"))
					.from(Alias::new("messages"))
					.and_where(Expr::col("id").eq(Expr::value(msg.id)))
					.and_where(Expr::cust("completion ->> 'harness_failure'").is_not_null())
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?
		}
	};
	Ok(raw.map(|source| text_ref.apply_to_source(&source)))
}

pub(super) async fn event_visible(
	access: &mut Access,
	card: Uuid,
	event: &Event,
	cache: &mut ReplayCache,
) -> Result<bool> {
	if event.thread_id != Some(card) {
		return Ok(false);
	}
	if !cache.thread_readable(access, card).await? {
		return Ok(false);
	}
	if let Some(run_id) = event.data["conductor_run_id"]
		.as_str()
		.and_then(|s| s.parse::<Uuid>().ok())
	{
		return cache.run_visible(access, card, run_id).await;
	}
	Ok(true)
}

pub(super) async fn reconstruct_at(
	access: &mut Access,
	card: Uuid,
	sequence: i64,
	at: DateTime<Utc>,
	cache: &mut ReplayCache,
) -> Result<Vec<WorkQueueSummary>> {
	if sequence <= 0 || !cache.thread_readable(access, card).await? {
		return Ok(Vec::new());
	}
	let events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("kind").eq(QUEUE_EVENT_KIND))
			.and_where(Expr::col("sequence").lte(sequence))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;

	let Some(latest) = events.last() else {
		return Ok(Vec::new());
	};
	if !event_visible(access, card, latest, cache).await? {
		return Ok(Vec::new());
	}

	let mut state = LedgerState::default();
	for event in events {
		let parsed: QueueLedgerEvent = serde_json::from_value(event.data)?;
		state.apply(&parsed, true);
	}
	if state.queues.is_empty() {
		return Ok(Vec::new());
	}

	let mut summaries = Vec::with_capacity(state.queues.len());
	for recorded_q in state.queues.into_values() {
		let queue_name = recorded_q.queue.clone();
		let mut items = Vec::with_capacity(recorded_q.items.len());
		for recorded_item in recorded_q.items.into_values() {
			let mut child_task_id = recorded_item.child_task_id;
			let mut follow_ups = recorded_item.follow_ups;
			let mut summary = None;
			let mut error = recorded_item.error.clone();
			let mut acp = recorded_item.acp.clone();
			let mut wait_reason = recorded_item.wait_reason.clone();
			let mut participants = recorded_item.participants.clone();
			let mut deliveries = recorded_item.deliveries.clone();
			let mut recorded_history = recorded_item.history.clone();

			let mut child_task: Option<Task> = None;
			let mut child_task_denied = false;
			if let Some(tid) = child_task_id {
				match cache.task_visible(access, tid).await? {
					Some((task, true)) => {
						child_task = Some(task);
					}
					_ => {
						child_task_denied = true;
					}
				}
			}

			let mut history = Vec::new();
			if child_task_denied {
				child_task_id = None;
				summary = None;
				error = None;
				acp = None;
				wait_reason = None;
				participants.clear();
				deliveries.clear();
				follow_ups.clear();
			} else {
				let mut any_participant_task_denied = false;
				let mut any_message_denied = false;
				let mut child_latest_msg: Option<(Message, bool)> = None;
				let mut root_tasks = Vec::new();

				if let Some(task) = &child_task {
					let msgs = cache.task_completion_messages(access, task, at).await?;
					if let Some(first) = msgs.first() {
						child_latest_msg = Some(first.clone());
					}
					root_tasks.push(task.clone());
				}

				for participant in &mut participants {
					if let Some(pt) = participant.task_id {
						match cache.task_visible(access, pt).await? {
							Some((pt_task, true)) => {
								root_tasks.push(pt_task);
							}
							_ => {
								any_participant_task_denied = true;
								participant.task_id = None;
								participant.wait_reason = None;
							}
						}
					}
				}

				let (subtree_or_source_denied, subtree_msg_denied) = cache
					.check_tasks_and_sources(access, &root_tasks, at)
					.await?;
				if subtree_or_source_denied {
					any_participant_task_denied = true;
				}
				if subtree_msg_denied {
					any_message_denied = true;
				}
				if !cache
					.item_link_threads_visible(
						access,
						card,
						&queue_name,
						&recorded_item.item_id,
						at,
					)
					.await?
				{
					any_message_denied = true;
				}

				if let Some(err_ref) = &recorded_item.error_ref {
					match cache.message_by_id(access, err_ref.message_id).await? {
						Some((msg, true)) => {
							error = resolve_message_text_ref(access, err_ref, &msg).await?;
						}
						_ => {
							any_message_denied = true;
							error = None;
						}
					}
				} else if let Some((msg, msg_visible)) = &child_latest_msg {
					if *msg_visible {
						if recorded_item.error_from_message {
							error = Some(msg.content.clone());
						}
					} else {
						any_message_denied = true;
					}
				} else if recorded_item.error_from_message {
					error = None;
				}

				if !any_participant_task_denied && !any_message_denied {
					if let Some((msg, true)) = &child_latest_msg
						&& recorded_item.status == QueueItemStatus::Completed
					{
						summary = Some(msg.content.clone());
					}
					history.reserve(recorded_history.len());
					let mut reason_denied = false;
					for mut rec_ev in recorded_history {
						if let Some(reason_ref) = &rec_ev.reason_ref {
							match cache.message_by_id(access, reason_ref.message_id).await? {
								Some((msg, true)) => {
									rec_ev.event.reason =
										resolve_message_text_ref(access, reason_ref, &msg).await?;
								}
								_ => {
									summary = None;
									error = None;
									acp = None;
									wait_reason = None;
									for participant in &mut participants {
										participant.wait_reason = None;
									}
									history.clear();
									deliveries.clear();
									follow_ups.clear();
									reason_denied = true;
									break;
								}
							}
						}
						cache
							.filter_judgment(access, Some(card), &mut rec_ev.event)
							.await?;
						history.push(rec_ev.event);
					}
					if !reason_denied && !deliveries.is_empty() {
						let mut filtered = Vec::with_capacity(deliveries.len());
						for delivery in deliveries.drain(..) {
							if cache
								.recipient_visible_at(
									access,
									card,
									sequence,
									at,
									&delivery.recipient,
								)
								.await?
							{
								filtered.push(delivery);
							}
						}
						deliveries = filtered;
					}
					if !reason_denied && !follow_ups.is_empty() {
						let mut filtered = Vec::with_capacity(follow_ups.len());
						for fu in follow_ups.drain(..) {
							if cache
								.recipient_visible_at(access, card, sequence, at, &fu.requester)
								.await?
							{
								filtered.push(fu);
							}
						}
						follow_ups = filtered;
					}
				} else {
					summary = None;
					error = None;
					acp = None;
					wait_reason = None;
					for participant in &mut participants {
						participant.wait_reason = None;
					}
					recorded_history.clear();
					deliveries.clear();
					follow_ups.clear();
				}
			}

			let topology = recorded_item
				.topology_hash
				.as_ref()
				.and_then(|hash| state.topologies.get(hash).cloned());

			items.push(ManifestEntry {
				wave_name: recorded_item.wave_name,
				attempts: recorded_item.attempts,
				wait_reason,
				revision: recorded_item.revision,
				participants,
				deliveries,
				follow_ups,
				history,
				topology,
				item_id: recorded_item.item_id,
				wave: recorded_item.wave,
				status: recorded_item.status,
				output_dir: recorded_item.output_dir,
				child_task_id,
				summary,
				error,
				acp,
			});
		}

		let counts = if items.is_empty() {
			recorded_q
				.counts_override
				.unwrap_or_else(|| QueueCounts::from_items(&items))
		} else {
			QueueCounts::from_items(&items)
		};

		summaries.push(WorkQueueSummary {
			capacity_waiting: recorded_q.capacity_waiting,
			queue: recorded_q.queue,
			current_wave: recorded_q.current_wave,
			total: counts.total,
			pending: counts.pending,
			running: counts.running,
			waiting_outage: counts.waiting_outage,
			completed: counts.completed,
			failed: counts.failed,
			fold_conflicts: counts.fold_conflicts,
			cancelled: counts.cancelled,
			current_concurrency: recorded_q.current_concurrency,
			max_concurrency: recorded_q.max_concurrency,
			circuit_broken: recorded_q.circuit_broken,
			intervention_hold: recorded_q.intervention_hold,
			// Replay keeps whether a hold was on, not its live detail.
			breaker_hold: None,
			pilot: None,
			sign_in_hold: recorded_q.sign_in_hold,
			outage_hold: recorded_q.outage_hold,
			profile_holds: recorded_q.profile_holds.unwrap_or_default(),
			evidence_gates_retired: recorded_q.evidence_gates_retired,
			items,
		});
	}

	Ok(summaries)
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn recipient_refusal_suppresses_silence_only_for_that_delivery() {
		use RowVisibility::*;
		let silent = Unconfirmed("peer".into());
		let mut cache = ReplayCache::default();
		for gate in [silent.and(&Hidden), Hidden.and(&silent)] {
			assert!(!cache.disclose(&gate));
			assert!(!cache.unconfirmed);
		}
		assert!(!cache.disclose(&silent.and(&Visible)));
		assert!(cache.unconfirmed);
		assert!(!cache.disclose(&Hidden));
		assert!(cache.unconfirmed);
	}

	fn sample_entry(item_id: &str, status: QueueItemStatus) -> ManifestEntry {
		ManifestEntry {
			wave_name: Some("Pages".into()),
			attempts: 1,
			wait_reason: None,
			revision: Some(2),
			participants: vec![QueueParticipant {
				id: "reader".into(),
				task_id: None,
				status: "running".into(),
				wait_reason: None,
			}],
			deliveries: vec![],
			follow_ups: vec![],
			history: vec![QueueEvent {
				judgment_run: None,
				seq: 1,
				operation: "enqueue".into(),
				from: Some("feeder".into()),
				to: Some("reader".into()),
				thread: Some("intake".into()),
				round: None,
				request_id: None,
				reason: None,
			}],
			topology: Some(
				json!({"participants": [{"id": "reader"}, {"id": "reviewer"}], "threads": []}),
			),
			item_id: item_id.into(),
			wave: "wave-1".into(),
			status,
			output_dir: format!("/work/queues/ocr/{item_id}/"),
			child_task_id: None,
			summary: Some("PRIVATE_LARGE_OUTPUT".into()),
			error: None,
			acp: None,
		}
	}

	#[test]
	fn canonical_sha256_ignores_object_key_order() {
		let a = json!({"b": 2, "a": {"y": 1, "x": [1, 2]}});
		let b = json!({"a": {"x": [1, 2], "y": 1}, "b": 2});
		assert_eq!(canonical_sha256(&a), canonical_sha256(&b));
	}

	#[test]
	fn deltas_deduplicate_topology_omit_summary_and_append_history_only() {
		let mut known = BTreeSet::new();
		let mut topologies = BTreeMap::new();
		let entry1 = sample_entry("p1", QueueItemStatus::Running);
		let entry2 = sample_entry("p2", QueueItemStatus::Pending);

		let h1 = classify_history(&entry1.history, &[]);
		let h2 = classify_history(&entry2.history, &[]);
		let d1 = diff_item(
			None,
			&entry1,
			SafeError::None,
			&h1,
			&mut known,
			&mut topologies,
		);
		let d2 = diff_item(
			None,
			&entry2,
			SafeError::None,
			&h2,
			&mut known,
			&mut topologies,
		);
		assert_eq!(topologies.len(), 1, "identical topology stored once");
		assert!(d1.topology_hash.is_some());
		assert_eq!(d1.topology_hash, d2.topology_hash);

		let serialized = serde_json::to_value(&d1).unwrap();
		assert!(
			!serialized.to_string().contains("PRIVATE_LARGE_OUTPUT"),
			"summary output must never be serialized into ledger deltas"
		);

		let mut state = LedgerState::default();
		let mut first_event = QueueLedgerEvent {
			conductor_run_id: None,
			summary: String::new(),
			has_failure: false,
			reasons: Vec::new(),
			topologies,
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				current_wave: FieldChange::diff(None, Some(&"wave-1".to_owned())),
				current_concurrency: Some(2),
				capacity_waiting: Some(true),
				items: vec![d1, d2],
				..QueueDelta::default()
			}],
			removed_queues: Vec::new(),
		};
		summarize_ledger_event(&mut first_event);
		assert!(first_event.summary.contains("waiting for Pod capacity"));
		assert!(!first_event.has_failure);
		state.apply(&first_event, true);

		// Second step: only p1 advances and adds one QueueEvent.
		let mut next_entry1 = entry1.clone();
		next_entry1.status = QueueItemStatus::Completed;
		next_entry1.history.push(QueueEvent {
			judgment_run: None,
			seq: 2,
			operation: "ask".into(),
			from: Some("reader".into()),
			to: Some("reviewer".into()),
			thread: Some("review".into()),
			round: Some(1),
			request_id: Some("req-1".into()),
			reason: None,
		});
		let mut new_topologies = BTreeMap::new();
		let h1_next = classify_history(&next_entry1.history, &[]);
		let d1_next = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&next_entry1,
			SafeError::None,
			&h1_next,
			&mut state.known_topologies,
			&mut new_topologies,
		);
		assert!(
			new_topologies.is_empty(),
			"unchanged topology is not copied"
		);
		assert!(d1_next.topology_hash.is_none());
		assert!(d1_next.wave.is_none());
		assert!(d1_next.output_dir.is_none());
		assert_eq!(d1_next.status, Some(QueueItemStatus::Completed));
		assert_eq!(d1_next.history_added.len(), 1);
		assert_eq!(d1_next.history_added[0].event.seq, 2);
		assert!(d1_next.history_reset.is_none());

		let d2_unchanged = diff_item(
			Some(&state.queues["ocr"].items["p2"]),
			&entry2,
			SafeError::None,
			&h2,
			&mut state.known_topologies,
			&mut new_topologies,
		);
		assert!(d2_unchanged.is_empty());
	}

	#[test]
	fn profile_holds_replay_as_they_were_and_old_events_have_none() {
		let hold = |kind, generation| ProfileHoldRecord {
			hold_id: Uuid::from_u128(u128::from(generation)),
			profile: aidash_domain::external_agent::AcpProfileKey::new(
				"acme",
				"alice",
				aidash_domain::external_agent::Harness::ClaudeCode,
			)
			.unwrap(),
			kind,
			hold_generation: generation,
			credential_generation: 1,
			reason: "sign in".into(),
			resets_at: None,
			expired: false,
		};
		let both = vec![
			hold(ProfileHoldKind::SignIn, 1),
			hold(ProfileHoldKind::AllowanceOutage, 2),
		];
		let one = vec![both[1].clone()];
		let mut state = LedgerState::default();
		let mut step = |holds: Option<&Vec<ProfileHoldRecord>>| {
			let before = state
				.queues
				.get("ocr")
				.and_then(|queue| queue.profile_holds.clone());
			let mut event = QueueLedgerEvent {
				queues: vec![QueueDelta {
					queue: "ocr".into(),
					profile_holds: FieldChange::diff(before.as_ref(), holds),
					..QueueDelta::default()
				}],
				..QueueLedgerEvent::default()
			};
			summarize_ledger_event(&mut event);
			// What was stored is what replays.
			let stored: QueueLedgerEvent =
				serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
			state.apply(&stored, true);
			(event.summary, state.queues["ocr"].profile_holds.clone())
		};
		let (summary, replayed) = step(Some(&both));
		assert_eq!(replayed.as_ref(), Some(&both));
		assert!(summary.contains("sign-in required"), "{summary}");
		assert!(summary.contains("allowance used up"), "{summary}");
		// One release leaves the other hold.
		assert_eq!(step(Some(&one)).1, Some(one));
		assert_eq!(step(None).1, None);

		let old: QueueLedgerEvent = serde_json::from_value(
			json!({"summary": "", "queues": [{"queue": "old", "circuit_broken": true}]}),
		)
		.unwrap();
		let mut state = LedgerState::default();
		state.apply(&old, true);
		assert_eq!(state.queues["old"].profile_holds, None);
	}

	#[test]
	fn field_change_roundtrips_set_and_clear_unambiguously() {
		let set = FieldChange::Set("waiting".to_owned());
		let clear: FieldChange<String> = FieldChange::Clear;
		let set_json = serde_json::to_value(&set).unwrap();
		let clear_json = serde_json::to_value(&clear).unwrap();
		assert_eq!(
			serde_json::from_value::<FieldChange<String>>(set_json).unwrap(),
			set
		);
		assert_eq!(
			serde_json::from_value::<FieldChange<String>>(clear_json).unwrap(),
			clear
		);
	}

	#[test]
	fn message_derived_errors_and_history_reasons_redact_without_inline_leaks() {
		let msg_id = Uuid::new_v4();
		let long_secret = format!("SECRET_PARTICIPANT_PAYLOAD_{}", "x".repeat(600));
		let candidates = vec![CandidateMessage {
			id: msg_id,
			content: long_secret.clone(),
			outcome_reason: Some("SECRET_OUTCOME_REASON".into()),
			verdict_reason: Some("SECRET_VERDICT_REASON".into()),
			harness_failure: None,
		}];

		let wrapped = format!("Failed 2 times for infrastructure reasons: {long_secret}");
		let mut entry = sample_entry("p1", QueueItemStatus::Failed);
		entry.error = Some(wrapped.clone());
		entry.history.push(QueueEvent {
			judgment_run: None,
			seq: 2,
			operation: "host_return".into(),
			from: Some("reviewer".into()),
			to: Some("reader".into()),
			thread: None,
			round: None,
			request_id: Some("req-1".into()),
			reason: Some("The Goal is impossible: SECRET_VERDICT_REASON".into()),
		});

		let safe_error = classify_safe_error(&entry, &candidates);
		let history = classify_history(&entry.history, &candidates);
		let mut known = BTreeSet::new();
		let mut topologies = BTreeMap::new();
		let delta = diff_item(
			None,
			&entry,
			safe_error,
			&history,
			&mut known,
			&mut topologies,
		);
		let serialized = serde_json::to_string(&delta).unwrap();
		assert!(!serialized.contains("SECRET_PARTICIPANT_PAYLOAD"));
		assert!(!serialized.contains("SECRET_VERDICT_REASON"));
		assert!(matches!(delta.error_ref, Some(FieldChange::Set(_))));

		if let Some(FieldChange::Set(err_ref)) = &delta.error_ref {
			assert_eq!(err_ref.apply_to_source(&long_secret), wrapped);
		}
		assert_eq!(
			delta.history_added[1]
				.reason_ref
				.as_ref()
				.unwrap()
				.apply_to_source("SECRET_VERDICT_REASON"),
			"The Goal is impossible: SECRET_VERDICT_REASON"
		);

		let truncated = truncate_chars(&long_secret, MAX_STORED_ERROR_CHARS);
		let matched_trunc =
			classify_message_text(&candidates, &truncated).expect("truncated secret matches");
		assert_eq!(matched_trunc.apply_to_source(&long_secret), truncated);
	}

	#[test]
	fn delivery_only_delta_captures_decision_changes_without_private_text_or_ids() {
		let d_undecided: DeliveryView = serde_json::from_value(json!({
			"recipient": "collector",
			"state": "undecided",
			"version": 0,
			"evidence": "verified"
		}))
		.unwrap();
		let d_hold: DeliveryView = serde_json::from_value(json!({
			"recipient": "collector",
			"state": "on_hold",
			"version": 1,
			"reason": "unconfirmed_reply",
			"evidence": "verified"
		}))
		.unwrap();
		let d_accept: DeliveryView = serde_json::from_value(json!({
			"recipient": "collector",
			"state": "accepted",
			"version": 2,
			"evidence": "verified"
		}))
		.unwrap();

		let mut known = BTreeSet::new();
		let mut topologies = BTreeMap::new();
		let mut entry = sample_entry("p1", QueueItemStatus::Completed);
		entry.deliveries = vec![d_undecided.clone()];
		let h = classify_history(&entry.history, &[]);

		let d1 = diff_item(
			None,
			&entry,
			SafeError::None,
			&h,
			&mut known,
			&mut topologies,
		);
		assert_eq!(d1.deliveries.as_ref(), Some(&vec![d_undecided]));
		let d1_json = serde_json::to_string(&d1).unwrap();
		assert!(!d1_json.contains("PRIVATE_LARGE_OUTPUT"));
		assert!(!d1_json.contains("delivery_ref"));
		assert!(!d1_json.contains("explanation"));

		let mut state = LedgerState::default();
		let mut ev1 = QueueLedgerEvent {
			topologies,
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d1],
				..QueueDelta::default()
			}],
			..QueueLedgerEvent::default()
		};
		summarize_ledger_event(&mut ev1);
		state.apply(&ev1, true);

		// Repeating identical deliveries produces an empty delta.
		let mut new_topologies = BTreeMap::new();
		let d_same = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&entry,
			SafeError::None,
			&h,
			&mut state.known_topologies,
			&mut new_topologies,
		);
		assert!(d_same.is_empty());

		// Changing only deliveries captures a non-empty delta and non-empty summary.
		let mut held_entry = entry.clone();
		held_entry.deliveries = vec![d_hold.clone()];
		let d2 = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&held_entry,
			SafeError::None,
			&h,
			&mut state.known_topologies,
			&mut new_topologies,
		);
		assert!(!d2.is_empty());
		assert!(d2.status.is_none());
		assert_eq!(d2.deliveries.as_ref(), Some(&vec![d_hold]));
		let mut ev2 = QueueLedgerEvent {
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d2],
				..QueueDelta::default()
			}],
			..QueueLedgerEvent::default()
		};
		summarize_ledger_event(&mut ev2);
		assert_eq!(ev2.summary, "Queue ocr: 1 updated");
		assert!(!ev2.has_failure);
		assert!(ev2.reasons.is_empty());
		state.apply(&ev2, true);

		let mut accepted_entry = held_entry.clone();
		accepted_entry.deliveries = vec![d_accept.clone()];
		let d3 = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&accepted_entry,
			SafeError::None,
			&h,
			&mut state.known_topologies,
			&mut new_topologies,
		);
		assert!(!d3.is_empty());
		assert_eq!(d3.deliveries.as_ref(), Some(&vec![d_accept.clone()]));
		let ev3 = QueueLedgerEvent {
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d3],
				..QueueDelta::default()
			}],
			..QueueLedgerEvent::default()
		};
		state.apply(&ev3, true);
		assert_eq!(state.queues["ocr"].items["p1"].deliveries, vec![d_accept]);
	}

	#[test]
	fn judgment_hold_resumed_and_evidence_checked_summarize_safely_and_redact_private_text() {
		let mut state = LedgerState::default();
		let mut topologies = BTreeMap::new();
		let mut entry = sample_entry("p1", QueueItemStatus::Running);
		let first_history = classify_history(&entry.history, &[]);
		let d0 = diff_item(
			None,
			&entry,
			SafeError::None,
			&first_history,
			&mut state.known_topologies,
			&mut topologies,
		);
		let mut first_event = QueueLedgerEvent {
			conductor_run_id: None,
			summary: String::new(),
			has_failure: false,
			reasons: Vec::new(),
			topologies,
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d0],
				..QueueDelta::default()
			}],
			removed_queues: Vec::new(),
		};
		summarize_ledger_event(&mut first_event);
		state.apply(&first_event, true);

		// Step 2: item enters Judgment Hold with Pending status and evidence count summary.
		entry.status = QueueItemStatus::Pending;
		entry.wait_reason = Some("Waiting for access decision".into());
		entry.history.push(QueueEvent {
			judgment_run: None,
			seq: 2,
			operation: "evidence_checked".into(),
			from: None,
			to: None,
			thread: None,
			round: None,
			request_id: None,
			reason: Some("1/2 verified; 1 unavailable".into()),
		});
		entry.history.push(QueueEvent {
			judgment_run: None,
			seq: 3,
			operation: "judgment_hold".into(),
			from: None,
			to: None,
			thread: None,
			round: None,
			request_id: None,
			reason: Some("Waiting for access decision".into()),
		});

		let mut topologies_2 = BTreeMap::new();
		let h2 = classify_history(&entry.history, &[]);
		let d2 = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&entry,
			SafeError::None,
			&h2,
			&mut state.known_topologies,
			&mut topologies_2,
		);
		let mut hold_event = QueueLedgerEvent {
			conductor_run_id: None,
			summary: String::new(),
			has_failure: false,
			reasons: Vec::new(),
			topologies: topologies_2,
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d2],
				..QueueDelta::default()
			}],
			removed_queues: Vec::new(),
		};
		summarize_ledger_event(&mut hold_event);
		assert!(!hold_event.has_failure);
		assert!(hold_event.reasons.is_empty());
		assert!(hold_event.summary.contains("1 pending"));
		assert!(hold_event.summary.contains("1 judgment hold"));
		assert!(hold_event.summary.contains("1 evidence checked"));
		assert!(!hold_event.summary.contains("p1"));
		state.apply(&hold_event, true);

		// Step 3: access restored, judgment resumed and evidence rechecked.
		entry.status = QueueItemStatus::Running;
		entry.wait_reason = Some("Waiting for Goal Judge".into());
		entry.history.push(QueueEvent {
			judgment_run: None,
			seq: 4,
			operation: "judgment_resumed".into(),
			from: None,
			to: None,
			thread: None,
			round: None,
			request_id: None,
			reason: Some("Required access restored".into()),
		});
		entry.history.push(QueueEvent {
			judgment_run: None,
			seq: 5,
			operation: "evidence_checked".into(),
			from: None,
			to: None,
			thread: None,
			round: None,
			request_id: None,
			reason: Some("2/2 verified".into()),
		});

		let mut topologies_3 = BTreeMap::new();
		let h3 = classify_history(&entry.history, &[]);
		let d3 = diff_item(
			Some(&state.queues["ocr"].items["p1"]),
			&entry,
			SafeError::None,
			&h3,
			&mut state.known_topologies,
			&mut topologies_3,
		);
		let mut resume_event = QueueLedgerEvent {
			conductor_run_id: None,
			summary: String::new(),
			has_failure: false,
			reasons: Vec::new(),
			topologies: topologies_3,
			queues: vec![QueueDelta {
				queue: "ocr".into(),
				items: vec![d3],
				..QueueDelta::default()
			}],
			removed_queues: Vec::new(),
		};
		summarize_ledger_event(&mut resume_event);
		assert!(!resume_event.has_failure);
		assert!(resume_event.summary.contains("1 running"));
		assert!(resume_event.summary.contains("1 judgment resumed"));
		assert!(resume_event.summary.contains("1 evidence checked"));
		assert!(!resume_event.summary.contains("1 judgment hold"));

		// Any history reason matching a private message is still redacted into reason_ref.
		let msg_id = Uuid::new_v4();
		let candidates = vec![CandidateMessage {
			id: msg_id,
			content: "PRIVATE_SOURCE_PATH_SECRET".into(),
			outcome_reason: None,
			verdict_reason: None,
			harness_failure: None,
		}];
		let leaked_history = classify_history(
			&[QueueEvent {
				judgment_run: None,
				seq: 1,
				operation: "judgment_hold".into(),
				from: None,
				to: None,
				thread: None,
				round: None,
				request_id: None,
				reason: Some("PRIVATE_SOURCE_PATH_SECRET".into()),
			}],
			&candidates,
		);
		let serialized = serde_json::to_string(&leaked_history).unwrap();
		assert!(!serialized.contains("PRIVATE_SOURCE_PATH_SECRET"));
		assert!(leaked_history[0].reason_ref.is_some());
	}
}
