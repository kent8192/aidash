//! Recheck the original operation and destination in the Egress certificate's Cell.
use super::*;
use aidash_application::egress::ScopeAuthority;
use aidash_integrations::egress::attachment::AuthorizedCall;
use sha2::{Digest, Sha256};

pub(crate) async fn authorize(
	store: &Store,
	policy: &crate::config::ScratchOperatorPolicy,
	token: &str,
	method: &str,
	path: &str,
	query: Option<&str>,
) -> Result<AuthorizedCall> {
	let (kind, tail) = path.split_once('/').ok_or(Error::Forbidden)?;
	let (id, tail) = tail.split_once('/').ok_or(Error::Forbidden)?;
	let id = Uuid::parse_str(id).map_err(|_| Error::Forbidden)?;
	if kind == "agents" {
		let target = aidash_integrations::egress::external_agent_target(tail, query)
			.map_err(|_| Error::Forbidden)?;
		let admitted = admit_external_agent_gateway(store, id, token, method, tail).await?;
		return Ok(AuthorizedCall {
			target,
			destination: admitted.destination,
			attach: admitted.attach,
			value: admitted.credential.ok_or(Error::Forbidden)?,
		});
	}
	if kind != "services" {
		return Err(Error::Forbidden);
	}
	let (service, path) = tail.split_once('/').ok_or(Error::Forbidden)?;
	let scope = super::super::scope_egress::ScratchAuthority::new(store.clone(), policy.clone())
		.authenticate(token)
		.await?;
	let run = scope.run_id.ok_or(Error::Forbidden)?;
	let mut tx = store
		.pool
		.begin(&TenancyScope::tenant(&scope.id.tenant)?)
		.await?;
	let mut record = RequestRecord::objects()
		.filter(RequestRecord::field_id().eq(id))
		.filter(RequestRecord::field_tenant().eq(scope.id.tenant.clone()))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let digest = format!("{:x}", Sha256::digest(query.unwrap_or_default().as_bytes()));
	if record.run_id != run
		|| record.service != service
		|| record.method != method
		|| record.path != path
		|| record.query_digest != digest
		|| record.status != 0
		|| revoked(&mut tx, &scope.id.tenant, run).await?
		|| !space_services(&mut tx, &scope.id).await?.contains(service)
	{
		return Err(Error::Forbidden);
	}
	let Usability::Usable(entry) = usable_version(
		&mut tx,
		&scope.id.tenant,
		&scope.id.node,
		service,
		Some(record.service_version.as_deref().ok_or(Error::Forbidden)?),
	)
	.await?
	else {
		return Err(Error::Forbidden);
	};
	let definition = aidash_domain::egress::definition(&entry)?;
	check_service_limits(store, &definition)?;
	if !definition.methods.iter().any(|allowed| allowed == method) {
		return Err(Error::Forbidden);
	}
	let target = aidash_integrations::egress::service_target(&definition, path, query)
		.map_err(|_| Error::Forbidden)?;
	let destination = store.keyless.destination(&definition.base_url)?;
	if destination == aidash_domain::keyless::Destination::Forbidden {
		return Err(Error::Forbidden);
	}
	let secrets = ServiceSecrets::new(store.clone());
	let value = if let Some(resource) = &definition.oauth_connection {
		let (value, _) = secrets
			.connection_material(&mut tx, &scope.id, run, resource, &definition)
			.await
			.map_err(|error| match error {
				Error::Forbidden | Error::NotFound(_) => {
					Error::Invalid(aidash_domain::oauth_connections::CONNECTION_REQUIRED.into())
				}
				other => other,
			})?;
		value
	} else {
		let (value, _, secret) = secrets
			.material(
				&scope.id,
				&format!("{service}@{}", entry.version),
				&definition,
			)
			.await?;
		record.secret_host = secret_host(secret.as_ref(), &definition);
		record.secret_id = secret.as_ref().map(|s| s.id);
		record.secret_version = secret.map(|s| s.version);
		RequestRecord::objects()
			.save_with_executor(&mut *tx, &record)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		value
	}
	.ok_or(Error::Forbidden)?;
	let attach = match definition.authentication {
		aidash_domain::egress::Authentication::Bearer => Attach::Bearer,
		aidash_domain::egress::Authentication::Header { name } => Attach::Header { name },
	};
	tx.commit().await?;
	Ok(AuthorizedCall {
		target,
		destination,
		attach,
		value,
	})
}
