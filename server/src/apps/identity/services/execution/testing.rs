//! Test seams for the conducted-Thread retirement (stage 3 of #1271).
//!
//! These functions exist so that the server test targets can start the
//! retirement path without driving the Conductor through a model call. They
//! are not production entry points: no route calls them.
use super::{Access, Error, Federation, Result, conductor};
use crate::apps::execution::repositories::{external_agent_profiles as profiles, settle};
use crate::apps::identity::services::{identity::SubjectIdentity, interaction};
use crate::apps::workspaces::repositories::goals;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_domain::{
	Run, Task, TaskModel, Thread, nodes::NodeName, registry::EntityRef, run_state::WaitingState,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::{
	collections::HashMap,
	sync::{LazyLock, Mutex, PoisonError},
	time::Instant,
};
use uuid::Uuid;

/// What [`start_conducted_handoff`] leaves behind.
pub struct ConductedHandoff {
	/// The conducted Thread that now holds the request and the Goal.
	pub thread: Thread,
	/// Its one Root Task, the Conductor's.
	pub root: Task,
	/// The Conductor's delegation of the Root Task.
	pub delegation: Option<aidash_domain::federation::Delegation>,
	/// The Conductor Run, already waiting for the hand-over to return.
	pub conductor_run: Run,
	/// The Agent Task the host handed the request and the Goal to.
	pub agent_task: Uuid,
	/// The Agent's Run, ready for the worker to lease.
	pub agent_run: Run,
}

/// Start a conducted Thread from an approved saved Topology, write its Goal
/// without a model call, and hand the request and the Goal to the Entry Point,
/// exactly as the host does when the Conductor's `goal_propose` returns.
///
/// The caller approves `reference` through the ordinary Catalog Approval path
/// first. This is the seam the retirement uses to replace `target_kind: agent`
/// in the server tests.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)] // a test seam that mirrors the start request's fields one to one
pub async fn start_conducted_handoff(
	f: &Federation,
	identity: &SubjectIdentity,
	title: &str,
	request: &str,
	goal: &str,
	reference: &EntityRef,
	task_model: Option<TaskModel>,
	node: Option<&NodeName>,
) -> Result<ConductedHandoff> {
	let (thread, task, run, agent_task, delegation) = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async |outside| {
			let opened = interaction::conducted(
				outside,
				f,
				identity,
				interaction::ConductedStart {
					title,
					request,
					node,
					task_model,
					playbooks: interaction::StartPlaybooks::Chosen {
						items: std::slice::from_ref(reference),
						use_: aidash_domain::threads::playbooks::PlaybookUse::AsWritten,
						standing_duties: Default::default(),
					},
					scratch_space_id: None,
					correction: None,
					share_intended: false,
					completion_review: None,
				},
			)
			.await
			.map_err(|error| Error::Invalid(format!("conducted start: {error:?}")))?;
			let thread = opened.thread;
			let delegation = opened.delegation;
			let root = opened
				.task
				.ok_or_else(|| Error::NotFound("Conducted Root Task".into()))?;
			let scope = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
			let mut run = f
				.store
				.runs(outside, &scope)
				.await?
				.into_iter()
				.find(|run| run.task_id == root.id && run.thread_id == thread.id)
				.ok_or_else(|| Error::NotFound("Conductor Run".into()))?;
			let (thread, task, run, agent_task) =
				Access::scoped(outside, &f.store, identity, async move |access| {
					let task = access.task_read(root.id).await?;
					crate::apps::identity::services::goal_edits::change(
						&mut **access.tx,
						&task,
						&identity.subject,
						goals::Change {
							goal: Some(goal.into()),
							expected_revision: task.revision,
							resume: false,
							operation_id: None,
						},
					)
					.await
					.map_err(|error| Error::Invalid(format!("goal: {error:?}")))?;
					// The Run is parked below, after the hand-over took locks that rank
					// later (ADR 0256).
					crate::database::lock_order::query_one(
						&mut **access.tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::Update,
						None,
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(run.id)))
							.to_owned(),
					)
					.await?;
					let book = conductor::validated_playbook(access, &f.store, reference).await?;
					let key = format!("test-handoff:{}", thread.id);
					let handoff = if let Some(document) = book.single_topology() {
						conductor::handoff_document(
							access,
							f,
							&run,
							&task,
							&document,
							conductor::Handoff::Work {
								goal,
								seat_instructions: book.seat_instructions(&book.tasks[0].id),
							},
							&key,
						)
						.await
					} else {
						conductor::plan::commit_playbook_tasks(access, f, &run, &key).await
					}
					.map_err(|error| Error::Invalid(format!("handoff: {error:?}")))?;
					// Every Topology runs as a team (#1384), so the hand-over names the
					// member Tasks the Conductor waits on.
					let team_tasks: Vec<Uuid> = serde_json::from_value(
						handoff
							.get("team_wait_tasks")
							.unwrap_or(&handoff["team_tasks"])
							.clone(),
					)
					.map_err(|error| Error::Invalid(format!("handoff: {error}")))?;
					let agent_task = *team_tasks.first().ok_or_else(|| {
						Error::Refused("The hand-over created no Agent Task.".into())
					})?;
					// The worker would park the Conductor after a hand-over; do it here so
					// the test's `worker_once` leases the Agent, never the Conductor.
					run.recovery.team_wait = true;
					run.recovery.team_tasks = team_tasks;
					run.suspend(|resume| WaitingState::TaskWait {
						wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
						cursor: 0,
						resume,
					})?;
					let pending = run.stored_pending()?;
					crate::database::lock_order::execute_update_for_mode(
						&mut **access.tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(run.id)],
						crate::database::lock_order::LockMode::Update,
						true,
						|update| {
							update
								.value(Alias::new("phase"), "WAITING")
								.value(Alias::new("pending"), pending)
								.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
								.and_where(Expr::col("id").eq(Expr::value(run.id)))
								.and_where(Expr::col("revision").eq(Expr::value(run.revision)));
						},
					)
					.await?;
					Ok((thread, task, run, agent_task))
				})
				.await?;
			Ok::<_, Error>((thread, task, run, agent_task, delegation))
		}),
	)
	.await?;
	// The delegation ran inside the transaction just committed, so read the
	// Agent's Run in a fresh transaction.
	let scope = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
	let agent_run = crate::database::test_root(async |outside| f.store.runs(outside, &scope).await)
		.await?
		.into_iter()
		.find(|candidate| candidate.task_id == agent_task)
		.ok_or_else(|| Error::NotFound("Agent Run".into()))?;
	Ok(ConductedHandoff {
		thread,
		root: task,
		delegation,
		conductor_run: run,
		agent_task,
		agent_run,
	})
}

/// Hand `task` to an External Agent seat as a person's own request. Only a
/// Topology hands one out in production, from inside its own transaction, so no
/// route reaches this admission with an existing Subnode (#2243).
#[doc(hidden)]
pub async fn delegate_external(
	f: &Federation,
	identity: &SubjectIdentity,
	task: Uuid,
	seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
) -> Result<aidash_domain::federation::Delegation> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Access::scoped(outside, &f.store, identity, async |access| {
			super::delegate_external_in(f, access, task, seat).await
		})
		.await
	}))
	.await
}

impl super::Step {
	/// Run the worker copy and pause between its transaction and the
	/// attempt to restore the original step lease. The copy takes the lease
	/// first, as a step that calls tools holds it.
	pub async fn drive_copy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &crate::store::Store,
		input: serde_json::Value,
		before_restore: impl std::future::Future<Output = ()> + Send,
	) -> Result<serde_json::Value> {
		let authority = self.0.authority();
		authority.take_back(outside).await?;
		authority
			.drive_tool_before_restore(
				outside,
				store,
				&self.0.run,
				("drive_copy", "test-copy"),
				input,
				before_restore,
			)
			.await
	}
}

impl super::StepAuthority {
	/// Run `work` as a step that calls tools does: its root starts first, and the
	/// lease opens and ends inside that root. A root cannot start beside a lease.
	async fn under_tool_lease<T>(
		&self,
		work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> Result<T>,
	) -> Result<T> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.0.take_back(outside).await?;
				let result = work(outside).await;
				self.0.release().await?;
				result
			},
		))
		.await
	}

	/// Exercise the host's Task Plan operations under an admitted Conductor's lease.
	/// A test can verify the runtime while the model-facing guide is being evaluated.
	pub async fn task_plan_call(
		&self,
		f: &Federation,
		run: &Run,
		operation: &str,
		input: serde_json::Value,
		key: &str,
	) -> Result<serde_json::Value> {
		if !aidash_domain::tool::conductor::TASK_PLAN_TOOLS.contains(&operation) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		self.under_tool_lease(async |outside| {
			self.0
				.conduct_from_tool(outside, f, run, operation, input, key)
				.await
		})
		.await
	}

	/// Ask a person what became of tool call `call`, as the Conductor's
	/// `human_request` with `uncertain_call` does.
	pub async fn ask_lost_call(
		&self,
		f: &Federation,
		run: &Run,
		call: &str,
		prompt: &str,
		key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		self.under_tool_lease(async |outside| {
			self.0
				.ask_lost_call(outside, f, run, call, prompt, key)
				.await
		})
		.await
	}

	/// Run a team operation (`goal_propose`, `topology_check`,
	/// `topology_apply`, `work_handoff`, `queue_enqueue`, `queue_resume`) or
	/// `request_reply`
	/// under its lease with a call key the caller chooses, so a test can
	/// replay the key as a retried call would (#1439, ADR 0240). Not a
	/// production entry point.
	pub async fn team_call(
		&self,
		f: &Federation,
		run: &Run,
		operation: &str,
		input: serde_json::Value,
		key: &str,
	) -> Result<serde_json::Value> {
		if !matches!(
			operation,
			"goal_propose"
				| "topology_check"
				| "topology_apply"
				| "work_handoff"
				| "queue_enqueue"
				| "queue_resume"
				| "taint_confirm"
				| "taint_waive"
				| "pilot_decide"
				| "report_invalid_input"
				| "request_reply"
		) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		self.under_tool_lease(async |outside| {
			self.0
				.conduct_from_tool(outside, f, run, operation, input, key)
				.await
		})
		.await
	}

	/// Commit the same local handoff as the worker and lose just the volatile
	/// wake, as if the server stopped immediately after commit.
	#[doc(hidden)]
	pub async fn interrupted_source_handoff(
		&self,
		f: &Federation,
		run: &Run,
		input: serde_json::Value,
		key: &str,
	) -> Result<serde_json::Value> {
		use crate::apps::execution::models::subnode_journal::batch;
		let mut call = test_root(async |outside| self.0.call(outside).await).await?;
		let result = batch::scope(async {
			let lease = call.access_mut()?;
			crate::authorization::catalog::list_in(lease, &Default::default()).await?;
			let mut access = Access::under_lease(lease).await?;
			batch::begin(&mut **access.tx).await?;
			let result = conductor::invoke(&mut access, f, run, "work_handoff", input, key).await;
			let result = batch::finish(&mut **access.tx, result).await;
			access.tx.queue_starts = None;
			access.finish(result).await
		})
		.await;
		let mut receipt = call.end(result).await?;
		// conduct consumes this internal list before returning the receipt.
		if let Some(map) = receipt.as_object_mut() {
			map.remove("dispatch");
		}
		Ok(receipt)
	}

	/// Apply the current Topology of `subnode` again through the tool's own
	/// path, with the Conductor of that Subnode as the caller. The caller has no
	/// Task Plan there, so it cannot name the confirmed inputs (ADR 0260).
	#[doc(hidden)]
	pub async fn reapply_subnode(
		&self,
		f: &Federation,
		run: &Run,
		subnode: Uuid,
		key: &str,
	) -> Result<serde_json::Value> {
		use crate::apps::execution::models::subnode_journal::batch;
		let mut call = test_root(async |outside| self.0.call(outside).await).await?;
		let result = batch::scope(async {
			let lease = call.access_mut()?;
			crate::authorization::catalog::list_in(lease, &Default::default()).await?;
			let mut access = Access::under_lease(lease).await?;
			batch::begin(&mut **access.tx).await?;
			let result = async {
				let saved = conductor::journal::read(&mut **access.tx, subnode)
					.await?
					.ok_or_else(|| Error::NotFound("subnode Journal".into()))?;
				let task = crate::apps::workspaces::repositories::conducted::latest_root(
					&mut access,
					subnode,
				)
				.await?
				.ok_or_else(|| Error::NotFound("subnode root Task".into()))?;
				let mut caller = run.clone();
				caller.thread_id = subnode;
				let input = serde_json::json!({
					"revision": saved.revision,
					"document": serde_json::to_string(&saved.document)?,
				});
				conductor::team_operation(
					&mut access,
					f,
					&caller,
					&task,
					conductor::TeamCall::Tool("topology_apply"),
					input,
					key,
				)
				.await
			}
			.await;
			let result = batch::finish(&mut **access.tx, result).await;
			access.finish(result).await
		})
		.await;
		call.end(result).await
	}

	/// Hand the root Task of `subnode` to its team as a Duty script, with the
	/// Conductor of that Subnode as the caller.
	#[doc(hidden)]
	pub async fn start_subnode_script(
		&self,
		f: &Federation,
		run: &Run,
		subnode: Uuid,
		key: &str,
	) -> Result<serde_json::Value> {
		use crate::apps::execution::models::subnode_journal::batch;
		let mut call = test_root(async |outside| self.0.call(outside).await).await?;
		let result = batch::scope(async {
			let lease = call.access_mut()?;
			crate::authorization::catalog::list_in(lease, &Default::default()).await?;
			let mut access = Access::under_lease(lease).await?;
			batch::begin(&mut **access.tx).await?;
			let result = async {
				let mut saved = conductor::journal::read(&mut **access.tx, subnode)
					.await?
					.ok_or_else(|| Error::NotFound("subnode Journal".into()))?;
				let task = crate::apps::workspaces::repositories::conducted::latest_root(
					&mut access,
					subnode,
				)
				.await?
				.ok_or_else(|| Error::NotFound("subnode root Task".into()))?;
				let mut caller = run.clone();
				caller.thread_id = subnode;
				conductor::teams::start_script(&mut access, f, &mut saved, &caller, &task, key)
					.await
			}
			.await;
			let result = batch::finish(&mut **access.tx, result).await;
			access.finish(result).await
		})
		.await;
		call.end(result).await
	}

	/// `task_plan_read` preparation (`plan::view`) under the Run's lease,
	/// excluding tool dispatch and receipt persistence.
	#[doc(hidden)]
	pub async fn plan_view(&self, _f: &Federation, run: &Run) -> Result<serde_json::Value> {
		let mut call = test_root(async |outside| self.0.call(outside).await).await?;
		let result = Box::pin(conductor::plan::view(call.access_mut()?, run.thread_id)).await;
		Ok(serde_json::to_value(call.end(result).await?)?)
	}

	/// `team_stop` as the Conductor Run calls it.
	pub async fn team_stop(
		&self,
		f: &Federation,
		run: &Run,
		reason: &str,
		key: &str,
	) -> Result<serde_json::Value> {
		self.under_tool_lease(async |outside| {
			self.0
				.conduct_from_tool(
					outside,
					f,
					run,
					"team_stop",
					serde_json::json!({"reason":reason}),
					key,
				)
				.await
		})
		.await
	}
}

/// Run one Work Queue evaluation pass, exactly as the server's 5 s loop does
/// (#1403). Lets an end-to-end test scale and dispatch a queue on demand
/// instead of waiting for the loop. Not a production entry point: no route
/// calls it.
#[doc(hidden)]
pub async fn work_queue_evaluation_pass(
	f: &Federation,
	now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
	conductor::work_queues::evaluation_pass_at(f, now).await?;
	sweep_card_writer(f).await
}

/// What the server's own [`settle::sweep`] does beside the queue evaluation: start
/// the Card Writer again where an earlier turn gave up or was not started.
async fn sweep_card_writer(f: &Federation) -> Result<()> {
	static SWEPT: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Default::default);
	let waiting = test_root(async |outside| settle::waiting(outside, &f.store).await).await?;
	for (tenant, card) in waiting {
		{
			let mut swept = SWEPT.lock().unwrap_or_else(PoisonError::into_inner);
			let first_seen = *swept.entry(card).or_insert_with(Instant::now);
			if first_seen.elapsed() < settle::SWEEP_EVERY {
				continue;
			}
			swept.insert(card, Instant::now());
		}
		let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
		settle::start(f.clone(), scope, card);
	}
	Ok(())
}

/// The coordinator of one external account (ADR 0252 §6), called as the sign-in
/// job and a waiting seat call it. Not a production entry point: no route calls it.
#[doc(hidden)]
pub struct ExternalAccount<'a> {
	pub f: &'a Federation,
	pub profile: aidash_domain::external_agent::AcpProfileKey,
}

#[doc(hidden)]
impl ExternalAccount<'_> {
	async fn begin(&self) -> Result<crate::database::native::Transaction> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(&self.profile.tenant)?;
		self.f.store.pool.begin(&scope).await
	}

	pub async fn begin_sign_in(
		&self,
		job: Uuid,
		observed_generation: u64,
	) -> Result<aidash_application::ports::capabilities::reconciliation::SignInStart> {
		let mut tx = self.begin().await?;
		let start = profiles::begin_sign_in(
			&self.f.store,
			tx.as_mut(),
			&self.profile,
			job,
			observed_generation,
		)
		.await?;
		tx.commit().await?;
		Ok(start)
	}

	pub async fn sign_in_ended(
		&self,
		job: Uuid,
		end: aidash_application::ports::capabilities::reconciliation::SignInEnd,
	) -> Result<bool> {
		let mut tx = self.begin().await?;
		let wakes =
			profiles::sign_in_ended(&self.f.store, tx.as_mut(), &self.profile, job, None, end)
				.await?;
		tx.commit().await?;
		// Whether the Card Writer has something to do.
		Ok(wakes.any())
	}

	/// One look of a delegated Operation at the sign-in another job drives.
	pub async fn await_sign_in(
		&self,
		run: Uuid,
		operation: Uuid,
		job: Uuid,
		observed_generation: u64,
	) -> Result<aidash_application::ports::capabilities::reconciliation::SignInWait> {
		let mut tx = self.begin().await?;
		let wait = profiles::await_sign_in(
			&self.f.store,
			tx.as_mut(),
			&self.profile,
			run,
			operation,
			job,
			observed_generation,
		)
		.await?;
		tx.commit().await?;
		Ok(wait)
	}

	/// Subscribe a seat's Run in the commit that saves its Operation's refusal.
	pub async fn seat_waits(&self, run: Uuid, operation: Uuid) -> Result<()> {
		let mut tx = self.begin().await?;
		let target = profiles::WaitSubscriptionTarget::seat(run, operation);
		profiles::open_or_join_sign_in(tx.as_mut(), &self.profile, 1, target).await?;
		tx.commit().await
	}

	/// Take the wait of a seat's Run over for its Work Queue item.
	pub async fn take_seat_sign_in(
		&self,
		run: Uuid,
	) -> Result<Option<aidash_domain::external_agent::ProfileHoldResolution>> {
		let mut tx = self.begin().await?;
		let answer = profiles::take_seat_sign_in(tx.as_mut(), &self.profile, run).await?;
		tx.commit().await?;
		Ok(answer)
	}

	/// Whether a committed change called the loop that tells the Card Writer.
	pub async fn card_writer_was_called() -> bool {
		tokio::time::timeout(std::time::Duration::ZERO, profiles::card_wake())
			.await
			.is_ok()
	}

	/// Subscribe a Work Queue item of `card` as the Card Writer does, or end that
	/// subscription as the item's cancellation does.
	pub async fn item_waits(&self, card: Uuid, item: &str, waits: bool) -> Result<()> {
		let mut tx = self.begin().await?;
		if waits {
			let target = profiles::WaitSubscriptionTarget {
				card_thread_id: Some(card),
				queue_name: Some("pages".into()),
				item_id: Some(item.to_owned()),
				attempt: Some(1),
				participant: Some("worker".into()),
				..Default::default()
			};
			profiles::open_or_join_sign_in(tx.as_mut(), &self.profile, 1, target).await?;
		} else {
			profiles::end_item_waits(tx.as_mut(), &self.profile.tenant, card, "pages", item)
				.await?;
		}
		tx.commit().await
	}

	/// The hold that a refused Operation of a seat's Run subscribed it to.
	pub async fn seat_operation_hold(
		&self,
		run: Uuid,
		operation: Uuid,
	) -> Result<Option<(Uuid, u64)>> {
		let mut tx = self.begin().await?;
		let hold = profiles::seat_operation_hold(tx.as_mut(), &self.profile.tenant, run, operation)
			.await?;
		tx.commit().await?;
		Ok(hold.map(|(id, generation, _)| (id, generation)))
	}

	/// Subscribe `run` to the account's sign-in hold.
	pub async fn wait_for_sign_in(
		&self,
		run: Uuid,
		observed_generation: u64,
	) -> Result<Option<aidash_domain::topology::work_queue::ProfileHoldRecord>> {
		let mut tx = self.begin().await?;
		let target = profiles::WaitSubscriptionTarget::run(run);
		let join =
			profiles::open_or_join_sign_in(tx.as_mut(), &self.profile, observed_generation, target)
				.await?;
		tx.commit().await?;
		Ok(match join {
			profiles::SignInHoldJoin::Opened(join) => Some(join.hold),
			profiles::SignInHoldJoin::StaleGeneration { .. } => None,
		})
	}

	/// Subscribe `run` to the hold for a missing API key.
	pub async fn wait_for_api_key(
		&self,
		run: Uuid,
		operation: Uuid,
	) -> Result<aidash_domain::topology::work_queue::ProfileHoldRecord> {
		let mut tx = self.begin().await?;
		let target = profiles::WaitSubscriptionTarget::seat(run, operation);
		let join =
			profiles::open_or_join_api_key_hold(tx.as_mut(), &self.profile, "missing", target)
				.await?;
		tx.commit().await?;
		Ok(join.hold)
	}

	/// Subscribe `run` to the outage of a used-up allowance without a reset time: a
	/// seat, or a Run whose delegated `operation` is over.
	pub async fn wait_for_allowance(
		&self,
		run: Uuid,
		operation: Uuid,
		delegated: bool,
	) -> Result<aidash_domain::topology::work_queue::ProfileHoldRecord> {
		let mut tx = self.begin().await?;
		let target = if delegated {
			profiles::WaitSubscriptionTarget::delegation(run, operation)
		} else {
			profiles::WaitSubscriptionTarget::seat(run, operation)
		};
		let join = profiles::open_or_join_allowance_outage(
			tx.as_mut(),
			&self.profile,
			None,
			"used up",
			Some(run),
			target,
		)
		.await?;
		tx.commit().await?;
		Ok(join.hold)
	}

	/// What the Run finds out about `hold` when it wakes.
	pub async fn hold_state(
		&self,
		run: Uuid,
		hold: &aidash_domain::topology::work_queue::ProfileHoldRecord,
	) -> Result<aidash_application::ports::execution::ExternalAgentSeatHoldState> {
		let mut tx = self.begin().await?;
		let state = profiles::run_hold(
			tx.as_mut(),
			&self.profile.tenant,
			run,
			hold.hold_id,
			hold.hold_generation,
			chrono::Utc::now(),
		)
		.await?;
		tx.commit().await?;
		Ok(state)
	}
}

/// Put the threshold of an activated Pilot Gate out of reach, so scaling and
/// Breaker E2E fixtures with more than ten items can exercise bulk concurrency.
/// It is no waiver: that needs an Intervention.
#[doc(hidden)]
pub async fn raise_pilot_threshold_for_test(
	f: &Federation,
	root_thread_id: Uuid,
	queue_name: &str,
) -> Result<()> {
	use aidash_domain::settlement::{PilotGateConfig, PilotGateInput, QueueId};
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let mut saved = conductor::journal::read(&mut *tx, root_thread_id)
		.await?
		.ok_or_else(|| Error::NotFound("Conducted Card not found".into()))?;
	let stream = saved
		.stream
		.clone()
		.ok_or_else(|| Error::NotFound("Conducted Card not found".into()))?;
	let gate = QueueId::new(stream.tenant, stream.subnode, queue_name)?;
	let state = &saved
		.state
		.queues
		.get(queue_name)
		.ok_or_else(|| Error::NotFound("Work Queue not found".into()))?
		.state;
	// Without an activated gate every item may start.
	let Some((expected_generation, config, endpoints)) =
		state.pilot_gate.as_ref().and_then(|gate| {
			Some((
				gate.config_generation()?,
				gate.config()?,
				gate.endpoints()?.clone(),
			))
		})
	else {
		return Ok(());
	};
	let events = state
		.decide_pilot(
			&gate,
			&PilotGateInput::Reconfigure {
				expected_generation,
				config: PilotGateConfig {
					bulk_threshold: u32::MAX,
					..config
				},
				endpoints,
			},
			chrono::Utc::now(),
		)
		.map_err(|refusal| Error::Conflict(refusal.to_string()))?;
	if events.is_empty() {
		return Ok(());
	}
	saved
		.change(
			&mut *tx,
			aidash_domain::topology::journal::Change::PilotGateRecorded {
				queue: queue_name.to_owned(),
				gate,
				events,
			},
			format!("pilot-threshold-test:{queue_name}:{expected_generation}"),
		)
		.await?;
	tx.commit().await?;
	Ok(())
}

/// Settle ready Work Queue items on `root_thread_id` directly so E2E tests
/// can inspect the typed `Result` returned by the Goal Judge settlement path.
/// Not a production entry point: no route calls it.
#[doc(hidden)]
pub async fn work_queue_settle_ready_items(
	f: &Federation,
	scope: &aidash_application::tenancy::TenancyScope,
	root_thread_id: Uuid,
	nonblocking_lock: bool,
) -> Result<()> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		conductor::work_queues::judge::settle_ready_items(
			outside,
			f,
			scope,
			root_thread_id,
			nonblocking_lock,
		)
		.await
	}))
	.await
}

/// `Federation::run_message_limit`, read as a Work Queue delivery reads it: on
/// one open transaction, where a second connection is refused (ADR 0260).
#[doc(hidden)]
pub async fn message_limit_in_transaction(f: &Federation, run: &Run) -> Result<usize> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					crate::database::native::borrowed(f.message_limit_in(&mut **tx, run)).await
				})
				.await
		},
	))
	.await
}

/// Exercise Graph View reads with a resolved remote Participant and physical links.
pub async fn replace_projected_topology(
	f: &Federation,
	thread: Uuid,
	document: aidash_domain::topology::Topology,
	links: std::collections::BTreeMap<String, Uuid>,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let mut saved = conductor::journal::read(&mut **tx, thread)
						.await?
						.ok_or_else(|| {
							Error::Internal(
								"the queue journal the test helper stages is missing".into(),
							)
						})?;
					let mut applied = saved.state.topology.clone().ok_or_else(|| {
						Error::Internal(
							"the queue journal the test helper stages is missing".into(),
						)
					})?;
					applied.document = document;
					applied.links = links;
					let key = format!("graph-revision-{}", saved.revision + 1);
					saved
						.change(
							&mut **tx,
							aidash_domain::topology::journal::Change::TopologyApplied(applied),
							key,
						)
						.await?;
					Ok(())
				})
				.await
		},
	))
	.await
}

/// Leave an existing Item at the crash boundary after its Back Pass reply
/// commits and before the next start. Keep its real Task and receiver Runs.
#[doc(hidden)]
pub async fn stage_queue_correction(
	f: &Federation,
	thread: Uuid,
	queue: &str,
	item: &str,
) -> Result<()> {
	use conductor::work_queues::{ItemPhase, PendingItemNotice, journal_item_phase};
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			f.store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let mut saved = conductor::journal::read(&mut **tx, thread)
						.await?
						.ok_or_else(|| {
							Error::Internal(
								"the queue journal the test helper stages is missing".into(),
							)
						})?;
					journal_item_phase(
						&f.store,
						&mut **tx,
						&mut saved,
						queue,
						item,
						ItemPhase::WaitingForCorrection,
						"back-pass",
					)
					.await?;
					saved
						.runtime
						.queues
						.get_mut(queue)
						.ok_or_else(|| {
							Error::Internal(
								"the queue journal the test helper stages is missing".into(),
							)
						})?
						.update_progress(item, |progress| {
							for name in &progress.entries {
								progress.pending_notices.push(PendingItemNotice {
									recipient: Some(name.clone()),
									messages: vec![aidash_domain::agent_result::NoticeText::agent(
										format!("Correct {item} for {name}"),
									)],
									pieces: Vec::new(),
								});
							}
						})
						.ok_or_else(|| {
							Error::Internal(
								"the queue journal the test helper stages is missing".into(),
							)
						})?;
					saved.persist_in(&mut **tx, thread).await
				})
				.await
		},
	))
	.await
}

/// Exercise the parent lease with a real remote admission, without asking a
/// model to build a team. The test may revoke authority after Home has replied.
#[doc(hidden)]
pub async fn recheck_admitting_run(
	f: &Federation,
	child: &SubjectIdentity,
	parent_run: &Run,
	after_describe: impl AsyncFnOnce(),
) -> Result<()> {
	use crate::authorization::peer::parent;

	let record = parent::discover(
		f.store.pool.in_scope(&child.tenancy()?),
		&parent_run.metadata(),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let prepared = test_root(async |outside| parent::describe(outside, f, record).await).await;
	after_describe().await;
	// The scope ends with an error, so a refusal rolls back as it does in `require`.
	let mut failure = None;
	let ended = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			Access::scoped(outside, &f.store, child, async |owner| {
				let subjects = owner.subjects.clone();
				let context = owner.context.clone();
				if let Err(refused) =
					parent::check_in(f, owner, parent_run.id, Some(prepared)).await
				{
					failure = Some(refused);
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				if owner.subjects != subjects
					|| owner.context != context
					|| owner.identity.credential_id != child.credential_id
				{
					return Err(Error::Internal("parent authority escaped its loan".into()));
				}
				Ok(())
			})
			.await
		},
	))
	.await;
	if let Some(failure) = failure {
		if let Some(id) = failure.retire_binding {
			test_root(async |outside| {
				SubjectIdentity::retire_binding(outside, &f.store.pool, id).await
			})
			.await?;
		}
		return Err(failure.error);
	}
	ended
}

#[doc(hidden)]
pub fn on_next_member_check(
	root: Uuid,
	hook: Box<dyn FnOnce() -> futures_util::future::BoxFuture<'static, ()> + Send>,
) {
	conductor::plan::on_next_member_check(root, hook);
}

#[doc(hidden)]
pub fn force_next_plan_read_timeout(root: Uuid) {
	conductor::plan::force_next_plan_read_timeout(root);
}

/// A Card's Conductor Request ledger with the summary columns its row keeps
/// beside it (ADR 0240 §1).
#[doc(hidden)]
pub struct StoredConductorRequests {
	pub ledger: aidash_domain::conductor_request::ConductorRequestLedger,
	/// Undecided requests, as the row counts them for the sweep.
	pub open_requests: i32,
	/// Whether the row says the host still owes a delivery or a wake.
	pub owes_delivery: bool,
	pub revision: i64,
}

/// The Conductor Request ledger of `card` as the Card Writer last saved it,
/// or `None` while the Card never ran the request contract.
#[doc(hidden)]
pub async fn conductor_requests(
	f: &Federation,
	card: Uuid,
) -> Result<Option<StoredConductorRequests>> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let row: Option<(serde_json::Value, i32, bool, i64)> = crate::database::native::query_as(
		&Query::select()
			.columns(["ledger", "open_requests", "owes_delivery", "revision"].map(Alias::new))
			.from(Alias::new("conductor_request_ledgers"))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["ledger", "open_requests", "owes_delivery", "revision"])
	.fetch_optional(&mut *tx)
	.await?;
	tx.commit().await?;
	row.map(|(ledger, open_requests, owes_delivery, revision)| {
		Ok(StoredConductorRequests {
			ledger: serde_json::from_value(ledger)?,
			open_requests,
			owes_delivery,
			revision,
		})
	})
	.transpose()
}

/// One pass of the 30-second reconciler, the Card-scoped Conductor Request
/// sweep included, as the server's loop runs it.
#[doc(hidden)]
pub async fn reconcile_pass(f: &Federation) -> Result<()> {
	test_root(async |outside| conductor::journal::reconcile::reconcile(outside, f).await).await
}

/// Deliver an ordinary team notice to `run`: an input that has nothing to do
/// with any Conductor Request, as another member's note would be.
#[doc(hidden)]
pub async fn deliver_notice(f: &Federation, run: Uuid, content: &str, key: &str) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	crate::apps::execution::models::RunInput::reserve_recipient(
		&mut *tx,
		run,
		crate::database::lock_order::LockMode::KeyShare,
	)
	.await?;
	conductor::work_queues::deliver_notice_in(
		&f.store,
		&mut *tx,
		run,
		&[aidash_domain::agent_result::NoticeText::agent(content)],
		format!("team-notice:test:{key}"),
		None,
		None,
	)
	.await?;
	tx.commit().await?;
	f.notify.notify_waiters();
	Ok(())
}

/// End the parked Run `run` as completed and record that in its Subnode
/// Journal, the way its last save does, without the Card ledger hearing of it:
/// the moment between a Run's end and the next sweep.
#[doc(hidden)]
pub async fn end_run_before_the_sweep(f: &Federation, run: Uuid) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let mut ended = crate::apps::execution::models::RunInput::read_run(&mut *tx, run).await?;
	ended.state = aidash_domain::RunState::Completed(aidash_domain::run_state::TerminalState {});
	let pending = ended.stored_pending()?;
	crate::database::lock_order::execute_update_for(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		false,
		|update| {
			update
				.value(Alias::new("phase"), "COMPLETED")
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await?;
	conductor::journal::record_run_ended_in(
		&mut *tx,
		run,
		ended.task_id,
		aidash_domain::RunPhase::Completed,
	)
	.await?;
	tx.commit().await?;
	Ok(())
}

/// What a Participant Run committing its wait on `request` now would do (the
/// reverse race of ADR 0240 §6): `Ok(false)` waits for the decision,
/// `Ok(true)` parks on a pending delivery, `Err(note)` does not wait at all.
/// Nothing is committed.
#[doc(hidden)]
pub async fn participant_wait(
	f: &Federation,
	run: Uuid,
	request: aidash_domain::conductor_request::ConductorRequestId,
) -> Result<std::result::Result<bool, String>> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let participant = crate::apps::execution::models::RunInput::read_run(&mut *tx, run).await?;
	let decision =
		conductor::requests::participant_wait(&f.store, &mut *tx, &participant, request).await?;
	// A save of this Run can follow in the same transaction.
	crate::apps::execution::models::RunInput::queue_receiver(&mut *tx, run).await?;
	tx.rollback().await?;
	Ok(decision)
}

/// Evaluate a wait (`Some`) or the completion (`None`) of Conductor Run
/// `run` the way the Card Writer does in the transaction that would commit
/// it. `Ok(None)`: it may commit.
#[doc(hidden)]
pub async fn conductor_wait(
	f: &Federation,
	run: Uuid,
	wait: Option<aidash_domain::conductor_wait::AbandoningWait>,
	tasks: &[Uuid],
) -> Result<Option<aidash_domain::conductor_wait::ConductorWaitDenial>> {
	conductor_wait_around(f, run, wait, tasks, async {}, async {}).await
}

/// [`conductor_wait`] with `reconciled` run after the Card's ledger was
/// brought up to date and before the decision, and `decided` run after the
/// decision while its transaction is still open.
#[doc(hidden)]
pub async fn conductor_wait_around(
	f: &Federation,
	run: Uuid,
	wait: Option<aidash_domain::conductor_wait::AbandoningWait>,
	tasks: &[Uuid],
	reconciled: impl Future<Output = ()>,
	decided: impl Future<Output = ()>,
) -> Result<Option<aidash_domain::conductor_wait::ConductorWaitDenial>> {
	use conductor::requests;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let conductor = crate::apps::execution::models::RunInput::read_run(&mut *tx, run).await?;
	let ledger = requests::wait_ledger(&f.store, &mut *tx, &conductor, true).await?;
	reconciled.await;
	let denial = match &ledger {
		Some(ledger) => {
			requests::decide_wait(&f.store, &mut *tx, ledger, &conductor, wait, tasks).await?
		}
		None => None,
	};
	if denial.is_none() {
		// The save of the wait, or the completion, writes the Conductor's Run.
		crate::apps::execution::models::RunInput::queue_receiver(&mut *tx, run).await?;
	}
	decided.await;
	tx.rollback().await?;
	Ok(denial.map(|(denial, _)| *denial))
}

/// Whether an operation that can bind a successor on the team of `member`
/// waits while another transaction holds the Card's head.
#[doc(hidden)]
pub async fn binding_waits_for_the_card(f: &Federation, member: Uuid) -> Result<bool> {
	use crate::apps::execution::models::{CardHead, RunInput};
	use conductor::requests;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut holder = f.store.pool.begin(&scope).await?;
	let run = RunInput::read_run(&mut *holder, member).await?;
	let team = requests::parent_card(&mut *holder, run.thread_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::HandoffProvenanceDenied,
		))?;
	let card = requests::card_of_team(&mut *holder, team).await?;
	CardHead::lock_ordered(&mut *holder, card).await?;
	let waits = binding_waits(f, team).await;
	holder.rollback().await?;
	waits
}

/// Whether an operation of its own that binds a successor on `team` finds a lock held.
async fn binding_waits(f: &Federation, team: Uuid) -> Result<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut binding = f.store.pool.begin(&scope).await?;
	crate::database::authority_change::set_local(&mut *binding, "lock_timeout", "50ms".into())
		.await?;
	let held = conductor::requests::hold_for_bind(&mut *binding, team)
		.await
		.map(|_| ());
	binding.rollback().await?;
	match held {
		Ok(()) => Ok(false),
		Err(error) if error.has_database_code("55P03") => Ok(true),
		Err(error) => Err(error),
	}
}

/// Whether another transaction can write Run `run` now, as its end would.
#[doc(hidden)]
pub async fn run_is_writable(f: &Federation, run: Uuid) -> Result<bool> {
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme")?;
	let mut tx = f.store.pool.begin(&scope).await?;
	let locked = crate::apps::execution::models::RunInput::queue_receiver(&mut *tx, run).await;
	tx.rollback().await?;
	match locked {
		Ok(_) => Ok(true),
		Err(error) if error.has_database_code("55P03") => Ok(false),
		Err(error) => Err(error),
	}
}

/// Exercise both authorization gates without dispatching to the Runner.
pub async fn check_journal_query(store: &super::Store, run: &Run) -> Result<()> {
	test_root(async |outside| {
		super::journal_query_access(outside, store, run)
			.await?
			.finish(Ok(()))
			.await
	})
	.await
}

/// Transaction-local uncommitted suffix inserted by [`probe_conducted_targets`]
/// to verify `native::committed_row` and the `has_direct_appends` probe.
#[doc(hidden)]
pub struct ConductedSuffix {
	pub tenant: String,
	pub node: String,
	pub card: Uuid,
	pub sequence: i64,
	pub dedup_key: String,
}

/// Key-share reservation target passed to `lock_order::queries::lock_event_keys`
/// inside [`probe_conducted_targets`].
#[doc(hidden)]
pub struct ConductedEventKeys {
	pub tenant: String,
	pub node: String,
	pub thread: Uuid,
}

/// Snapshot returned by [`probe_conducted_targets`] from the production
/// `conductor::journal::fetch_targets` join.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductedTargetSnapshot {
	pub identity: crate::cache::JournalIdentity,
	pub committed_sequence: u64,
	pub head_dedup_key: Option<String>,
	pub has_direct_appends: bool,
}

/// Execute the production `conductor::journal::fetch_targets` join inside the
/// caller's transaction `tx`, optionally inserting a transaction-local
/// (uncommitted) suffix row into `subnode_journal_events` before running
/// `fetch_targets` a second time, and optionally reserving event keys through
/// `lock_order::queries::lock_event_keys`. The caller owns `tx` and rolls it
/// back so no transaction-local suffix ever commits.
#[doc(hidden)]
pub async fn probe_conducted_targets(
	tx: &mut crate::database::native::Transaction,
	deployment: &str,
	subnode: Uuid,
	uncommitted_suffix: Option<ConductedSuffix>,
	reserve_keys: Option<ConductedEventKeys>,
) -> Result<(
	Option<ConductedTargetSnapshot>,
	Option<ConductedTargetSnapshot>,
)> {
	use crate::apps::execution::models::subnode_journal::JournalEvent;
	use reinhardt::db::orm::{Json, Model};

	let map_target = |target: conductor::journal::SubnodeTarget| ConductedTargetSnapshot {
		identity: target.identity,
		committed_sequence: target.committed_sequence,
		head_dedup_key: target.head_dedup_key,
		has_direct_appends: target.has_direct_appends,
	};
	let before = conductor::journal::fetch_targets(&mut **tx, deployment, &[subnode])
		.await?
		.remove(&subnode)
		.map(map_target);
	let after = if let Some(suffix) = uncommitted_suffix {
		JournalEvent::objects()
			.insert_with_executor(
				&mut **tx,
				&JournalEvent {
					subnode,
					tenant: suffix.tenant,
					node: suffix.node,
					card: suffix.card,
					sequence: suffix.sequence,
					management_subnode: None,
					dedup_key: suffix.dedup_key,
					event: Json(serde_json::json!({"kind": "probe_suffix"})),
				},
			)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		conductor::journal::fetch_targets(&mut **tx, deployment, &[subnode])
			.await?
			.remove(&subnode)
			.map(map_target)
	} else {
		None
	};
	if let Some(keys) = reserve_keys {
		crate::database::lock_order::queries::lock_event_keys(
			&mut **tx,
			&keys.tenant,
			Some(&keys.node),
			Some(keys.thread),
		)
		.await?;
	}
	Ok((before, after))
}

/// Seed a released Task Layer backed by real catalogued blobs and a Space Base
/// manifest so integration tests exercise genuine `judge::storage` file
/// verification (ADR 0211). Not a production entry point.
#[doc(hidden)]
pub async fn seed_saved_task_layer(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	tenant: &str,
	task_id: Uuid,
	files: std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<Uuid> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let task = store.task(outside, &scope, task_id).await?;
	let space = store
		.thread(outside, &scope, task.thread_id)
		.await?
		.scratch_space_id;
	crate::apps::execution::repositories::task_pods::seed_saved_layer(
		outside, store, tenant, space, task_id, files,
	)
	.await
}

/// Append a real `file_read` (`own_task_layer`) Context Journal event for
/// `run_id` and return the updated `Context` so callers can keep
/// `task_executions.context` in sync while integration tests exercise genuine
/// `judge::storage` ReadBack verification (ADR 0211). Not a production entry point.
#[doc(hidden)]
pub async fn seed_read_back_event(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	tenant: &str,
	run_id: Uuid,
	rel_path: &str,
	content: &str,
) -> Result<aidash_domain::context::Context> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let mut run = store.run(outside, &scope, run_id).await?;
	run.context
		.push(aidash_domain::context::ContextEvent::Tool {
			call: aidash_domain::provider::ToolCall {
				id: format!("readback-{}", Uuid::new_v4()),
				name: "file_read".into(),
				arguments: serde_json::json!({"path": rel_path}),
			},
			result: serde_json::json!({
				"path": rel_path,
				"content": content,
				"encoding": "utf-8",
				"size": content.len(),
				"truncated": false,
				"read": {"source": "own_task_layer", "task": run.task_id},
			}),
			media: None,
		});
	let run_id = run.id;
	let updated = run.context.clone();
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			crate::apps::execution::repositories::context_journal::append(
				tx, run_id, &updated, false,
			)
			.await
		})
		.await?;
	Ok(run.context)
}
