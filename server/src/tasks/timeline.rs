//! What the Runs of a Task did, step by step (ADR 0291). The Graph View draws it, live from the
//! event stream and later from the whole timeline.
use super::*;
use crate::models::{RunActivities, Tasks};
use aidash_application::coordination::TaskState;
use aidash_domain::{
	Notice, NoticeDeliveryState, RunActivityContent, RunInbox, RunKind,
	ids::{ActivityId, NoticeId},
	notice::{NoticeException, NoticeKind},
	run_activity::{RunActivityDetail, SharedSource},
};
use reinhardt::db::orm::{AtomicTransaction as Tx, Model};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn step(row: &RunActivities) -> Value {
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

#[derive(Serialize)]
pub(crate) struct TaskNoticeItem {
	pub(crate) id: NoticeId,
	pub(crate) run_id: RunId,
	message_id: Option<MessageId>,
	kind: &'static str,
	priority: NoticePriority,
	reason: Option<String>,
	delivery_state: NoticeDeliveryState,
	created_at: DateTime<Utc>,
	presented_at: Option<DateTime<Utc>>,
	interrupted_at: Option<DateTime<Utc>>,
}

impl TaskNoticeItem {
	fn of(inbox: &RunInbox, notice: &Notice) -> Self {
		let kind = match notice.kind {
			NoticeKind::Interrupt { .. } => "interrupt",
			NoticeKind::Mention { .. } => "mention",
			NoticeKind::Question { .. } => "question",
			NoticeKind::Broadcast { .. } => "broadcast",
			NoticeKind::StallWarning { .. } => "stall_warning",
			NoticeKind::GoalRevised { .. } => "goal_revised",
			NoticeKind::ImageReplaced { .. } => "image_replaced",
		};
		Self {
			id: notice.id,
			run_id: inbox.run_id,
			message_id: notice.kind.message_id(),
			kind,
			priority: notice.priority,
			reason: notice.reason.clone(),
			delivery_state: notice.delivery_state,
			created_at: notice.created_at,
			presented_at: notice.presented_at,
			interrupted_at: notice
				.interrupted_at
				.or_else(|| inbox.interruptions.get(&notice.id).copied()),
		}
	}
}

pub(crate) fn notices(task: &TaskState) -> Vec<TaskNoticeItem> {
	let mut items = Vec::new();
	for inbox in task.inboxes.values() {
		let individual = inbox.unread.iter().chain(&inbox.presented);
		items.extend(individual.clone().map(|n| TaskNoticeItem::of(inbox, n)));
		let Some(run) = task
			.runs
			.get(&inbox.run_id)
			.filter(|r| r.role_kind == RunKind::Participant)
		else {
			continue;
		};
		let joined = RunInbox::new(inbox.workspace_id, inbox.task_id, run.id)
			.joined_at(inbox.joined_at_task_seq);
		let addressed: BTreeSet<_> = individual.filter_map(|n| n.kind.message_id()).collect();
		for notice in joined.pending(&task.messages) {
			if run.phase.has_ended()
				&& task
					.run_phase_changed_at
					.get(&run.id)
					.is_some_and(|left| notice.created_at > *left)
			{
				continue;
			}
			if notice
				.kind
				.message_id()
				.is_some_and(|id| addressed.contains(&id))
			{
				continue;
			}
			let mut item = TaskNoticeItem::of(inbox, &notice);
			match inbox.exceptions.get(&notice.task_seq) {
				Some(NoticeException::EarlyPresented { presented_at }) => {
					item.presented_at = Some(*presented_at);
					item.delivery_state = NoticeDeliveryState::Presented;
				}
				Some(NoticeException::Downgraded { presented_at }) => {
					item.priority = NoticePriority::High;
					item.presented_at = *presented_at;
					item.delivery_state = NoticeDeliveryState::Downgraded;
				}
				None if notice.task_seq <= inbox.contiguous_task_seq => {
					item.delivery_state = NoticeDeliveryState::Presented;
				}
				None => {}
			}
			items.push(item);
		}
	}
	items.sort_unstable_by_key(|n| (n.created_at, n.id, n.run_id));
	items
}

/// The steps of a Task by when they happened, which is not when they were recorded.
async fn recorded(tx: &mut Tx, ws: WorkspaceId, task: TaskId) -> crate::Result<Vec<Value>> {
	let rows = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws.get()))
		.filter(RunActivities::field_task_id().eq(task.get()))
		.order_by(&["started_at", "id"])
		.all_with_executor(tx)
		.await?;
	Ok(rows.iter().map(step).collect())
}

/// A Task with its Goals and its Runs, each with the engine that executes it and with what it waits
/// for if its phase does not tell. [`Past::date`] adds what only the rows know.
fn detail(state: &WorkspaceState, id: TaskId, now: DateTime<Utc>) -> Result<Value> {
	let task = state.task(id)?;
	let waits = state.wait_details(id, now)?;
	let mut view = serde_json::to_value(&task.task)?;
	view["runs"] = task
		.runs
		.values()
		.map(|run| {
			let mut row = serde_json::to_value(run)?;
			if let Value::Object(fields) = &mut row {
				fields.remove("peer_wait_history");
				fields.remove("stall_paused_at");
			}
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
	view["notices"] = json!(notices(task));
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

/// One Task as it is now.
pub(super) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Reply> {
	Reply::json(now(store, outside, actor, ws, id).await?)
}

/// What [`read`] shows, all of one snapshot.
pub(super) async fn now(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	id: TaskId,
) -> crate::Result<Value> {
	let (person, run) = (actor.person, actor.run);
	store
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
		.await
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
	let steps = recorded(tx, ws, id).await?;
	Ok(json!({
		"notices": shown["notices"].clone(),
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
}
