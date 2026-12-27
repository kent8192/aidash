//! Durable source authority for remote admission. A prepared grant is pinned to
//! a task revision and exact receiver definitions; possession never bypasses
//! current policy, credential, task, peer or receiver checks.
#[path = "remote/execution.rs"]
pub(crate) mod execution;

use super::{access::Access, identity::Actor, peer::execution::Inspection};
#[cfg(test)]
use crate::registry::Search;
use crate::{Result, domain::Task, federation::Federation, registry::EntityRef, store::Store};
use aidash_domain::federation::execution::Described;
use reinhardt::injectable;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use uuid::Uuid;

use crate::apps::identity::services::remote_renewal as renewal;

// A receiver may describe only the requested Agent's exact direct dependencies.
// Never use peer-provided node IDs or arbitrary resource lists as authority.

pub(crate) async fn live(access: &mut Access, id: Uuid) -> Result<bool> {
	crate::apps::identity::repositories::remote_grants::persistence::live(access, id).await
}

// Only the destination peer may obtain the source-authorized task. Both this
// description and boolean verification share the exact live authority checks.

pub(crate) async fn description_lease(
	f: &Federation,
	node: &str,
	id: Uuid,
) -> Result<(Access, Description)> {
	aidash_application::authorization::source::grants::description(
		&crate::bootstrap::peer_home_execution_repository(f),
		node,
		id,
	)
	.await
	.map(|(scope, description)| (scope.into_access(), description))
	.map_err(Into::into)
}
/// The Home's lease for one request of a delivery from a Run executing for another Home (ADR
/// 0139): the live grant's own authority, rechecked exactly as a Home command rechecks it, with
/// the command lock so deliveries and commands of one grant do not interleave.
pub(crate) async fn delivery_lease(
	f: &Federation,
	node: &str,
	id: Uuid,
) -> Result<(Access, Description)> {
	let (mut access, description) = description_lease_mode(f, node, id, true).await?;
	access.worker();
	access.read_grant = Some(id);
	Ok((access, description))
}
async fn description_lease_mode(
	f: &Federation,
	node: &str,
	id: Uuid,
	command: bool,
) -> Result<(Access, Description)> {
	aidash_application::authorization::source::grants::description_mode(
		&crate::bootstrap::peer_home_execution_repository(f),
		node,
		id,
		command,
	)
	.await
	.map(|(scope, description)| (scope.into_access(), description))
	.map_err(Into::into)
}
async fn terminal_replay_lease(
	f: &Federation,
	node: &str,
	id: Uuid,
	admission_id: Uuid,
) -> Result<(
	Access,
	Option<aidash_domain::federation::execution::node_handoff::NodeHandoff>,
)> {
	aidash_application::authorization::source::grants::terminal_replay_lease(
		&crate::bootstrap::peer_home_execution_repository(f),
		node,
		id,
		admission_id,
	)
	.await
	.map(|(scope, handoff)| (scope.into_access(), handoff))
	.map_err(Into::into)
}

/// The corpus a remote Run's semantic read draws from, as the Home records it
/// for each remote retrieval. Read after the live-grant checks above, and only
/// when the grant carries Home semantic access.
///
/// The digest covers every live entry of the Thread, as it does for a local
/// Run, so it also moves when an entry the executor may not retrieve changes.
/// The receiver learns only that the Thread corpus changed, never content.
async fn corpus_digest(store: &Store, description: &Description) -> Result<Option<String>> {
	if description.semantic.disabled() {
		return Ok(None);
	}
	// Home reads its own Thread, in the Tenant that issued the grant.
	let scope = aidash_application::tenancy::TenancyScope::tenant(&description.source_tenant)?;
	crate::semantic::services::memory_context::remote_corpus_digest(
		store.pool.in_scope(&scope),
		description,
	)
	.await
	.map(Some)
}

#[cfg(test)]
#[path = "../tests/services_remote_tests.rs"]
mod tests;

pub(crate) use crate::apps::identity::serializers::remote::{Description, VerifyInput};
pub use crate::apps::identity::serializers::remote::{PrepareInput, Prepared};

use aidash_application::federation::inbound::Admitted;

#[derive(Clone)]
pub struct RemoteGrants {
	pub(crate) runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide_remote_grants(#[inject] runtime: Federation) -> RemoteGrants {
	RemoteGrants { runtime }
}

impl RemoteGrants {
	pub async fn task_models(
		&self,
		actor: Actor,
		task_id: Uuid,
		input: aidash_domain::federation::execution::TaskModelOptionsInput,
	) -> Result<Vec<aidash_domain::federation::execution::TaskModelOption>> {
		aidash_application::authorization::source::grants::task_models(
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn agent_inspection(
		&self,
		actor: Actor,
		task_id: Uuid,
		input: aidash_domain::federation::execution::AgentInspectionInput,
	) -> Result<aidash_domain::federation::execution::AgentMemoryRequirements> {
		aidash_application::authorization::source::grants::agent_inspection(
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn prepare(
		&self,
		actor: Actor,
		task_id: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::prepare(
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn prepare_inherited(
		&self,
		actor: Actor,
		task_id: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::prepare_inherited(
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn revoke(
		&self,
		actor: Actor,
		(task_id, id): (Uuid, Uuid),
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::revoke(
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			id,
		)
		.await
		.map_err(Into::into)
	}
	/// The pinned Description, plus the Thread's current corpus digest.
	pub(crate) async fn describe(
		&self,
		admitted: Admitted,
		input: VerifyInput,
	) -> Result<Described> {
		let f = self.runtime.clone();
		let (access, description) =
			description_lease(&f, &admitted.sender.to_string(), input.grant_id).await?;
		let description = access.finish(Ok(description)).await?;
		// The chain was just re-evaluated, so a grant near its hour is renewed
		// while its Run lives (ADR 0109); never fails the description.
		renewal::after_use(
			&f,
			&description.source_tenant,
			&admitted.sender.to_string(),
			description.grant_id,
		)
		.await;
		let corpus_digest = corpus_digest(&f.store, &description).await?;
		Ok(Described {
			description,
			corpus_digest,
		})
	}
	pub(crate) async fn verify(&self, admitted: Admitted, input: VerifyInput) -> Result<bool> {
		let f = self.runtime.clone();
		let node = admitted.sender.to_string();
		let (access, description) = description_lease(&f, &node, input.grant_id).await?;
		let verified = access.finish(Ok(true)).await?;
		renewal::after_use(&f, &description.source_tenant, &node, description.grant_id).await;
		Ok(verified)
	}
	pub(crate) async fn snapshot(
		&self,
		admitted: Admitted,
		input: VerifyInput,
	) -> Result<crate::domain::ThreadSnapshot> {
		let f = self.runtime.clone();
		let (mut access, description) =
			description_lease(&f, &admitted.sender.to_string(), input.grant_id).await?;
		let result = aidash_application::authorization::source::snapshot::read(
			&mut crate::bootstrap::source_snapshot_scope(&mut access),
			description.grant_id,
			description.task.thread_id,
		)
		.await
		.map_err(Into::into);
		access.finish(result).await
	}
}

#[path = "remote/deployment_administrator.rs"]
pub(crate) mod deployment_administrator;

#[path = "remote/reads.rs"]
pub(crate) mod reads;

#[path = "remote/semantic.rs"]
pub(crate) mod semantic;

#[cfg(test)]
fn validate(
	inspection: &Inspection,
	node: &str,
	agent: &EntityRef,
	requirements: &Search,
) -> Result<()> {
	aidash_application::federation::admission::validate_inspection(
		&crate::bootstrap::registry_validation(),
		inspection,
		node,
		agent,
		requirements,
	)
	.map_err(Into::into)
}
