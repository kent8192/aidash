//! Resolve the policy for a Run from host-owned Card and topology records (ADR 0271).
use super::scratch;
use crate::{
	Error, Result,
	apps::{
		execution::repositories::work_queue_signals,
		workspaces::models::{Task, Thread},
	},
	authorization::execution::conductor::{journal, plan, requests, work_queues},
	database::native::Transaction,
};
use aidash_domain::{Run, scratch::FoldVerificationPolicy};
use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
use uuid::Uuid;

/// Duty admission copies its override onto each new Card. Later Duty edits
/// affect future Cards only. A Thread can still reset to its Space default.
pub(crate) async fn resolve(
	tx: &mut Transaction,
	run: &Run,
) -> Result<(bool, Option<FoldVerificationPolicy>, aidash_domain::Thread)> {
	let thread = Thread::objects()
		.filter(Thread::field_id().eq(run.thread_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("thread".into()))?;
	let task = Task::read_in(&mut **tx, run.task_id, run.thread_id)
		.await?
		.ok_or_else(|| Error::NotFound("task".into()))?;
	let team = work_queues::card_of_task_in(&mut **tx, run.task_id)
		.await?
		.ok_or_else(|| Error::NotFound("Card".into()))?;
	let item = work_queue_signals::queue_item_root(tx, run.task_id).await? == Some(run.task_id);
	let root = !item && team == thread.id && task.parent_id.is_none();
	let mut review = false;
	let mut policy = None;
	if task.parent_id.is_none() {
		let space = scratch::read(&mut **tx, &thread.tenant, thread.scratch_space_id)
			.await?
			.ok_or_else(|| Error::NotFound("Scratch Space".into()))?;
		review = root
			&& thread
				.completion_review
				.unwrap_or(space.settings.completion_review);
		if !space.is_default {
			policy = space.settings.fold_verification;
		}
	}
	if item {
		policy = item_policy(tx, team, run).await?.or(policy);
	} else if team != thread.id {
		// A planned Task has a Subnode Thread. Its Participants have their
		// own Threads nested one further level under that Subnode.
		let card = requests::card_of_team(&mut **tx, team).await?;
		let subnode = if team == card { run.thread_id } else { team };
		let (plan, subnodes) = plan::stored_plan_and_subnodes(&mut **tx, card).await?;
		policy = subnodes
			.iter()
			.find(|(_, id)| **id == subnode)
			.and_then(|(name, _)| plan.entries.get(name))
			.and_then(|entry| entry.task.fold_verification.clone())
			.or(policy);
	}
	let policy = policy
		.map(|policy| {
			policy
				.normalized()
				.ok_or_else(|| Error::Invalid("Invalid stored Fold Verification policy".into()))
		})
		.transpose()?;
	Ok((review, policy, thread.into()))
}

async fn item_policy(
	tx: &mut Transaction,
	team: Uuid,
	run: &Run,
) -> Result<Option<FoldVerificationPolicy>> {
	// An in-flight Item retains the topology pinned at dispatch, even if a
	// later edit changed or removed its queue.
	let saved = journal::read(&mut **tx, team)
		.await?
		.ok_or_else(|| Error::NotFound("Work Queue journal".into()))?;
	let tasks = saved.item_tasks();
	let &(queue, _) = tasks
		.get(&run.task_id)
		.ok_or_else(|| Error::NotFound("Work Queue item".into()))?;
	let document = work_queues::pinned_document_for_task(&saved, run.task_id);
	let slot = document
		.load_balancing
		.iter()
		.find(|slot| slot.queue == queue)
		.ok_or_else(|| Error::NotFound("Work Queue".into()))?;
	Ok(slot.fold_verification.clone())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::{
		execution::test_database::{DatabaseFixture, database},
		workspaces::repositories::topology::test_fixtures::FixtureEnv,
	};
	use crate::database::test_root;
	use rstest::rstest;

	#[rstest]
	#[tokio::test]
	async fn a_card_inherits_the_space_until_its_own_override_is_set(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "fold-policy").await;
		let mut tx = env.begin().await;
		let (card, root) = env.seed_conducted_card(&mut tx, "Review").await;
		tx.commit().await.unwrap();
		let run = test_root(async |outside| env.store.run(outside, &env.tenancy, root.id).await)
			.await
			.unwrap();
		let mut tx = env.begin().await;
		let (review, policy, thread) = resolve(&mut tx, &run).await.unwrap();
		assert!(!review);
		assert!(policy.is_none());
		let mut space = scratch::load(&mut *tx, &env.tenant, thread.scratch_space_id)
			.await
			.unwrap()
			.unwrap();
		space.settings.completion_review = true;
		scratch::save(&mut *tx, &env.tenant, &space).await.unwrap();
		tx.commit().await.unwrap();

		let mut tx = env.begin().await;
		assert!(resolve(&mut tx, &run).await.unwrap().0);
		env.store
			.update_thread_in(&mut tx, card, thread.revision, "Review", Some(Some(false)))
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let mut tx = env.begin().await;
		let (review, _, card) = resolve(&mut tx, &run).await.unwrap();
		assert!(!review);
		assert_eq!(card.completion_review, Some(false));
		tx.rollback().await.unwrap();
	}
}
