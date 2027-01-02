use super::*;
use aidash_application::coordination::{InferenceRoute, InferenceUsage};
use aidash_domain::{
	Consent, ExactCall, ExternalOperation, TenantId,
	budgets::{BudgetMonth, Purpose, Reservation},
	external_operations::{ClaimHold, CoveredBy, OperationKey, Payload},
	ids::AttemptId,
};
use serde_json::{from_str, from_value, to_string, to_value};

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	only: Option<TaskId>,
) -> Result<()> {
	let ws = state.workspace.id.get();
	for row in task_rows!(InferenceAttempts, field_task_id, tx, ws, only) {
		let id = AttemptId::from(row.id);
		let purpose: Purpose = row.purpose.parse()?;
		let run = state.task(row.task_id.into())?.run(row.run_id.into())?;
		// A Run keeps its kind, and makes calls for nothing else.
		if purpose != Purpose::from(run.role_kind) {
			return Err(inconsistent());
		}
		state.reservations.insert(
			id,
			Reservation {
				attempt_id: id,
				tenant_id: row.tenant_id.into(),
				workspace_id: row.workspace_id.into(),
				task_id: row.task_id.into(),
				run_id: row.run_id.into(),
				execution_generation: row.execution_generation.try_into()?,
				purpose,
				month: BudgetMonth::of(row.created_at),
				request_digest: row.request_digest,
				payment: row.payment.parse()?,
				actual_nanocredits: row.settled_nanocredits,
				state: row.outcome.parse()?,
				created_at: row.created_at,
				settled_at: row.settled_at,
			},
		);
		state.inference_usage.insert(
			id,
			InferenceUsage {
				route: InferenceRoute {
					model: row.model,
					connection_id: row.connection_id.map(Into::into),
				},
				input_tokens: row.input_tokens.map(number).transpose()?,
				output_tokens: row.output_tokens.map(number).transpose()?,
				cache_read_tokens: row.cache_read_tokens.map(number).transpose()?,
			},
		);
	}
	let mut operations = task_rows!(ExternalOperations, field_task_id, tx, ws, only);
	operations.sort_unstable_by_key(|r| (r.created_at, r.id));
	for row in operations {
		let task = state.task_mut(row.task_id.into())?;
		let consent = row
			.consent_id
			.map(|v| CoveredBy::Consent(v.into()))
			.or_else(|| {
				row.advance_consent_id
					.map(|v| CoveredBy::AdvanceConsent(v.into()))
			});
		let claim = match (row.claim_id, row.claim_generation) {
			(Some(id), Some(generation)) => Some(ClaimHold {
				claim_id: id.into(),
				claim_generation: generation.try_into()?,
			}),
			(None, None) => None,
			_ => return Err(inconsistent()),
		};
		let conflicting = match (row.conflicting_destination, row.conflicting_arguments_json) {
			(Some(destination), Some(args)) => Some(Payload {
				destination,
				arguments: from_str(&args)?,
			}),
			(None, None) => None,
			_ => return Err(inconsistent()),
		};
		task.operations.push(ExternalOperation {
			id: row.id.into(),
			key: OperationKey {
				workspace_id: row.workspace_id.into(),
				task_id: row.task_id.into(),
				initiating_event_key: row.initiating_event_key,
				connection_id: row.connection_id.into(),
				operation_name: row.operation_name,
				target_key: row.target_key,
			},
			destination: row.destination,
			arguments_json: from_str(&row.arguments_json)?,
			arguments_sha256: row.arguments_sha256,
			conflicting,
			consent,
			dispatcher_run_id: row.dispatcher_run_id.into(),
			dispatcher_execution_generation: row.dispatcher_execution_generation.try_into()?,
			claim,
			attempt_id: row.attempt_id.map(Into::into),
			state: row.state.parse()?,
			receipts: from_value(row.receipts_json)?,
			reports: from_value(row.reports_json)?,
			dispatched_at: row.dispatched_at,
			settled_at: row.settled_at,
			dependent_work_stopped_at: row.dependent_work_stopped_at,
			created_at: row.created_at,
			updated_at: row.updated_at,
		});
	}
	let mut consents = task_rows!(ToolConsents, field_task_id, tx, ws, only);
	consents.sort_unstable_by_key(|r| (r.created_at, r.id));
	for row in consents {
		state.task_mut(row.task_id.into())?.consents.push(Consent {
			id: row.id.into(),
			workspace_id: row.workspace_id.into(),
			task_id: row.task_id.into(),
			operation_id: row.operation_id.into(),
			requested_by_run_id: row.run_id.into(),
			call: ExactCall {
				connection_id: row.connection_id.into(),
				destination: row.destination,
				operation: row.operation,
				target: row.target,
				arguments_sha256: row.arguments_sha256,
			},
			status: row.status.parse()?,
			decided_by: row.decided_by.map(Into::into),
			decided_at: row.decided_at,
			mcp_client: super::decode_provenance(
				row.mcp_client_id,
				row.mcp_client_name,
				row.mcp_answer_source,
			)?,
			created_at: row.created_at,
		});
	}
	Ok(())
}

fn operation_row(tenant: TenantId, op: &ExternalOperation) -> Result<ExternalOperations> {
	let (consent_id, advance_consent_id) = match op.consent {
		Some(CoveredBy::Consent(id)) => (Some(id.get()), None),
		Some(CoveredBy::AdvanceConsent(id)) => (None, Some(id.get())),
		None => (None, None),
	};
	Ok(ExternalOperations {
		id: op.id.get(),
		workspace_id: op.key.workspace_id.get(),
		tenant_id: tenant.get(),
		task_id: op.key.task_id.get(),
		initiating_event_key: op.key.initiating_event_key.clone(),
		connection_id: op.key.connection_id.get(),
		operation_name: op.key.operation_name.clone(),
		target_key: op.key.target_key.clone(),
		destination: op.destination.clone(),
		arguments_json: to_string(&op.arguments_json)?,
		arguments_sha256: op.arguments_sha256.clone(),
		conflicting_destination: op.conflicting.as_ref().map(|p| p.destination.clone()),
		conflicting_arguments_json: op
			.conflicting
			.as_ref()
			.map(|p| to_string(&p.arguments))
			.transpose()?,
		consent_id,
		advance_consent_id,
		dispatcher_run_id: op.dispatcher_run_id.get(),
		dispatcher_execution_generation: op.dispatcher_execution_generation.get(),
		claim_id: op.claim.map(|c| c.claim_id.get()),
		claim_generation: op.claim.map(|c| c.claim_generation.get()),
		attempt_id: op.attempt_id.map(Into::into),
		state: op.state.to_string(),
		receipts_json: to_value(&op.receipts)?,
		reports_json: to_value(&op.reports)?,
		dispatched_at: op.dispatched_at,
		settled_at: op.settled_at,
		dependent_work_stopped_at: op.dependent_work_stopped_at,
		created_at: op.created_at,
		updated_at: op.updated_at,
	})
}

fn consent_row(tenant: TenantId, consent: &Consent, now: Time) -> ToolConsents {
	ToolConsents {
		id: consent.id.get(),
		workspace_id: consent.workspace_id.get(),
		tenant_id: tenant.get(),
		task_id: consent.task_id.get(),
		operation_id: consent.operation_id.get(),
		run_id: consent.requested_by_run_id.get(),
		connection_id: consent.call.connection_id.get(),
		destination: consent.call.destination.clone(),
		operation: consent.call.operation.clone(),
		target: consent.call.target.clone(),
		arguments_sha256: consent.call.arguments_sha256.clone(),
		status: consent.status.to_string(),
		decided_by: consent.decided_by.map(Into::into),
		decided_at: consent.decided_at,
		mcp_client_id: consent.mcp_client.as_ref().map(|c| c.client_id.clone()),
		mcp_client_name: consent.mcp_client.as_ref().map(|c| c.client_name.clone()),
		mcp_answer_source: consent
			.mcp_client
			.as_ref()
			.and_then(|c| c.answer_source)
			.map(|s| s.to_string()),
		created_at: consent.created_at,
		updated_at: now,
	}
}

async fn save_operations(
	tx: &mut Tx,
	tenant: TenantId,
	old: Option<&TaskState>,
	s: &TaskState,
	now: Time,
) -> Result<()> {
	// The operation exists before any question about it. Link a decision
	// back to the exact operation only after the Consent has been saved.
	let mut links = Vec::new();
	for (i, op) in s.operations.iter().enumerate() {
		let prior = old.and_then(|p| p.operations.get(i));
		if prior == Some(op) {
			continue;
		}
		let row = operation_row(tenant, op)?;
		if prior.is_some() {
			links.push(row);
		} else if row.consent_id.is_some() {
			let mut initial = row.clone();
			initial.consent_id = None;
			initial.state = "reserved".into();
			initial.add(tx).await?;
			links.push(row);
		} else {
			row.add(tx).await?;
		}
	}
	for (i, consent) in s.consents.iter().enumerate() {
		let prior = old.and_then(|p| p.consents.get(i));
		if prior == Some(consent) {
			continue;
		}
		let row = consent_row(tenant, consent, now);
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	for row in links {
		row.put(tx).await?;
	}
	Ok(())
}

pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	now: Time,
) -> Result<()> {
	for (id, reservation) in &state.reservations {
		let usage = state.inference_usage.get(id).ok_or_else(inconsistent)?;
		let prior = before.reservations.get(id);
		if prior == Some(reservation)
			&& before.inference_usage.get(id).is_some_and(|p| {
				p.route == usage.route
					&& p.input_tokens == usage.input_tokens
					&& p.output_tokens == usage.output_tokens
					&& p.cache_read_tokens == usage.cache_read_tokens
			}) {
			continue;
		}
		let row = InferenceAttempts {
			id: id.get(),
			workspace_id: reservation.workspace_id.get(),
			tenant_id: reservation.tenant_id.get(),
			task_id: reservation.task_id.get(),
			run_id: reservation.run_id.get(),
			execution_generation: reservation.execution_generation.get(),
			purpose: reservation.purpose.to_string(),
			payment: reservation.payment.to_string(),
			model: usage.route.model.clone(),
			connection_id: usage.route.connection_id.map(Into::into),
			request_digest: reservation.request_digest.clone(),
			settled_nanocredits: reservation.actual_nanocredits,
			input_tokens: usage.input_tokens.map(number).transpose()?,
			output_tokens: usage.output_tokens.map(number).transpose()?,
			cache_read_tokens: usage.cache_read_tokens.map(number).transpose()?,
			outcome: reservation.state.to_string(),
			created_at: reservation.created_at,
			settled_at: reservation.settled_at,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	for (id, s) in &state.tasks {
		save_operations(tx, state.workspace.tenant_id, before.tasks.get(id), s, now).await?;
	}
	Ok(())
}
