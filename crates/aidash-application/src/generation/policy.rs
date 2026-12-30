//! Policy admission and atomic history share the current caller authority.
use crate::tenancy::TenancyScope;
use crate::{
	Error, Result,
	ports::generation::policy::{GenerationPolicies, PolicySession},
	registry::DefinitionValidation,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	generation::policy::{Policy, Spec},
	identity::Principal,
	policy::{PolicyBundle, identifier},
	registry::AgentConfig,
};
use serde_json::json;

/// Generation Policies are Tenant settings: a Deployment Administrator has none (#484).
fn same_tenant(principal: &Principal, tenant: &str) -> Result<()> {
	match principal {
		Principal::Subject { tenant: caller, .. } if caller == tenant => Ok(()),
		Principal::Subject { .. } => Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope)),
		_ => Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed)),
	}
}
fn actor(principal: &Principal) -> &str {
	match principal {
		Principal::DeploymentAdministrator => "deployment_administrator",
		Principal::Subject { subject, .. } => subject,
	}
}

pub async fn set(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationPolicies,
	tenant: &str,
	id: &str,
	expected: i64,
	spec: &Spec,
	validation: &DefinitionValidation,
) -> Result<Policy> {
	same_tenant(repository.principal(), tenant)?;
	let actor = actor(repository.principal()).to_owned();
	let scope = TenancyScope::tenant(tenant)?;
	crate::ports::generation::policy::in_scope(
		repository,
		outside,
		&scope,
		true,
		move |session, _| {
			Box::pin(async move {
				if !session.decide(id, "generation.manage").await? {
					return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
				}
				write_in(session, tenant, id, expected, spec, &actor, validation).await
			})
		},
	)
	.await
}

pub async fn list(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationPolicies,
	tenant: &str,
) -> Result<Vec<Policy>> {
	// Discover IDs before opening the authority read transaction.
	let ids = repository.ids(outside, tenant).await?;
	same_tenant(repository.principal(), tenant)?;
	let scope = TenancyScope::tenant(tenant)?;
	crate::ports::generation::policy::in_scope(
		repository,
		outside,
		&scope,
		false,
		move |session, _| {
			Box::pin(async move {
				let mut result = vec![];
				for id in ids {
					if session.decide(&id, "generation.read").await? {
						result.push(session.load(tenant, &id, false).await?);
					}
				}
				Ok(result)
			})
		},
	)
	.await
}

pub fn validate(
	validation: &DefinitionValidation,
	spec: &Spec,
	bundle: &PolicyBundle,
) -> Result<AgentConfig> {
	if let Some(remote) = &spec.remote {
		remote.validate()?;
		if spec.embedding.is_some() && remote.embedding.is_some() {
			return Err(Error::Invalid(
				"select one owning node for each generation provider allowance".into(),
			));
		}
	}
	validation.validate_in(&spec.template, true)?;
	if spec.template.kind != "agent" {
		return Err(Error::Invalid(
			"generation template must define an agent".into(),
		));
	}
	if spec.embedding.as_ref().is_some_and(|c| {
		!(1..=1_000_000).contains(&c.call_budget)
			|| !(1..=c.call_budget).contains(&c.calls_per_agent)
	}) {
		return Err(Error::Invalid("invalid embedding call limits".into()));
	}
	let limits = &spec.limits;
	if limits.max_agents.is_some_and(|max| max < 1)
		|| limits
			.max_concurrent
			.is_some_and(|max| max < 1 || limits.max_agents.is_some_and(|agents| max > agents))
		|| limits.max_depth.is_some_and(|max| max < 1)
		|| limits.lifetime_seconds.is_some_and(|seconds| seconds < 1)
	{
		return Err(Error::Invalid("invalid generation limits".into()));
	}
	if !spec.permissions.attributes.is_object()
		|| spec.permissions.attributes.to_string().len() > 16_384
	{
		return Err(Error::Invalid(
			"generated attributes must be an object of at most 16 KiB".into(),
		));
	}
	for role in &spec.permissions.roles {
		if !bundle.roles.contains_key(role) {
			return Err(Error::Invalid("generated role does not exist".into()));
		}
	}
	for group in &spec.permissions.groups {
		if !bundle.groups.contains_key(group) {
			return Err(Error::Invalid("generated group does not exist".into()));
		}
	}
	let config: AgentConfig = serde_json::from_value(spec.template.config.clone())?;
	if config.knowledge_digest.is_some() {
		return Err(Error::Invalid(
			"private reference documents belong to a registered agent, not a generation template"
				.into(),
		));
	}
	Ok(config)
}

/// Private documents remain owned by their registered Agent, including when a
/// portable template resolves the Source through a current catalog approval.
pub fn validate_template_snapshot(
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
) -> Result<()> {
	snapshot.validate()?;
	for binding in snapshot
		.bindings
		.iter()
		.filter(|b| b.excluded_reason.is_none())
	{
		if binding.definition.kind == "source"
			&& binding.definition.config.get("schema_version").is_some()
		{
			let context: aidash_domain::registry::bindings::sources::NativeContext =
				serde_json::from_value(binding.definition.config.clone())?;
			if matches!(
				context.source,
				aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences { .. }
			) {
				return Err(Error::Invalid("private reference documents belong to a registered agent, not a generation template".into()));
			}
		}
	}
	Ok(())
}

async fn write_in(
	scope: &mut dyn PolicySession,
	tenant: &str,
	id: &str,
	expected: i64,
	spec: &Spec,
	actor: &str,
	validation: &DefinitionValidation,
) -> Result<Policy> {
	identifier(tenant)?;
	identifier(id)?;
	identifier(actor)?;
	if !(0..i64::MAX).contains(&expected) {
		return Err(Error::Invalid("invalid generation policy revision".into()));
	}
	let document = scope.bundle(tenant).await?;
	// Revocation must never prevent an otherwise unchanged policy from being
	// disabled. Re-enabling or editing still validates every live dependency.
	let disabling = if expected > 0 && !spec.enabled {
		let previous = scope.previous(tenant, id, expected).await?;
		previous
			.map(|mut previous| {
				previous["enabled"] = json!(false);
				previous == json!(spec)
			})
			.unwrap_or(false)
	} else {
		false
	};
	let mut spec = spec.clone();
	if !disabling {
		crate::registry::validation::check_registration_pins(&spec.template)?;
		crate::registry::apply_new_definition_defaults(&mut spec.template);
		let _cfg = validate(validation, &spec, &serde_json::from_value(document)?)?;
		// Every Agent generated from the template sends the secrets it names, so naming a
		// Tenant Secret here needs `secret.use` on it, as registering the Agent would (ADR 0051).
		// Activation clones the template unchanged and relies on this check.
		for name in aidash_domain::tenant_secrets::definition_secret_names(&spec.template) {
			if !scope.may_use_secret(&name).await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
		}
		let snapshot = scope.bindings(&spec.template).await?;
		validate_template_snapshot(&snapshot)?;
		let mut components: Vec<_> = snapshot
			.definitions
			.iter()
			.filter(|d| d.identity != snapshot.agent)
			.map(|d| (d.identity.local(), d.definition.kind.as_str()))
			.chain(
				spec.embedding
					.iter()
					.map(|c| (c.provider.clone(), "embedding")),
			)
			.collect();
		// Each approval stays locked, so take them in the order of their keys.
		components.sort_by_key(|(reference, _)| format!("{}:{}", reference.id, reference.version));
		for (reference, kind) in components {
			let metadata = scope.approved(tenant, &reference).await?;
			let entry: aidash_domain::registry::Entry =
				serde_json::from_value(metadata.ok_or_else(|| {
					Error::Invalid("generation components require tenant catalog approval".into())
				})?)?;
			if entry.kind != kind {
				return Err(Error::Invalid(format!(
					"generation component must be a {kind}"
				)));
			}
		}
	}
	let revision = scope.compare_and_set(tenant, id, expected, &spec).await?;
	let revision =
		revision.ok_or_else(|| Error::Conflict("generation policy revision changed".into()))?;
	scope.history(tenant, id, revision, &spec, actor).await?;
	scope.load(tenant, id, false).await
}

#[cfg(test)]
mod tests;
