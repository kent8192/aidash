//! Saved Site Sign-ins of the Agent Browser (ADR 0164): a person's own list and
//! deletion, a Tenant Administrator's deletion without a view, and the removal
//! of a person's sign-ins when they leave the Tenant.
use crate::{
	Error, Result,
	authorization::{access::NativeAccess, identity::Actor},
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
	/// The caller as a person of the Tenant, like a person's own connections.
	async fn person(&self, actor: &Actor, tenant: &str) -> Result<(String, NativeAccess)> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		if identity.tenant != tenant {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let access = NativeAccess::begin(&self.runtime.store, identity).await?;
		if access
			.snapshot
			.bundle
			.subjects
			.get(&identity.subject)
			.is_none_or(|s| s.kind != aidash_domain::policy::SubjectKind::User)
		{
			return access
				.finish(Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				)))
				.await;
		}
		Ok((identity.subject.clone(), access))
	}
	/// A Tenant Administrator: the permission to force-disconnect another
	/// person's connections covers deleting their sign-ins (ADR 0164).
	async fn administrator(&self, actor: &Actor, tenant: &str) -> Result<NativeAccess> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		if identity.tenant != tenant {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let mut access = NativeAccess::begin(&self.runtime.store, identity).await?;
		let resource = access.resource("connection", "site-signins", serde_json::json!({}));
		if !access
			.decide(
				&resource,
				aidash_domain::identity::tenant_administration::CONNECTION_ADMINISTER,
			)
			.await?
		{
			return access
				.finish(Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				)))
				.await;
		}
		Ok(access)
	}
	/// The caller's sites, never a value.
	pub(crate) async fn mine(&self, actor: Actor, tenant: String) -> Result<Vec<Summary>> {
		let (subject, access) = self.person(&actor, &tenant).await?;
		let result = self.service()?.list(&tenant, &subject).await;
		access.finish(result.map_err(Into::into)).await
	}
	pub(crate) async fn delete_mine(
		&self,
		actor: Actor,
		tenant: String,
		domain: String,
	) -> Result<Deletion> {
		let (subject, access) = self.person(&actor, &tenant).await?;
		let result = self
			.service()?
			.delete_domain(&tenant, &subject, &domain)
			.await;
		access.finish(result.map_err(Into::into)).await
	}
	/// Deletes one person's sign-ins, or everyone's when `subject` is `None`.
	pub(crate) async fn administer(
		&self,
		actor: Actor,
		tenant: String,
		subject: Option<String>,
	) -> Result<Deletion> {
		let access = self.administrator(&actor, &tenant).await?;
		let service = self.service()?;
		let result = match subject {
			Some(subject) => service.delete_person(&tenant, &subject).await,
			None => service.delete_tenant(&tenant).await,
		};
		access.finish(result.map_err(Into::into)).await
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
