//! What a job saw of its harness. It becomes rows of the Run's activity (ADR 0291).
use super::*;
use crate::coordination;
use aidash_application::coordination::ToolStep;
use aidash_domain::provider::{strip_nul, strip_nul_text};

mod calls;
pub(super) use calls::OpenCall;

/// The arguments of a source that a reading names.
const SOURCE: [&str; 5] = ["tool", "file_id", "artifact_id", "version", "path"];

/// What a record becomes.
enum Taken {
	Step(NewActivity),
	Tool(Box<ToolStep>),
}

#[derive(Debug, Clone, Deserialize)]
pub struct Record {
	/// Counts from 1 in every job.
	pub sequence: u64,
	/// `client`, `live`, or `replayed` for what a restored session tells again.
	pub source: String,
	/// `None` if the clock of the job gave no usable time.
	pub observed_at_unix_ms: Option<i64>,
	pub method: String,
	#[serde(default)]
	pub payload: Value,
}

/// Take in what the job of a turn has seen, each record once. What happened is recorded even when
/// the Run has been taken away meanwhile; the answer then tells the job to end.
pub async fn observe(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	records: Vec<Record>,
) -> Result<Option<Cut>> {
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| {
			let mut exchange = Exchange::load(state, auth)?;
			let why = cut(state, auth, now)?;
			let Some(open) = exchange.turn_mut(operation) else {
				return Ok(Some(why.unwrap_or(Cut::Stop)));
			};
			let mut progressed = false;
			for mut record in records {
				if open.seen.is_some_and(|seen| record.sequence <= seen) {
					continue;
				}
				open.seen = Some(record.sequence);
				if record.source == "replayed" {
					continue;
				}
				strip_nul(&mut record.payload);
				match take_in(open, record, now) {
					Some(Taken::Step(row)) => {
						progressed = true;
						state.record_activity(auth.task_id, auth.run_id, row)?;
					}
					Some(Taken::Tool(step)) => {
						// Coordination tools record their own progress. Replayed calls,
						// session usage updates and Peer Wait itself are not new work.
						progressed |= !open.calls.iter().any(|call| call.reports_ours(&step));
						state.record_tool_step(auth.task_id, auth.run_id, *step)?;
					}
					None => {}
				}
			}
			if progressed && why.is_none() && open.urgent_cancel.is_none() {
				coordination::progressed(state, auth, now)?;
			}
			exchange.save(state, auth)?;
			Ok(why)
		},
	)
	.await
}

/// The row that a record makes, if people are to see it.
fn take_in(open: &mut Open, record: Record, now: DateTime<Utc>) -> Option<Taken> {
	let at = record
		.observed_at_unix_ms
		.and_then(DateTime::from_timestamp_millis)
		.unwrap_or(now);
	let payload = &record.payload;
	let harness = open.agent.harness.into();
	let text = |key: &str| payload[key].as_str().map(str::to_owned);
	let row = |kind, label: String, status, payload| NewActivity {
		kind,
		label,
		status,
		started_at: at,
		finished_at: None,
		usage: ActivityUsage::default(),
		payload,
	};
	match record.method.as_str() {
		"model_reported" => {
			open.model = text("model")
				.filter(|model| !model.is_empty())
				.or(open.model.take());
			None
		}
		"source_read" => {
			let label = text("tool").unwrap_or_else(|| "file_read".into());
			let mut read = row(
				RunActivityKind::SourceRead,
				label,
				Some("done".into()),
				select(payload, &SOURCE),
			);
			read.finished_at = Some(at);
			read.usage.source_bytes_read =
				payload["source_bytes_read"].as_u64().unwrap_or_default();
			Some(Taken::Step(read))
		}
		"session/request_permission" => {
			if !is_rejected(payload) {
				return None;
			}
			let call = &payload["toolCall"];
			let update = row(
				RunActivityKind::ToolUpdate,
				title(call),
				Some("rejected".into()),
				Map::new(),
			);
			calls::take_in(&mut open.calls, harness, call, update)
		}
		"session/update" => match payload["sessionUpdate"].as_str()? {
			"tool_call" => calls::take_in(
				&mut open.calls,
				harness,
				payload,
				row(
					RunActivityKind::ToolCall,
					title(payload),
					text("status"),
					Map::new(),
				),
			),
			"tool_call_update" => calls::take_in(
				&mut open.calls,
				harness,
				payload,
				row(
					RunActivityKind::ToolUpdate,
					title(payload),
					text("status"),
					Map::new(),
				),
			),
			update @ ("plan" | "plan_update" | "plan_removed") => Some(Taken::Step(row(
				RunActivityKind::PlanUpdate,
				update.into(),
				None,
				select(payload, &["entries", "plan", "planId"]),
			))),
			"usage_update" => {
				if let (Some(used), Some(size)) =
					(payload["used"].as_u64(), payload["size"].as_u64())
				{
					open.context = Some((used, size));
				}
				None
			}
			_ => None,
		},
		_ => None,
	}
}

fn title(call: &Value) -> String {
	let mut title = call["title"].as_str().unwrap_or_default().to_owned();
	strip_nul_text(&mut title);
	if title.trim().is_empty() {
		title = "tool".into();
	}
	title
}

fn select(from: &Value, keys: &[&str]) -> Map<String, Value> {
	keys.iter()
		.filter_map(|key| {
			let value = from.get(key).filter(|value| !value.is_null())?;
			Some(((*key).to_owned(), value.clone()))
		})
		.collect()
}

/// Whether the sandbox said no: it chose an option that rejects, or none.
fn is_rejected(payload: &Value) -> bool {
	let outcome = &payload["response"]["outcome"];
	if outcome["outcome"] == "cancelled" {
		return true;
	}
	let chosen = &outcome["optionId"];
	!chosen.is_null()
		&& payload["options"].as_array().is_some_and(|options| {
			options.iter().any(|option| {
				option["optionId"] == *chosen
					&& option["kind"]
						.as_str()
						.is_some_and(|kind| kind.starts_with("reject"))
			})
		})
}
