//! A Task Layer whose checkpoint could not be taken (#1402) or whose volume
//! vanished before it was saved (#1710). The Layer machine retries on its
//! own (`Unsaved` after the counted failures, `Recovering` while a missing
//! volume's copies are checked); what is left here are a person's two
//! decisions: save it again, or discard it. Nothing deletes it on a timer.
use super::*;
use crate::authorization::access::Access;
use aidash_domain::agent_result::PodNotice;

/// What a Task Layer read answers once a person discarded the Layer.
pub(crate) fn discarded_notice(task: Uuid, by: &str, at: DateTime<Utc>) -> PodNotice {
	PodNotice::Discarded {
		task,
		by: by.to_owned(),
		at,
	}
}

/// Whether a person may discard the Layer: its Task ended, the Layer could
/// not be saved or its missing volume is being recovered (#1710 decision 4),
/// and nobody discarded it yet. A running or waiting Task still needs its
/// Layer; the reducer refuses `Discard` before the Task ended as well.
pub(crate) fn discardable(layer: &TaskLayer) -> bool {
	layer.task_ended
		&& matches!(
			LayerState::parse(&layer.state),
			Some(LayerState::Unsaved | LayerState::Recovering)
		) && !layer.discarded
}

/// Lock the Layer `layer_id` of Scratch Space `space` for a person's
/// decision, with its Task row, and answer whether the Task ended.
/// `administrator` is whether the person administers the Space; otherwise
/// they must take part in the Layer's Thread.
async fn decide(
	access: &mut Access,
	space: Uuid,
	layer_id: Uuid,
	administrator: bool,
) -> Result<(lifecycle::Rows, bool)> {
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("Task Layer not found".into()))?;
	crate::apps::workspaces::repositories::conducted::hold_of_task(&mut access.tx, layer.task_id)
		.await?;
	// Locked, so the Task cannot resume while the decision commits.
	let (thread, status) = inspection::task_info(&mut **access.tx, layer.task_id, true)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if !administrator {
		access.require_thread(thread, "thread.read").await?;
		access.require_thread(thread, "message.create").await?;
	}
	locks::space(&mut **access.tx, &access.identity.tenant, space).await?;
	locks::before_delete(&mut **access.tx, space, layer.task_id).await?;
	let rows = lifecycle::load(&mut *access.tx, layer_id)
		.await?
		.ok_or_else(|| Error::NotFound("Task Layer not found".into()))?;
	// Hand-over can change the Task while we obtain the Space. Never use
	// the previous Thread's authorization for a new owner.
	if rows.layer.task_id != layer.task_id
		|| rows.layer.task_generation != layer.task_generation
		|| rows.layer.scratch_space_id != space
		|| rows.layer.tenant != access.identity.tenant
	{
		return Err(Error::Conflict("Task Layer changed during decision".into()));
	}
	Ok((rows, status.is_terminal()))
}

/// Delete the volume of a Layer that could not be saved, on a person's
/// decision (#1402 decisions 8 to 10). The Layer machine releases it
/// (`Discard`); the Layer row stays, marked discarded, so a read of it can
/// say so. What preservation already copied stays (#1710 decision 4).
pub(crate) async fn discard(
	access: &mut Access,
	space: Uuid,
	layer_id: Uuid,
	administrator: bool,
) -> Result<()> {
	let (mut rows, ended) = decide(access, space, layer_id, administrator).await?;
	if !ended || !discardable(&rows.layer) {
		return Err(Error::Conflict(
			"Only the Task Layer of an ended Task that could not be saved can be discarded".into(),
		));
	}
	rows.layer.discarded_at = Some(Utc::now());
	rows.layer.discarded_by = Some(access.identity.subject.clone());
	lifecycle::apply_rows(&mut *access.tx, rows, &Event::Discard, Utc::now()).await?;
	// The release runs from the outbox once this transaction commits.
	outbox::wake();
	Ok(())
}

/// Ask the Layer machine to try saving an Unsaved Layer's final snapshot
/// again (`SaveAgain`), resetting the final checkpoint attempts and waking
/// the outbox.
pub(crate) async fn save_again(
	access: &mut Access,
	space: Uuid,
	layer_id: Uuid,
	administrator: bool,
) -> Result<()> {
	let (rows, _ended) = decide(access, space, layer_id, administrator).await?;
	lifecycle::apply_rows(&mut *access.tx, rows, &Event::SaveAgain, Utc::now()).await?;
	// The snapshot runs from the outbox once this transaction commits.
	outbox::wake();
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::agent_result::Notify as _;

	#[test]
	fn a_read_of_a_discarded_layer_names_who_and_when() {
		let task = Uuid::nil();
		let at = DateTime::<Utc>::from_timestamp(1_796_700_000, 0).unwrap();
		let text = discarded_notice(task, "alice", at).notice().render();
		assert!(text.contains(&format!("The Task Layer of Task {task} was discarded")));
		assert!(text.contains("\"alice\""));
		assert!(text.contains(&at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)));
	}
}
