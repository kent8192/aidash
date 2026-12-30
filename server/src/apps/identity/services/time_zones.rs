//! Time zones of the signed-in person and of their Tenant (#1867). A person
//! keeps one zone across Tenants; each Tenant has a default for people who
//! have none.
use crate::apps::identity::models::{AdministrationActor, AdministrationEvent};
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::repositories::time_zones as stored;
use crate::apps::identity::serializers::time_zones::{
	TenantTimeZone, TenantTimeZoneUpdate, TimeZoneChange, TimeZones,
};
use crate::authorization::{access::Access, identity::Actor, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_domain::ForbiddenReason;
use aidash_domain::identity::tenancy::TENANT_UPDATE;
use aidash_domain::identity::time_zones::{self, TimeZoneName};
use aidash_domain::policy::Resource;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::injectable;
use serde_json::json;
use uuid::Uuid;

#[derive(Clone)]
pub struct TimeZoneSettings {
	pub runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> TimeZoneSettings {
	TimeZoneSettings { runtime }
}

/// The person behind a browser session of the Tenant the route names. A
/// Subject Credential has no person, so it has no zone of its own.
fn browser_person(actor: Actor, tenant: &str) -> Result<(SubjectIdentity, Uuid)> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	};
	if identity.tenant != tenant {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	let person = identity
		.http_session
		.as_ref()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))?
		.identity_id;
	Ok((identity, person))
}

async fn view(tx: &mut dyn TransactionExecutor, tenant: &str, person: Uuid) -> Result<TimeZones> {
	let own = stored::person(tx, person).await?;
	let tenant_stored = stored::tenant(tx, tenant).await?;
	Ok(TimeZones {
		tenant_default: time_zones::tenant_default(tenant_stored.as_deref()).to_owned(),
		effective: time_zones::effective(own.as_deref(), tenant_stored.as_deref()).to_owned(),
		own,
	})
}

impl TimeZoneSettings {
	/// The person's zones, after recording `change` if one is given. The first
	/// zone recorded for a person also goes to the route's Tenant when they
	/// created it and nobody has set its default, such as the Personal Tenant
	/// made at their first sign-in. A later change never touches a Tenant.
	pub(crate) async fn mine(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		tenant: String,
		change: Option<TimeZoneChange>,
	) -> Result<TimeZones> {
		let zone = change
			.as_ref()
			.map(|change| TimeZoneName::parse(&change.time_zone))
			.transpose()?;
		let (identity, person) = browser_person(actor, &tenant)?;
		Access::scoped(outside, &self.runtime.store, &identity, async |access| {
			let tx = access.tx.as_mut();
			if let (Some(change), Some(zone)) = (&change, &zone)
				&& stored::set_person(tx, person, zone, change.if_unset).await?
			{
				stored::adopt_creator_zone(tx, &tenant, person, zone).await?;
			}
			view(tx, &tenant, person).await
		})
		.await
	}

	/// Sets the Tenant's default zone under `tenant.update`, through a browser
	/// Mapping, as a Tenant label is changed.
	pub(crate) async fn set_tenant_default(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		input: TenantTimeZoneUpdate,
	) -> Result<TenantTimeZone> {
		let zone = TimeZoneName::parse(&input.time_zone)?;
		aidash_domain::policy::identifier(&tenant)?;
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		};
		let (actor_identity, mapping) = super::configurator::mapping(&identity, origin.as_ref())
			.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))?;
		if identity.tenant != tenant {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let home = self.runtime.tenant_home(outside, &tenant).await?;
		let exclusive = !home.store.cells.is_directory();
		Access::scoped_exclusive_mode(outside, &home.store, &identity, exclusive, async |access| {
			let resource = Resource {
				tenant: tenant.clone(),
				kind: "tenant".into(),
				id: tenant.clone(),
				attributes: json!({}),
			};
			access.require(&resource, TENANT_UPDATE).await?;
			let tx = access.tx.as_mut();
			if !home.store.cells.is_directory() {
				crate::database::cells::Cells::require_local_tenant_home(tx, &tenant).await?;
			}
			stored::set_tenant(tx, &tenant, &zone).await?;
			AdministrationActor::Identity {
				identity: actor_identity,
				mapping: Some(mapping),
			}
			.record(
				tx,
				AdministrationEvent {
					action: TENANT_UPDATE,
					identity: None,
					registration: None,
					mapping: None,
					tenant: Some(&tenant),
					subject: None,
					invitation: None,
				},
			)
			.await
		})
		.await?;
		Ok(TenantTimeZone {
			name: tenant,
			time_zone: zone.into_string(),
		})
	}
}
