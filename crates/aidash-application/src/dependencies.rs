//! Tenant dependency policy updates and scoped exceptions (ADR 0295 PO11-PO22).

use crate::tenants::TenantState;
use crate::{Error, Result};
use aidash_domain::ForbiddenReason;
use aidash_domain::audit::{AuditAction, AuditActor, AuditEvent};
use aidash_domain::dependency_policy::{Approver, NewPolicyException, Policy, PolicyException};
use aidash_domain::ids::IdentityId;
use chrono::{DateTime, Utc};
use serde_json::{Map, json};
use uuid::Uuid;

impl TenantState {
	/// Replace the Tenant's typed dependency policy with optimistic concurrency (`expected_revision`).
	pub fn set_dependency_policy(
		&mut self,
		person: IdentityId,
		expected_revision: i64,
		policy: Policy,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<i64> {
		self.set_dependency_policy_with_action(
			person,
			expected_revision,
			policy,
			actor,
			AuditAction::PolicyUpdated,
			now,
		)
	}

	/// Parse, validate, and store a Tenant dependency policy from TOML.
	pub fn import_dependency_policy_toml(
		&mut self,
		person: IdentityId,
		expected_revision: i64,
		toml_text: &str,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<i64> {
		let policy = Policy::parse(toml_text)?;
		self.set_dependency_policy_with_action(
			person,
			expected_revision,
			policy,
			actor,
			AuditAction::PolicyImported,
			now,
		)
	}

	fn set_dependency_policy_with_action(
		&mut self,
		person: IdentityId,
		expected_revision: i64,
		policy: Policy,
		actor: AuditActor,
		action: AuditAction,
		now: DateTime<Utc>,
	) -> Result<i64> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		if self.registry.dependencies.revision != expected_revision {
			return Err(Error::Conflict(format!(
				"Dependency policy revision mismatch: expected {expected_revision}, current {}",
				self.registry.dependencies.revision
			)));
		}
		policy.validate()?;
		let next_revision = self.registry.dependencies.revision + 1;
		self.registry.dependencies.tenant = policy.clone();
		self.registry.dependencies.revision = next_revision;
		let event = AuditEvent::record(
			self.tenant.id,
			None,
			actor,
			action,
			json!({ "kind": "dependency_policy", "tenant_id": self.tenant.id }),
			Map::from_iter([
				("revision".into(), json!(next_revision)),
				(
					"inspect_before_install".into(),
					json!(policy.inspect_before_install),
				),
				(
					"require_known_licenses".into(),
					json!(policy.require_known_licenses),
				),
			]),
			now,
		)?;
		self.audit(event);
		Ok(next_revision)
	}

	/// Grant a scoped, time-limited dependency policy exception as a Tenant administrator.
	/// Refuses rules marked `mandatory` by the Deployment (`PO19`).
	pub fn grant_dependency_exception(
		&mut self,
		person: IdentityId,
		new: NewPolicyException,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<Uuid> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		if self.registry.dependencies.is_mandatory_rule(&new.rule) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::MandatoryRule));
		}
		if let Some(workspaces) = &new.scope.workspaces {
			for ws in workspaces {
				self.workspace(*ws)?;
			}
		}
		let id = Uuid::now_v7();
		let exception = PolicyException::create(
			id,
			new,
			Approver::Person {
				identity_id: person,
			},
			now,
		)?;
		let about_workspace = exception
			.scope
			.workspaces
			.as_ref()
			.filter(|ws| ws.len() == 1)
			.and_then(|ws| ws.iter().next().copied());
		let event = AuditEvent::record(
			self.tenant.id,
			about_workspace,
			actor,
			AuditAction::ExceptionGranted,
			json!({ "kind": "policy_exception", "id": id, "subject": exception.scope.subject }),
			Map::from_iter([
				("rule".into(), json!(exception.rule.stable_id())),
				("reason".into(), json!(exception.reason)),
				("expires_at".into(), json!(exception.expires_at)),
			]),
			now,
		)?;
		self.registry.dependencies.exceptions.insert(id, exception);
		self.audit(event);
		Ok(id)
	}

	/// Revoke an active dependency policy exception.
	pub fn revoke_dependency_exception(
		&mut self,
		person: IdentityId,
		id: Uuid,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		let exception = self
			.registry
			.dependencies
			.exceptions
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Policy exception".into()))?;
		if matches!(exception.approved_by, Approver::Deployment { .. }) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::MandatoryRule));
		}
		let rule_id = exception.rule.stable_id();
		let about_workspace = exception
			.scope
			.workspaces
			.as_ref()
			.filter(|ws| ws.len() == 1)
			.and_then(|ws| ws.iter().next().copied());
		exception.revoke(
			Approver::Person {
				identity_id: person,
			},
			now,
		)?;
		let event = AuditEvent::record(
			self.tenant.id,
			about_workspace,
			actor,
			AuditAction::ExceptionRevoked,
			json!({ "kind": "policy_exception", "id": id }),
			Map::from_iter([("rule".into(), json!(rule_id))]),
			now,
		)?;
		self.audit(event);
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use crate::tenants::TenantState;
	use crate::test_support::shared_tenant;
	use aidash_domain::ForbiddenReason;
	use aidash_domain::audit::AuditActor;
	use aidash_domain::dependency_policy::{
		DeploymentPolicy, ExceptionScope, ExceptionTarget, NewPolicyException, Policy, Rule,
		Severity, Subject,
	};
	use chrono::{Duration, Utc};
	use std::collections::BTreeSet;
	use uuid::Uuid;

	#[test]
	fn revision_conflict_and_mandatory_exception_refusal_are_enforced() {
		let now = Utc::now();
		let owner = Uuid::new_v4().into();
		let mut state = TenantState::new(shared_tenant(Uuid::new_v4().into(), owner));
		let license_rule = Rule::License {
			id: "GPL-3.0-only".into(),
		};
		state.registry.dependencies.deployment = DeploymentPolicy {
			rules: Policy {
				banned_licenses: BTreeSet::from(["GPL-3.0-only".into()]),
				..Policy::default()
			},
			mandatory: BTreeSet::from([license_rule.clone()]),
			custom_images: true,
		};
		let actor = AuditActor::Person {
			identity_id: owner,
			name: None,
		};

		// Wrong revision gives Conflict.
		assert!(matches!(
			state.set_dependency_policy(owner, 99, Policy::default(), actor.clone(), now),
			Err(crate::Error::Conflict(_))
		));
		// Correct revision bumps to 1 and writes audit event.
		let rev = state
			.set_dependency_policy(
				owner,
				0,
				Policy {
					require_known_licenses: true,
					..Policy::default()
				},
				actor.clone(),
				now,
			)
			.unwrap();
		assert_eq!(rev, 1);
		assert_eq!(state.audit.len(), 1);

		// Waiving a mandatory rule is refused with MandatoryRule.
		let err = state
			.grant_dependency_exception(
				owner,
				NewPolicyException {
					rule: license_rule,
					scope: ExceptionScope {
						workspaces: None,
						subject: Subject::CustomImage,
						target: ExceptionTarget::Digest {
							sha256: format!("sha256:{}", "a".repeat(64)),
						},
					},
					reason: "need it".into(),
					expires_at: now + Duration::days(7),
				},
				actor.clone(),
				now,
			)
			.unwrap_err();
		assert!(matches!(
			err,
			crate::Error::ForbiddenBecause(ForbiddenReason::MandatoryRule)
		));

		// Non-mandatory rule can be granted and revoked, with audit trail.
		let ex_id = state
			.grant_dependency_exception(
				owner,
				NewPolicyException {
					rule: Rule::Severity {
						severity: Severity::High,
					},
					scope: ExceptionScope {
						workspaces: None,
						subject: Subject::AgentPlugin,
						target: ExceptionTarget::Digest {
							sha256: "b".repeat(64),
						},
					},
					reason: "mitigated".into(),
					expires_at: now + Duration::days(14),
				},
				actor.clone(),
				now,
			)
			.unwrap();
		state
			.revoke_dependency_exception(owner, ex_id, actor, now + Duration::hours(1))
			.unwrap();
		assert!(
			state.registry.dependencies.exceptions[&ex_id]
				.revoked_at
				.is_some()
		);
		assert_eq!(state.audit.len(), 3);
	}
}
