//! What the Runs of a Task did, step by step (ADR 0291). The Graph View draws it, live from the
//! event stream and later from the whole timeline.
use super::*;
use crate::{
	database::native::Row,
	models::{RunActivities, Tasks},
};
use aidash_domain::{
	RunActivityContent,
	ids::ActivityId,
	run_activity::{RunActivityDetail, SharedSource},
};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{AtomicTransaction as Tx, Model, execution::convert_values},
	},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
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
		.look(outside, ws, async |tx, _| {
			let steps = recorded(tx, ws, task, after).await?;
			// orm-query-exception: an aggregate. Every open page asks each second, and a whole row
			// brings the conversation of its Run.
			let (sql, args) = Query::select()
				.expr_as(Expr::cust("MAX(updated_at)"), Alias::new("changed"))
				.from(Alias::new("task_runs"))
				.and_where(Expr::col(Alias::new("workspace_id")).eq(Expr::value(ws.get())))
				.and_where(Expr::col(Alias::new("task_id")).eq(Expr::value(task.get())))
				.build(PostgresQueryBuilder);
			let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?;
			Ok((steps, Row::from_backend(row).try_get("changed")?))
		})
		.await
}

async fn recorded(
	tx: &mut Tx,
	ws: WorkspaceId,
	task: TaskId,
	after: Option<Uuid>,
) -> crate::Result<Vec<(Uuid, Value)>> {
	let mut query = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws.get()))
		.filter(RunActivities::field_task_id().eq(task.get()));
	if let Some(id) = after {
		query = query.filter(RunActivities::field_id().gte(shortly_before(id)));
	}
	let rows = query.order_by(&["id"]).all_with_executor(tx).await?;
	Ok(rows.iter().map(|row| (row.id, step(row))).collect())
}

/// A Task with its Goals and its Runs, each with the engine that executes it and with what it waits
/// for if its phase does not tell. [`date`] adds what only the rows know.
pub(super) fn detail(state: &WorkspaceState, id: TaskId, now: DateTime<Utc>) -> Result<Value> {
	let task = state.task(id)?;
	let waits = state.wait_details(id, now)?;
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
			row["wait_detail"] = json!(waits.get(&run.id));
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
	async fn read(tx: &mut Tx, ws: WorkspaceId, task: TaskId) -> crate::Result<Self> {
		let rows = crate::tasks_db::past(tx, ws.get(), task.get()).await?;
		let mut past = Self {
			times: BTreeMap::new(),
			claims: Vec::new(),
		};
		for row in rows {
			past.times.insert(row.run, row.times);
			past.claims.extend(row.claims);
		}
		past.claims
			.sort_unstable_by_key(|claim| (claim.initial_granted_at, claim.id));
		Ok(past)
	}

	/// Tell in a [`detail`] when each Run began and changed last.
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

/// Tell in a [`detail`] when each Run began and changed last.
pub(super) async fn date(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: TaskId,
	task: &mut Value,
) -> crate::Result<()> {
	let past = store
		.look(outside, ws, async |tx, _| Past::read(tx, ws, id).await)
		.await?;
	past.date(task)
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
	let view = store
		.look(outside, ws, async |tx, _| {
			let (state, _) = crate::store::load_to_read(tx, ws).await?;
			let now = crate::store::clock(tx).await?;
			state.access(person)?;
			if let Some(auth) = run {
				state.participant(auth, now)?;
			}
			let mut view = detail(&state, id, now)?;
			Past::read(tx, ws, id).await?.date(&mut view)?;
			Ok(view)
		})
		.await?;
	Reply::json(view)
}

/// Everything that happened in a Task, for a person. What the other Runs did in detail is not for
/// a Run.
pub(super) async fn timeline(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Reply> {
	require_person(actor)?;
	let person = actor.person;
	let view = store
		.look(outside, ws, async |tx, _| story(tx, person, ws, id).await)
		.await?;
	Reply::json(view)
}

/// All of a [`timeline`]. Its parts fit together only if `tx` reads one snapshot.
async fn story(
	tx: &mut Tx,
	person: IdentityId,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Value> {
	let (state, _) = crate::store::load_to_read(tx, ws).await?;
	let now = crate::store::clock(tx).await?;
	state.access(person)?;
	let messages = json!(state.thread(person, id)?);
	let task = state.task(id)?;
	let mut approvals = approvals::list(&state, person, &approvals::names(&state))?;
	approvals.retain(|approval| approval["task_id"] == json!(id));
	let mut shown = detail(&state, id, now)?;
	let past = Past::read(tx, ws, id).await?;
	past.date(&mut shown)?;
	let steps = recorded(tx, ws, id, None).await?;
	let mut steps: Vec<_> = steps.into_iter().map(|(_, step)| step).collect();
	// They are shown by when they happened, which is not when they were recorded.
	steps.sort_by(|a, b| a["started_at"].as_str().cmp(&b["started_at"].as_str()));
	Ok(json!({
		"task": shown,
		"messages": messages,
		"claims": task.claims,
		// One entry for each grant that somebody else has had since. `claims` has the latest of each.
		"past_claims": past.claims,
		"artifacts": artifacts::listed(task),
		"candidates": task.candidates,
		"judgments": task.judgments,
		"approvals": approvals,
		"activities": steps,
	}))
}

/// What one step took in and gave out, for a person.
pub(super) async fn activity(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	task: TaskId,
	id: ActivityId,
) -> crate::Result<Reply> {
	require_person(actor)?;
	let found = store
		.workspace_tx(outside, ws, async |tx| {
			let step = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws.get()))
				.filter(RunActivities::field_task_id().eq(task.get()))
				.filter(RunActivities::field_id().eq(id.get()))
				.all_with_executor(tx)
				.await?
				.pop();
			let Some(step) = step else {
				return Ok(None);
			};
			let content = crate::tasks_db::content_of(tx, &step).await?;
			let ended_at = Tasks::objects()
				.filter(Tasks::field_workspace_id().eq(ws.get()))
				.filter(Tasks::field_id().eq(task.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.and_then(|row| row.ended_at);
			Ok(Some((step, content, ended_at)))
		})
		.await?;
	let person = actor.person;
	// This looks after the texts were read, so whoever takes a source back before that is heard.
	let detail = store
		.read_workspace(outside, ws, move |state, now| {
			state.access(person)?;
			let state_of_task = state.task(task)?;
			let (step, content, ended_at) =
				found.ok_or_else(|| Error::NotFound("Run Activity".into()))?;
			let run = step.run_id.into();
			let mut is_withdrawn = false;
			for source in content
				.iter()
				.flat_map(|content: &RunActivityContent| &content.sources)
			{
				is_withdrawn |= state.is_taken_back(state_of_task, run, *source)? != Some(false);
			}
			let named = step.payload.as_object().map(SharedSource::named_in);
			for source in named.unwrap_or_default() {
				// An Agent can name what never was.
				is_withdrawn |= state.is_taken_back(state_of_task, run, source)? == Some(true);
			}
			let had_text = step.payload["has_content"] == true;
			Ok(RunActivityDetail::read(
				(id, run),
				content,
				had_text,
				is_withdrawn,
				ended_at,
				now,
			))
		})
		.await
		.map_err(semantic)?;
	Reply::json(detail)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Regression for #2099: a Goal that was revised between two reads of a timeline appeared in one
	/// part of it and not in the other.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_commit_between_two_reads_of_a_task_shows_in_none_of_them() {
		use crate::{
			database::test_root,
			testing::{PATIENCE, rival, running, workspace},
		};

		let (_db, store, ws, person) = workspace().await;
		let auth = test_root(async |outside| running(&store, outside, ws, person).await).await;
		let id = auth.task_id;
		let (other, mut locks) = (store.clone(), None);
		let (start, started) = tokio::sync::oneshot::channel();
		// Somebody else revises the Goal, and then holds the rows of the Tenant and the Workspace.
		let change = tokio::spawn(async move {
			started.await.unwrap();
			test_root(async |outside| {
				other
					.transact(outside, ws, move |state, now| {
						let goal = GoalText::parse("Read the other report.")?;
						state.revise_goal(id, person, 1.try_into()?, goal, now)
					})
					.await
					.unwrap();
			})
			.await;
			rival(&other, ws).await
		});
		let (before, inside, state) = test_root(async |outside| {
			store
				.look(outside, ws, async |tx, _| {
					let before = story(tx, person, ws, id).await?;
					start.send(()).unwrap();
					locks = Some(change.await.unwrap());
					let inside = tokio::time::timeout(PATIENCE, story(tx, person, ws, id));
					let inside = inside.await.expect("waited for a lock")?;
					let (state, _) = crate::store::load_to_read(tx, ws).await?;
					Ok((before, inside, state))
				})
				.await
				.unwrap()
		})
		.await;
		assert_eq!(inside["task"]["current_goal_revision"], 1);
		assert_eq!(inside, before);
		let task = state.task(id).unwrap();
		assert_eq!(
			(task.task.current_goal_revision.get(), task.goals.len()),
			(1, 1)
		);

		let after = test_root(async |outside| {
			let look = store.look(outside, ws, async |tx, _| story(tx, person, ws, id).await);
			tokio::time::timeout(PATIENCE, look).await
		})
		.await;
		let after = after.expect("waited for a lock").unwrap();
		assert_eq!(after["task"]["current_goal_revision"], 2);
		assert_eq!(after["task"]["goals"].as_array().unwrap().len(), 2);
		locks.unwrap().rollback().await.unwrap();
	}

	#[test]
	fn a_step_of_a_worker_whose_clock_is_behind_is_still_found() {
		let at = |ms: u64| uuid::Builder::from_unix_timestamp_millis(ms, &[9; 10]).into_uuid();
		let seen = at(1_800_000_000_000);
		assert!(shortly_before(seen) <= at(1_799_999_995_000));
		assert!(shortly_before(seen) > at(1_799_999_980_000));
	}
}
