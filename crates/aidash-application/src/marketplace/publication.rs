//! Immutable publication and distribution changes under one current authority scope.
use super::{
	definitions,
	distribution::{consent, load, readable},
	playbooks,
};
use crate::{
	Error, Result,
	ports::marketplace::{DistributionWriter, PublicationScope},
	registry::DefinitionValidation,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	marketplace::definitions::{key, manifest},
	marketplace::events,
	marketplace::publication::validate_metadata,
	marketplace::*,
	policy::identifier,
	registry::{EntityRef, Package},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Field order preserves the existing serialized idempotency fingerprint.
#[derive(Clone, Serialize)]
pub struct PublishCommand {
	pub source: EntityRef,
	pub package_id: String,
	pub author: String,
	pub permissions: Vec<String>,
	pub dependencies: Vec<EntityRef>,
	/// The digest of the Playbook document the person was shown. Publishing a
	/// Playbook requires it and refuses a digest that does not match the
	/// stored document (contract section 6); every other kind carries none, so
	/// their serialized fingerprint is unchanged.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub document_digest: Option<String>,
	pub idempotency_key: Uuid,
}

pub struct AudienceChange {
	pub expected_revision: i64,
	pub tenants: BTreeSet<String>,
}

/// A saved distribution and the events it owes the Tenants other than its
/// owner, which the caller delivers once the change commits.
pub struct Shared {
	pub audience: Audience,
	pub announcements: Vec<events::Announcement>,
}
fn conflict() -> Error {
	Error::Conflict("revision or immutable content changed".into())
}

pub async fn prepare(
	scope: &mut dyn PublicationScope,
	validation: &DefinitionValidation,
	input: &PublishCommand,
	node: &str,
) -> Result<Version> {
	prepared(
		scope,
		validation,
		input,
		node,
		playbooks::Confirmation::Required,
	)
	.await
}

/// [`prepare`], also serving the preview that names the digest a Playbook
/// publication must confirm.
async fn prepared(
	scope: &mut dyn PublicationScope,
	validation: &DefinitionValidation,
	input: &PublishCommand,
	node: &str,
	confirmation: playbooks::Confirmation,
) -> Result<Version> {
	validate_metadata(
		&input.package_id,
		&input.author,
		input.dependencies.len(),
		input.permissions.len(),
	)?;
	let tenant = scope.tenant().to_owned();
	let stored = scope.catalog(&input.source, "registry.read").await?;
	crate::registry::system::reject_distribution(&stored)?;
	crate::registry::system::reject_owner_definition(&stored)?;
	scope.require_export(&stored).await?;
	definitions::private_context(scope, &stored).await?;
	let (entity, secrets, mut lineage, dependencies) = if let Some(p) = &stored.installation {
		let revision = scope.revision(&p.installation, p.revision).await?;
		let source = load(scope, &revision.source.key, "marketplace.read").await?;
		readable(scope, &source, node).await?;
		// Installed exports preserve the original frozen graph. Extra references
		// cannot silently disappear, or replace dependencies with local overrides.
		if input
			.dependencies
			.iter()
			.any(|r| !source.dependencies.iter().any(|d| &d.reference == r))
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		let mut lineage = source.lineage.clone();
		let ancestors: Vec<_> = lineage
			.iter()
			.map(|e| e.source.clone())
			.chain(std::iter::once(source.key.clone()))
			.collect();
		for ancestor in ancestors {
			lineage.insert(ConsentEdge {
				source: ancestor,
				redistributor: tenant.clone(),
				grant: SourceGrant::Consent,
			});
		}
		// Export source bytes, not the installing tenant's configuration or bindings.
		let original = manifest(&source)?;
		// Validate a projection of the verified original. Never serialize the
		// receiving Tenant's overrides or the adapted projection into the export.
		let mut projection = original.entity.clone();
		let _ = definitions::adapt_historical_package_entry(&mut projection, &source.repository);
		validation.validate_in(&projection, false)?;
		(
			original.entity,
			original.secrets,
			lineage,
			source.dependencies,
		)
	} else {
		// A Playbook's dependencies are its seats' recommended Agents, resolved
		// against this Registry; the request declares none (contract section 6).
		let (entity, deps) = if stored.kind == aidash_domain::playbook::KIND {
			if !input.dependencies.is_empty() {
				return Err(Error::Invalid(
					"a Playbook takes its dependencies from the Agents its seats recommend".into(),
				));
			}
			playbooks::prepare(scope, &stored, None, playbooks::Confirmation::Preview, node).await?
		} else {
			(
				stored.clone(),
				definitions::publication_graph(scope, &stored, &input.dependencies, node).await?,
			)
		};
		// The Tenant Secret the tool names is a slot its installer fills (ADR 0051).
		let secrets = aidash_domain::tenant_secrets::definition_secret(&stored)
			.into_iter()
			.collect();
		(entity, secrets, BTreeSet::new(), deps)
	};
	if entity.kind == aidash_domain::playbook::KIND {
		playbooks::confirm(&entity, input.document_digest.as_deref(), confirmation)?;
	} else if input.document_digest.is_some() {
		return Err(Error::Invalid(
			"only a Playbook publishes a document digest".into(),
		));
	}
	if !matches!(
		entity.kind.as_str(),
		"agent" | "tool" | "skill" | "bundle" | "memory" | "source" | "external_service"
	) && entity.kind != aidash_domain::playbook::KIND
	{
		return Err(Error::Invalid(
			"only agent, tool, skill, bundle, memory, source and playbook packages can be published"
				.into(),
		));
	}
	// Known copies and supported derivation paths retain the original consent.
	lineage.extend(scope.provenance(&stored).await?);
	for dependency in &dependencies {
		if let Some(key) = &dependency.package {
			let source = load(scope, key, "marketplace.read").await?;
			lineage.extend(source.lineage);
			lineage.insert(ConsentEdge {
				source: key.clone(),
				redistributor: tenant.clone(),
				grant: SourceGrant::Audience,
			});
			lineage.insert(ConsentEdge {
				source: key.clone(),
				redistributor: tenant.clone(),
				grant: SourceGrant::Consent,
			});
		}
	}
	let ancestors: Vec<_> = lineage.iter().map(|e| e.source.clone()).collect();
	for source in ancestors {
		lineage.insert(ConsentEdge {
			source,
			redistributor: tenant.clone(),
			grant: SourceGrant::Consent,
		});
	}
	let package = Package {
		entity,
		author: input.author.clone(),
		permissions: input.permissions.clone(),
		dependencies: dependencies.iter().map(|d| d.reference.clone()).collect(),
		secrets,
	};
	if stored.installation.is_none() {
		validation.validate_in(&package.entity, false)?;
	}
	let manifest_source = serde_json::to_string(&package)?;
	if manifest_source.len() > 1_048_576 {
		return Err(Error::Invalid("package exceeds one MiB".into()));
	}
	let key = key(&(node, &tenant, &input.package_id, &package.entity.version));
	let version = Version {
		key: key.clone(),
		repository: node.to_owned(),
		owner_tenant: tenant.clone(),
		package_id: input.package_id.clone(),
		version: package.entity.version.clone(),
		kind: package.entity.kind.clone(),
		publisher: scope.actor().to_owned(),
		source: input.source.clone(),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies,
		lineage,
	};
	scope
		.require(&scope.package_resource(&version), "marketplace.publish")
		.await?;
	consent(scope, &version.lineage, &BTreeSet::from([tenant.clone()])).await?;
	Ok(version)
}

pub async fn publish(
	scope: &mut dyn PublicationScope,
	validation: &DefinitionValidation,
	input: &PublishCommand,
	node: &str,
) -> Result<Value> {
	scope.operation(
		"marketplace.publish",
		json!({"source":input.source,"package_id":input.package_id}),
		Some(input.idempotency_key),
	);
	let version = prepare(scope, validation, input, node).await?;
	scope.audit_resource(json!({"key":version.key,"repository":version.repository,"owner_tenant":version.owner_tenant,"package_id":version.package_id,"version":version.version,"digest":version.digest,"source":version.source}));
	record(scope, &version, key(input), input.idempotency_key, node).await
}

/// Saves a prepared version once, or returns what an earlier request with
/// the same idempotency key saved. A version is immutable: the same key with
/// other content, and a package id already used for another kind, conflict.
/// Shared by Registry packages and Duty templates (#1011 D4).
pub(super) async fn record(
	scope: &mut dyn PublicationScope,
	version: &Version,
	fingerprint: String,
	idempotency_key: Uuid,
	node: &str,
) -> Result<Value> {
	let replay = scope.publication_replay(idempotency_key).await?;
	if let Some(saved) = replay {
		// Revalidate the saved disclosure path before exposing either a result
		// or a conflicting-input diagnostic; revocation can hide both.
		let existing = load(
			scope,
			saved.result["key"]
				.as_str()
				.ok_or_else(|| Error::Internal("saved publication result holds no key".into()))?,
			"marketplace.read",
		)
		.await?;
		readable(scope, &existing, node).await?;
		if saved.fingerprint != fingerprint {
			return Err(Error::Conflict(
				"idempotency key has different input".into(),
			));
		}
		if saved.result != json!({"key":version.key,"digest":version.digest}) {
			return Err(conflict());
		}
		return Ok(saved.result);
	}
	if let Some(existing) = scope.version(&version.key).await? {
		load(scope, &version.key, "marketplace.read").await?;
		readable(scope, &existing, node).await?;
		if existing.manifest_source != version.manifest_source
			|| existing.lineage != version.lineage
		{
			return Err(conflict());
		}
	} else {
		let kind = scope.package_kind(node, &version.package_id).await?;
		if kind.is_some_and(|kind| kind != version.kind) {
			return Err(conflict());
		}
		scope
			.insert_version(
				version,
				&aidash_domain::marketplace::publication::initial_audience(version),
			)
			.await?;
		scope
			.event(
				events::PUBLISHED,
				events::published_payload(&version.key, &version.owner_tenant),
			)
			.await?;
	}
	let result = json!({"key":version.key,"digest":version.digest});
	scope
		.remember_publication(idempotency_key, fingerprint, result.clone())
		.await?;
	Ok(result)
}

pub async fn share(
	scope: &mut dyn DistributionWriter,
	key: &str,
	redistributor: Option<&str>,
	mut input: AudienceChange,
) -> Result<Shared> {
	if input.tenants.len() > 128
		|| input.expected_revision < 0
		|| input.expected_revision == i64::MAX
	{
		return Err(Error::Invalid("invalid audience revision or size".into()));
	}
	for tenant in &input.tenants {
		identifier(tenant)?;
	}
	let version = scope
		.version(key)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if version.owner_tenant != scope.tenant() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let action = if let Some(tenant) = redistributor {
		identifier(tenant)?;
		"marketplace.redistribution.manage"
	} else {
		"marketplace.share"
	};
	scope.operation(
		action,
		json!({"key":key,"digest":version.digest,"redistributor":redistributor}),
		None,
	);
	scope
		.require(&scope.package_resource(&version), action)
		.await?;
	if redistributor.is_none() {
		input.tenants.insert(version.owner_tenant.clone());
		if input.tenants.len() > 128 {
			return Err(Error::Invalid("audience exceeds 128 tenants".into()));
		}
	}
	let previous = scope.distribution(key, redistributor).await?;
	if previous.as_ref().map_or(0, |p| p.revision) != input.expected_revision {
		return Err(conflict());
	}
	if redistributor.is_none() {
		consent(scope, &version.lineage, &input.tenants).await?;
	}
	let next = Audience {
		revision: input.expected_revision + 1,
		tenants: input.tenants,
	};
	scope.save_distribution(key, redistributor, &next).await?;
	scope
		.event(
			events::DISTRIBUTION_CHANGED,
			events::distribution_changed_payload(key, &version.owner_tenant, next.revision),
		)
		.await?;
	// A consent revision is the owner's to read, so a consent change stays in
	// the owner's own events.
	let announcements = match (redistributor, previous) {
		(None, Some(previous)) => {
			events::audience_announcements(key, &version.owner_tenant, &previous, &next)
		}
		_ => vec![],
	};
	Ok(Shared {
		audience: next,
		announcements,
	})
}

#[cfg(test)]
pub(super) mod tests;

pub async fn preview(
	scope: &mut dyn PublicationScope,
	validation: &crate::registry::DefinitionValidation,
	input: &PublishCommand,
	node: &str,
) -> Result<aidash_domain::marketplace::PublicationPreview> {
	scope.operation("marketplace.publication_preview", json!({"source":input.source,"package_id":input.package_id.chars().take(256).collect::<String>()}), None);
	match prepared(
		scope,
		validation,
		input,
		node,
		playbooks::Confirmation::Preview,
	)
	.await
	{
		Ok(version) => {
			// A Playbook preview names the document it would publish, which the
			// publisher confirms when publishing it.
			let document = if version.kind == aidash_domain::playbook::KIND {
				Some(manifest(&version)?.entity.config)
			} else {
				None
			};
			let document_digest = document.as_ref().map(playbooks::document_digest);
			Ok(aidash_domain::marketplace::PublicationPreview {
				allowed: true,
				version: Some(version.version),
				document,
				document_digest,
			})
		}
		Err(Error::ForbiddenBecause(_)) => Ok(aidash_domain::marketplace::PublicationPreview {
			allowed: false,
			version: None,
			document_digest: None,
			document: None,
		}),
		Err(e) => Err(e),
	}
}
