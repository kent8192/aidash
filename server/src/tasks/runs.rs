//! What a person does about one Run of a Task (ADR 0293).
use super::*;
use aidash_domain::RunAlertKind;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Acknowledge {
	kind: RunAlertKind,
}

pub(super) async fn act(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	(task, run): (TaskId, RunId),
	action: &[&str],
	req: &Request,
) -> crate::Result<Reply> {
	require_person(actor)?;
	let (person, body) = (actor.person, req.json()?);
	let mut view = store
		.transact_task(outside, ws, task, move |state, now| match action {
			["stop"] => {
				let Nothing {} = serde_json::from_value(body)?;
				state.stop_run(task, run, person, now)?;
				Ok(json!({"task": timeline::detail(state, task, now)?}))
			}
			["redo"] => {
				let Nothing {} = serde_json::from_value(body)?;
				let new = state.redo_run(task, run, person, now)?;
				Ok(json!({
					"task": timeline::detail(state, task, now)?,
					"stopped_run_id": run,
					"new_run_id": new,
				}))
			}
			["alerts", "acknowledge"] => {
				let Acknowledge { kind } = serde_json::from_value(body)?;
				let at = state.acknowledge_run_alert(task, run, kind, person, now)?;
				Ok(json!({"run_id": run, "kind": kind, "acknowledged_at": at}))
			}
			_ => Err(Error::NotFound("Task route".into())),
		})
		.await
		.map_err(semantic)?;
	if !view["task"].is_null() {
		timeline::date(store, outside, ws, task, &mut view["task"]).await?;
	}
	match action {
		["stop"] => Reply::json(view["task"].take()),
		_ => Reply::json(view),
	}
}
