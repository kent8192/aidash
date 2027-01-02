//! Tenant-level append-only audit trail (`contracts.md` #2).
//!
//! Administrative actions on dependency policies, exceptions, and custom images are recorded
//! here inside the same transaction as the state change. Run-level facts go to `run_activities`
//! (`RunActivityKind::Environment`), never to both tables.

use crate::ids::{IdentityId, TenantId, WorkspaceId};
use crate::run_activity::{HarnessKind, names_credentials};
use crate::text::text_enum;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// Maximum serialized JSON byte size for `target` + `details` combined (16 KiB).
pub const MAX_AUDIT_PAYLOAD_BYTES: usize = 16 * 1024;

text_enum! {
	pub enum AuditAction {
		PolicyUpdated => "dependency_policy.updated",
		PolicyImported => "dependency_policy.imported",
		ExceptionGranted => "dependency_exception.granted",
		ExceptionRevoked => "dependency_exception.revoked",
		DependencyDecision => "dependency.decision",
		ImageRegistered => "image.registered",
		ImageImported => "image.imported",
		ImageRejected => "image.rejected",
		ImageInspected => "image.inspected",
		ImageApproved => "image.approved",
		ImageApprovalWithdrawn => "image.approval_withdrawn",
		ImageRemoved => "image.removed",
		ImageBytesDeleted => "image.bytes_deleted",
		ImageRetired => "image.retired",
		ImageRevoked => "image.revoked",
		ImageReinstated => "image.reinstated",
	}
}

/// Who performed an audited Tenant action (`contracts.md` #2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuditActor {
	Person {
		identity_id: IdentityId,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		name: Option<String>,
	},
	Configurator {
		identity_id: IdentityId,
		session_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		name: Option<String>,
	},
	Operator {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		name: Option<String>,
	},
	System {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		name: Option<String>,
	},
}

/// One immutable entry in `tenant_audit_events`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditEvent {
	pub id: Uuid,
	pub tenant_id: TenantId,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub about_workspace_id: Option<WorkspaceId>,
	pub actor: AuditActor,
	pub action: AuditAction,
	pub target: Value,
	pub details: Map<String, Value>,
	pub recorded_at: DateTime<Utc>,
}

impl AuditEvent {
	/// Validate and construct a new audit event, refusing credential references and payloads
	/// larger than 16 KiB (`UI25`).
	pub fn record(
		tenant_id: TenantId,
		about_workspace_id: Option<WorkspaceId>,
		actor: AuditActor,
		action: AuditAction,
		target: Value,
		details: Map<String, Value>,
		recorded_at: DateTime<Utc>,
	) -> Result<Self> {
		if !target.is_object() {
			return Err(Error::Invalid("Audit target must be a JSON object".into()));
		}
		let details_value = Value::Object(details.clone());
		for harness in [HarnessKind::InternalModel, HarnessKind::ClaudeCode] {
			if names_credentials(&target, harness) || names_credentials(&details_value, harness) {
				return Err(Error::Invalid(
					"Audit event cannot name credential paths or secret profiles".into(),
				));
			}
		}
		let target_bytes = serde_json::to_vec(&target)?;
		let details_bytes = serde_json::to_vec(&details_value)?;
		if target_bytes.len().saturating_add(details_bytes.len()) > MAX_AUDIT_PAYLOAD_BYTES {
			return Err(Error::Invalid(format!(
				"Audit payload exceeds {MAX_AUDIT_PAYLOAD_BYTES} bytes"
			)));
		}
		Ok(Self {
			id: Uuid::now_v7(),
			tenant_id,
			about_workspace_id,
			actor,
			action,
			target,
			details,
			recorded_at,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn audit_event_refuses_credentials_and_oversized_payloads() {
		let tenant = TenantId::from(Uuid::new_v4());
		let actor = AuditActor::System {
			name: Some("refresher".into()),
		};
		let now = Utc::now();

		// Valid event succeeds.
		let ok = AuditEvent::record(
			tenant,
			None,
			actor.clone(),
			AuditAction::ImageRegistered,
			json!({"image_id": Uuid::new_v4(), "name": "py-3.13"}),
			Map::from_iter([("is_public".into(), json!(true))]),
			now,
		);
		assert!(ok.is_ok());

		// Credential path in target or details is refused.
		let bad_cred = AuditEvent::record(
			tenant,
			None,
			actor.clone(),
			AuditAction::ImageRegistered,
			json!({"path": "/run/secrets/token"}),
			Map::new(),
			now,
		);
		assert!(bad_cred.is_err());

		let bad_profile = AuditEvent::record(
			tenant,
			None,
			actor.clone(),
			AuditAction::PolicyUpdated,
			json!({"kind": "dependency_policy"}),
			Map::from_iter([("note".into(), json!("read /profile/auth.json"))]),
			now,
		);
		assert!(bad_profile.is_err());

		// Oversized payload (> 16 KiB) is refused.
		let huge = "x".repeat(MAX_AUDIT_PAYLOAD_BYTES + 1);
		let bad_size = AuditEvent::record(
			tenant,
			None,
			actor,
			AuditAction::PolicyUpdated,
			json!({"kind": "dependency_policy"}),
			Map::from_iter([("blob".into(), json!(huge))]),
			now,
		);
		assert!(bad_size.is_err());
	}
}
