//! Recheck the original operation and destination in the Egress certificate's Cell.
use super::*;
use aidash_application::egress::ScopeAuthority;
use aidash_integrations::egress::attachment::AuthorizedCall;
use sha2::{Digest, Sha256};

/// Hold the exact approval while checking its restrictions and reading the
/// immutable Registry definition. The definition read takes its own share lock.
async fn approved_service(
	tx: &mut Transaction,
	scope: &ScopeId,
	pin: &EntityRef,
) -> Result<Box<Entry>> {
	crate::apps::identity::repositories::catalog_approvals::require_current(
		tx,
		&scope.tenant,
		&aidash_domain::nodes::NodeName::parse(&scope.node)?,
		pin,
	)
	.await?;
	match usable_version(tx, &scope.tenant, &scope.node, &pin.id, Some(&pin.version)).await? {
		Usability::Usable(entry) => Ok(entry),
		Usability::Refused(_) => Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		)),
	}
}

pub(crate) async fn authorize<'a>(
	store: &'a Store,
	policy: &crate::config::ScratchOperatorPolicy,
	token: &str,
	method: &str,
	path: &str,
	query: Option<&str>,
	separate_home: impl AsyncFnOnce(&str, &str) -> Result<Option<&'a Store>>,
) -> Result<AuthorizedCall> {
	let (kind, tail) = path.split_once('/').ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let (id, tail) = tail.split_once('/').ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let id = Uuid::parse_str(id)
		.map_err(|_| Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified))?;
	if kind == "agents" {
		let target =
			aidash_integrations::egress::external_agent_target(tail, query).map_err(|_| {
				Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
			})?;
		let admitted = admit_agent_call(store, id, token, method, separate_home).await?;
		// A slow home lookup can outlive the Cell's permission to send.
		external_agent_gateway_active(store, id, &admitted.tenant).await?;
		return Ok(AuthorizedCall {
			target,
			expires_at: admitted.expires_at,
			destination: admitted.destination,
			attach: admitted.attach,
			value: admitted.credential.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?,
		});
	}
	if kind != "services" {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let (service, path) = tail.split_once('/').ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let scope = super::super::scope_egress::ScratchAuthority::new(store.clone(), policy.clone())
		.authenticate(token)
		.await?;
	let run = scope.run_id.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let home = separate_home(&scope.id.tenant, &scope.id.node).await?;
	let tenant = TenancyScope::tenant(&scope.id.tenant)?;
	// At home the request and Catalog share a single transaction and pool slot.
	let mut home_tx = match home {
		Some(authority) => Some(authority.pool.begin(&tenant).await?),
		None => None,
	};
	let mut tx = if home_tx.is_some() {
		store.pool.begin_in_cell(&tenant).await?
	} else {
		store.pool.begin(&tenant).await?
	};
	let mut record = RequestRecord::objects()
		.filter(RequestRecord::field_id().eq(id))
		.filter(RequestRecord::field_tenant().eq(scope.id.tenant.clone()))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let expires_at = record
		.attachment_deadline
		.take()
		.filter(|deadline| *deadline > Utc::now())
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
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
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let pin = EntityRef {
		id: service.to_owned(),
		version: record.service_version.clone().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?,
	};
	let entry = approved_service(&mut tx, &scope.id, &pin).await?;
	// A live lease can still predate a withdrawal. A different definition
	// under the same pin must never redirect the already admitted request.
	if let Some(authority) = home_tx.as_mut()
		&& approved_service(authority, &scope.id, &pin).await? != entry
	{
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let definition = aidash_domain::egress::definition(&entry)?;
	check_service_limits(store, &definition)?;
	if !definition.methods.iter().any(|allowed| allowed == method) {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	let target = aidash_integrations::egress::service_target(&definition, path, query)
		.map_err(|_| Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified))?;
	let destination = store.keyless.destination(&definition.base_url)?;
	if destination == aidash_domain::keyless::Destination::Forbidden {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	// The operation and Run grants stay in the Node transaction. Secret
	// metadata, material and OAuth grants must come from the Tenant's home.
	let secrets = ServiceSecrets::new(home.unwrap_or(store).clone());
	let value = if let Some(resource) = &definition.oauth_connection {
		let (value, _) = secrets
			.connection_material(&mut tx, &scope.id, run, resource, &definition)
			.await
			.map_err(|error| match error {
				Error::Forbidden(_) | Error::NotFound(_) => {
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
		value
	}
	.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let attach = match definition.authentication {
		aidash_domain::egress::Authentication::Bearer => Attach::Bearer,
		aidash_domain::egress::Authentication::Header { name } => Attach::Header { name },
	};
	// The row lock serializes delivery with both replays and settlement.
	// Commit the consumed deadline before any request can leave this process.
	require_writable(&mut tx, &scope.id.tenant, &scope.id.node).await?;
	RequestRecord::objects()
		.save_with_executor(&mut *tx, &record)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	tx.commit().await?;
	if let Some(authority) = home_tx {
		authority.commit().await?;
	}
	Ok(AuthorizedCall {
		target,
		expires_at,
		destination,
		attach,
		value,
	})
}
