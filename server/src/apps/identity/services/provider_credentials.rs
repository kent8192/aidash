//! Provider Credential HTTP composition, live policy decisions, and immutable admission pins.
use super::{
	super::{
		repositories::provider_credentials::{AuthorizedRepository, NativeRepository},
		serializers::provider_credentials::{BindingUpdate, Page, Revision, Supplied, Supply},
	},
	secret_authority::{Authority, still_allowed},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	provider_authorization::Target,
	provider_credentials::{AuthorizationFailure, Metadata, Service, Validated},
};
use aidash_domain::{
	policy::Resource,
	provider_credentials::{Binding, KeyOrigin, Provider, State},
};
use reinhardt::injectable;
use secrecy::SecretString;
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
fn log_audit_failure<T>(audit_error: Option<Error>, value: Result<T>) -> Result<T> {
	if audit_error.is_some() {
		tracing::error!(
			audit_status = "failed",
			operation_status = if value.is_ok() { "committed" } else { "failed" },
			"Provider Credential mutation audit could not be finalized"
		);
	}
	value
}
impl Management {
	fn service(&self) -> Result<Arc<Service>> {
		self.runtime
			.store
			.provider_credentials
			.clone()
			.ok_or_else(|| Error::NotFound("Secret Store is not configured".into()))
	}
	/// The configured service for one person's change, and the authority each
	/// record it writes must still have when it commits.
	fn authorized_service(
		&self,
		actor: &Actor,
		id: &str,
		provider: Provider,
		kind: &'static str,
		verb: &str,
	) -> Result<(Service, Authority)> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let store = &self.runtime.store;
		let authority = Authority::new(
			store,
			identity,
			still_allowed(
				kind,
				id,
				json!({"provider":provider.id()}),
				format!("{kind}.{verb}"),
			),
		);
		let service = self.service()?;
		Ok((
			Service {
				repository: Arc::new(AuthorizedRepository {
					native: NativeRepository {
						pool: store.control_pool.clone(),
						node: store.deployment.to_string(),
					},
					authority: authority.clone(),
				}),
				store: service.store.clone(),
				validator: service.validator.clone(),
				exchange: service.exchange.clone(),
				fingerprint_key: service.fingerprint_key.clone(),
				max_per_tenant: service.max_per_tenant,
				supplied_keys: service.supplied_keys,
			},
			authority,
		))
	}
	fn tenant(&self, actor: &Actor, tenant: &str) -> Result<()> {
		aidash_domain::policy::identifier(tenant)?;
		if let Actor::Subject(identity) = actor
			&& identity.tenant != tenant
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(())
	}
	#[allow(clippy::too_many_arguments)]
	async fn authorize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
		id: &str,
		provider: Provider,
		kind: &str,
		verb: &str,
	) -> Result<()> {
		self.tenant(actor, tenant)?;
		let resource = Resource {
			tenant: tenant.into(),
			kind: kind.into(),
			id: id.into(),
			attributes: json!({"provider":provider.id()}),
		};
		let action = format!("{kind}.{verb}");
		match actor {
			Actor::Subject(identity) => {
				Access::scoped(outside, &self.runtime.store, identity, async |access| {
					access.require(&resource, &action).await
				})
				.await
			}
			// Tenant content: the boundary refuses administrators first (#484).
			Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
		}
	}
	/// An authorized mutation attempt may commit preliminary metadata even
	/// when its final result is an error. Keep the decision-audit failure
	/// separate once `access.require` has allowed the mutation.
	#[allow(clippy::too_many_arguments)]
	async fn authorize_operation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
		id: &str,
		provider: Provider,
		kind: &str,
		verb: &str,
	) -> Result<Option<Error>> {
		self.tenant(actor, tenant)?;
		let resource = Resource {
			tenant: tenant.into(),
			kind: kind.into(),
			id: id.into(),
			attributes: json!({"provider":provider.id()}),
		};
		let action = format!("{kind}.{verb}");
		match actor {
			Actor::Subject(identity) => {
				let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
				let allowed_flag = Arc::clone(&allowed);
				let outcome =
					Access::scoped(outside, &self.runtime.store, identity, async |access| {
						access.require(&resource, &action).await?;
						allowed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
						Ok(())
					})
					.await;
				match outcome {
					Ok(()) => Ok(None),
					Err(error) if allowed.load(std::sync::atomic::Ordering::SeqCst) => {
						Ok(Some(error))
					}
					Err(error) => Err(error),
				}
			}
			// Tenant content: the boundary refuses administrators first (#484).
			Actor::DeploymentAdministrator => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
		}
	}
	fn actor(actor: &Actor) -> &str {
		match actor {
			Actor::DeploymentAdministrator => "deployment_administrator",
			Actor::Subject(identity) => &identity.subject,
		}
	}
	fn authorization_verb(target: Target) -> &'static str {
		match target {
			Target::Connect { .. } => "create",
			Target::Reconnect { .. } => "rotate",
		}
	}
	/// Checks, before the browser leaves for consent, that the actor may write
	/// the target Provider Credential. The callback decides again.
	pub async fn permit_authorization(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
		provider: Provider,
		target: Target,
	) -> Result<()> {
		let service = self.service()?;
		self.tenant(actor, tenant)?;
		if let Target::Reconnect { id, .. } = target {
			let mut scope = service.repository.begin(tenant).await?;
			let row = scope.get(id).await?;
			scope.commit().await?;
			if row.provider != provider {
				return Err(Error::Invalid(
					"Provider Authorization does not match the Provider Credential".into(),
				));
			}
		}
		self.authorize(
			outside,
			actor,
			tenant,
			&target.id().to_string(),
			provider,
			"provider_credential",
			Self::authorization_verb(target),
		)
		.await
	}
	/// The Provider Authorization write path: exchanges the code under a live
	/// `provider_credential.create` or `.rotate` decision. This service never
	/// sees Key Material; it flows from the exchange port into the Store.
	#[allow(clippy::too_many_arguments)]
	pub async fn complete_authorization(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		provider: Provider,
		target: Target,
		code: &str,
		verifier: &SecretString,
	) -> std::result::Result<Validated, AuthorizationFailure<Error>> {
		let (service, authority) = self.authorized_service(
			&actor,
			&target.id().to_string(),
			provider,
			"provider_credential",
			Self::authorization_verb(target),
		)?;
		let audit_error = self
			.authorize_operation(
				outside,
				&actor,
				&tenant,
				&target.id().to_string(),
				provider,
				"provider_credential",
				Self::authorization_verb(target),
			)
			.await?;
		let (result, key_settings_url) = match service
			.authorize(
				&tenant,
				provider,
				target,
				code,
				verifier,
				Self::actor(&actor),
			)
			.await
		{
			Ok(validated) => (Ok(validated), None),
			Err(failure) => (Err(failure.error.into()), failure.key_settings_url),
		};
		let result = authority.record_refusal(outside, result).await;
		log_audit_failure(audit_error, result).map_err(|error| AuthorizationFailure {
			error,
			key_settings_url,
		})
	}
	/// Stores Key Material a person pasted, under the same live
	/// `provider_credential.create` or `.rotate` decision Provider Authorization
	/// uses (#892). The Deployment's Offering decides whether pasting is
	/// accepted at all; a new Provider Credential is bound like a connection.
	pub async fn supply(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		input: Supply,
	) -> Result<Supplied> {
		let service = self.service()?;
		let provider = Provider::credential(&input.provider)?;
		let target = match (input.provider_credential_id, input.expected_revision) {
			(None, None) => Target::Connect { id: Uuid::now_v7() },
			(Some(id), Some(expected_revision)) => Target::Reconnect {
				id,
				expected_revision,
			},
			_ => {
				return Err(Error::Invalid(
					"replacing a key requires provider_credential_id and expected_revision".into(),
				));
			}
		};
		let audit_error = self
			.authorize_operation(
				outside,
				&actor,
				&tenant,
				&target.id().to_string(),
				provider,
				"provider_credential",
				Self::authorization_verb(target),
			)
			.await?;
		let (authorized, authority) = self.authorized_service(
			&actor,
			&target.id().to_string(),
			provider,
			"provider_credential",
			Self::authorization_verb(target),
		)?;
		let result = authorized
			.supply(
				&tenant,
				provider,
				target,
				input.key,
				KeyOrigin::Pasted,
				Self::actor(&actor),
			)
			.await
			.map_err(Error::from);
		let result = authority.record_refusal(outside, result).await;
		let validated = log_audit_failure(audit_error, result)?;
		let bound = match target {
			Target::Connect { id } => {
				self.bind_if_unbound(outside, actor, tenant, provider, id)
					.await
			}
			Target::Reconnect { id, .. } => {
				let mut scope = service
					.repository
					.begin(&validated.provider_credential.tenant)
					.await?;
				let bound = scope
					.bindings()
					.await?
					.iter()
					.any(|b| b.provider == provider && b.provider_credential_id == Some(id));
				scope.commit().await?;
				bound
			}
		};
		Ok(Supplied { validated, bound })
	}
	/// A connection serves the Tenant's Runs right away when the provider has no
	/// usable binding (none, or one to a revoked Provider Credential) and the
	/// actor may update the binding. An active binding is never replaced.
	/// Returns whether the connected Provider Credential is now bound; it is not
	/// when another active binding won (for example a concurrent connection) or
	/// the binding could not be updated.
	pub(crate) async fn bind_if_unbound(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		provider: Provider,
		id: Uuid,
	) -> bool {
		let current = async {
			let service = self.service()?;
			let mut scope = service.repository.begin(&tenant).await?;
			let binding = scope
				.bindings()
				.await?
				.into_iter()
				.find(|b| b.provider == provider);
			let usable = match binding.as_ref().and_then(|b| b.provider_credential_id) {
				Some(bound) => scope.get(bound).await?.state == State::Active,
				None => false,
			};
			scope.commit().await?;
			Ok::<_, Error>((binding, usable))
		}
		.await;
		let expected_revision = match current {
			Ok((binding, true)) => {
				return binding.and_then(|b| b.provider_credential_id) == Some(id);
			}
			Err(_) => return false,
			Ok((binding, false)) => binding.map_or(0, |b| b.revision),
		};
		let result = self
			.bind(
				outside,
				actor,
				tenant,
				provider.id().into(),
				BindingUpdate {
					expected_revision,
					provider_credential_id: Some(id),
				},
			)
			.await;
		if result.is_err() {
			tracing::warn!(
				provider = provider.id(),
				"connected Provider Credential was left unbound"
			);
		}
		result.is_ok()
	}
	pub async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		page: Page,
	) -> Result<Vec<Metadata>> {
		self.service()?;
		self.tenant(&actor, &tenant)?;
		let identity = match &actor {
			Actor::Subject(identity) => identity,
			Actor::DeploymentAdministrator => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
		};
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let limit = page.limit.clamp(1, 200);
			let mut source_offset = 0;
			let mut visible_offset = page.offset;
			let batch_size = 200;
			let mut result = Vec::new();
			loop {
				let rows = crate::apps::identity::repositories::provider_credentials::list_in(
					access.tx.as_mut(),
					&access.identity.tenant,
					source_offset,
					batch_size,
				)
				.await?;
				let exhausted = rows.len() < batch_size;
				source_offset += rows.len();
				for row in rows {
					let resource = access.resource(
						"provider_credential",
						row.id,
						json!({"provider":row.provider.id()}),
					);
					if !access.decide(&resource, "provider_credential.read").await? {
						continue;
					}
					// Pagination counts only records visible to this actor.
					if visible_offset > 0 {
						visible_offset -= 1;
					} else {
						result.push(row.into());
						if result.len() == limit {
							return Ok(result);
						}
					}
				}
				if exhausted {
					return Ok(result);
				}
			}
		})
		.await
		.inspect_err(|_| {
			tracing::error!(
				audit_status = "failed",
				"Provider Credential list audit could not be finalized"
			);
		})
	}
	pub async fn get(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
	) -> Result<Metadata> {
		let service = self.service()?;
		self.tenant(&actor, &tenant)?;
		let mut scope = service.repository.begin(&tenant).await?;
		let row = scope.get(id).await?;
		scope.commit().await?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			&id.to_string(),
			row.provider,
			"provider_credential",
			"read",
		)
		.await?;
		Ok(row.into())
	}
	pub async fn control(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		id: Uuid,
		input: Revision,
		delete: bool,
	) -> Result<Metadata> {
		let service = self.service()?;
		self.tenant(&actor, &tenant)?;
		let mut scope = service.repository.begin(&tenant).await?;
		let row = scope.get(id).await?;
		scope.commit().await?;
		let audit_error = self
			.authorize_operation(
				outside,
				&actor,
				&tenant,
				&id.to_string(),
				row.provider,
				"provider_credential",
				if delete { "delete" } else { "revoke" },
			)
			.await?;
		let (authorized, authority) = self.authorized_service(
			&actor,
			&id.to_string(),
			row.provider,
			"provider_credential",
			if delete { "delete" } else { "revoke" },
		)?;
		let result = if delete {
			authorized
				.delete(&tenant, id, input.expected_revision, Self::actor(&actor))
				.await
		} else {
			authorized
				.revoke(&tenant, id, input.expected_revision, Self::actor(&actor))
				.await
		};
		let result = authority
			.record_refusal(outside, result.map_err(Error::from))
			.await;
		log_audit_failure(audit_error, result)
	}
	pub async fn bindings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		provider: Option<String>,
	) -> Result<Vec<Binding>> {
		let service = self.service()?;
		self.tenant(&actor, &tenant)?;
		let provider = provider.as_deref().map(Provider::credential).transpose()?;
		let mut scope = service.repository.begin(&tenant).await?;
		let rows = scope.bindings().await?;
		scope.commit().await?;
		let mut result = Vec::new();
		for row in rows
			.into_iter()
			.filter(|r| provider.is_none_or(|p| p == r.provider))
		{
			self.authorize(
				outside,
				&actor,
				&tenant,
				row.provider.id(),
				row.provider,
				"provider_credential_binding",
				"read",
			)
			.await?;
			result.push(row);
		}
		Ok(result)
	}
	pub async fn get_binding(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		provider: String,
	) -> Result<Binding> {
		self.bindings(outside, actor, tenant, Some(provider))
			.await?
			.into_iter()
			.next()
			.ok_or_else(|| Error::NotFound("Provider Credential Binding".into()))
	}
	pub async fn bind(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		provider: String,
		input: BindingUpdate,
	) -> Result<Binding> {
		let provider = Provider::credential(&provider)?;
		let (service, authority) = self.authorized_service(
			&actor,
			provider.id(),
			provider,
			"provider_credential_binding",
			"update",
		)?;
		let audit_error = self
			.authorize_operation(
				outside,
				&actor,
				&tenant,
				provider.id(),
				provider,
				"provider_credential_binding",
				"update",
			)
			.await?;
		let result = service
			.bind(
				&tenant,
				provider,
				input.provider_credential_id,
				input.expected_revision,
				Self::actor(&actor),
			)
			.await
			.map_err(Error::from);
		let result = authority.record_refusal(outside, result).await;
		log_audit_failure(audit_error, result)
	}
}
