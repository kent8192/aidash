//! The requests that an External Agent makes of its model through the Egress gateway.
use super::*;
use aidash_application::registry::Subscription;
use aidash_domain::{external_agent::Harness, ids::ConnectionId, provider::usage::UsageOutcome};

/// Who pays for an External Agent's gateway request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantPayer {
	Connection(ConnectionId),
	Subscription(Subscription),
}

/// The credential of this payer may go to `destination`, and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
	pub payer: GrantPayer,
	pub destination: String,
	/// The end of the Run's lease. Ask again after that.
	pub expires_at: DateTime<Utc>,
}

/// Admit one request of the turn's harness. One that costs money names an `attempt`, which is
/// written down before the request leaves. Without one this only looks up whether the turn may
/// still use the gateway.
pub async fn admit_request(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	attempt: Option<AttemptId>,
) -> Result<Grant> {
	let admitted = repo
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				let grant = grant(state, auth, operation, now)?;
				if let Some(attempt) = attempt {
					reserve(state, auth, attempt, now)?;
				}
				Ok(grant)
			},
		)
		.await;
	let Err(error) = &admitted else {
		return admitted;
	};
	if dispatch::is_out_of_calls(error) {
		repo.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| state.leave(auth, Leave::Failed, now),
		)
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
	let expires_at = run.lease_expires_at.unwrap_or(now);
	match state.payer(run)? {
		Payer::Connection {
			connection,
			destination,
		} => Ok(Grant {
			payer: GrantPayer::Connection(connection.id()),
			destination,
			expires_at,
		}),
		Payer::Subscription(subscription) => {
			let destination = match subscription {
				Subscription::ChatgptPlan => "api.openai.com",
				Subscription::ExternalAgent(Harness::ClaudeCode) => "api.anthropic.com",
				Subscription::ExternalAgent(_) => return Err(forbidden()),
			};
			Ok(Grant {
				payer: GrantPayer::Subscription(subscription),
				destination: destination.to_owned(),
				expires_at,
			})
		}
		Payer::Nobody => Err(forbidden()),
	}
}

fn reserve(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	attempt: AttemptId,
	now: DateTime<Utc>,
) -> Result<()> {
	let mut exchange = Exchange::load(state, auth)?;
	let open = exchange
		.open
		.as_mut()
		.filter(|open| open.urgent_cancel.is_none())
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	let route = InferenceRoute {
		model: open.model_name(),
		connection_id: open.agent.connection_id,
	};
	let reservation = NewReservation {
		attempt_id: attempt,
		tenant_id: state.tenant.id,
		authority: auth,
		purpose: open.role.into(),
		request_digest: raw_hex_sha256(format!("{}/{attempt}", open.operation).as_bytes()),
		payment: route.payment(),
	};
	dispatch::begin(state, reservation, route, now)?;
	open.active_gateway_attempts.insert(attempt);
	open.had_gateway_attempts = true;
	exchange.save(state, auth)
}

/// Settle a request, also after its turn or its Run has ended. Repeating it changes nothing.
pub async fn settle_request(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	attempt: AttemptId,
	outcome: UsageOutcome,
) -> Result<()> {
	repo.transact_task(
		outside,
		auth.workspace_id,
		auth.task_id,
		move |state, now| {
			let is_own = state
				.reservations
				.get(&attempt)
				.is_some_and(|row| row.task_id == auth.task_id && row.run_id == auth.run_id);
			if !is_own {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			let completed = matches!(outcome, UsageOutcome::Completed(_));
			dispatch::settle(state, attempt, outcome, now)?;
			let mut exchange = Exchange::load(state, auth)?;
			if let Some(open) = &mut exchange.open
				&& open.generation == auth.generation
				&& open.active_gateway_attempts.remove(&attempt)
			{
				if completed && open.urgent_cancel.is_none() && state.admit(auth, now).is_ok() {
					state.note_inference_completed(auth, now)?;
				}
				exchange.save(state, auth)?;
			}
			Ok(())
		},
	)
	.await
}
