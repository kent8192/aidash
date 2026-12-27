//! Tenant Secret HTTP composition and live policy decisions (ADR 0051). Only a
//! Subject of the Tenant manages its Tenant Secrets, under `secret.manage`; a
//! Deployment Administrator does not.
use super::{
	super::{
		repositories::tenant_secrets::{AuthorizedRepository, NativeRepository},
		serializers::tenant_secrets::{Revision, Write},
	},
	secret_authority::{Authority, still_allowed},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::tenant_secrets::{Metadata, Ownership, Put, Service};
use aidash_domain::identity::tenant_administration::{COLLECTION, SECRET_MANAGE, SECRET_USE};
use reinhardt::injectable;
use serde_json::json;
use std::sync::Arc;

#[derive(Clone)]
pub struct Management {
	pub runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> Management {
	Management { runtime }
}
/// The configured service for one person's change: each record it writes
/// commits only if `authority` still allows it.
pub(crate) fn authorized_service(
	store: &crate::store::Store,
	service: &Service,
	authority: &Authority,
) -> Service {
	Service {
		repository: Arc::new(AuthorizedRepository {
			native: NativeRepository {
				pool: store.control_pool.clone(),
			},
			authority: authority.clone(),
		}),
		store: service.store.clone(),
		reader: service.reader.clone(),
		calls: service.calls.clone(),
		fingerprint_key: service.fingerprint_key.clone(),
		max_per_tenant: service.max_per_tenant,
	}
}
fn change_action(owner: Ownership) -> &'static str {
	if owner == Ownership::Me {
		SECRET_USE
	} else {
		SECRET_MANAGE
	}
}
impl Management {
	/// What the change of `name` must still be allowed to do when it commits.
	fn authority(
		&self,
		actor: &Actor,
		tenant: &str,
		name: &str,
		action: &str,
	) -> Result<Authority> {
		Ok(Authority::new(
			&self.runtime.store,
			self.subject(actor, tenant)?,
			still_allowed("secret", name, json!({"name": name}), action),
		))
	}
	fn service(&self) -> Result<Arc<Service>> {
		self.runtime.store.tenant_secrets.clone().ok_or_else(|| {
			Error::NotFound("Tenant Secrets are not available on this Deployment".into())
		})
	}
	fn subject<'a>(
		&self,
		actor: &'a Actor,
		tenant: &str,
	) -> Result<&'a crate::authorization::identity::SubjectIdentity> {
		aidash_domain::policy::identifier(tenant)?;
		match actor {
			Actor::Subject(identity) if identity.tenant == tenant => Ok(identity),
			_ => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			)),
		}
	}
	/// The decision on `name` for any of `actions`, recorded with the Tenant's
	/// decisions before the operation runs outside the authority transaction.
	async fn authorize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
		name: &str,
		actions: &[&str],
	) -> Result<()> {
		let identity = self.subject(actor, tenant)?;
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let resource = access.resource("secret", name, json!({"name": name}));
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
	/// Whoever may manage or use Tenant Secrets sees their names and hosts.
	pub async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<Vec<Metadata>> {
		let service = self.service()?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			COLLECTION,
			&[SECRET_MANAGE, SECRET_USE],
		)
		.await?;
		service
			.list_for(&tenant, &self.subject(&actor, &tenant)?.subject)
			.await
			.map_err(Into::into)
	}
	pub async fn get(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		name: String,
		owner: Ownership,
	) -> Result<Metadata> {
		let service = self.service()?;
		self.authorize(
			outside,
			&actor,
			&tenant,
			&name,
			if owner == Ownership::Me {
				&[SECRET_USE]
			} else {
				&[SECRET_MANAGE, SECRET_USE]
			},
		)
		.await?;
		service
			.get_owned(
				&tenant,
				owner.subject(&self.subject(&actor, &tenant)?.subject),
				&name,
			)
			.await
			.map_err(Into::into)
	}
	pub async fn put(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		name: String,
		input: Write,
	) -> Result<Metadata> {
		let service = self.service()?;
		let action = change_action(input.owner);
		self.authorize(outside, &actor, &tenant, &name, &[action])
			.await?;
		let subject = self.subject(&actor, &tenant)?.subject.clone();
		let authority = self.authority(&actor, &tenant, &name, action)?;
		let result = authorized_service(&self.runtime.store, &service, &authority)
			.put_owned(
				outside,
				&tenant,
				input.owner.subject(&subject),
				&name,
				Put {
					expected_revision: input.expected_revision,
					value: input.value,
					hosts: input.hosts,
				},
				&subject,
			)
			.await
			.map_err(Error::from);
		let saved = authority.record_refusal(outside, result).await?;
		if name == aidash_domain::external_agent::CLAUDE_API_KEY_SECRET
			&& let Err(error) =
				crate::apps::execution::repositories::external_agent_profiles::api_key_changed(
					outside,
					&self.runtime.store,
					&tenant,
				)
				.await
		{
			// The hold checks its secret again within a minute anyway.
			tracing::warn!(%tenant, %name, %error, "failed to announce a new External Agent API key");
		}
		Ok(saved)
	}
	pub async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		name: String,
		input: Revision,
	) -> Result<Metadata> {
		let service = self.service()?;
		let action = change_action(input.owner);
		self.authorize(outside, &actor, &tenant, &name, &[action])
			.await?;
		let subject = self.subject(&actor, &tenant)?.subject.clone();
		let authority = self.authority(&actor, &tenant, &name, action)?;
		let result = authorized_service(&self.runtime.store, &service, &authority)
			.delete_owned(
				outside,
				&tenant,
				input.owner.subject(&subject),
				&name,
				input.expected_revision,
				&subject,
			)
			.await
			.map_err(Error::from);
		authority.record_refusal(outside, result).await
	}
}
