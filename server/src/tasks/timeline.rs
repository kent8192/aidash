//! What the Runs of a Task did, step by step (ADR 0291). The Graph View draws it, live from the
//! event stream and later from the whole timeline.
use super::*;
use crate::models::{RunActivities, TaskRuns};
use reinhardt::db::orm::Model;
use std::collections::BTreeMap;

/// How far the clocks of two Workers may be apart. A step carries the time of whoever saw it.
const CLOCK_SKEW: std::time::Duration = std::time::Duration::from_secs(10);

fn step(row: &RunActivities) -> Value {
	json!({
		"id": row.id,
		"run_id": row.run_id,
		"sequence": row.sequence,
		"harness_kind": row.harness_kind,
		"activity_kind": row.activity_kind,
		"label": row.label,
		"status": row.status,
		"started_at": row.started_at,
		"finished_at": row.finished_at,
		"input_tokens": row.input_tokens,
		"output_tokens": row.output_tokens,
		"cost_nanocredits": row.cost_nanocredits,
		"source_bytes_read": row.source_bytes_read,
		"payload": row.payload,
	})
}

/// The smallest id that a step recorded a little before `id` can have. Ids are ordered by time.
fn shortly_before(id: Uuid) -> Uuid {
	let Some((seconds, nanos)) = id.get_timestamp().map(|at| at.to_unix()) else {
		return Uuid::nil();
	};
	let at = std::time::Duration::new(seconds, nanos).saturating_sub(CLOCK_SKEW);
	uuid::Builder::from_unix_timestamp_millis(
		u64::try_from(at.as_millis()).unwrap_or_default(),
		&[0; 10],
	)
	.into_uuid()
}

/// Steps of a Task in the order they were recorded, and when one of its Runs changed last. With
/// `after`, only those since shortly before that step. The caller has checked who is asking.
pub(crate) async fn steps(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	task: TaskId,
	after: Option<Uuid>,
) -> crate::Result<(Vec<(Uuid, Value)>, Option<DateTime<Utc>>)> {
	store
		.workspace_tx(outside, ws, async |tx| {
			let mut query = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws.get()))
				.filter(RunActivities::field_task_id().eq(task.get()));
			if let Some(id) = after {
				query = query.filter(RunActivities::field_id().gte(shortly_before(id)));
			}
			let rows = query.order_by(&["id"]).all_with_executor(tx).await?;
			let changed = TaskRuns::objects()
				.filter(TaskRuns::field_workspace_id().eq(ws.get()))
				.filter(TaskRuns::field_task_id().eq(task.get()))
				.order_by(&["-updated_at"])
				.limit(1)
				.all_with_executor(tx)
				.await?
				.pop()
				.map(|row| row.updated_at);
			Ok((
				rows.iter().map(|row| (row.id, step(row))).collect(),
				changed,
			))
		})
		.await
}

/// A Task with its Goals and its Runs, each with the engine that executes it.
pub(super) fn detail(state: &WorkspaceState, id: TaskId) -> Result<Value> {
	let task = state.task(id)?;
	let mut view = serde_json::to_value(&task.task)?;
	view["runs"] = task
		.runs
		.values()
		.map(|run| {
			let mut row = serde_json::to_value(run)?;
			// Nothing tells any more what executed a Run whose Agent left the Registry before it
			// ever started.
			row["engine_kind"] = json!(
				state
					.harness_kind(run)
					.unwrap_or(aidash_domain::HarnessKind::InternalModel)
			);
			Ok(row)
		})
		.collect::<Result<Value>>()?;
	view["goals"] = json!(task.goals);
	Ok(view)
}

/// When each Run began and changed last, and the exclusive work that it held before.
struct Past {
	times: BTreeMap<Uuid, (DateTime<Utc>, DateTime<Utc>)>,
	claims: Vec<aidash_domain::WorkClaim>,
}

impl Past {
	async fn read(
		store: &Store,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		task: TaskId,
	) -> crate::Result<Self> {
		let rows = store
			.workspace_tx(outside, ws, async |tx| {
				Ok(TaskRuns::objects()
					.filter(TaskRuns::field_workspace_id().eq(ws.get()))
					.filter(TaskRuns::field_task_id().eq(task.get()))
					.all_with_executor(tx)
					.await?)
			})
			.await?;
		let mut past = Self {
			times: BTreeMap::new(),
			claims: Vec::new(),
		};
		for row in rows {
			past.times
				.insert(row.id, (row.created_at, row.phase_changed_at));
			past.claims.extend(crate::tasks_db::past_claims(&row)?);
		}
		past.claims
			.sort_unstable_by_key(|claim| (claim.initial_granted_at, claim.id));
		Ok(past)
	}

	/// A Run that began after the Task was read is not in `task`, so each one there has a row.
	fn date(&self, task: &mut Value) -> crate::Result<()> {
		for run in task["runs"].as_array_mut().into_iter().flatten() {
			let id: Uuid = serde_json::from_value(run["id"].clone())?;
			if let Some((created, changed)) = self.times.get(&id) {
				run["created_at"] = json!(created);
				run["phase_changed_at"] = json!(changed);
			}
		}
		Ok(())
	}
}

/// One Task as it is now.
pub(super) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Reply> {
	let (person, run) = (actor.person, actor.run);
	let mut view = store
		.read_workspace(outside, ws, move |state, now| {
			state.access(person)?;
			if let Some(auth) = run {
				state.participant(auth, now)?;
			}
			detail(state, id)
		})
		.await?;
	Past::read(store, outside, ws, id).await?.date(&mut view)?;
	Reply::json(view)
}

pub(super) async fn timeline(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Reply> {
	let (person, run) = (actor.person, actor.run);
	let mut view = store
		.read_workspace(outside, ws, move |state, now| {
			state.access(person)?;
			if let Some(auth) = run {
				state.participant(auth, now)?;
			}
			let messages = state.thread(person, id)?;
			let messages = json!(messages);
			let task = state.task(id)?;
			let mut approvals = approvals::list(state, person, &approvals::names(state))?;
			approvals.retain(|approval| approval["task_id"] == json!(id));
			Ok(json!({
				"task": detail(state, id)?,
				"messages": messages,
				"claims": task.claims,
				"artifacts": artifacts::listed(task),
				"candidates": task.candidates,
				"judgments": task.judgments,
				"approvals": approvals,
			}))
		})
		.await?;
	let (steps, _) = steps(store, outside, ws, id, None).await?;
	let mut steps: Vec<_> = steps.into_iter().map(|(_, step)| step).collect();
	// They are shown by when they happened, which is not when they were recorded.
	steps.sort_by(|a, b| a["started_at"].as_str().cmp(&b["started_at"].as_str()));
	view["activities"] = json!(steps);
	let past = Past::read(store, outside, ws, id).await?;
	past.date(&mut view["task"])?;
	// One entry for each grant that somebody else has had since. `claims` has the latest of each.
	view["past_claims"] = json!(past.claims);
	Reply::json(view)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_step_of_a_worker_whose_clock_is_behind_is_still_found() {
		let at = |ms: u64| uuid::Builder::from_unix_timestamp_millis(ms, &[9; 10]).into_uuid();
		let seen = at(1_800_000_000_000);
		assert!(shortly_before(seen) <= at(1_799_999_995_000));
		assert!(shortly_before(seen) > at(1_799_999_980_000));
	}
}
