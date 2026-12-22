//! Test seams for the conducted-Thread retirement (stage 3 of #1271).
//!
//! These functions exist so that the server test targets can start the
//! retirement path without driving the Conductor through a model call. They
//! are not production entry points: no route calls them.
use super::{Access, Error, Federation, Result, conductor};
use crate::apps::identity::services::{identity::SubjectIdentity, interaction};
use crate::apps::workspaces::repositories::goals;
use aidash_domain::{
	Run, Task, TaskModel, Thread, nodes::NodeName, registry::EntityRef, run_state::WaitingState,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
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
					},
					scratch_space_id: None,
				},
			)
			.await
			.map_err(|error| Error::Invalid(format!("conducted start: {error:?}")))?;
			let thread = opened.thread;
			let delegation = opened.delegation;
			let root = opened
				.task
				.ok_or_else(|| Error::NotFound("Conducted Root Task".into()))?;
			let (thread, task, run, agent_task) =
				Access::scoped(outside, &f.store, identity, async |access| {
					let task = access.task_read(root.id).await?;
					let scope =
						aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
					let mut run = f
						.store
						.runs(&scope)
						.await?
						.into_iter()
						.find(|run| run.task_id == task.id && run.thread_id == thread.id)
						.ok_or_else(|| Error::NotFound("Conductor Run".into()))?;
					goals::change(
						&mut **access.tx,
						&task,
						&identity.subject,
						goals::Change {
							goal: Some(goal.into()),
							expected_revision: task.revision,
							resume: false,
						},
					)
					.await
					.map_err(|error| Error::Invalid(format!("goal: {error:?}")))?;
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
					crate::database::native::query(
						&Query::update()
							.table(Alias::new("task_executions"))
							.value(Alias::new("phase"), "WAITING")
							.value(Alias::new("pending"), run.stored_pending()?)
							.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
							.and_where(Expr::col("id").eq(Expr::value(run.id)))
							.and_where(Expr::col("revision").eq(Expr::value(run.revision)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **access.tx)
					.await?;
					Ok((thread, task, run, agent_task))
				})
				.await?;
			Ok((thread, task, run, agent_task, delegation))
		}),
	)
	.await?;
	// The delegation ran inside the transaction just committed, so read the
	// Agent's Run in a fresh transaction.
	let scope = aidash_application::tenancy::TenancyScope::tenant(&identity.tenant)?;
	let agent_run = f
		.store
		.runs(&scope)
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

impl super::StepAuthority {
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
			return Err(Error::Forbidden);
		}
		// The harness opens the execution lease again before dispatching a tool.
		{
			let mut slot = self.0.access.write().await;
			super::reopen_slot(&mut slot, &f.store, Some(run)).await?;
		}
		let result = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				self.0
					.conduct_from_tool(outside, f, run, operation, input, key)
					.await
			}),
		)
		.await;
		self.0.access.write().await.release().await?;
		result
	}

	/// Run a team operation (`goal_propose`,
	/// `topology_check`, `topology_apply`, `work_handoff`, `queue_enqueue`) under its lease with a call key the
	/// caller chooses, so a test can replay the key as a retried call would
	/// (#1439). Not a production entry point.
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
			"goal_propose" | "topology_check" | "topology_apply" | "work_handoff" | "queue_enqueue"
		) {
			return Err(Error::Forbidden);
		}
		{
			let mut slot = self.0.access.write().await;
			super::reopen_slot(&mut slot, &f.store, Some(run)).await?;
		}
		let result = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				self.0
					.conduct_from_tool(outside, f, run, operation, input, key)
					.await
			}),
		)
		.await;
		self.0.access.write().await.release().await?;
		result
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
		let mut slot = self.0.access.write().await;
		super::reopen_slot(&mut slot, &f.store, Some(run)).await?;
		let result = batch::scope(async {
			let lease = slot.active_mut()?;
			crate::authorization::catalog::list_in(lease, &Default::default()).await?;
			let mut access = Access::under_lease(lease).await?;
			batch::begin(&mut **access.tx).await?;
			let result = conductor::invoke(&mut access, f, run, "work_handoff", input, key).await;
			let result = batch::finish(&mut **access.tx, result).await;
			access.tx.queue_starts = None;
			access.finish(result).await
		})
		.await;
		slot.release().await?;
		let mut receipt = result?;
		// conduct consumes this internal list before returning the receipt.
		if let Some(map) = receipt.as_object_mut() {
			map.remove("dispatch");
		}
		Ok(receipt)
	}

	/// `task_plan_read` preparation (`plan::view`) under the Run's lease,
	/// excluding tool dispatch and receipt persistence.
	#[doc(hidden)]
	pub async fn plan_view(&self, f: &Federation, run: &Run) -> Result<serde_json::Value> {
		let mut slot = self.0.access.write().await;
		super::reopen_slot(&mut slot, &f.store, Some(run)).await?;
		let result = Box::pin(conductor::plan::view(slot.active_mut()?, run.thread_id)).await;
		slot.release().await?;
		Ok(serde_json::to_value(result?)?)
	}

	/// `team_stop` as the Conductor Run calls it.
	pub async fn team_stop(
		&self,
		f: &Federation,
		run: &Run,
		reason: &str,
		key: &str,
	) -> Result<serde_json::Value> {
		{
			let mut slot = self.0.access.write().await;
			super::reopen_slot(&mut slot, &f.store, Some(run)).await?;
		}
		let result = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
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
			}),
		)
		.await;
		self.0.access.write().await.release().await?;
		result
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
	conductor::work_queues::evaluation_pass_at(f, now).await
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
						.ok_or(Error::Forbidden)?;
					let mut applied = saved.state.topology.clone().ok_or(Error::Forbidden)?;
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
						.ok_or(Error::Forbidden)?;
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
						.ok_or(Error::Forbidden)?
						.update_progress(item, |progress| {
							for name in &progress.entries {
								progress.pending_notices.push(PendingItemNotice {
									recipient: Some(name.clone()),
									messages: vec![format!("Correct {item} for {name}")],
								});
							}
						})
						.ok_or(Error::Forbidden)?;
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
	.ok_or(Error::Forbidden)?;
	let prepared = parent::describe(f, record).await;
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
					return Err(Error::Forbidden);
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
		if let Some(run) = &failure.erase_run
			&& let Err(error) =
				crate::apps::knowledge::repositories::remote_memory_reads::erase_receiver(
					&f.store, run,
				)
				.await
		{
			tracing::warn!(run=%run.id, %error, "invalidated receiver quotation cleanup remains pending or failed");
		}
		if let Some(id) = failure.retire_binding {
			SubjectIdentity::retire_binding(&f.store.pool, id).await?;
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
