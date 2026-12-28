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
pub async fn with_access<'o, R: MappingRepository, T: Send + 'o>(
	outside: &'o mut OutsideTx,
	repository: &'o R,
	admitted: &'o Admitted,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn MappingAccess,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	match &admitted.acting {
		Acting::SameTenant { subject } => {
			identifier(subject)?;
			let source = admitted.sender.clone();
			let subject_owned = subject.clone();
			let slot = Arc::new(Mutex::new(None::<T>));
			let slot_for_work = Arc::clone(&slot);
			repository
				.with_subject(
					outside,
					admitted.tenant.clone(),
					subject.clone(),
					exclusive,
					Box::new(move |scope, within| {
						Box::pin(async move {
							same_tenant(scope, &source, &subject_owned)?;
							let value = work(scope, within).await?;
							*slot_for_work.lock().expect("peer mapping access slot") = Some(value);
							Ok(())
						})
					}),
				)
				.await
				.map_err(authority_error)?;
			slot.lock()
				.expect("peer mapping access slot")
				.take()
				.ok_or_else(|| Error::Internal("peer mapping access lost its value".into()))
		}
		Acting::Mapped { subject, .. } => {
			with_mapped(
				outside,
				repository,
				&admitted.tenant,
				&admitted.receiver.node,
				&admitted.sender,
				subject,
				exclusive,
				work,
			)
			.await
		}
		Acting::Node => Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed)),
	}
}

/// The authority of the local subject that `source`'s `subject` is mapped to
/// at `node`.
#[allow(clippy::too_many_arguments)]
pub async fn with_mapped<'o, R: MappingRepository, T: Send + 'o>(
	outside: &'o mut OutsideTx,
	repository: &'o R,
	tenant: &'o TenantName,
	node: &'o NodeName,
	source: &'o NodeAddress,
	subject: &'o str,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn MappingAccess,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	identifier(subject)?;
	let mapping = repository
		.resolved(outside, tenant, node, source, subject)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let local_subject = repository
		.credential_subject(outside, &mapping)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let deployment = repository.deployment().clone();
	let tenant = tenant.clone();
	let node = node.clone();
	let source = source.clone();
	let subject = subject.to_owned();
	let expected = mapping.clone();
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_access(
			outside,
			mapping,
			local_subject,
			exclusive,
			Box::new(move |scope, within| {
				Box::pin(async move {
					check_mapping(
						scope,
						&deployment,
						&tenant,
						&node,
						&source,
						&subject,
						&expected,
					)
					.await?;
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("peer mapping access slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await
		.map_err(authority_error)?;
	slot.lock()
		.expect("peer mapping access slot")
		.take()
		.ok_or_else(|| Error::Internal("peer mapping access lost its value".into()))
}

pub fn same_tenant(
	scope: &mut (impl MappingAccess + ?Sized),
	source: &NodeAddress,
	subject: &str,
) -> Result<()> {
	described(scope, source, "tenant", subject)
}

pub async fn check_mapping(
	scope: &mut (impl MappingAccess + ?Sized),
	deployment: &aidash_domain::nodes::DeploymentId,
	tenant: &TenantName,
	node: &NodeName,
	source: &NodeAddress,
	subject: &str,
	mapping: &Mapping,
) -> Result<()> {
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
fn described(
	scope: &mut (impl MappingAccess + ?Sized),
	source: &NodeAddress,
	source_scope: &str,
	subject: &str,
) -> Result<()> {
	scope.environment()["transport"] = json!("federation");
	scope.environment()["source_node"] = json!(source.to_string());
	scope.environment()["source_scope"] = json!(source_scope);
	*scope.context() = json!({
		"source_node": source.to_string(),
		"source_subject": subject,
	});
	Ok(())
}
#[cfg(test)]
mod tests;
