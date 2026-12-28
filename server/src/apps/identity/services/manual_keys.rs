//! Manual receiving trust uses the existing record's management authority,
//! which is Tenant administration (#484, ADR 0102).
//! Current authority also covers exact retained recovery registrations after
//! finite Node catalog expiry; neither missing Nodes nor history imply access.
use super::tenant_administration::TenantAdministrations;
use crate::apps::identity::{
	models::{AdministrationActor, AdministrationEvent},
	oidc::BrowserOrigin,
	repositories::{manual_keys, node_recovery, node_registrations, nodes, receiving_keys},
	serializers::manual_keys::{KeyChange, ReceivingKeyStatus},
};
use crate::authorization::identity::Actor;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::ports::federation::inbound::ReceivingKeyOwner;
use aidash_domain::{
	identity::tenant_administration as rules,
	nodes::{DeploymentId, NodeAddress, NodeName},
	tenancy::TenantName,
};
use reinhardt::db::backends::{Row, TransactionExecutor};
use serde_json::json;

pub struct ManualKeys {
	runtime: Federation,
}
#[reinhardt::injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> ManualKeys {
	ManualKeys { runtime }
}

impl ManualKeys {
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn registration(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		source: String,
		change: Option<KeyChange>,
	) -> Result<ReceivingKeyStatus> {
		let node = NodeName::parse(&node)?;
		let source = NodeAddress::parse(&source)?;
		let owner = ReceivingKeyOwner::Registration {
			tenant: TenantName::new(&tenant)?,
			node: node.clone(),
			source_node: source.clone(),
		};
		let f = &self.runtime;
		match actor {
			// Registration records are Tenant administration (#484, ADR 0102).
			Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ActorNotAllowed)),
			actor => TenantAdministrations { runtime: f.clone() }.run(outside,actor, origin, &tenant, async |outside,administrator| {
				f.store.control_pool.atomic_with(outside,&administrator.scope()?, async |tx| {
					// The Node's name and the record rank before the
					// administrator's own rows (ADR 0256).
					let snapshot = administrator.lock_policy(tx, false).await?;
					nodes::lock_tenant(tx, &tenant).await?;
					node_recovery::hold_name(tx, &tenant, node.as_str()).await?;
					let locked = if change.is_some() {
						Some(receiving_keys::record(tx, &owner, true).await?)
					} else { None };
					let snapshot = administrator.hold(tx, snapshot).await?;
					let writing = change.is_some();
					let resource = if writing { source.to_string() } else { node.to_string() };
					let attributes = if writing {
						json!({"node":node.as_str(),"source_node":source.to_string(),"source_deployment":source.deployment.as_str()})
					} else { json!({"node":node.as_str()}) };
					let audit = administrator.authorize(&snapshot,
						if writing { rules::NODE_REGISTRATION_UPDATE } else { rules::NODE_REGISTRATION_READ },
						&resource, attributes)?;
					registration_owner(tx, &f.config.deployment, &tenant, &node, &source).await?;
					let status = apply(tx, &owner, locked, change.as_ref(), &AdministrationActor::TenantAdministrator(administrator.clone())).await?;
					administrator.append(tx, vec![audit]).await?;
					Ok(status)
				}).await
			}).await,
		}
	}
}

/// Only this manual control may use an exact retained dependency when the
/// catalog has expired. The caller retains current policy and capacity locks.
async fn registration_owner(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	tenant: &str,
	node: &NodeName,
	source: &NodeAddress,
) -> Result<()> {
	match nodes::get(tx, tenant, node.as_str()).await {
		Ok(_) => Ok(()),
		Err(missing @ Error::NotFound(_)) => {
			if node_registrations::name_tenant(tx, node.as_str())
				.await?
				.as_deref() != Some(tenant)
			{
				return Err(missing);
			}
			let required =
				node_recovery::registration_sources_in(tx, deployment, tenant, node.as_str())
					.await?;
			if required.contains(&source.to_string()) {
				Ok(())
			} else {
				Err(missing)
			}
		}
		Err(error) => Err(error),
	}
}

async fn apply(
	tx: &mut dyn TransactionExecutor,
	owner: &ReceivingKeyOwner,
	locked: Option<Option<Row>>,
	change: Option<&KeyChange>,
	by: &AdministrationActor,
) -> Result<ReceivingKeyStatus> {
	let record = match locked {
		Some(record) => record,
		None => receiving_keys::record(tx, owner, false).await?,
	};
	let status = manual_keys::control(tx, owner, record, change).await?;
	if let Some(change) = change {
		let ReceivingKeyOwner::Registration {
			tenant,
			node,
			source_node,
		} = owner;
		let subject = source_node.to_string();
		let event = AdministrationEvent {
			action: change.action_name(),
			identity: None,
			registration: None,
			mapping: None,
			tenant: Some(tenant.as_str()),
			subject: Some(&subject),
			invitation: None,
		};
		by.record_node(tx, event, node.as_str()).await?;
	}
	Ok(status)
}
