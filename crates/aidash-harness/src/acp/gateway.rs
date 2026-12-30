//! The requests that an External Agent makes of its model with the key of a Connection.
use super::*;
use aidash_application::registry::UNPRICED;
use aidash_domain::{ids::ConnectionId, provider::usage::UsageOutcome};

/// The key of this Connection may go to `destination`, and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
	pub connection_id: ConnectionId,
	pub destination: String,
	/// The end of the Run's lease. Ask again after that.
	pub expires_at: DateTime<Utc>,
}

/// Admit one request of the turn's harness. One that costs money names an `attempt`, which is
/// reserved against the Budgets of the Task, the Workspace and the Tenant. Without one this only
/// looks up whether the turn may still use the Connection.
pub async fn admit_request(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	attempt: Option<AttemptId>,
) -> Result<Grant> {
	let admitted = repo
		.transact(outside, auth.workspace_id, move |state, now| {
			let grant = grant(state, auth, operation, now)?;
			if let Some(attempt) = attempt {
				reserve(state, auth, attempt, now)?;
				crate::coordination::progressed(state, auth, now)?;
			}
			Ok(grant)
		})
		.await;
	let Err(error) = &admitted else {
		return admitted;
	};
	// The Run waits for as much as was refused, or money too little for a request would wake it.
	let is_out_of_calls = dispatch::is_out_of_calls(error);
	if is_out_of_calls || matches!(error, Error::BudgetExhausted { .. }) {
		repo.transact(outside, auth.workspace_id, move |state, now| {
			if is_out_of_calls {
				state.leave(auth, Leave::Failed, now)
			} else {
				state.wait_budget(auth, UNPRICED, now)
			}
		})
		.await?;
	}
	admitted
}

fn grant(
	state: &WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	now: DateTime<Utc>,
) -> Result<Grant> {
	let Turn { agent, .. } = turn(state, auth, operation, now)?;
	let run = state.admit(auth, now)?;
	let forbidden = || Error::ForbiddenBecause(ForbiddenReason::NotGranted);
	// The Agent can have been changed since the turn began.
	if state.engine(run)? != agent.engine() {
		return Err(forbidden());
	}
	admit(state, run, &agent, auth, now)?;
	match state.payer(run)? {
		Payer::Connection {
			connection,
			destination,
		} => Ok(Grant {
			connection_id: connection.id(),
			destination,
			expires_at: run.lease_expires_at.unwrap_or(now),
		}),
		Payer::Subscription(_) | Payer::Nobody => Err(forbidden()),
	}
}

fn reserve(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	attempt: AttemptId,
	now: DateTime<Utc>,
) -> Result<()> {
	let exchange = Exchange::load(state, auth)?;
	let open = exchange
		.open
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	let reservation = NewReservation {
		attempt_id: attempt,
		tenant_id: state.tenant.id,
		authority: auth,
		purpose: open.role.into(),
		request_digest: raw_hex_sha256(format!("{}/{attempt}", open.operation).as_bytes()),
		// What a request costs is known only once the model has answered.
		estimate_nanocredits: UNPRICED,
	};
	let route = InferenceRoute {
		model: open.model_name(),
		connection_id: open.agent.connection_id,
	};
	dispatch::begin(state, reservation, route, now)
}

/// Settle a request, also after its turn or its Run has ended. Repeating it changes nothing.
pub async fn settle_request(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	attempt: AttemptId,
	outcome: UsageOutcome,
) -> Result<()> {
	repo.transact(outside, auth.workspace_id, move |state, now| {
		let is_own = state
			.reservations
			.get(&attempt)
			.is_some_and(|row| row.task_id == auth.task_id && row.run_id == auth.run_id);
		if !is_own {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		dispatch::settle(state, attempt, outcome, now)
	})
	.await
}
