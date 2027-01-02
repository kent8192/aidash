//! HTTP handlers for Tenant dependency policies, TOML import/export, and scoped exceptions (ADR 0295 PO11-PO22).

use super::*;
use aidash_application::ports::TenantRepository as _;
use aidash_domain::{
	TenantId,
	audit::AuditActor,
	dependency_policy::{DeploymentPolicy, NewPolicyException, Policy, PolicyException},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize)]
struct DependencyPolicyView {
	revision: i64,
	deployment: DeploymentPolicy,
	tenant: Policy,
	effective: Policy,
	mandatory: Vec<String>,
	exceptions: Vec<PolicyException>,
}

#[derive(Serialize)]
struct DependencyPolicyToml {
	toml: String,
	revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateDependencyPolicy {
	expected_revision: i64,
	policy: Policy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportDependencyPolicyToml {
	expected_revision: i64,
	toml: String,
}

async fn read_view(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
) -> Result<DependencyPolicyView> {
	Ok(store
		.read_tenant(outside, tenant, move |state, _| {
			state.access(person)?.require_administrator(tenant)?;
			let deps = &state.registry.dependencies;
			let mut exceptions: Vec<PolicyException> = deps
				.exceptions
				.values()
				.filter(|e| e.revoked_at.is_none())
				.cloned()
				.collect();
			exceptions.sort_by_key(|b| std::cmp::Reverse(b.approved_at));
			let mut mandatory: Vec<String> = deps
				.deployment
				.mandatory
				.iter()
				.map(|rule| rule.stable_id())
				.collect();
			mandatory.sort();
			Ok(DependencyPolicyView {
				revision: deps.revision,
				deployment: deps.deployment.clone(),
				tenant: deps.tenant.clone(),
				effective: deps.effective(),
				mandatory,
				exceptions,
			})
		})
		.await?)
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match (req.method.as_str(), path) {
		("GET", ["dependency-policy"]) => {
			Reply::json(read_view(store, outside, person, tenant).await?)
		}
		("PUT", ["dependency-policy"]) => {
			let body: UpdateDependencyPolicy = serde_json::from_slice(&req.body)?;
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.set_dependency_policy(
						person,
						body.expected_revision,
						body.policy,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			store.settle_tenant(outside, tenant).await?;
			Reply::json(read_view(store, outside, person, tenant).await?)
		}
		("GET", ["dependency-policy", "toml"]) => {
			let effective = req
				.query
				.get("effective")
				.is_some_and(|v| v == "true" || v == "1");
			let (toml, revision) = store
				.read_tenant(outside, tenant, move |state, _| {
					state.access(person)?.require_administrator(tenant)?;
					let deps = &state.registry.dependencies;
					let exported = if effective {
						deps.effective().export()?
					} else {
						deps.tenant.export()?
					};
					Ok((exported, deps.revision))
				})
				.await?;
			Reply::json(DependencyPolicyToml { toml, revision })
		}
		("POST", ["dependency-policy", "toml"]) => {
			let body: ImportDependencyPolicyToml = serde_json::from_slice(&req.body)?;
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.import_dependency_policy_toml(
						person,
						body.expected_revision,
						&body.toml,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			store.settle_tenant(outside, tenant).await?;
			Reply::json(read_view(store, outside, person, tenant).await?)
		}
		("POST", ["dependency-policy", "exceptions"]) => {
			let body: NewPolicyException = serde_json::from_slice(&req.body)?;
			let created = store
				.transact_tenant(outside, tenant, move |state, now| {
					let id = state.grant_dependency_exception(
						person,
						body,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)?;
					state
						.registry
						.dependencies
						.exceptions
						.get(&id)
						.cloned()
						.ok_or_else(|| {
							aidash_application::Error::NotFound("Policy exception".into())
						})
				})
				.await?;
			store.settle_tenant(outside, tenant).await?;
			Reply::json(created)
		}
		("DELETE", ["dependency-policy", "exceptions", raw_id]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid exception ID".into()))?;
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.revoke_dependency_exception(
						person,
						id,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			store.settle_tenant(outside, tenant).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		_ => Err(absent()),
	}
}
