//! Transport observations have no wire deserializer. A returned tool value
//! cannot tell the host whether the request left or authorize a replay.
use super::DispatchDecision;
use crate::{OutsideTx, Result, ports::WorkspaceRepository};
use aidash_domain::{
	RunAuthority,
	consent::CallEffect,
	external_operations::{
		DispatchPermit, OperationState, Receipt, ReceiptCheck, ReceiptOutcome, ReceiptSource,
		VerifiedReceipt,
	},
	ids::{ConsentId, OperationId},
};
use async_trait::async_trait;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportOutcome {
	/// Egress refused the request or connection setup failed before sending.
	BeforeSend,
	Http(u16),
	/// Failure before MCP tools/call, including an unsuccessful handshake.
	McpSetupFailure,
	McpHttpFailure(u16),
	/// Matched the JSON-RPC request id and decoded a complete tools/call result.
	McpResult {
		is_error: bool,
	},
	McpRpcError(i64),
	/// Includes a timeout, a lost stream or an unrecognizable MCP reply.
	LostResponse,
}

impl TransportOutcome {
	fn outcome(self) -> Option<ReceiptOutcome> {
		use ReceiptOutcome::{Failed, NotSent, Succeeded};
		match self {
			Self::BeforeSend
			| Self::McpSetupFailure
			| Self::Http(429)
			| Self::McpHttpFailure(429) => Some(NotSent),
			Self::Http(200..=299) | Self::McpResult { is_error: false } => Some(Succeeded),
			Self::Http(408) | Self::McpHttpFailure(408) => None,
			Self::Http(400..=499)
			| Self::McpHttpFailure(400..=499)
			| Self::McpResult { is_error: true }
			| Self::McpRpcError(-32601 | -32602) => Some(Failed),
			// A server error can follow an effect, even with an idempotency key.
			Self::Http(_) | Self::McpHttpFailure(_) | Self::McpRpcError(_) | Self::LostResponse => {
				None
			}
		}
	}
}

pub struct TransportReport {
	pub observation: TransportOutcome,
	/// A unique service or gateway reference for this try.
	pub reference: String,
	pub output: Value,
	pub retry_after: Option<Duration>,
}

#[async_trait]
pub trait OperationTransport: Send + Sync {
	/// Pass the unique permit to Egress for a live generation and Connection
	/// check. Send exactly its arguments once. A cancelled future leaves the
	/// operation in DispatchedOutcomeUnknown.
	async fn send(&self, outside: &mut OutsideTx, permit: DispatchPermit) -> TransportReport;
}

#[derive(Debug)]
pub enum OperationReply {
	ConsentRequired(ConsentId),
	Observed {
		state: OperationState,
		output: Value,
		retry_after: Option<Duration>,
	},
}

/// Acquire the permit in a committed transaction. Any late result is recorded
/// against this dispatch, even after a lease takeover. A caller must still
/// present current execution authority to commit work based on the reply.
pub async fn send_external(
	outside: &mut OutsideTx,
	repository: &impl WorkspaceRepository,
	transport: &dyn OperationTransport,
	auth: RunAuthority,
	id: OperationId,
	effect: CallEffect,
) -> Result<OperationReply> {
	let decision = repository
		.transact(outside, auth.workspace_id, move |state, now| {
			state.dispatch_external(auth, id, effect, now)
		})
		.await?;
	let permit = match decision {
		DispatchDecision::ConsentRequired(consent) => {
			return Ok(OperationReply::ConsentRequired(consent));
		}
		DispatchDecision::Send(permit) => permit,
	};
	let dispatch = permit.dispatch();
	let report = transport.send(outside, *permit).await;
	let state = if let Some(outcome) = report.observation.outcome() {
		repository
			.transact(outside, auth.workspace_id, move |state, now| {
				let receipt = VerifiedReceipt::new(
					dispatch,
					Receipt {
						source: ReceiptSource::Response,
						reference: report.reference,
						outcome,
						supplied_by: None,
						recorded_at: now,
					},
					ReceiptCheck::SameConnection,
				)?;
				state.settle_external(auth.task_id, id, receipt, now)?;
				let task = state.task(auth.task_id)?;
				Ok(task.operations[task.operation_index(id)?].state)
			})
			.await?
	} else {
		OperationState::DispatchedOutcomeUnknown
	};
	Ok(OperationReply::Observed {
		state,
		output: report.output,
		retry_after: if state == OperationState::DefinitelyNotSent {
			report.retry_after
		} else {
			None
		},
	})
}

/// A reference from a person has no outcome field. The adapter resolves it
/// against the service's record or signature for this exact dispatch.
pub struct ReceiptSubmission {
	pub workspace_id: aidash_domain::WorkspaceId,
	pub task_id: aidash_domain::TaskId,
	pub operation_id: OperationId,
	pub reference: String,
}

#[async_trait]
pub trait OperationReceiptVerifier: Send + Sync {
	/// Return None for an absent or inconclusive record. Check live Connection
	/// access and destination before making a service read. A valid signature
	/// can instead be checked offline.
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		operation: &aidash_domain::ExternalOperation,
		reference: &str,
	) -> Result<Option<(ReceiptOutcome, ReceiptCheck)>>;
}

/// Capture the dispatch before verification. A receipt for an earlier try
/// cannot settle a later one, even if both used the same operation id.
pub async fn attach_receipt(
	outside: &mut OutsideTx,
	repository: &impl WorkspaceRepository,
	verifier: &dyn OperationReceiptVerifier,
	person: aidash_domain::ids::IdentityId,
	submission: ReceiptSubmission,
) -> Result<aidash_domain::external_operations::Answered> {
	use crate::Error;
	use aidash_domain::external_operations::Answer;
	let ReceiptSubmission {
		workspace_id,
		task_id,
		operation_id,
		reference,
	} = submission;
	let reference = reference.trim().to_owned();
	if reference.is_empty() {
		return Err(Error::Invalid("missing receipt reference".into()));
	}
	let operation = repository
		.read_workspace(outside, workspace_id, move |state, _| {
			let by = state.access(person)?;
			let task = state.task(task_id)?;
			by.require_requester_or_administrator(task.task.requester_identity_id)?;
			let op = &task.operations[task.operation_index(operation_id)?];
			if op.state != OperationState::DispatchedOutcomeUnknown {
				return Err(Error::Conflict(
					"the operation has no unknown outcome".into(),
				));
			}
			Ok(op.clone())
		})
		.await?;
	let dispatch = operation
		.last_dispatch()
		.ok_or_else(|| Error::Conflict("missing dispatch".into()))?;
	let (outcome, check) = verifier
		.verify(outside, &operation, &reference)
		.await?
		.ok_or_else(|| Error::Invalid("the service could not verify this receipt".into()))?;
	repository
		.transact(outside, workspace_id, move |state, now| {
			let receipt = VerifiedReceipt::new(
				dispatch,
				Receipt {
					source: ReceiptSource::PersonSupplied,
					reference,
					outcome,
					supplied_by: Some(person),
					recorded_at: now,
				},
				check,
			)?;
			state.answer_operation(person, task_id, operation_id, Answer::Receipt(receipt), now)
		})
		.await
}
