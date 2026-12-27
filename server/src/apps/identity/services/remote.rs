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
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	node: &str,
	id: Uuid,
) -> Result<(Access, Description)> {
	aidash_application::authorization::source::grants::description(
		outside,
		&crate::bootstrap::peer_home_execution_repository(f),
		node,
		id,
	)
	.await
	.map(|(scope, description)| (scope.into_unheld().into_access(), description))
	.map_err(Into::into)
}
/// The Home's lease for one request of a delivery from a Run executing for another Home (ADR
/// 0139): the live grant's own authority, rechecked exactly as a Home command rechecks it, with
/// the command lock so deliveries and commands of one grant do not interleave.
pub(crate) async fn delivery_lease(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	node: &str,
	id: Uuid,
) -> Result<(Access, Description)> {
	let (mut access, description) = description_lease_mode(outside, f, node, id, true).await?;
	access.worker();
	access.read_grant = Some(id);
	Ok((access, description))
}
async fn description_lease_mode(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	node: &str,
	id: Uuid,
	command: bool,
) -> Result<(Access, Description)> {
	aidash_application::authorization::source::grants::description_mode(
		outside,
		&crate::bootstrap::peer_home_execution_repository(f),
		node,
		id,
		command,
	)
	.await
	.map(|(scope, description)| (scope.into_unheld().into_access(), description))
	.map_err(Into::into)
}
async fn terminal_replay_lease(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	node: &str,
	id: Uuid,
	admission_id: Uuid,
) -> Result<(
	Access,
	Option<aidash_domain::federation::execution::node_handoff::NodeHandoff>,
)> {
	aidash_application::authorization::source::grants::terminal_replay_lease(
		outside,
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
async fn corpus_digest(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	description: &Description,
) -> Result<Option<String>> {
	if description.semantic.disabled() {
		return Ok(None);
	}
	// Home reads its own Thread, in the Tenant that issued the grant.
	let scope = aidash_application::tenancy::TenancyScope::tenant(&description.source_tenant)?;
	crate::semantic::services::memory_context::remote_corpus_digest(
		store.pool.in_scope_with(outside, &scope),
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
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		task_id: Uuid,
		input: aidash_domain::federation::execution::TaskModelOptionsInput,
	) -> Result<Vec<aidash_domain::federation::execution::TaskModelOption>> {
		aidash_application::authorization::source::grants::task_models(
			outside,
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn agent_inspection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		task_id: Uuid,
		input: aidash_domain::federation::execution::AgentInspectionInput,
	) -> Result<aidash_domain::federation::execution::AgentMemoryRequirements> {
		aidash_application::authorization::source::grants::agent_inspection(
			outside,
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn prepare(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		task_id: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::prepare(
			outside,
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn prepare_inherited(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		task_id: Uuid,
		input: PrepareInput,
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::prepare_inherited(
			outside,
			&crate::bootstrap::home_execution_repository(&self.runtime, actor),
			task_id,
			input,
		)
		.await
		.map_err(Into::into)
	}
	pub(crate) async fn revoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		(task_id, id): (Uuid, Uuid),
	) -> Result<Prepared> {
		aidash_application::authorization::source::grants::revoke(
			outside,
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
		outside: &mut aidash_application::OutsideTx,
		admitted: Admitted,
		input: VerifyInput,
	) -> Result<Described> {
		let f = self.runtime.clone();
		let (access, description) =
			crate::database::native::Open::lending(outside, async |outside| {
				description_lease(outside, &f, &admitted.sender.to_string(), input.grant_id).await
			})
			.await?
			.split();
		let description = access.finish(Ok(description)).await?;
		// The chain was just re-evaluated, so a grant near its hour is renewed
		// while its Run lives (ADR 0109); never fails the description.
		renewal::after_use(
			outside,
			&f,
			&description.source_tenant,
			&admitted.sender.to_string(),
			description.grant_id,
		)
		.await;
		let corpus_digest = corpus_digest(outside, &f.store, &description).await?;
		Ok(Described {
			description,
			corpus_digest,
		})
	}
	pub(crate) async fn verify(&self, admitted: Admitted, input: VerifyInput) -> Result<bool> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let f = self.runtime.clone();
			let node = admitted.sender.to_string();
			let (access, description) =
				crate::database::native::Open::lending(outside, async |outside| {
					description_lease(outside, &f, &node, input.grant_id).await
				})
				.await?
				.split();
			let verified = access.finish(Ok(true)).await?;
			renewal::after_use(
				outside,
				&f,
				&description.source_tenant,
				&node,
				description.grant_id,
			)
			.await;
			Ok(verified)
		}))
		.await
	}
	pub(crate) async fn snapshot(
		&self,
		admitted: Admitted,
		input: VerifyInput,
	) -> Result<crate::domain::ThreadSnapshot> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let f = self.runtime.clone();
			let (mut access, description) =
				crate::database::native::Open::lending(outside, async |outside| {
					description_lease(outside, &f, &admitted.sender.to_string(), input.grant_id)
						.await
				})
				.await?
				.split();
			let result = aidash_application::authorization::source::snapshot::read(
				&mut crate::bootstrap::source_snapshot_scope(&mut access),
				description.grant_id,
				description.task.thread_id,
			)
			.await
			.map_err(Into::into);
			access.finish(result).await
		}))
		.await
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
