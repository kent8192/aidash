//! Tenant Data Protection settings and a conservative impact preview.
use aidash_domain::data_protection::{DataProtection, Level};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "TenantDataProtectionSettings")]
pub struct Settings {
	pub revision: u64,
	pub policy: DataProtection,
	pub effective: DataProtection,
	pub deployment_floor: Level,
	pub deployment_forbids_plan_connections: bool,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "DataProtectionImpact")]
pub struct Impact {
	pub effective: DataProtection,
	pub agents: Vec<Affected>,
	pub catalog_approvals: Vec<Affected>,
	pub destinations: Vec<Affected>,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "DataProtectionAffected")]
pub struct Affected {
	pub id: String,
	pub version: Option<String>,
	pub reason: String,
}

/// Existing clients may still replace the whole policy without a revision.
#[derive(Debug, JsonSchema)]
#[schemars(rename = "TenantDataProtectionUpdate")]
pub struct Update {
	#[serde(default)]
	pub expected_revision: Option<u64>,
	#[serde(flatten)]
	pub policy: DataProtection,
}
/// Serde ignores `deny_unknown_fields` on a flattened struct, so a derived
/// implementation would accept a removed or misspelled policy field. Take
/// `expected_revision` out first and let `DataProtection` refuse the rest.
impl<'de> Deserialize<'de> for Update {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		use serde::de::Error;
		let mut fields = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
		let expected_revision = match fields.remove("expected_revision") {
			None => None,
			Some(value) => serde_json::from_value(value).map_err(D::Error::custom)?,
		};
		let policy =
			serde_json::from_value(serde_json::Value::Object(fields)).map_err(D::Error::custom)?;
		Ok(Self {
			expected_revision,
			policy,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::Update;
	use serde_json::json;

	#[test]
	fn an_update_refuses_unknown_policy_fields_and_keeps_its_revision() {
		let update: Update =
			serde_json::from_value(json!({"expected_revision":3,"level":"zero_data_retention"}))
				.unwrap();
		assert_eq!(update.expected_revision, Some(3));
		assert!(
			serde_json::from_value::<Update>(
				json!({"level":"zero_data_retention","model_call_zdr":false})
			)
			.is_err()
		);
		assert!(
			serde_json::from_value::<Update>(json!({"expected_revision":null}))
				.unwrap()
				.expected_revision
				.is_none()
		);
	}
}
