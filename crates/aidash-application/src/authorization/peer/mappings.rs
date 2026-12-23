//! Peer authentication never substitutes for current mapped tenant authority.
use crate::federation::inbound::{Acting, Admitted};
use crate::tenancy::TenancyScope;
use crate::{
	Error, OutsideTx, Result,
	ports::authorization::peer::mappings::{MappingAccess, MappingRepository},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::peer_mapping::{Mapping, PeerMappingInput},
	nodes::{NodeAddress, NodeName},
	policy::identifier,
	tenancy::TenantName,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
// An unusable mapped credential denies authority without challenging the authenticated caller.
pub fn authority_error(error: Error) -> Error {
	match error {
		Error::Unauthorized => Error::ForbiddenBecause(ForbiddenReason::NotGranted),
		other => other,
	}
}
pub async fn write<R: MappingRepository>(
	outside: &mut OutsideTx,
	repository: &R,
	tenant: &str,
	input: PeerMappingInput,
) -> Result<Mapping> {
	input.validate(tenant, repository.deployment())?;
	input.require_existing_revocation()?;
	let tenancy = TenancyScope::tenant(tenant)?;
	let tenant = tenant.to_owned();
	let slot = Arc::new(Mutex::new(None::<Mapping>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_write(
			outside,
			&tenancy,
			input.enabled,
			Box::new(move |scope, _within| {
				Box::pin(async move {
					scope.policy(&tenant).await?;
					let subject = scope
						.credential_subject(&tenant, input.credential_id)
						.await?
						.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
					scope.authorize(&tenant, &input, &subject).await?;
					if input.enabled {
						scope
							.enabled_registration(&tenant, &input.node, &input.source_node)
							.await?;
					}
					// A disabled mapping may keep a revoked or expired credential, never one
					// that could not be exported.
					scope.exportable(&tenant, input.credential_id).await?;
					if input.enabled {
						scope
							.lock_credential(&tenant, input.credential_id, &subject)
							.await
							.map_err(authority_error)?;
					}
					let mapping = if input.expected_revision == 0 {
						scope.insert(&tenant, &input).await?
					} else {
						scope.update(&tenant, &input).await?
					}
					.ok_or_else(|| {
						Error::Conflict("peer mapping revision or tenant changed".into())
					})?;
					scope.history(&mapping).await?;
					*slot_for_work.lock().expect("peer mapping write slot") = Some(mapping);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("peer mapping write slot")
		.take()
		.ok_or_else(|| Error::Internal("peer mapping write lost its value".into()))
}

/// The receiving authority of an admitted request: the mapped credential's
/// subject for a Node of another Tenant, or the Tenant's own subject.
/// Admission already decided that the sender may reach the Node; this holds
/// the credential, policy and mapping leases for the operation itself.
pub async fn access<R: MappingRepository>(
	repository: &R,
	admitted: &Admitted,
	exclusive: bool,
) -> Result<R::Access> {
	match &admitted.acting {
		Acting::SameTenant { subject } => {
			identifier(subject)?;
			let scope = repository
				.begin_subject(&admitted.tenant, subject, exclusive)
				.await
				.map_err(authority_error)?;
			same_tenant(scope, &admitted.sender, subject)
		}
		Acting::Mapped { subject, .. } => {
			mapped(
				repository,
				&admitted.tenant,
				&admitted.receiver.node,
				&admitted.sender,
				subject,
				exclusive,
			)
			.await
		}
		Acting::Node => Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed)),
	}
}

/// The authority of the local subject that `source`'s `subject` is mapped to
/// at `node`.
pub async fn mapped<R: MappingRepository>(
	repository: &R,
	tenant: &TenantName,
	node: &NodeName,
	source: &NodeAddress,
	subject: &str,
	exclusive: bool,
) -> Result<R::Access> {
	identifier(subject)?;
	let mapping = repository
		.resolved(tenant, node, source, subject)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let local_subject = repository
		.credential_subject(&mapping)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let scope = repository
		.begin_access(&mapping, &local_subject, exclusive)
		.await
		.map_err(authority_error)?;
	check_mapping(
		scope,
		repository.deployment(),
		tenant,
		node,
		source,
		subject,
		&mapping,
	)
	.await
}

pub fn same_tenant<A: MappingAccess>(scope: A, source: &NodeAddress, subject: &str) -> Result<A> {
	described(scope, source, "tenant", subject)
}

pub async fn check_mapping<A: MappingAccess>(
	mut scope: A,
	deployment: &aidash_domain::nodes::DeploymentId,
	tenant: &TenantName,
	node: &NodeName,
	source: &NodeAddress,
	subject: &str,
	mapping: &Mapping,
) -> Result<A> {
	if scope.current(tenant, node, source, subject).await?.as_ref() != Some(mapping) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	if !scope.registered(tenant, node, source).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
	}
	let source_scope = if source.deployment == *deployment {
		"deployment"
	} else {
		"remote"
	};
	described(scope, source, source_scope, subject)
}

/// What the receiving policy and audit know about where the request came from.
fn described<A: MappingAccess>(
	mut scope: A,
	source: &NodeAddress,
	source_scope: &str,
	subject: &str,
) -> Result<A> {
	scope.environment()["transport"] = json!("federation");
	scope.environment()["source_node"] = json!(source.to_string());
	scope.environment()["source_scope"] = json!(source_scope);
	*scope.context() = json!({
		"source_node": source.to_string(),
		"source_subject": subject,
	});
	Ok(scope)
}
#[cfg(test)]
mod tests;
