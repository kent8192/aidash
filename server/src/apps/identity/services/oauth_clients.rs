//! HTTP authorization and composition for registered clients and scope ceilings.
use super::{
	super::{
		repositories::oauth_clients::{NativeRepository, ScopeWork, hold_tenant, run_scope},
		serializers::oauth_clients::{CeilingWrite, Write},
	},
	secret_authority::{Check, still_allowed},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	oauth_clients::{Metadata, Put, Repository, ScopeCeiling, Service},
	provider_credentials::{RECONCILIATION_BATCH_SIZE, Reconciliation},
	tenant_secrets::Ownership,
};
use aidash_domain::identity::tenant_administration::{
	COLLECTION, CONNECTION_SCOPES_UPDATE, SECRET_MANAGE, SECRET_USE,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::future::BoxFuture;
use reinhardt::injectable;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;
#[derive(Clone)]
pub struct Management {
	pub runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> Management {
	Management { runtime }
}
/// Constructed from the existing Store configuration; no second pool or Store.
pub(crate) fn service(store: &crate::store::Store) -> Service {
	Service {
		repository: Arc::new(NativeRepository {
			pool: store.control_pool.clone(),
		}),
		store: store
			.provider_credentials
			.as_ref()
			.map(|credentials| credentials.store.clone()),
	}
}
/// Runs every scope of the service under the caller's current authority. The
/// Secret Store calls between them hold no transaction, so an Authority Change
/// can commit there; then the next scope refuses.
struct AuthorizedRepository {
	store: crate::store::Store,
	identity: crate::authorization::identity::SubjectIdentity,
	check: Check,
}
impl Repository for AuthorizedRepository {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		tenant: &'o str,
		work: ScopeWork<'o>,
	) -> BoxFuture<'o, aidash_application::Result<()>> {
		Box::pin(async move {
			if self.identity.tenant != tenant {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			Access::scoped_boxed_exclusive(
				outside,
				&self.store,
				&self.identity,
				false,
				move |access, _within| {
					Box::pin(async move {
						hold_tenant(access.tx.as_mut(), tenant)
							.await
							.map_err(Error::from)?;
						(self.check)(access).await?;
						run_scope(access.tx.as_mut(), tenant, work)
							.await
							.map_err(Error::from)
					})
				},
			)
			.await
			.map_err(Into::into)
		})
	}
}
/// [`service`], bound to what `identity` may do.
pub(crate) fn authorized_service(
	store: &crate::store::Store,
	identity: &crate::authorization::identity::SubjectIdentity,
	check: Check,
) -> Service {
	Service {
		repository: Arc::new(AuthorizedRepository {
			store: store.clone(),
			identity: identity.clone(),
			check,
		}),
		..service(store)
	}
}
fn named(kind: &'static str, key: &str, action: &'static str) -> Check {
	still_allowed(kind, key, json!({"name":key}), action)
}
fn subject<'a>(
	actor: &'a Actor,
	tenant: &str,
) -> Result<&'a crate::authorization::identity::SubjectIdentity> {
	aidash_domain::policy::identifier(tenant)?;
	actor.in_tenant(tenant)
}
/// Path resources are canonical resource URIs encoded using unpadded base64url.
pub fn decode_resource(encoded: &str) -> Result<String> {
	let invalid = || {
		Error::Invalid("scope ceiling resource must be base64url of a canonical resource".into())
	};
	let resource = String::from_utf8(URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?)
		.map_err(|_| invalid())?;
	let canonical =
		aidash_domain::oauth_connections::canonical_resource(&resource).map_err(|_| invalid())?;
	if canonical != resource || URL_SAFE_NO_PAD.encode(resource.as_bytes()) != encoded {
		return Err(invalid());
	}
	Ok(resource)
}
impl Management {
	async fn authorize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
		kind: &str,
		key: &str,
		actions: &[&str],
	) -> Result<()> {
		let identity = subject(actor, tenant)?;
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let resource = access.resource(kind, key, json!({"name":key}));
			for action in actions {
				if access.decide(&resource, action).await? {
					return Ok(());
				}
			}
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		})
		.await
	}
	pub async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<Vec<Metadata>> {
		self.authorize(
			outside,
			&actor,
			&tenant,
			"secret",
			COLLECTION,
			&[SECRET_USE, SECRET_MANAGE],
		)
		.await?;
		let identity = subject(&actor, &tenant)?;
		let rows = service(&self.runtime.store)
			.list(outside, &tenant, &identity.subject)
			.await?;
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let mut visible = Vec::new();
			for row in rows {
				let action = if row.owner == Ownership::Me {
					SECRET_USE
				} else {
					SECRET_MANAGE
				};
				let resource = access.resource("secret", &row.issuer, json!({"name":row.issuer}));
				if access.decide(&resource, action).await? {
					visible.push(row);
				}
			}
			Ok(visible)
		})
		.await
	}

	pub async fn get(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
	) -> Result<Metadata> {
		let identity = subject(&actor, &tenant)?;
		let service = service(&self.runtime.store);
		let row = service.get(outside, &tenant, &identity.subject, id).await?;
		let action = if row.owner.is_some() {
			SECRET_USE
		} else {
			SECRET_MANAGE
		};
		self.authorize(outside, &actor, &tenant, "secret", &row.issuer, &[action])
			.await?;
		Ok(row.into())
	}
	pub async fn put(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		id: Option<Uuid>,
		input: Write,
	) -> Result<Metadata> {
		let issuer = aidash_application::oauth_clients::normalize_issuer(&input.issuer)?;
		let action = if input.owner == Ownership::Me {
			SECRET_USE
		} else {
			SECRET_MANAGE
		};
		let identity = subject(&actor, &tenant)?;
		let stored_issuer = if let Some(id) = id {
			let row = service(&self.runtime.store)
				.get(outside, &tenant, &identity.subject, id)
				.await?;
			if row.owner.as_deref() != input.owner.subject(&identity.subject) {
				return Err(Error::NotFound("OAuth Client".into()));
			}
			row.issuer
		} else {
			issuer.clone()
		};
		let input_client_id = input.client_id;
		let input_client_id_request = input.client_id_request;
		let has_secret = input.client_secret.is_some();
		let client_id = Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let resource = access.resource("secret", &stored_issuer, json!({"name":stored_issuer}));
			if !access.decide(&resource, action).await? {
				return Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied));
			}
			match (
				super::configurator::current(identity),
				input_client_id_request,
				input_client_id,
			) {
				(Some(caller), Some(id), None) if !has_secret => {
					let request = crate::apps::execution::models::HumanRequest::read_in(
						access.tx.as_mut(),
						id,
						false,
					)
					.await?
					.ok_or(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
					if request.run_id != caller.run
						|| request.thread_id != caller.thread
						|| request.kind != aidash_domain::setting_requests::KIND
						|| request.answered_by.as_deref() != Some(identity.subject.as_str())
					{
						return Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope));
					}
					let form: aidash_domain::setting_requests::Form =
						serde_json::from_str(&request.prompt)?;
					if !matches!(form, aidash_domain::setting_requests::Form::Text { .. }) {
						return Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible));
					}
					request
						.response
						.as_ref()
						.and_then(|answer| answer["person_data"]["client_id"].as_str())
						.ok_or_else(|| {
							Error::Invalid(
								"Ask the person for the client ID using a text field named client_id."
									.into(),
							)
						})
						.map(str::to_owned)
				}
				(None, None, Some(id)) => Ok(id),
				_ => Err(Error::Invalid(
					"Supply the client ID through an answered text Setting Request and the secret through a secret form.".into(),
				)),
			}
		})
		.await?;
		let check = named("secret", &stored_issuer, action);
		authorized_service(&self.runtime.store, identity, check)
			.put(
				outside,
				&tenant,
				&identity.subject,
				id,
				Put {
					owner: input.owner,
					provider: input.provider,
					issuer,
					client_id,
					client_secret: input.client_secret,
					expected_revision: input.expected_revision,
				},
			)
			.await
			.map_err(Into::into)
	}
	pub async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
	) -> Result<()> {
		let identity = subject(&actor, &tenant)?;
		let service = service(&self.runtime.store);
		let row = service.get(outside, &tenant, &identity.subject, id).await?;
		let action = if row.owner.is_some() {
			SECRET_USE
		} else {
			SECRET_MANAGE
		};
		self.authorize(outside, &actor, &tenant, "secret", &row.issuer, &[action])
			.await?;
		let check = named("secret", &row.issuer, action);
		authorized_service(&self.runtime.store, identity, check)
			.delete(outside, &tenant, row.owner.as_deref(), id)
			.await
			.map_err(Into::into)
	}
	pub async fn ceiling(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		encoded: String,
	) -> Result<Option<ScopeCeiling>> {
		let resource = decode_resource(&encoded)?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			"connection_scopes",
			&resource,
			&[CONNECTION_SCOPES_UPDATE],
		)
		.await?;
		service(&self.runtime.store)
			.ceiling(outside, &tenant, &resource)
			.await
			.map_err(Into::into)
	}
	pub async fn put_ceiling(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		encoded: String,
		input: CeilingWrite,
	) -> Result<ScopeCeiling> {
		let resource = decode_resource(&encoded)?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			"connection_scopes",
			&resource,
			&[CONNECTION_SCOPES_UPDATE],
		)
		.await?;
		let check = named("connection_scopes", &resource, CONNECTION_SCOPES_UPDATE);
		authorized_service(&self.runtime.store, subject(&actor, &tenant)?, check)
			.put_ceiling(
				outside,
				&tenant,
				&resource,
				input.scopes,
				input.expected_revision,
			)
			.await
			.map_err(Into::into)
	}
	pub async fn delete_ceiling(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		encoded: String,
	) -> Result<()> {
		let resource = decode_resource(&encoded)?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			"connection_scopes",
			&resource,
			&[CONNECTION_SCOPES_UPDATE],
		)
		.await?;
		let check = named("connection_scopes", &resource, CONNECTION_SCOPES_UPDATE);
		authorized_service(&self.runtime.store, subject(&actor, &tenant)?, check)
			.delete_ceiling(outside, &tenant, &resource)
			.await
			.map_err(Into::into)
	}
}
/// Finishes interrupted secret changes and deletions of one page of clients.
/// A client whose Store does not answer is tried again on the next sweep.
pub async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	after: Option<Uuid>,
) -> Result<Reconciliation> {
	let repository = NativeRepository {
		pool: store.control_pool.clone(),
	};
	let service = service(store);
	let rows = repository
		.sweep_page(outside, after, RECONCILIATION_BATCH_SIZE)
		.await?;
	let mut page = Reconciliation {
		cleaned: 0,
		failed: 0,
		next: (rows.len() == RECONCILIATION_BATCH_SIZE)
			.then(|| rows.last().map(|(row, _)| row.id))
			.flatten(),
	};
	for (row, retiring) in rows {
		match service.settle(outside, &row, retiring).await {
			Ok(cleaned) => page.cleaned += usize::from(cleaned),
			Err(error) => {
				page.failed += 1;
				outside.continue_after(Error::from(error))?;
			}
		}
	}
	Ok(page)
}
/// Called only after the person's last mapping has been removed.
pub(crate) async fn retire_subject(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	subject: &str,
) -> Result<()> {
	// Reuse the mapping/Plan Connection owner lock so a remapping cannot
	// race retirement. Identity disablement alone retains the mapping.
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
	let mut tx = f.store.control_pool.begin_with(outside, &scope).await?;
	super::super::repositories::plan_connections::lock_owner(tx.as_mut(), tenant, subject).await?;
	if !super::super::repositories::plan_connections::mapped_identities(
		tx.as_mut(),
		tenant,
		subject,
	)
	.await?
	.is_empty()
	{
		tx.commit().await?;
		return Ok(());
	}
	// The owner lock stays held meanwhile, so this work has its own root.
	let store = f.store.clone();
	let tenant_owned = tenant.to_owned();
	let subject_owned = subject.to_owned();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			if let Some(secrets) = &store.tenant_secrets {
				secrets
					.retire_subject(outside, &tenant_owned, &subject_owned)
					.await?;
			}
			service(&store)
				.retire_subject(outside, &tenant_owned, &subject_owned)
				.await
				.map_err(crate::Error::from)
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value?;
	tx.commit().await?;
	Ok(())
}
