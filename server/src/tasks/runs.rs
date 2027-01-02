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
	// Keep the short operator transition on Control. Reading the updated timeline uses Work.
	let mut view = store
		.for_control()
		.transact_task(outside, ws, task, move |state, now| match action {
			["stop"] => {
				let Nothing {} = serde_json::from_value(body)?;
				state.stop_run(task, run, person, now)?;
				Ok(Value::Null)
			}
			["pause"] => {
				let Nothing {} = serde_json::from_value(body)?;
				state.pause_run(task, run, person, now)?;
				Ok(Value::Null)
			}
			["resume"] => {
				let Nothing {} = serde_json::from_value(body)?;
				state.resume_run(task, run, person, now)?;
				Ok(Value::Null)
			}
			["redo"] => {
				let Nothing {} = serde_json::from_value(body)?;
				let new = state.redo_run(task, run, person, now)?;
				Ok(json!({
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
	// Another change can come right after this one, so the Task is read as a whole from then on.
	match action {
		["stop"] | ["pause"] | ["resume"] => {
			if matches!(action, ["stop"]) {
				let _ = store
					.release_pod(outside, ws, task, run, aidash_domain::PodReason::RunEnded)
					.await;
			}
			view = timeline::now(store, outside, actor, ws, task).await?;
		}
		["redo"] => {
			let _ = store
				.release_pod(outside, ws, task, run, aidash_domain::PodReason::RunEnded)
				.await;
			view["task"] = timeline::now(store, outside, actor, ws, task).await?;
		}
		_ => {}
	}
	Reply::json(view)
}
