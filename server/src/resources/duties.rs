use super::*;
use crate::models::{Duties, DutyAdvanceConsents, DutyEvents};
use aidash_domain::{
	AdvanceConsent, Duty,
	duties::{Definition, Trigger},
	ids::DutyId,
};
use serde_json::{Value, json};

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	meta: &mut Metadata,
) -> Result<()> {
	let workspace = state.workspace.id.get();
	let all = &mut state.duties;
	for mut row in Duties::rows(tx, workspace).await? {
		let id = row.id.into();
		if let Some(version) = row.webhook_secret_version {
			all.webhook_versions.insert(id, version);
		}
		// A poll's cursor is server-owned. Keep it apart from the reviewed input.
		if let Some(cursor) = row
			.trigger_config
			.as_object_mut()
			.and_then(|config| config.remove("cursor"))
		{
			all.cursors.insert(id, cursor);
		}
		let definition = Definition {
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
			budget_limit_nanocredits: row.budget_limit_nanocredits,
		};
		all.duties.insert(
			id,
			Duty {
				id,
				workspace_id: row.workspace_id.into(),
				requester_identity_id: row.requester_identity_id.map(Into::into),
				definition,
				status: row.status.parse()?,
				stop_reason: row.stop_reason,
				next_due_at: row.next_due_at,
				drafted_by_run_id: row.drafted_by_run_id.map(Into::into),
				enabled_at: row.enabled_at,
				stopped_at: row.stopped_at,
				created_at: row.created_at,
				updated_at: row.updated_at,
			},
		);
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

fn duty_row(state: &WorkspaceState, duty: &Duty) -> Duties {
	let def = &duty.definition;
	let mut config = json!(def.trigger)["trigger_config"].take();
	if let Some(cursor) = state.duties.cursors.get(&duty.id) {
		config["cursor"] = cursor.clone();
	}
	Duties {
		id: duty.id.get(),
		workspace_id: duty.workspace_id.get(),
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
		budget_limit_nanocredits: def.budget_limit_nanocredits,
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
			None => duty_row(state, duty).add(tx).await?,
			Some(prior)
				if prior != duty
					|| old.webhook_versions.get(id) != new.webhook_versions.get(id)
					|| old.cursors.get(id) != new.cursors.get(id) =>
			{
				duty_row(state, duty).put(tx).await?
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

pub(super) fn view(state: &WorkspaceState, id: DutyId) -> Result<Value> {
	let duty = state
		.duties
		.duties
		.get(&id)
		.ok_or_else(|| Error::NotFound("Duty".into()))?;
	let mut value = json!(duty);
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

pub(super) fn handle(
	state: &mut WorkspaceState,
	actor: &Actor,
	by: Principal,
	path: &[&str],
	req: &Request,
	now: Time,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("GET", ["duties"]) => Ok(Value::Array(
			state
				.duties
				.duties
				.keys()
				.map(|id| view(state, *id))
				.collect::<Result<_>>()?,
		)),
		("POST", ["duties"]) => {
			let id = state.draft_duty(by, serde_json::from_value(req.json()?)?, now)?;
			view(state, id)
		}
		("POST", ["duties", id, "stop"]) => {
			let id = id.parse()?;
			state.stop_duty(person(actor)?, id, now)?;
			view(state, id)
		}
		("POST", ["duties", id, "takeover"]) => {
			let id = id.parse()?;
			state.take_over_duty(person(actor)?, id, now)?;
			// A former Requester's signing key cannot activate a new Requester's Duty.
			state.duties.webhook_versions.remove(&id);
			view(state, id)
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
