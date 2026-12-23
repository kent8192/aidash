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
		Usability::Refused(_) => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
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
	let (kind, tail) = path.split_once('/').ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let (id, tail) = tail.split_once('/').ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let id = Uuid::parse_str(id)
		.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
	if kind == "agents" {
		let target = aidash_integrations::egress::external_agent_target(tail, query)
			.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
		let admitted = admit_agent_call(store, id, token, method, separate_home).await?;
		// A slow home lookup can outlive the Cell's permission to send.
		external_agent_gateway_active(store, id, &admitted.tenant).await?;
		return Ok(AuthorizedCall {
			target,
			expires_at: admitted.expires_at,
			destination: admitted.destination,
			attach: admitted.attach,
			value: admitted.credential.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?,
		});
	}
	if kind != "services" {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let (service, path) = tail.split_once('/').ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let scope = super::super::scope_egress::ScratchAuthority::new(store.clone(), policy.clone())
		.authenticate(token)
		.await?;
	let run = scope.run_id.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let home = separate_home(&scope.id.tenant, &scope.id.node).await?;
	let tenant = TenancyScope::tenant(&scope.id.tenant)?;
	let call = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| match home {
			Some(authority) => {
				authority
					.pool
					.scoped_with(outside, &tenant, async |home_tx| {
						let mut tx = store.pool.begin_in_cell(&tenant).await?;
						let call = authorize_in(
							store,
							&scope.id,
							id,
							run,
							service,
							method,
							path,
							query,
							Some(authority),
							Some(home_tx),
							&mut tx,
						)
						.await?;
						tx.commit().await?;
						Ok(call)
					})
					.await
			}
			None => {
				store
					.pool
					.scoped_with(outside, &tenant, async |tx| {
						authorize_in(
							store, &scope.id, id, run, service, method, path, query, None, None, tx,
						)
						.await
					})
					.await
			}
		},
	))
	.await?;
	Ok(call)
}

#[allow(clippy::too_many_arguments)]
async fn authorize_in(
	store: &Store,
	scope_id: &ScopeId,
	id: Uuid,
	run: Uuid,
	service: &str,
	method: &str,
	path: &str,
	query: Option<&str>,
	home: Option<&Store>,
	mut home_tx: Option<&mut Transaction>,
	tx: &mut Transaction,
) -> Result<AuthorizedCall> {
	use reinhardt::query::ExprTrait as _;

	let mut req_query = reinhardt::query::Query::select();
	req_query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(RequestRecord::table_name()))
		.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(id)))
		.and_where(
			reinhardt::query::Expr::col("tenant")
				.eq(reinhardt::query::Expr::value(scope_id.tenant.clone())),
		);
	let mut record = crate::database::lock_order::query_optional(
		tx.as_mut(),
		crate::database::lock_order::LockResource::EgressRequests,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		req_query,
		None,
	)
	.await?
	.map(|row| {
		serde_json::from_value::<RequestRecord>(
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
		)
	})
	.transpose()?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let expires_at = record
		.attachment_deadline
		.take()
		.filter(|deadline| *deadline > Utc::now())
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))?;
	let digest = format!("{:x}", Sha256::digest(query.unwrap_or_default().as_bytes()));
	if record.run_id != run
		|| record.service != service
		|| record.method != method
		|| record.path != path
		|| record.query_digest != digest
		|| record.status != 0
		|| revoked(tx, &scope_id.tenant, run).await?
		|| !space_services(tx, scope_id).await?.contains(service)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let pin = EntityRef {
		id: service.to_owned(),
		version: record
			.service_version
			.clone()
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?,
	};
	let entry = approved_service(tx, scope_id, &pin).await?;
	// A live lease can still predate a withdrawal. A different definition
	// under the same pin must never redirect the already admitted request.
	if let Some(authority) = home_tx.as_deref_mut()
		&& approved_service(authority, scope_id, &pin).await? != entry
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let definition = aidash_domain::egress::definition(&entry)?;
	check_service_limits(store, &definition)?;
	if !definition.methods.iter().any(|allowed| allowed == method) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	let target = aidash_integrations::egress::service_target(&definition, path, query)
		.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied))?;
	let destination = store.keyless.destination(&definition.base_url)?;
	if destination == aidash_domain::keyless::Destination::Forbidden {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	// The operation and Run grants stay in the Node transaction. Secret
	// metadata, material and OAuth grants must come from the Tenant's home.
	let secrets = ServiceSecrets::new(home.unwrap_or(store).clone());
	let value = if let Some(resource) = &definition.oauth_connection {
		let (value, _) = secrets
			.connection_material(tx, scope_id, run, resource, &definition)
			.await
			.map_err(|error| match error {
				Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_) => {
					Error::Invalid(aidash_domain::oauth_connections::CONNECTION_REQUIRED.into())
				}
				other => other,
			})?;
		value
	} else {
		let (value, _, secret) = secrets
			.material(
				scope_id,
				&format!("{service}@{}", entry.version),
				&definition,
			)
			.await?;
		record.secret_host = secret_host(secret.as_ref(), &definition);
		record.secret_id = secret.as_ref().map(|s| s.id);
		record.secret_version = secret.map(|s| s.version);
		value
	}
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let attach = match definition.authentication {
		aidash_domain::egress::Authentication::Bearer => Attach::Bearer,
		aidash_domain::egress::Authentication::Header { name } => Attach::Header { name },
	};
	// The row lock serializes delivery with both replays and settlement.
	// Commit the consumed deadline before any request can leave this process.
	require_writable(tx, &scope_id.tenant, &scope_id.node).await?;
	RequestRecord::objects()
		.save_with_executor(&mut **tx, &record)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(AuthorizedCall {
		target,
		expires_at,
		destination,
		attach,
		value,
	})
}
