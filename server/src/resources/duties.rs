use super::*;
use crate::models::{Duties, DutyAdvanceConsents, DutyEvents};
use aidash_domain::{
	AdvanceConsent, Duty,
	duties::{Definition, Trigger},
	ids::{DutyId, TaskId},
};
use serde_json::{Value, json};

fn duty(mut row: Duties) -> Result<Duty> {
	let roster = serde_json::from_value(take(&mut row, "roster").unwrap_or_default())?;
	Ok(Duty {
		id: row.id.into(),
		workspace_id: row.workspace_id.into(),
		requester_identity_id: row.requester_identity_id.map(Into::into),
		definition: Definition {
			roster,
			title: row.title,
			goal: row.goal.try_into()?,
			input: serde_json::from_value(row.input)?,
			trigger: serde_json::from_value(
				json!({"trigger_kind":row.trigger_kind,"trigger_config":row.trigger_config}),
			)?,
			connection_id: row.connection_id.map(Into::into),
			poll_script_tool_id: row.poll_script_tool_id,
			filter_script_tool_id: row.filter_script_tool_id,
			coalesce_by_key: row.coalesce_by_key,
			initial_participants: row
				.initial_participants
				.try_into()
				.map_err(|_| Error::Internal("Invalid Duty participant count".into()))?,
		},
		status: row.status.parse()?,
		stop_reason: row.stop_reason,
		next_due_at: row.next_due_at,
		drafted_by_run_id: row.drafted_by_run_id.map(Into::into),
		enabled_at: row.enabled_at,
		stopped_at: row.stopped_at,
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

// A poll's cursor is server-owned. Keep it apart from the reviewed input.
fn take_cursor(row: &mut Duties) -> Option<Value> {
	take(row, "cursor")
}

/// How many Runs of one Task may work at once, if the Requester set it. It is no part of the
/// trigger either, and the reviewed definition has no place for it.
fn take_concurrency(row: &mut Duties) -> Result<Option<u16>> {
	Ok(take(row, CONCURRENCY)
		.map(serde_json::from_value)
		.transpose()?)
}

const CONCURRENCY: &str = "max_concurrency";

fn take(row: &mut Duties, key: &str) -> Option<Value> {
	row.trigger_config
		.as_object_mut()
		.and_then(|config| config.remove(key))
}

/// What a person wrote down or agreed to: the definition, and the limit of its Tasks.
pub(super) struct Reviewed {
	pub definition: Definition,
	pub max_concurrency: u16,
}

impl Reviewed {
	pub fn read(mut body: Value) -> Result<Self> {
		let limit: Option<u16> = body
			.as_object_mut()
			.and_then(|fields| fields.remove(CONCURRENCY))
			.map(serde_json::from_value)
			.transpose()?;
		let definition: Definition = serde_json::from_value(body)?;
		let mut limits = definition.limits();
		if let Some(limit) = limit {
			limits.max_concurrency = limit;
			limits.validate()?;
		}
		Ok(Self {
			definition,
			max_concurrency: limits.max_concurrency,
		})
	}
}

/// How many Runs of one Task of `duty` may work at once.
pub(super) fn concurrency(duty: &Duty, meta: &Metadata) -> u16 {
	meta.duty_concurrency
		.get(&duty.id)
		.copied()
		.unwrap_or_else(|| duty.definition.limits().max_concurrency)
}

/// The limits of the Tasks that Duties have started since `before`.
pub(crate) fn started_limits(
	before: &WorkspaceState,
	state: &WorkspaceState,
	meta: &Metadata,
) -> BTreeMap<TaskId, u16> {
	state
		.tasks
		.iter()
		.filter(|(id, _)| !before.tasks.contains_key(id))
		.filter_map(|(id, task)| {
			let event = task.task.duty_event_id?;
			let event = state.duties.events.iter().find(|e| e.id == event)?;
			Some((*id, *meta.duty_concurrency.get(&event.duty_id)?))
		})
		.collect()
}

/// Stop the Duties of somebody who leaves the Tenant, in the transaction that takes their
/// membership. The rows name it.
pub(crate) async fn remove_requester(
	tx: &mut Tx,
	workspace: WorkspaceId,
	person: IdentityId,
	now: Time,
) -> Result<()> {
	for mut row in Duties::rows(tx, workspace.get()).await? {
		let mut stopped = {
			let mut reviewed = row.clone();
			take_cursor(&mut reviewed);
			take_concurrency(&mut reviewed)?;
			duty(reviewed)?
		};
		if stopped.requester_removed(workspace, person, now) {
			row.requester_identity_id = stopped.requester_identity_id.map(Into::into);
			row.status = stopped.status.to_string();
			row.stop_reason = stopped.stop_reason;
			row.next_due_at = stopped.next_due_at;
			row.stopped_at = stopped.stopped_at;
			row.updated_at = stopped.updated_at;
			row.put(tx).await?;
		}
	}
	Ok(())
}

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	meta: &mut Metadata,
) -> Result<()> {
	let workspace = state.workspace.id.get();
	let all = &mut state.duties;
	for mut row in Duties::rows(tx, workspace).await? {
		let id = row.id.into();
		if let Some(version) = row.webhook_secret_version.take() {
			all.webhook_versions.insert(id, version);
		}
		if let Some(cursor) = take_cursor(&mut row) {
			all.cursors.insert(id, cursor);
		}
		if let Some(limit) = take_concurrency(&mut row)? {
			meta.duty_concurrency.insert(id, limit);
		}
		all.duties.insert(id, duty(row)?);
	}
	for row in DutyAdvanceConsents::rows(tx, workspace).await? {
		let grant: AdvanceConsent = serde_json::from_value(json!(row))?;
		meta.consent_created.insert(grant.id, row.created_at);
		all.advance_consents.push(grant);
	}
	for row in DutyEvents::rows(tx, workspace).await? {
		all.events.push(serde_json::from_value(json!(row))?);
	}
	all.events.sort_by_key(|e| (e.received_at, e.id));
	Ok(())
}

fn duty_row(state: &WorkspaceState, meta: &Metadata, duty: &Duty) -> Duties {
	let def = &duty.definition;
	let mut config = json!(def.trigger)["trigger_config"].take();
	config["roster"] = json!(def.roster);
	if let Some(cursor) = state.duties.cursors.get(&duty.id) {
		config["cursor"] = cursor.clone();
	}
	if let Some(limit) = meta.duty_concurrency.get(&duty.id) {
		config[CONCURRENCY] = json!(limit);
	}
	Duties {
		id: duty.id.get(),
		workspace_id: duty.workspace_id.get(),
		tenant_id: state.workspace.tenant_id.get(),
		requester_identity_id: duty.requester_identity_id.map(Into::into),
		title: def.title.clone(),
		goal: def.goal.as_str().to_owned(),
		input: json!(def.input),
		trigger_kind: def.trigger.kind().to_string(),
		trigger_config: config,
		webhook_secret_version: state.duties.webhook_versions.get(&duty.id).cloned(),
		connection_id: def.connection_id.map(Into::into),
		poll_script_tool_id: def.poll_script_tool_id,
		filter_script_tool_id: def.filter_script_tool_id,
		coalesce_by_key: def.coalesce_by_key,
		initial_participants: def.initial_participants.into(),
		status: duty.status.to_string(),
		stop_reason: duty.stop_reason.clone(),
		next_due_at: duty.next_due_at,
		drafted_by_run_id: duty.drafted_by_run_id.map(Into::into),
		enabled_at: duty.enabled_at,
		stopped_at: duty.stopped_at,
		created_at: duty.created_at,
		updated_at: duty.updated_at,
	}
}

pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	meta: &Metadata,
	now: Time,
) -> Result<()> {
	let old = &before.duties;
	let new = &state.duties;
	for (id, duty) in &new.duties {
		match old.duties.get(id) {
			None => duty_row(state, meta, duty).add(tx).await?,
			Some(prior)
				if prior != duty
					|| old.webhook_versions.get(id) != new.webhook_versions.get(id)
					|| old.cursors.get(id) != new.cursors.get(id) =>
			{
				duty_row(state, meta, duty).put(tx).await?
			}
			_ => {}
		}
	}
	for grant in &new.advance_consents {
		let prior = old.advance_consents.iter().find(|g| g.id == grant.id);
		if prior == Some(grant) {
			continue;
		}
		let mut fields = json!(grant);
		fields["tenant_id"] = json!(state.workspace.tenant_id);
		fields["created_at"] = json!(meta.consent_created.get(&grant.id).copied().unwrap_or(now));
		fields["expires_at"] = json!(crate::database::postgres_timestamp(grant.expires_at));
		let row: DutyAdvanceConsents = serde_json::from_value(fields)?;
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	let prior: BTreeMap<_, _> = old.events.iter().map(|e| (e.id, e)).collect();
	// A coalesced event can reference a newer event from the same transaction.
	for event in new.events.iter().rev() {
		let previous = prior.get(&event.id).copied();
		if previous == Some(event) {
			continue;
		}
		let row: DutyEvents = serde_json::from_value(json!(event))?;
		if previous.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	Ok(())
}

pub(super) fn view(state: &WorkspaceState, meta: &Metadata, id: DutyId) -> Result<Value> {
	let duty = state
		.duties
		.duties
		.get(&id)
		.ok_or_else(|| Error::NotFound("Duty".into()))?;
	let mut value = json!(duty);
	value["definition"][CONCURRENCY] = json!(concurrency(duty, meta));
	let webhook_url = matches!(duty.definition.trigger, Trigger::Webhook {}).then(|| {
		let origin = std::env::var("AIDASH_OIDC_PUBLIC_ORIGIN").unwrap_or_default();
		format!(
			"{}/api/workspaces/{}/duties/{id}/webhook",
			origin.trim_end_matches('/'),
			duty.workspace_id
		)
	});
	value["webhook_url"] = json!(webhook_url);
	value["advance_consents"] = json!(
		state
			.duties
			.advance_consents
			.iter()
			.filter(|g| g.duty_id == id)
			.collect::<Vec<_>>()
	);
	let recent = state
		.duties
		.events
		.iter()
		.rev()
		.filter(|e| e.duty_id == id)
		.take(50);
	value["recent_events"] = Value::Array(
		recent
			.map(|event| {
				let task = state.tasks.values().find(|task| {
					task.task.duty_event_id == Some(event.id)
						|| event
							.delivered_run_id
							.is_some_and(|run| task.runs.contains_key(&run))
				});
				json!({
					"id":event.id,
					"external_event_key":event.external_event_key,
					"outcome":event.outcome,
					"reason":event.reason,
					"task_id":task.map(|t|t.task.id),
					"received_at":event.received_at
				})
			})
			.collect(),
	);
	Ok(value)
}

/// Duties read and write more than a `WorkspaceState` has, so they have a transaction of their own.
pub(super) async fn respond(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	let by = actor
		.run
		.map_or(Principal::Person(actor.person), Principal::Run);
	if req.method == "GET" {
		return store
			.look(outside, ws, async |tx, now| {
				let (state, meta) = crate::store::load_to_read(tx, ws).await?;
				admit(&state, actor, path, req, now)?;
				show(&state, &meta.resources, path)
			})
			.await;
	}
	store
		.workspace_tx(outside, ws, async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let (mut state, mut meta) = Box::pin(crate::store::load(tx, ws)).await?;
			let before = state.clone();
			admit(&state, actor, path, req, now)?;
			let value = handle(&mut state, &mut meta.resources, actor, by, path, req, now)?;
			Box::pin(crate::store::save(tx, &before, &state, meta, now)).await?;
			Ok(value)
		})
		.await
}

fn show(state: &WorkspaceState, meta: &Metadata, path: &[&str]) -> Result<Value> {
	let ["duties"] = path else {
		return Err(Error::NotFound("Duty endpoint".into()));
	};
	let duties = state.duties.duties.keys();
	Ok(Value::Array(
		duties
			.map(|id| view(state, meta, *id))
			.collect::<Result<_>>()?,
	))
}

fn handle(
	state: &mut WorkspaceState,
	meta: &mut Metadata,
	actor: &Actor,
	by: Principal,
	path: &[&str],
	req: &Request,
	now: Time,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("POST", ["duties"]) => {
			let new = Reviewed::read(req.json()?)?;
			let id = state.draft_duty(by, new.definition, now)?;
			meta.duty_concurrency.insert(id, new.max_concurrency);
			view(state, meta, id)
		}
		("POST", ["duties", id, "stop"]) => {
			let id = id.parse()?;
			state.stop_duty(person(actor)?, id, now)?;
			view(state, meta, id)
		}
		("POST", ["duties", id, "takeover"]) => {
			let id = id.parse()?;
			state.take_over_duty(person(actor)?, id, now)?;
			// A former Requester's signing key cannot activate a new Requester's Duty.
			state.duties.webhook_versions.remove(&id);
			view(state, meta, id)
		}
		("POST", ["duties", id, "advance-consents"]) => {
			let duty_id = id.parse()?;
			if !state.duties.duties.contains_key(&duty_id) {
				return Err(Error::NotFound("Duty".into()));
			}
			let mut grant: aidash_domain::consent::AdvanceGrant =
				serde_json::from_value(req.json()?)?;
			grant.expires_at = crate::database::postgres_timestamp(grant.expires_at);
			let id = state
				.grant_advance_consent(person(actor)?, duty_id, grant, now)
				.map_err(reference)?;
			Ok(json!(
				state
					.duties
					.advance_consents
					.iter()
					.find(|grant| grant.id == id)
			))
		}
		_ => Err(Error::NotFound("Duty endpoint".into())),
	}
}
