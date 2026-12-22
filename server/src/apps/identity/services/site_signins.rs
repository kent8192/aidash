//! Saved Site Sign-ins of the Agent Browser (ADR 0164): a person's own list and
//! deletion, a Tenant Administrator's deletion without a view, and the removal
//! of a person's sign-ins when they leave the Tenant.
use super::{
	super::repositories::site_signins::{AuthorizedRepository, NativeRepository},
	secret_authority::{Authority, Check, still_a_person, still_allowed},
};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use aidash_application::{
	site_signins::{Deletion, Service, Summary},
	tenancy::TenancyScope,
};
use reinhardt::injectable;
use std::sync::Arc;

#[derive(Clone)]
pub struct SiteSignins {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> SiteSignins {
	SiteSignins { runtime }
}
impl SiteSignins {
	fn service(&self) -> Result<&Arc<Service>> {
		self.runtime.store.site_signins.as_ref().ok_or_else(|| {
			Error::NotFound("Saved Site Sign-ins are unavailable on this Deployment".into())
		})
	}
	/// The configured service for one person's deletion, and the authority it
	/// must still have when it destroys the first value.
	fn authorized_service(&self, actor: &Actor, check: Check) -> Result<(Service, Authority)> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden);
		};
		let store = &self.runtime.store;
		let authority = Authority::new(store, identity, check);
		let service = self.service()?;
		Ok((
			Service {
				repository: Arc::new(AuthorizedRepository {
					native: NativeRepository {
						pool: store.control_pool.clone(),
					},
					authority: authority.clone(),
				}),
				store: service.store.clone(),
				reader: service.reader.clone(),
			},
			authority,
		))
	}
	/// The caller as a person of the Tenant, like a person's own connections.
	async fn person(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
	) -> Result<String> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden);
		};
		if identity.tenant != tenant {
			return Err(Error::Forbidden);
		}
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			if access
				.snapshot
				.bundle
				.subjects
				.get(&identity.subject)
				.is_none_or(|s| s.kind != aidash_domain::policy::SubjectKind::User)
			{
				return Err(Error::Forbidden);
			}
			Ok(identity.subject.clone())
		})
		.await
	}
	/// A Tenant Administrator: the permission to force-disconnect another
	/// person's connections covers deleting their sign-ins (ADR 0164).
	async fn administrator(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: &Actor,
		tenant: &str,
	) -> Result<()> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden);
		};
		if identity.tenant != tenant {
			return Err(Error::Forbidden);
		}
		Access::scoped(outside, &self.runtime.store, identity, async |access| {
			let resource = access.resource("connection", "site-signins", serde_json::json!({}));
			if !access
				.decide(
					&resource,
					aidash_domain::identity::tenant_administration::CONNECTION_ADMINISTER,
				)
				.await?
			{
				return Err(Error::Forbidden);
			}
			Ok(())
		})
		.await
	}
	/// The caller's sites, never a value.
	pub(crate) async fn mine(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
	) -> Result<Vec<Summary>> {
		let subject = self.person(outside, &actor, &tenant).await?;
		self.service()?
			.list(&tenant, &subject)
			.await
			.map_err(Into::into)
	}
	pub(crate) async fn delete_mine(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		domain: String,
	) -> Result<Deletion> {
		let subject = self.person(outside, &actor, &tenant).await?;
		let (service, authority) = self.authorized_service(&actor, still_a_person())?;
		let result = service
			.delete_domain(&tenant, &subject, &domain)
			.await
			.map_err(Error::from);
		authority.record_refusal(outside, result).await
	}
	/// Deletes one person's sign-ins, or everyone's when `subject` is `None`.
	pub(crate) async fn administer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		subject: Option<String>,
	) -> Result<Deletion> {
		self.administrator(outside, &actor, &tenant).await?;
		let (service, authority) = self.authorized_service(
			&actor,
			still_allowed(
				"connection",
				"site-signins",
				serde_json::json!({}),
				aidash_domain::identity::tenant_administration::CONNECTION_ADMINISTER,
			),
		)?;
		let result = match subject {
			Some(subject) => service.delete_person(&tenant, &subject).await,
			None => service.delete_tenant(&tenant).await,
		}
		.map_err(Error::from);
		authority.record_refusal(outside, result).await
	}
}

/// Deletes a person's Saved Site Sign-ins once they have no enabled Mapping
/// left in the Tenant: they left it or an administrator disabled their
/// Mapping. Runs after the Mapping change commits, like the retirement of
/// their connections. A Run of the person that ends later could save one
/// again, which the next removal or the Tenant's purge deletes.
pub(crate) async fn retire_unmapped(f: &Federation, tenant: &str, subject: &str) -> Result<()> {
	use super::super::models::DashboardMapping;
	use reinhardt::db::orm::Model;
	let Some(service) = &f.store.site_signins else {
		return Ok(());
	};
	let mapped = f
		.store
		.control_pool
		.atomic(&TenancyScope::tenant(tenant)?, async |tx| {
			Ok(DashboardMapping::objects()
				.filter(DashboardMapping::field_tenant().eq(tenant))
				.filter(DashboardMapping::field_subject().eq(subject))
				.filter(DashboardMapping::field_enabled().eq(true))
				.all_with_db(tx)
				.await?
				.len())
		})
		.await?;
	if mapped == 0 {
		service.delete_person(tenant, subject).await?;
	}
	Ok(())
}
