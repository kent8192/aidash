//! Time zones of the signed-in person and of their Tenant (#1867).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The signed-in person's time zones in one Tenant.
#[derive(Serialize, JsonSchema)]
pub(crate) struct TimeZones {
	/// The person's own IANA zone; absent until one is recorded.
	pub(crate) own: Option<String>,
	/// The Tenant's default zone; UTC when nobody has set it.
	pub(crate) tenant_default: String,
	/// The person's own zone, else the Tenant's default.
	pub(crate) effective: String,
}

/// A change to the signed-in person's own zone.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimeZoneChange {
	/// An IANA zone name, such as `Asia/Tokyo`.
	pub(crate) time_zone: String,
	/// Record the zone only when the person has none yet: the browser sends
	/// its own zone this way at sign-in, without overriding a chosen one.
	#[serde(default)]
	pub(crate) if_unset: bool,
}

/// A Tenant Administrator's change to the Tenant's default zone.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TenantTimeZoneUpdate {
	/// An IANA zone name, such as `Asia/Tokyo`.
	pub(crate) time_zone: String,
}

/// The Tenant's default zone after a change.
#[derive(Serialize, JsonSchema)]
pub(crate) struct TenantTimeZone {
	pub(crate) name: String,
	pub(crate) time_zone: String,
}
