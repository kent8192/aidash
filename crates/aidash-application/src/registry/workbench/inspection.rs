//! Agent-version inspection is distinct from execution and global Trust claims.
use crate::{Error, Result, ports::registry::workbench::DraftAuthority};
use aidash_domain::{
	identity::Principal,
	policy::{Evaluation, Resource},
	registry::EntityRef,
};
use serde_json::json;
pub async fn require(scope: &mut dyn DraftAuthority, reference: &EntityRef) -> Result<()> {
	// Agent versions are Tenant content: a Deployment Administrator has none (#484).
	let Principal::Subject { tenant, subject } = scope.principal() else {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	};
	scope.lock_identity().await?;
	let decision = scope
		.evaluate(
			&tenant,
			&Evaluation {
				subject,
				action: "agent_version.inspect".into(),
				resource: Resource {
					tenant: tenant.clone(),
					kind: "agent_version".into(),
					id: super::ref_key(reference),
					attributes: json!({"agent_id":reference.id,"version":reference.version}),
				},
				environment: json!({}),
			},
		)
		.await?;
	if decision.allowed {
		Ok(())
	} else {
		Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
}

#[cfg(test)]
mod tests;

pub mod usage;
