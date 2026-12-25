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
		async |outside| {
			let prepared = match home {
				Some(authority) => {
					authority
						.pool
						.scoped_with(outside, &tenant, async |home_tx| {
							let mut tx = store.pool.begin_in_cell(&tenant).await?;
							let prepared = authorize_prepare(
								store,
								&scope.id,
								id,
								run,
								service,
								method,
								path,
								query,
								home,
								Some(home_tx),
								&mut tx,
							)
							.await?;
							tx.commit().await?;
							Ok(prepared)
						})
						.await?
				}
				None => {
					store
						.pool
						.scoped_with(outside, &tenant, async |tx| {
							authorize_prepare(
								store, &scope.id, id, run, service, method, path, query, None,
								None, tx,
							)
							.await
						})
						.await?
				}
			};
			// Resolve secret/OAuth material outside both database transactions (ADR 0234).
			let secrets = ServiceSecrets::new(home.unwrap_or(store).clone());
			let (value, secret) = if let Some(resource) = &prepared.definition.oauth_connection {
				let owner = prepared
					.oauth_owner
					.as_ref()
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::forbidden::ForbiddenReason::PolicyDenied,
					))?;
				let (value, _) = secrets
					.connection_material(outside, &scope.id, owner, resource, &prepared.definition)
					.await
					.map_err(connection_required)?;
				(value, None)
			} else {
				let (value, _, secret) = secrets
					.material(
						&scope.id,
						&format!("{service}@{}", prepared.pin.version),
						&prepared.definition,
					)
					.await?;
				(value, secret)
			};
			let value = value.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
			match home {
				Some(authority) => {
					authority
						.pool
						.scoped_with(outside, &tenant, async |home_tx| {
							let mut tx = store.pool.begin_in_cell(&tenant).await?;
							let call = authorize_commit(
								store,
								&scope.id,
								id,
								run,
								service,
								method,
								path,
								query,
								&prepared,
								value,
								secret,
								home,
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
							authorize_commit(
								store, &scope.id, id, run, service, method, path, query, &prepared,
								value, secret, None, None, tx,
							)
							.await
						})
						.await
				}
			}
		},
	))
	.await?;
	Ok(call)
}

struct PreparedAttachment {
	pin: EntityRef,
	entry: Box<Entry>,
	definition: aidash_domain::egress::ExternalService,
	target: reqwest::Url,
	destination: aidash_domain::keyless::Destination,
	oauth_owner: Option<aidash_application::oauth_connections::Owner>,
}

#[allow(clippy::too_many_arguments)]
async fn authorize_prepare(
	store: &Store,
	scope_id: &ScopeId,
	id: Uuid,
	run: Uuid,
	service: &str,
	method: &str,
	path: &str,
	query: Option<&str>,
	home: Option<&Store>,
	home_tx: Option<&mut Transaction>,
	tx: &mut Transaction,
) -> Result<PreparedAttachment> {
	let record = RequestRecord::objects()
		.filter(RequestRecord::field_id().eq(id))
		.filter(RequestRecord::field_tenant().eq(scope_id.tenant.clone()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let _expires_at = record
		.attachment_deadline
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
	// A service with a connection also locks the policy, which comes before the
	// approval (ADR 0256), so this first look takes no lock.
	let listed = crate::apps::registry::models::Definition::read_in_unlocked(
		&mut **tx,
		&pin.id,
		&pin.version,
	)
	.await
	.or_else(|error| match error {
		Error::NotFound(_) => Ok(None),
		other => Err(other),
	})?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let oauth_owner = match aidash_domain::egress::definition(&listed)?.oauth_connection {
		Some(_) => Some(connection_owner(store, home, scope_id, run, tx).await?),
		None => None,
	};
	let entry = approved_service(tx, scope_id, &pin).await?;
	if *entry != listed {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	// A live lease can still predate a withdrawal. A different definition
	// under the same pin must never redirect the already admitted request.
	if let Some(authority) = home_tx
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
	Ok(PreparedAttachment {
		pin,
		entry,
		definition,
		target,
		destination,
		oauth_owner,
	})
}

/// The person whose connection the Run may use.
async fn connection_owner(
	store: &Store,
	home: Option<&Store>,
	scope_id: &ScopeId,
	run: Uuid,
	tx: &mut Transaction,
) -> Result<aidash_application::oauth_connections::Owner> {
	ServiceSecrets::new(home.unwrap_or(store).clone())
		.connection_owner(tx, scope_id, run)
		.await
		.map_err(connection_required)
}

fn connection_required(error: Error) -> Error {
	match error {
		Error::ForbiddenBecause(_) | Error::NotFound(_) => {
			Error::Invalid(aidash_domain::oauth_connections::CONNECTION_REQUIRED.into())
		}
		other => other,
	}
}

#[allow(clippy::too_many_arguments)]
async fn authorize_commit(
	store: &Store,
	scope_id: &ScopeId,
	id: Uuid,
	run: Uuid,
	service: &str,
	method: &str,
	path: &str,
	query: Option<&str>,
	prepared: &PreparedAttachment,
	value: secrecy::SecretString,
	secret: Option<SecretIdentity>,
	home: Option<&Store>,
	home_tx: Option<&mut Transaction>,
	tx: &mut Transaction,
) -> Result<AuthorizedCall> {
	use reinhardt::query::ExprTrait as _;

	// The policy, the approval and the request row are locked in this order
	// (ADR 0256).
	//
	// The token was read for this person. The Run must still act for them.
	if let Some(owner) = &prepared.oauth_owner
		&& connection_owner(store, home, scope_id, run, tx).await? != *owner
	{
		return Err(Error::Invalid(
			aidash_domain::oauth_connections::CONNECTION_REQUIRED.into(),
		));
	}
	let entry = approved_service(tx, scope_id, &prepared.pin).await?;
	if entry != prepared.entry {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	if let Some(authority) = home_tx
		&& approved_service(authority, scope_id, &prepared.pin).await? != entry
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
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
		|| record.service_version.as_deref() != Some(prepared.pin.version.as_str())
		|| revoked(tx, &scope_id.tenant, run).await?
		|| !space_services(tx, scope_id).await?.contains(service)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let definition = &prepared.definition;
	if definition.oauth_connection.is_none() {
		record.secret_host = secret_host(secret.as_ref(), definition);
		record.secret_id = secret.as_ref().map(|s| s.id);
		record.secret_version = secret.map(|s| s.version);
	}
	let attach = match &definition.authentication {
		aidash_domain::egress::Authentication::Bearer => Attach::Bearer,
		aidash_domain::egress::Authentication::Header { name } => {
			Attach::Header { name: name.clone() }
		}
	};
	// The row lock serializes delivery with both replays and settlement.
	// Commit the consumed deadline before any request can leave this process.
	require_writable(tx, &scope_id.tenant, &scope_id.node).await?;
	RequestRecord::objects()
		.save_with_executor(&mut **tx, &record)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok(AuthorizedCall {
		target: prepared.target.clone(),
		expires_at,
		destination: prepared.destination.clone(),
		attach,
		value,
	})
}
