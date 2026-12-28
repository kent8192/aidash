//! Compose Goal writes with the Home grant guard under the caller's Task lock.
use crate::{
	Result,
	apps::{
		identity::repositories::remote_grants::HomeGoalGuard,
		workspaces::repositories::goals::{self, Change, Detail, Resend, RunAuthority},
	},
};
use aidash_domain::Task;
use reinhardt::db::backends::TransactionExecutor;

/// Edit the Goal of a Task that has not ended. Only [`change_under`] resumes.
pub(crate) async fn change(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	actor: &str,
	input: Change,
) -> Result<(Detail, Option<Resend>)> {
	change_under(tx, task, actor, input, None).await
}

/// [`change`] for a caller that also proved the authority over the Task's Run.
/// Without that proof a resume is refused.
pub(crate) async fn change_under(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	actor: &str,
	input: Change,
	authority: Option<RunAuthority>,
) -> Result<(Detail, Option<Resend>)> {
	goals::change_under(tx, task, actor, input, authority, &HomeGoalGuard).await
}
