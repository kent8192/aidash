use crate::apps::federation::transactions::{
	Decision, LocalStatus, Manifest, Share, Status, authority, participant,
};
use crate::authorization::identity::Actor;
use crate::{Error, Result, federation::Federation};
use aidash_application::federation::inbound::Admitted;
use aidash_application::transactions::management as application;
use aidash_domain::identity::execution::ExecutionPrincipal;
use reinhardt::injectable;

use uuid::Uuid;

use crate::apps::federation::transactions::serializers::protocol::TransactionDetails;

/// Transaction RPCs run outside the ordinary visibility barrier. A raw lock
/// refusal here can be a late authority read (ADR 0256). Keep it retryable
/// without the pending header that would reject a scoped reservation. An
/// explicit `TransactionPending` from the participant keeps its meaning.
pub(crate) fn peer_error(error: Error) -> Error {
	if error.has_database_code("55P03") {
		Error::Unavailable("transaction protocol database lock busy".into())
	} else {
		error
	}
}

#[derive(Clone)]
pub struct Transactions {
	runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> Transactions {
	Transactions { runtime }
}

impl Transactions {
	pub(crate) fn for_peers(runtime: Federation) -> Self {
		Self { runtime }
	}
	pub async fn submit(&self, actor: Actor, manifest: Manifest) -> Result<Status> {
		application::submit(
			&crate::bootstrap::transaction_management_repository(&self.runtime),
			&principal(&actor)?,
			&manifest,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}

	pub async fn list(&self, actor: Actor) -> Result<Vec<Status>> {
		let repository: std::sync::Arc<
			dyn aidash_application::ports::transactions::management::ManagementRepository,
		> = std::sync::Arc::new(crate::bootstrap::transaction_management_repository(
			&self.runtime,
		));
		let identity = principal(&actor)?;
		let pool_size = self.runtime.store.control_pool.usage().max as usize;
		crate::database::provider_io::try_isolated_root(move |child| {
			Box::pin(
				async move { application::list(child, repository, &identity, pool_size).await },
			)
		})
		.await
		.map_err(|_| Error::Unavailable("transaction listing draining".into()))?
		.map(|rows| rows.into_iter().map(Into::into).collect())
		.map_err(Into::into)
	}
	pub async fn details(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<TransactionDetails> {
		application::details(
			outside,
			&crate::bootstrap::transaction_management_repository(&self.runtime),
			&principal(&actor)?,
			id,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	pub async fn abort(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
	) -> Result<Status> {
		application::abort(
			outside,
			&crate::bootstrap::transaction_management_repository(&self.runtime),
			&principal(&actor)?,
			id,
		)
		.await
		.map(Into::into)
		.map_err(Into::into)
	}
	pub async fn participants(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<LocalStatus>> {
		application::participants(
			outside,
			&crate::bootstrap::transaction_management_repository(&self.runtime),
		)
		.await
		.map(|rows| rows.into_iter().map(Into::into).collect())
		.map_err(Into::into)
	}
	pub(crate) async fn preflight(
		&self,
		admitted: Admitted,
		input: authority::Preflight,
	) -> Result<serde_json::Value> {
		authority::preflight(&self.runtime, &admitted, &input)
			.await
			.map_err(peer_error)?;
		Ok(serde_json::json!({"authorized":true}))
	}
	pub(crate) async fn read_access(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		input: authority::Preflight,
	) -> Result<serde_json::Value> {
		authority::read_access(outside, &self.runtime, &admitted, &input)
			.await
			.map_err(peer_error)?;
		Ok(serde_json::json!({"authorized":true}))
	}
	pub(crate) async fn authority_ticket(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		id: Uuid,
	) -> Result<authority::Preflight> {
		authority::ticket(outside, &self.runtime, &admitted, id)
			.await
			.map_err(peer_error)
	}
	pub async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		manifest: Share,
	) -> Result<LocalStatus> {
		let f = self.runtime.clone();
		require_atomic(outside, &f, &admitted)
			.await
			.map_err(peer_error)?;
		participant::reserve(
			outside,
			&f,
			Some(&admitted),
			&admitted.sender.to_string(),
			&manifest,
		)
		.await
		.map_err(peer_error)
	}
	pub async fn prepare(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		manifest: Share,
	) -> Result<LocalStatus> {
		let f = self.runtime.clone();
		participant::prepare(
			outside,
			&f,
			Some(&admitted),
			&admitted.sender.to_string(),
			&manifest,
		)
		.await
		.map_err(peer_error)
	}
	pub async fn finish(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		manifest: Share,
	) -> Result<LocalStatus> {
		let f = self.runtime.clone();
		participant::finish(
			outside,
			&f,
			Some(&admitted),
			&admitted.sender.to_string(),
			&manifest,
		)
		.await
		.map_err(peer_error)
	}
	pub async fn decision(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		id: Uuid,
	) -> Result<Decision> {
		let sender = admitted.sender.to_string();
		let caller = Some(sender.as_str());
		application::decision(
			outside,
			&crate::bootstrap::transaction_management_repository(&self.runtime),
			caller,
			id,
		)
		.await
		.map(Into::into)
		.map_err(|error| peer_error(error.into()))
	}
}

/// Transactions are Tenant content: a Deployment Administrator has no
/// principal here (#484).
fn principal(actor: &Actor) -> Result<ExecutionPrincipal> {
	match actor {
		Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		)),
		Actor::Subject(identity) => Ok(ExecutionPrincipal {
			credential_id: identity.credential_id,
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
		}),
	}
}

/// Taking part in a new atomic transaction is a Tenant's decision about the
/// sending Node (ADR 0064): its registration allows it, or the sender is
/// another Node of the same Tenant. Only a reservation asks: a participant that
/// admitted the transaction prepares, commits and aborts it even after the
/// registration changed, so recovery completes.
async fn require_atomic(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: &Admitted,
) -> Result<()> {
	use crate::apps::identity::repositories::node_registrations as registrations;
	let tenancy = aidash_application::tenancy::TenancyScope::Tenant(admitted.tenant.clone());
	let allowed = f
		.store
		.pool
		.atomic_with(outside, &tenancy, async |tx| {
			let registered = registrations::get(
				tx,
				admitted.tenant.as_str(),
				admitted.receiver.node.as_str(),
				&admitted.sender,
			)
			.await?;
			if let Some(registration) = registered {
				return Ok(registration.enabled && registration.atomic_transactions);
			}
			Ok(admitted.sender.deployment == f.config.deployment
				&& registrations::name_tenant(tx, admitted.sender.node.as_str())
					.await?
					.as_deref() == Some(admitted.tenant.as_str()))
		})
		.await?;
	if allowed {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}
