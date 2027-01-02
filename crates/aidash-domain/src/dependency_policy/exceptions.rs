//! Scoped, expiring, audited dependency policy exceptions (ADR 0295).

use super::{
	Evidence, Finding, FindingReason, Rule, Subject, normalize_ecosystem, normalize_package_name,
	normalize_source,
};
use crate::ids::{IdentityId, WorkspaceId};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Maximum lifetime of a dependency policy exception (90 days).
pub const MAX_EXCEPTION_DAYS: i64 = 90;
/// Maximum character length of an exception's justification.
pub const MAX_REASON_CHARS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Approver {
	Person { identity_id: IdentityId },
	Deployment { name: String },
}

impl Approver {
	pub fn validate(&self) -> Result<()> {
		match self {
			Self::Person { .. } => Ok(()),
			Self::Deployment { name } => {
				if name.trim().is_empty() || name.chars().count() > 200 {
					return Err(Error::Invalid(
						"Deployment approver name must be 1 to 200 characters".into(),
					));
				}
				Ok(())
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExceptionTarget {
	Digest {
		sha256: String,
	},
	Package {
		ecosystem: String,
		name: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		version: Option<String>,
	},
	Source {
		url: String,
	},
}

impl ExceptionTarget {
	pub fn validate(&self) -> Result<()> {
		match self {
			Self::Digest { sha256 } => {
				if sha256.trim().is_empty() || sha256.trim() != sha256 {
					return Err(Error::Invalid("Exception digest must be non-empty".into()));
				}
				Ok(())
			}
			Self::Package {
				ecosystem,
				name,
				version,
			} => {
				if ecosystem.trim().is_empty()
					|| name.trim().is_empty()
					|| version.as_ref().is_some_and(|v| v.trim().is_empty())
				{
					return Err(Error::Invalid(
						"Package exception target requires ecosystem and name".into(),
					));
				}
				Ok(())
			}
			Self::Source { url } => {
				let normalized = normalize_source(url)?;
				if normalized != *url {
					return Err(Error::Invalid(format!(
						"Source exception target must be canonical https://host[:port]: expected {normalized}"
					)));
				}
				Ok(())
			}
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExceptionScope {
	/// `None` applies to every Workspace of the Tenant.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub workspaces: Option<BTreeSet<WorkspaceId>>,
	pub subject: Subject,
	pub target: ExceptionTarget,
}

impl ExceptionScope {
	pub fn validate(&self) -> Result<()> {
		if let Some(ws) = &self.workspaces
			&& ws.is_empty()
		{
			return Err(Error::Invalid(
				"Exception workspace scope must be omitted (all) or non-empty".into(),
			));
		}
		self.target.validate()
	}

	pub fn covers_workspace(&self, workspace: Option<WorkspaceId>) -> bool {
		match (&self.workspaces, workspace) {
			(None, _) => true,
			(Some(allowed), Some(ws)) => allowed.contains(&ws),
			(Some(_), None) => false,
		}
	}

	pub fn matches_target(&self, evidence: &Evidence, finding: &Finding) -> bool {
		match &self.target {
			ExceptionTarget::Digest { sha256 } => evidence.sha256 == *sha256,
			ExceptionTarget::Package {
				ecosystem,
				name,
				version,
			} => {
				let Some(idx) = finding.package_index else {
					return false;
				};
				let Some(comp) = evidence.inventory.components.get(idx) else {
					return false;
				};
				normalize_ecosystem(&comp.ecosystem) == normalize_ecosystem(ecosystem)
					&& normalize_package_name(&comp.ecosystem, &comp.name)
						== normalize_package_name(ecosystem, name)
					&& version.as_ref().is_none_or(|v| *v == comp.version)
			}
			ExceptionTarget::Source { url } => match &finding.reason {
				FindingReason::SourceNotAllowed { source } => {
					normalize_source(source).ok().as_deref() == Some(url.as_str())
				}
				_ => {
					finding
						.package_index
						.and_then(|idx| evidence.inventory.components.get(idx))
						.and_then(|c| c.source.as_deref())
						.and_then(|s| normalize_source(s).ok())
						.as_deref() == Some(url.as_str())
				}
			},
		}
	}
}

/// Request payload to create a new exception.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewPolicyException {
	pub rule: Rule,
	pub scope: ExceptionScope,
	pub reason: String,
	pub expires_at: DateTime<Utc>,
}

/// Durable exception granting a scoped, time-limited waiver for one policy rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyException {
	pub id: Uuid,
	pub rule: Rule,
	pub scope: ExceptionScope,
	pub reason: String,
	pub approved_by: Approver,
	pub approved_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub revoked_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub revoked_by: Option<Approver>,
}

impl PolicyException {
	pub fn create(
		id: Uuid,
		new: NewPolicyException,
		approved_by: Approver,
		now: DateTime<Utc>,
	) -> Result<Self> {
		if matches!(new.rule, Rule::InspectBeforeInstall) {
			return Err(Error::Invalid(
				"inspect_before_install cannot be waived by an exception".into(),
			));
		}
		new.rule.validate()?;
		new.scope.validate()?;
		approved_by.validate()?;
		let reason = new.reason.trim();
		if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
			return Err(Error::Invalid(format!(
				"Exception reason must be 1 to {MAX_REASON_CHARS} characters"
			)));
		}
		if new.expires_at <= now {
			return Err(Error::Invalid(
				"Exception expiration must be in the future".into(),
			));
		}
		let max_expiry = now + Duration::days(MAX_EXCEPTION_DAYS);
		if new.expires_at > max_expiry {
			return Err(Error::Invalid(format!(
				"Exception lifetime cannot exceed {MAX_EXCEPTION_DAYS} days"
			)));
		}
		Ok(Self {
			id,
			rule: new.rule,
			scope: new.scope,
			reason: reason.to_owned(),
			approved_by,
			approved_at: now,
			expires_at: new.expires_at,
			revoked_at: None,
			revoked_by: None,
		})
	}

	pub fn is_live(&self, now: DateTime<Utc>) -> bool {
		self.revoked_at.is_none() && self.approved_at <= now && now < self.expires_at
	}

	pub fn revoke(&mut self, by: Approver, now: DateTime<Utc>) -> Result<()> {
		by.validate()?;
		if self.revoked_at.is_some() {
			return Ok(());
		}
		self.revoked_at = Some(now);
		self.revoked_by = Some(by);
		Ok(())
	}
}
