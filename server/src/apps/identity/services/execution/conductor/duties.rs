//! The Duties a Topology document holds (#1659, ADR 0266). Applying a document
//! creates its Duty Seats as the person the Thread works for, waits for the
//! events it names, and lets go of what it no longer holds. The scheduler ends
//! the Duties themselves (`workspaces::services::duty_seats`).
use super::*;
use crate::apps::{
	registry::services::script_calls,
	workspaces::{
		models::duty_seats::DutySeat,
		repositories::{duties as records, duty_events, duty_seats as seats},
		services::duties::Adapter,
	},
};
use aidash_application::duties::{self as app, DutyScope};
use aidash_domain::{
	duties::templates::Template,
	topology::{DocumentDuty, DutyWait},
};
use chrono::Utc;

/// The words of a refusal the document's author can act on. Anything else, such
/// as a database outage, stays an error.
fn words(error: Error) -> Result<String> {
	match error {
		Error::NotFound(_)
		| Error::ForbiddenBecause(_)
		| Error::AuthorityRefused(_)
		| Error::Refused(_)
		| Error::ToolRefused(_)
		| Error::TaskModel(_)
		| Error::Conflict(_)
		| Error::Invalid(_) => Ok(error.to_string()),
		error => Err(error),
	}
}

/// The model a Seat chooses for an Agent that names none.
async fn selection(access: &mut Access, model: Option<&str>) -> Result<Option<TaskModel>> {
	let Some(model) = model else {
		return Ok(None);
	};
	let reference = EntityRef::parse_short(model)
		.ok_or_else(|| Error::Invalid("name an approved model, optionally with @version".into()))?;
	let entry = catalog::resolve(access, &reference, "model", "registry.read").await?;
	Ok(Some(TaskModel {
		model: EntityRef::from(&entry),
		reasoning_effort: None,
	}))
}

/// Whether the person may have this Duty, before anything is created.
async fn usable_seat(
	access: &mut Access,
	store: &crate::store::Store,
	duty: &Template,
	model: Option<&str>,
) -> Result<()> {
	let selection = selection(access, model).await?;
	let definition = duty.definition(
		duty.agent.as_ref().map(|agent| agent.reference()),
		selection,
	);
	definition.validate(Utc::now())?;
	if let Some(reason) = aidash_domain::identity::tenant_administration::duty_agent_refusal(
		"",
		definition.agent.as_ref().map(|agent| agent.id.as_str()),
	) {
		return Err(Error::Invalid(reason.into()));
	}
	for tool in definition.script_tools() {
		script_calls::callable(access, &aidash_domain::duties::scripts::script_tool(tool)?).await?;
	}
	// A document names no Scratch Space, so the operator's limits never apply.
	let scratch_policy = crate::config::ScratchOperatorPolicy::default();
	let mut scope = Adapter {
		access,
		store,
		scratch_policy: &scratch_policy,
		now: Utc::now(),
	};
	if let Some(agent) = &definition.agent {
		scope
			.require_agent(agent, definition.task_model.as_ref())
			.await?;
	}
	if definition.conductor {
		scope
			.require_conductor(definition.task_model.as_ref())
			.await?;
	}
	Ok(())
}

/// Whether the standing Duty is the person's own, runs, and can send what the
/// document waits for. Another person's Duty is never told apart from none.
async fn usable_standing(access: &mut Access, duty: Uuid, waits: bool) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let duty = records::load(&mut **access.tx, &tenant, duty, false)
		.await?
		.filter(|duty| duty.requester == subject)
		.ok_or_else(|| {
			Error::Invalid("name a Duty of the person this Thread works for, by its ID".into())
		})?;
	if duty.halt.is_some() {
		return Err(Error::Invalid(format!(
			"the Duty is {}; ask the person to resume it or name another one",
			duty.status()
		)));
	}
	if seats::created(&mut **access.tx, &tenant, duty.id).await? {
		return Err(Error::Invalid(
			"another Thread created this Duty and ends it; name one the person set up".into(),
		));
	}
	if waits
		&& duty.definition.watcher.is_none()
		&& !duty.definition.conductor
		&& duty_events::triggers(&mut **access.tx, &tenant, duty.id)
			.await?
			.is_empty()
	{
		return Err(Error::Invalid(
			"the Duty has no Watcher and no trigger, so no event of it can arrive".into(),
		));
	}
	Ok(())
}

/// The standing Duties a person chose for the Playbooks of a Thread must be
/// their own and running. What a document waits for is checked when it applies.
pub(super) async fn check_choices(access: &mut Access, record: &ThreadPlaybooks) -> Result<()> {
	for (playbook, chosen) in &record.standing_duties {
		if !record.items.iter().any(|item| &item.id == playbook) {
			return Err(Error::Invalid(format!(
				"this Thread does not use the Playbook {playbook:?}"
			)));
		}
		for (key, duty) in chosen {
			if let Err(error) = usable_standing(access, *duty, false).await {
				return Err(Error::Invalid(format!("{key}: {}", words(error)?)));
			}
		}
	}
	Ok(())
}

pub(super) async fn check(
	access: &mut Access,
	store: &crate::store::Store,
	doc: &Topology,
	violations: &mut Vec<Violation>,
) -> Result<()> {
	for (i, written) in doc.duties.iter().enumerate() {
		let (checked, code, field) = match written {
			DocumentDuty::Seat { duty, model, .. } => (
				Box::pin(usable_seat(access, store, duty, model.as_deref())).await,
				"duty_seat_unusable",
				"duty",
			),
			DocumentDuty::Standing {
				duty: Some(duty),
				wait,
				..
			} => (
				usable_standing(access, *duty, wait.is_some()).await,
				"standing_duty_unusable",
				"duty",
			),
			// The document rules already refuse an open one outside a Playbook.
			DocumentDuty::Standing { duty: None, .. } => continue,
		};
		if let Err(error) = checked {
			violations.push(Violation::new(
				Rule::NamedEntities,
				code,
				format!("/duties/{i}/{field}"),
				words(error)?,
			));
		}
	}
	Ok(())
}

/// Brings the Duties of `task`'s Thread to what `doc` holds, and names each one
/// for the Conductor. `previous` is the document `doc` replaces.
pub(super) async fn reconcile(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	previous: &[DocumentDuty],
	doc: &Topology,
	key: &str,
) -> Result<Vec<Value>> {
	let tenant = access.identity.tenant.clone();
	let mut open = seats::open(&mut **access.tx, &tenant, task.thread_id).await?;
	if doc.duties.is_empty() && open.is_empty() {
		return Ok(Vec::new());
	}
	if !doc.duties.is_empty() && !run.is_local(f.config.deployment.as_str()) {
		return Err(Error::Invalid(
			"only a Conductor of this Deployment may give a team Duties: they act as a person of this Tenant"
				.into(),
		));
	}
	// The Card's next request is new work: its Duties are created again.
	open.retain(|seat| seat.root_task_id == run.task_id);
	let find =
		|duties: &[DocumentDuty], name: &str| duties.iter().find(|duty| duty.id() == name).cloned();
	open.retain(
		|seat| match (find(previous, &seat.name), find(&doc.duties, &seat.name)) {
			(Some(before), Some(after)) => before.same_duty(&after),
			_ => false,
		},
	);
	let kept: Vec<Uuid> = open.iter().map(|seat| seat.id).collect();
	let left: Vec<Uuid> = seats::open(&mut **access.tx, &tenant, task.thread_id)
		.await?
		.into_iter()
		.map(|seat| seat.id)
		.filter(|id| !kept.contains(id))
		.collect();
	seats::end(&mut **access.tx, &tenant, task.thread_id, Some(&left)).await?;
	let mut held = Vec::new();
	for written in &doc.duties {
		let send_result = matches!(
			written,
			DocumentDuty::Standing {
				send_result: true,
				..
			}
		);
		let standing = matches!(written, DocumentDuty::Standing { .. });
		let seat = match open.iter().find(|seat| seat.name == written.id()) {
			Some(seat) => {
				let mut seat = seat.clone();
				let before = find(previous, &seat.name);
				let same = before.as_ref().and_then(DocumentDuty::wait) == written.wait()
					&& match seat.wait_id {
						Some(wait) => seats::waits_for(&mut **access.tx, wait, run.id).await?,
						None => written.wait().is_none(),
					};
				let wait = if same {
					seat.wait_id
				} else {
					register_wait(access, run, &seat, written.wait()).await?
				};
				if let Some(replaced) = seat.wait_id.filter(|replaced| Some(*replaced) != wait) {
					seats::release_wait(&mut **access.tx, replaced).await?;
				}
				if wait != seat.wait_id || send_result != seat.send_result {
					seats::rewrite(&mut **access.tx, seat.id, send_result, wait).await?;
				}
				seat.wait_id = wait;
				seat
			}
			None => {
				let duty = match written {
					DocumentDuty::Seat { duty, model, .. } => {
						Box::pin(create(
							access,
							f,
							run,
							duty,
							model.as_deref(),
							&format!("{key}:duty:{}", written.id()),
						))
						.await?
					}
					DocumentDuty::Standing { duty, .. } => duty.ok_or_else(|| {
						Error::Internal("an open standing Duty passed the document rules".into())
					})?,
				};
				let mut seat = DutySeat {
					id: Uuid::now_v7(),
					tenant: tenant.clone(),
					thread_id: task.thread_id,
					task_id: task.id,
					root_task_id: run.task_id,
					name: written.id().to_owned(),
					duty_id: duty,
					standing,
					send_result,
					wait_id: None,
					created_at: Utc::now(),
					ended_at: None,
					settled_at: None,
				};
				seat.wait_id = register_wait(access, run, &seat, written.wait()).await?;
				seats::insert(&mut **access.tx, &seat).await?;
				seat
			}
		};
		held.push(json!({
			"id": seat.name,
			"duty_id": seat.duty_id,
			"wait_id": seat.wait_id,
		}));
	}
	Ok(held)
}

/// Creates the Duty of a seat beside the Card, as the person it works for. The
/// Run's own lease reaches no Thread but its Card's, and a Duty opens one of its
/// own, so the person's authority is borrowed on the same transaction, as
/// `duty_create` acts with it.
async fn create(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	duty: &Template,
	model: Option<&str>,
	key: &str,
) -> Result<Uuid> {
	let selection = selection(access, model).await?;
	let definition = duty.definition(
		duty.agent.as_ref().map(|agent| agent.reference()),
		selection,
	);
	let identity = access.identity.clone();
	let snapshot = access.snapshot.clone();
	let mut person = access.borrow_recipient(&identity, snapshot)?;
	let made: Result<Uuid> = async {
		let access = &mut *person;
		identity
			.recheck_same_credential(&mut access.tx, &access.snapshot)
			.await?;
		let mut scope = Adapter {
			access,
			store: &f.store,
			scratch_policy: &f.config.scratch_policy,
			now: Utc::now(),
		};
		let duty = app::register(
			&mut scope,
			run.thread_id,
			definition,
			app::Origin::Agent {
				run_id: run.id,
				key: key.to_owned(),
			},
		)
		.await?;
		Ok(duty.id)
	}
	.await;
	person.finish_borrow().await?;
	made
}

/// Waits for the Duty's event as `task_plan_observe` does. A wait the document
/// keeps keeps its row, so an event that already came is not awaited again; every
/// newly written one gets a row of its own, even with the words of one the
/// document gave up, and takes only an event that comes from now on.
async fn register_wait(
	access: &mut Access,
	run: &Run,
	seat: &DutySeat,
	wait: Option<&DutyWait>,
) -> Result<Option<Uuid>> {
	let Some(wait) = wait else {
		return Ok(None);
	};
	let id = Uuid::now_v7();
	plan::register_duty_wait(
		access,
		id,
		run,
		(
			seat.duty_id,
			if seat.standing {
				duty_events::ANY_TRIGGER
			} else {
				// A Watcher's events name the Duty itself as their trigger.
				seat.duty_id
			},
		),
		wait,
	)
	.await?;
	Ok(Some(id))
}

/// Lets go of every Duty of `thread`, whose team stops or leaves the plan.
pub(super) async fn end(access: &mut Access, thread: Uuid) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	seats::end(&mut **access.tx, &tenant, thread, None).await
}
