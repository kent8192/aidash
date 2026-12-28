//! Router and Watcher scripts of a Duty (#1011, ADR 0142). A script runs as a
//! Run of the Duty's Agent for its Requester, so Egress, External services,
//! approvals, cancel and purge apply as for any Run, but the harness makes the
//! script's tool calls itself and no model is asked. A Duty may name a
//! registered Script tool version instead, whose call is recorded like any other
//! (#1657 d3). Here a Duty starts those
//! Tasks, and the scheduler pass applies what they decided or found once they
//! end: a Router's action for its event, a Watcher's events delivered like a
//! webhook's.
use super::access::Lease;
use super::duties::{Work, requester_refused, start_with};
use crate::apps::workspaces::repositories::{
	duties as duty_repository, duty_events as event_repository, duty_scripts as repository,
	duty_seats, goals,
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::SubjectIdentity},
	federation::Federation,
};
use aidash_domain::{
	TaskStatus,
	duties::{
		Duty, Halt, Tick, TickStatus,
		events::{self, DutyEvent, EventOutcome, EventSource, TriggerKind},
		scripts::{self, Program, Role, RouterAction},
	},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use serde_json::{Value, json};
use uuid::Uuid;

/// Script Tasks settled and Watchers run per pass; the rest wait for the next.
const BATCH: u64 = 32;

/// Opens a Card for the script as the lease's person. Records the invocation
/// against the Entry Point Task and returns that Task's ID. `input` reaches an
/// inline script on stdin and a Script tool as its input.
async fn start_script(
	f: &Federation,
	lease: &mut Lease<'_>,
	duty: &Duty,
	(role, event): (Role, Option<Uuid>),
	(program, input): (Program<'_>, Option<Value>),
	now: DateTime<Utc>,
) -> Result<Uuid> {
	let (title, description) = match role {
		Role::Router => (
			format!("Router of {}", duty.definition.title),
			"Runs the Duty's Router on one event without a model; its result is the Router's decision.",
		),
		Role::Watcher => (
			format!("Watcher of {}", duty.definition.title),
			"Runs the Duty's Watcher without a model; its result is the events it found.",
		),
	};
	// Each start has a key of its own: several may start in one pass.
	let root = start_with(
		f,
		lease,
		duty,
		(Utc::now(), ""),
		(title, description.to_owned()),
		Work::Script(role),
	)
	.await?;
	let run = crate::apps::execution::capabilities::services::endpoints::run_of_task(
		lease.access_mut(),
		root,
	)
	.await?;
	let task = run
		.recovery
		.handoff_task
		.ok_or_else(|| Error::Conflict("Duty script has no Entry Point Task".into()))?;
	let tenant = lease.access_mut().identity.tenant.clone();
	let stdin = match program {
		Program::Inline(_) => Some(input.map(|input| input.to_string()).unwrap_or_default()),
		Program::Tool(tool) => {
			let node = duty_repository::thread_node(lease.tx(), &tenant, duty.thread_id).await?;
			crate::apps::registry::services::script_calls::start_for_duty(
				f,
				lease.access_mut(),
				&aidash_domain::nodes::NodeName::parse(&node)?,
				(duty.id, task),
				&scripts::script_tool(tool)?,
				&input.unwrap_or_else(|| json!({})),
			)
			.await?;
			None
		}
	};
	repository::insert_run(
		lease.tx(),
		&tenant,
		repository::NewRun {
			task,
			duty: duty.id,
			role,
			event,
			program,
			stdin,
			now,
		},
	)
	.await?;
	Ok(task)
}

/// Starts the Duty's Router on one event, which the caller records as
/// `routing`. The Router reads the event, its trigger and the Duty's open
/// Tasks.
pub(crate) async fn route(
	f: &Federation,
	lease: &mut Lease<'_>,
	duty: &Duty,
	router: Program<'_>,
	(kind, event): (&TriggerKind, &DutyEvent),
	now: DateTime<Utc>,
) -> Result<()> {
	let tenant = lease.access_mut().identity.tenant.clone();
	let open = repository::open_tasks(lease.tx(), &tenant, duty.id, Some(&duty.requester)).await?;
	let input = scripts::router_input(&event.payload, (event.trigger_id, kind.as_str()), &open);
	start_script(
		f,
		lease,
		duty,
		(Role::Router, Some(event.id)),
		(router, Some(input)),
		now,
	)
	.await?;
	Ok(())
}

/// The person a Duty acts as.
fn requester(tenant: &str, duty: &Duty) -> SubjectIdentity {
	SubjectIdentity {
		http_session: None,
		credential_id: duty.credential_id,
		tenant: tenant.to_owned(),
		subject: duty.requester.clone(),
	}
}

async fn load(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
) -> Result<Option<Duty>> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			duty_repository::load(&mut **tx, tenant, id, false).await
		})
		.await
}

/// Runs every Watcher that is due, each as its Duty's Requester. Returns the
/// Tasks started. A Watcher whose previous run is still open waits for the
/// next interval; one that cannot start records a failed event and waits too.
pub(crate) async fn run_watchers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<Vec<Uuid>> {
	let due = match repository::due_watchers(outside, &f.store.pool, now, BATCH).await {
		Ok(due) => due,
		Err(error) => {
			tracing::warn!(%error, "due Watchers could not be read");
			return Ok(vec![]);
		}
	};
	let mut started = vec![];
	for (tenant, id) in due {
		match watch(outside, f, &tenant, id, now).await {
			Ok(Some(task)) => started.push(task),
			Ok(None) => {}
			// A database outage leaves the Watcher due for the next pass.
			Err(error) if error.is_transient_database() => {
				tracing::warn!(%error, duty = %id, "a Duty's Watcher waits for the database");
				outside.continue_after(error)?;
			}
			Err(error) => {
				tracing::warn!(%error, duty = %id, "a Duty's Watcher could not start");
				let reason = error.words();
				outside.continue_after(error)?;
				if let Err(error) = watcher_failed(outside, f, &tenant, id, now, &reason).await {
					tracing::warn!(%error, duty = %id, "a Watcher failure could not be recorded");
					outside.continue_after(error)?;
				}
			}
		}
	}
	Ok(started)
}

/// Claims one due Watcher and starts its Task, unless its previous run is open.
async fn watch(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<Uuid>> {
	let Some(duty) = load(outside, f, tenant, id).await? else {
		return Ok(None);
	};
	let mut authorized = false;
	match Access::scoped(
		outside,
		&f.store,
		&requester(tenant, &duty),
		async |access| {
			authorized = true;
			let mut lease = Lease::from_borrowed(access);
			let Some(duty) = repository::claim_watcher(lease.tx(), tenant, id, now).await? else {
				return Ok(None);
			};
			let Some((program, watcher)) = duty.definition.watcher_program() else {
				return Ok(None);
			};
			repository::advance_watcher(lease.tx(), tenant, duty.id, watcher.next_after(now)?)
				.await?;
			if repository::watching(lease.tx(), tenant, duty.id).await? {
				return Ok(None);
			}
			start_script(
				f,
				&mut lease,
				&duty,
				(Role::Watcher, None),
				(program, None),
				now,
			)
			.await
			.map(Some)
		},
	)
	.await
	{
		Ok(value) => Ok(value),
		Err(error) if !authorized && requester_refused(&error) => {
			// The Requester left or lost access: the Duty stops, as a tick would.
			stop_for_requester(outside, f, tenant, id, now).await?;
			Ok(None)
		}
		Err(error) => Err(error),
	}
}

/// A Watcher that could not start waits for its next interval, and its
/// Duty's events say why.
async fn watcher_failed(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
	reason: &str,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(duty) = duty_repository::load(tx, tenant, id, true).await? else {
				return Ok(());
			};
			let Some((_, watcher)) = duty.definition.watcher_program() else {
				return Ok(());
			};
			repository::advance_watcher(tx, tenant, id, watcher.next_after(now)?).await?;
			let event = script_event(
				&duty,
				now,
				EventOutcome::Failed,
				format!("Watcher: {reason}"),
			);
			event_repository::insert_event(
				tx,
				tenant,
				duty.thread_id,
				&event,
				None,
				event_repository::StorageCheck::Unchecked,
			)
			.await?;
			Ok(())
		})
		.await
}

async fn stop_for_requester(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let Some(mut duty) = duty_repository::load(tx, tenant, id, true).await? else {
				return Ok(());
			};
			if duty.halt.is_some() {
				return Ok(());
			}
			duty.stop_because(
				Halt::RequesterLeft,
				Some("the Requester lost access".into()),
				now,
			);
			duty.updated_at = now;
			duty_repository::save(tx, tenant, &duty).await?;
			Ok(())
		})
		.await
}

/// An event a Watcher run itself records: why it failed, or what it dropped.
fn script_event(
	duty: &Duty,
	now: DateTime<Utc>,
	outcome: EventOutcome,
	reason: String,
) -> DutyEvent {
	let id = Uuid::now_v7();
	DutyEvent {
		id,
		duty_id: duty.id,
		trigger_id: duty.id,
		seq: 0,
		source: EventSource::Watcher,
		topic: None,
		event_key: None,
		event_id: id,
		cause_task_id: None,
		cause_duty_id: None,
		chain_depth: 0,
		redelivered_from: None,
		attempts: 0,
		next_retry_at: None,
		received_at: now,
		payload: Value::Null,
		payload_visible: true,
		outcome,
		reason: Some(reason),
		task_id: None,
		router: None,
	}
}

/// Applies the outcome of every script Task that ended. Returns how many were
/// settled.
pub(crate) async fn settle_all(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	now: DateTime<Utc>,
) -> Result<usize> {
	let ended = match repository::ended(outside, &f.store.pool, BATCH).await {
		Ok(ended) => ended,
		Err(error) => {
			tracing::warn!(%error, "ended Duty scripts could not be read");
			return Ok(0);
		}
	};
	let mut settled = 0;
	for script in ended {
		match settle(outside, f, &script, now).await {
			Ok(true) => settled += 1,
			Ok(false) => {}
			Err(error) => {
				tracing::warn!(%error, task = %script.task, "a Duty script could not be settled");
				outside.continue_after(error)?;
			}
		}
	}
	Ok(settled)
}

/// Settles one ended script Task as its Duty's Requester, exactly once.
async fn settle(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	script: &repository::Ended,
	now: DateTime<Utc>,
) -> Result<bool> {
	let tenant = script.tenant.as_str();
	let Some(duty) = load(outside, f, tenant, script.duty).await? else {
		return Ok(false);
	};
	let mut authorized = false;
	match Access::scoped(
		outside,
		&f.store,
		&requester(tenant, &duty),
		async |access| {
			authorized = true;
			// Asked before the Duty is locked: the Threads a person may read come first.
			let readable = match script.event {
				Some(event) => super::duty_events::result_readable(access, event).await?,
				None => true,
			};
			let mut lease = Lease::from_borrowed(access);
			// Events of one Duty are applied one at a time, as they are delivered.
			// The Duty and the Router's event are locked before the script's own row.
			let Some(duty) = duty_repository::load(lease.tx(), tenant, duty.id, true).await? else {
				return Ok(false);
			};
			let event = match script.event {
				Some(event) => event_repository::find(lease.tx(), tenant, event).await?,
				None => None,
			};
			if !repository::settle(lease.tx(), tenant, script.task, now).await? {
				return Ok(false);
			}
			// The script read with the authority of whoever was the Requester when it
			// started. What it decided or found is never used for a successor.
			let task = goals::task(lease.tx(), script.task, false).await?;
			if task.created_by != duty.requester {
				match script.event {
					// It waits again, so the successor's own Router decides.
					Some(event) => {
						event_repository::conclude(
							lease.tx(),
							tenant,
							event,
							(EventOutcome::Pending, None),
							None,
							(None, None),
						)
						.await?;
					}
					None => {
						let reason = "Watcher: the Duty changed hands while it ran".to_owned();
						let event = script_event(&duty, now, EventOutcome::Failed, reason);
						event_repository::insert_event(
							lease.tx(),
							tenant,
							duty.thread_id,
							&event,
							None,
							event_repository::StorageCheck::Unchecked,
						)
						.await?;
					}
				}
				return Ok(true);
			}
			let (stdout, error) = repository::outcome(lease.tx(), tenant, script.task).await?;
			let output = match script.status {
				TaskStatus::Completed => Ok(stdout.unwrap_or_default()),
				TaskStatus::Cancelled | TaskStatus::Abandoned => {
					Err("its Task was cancelled".to_owned())
				}
				_ => Err(error.unwrap_or_else(|| "its Task failed".into())),
			};
			match script.role {
				Role::Router => {
					if script.event.is_none() {
						return Err(Error::Invalid("a Router run names no event".into()));
					}
					// An event that went with its trigger leaves nothing to decide.
					match event {
						// The Requester may have lost it while the Router ran.
						Some((event, _)) if !readable => {
							let reason = aidash_domain::duties::skip::RESULT_UNREADABLE.to_owned();
							event_repository::conclude(
								lease.tx(),
								tenant,
								event.id,
								(EventOutcome::Failed, Some(reason)),
								None,
								(None, None),
							)
							.await?;
						}
						Some(event) => {
							decide(f, &mut lease, &duty, event, output, now).await?;
						}
						None => {}
					}
				}
				Role::Watcher => match output.and_then(|stdout| scripts::parse_watcher(&stdout)) {
					Ok(found) => {
						if let Some(dropped) = found.dropped {
							let event = script_event(&duty, now, EventOutcome::Dropped, dropped);
							event_repository::insert_event(
								lease.tx(),
								tenant,
								duty.thread_id,
								&event,
								None,
								event_repository::StorageCheck::Unchecked,
							)
							.await?;
						}
						for payload in found.events {
							event_repository::enqueue(
								lease.tx(),
								tenant,
								duty.thread_id,
								duty.id,
								None,
								EventSource::Watcher,
								None,
								now,
								payload,
								None,
							)
							.await?;
						}
					}
					Err(reason) => {
						let event = script_event(
							&duty,
							now,
							EventOutcome::Failed,
							format!("Watcher: {reason}"),
						);
						event_repository::insert_event(
							lease.tx(),
							tenant,
							duty.thread_id,
							&event,
							None,
							event_repository::StorageCheck::Unchecked,
						)
						.await?;
					}
				},
			}
			Ok(true)
		},
	)
	.await
	{
		Err(error) if !authorized && requester_refused(&error) => {
			// Nothing can act for a Requester who lost access: the outcome is
			// recorded as failed and nothing else happens.
			settle_failed(outside, f, script, &duty, now, "the Requester lost access").await
		}
		// Anything else, such as a database outage, waits for the next pass.
		Err(error) if !authorized => Err(error),
		// Watcher output failures are recorded above. If writing the receipts
		// or pending events fails, keep the script unsettled for the next pass.
		Err(error) if script.role == Role::Watcher || error.is_transient_database() => Err(error),
		// A Router decision that was refused is recorded on its event.
		Err(error) => {
			settle_failed(
				outside,
				f,
				script,
				&duty,
				now,
				&super::duties::recorded_reason(&error),
			)
			.await
		}
		settled => settled,
	}
}

/// Settles a script Task whose outcome cannot be applied, recording why.
async fn settle_failed(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	script: &repository::Ended,
	duty: &Duty,
	now: DateTime<Utc>,
	reason: &str,
) -> Result<bool> {
	let tenant = script.tenant.as_str();
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// The same order as `settle`.
			if duty_repository::load(&mut *tx, tenant, duty.id, true)
				.await?
				.is_none()
			{
				return Ok(false);
			}
			if let Some(event) = script.event {
				event_repository::find(&mut *tx, tenant, event).await?;
			}
			if !repository::settle(tx, tenant, script.task, now).await? {
				return Ok(false);
			}
			match (script.role, script.event) {
				(Role::Router, Some(event)) => {
					event_repository::conclude(
						tx,
						tenant,
						event,
						(EventOutcome::Failed, Some(format!("Router: {reason}"))),
						None,
						(None, None),
					)
					.await?;
				}
				_ => {
					let event = script_event(
						duty,
						now,
						EventOutcome::Failed,
						format!("Watcher: {reason}"),
					);
					event_repository::insert_event(
						tx,
						tenant,
						duty.thread_id,
						&event,
						None,
						event_repository::StorageCheck::Unchecked,
					)
					.await?;
				}
			}
			Ok(true)
		})
		.await
}

/// Whether `task` ended, holding its row so that it cannot end before the caller
/// commits what it hands to it.
async fn ended(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<bool> {
	Ok(goals::task(tx, task, true).await?.status.is_terminal())
}

/// Applies a Router's decision about one event, as the Duty's Requester, in
/// the lease that settles the Router's Task.
async fn decide(
	f: &Federation,
	lease: &mut Lease<'_>,
	duty: &Duty,
	(event, kind): (DutyEvent, TriggerKind),
	output: std::result::Result<String, String>,
	now: DateTime<Utc>,
) -> Result<()> {
	let tenant = lease.access_mut().identity.tenant.clone();
	let action = match output.and_then(|stdout| scripts::parse_router(&stdout)) {
		Ok(action) => action,
		Err(reason) => {
			return event_repository::conclude(
				lease.tx(),
				&tenant,
				event.id,
				(EventOutcome::Failed, Some(format!("Router: {reason}"))),
				None,
				(None, None),
			)
			.await;
		}
	};
	let (outcome, reason, task, run) = match &action {
		RouterAction::Drop {} => (EventOutcome::Dropped, None, None, None),
		RouterAction::Act {} => (EventOutcome::Acted, None, None, None),
		RouterAction::Task {
			title,
			description,
			key,
			conductor,
		} => {
			let open = match key {
				Some(key) => {
					repository::open_work(lease.tx(), &tenant, (duty.id, &duty.requester), key)
						.await?
				}
				None => None,
			};
			// Work that ends now settles after this decision, since both hold the
			// Duty's row: until its result was routed, the key is not free.
			let ending = match key {
				Some(key) => {
					(match &open {
						Some(open) => ended(lease.tx(), open.task).await?,
						None => false,
					}) || repository::unsettled_work(lease.tx(), &tenant, duty.id, key, &event)
						.await?
				}
				None => false,
			};
			if ending {
				return event_repository::conclude(
					lease.tx(),
					&tenant,
					event.id,
					(EventOutcome::Pending, None),
					None,
					(None, None),
				)
				.await;
			}
			if let Some(open) = open {
				// One piece of work per key: the event goes to the open Task, and
				// one that says nothing new costs no model call (#1659).
				if open.payload == event.payload {
					let reason = aidash_domain::duties::skip::UNCHANGED.to_owned();
					(EventOutcome::Skipped, Some(reason), None, None)
				} else if let Some(run) = repository::active_run(lease.tx(), open.task).await? {
					(EventOutcome::Delivered, None, Some(open.task), Some(run))
				} else {
					let reason = format!(
						"Router: Task {} is open under this key but no Run works on it",
						open.task
					);
					(EventOutcome::Failed, Some(reason), None, None)
				}
			} else if duty.halt.is_some() {
				let reason = format!("the Duty is {}", duty.status());
				(EventOutcome::Skipped, Some(reason), None, None)
			} else if duty_seats::is_over(lease.tx(), &tenant, duty.id).await? {
				let reason = aidash_domain::duties::skip::THREAD_ENDED.to_owned();
				(EventOutcome::Skipped, Some(reason), None, None)
			} else if let Some(reason) =
				super::duties::budget_skip(lease, &tenant, duty, now).await?
			{
				(EventOutcome::Skipped, Some(reason), None, None)
			} else {
				let description = events::event_task_description(
					&duty.definition.mission,
					&event,
					&kind,
					Some((title, description)),
				);
				// The Task keeps the Duty's own title: a Router often copies
				// event fields (a pull request title, a mail subject) into
				// its title, which would reach the model outside the data
				// fence. Its title and description stay inside it (ADR 0142).
				// Several decisions may start Tasks in one pass; each start
				// keys on its own time.
				let work = conductor
					.as_ref()
					.map_or(Work::Target, |work| Work::Conductor(&work.goal));
				let task = start_with(
					f,
					lease,
					duty,
					(Utc::now(), ""),
					(duty.definition.title.clone(), description),
					work,
				)
				.await?;
				duty_repository::insert_tick(
					lease.tx(),
					&tenant,
					duty.thread_id,
					&Tick {
						id: Uuid::new_v4(),
						duty_id: duty.id,
						scheduled_at: now,
						recorded_at: now,
						status: TickStatus::Started,
						reason: Some(format!("event: {} (router)", kind.as_str())),
						task_id: Some(task),
						started_by: None,
						conductor: conductor.is_some() || duty.definition.conductor,
					},
				)
				.await?;
				(EventOutcome::Started, None, Some(task), None)
			}
		}
		RouterAction::Deliver { task_id, .. } => {
			let open =
				repository::open_tasks(lease.tx(), &tenant, duty.id, Some(&duty.requester)).await?;
			let run = if open.iter().any(|task| task.task_id == *task_id)
				&& !ended(lease.tx(), *task_id).await?
			{
				repository::active_run(lease.tx(), *task_id).await?
			} else {
				None
			};
			match run {
				Some(run) => (EventOutcome::Delivered, None, Some(*task_id), Some(run)),
				None => (
					EventOutcome::Failed,
					Some(format!(
						"Router: {task_id} is not an open Task of this Duty"
					)),
					None,
					None,
				),
			}
		}
	};
	event_repository::conclude(
		lease.tx(),
		&tenant,
		event.id,
		(outcome, reason),
		Some(&action),
		(task, run),
	)
	.await?;
	// The input reaches the Task's Run as data with the event, as a booked
	// event does: its next Thread wait returns it (ADR 0142).
	if let Some(run) = run {
		event_repository::wake(lease.tx(), run, event.id).await?;
	}
	Ok(())
}
