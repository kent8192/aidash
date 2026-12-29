//! A consent decides one proposed call. A signed receipt can settle one
//! dispatch. A person can stop dependent work without asserting its outcome.
use super::*;
use aidash_application::external_operations::{
	Approval, OperationReceiptVerifier, ReceiptSubmission, attach_receipt,
};
use aidash_domain::{
	Consent, ExactCall, ExternalOperation,
	consent::ConsentStatus,
	external_operations::{Answer, OperationState, ReceiptCheck, ReceiptOutcome},
	ids::{ConnectionId, OperationId},
};
use async_trait::async_trait;
use jsonwebtoken::{
	Algorithm, DecodingKey, Validation, decode,
	jwk::{AlgorithmParameters, EllipticCurve, Jwk},
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
	#[serde(alias = "grant")]
	Approve,
	Deny,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
	Consent { decision: Decision, call: ExactCall },
	Operation(Resolution),
}

#[derive(Deserialize)]
#[serde(tag = "resolution", rename_all = "snake_case", deny_unknown_fields)]
enum Resolution {
	PickCall {
		operation_id: OperationId,
		call: ExactCall,
	},
	AttachReceipt {
		operation_id: OperationId,
		reference: String,
	},
	Stop {
		operation_id: OperationId,
	},
}

const RECEIPT_AUDIENCE: &str = "aidash-operation-receipt/v1";

/// AIDASH_OPERATION_RECEIPT_KEYS is a JSON object mapping Connection UUIDs
/// to service public JWKs. The service signs an ES256 JWT with the fields
/// below, aud=aidash-operation-receipt/v1 and an expiration time. Neither
/// the request nor the receipt can introduce a key or choose an algorithm.
#[derive(Clone, Default)]
pub(crate) struct ReceiptKeys(Arc<BTreeMap<ConnectionId, DecodingKey>>);

#[derive(Deserialize)]
struct SignedReceipt {
	workspace_id: WorkspaceId,
	task_id: TaskId,
	operation_id: OperationId,
	dispatched_at: DateTime<Utc>,
	call: ExactCall,
	outcome: ReceiptOutcome,
}

impl ReceiptKeys {
	pub(crate) fn from_env() -> crate::Result<Self> {
		match std::env::var("AIDASH_OPERATION_RECEIPT_KEYS") {
			Ok(keys) => Self::parse(&keys),
			Err(std::env::VarError::NotPresent) => Ok(Self::default()),
			Err(_) => Err(crate::Error::Invalid(
				"Invalid operation receipt key configuration".into(),
			)),
		}
	}

	pub(super) fn parse(keys: &str) -> crate::Result<Self> {
		let mut accepted = BTreeMap::new();
		let invalid = || crate::Error::Invalid("Expected an ES256 service public key".into());
		for (id, key) in serde_json::from_str::<BTreeMap<ConnectionId, Jwk>>(keys)? {
			if !matches!(&key.algorithm, AlgorithmParameters::EllipticCurve(ec) if ec.curve==EllipticCurve::P256)
			{
				return Err(invalid());
			}
			accepted.insert(id, DecodingKey::from_jwk(&key).map_err(|_| invalid())?);
		}
		Ok(Self(Arc::new(accepted)))
	}
}

#[async_trait]
impl OperationReceiptVerifier for ReceiptKeys {
	async fn verify(
		&self,
		_outside: &mut OutsideTx,
		op: &ExternalOperation,
		reference: &str,
	) -> Result<Option<(ReceiptOutcome, ReceiptCheck)>> {
		let Some(key) = self.0.get(&op.key.connection_id) else {
			return Ok(None);
		};
		let mut validation = Validation::new(Algorithm::ES256);
		validation.leeway = 0;
		validation.validate_nbf = true;
		validation.set_required_spec_claims(&["aud", "exp"]);
		validation.set_audience(&[RECEIPT_AUDIENCE]);
		let Ok(token) = decode::<SignedReceipt>(reference, key, &validation) else {
			return Ok(None);
		};
		let receipt = token.claims;
		Ok((receipt.workspace_id == op.key.workspace_id
			&& receipt.task_id == op.key.task_id
			&& receipt.operation_id == op.id
			&& Some(receipt.dispatched_at) == op.dispatched_at
			&& receipt.call == op.call())
		.then_some((receipt.outcome, ReceiptCheck::Signature)))
	}
}

type Names = BTreeMap<ConnectionId, String>;

fn consent_view(names: &Names, consent: &Consent, arguments: &Value) -> Value {
	let reason = match consent.status {
		ConsentStatus::Pending => "This exact call requires consent before dispatch.",
		ConsentStatus::Invalidated => "This consent no longer covers the proposed call.",
		ConsentStatus::Approved => "Consent was granted for this exact call.",
		ConsentStatus::Denied => "Consent was denied for this exact call.",
	};
	json!({
		"id":consent.id,"task_id":consent.task_id,"run_id":consent.requested_by_run_id,
		"operation_id":consent.operation_id,"call":consent.call,"arguments":arguments,
		"connection_name":names.get(&consent.call.connection_id).unwrap_or(&consent.call.destination),
		"created_at":consent.created_at,"kind":"consent","status":consent.status,
		"reason":reason,"decided_at":consent.decided_at,"decided_by":consent.decided_by,
	})
}

fn operation_view(names: &Names, op: &ExternalOperation) -> Result<Value> {
	let conflicting = if let Some(other) = &op.conflicting {
		let call = ExactCall::new(
			op.key.connection_id,
			&other.destination,
			&op.key.operation_name,
			&op.key.target_key,
			&other.arguments,
		)?;
		json!({"call":call,"arguments":other.arguments})
	} else {
		Value::Null
	};
	Ok(json!({
		"id":op.id,"task_id":op.key.task_id,"run_id":op.dispatcher_run_id,
		"operation_id":op.id,"call":op.call(),"arguments":op.arguments_json,
		"connection_name":names.get(&op.key.connection_id).unwrap_or(&op.destination),
		"created_at":op.created_at,"kind":"operation","state":op.state,"conflicting":conflicting,
		"receipts":op.receipts,"dependent_work_stopped_at":op.dependent_work_stopped_at,
		"dispatched_at":op.dispatched_at,
	}))
}

fn view(names: &Names, pending: Approval) -> Result<Value> {
	match pending {
		Approval::Consent { consent, arguments } => Ok(consent_view(names, &consent, &arguments)),
		Approval::PickPayload(op) | Approval::Reconcile(op) => operation_view(names, &op),
	}
}

fn missing() -> Error {
	Error::NotFound("Approval".into())
}

fn list(state: &WorkspaceState, person: IdentityId, names: &Names) -> Result<Vec<Value>> {
	let access = state.access(person)?;
	let mut rows = state
		.approvals(person)?
		.into_iter()
		.map(|pending| view(names, pending))
		.collect::<Result<Vec<_>>>()?;
	for task in state.tasks.values() {
		if access
			.require_requester_or_owner(task.task.requester_identity_id)
			.is_err()
		{
			continue;
		}
		for consent in &task.consents {
			if consent.status == ConsentStatus::Pending {
				continue;
			}
			// A changed payload does not belong to the earlier question.
			// Preserve the original call and digest without mislabeling the
			// new arguments as the ones that person read.
			let arguments = task
				.operations
				.iter()
				.find(|op| op.id == consent.operation_id && op.call() == consent.call)
				.map(|op| &op.arguments_json)
				.unwrap_or(&Value::Null);
			rows.push(consent_view(names, consent, arguments));
		}
		for op in &task.operations {
			if op.is_stopped()
				|| matches!(
					op.state,
					OperationState::Succeeded
						| OperationState::DefinitelyNotSent
						| OperationState::FailedAfterSend
				) {
				rows.push(operation_view(names, op)?);
			}
		}
	}
	Ok(rows)
}

fn locate(
	state: &WorkspaceState,
	person: IdentityId,
	response: &Response,
	id: Uuid,
) -> Result<TaskId> {
	let access = state.access(person)?;
	let changed = || Error::Conflict("This approval is no longer pending".into());
	let unmatched = || Error::Unprocessable("The response does not match this approval".into());
	for task in state.tasks.values() {
		if access
			.require_requester_or_owner(task.task.requester_identity_id)
			.is_err()
		{
			continue;
		}
		if let Some(consent) = task.consents.iter().find(|c| c.id.get() == id) {
			let Response::Consent { call, .. } = response else {
				return Err(unmatched());
			};
			if call != &consent.call {
				return Err(Error::Conflict("The call has changed".into()));
			}
			if consent.status != ConsentStatus::Pending || !task.task.status.is_open() {
				return Err(changed());
			}
			return Ok(task.task.id);
		}
		let Some(op) = task.operations.iter().find(|op| op.id.get() == id) else {
			continue;
		};
		let Response::Operation(resolution) = response else {
			return Err(unmatched());
		};
		let (target, allowed) = match resolution {
			Resolution::PickCall { operation_id, .. } => (
				*operation_id,
				op.state == OperationState::PayloadConflict && task.task.status.is_open(),
			),
			// A receipt can settle the dispatch after dependent work has
			// stopped. It must never restart that work.
			Resolution::AttachReceipt { operation_id, .. } => (
				*operation_id,
				op.state == OperationState::DispatchedOutcomeUnknown,
			),
			Resolution::Stop { operation_id } => (
				*operation_id,
				op.state == OperationState::DispatchedOutcomeUnknown && !op.is_stopped(),
			),
		};
		if target != op.id {
			return Err(unmatched());
		}
		if !allowed {
			return Err(changed());
		}
		return Ok(task.task.id);
	}
	Err(missing())
}

fn operation(
	state: &WorkspaceState,
	person: IdentityId,
	task: TaskId,
	id: OperationId,
) -> Result<&ExternalOperation> {
	let row = state.task(task)?;
	state
		.access(person)?
		.require_requester_or_owner(row.task.requester_identity_id)?;
	row.operations
		.iter()
		.find(|o| o.id == id)
		.ok_or_else(missing)
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> crate::Result<Reply> {
	use crate::{
		database::scope::DatabaseScope,
		models::{WorkspaceConnections, WorkspaceMembers},
	};
	let names: Names = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			if !WorkspaceMembers::rows(tx, ws.get())
				.await?
				.iter()
				.any(|m| m.identity_id == person.get())
			{
				return Err(missing().into());
			}
			Ok(WorkspaceConnections::rows(tx, ws.get())
				.await?
				.into_iter()
				.map(|c| (c.id.into(), c.name))
				.collect())
		})
		.await?;
	let id = match (req.method.as_str(), path) {
		("GET", ["approvals"]) => {
			let rows = store
				.transact(outside, ws, |state, _| list(state, person, &names))
				.await?;
			return Reply::json(rows);
		}
		("POST", ["approvals", id] | ["approvals", id, "respond"]) => {
			Uuid::parse_str(id).map_err(|_| missing())?
		}
		_ => return Err(missing().into()),
	};
	let response: Response =
		serde_json::from_slice(&req.body).map_err(|e| semantic(Error::Json(e)))?;
	// Verification is external to both short transactions. attach_receipt
	// captures the exact dispatch and rechecks authority on adoption.
	if let Response::Operation(Resolution::AttachReceipt {
		operation_id,
		ref reference,
	}) = response
	{
		let task = store
			.transact(outside, ws, |state, _| locate(state, person, &response, id))
			.await?;
		attach_receipt(
			outside,
			store,
			&store.receipt_keys,
			person,
			ReceiptSubmission {
				workspace_id: ws,
				task_id: task,
				operation_id,
				reference: reference.clone(),
			},
		)
		.await
		.map_err(semantic)?;
		let value = store
			.transact(outside, ws, |state, _| {
				operation_view(&names, operation(state, person, task, operation_id)?)
			})
			.await?;
		return Reply::json(value);
	}

	let value = store
		.transact(outside, ws, move |state, now| {
			let task = locate(state, person, &response, id)?;
			let operation_id = match response {
				Response::Consent { decision, call } => {
					let consent_id = id.into();
					state.decide_consent(
						person,
						task,
						consent_id,
						&call,
						matches!(decision, Decision::Approve),
						now,
					)?;
					let consent = state
						.task(task)?
						.consents
						.iter()
						.find(|c| c.id == consent_id)
						.ok_or_else(missing)?;
					let op = operation(state, person, task, consent.operation_id)?;
					return Ok(consent_view(&names, consent, &op.arguments_json));
				}
				Response::Operation(Resolution::PickCall { operation_id, call }) => {
					state.pick_payload(person, task, operation_id, &call, now)?;
					operation_id
				}
				Response::Operation(Resolution::Stop { operation_id }) => {
					state.answer_operation(
						person,
						task,
						operation_id,
						Answer::StopDependentWork,
						now,
					)?;
					operation_id
				}
				Response::Operation(Resolution::AttachReceipt { .. }) => return Err(missing()),
			};
			operation_view(&names, operation(state, person, task, operation_id)?)
		})
		.await
		.map_err(semantic)?;
	Reply::json(value)
}
