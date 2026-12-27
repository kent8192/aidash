//! Immutable installation revisions, current disclosure and idempotent configuration.
use super::{definitions, distribution};
use crate::{
	Error, Result,
	ports::marketplace::{DefinitionScope, InstallationRead, InstallationScope, StagingScope},
	registry::{DefinitionValidation, keep_stored_defaults},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	marketplace::definitions::{
		installation_id as id, key, manifest, prospective_installation as prospective, reference,
	},
	marketplace::installations::{same, stage_revision},
	marketplace::*,
	registry::{EntityRef, Entry, rules::overlay_config},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Serialize in the same order as the existing transport contract for replay keys.
#[derive(Clone, Serialize)]
pub struct InstallCommand {
	pub digest: String,
	pub config: Value,
	pub bindings: Vec<DependencyBinding>,
	/// Which of the installing Tenant's Tenant Secrets fills each one the
	/// package declares (ADR 0051).
	pub secrets: BTreeMap<String, String>,
	pub idempotency_key: Uuid,
}
#[derive(Clone, Serialize)]
pub struct ConfigureCommand {
	pub expected_revision: i64,
	pub config: Value,
	pub bindings: Vec<DependencyBinding>,
	pub secrets: BTreeMap<String, String>,
	pub idempotency_key: Uuid,
}
fn conflict() -> Error {
	Error::Conflict("revision or immutable content changed".into())
}

pub async fn owned(scope: &mut dyn InstallationRead, id: &str) -> Result<Installation> {
	let install: Installation = scope
		.installation(id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if install.tenant != scope.tenant() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	scope
		.require(
			&scope.installation_resource(&install, None),
			"installation.read",
		)
		.await?;
	Ok(install)
}
pub async fn view(
	scope: &mut dyn InstallationRead,
	id: &str,
	rev: Option<i64>,
	node: &str,
) -> Result<InstallationRevision> {
	scope.operation(
		"installation.read",
		json!({"installation":id,"revision":rev}),
		None,
	);
	let install = owned(scope, id).await?;
	let revision = scope
		.revision(id, rev.unwrap_or(install.latest_revision))
		.await?;
	scope
		.require(
			&scope.installation_resource(&install, Some(revision.revision)),
			"installation.read",
		)
		.await?;
	definitions::local_graph(
		scope,
		revision
			.dependencies
			.iter()
			.cloned()
			.map(|r| (r, String::new()))
			.collect(),
		node,
	)
	.await?;
	definitions::private_context(scope, &revision.entry).await?;
	scope.audit_installation(json!({"id":id,"revision":revision.revision,"digest":revision.digest,"entry":reference(&revision.entry)}));
	let approved = scope
		.approved(&install.tenant, &reference(&revision.entry))
		.await?;
	let actions = if scope
		.decide(
			&scope.installation_resource(&install, Some(revision.revision)),
			"installation.configure",
		)
		.await?
	{
		vec!["configure".into()]
	} else {
		vec![]
	};
	let secrets = secret_assignments(&revision)?;
	Ok(InstallationRevision {
		installation: install,
		revision: revision.revision,
		entry: revision.entry,
		digest: revision.digest,
		config: revision.config,
		dependencies: revision.dependencies,
		bindings: revision.bindings,
		secrets,
		approved,
		actions,
	})
}

/// Derive assignments from the verified frozen source and installed definition;
/// no mutable publication or Secret Store read is needed to configure a copy.
pub(super) fn secret_assignments(revision: &Revision) -> Result<BTreeMap<String, String>> {
	let package = manifest(&revision.source)?;
	let mut assignments = BTreeMap::new();
	if let Some(slot) = aidash_domain::tenant_secrets::definition_secret(&package.entity) {
		let chosen = aidash_domain::tenant_secrets::definition_secret(&revision.entry)
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
		assignments.insert(slot, chosen);
	}
	Ok(assignments)
}
async fn admit_install(
	scope: &mut dyn InstallationScope,
	source: &Version,
) -> Result<Installation> {
	scope
		.require(&scope.package_resource(source), "marketplace.install")
		.await?;
	// A Duty template becomes a Duty, never a Registry copy (#1011 D4).
	if source.kind == aidash_domain::duties::templates::KIND {
		return Err(Error::Invalid(
			"a Duty template is installed as a Duty, from a Thread".into(),
		));
	}
	// An app is taken in as an app version for approval (#1658 d35).
	if source.kind == aidash_domain::apps::REGISTRY_KIND {
		return Err(Error::Invalid(
			"an app is taken in as a Tenant App, not installed as a definition".into(),
		));
	}
	scope
		.require(
			&scope.registry_resource(
				&source.kind,
				aidash_domain::identity::tenant_administration::COLLECTION,
			),
			"registry.create",
		)
		.await?;
	let install = prospective(scope.tenant(), &source.key);
	for action in ["installation.create", "installation.read"] {
		scope
			.require(&scope.installation_resource(&install, None), action)
			.await?;
	}

	Ok(install)
}

/// Stage the frozen Listings bottom up in the parent's transaction. A pending
/// copy is sufficient for review. Nothing here activates or updates a copy.
async fn stage_dependencies(
	scope: &mut dyn InstallationScope,
	validation: &DefinitionValidation,
	root: &Version,
	input: &InstallCommand,
	node: &str,
) -> Result<()> {
	let mut pending = vec![(root.clone(), false)];
	let mut seen = std::collections::BTreeSet::new();
	while let Some((source, ready)) = pending.pop() {
		if ready {
			let install = admit_install(scope, &source).await?;
			let resolved = definitions::resolve_with(
				scope,
				validation,
				&source,
				&json!({}),
				definitions::Resolution::PlaybookChild,
				&BTreeMap::new(),
				node,
			)
			.await?;
			require_secret_use(scope, &resolved.0).await?;
			stage(scope, validation, install, &source, json!({}), resolved).await?;
			continue;
		}
		if !seen.insert(source.key.clone()) {
			continue;
		}
		if seen.len() > 128 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if source.key != root.key {
			pending.push((source.clone(), true));
		}
		for dep in &source.dependencies {
			let Some(package) = &dep.package else {
				continue;
			};
			if source.key == root.key
				&& input
					.bindings
					.iter()
					.any(|binding| binding.source == dep.reference)
			{
				continue;
			}
			if scope
				.installation(&id(scope.tenant(), package))
				.await?
				.is_some()
			{
				continue;
			}
			let child = distribution::load(scope, package, "marketplace.read").await?;
			if child.kind != dep.kind || child.kind == aidash_domain::playbook::KIND {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			distribution::readable(scope, &child, node).await?;
			pending.push((child, false));
		}
	}
	Ok(())
}

pub async fn install(
	scope: &mut dyn InstallationScope,
	validation: &DefinitionValidation,
	package: &str,
	input: &InstallCommand,
	node: &str,
) -> Result<InstallationRevision> {
	scope.operation(
		"marketplace.install",
		json!({"package":package,"digest":input.digest,"installation":id(scope.tenant(),package)}),
		Some(input.idempotency_key),
	);
	let source = distribution::load(scope, package, "marketplace.read").await?;
	distribution::readable(scope, &source, node).await?;
	// A recalled Playbook version starts nothing new, in any Tenant.
	if source.kind == aidash_domain::playbook::KIND
		&& let Some(recall) = scope.playbook_recall(&source.key, &source.version).await?
	{
		return Err(Error::Invalid(recall.refusal(&source.source)));
	}
	let install = admit_install(scope, &source).await?;
	if source.digest != input.digest {
		return Err(conflict());
	}
	let fingerprint = key(&(package, input));
	if let Some(saved) = replay(scope, "install", input.idempotency_key, &fingerprint, node).await?
	{
		return view(scope, &install.id, saved["revision"].as_i64(), node).await;
	}
	if source.kind == aidash_domain::playbook::KIND {
		stage_dependencies(scope, validation, &source, input, node).await?;
	}
	let resolved = definitions::resolve(
		scope,
		validation,
		&source,
		&input.config,
		&input.bindings,
		&input.secrets,
		node,
	)
	.await?;
	require_secret_use(scope, &resolved.0).await?;
	if let Some(existing) = scope.installation(&install.id).await? {
		let current = scope
			.revision(&install.id, existing.latest_revision)
			.await?;
		if !unchanged(&current, &source, &input.config, &resolved)? {
			return Err(conflict());
		}
		remember(
			scope,
			"install",
			input.idempotency_key,
			fingerprint,
			json!({"installation":install.id,"revision":current.revision}),
		)
		.await?;
		return view(scope, &install.id, Some(current.revision), node).await;
	}
	let revision = stage(
		scope,
		validation,
		install,
		&source,
		input.config.clone(),
		resolved,
	)
	.await?;
	let installation = id(scope.tenant(), package);
	remember(
		scope,
		"install",
		input.idempotency_key,
		fingerprint,
		json!({"installation":installation,"revision":revision}),
	)
	.await?;
	view(scope, &installation, Some(revision), node).await
}
pub async fn configure(
	scope: &mut dyn InstallationScope,
	validation: &DefinitionValidation,
	id: &str,
	input: &ConfigureCommand,
	node: &str,
) -> Result<InstallationRevision> {
	if input.expected_revision < 1 || input.expected_revision == i64::MAX {
		return Err(Error::Invalid("invalid installation revision".into()));
	}
	scope.operation(
		"installation.configure",
		json!({"installation":id,"expected_revision":input.expected_revision}),
		Some(input.idempotency_key),
	);
	let install = owned(scope, id).await?;
	scope
		.require(
			&scope.installation_resource(&install, Some(install.latest_revision)),
			"installation.configure",
		)
		.await?;
	let current = scope.revision(id, install.latest_revision).await?;
	let fingerprint = key(&(id, input));
	if let Some(saved) = replay(
		scope,
		"configure",
		input.idempotency_key,
		&fingerprint,
		node,
	)
	.await?
	{
		return view(scope, id, saved["revision"].as_i64(), node).await;
	}
	let resolved = definitions::resolve(
		scope,
		validation,
		&current.source,
		&input.config,
		&input.bindings,
		&input.secrets,
		node,
	)
	.await?;
	require_secret_use(scope, &resolved.0).await?;
	// Unchanged retries do not manufacture a new pending revision, including
	// retries with an old optimistic revision after the identical change won.
	let next = if unchanged(&current, &current.source, &input.config, &resolved)? {
		current.revision
	} else {
		if input.expected_revision != install.latest_revision {
			return Err(conflict());
		}
		stage(
			scope,
			validation,
			install,
			&current.source,
			input.config.clone(),
			resolved,
		)
		.await?
	};
	remember(
		scope,
		"configure",
		input.idempotency_key,
		fingerprint,
		json!({"installation":id,"revision":next}),
	)
	.await?;
	view(scope, id, Some(next), node).await
}

/// Whether `resolved` is what `current` already holds. A field that neither the
/// package nor the configuration names was filled by the defaults of the release
/// that staged it, so a revision staged by another release stays the same one
/// and keeps its bytes. The next real change pins the current defaults.
fn unchanged(
	current: &Revision,
	source: &Version,
	config: &Value,
	resolved: &(Entry, Vec<EntityRef>, Vec<DependencyBinding>),
) -> Result<bool> {
	let mut candidate = resolved.0.clone();
	if current.source.digest == source.digest {
		let mut declared = manifest(source)?.entity.config;
		overlay_config(&mut declared, config)?;
		keep_stored_defaults(&mut candidate, &declared, &current.entry);
	}
	Ok(same(current, &candidate, config, &resolved.2))
}

/// Naming a Tenant Secret needs `secret.use` on it, which is separate from
/// `secret.manage`: whoever installs a package cannot also choose where a
/// secret may go (ADR 0051).
async fn require_secret_use(scope: &mut dyn InstallationScope, entry: &Entry) -> Result<()> {
	for name in aidash_domain::tenant_secrets::definition_secret_names(entry) {
		scope
			.require(&scope.secret_resource(&name), "secret.use")
			.await?;
	}
	Ok(())
}

async fn replay(
	scope: &mut dyn InstallationScope,
	operation: &str,
	request: Uuid,
	fingerprint: &str,
	node: &str,
) -> Result<Option<Value>> {
	let Some(saved) = scope.installation_replay(operation, request).await? else {
		return Ok(None);
	};
	if saved.fingerprint != fingerprint {
		// A revoked installation hides its old idempotency result and conflict.
		view(
			scope,
			saved.result["installation"].as_str().ok_or_else(|| {
				Error::Internal("saved install result holds no installation".into())
			})?,
			saved.result["revision"].as_i64(),
			node,
		)
		.await?;
		return Err(Error::Conflict(
			"idempotency key has different input".into(),
		));
	}
	Ok(Some(saved.result))
}
async fn remember(
	scope: &mut dyn InstallationScope,
	operation: &str,
	request: Uuid,
	fingerprint: String,
	result: Value,
) -> Result<()> {
	scope
		.remember_installation(operation, request, fingerprint, result)
		.await
}

/// Preserve protected write, private-document copy, provenance and outbox order.
pub async fn stage(
	scope: &mut dyn StagingScope,
	validation: &DefinitionValidation,
	installation: Installation,
	source: &Version,
	config: Value,
	resolved: (Entry, Vec<EntityRef>, Vec<DependencyBinding>),
) -> Result<i64> {
	let staged = stage_revision(
		installation,
		source,
		config,
		resolved,
		scope.allocate_entry_id(),
	);
	validation.validate_in(&staged.revision.entry, false)?;
	let entry = &staged.revision.entry;
	let mut private_documents: Option<(Entry, Value)> = None;
	if matches!(entry.kind.as_str(), "source" | "memory")
		&& entry.config.get("schema_version").is_some()
	{
		let context: aidash_domain::registry::bindings::sources::NativeContext =
			serde_json::from_value(entry.config.clone())?;
		if let aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences {
			digest,
		} = context.source
		{
			let original = manifest(source)?.entity;
			let documents = scope
				.documents(&original)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			if digest != aidash_domain::registry::knowledge::digest(&documents) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
			}
			if aidash_domain::registry::knowledge::contains_images(&documents) {
				return Err(Error::Invalid("private reference images cannot be copied; register a new version from the originals".into()));
			}
			private_documents = Some((original, documents));
		}
	}
	scope
		.persist_revision(&staged.installation, &staged.revision)
		.await?;
	if let Some((original, documents)) = private_documents {
		// Stored texts, and the extractions of uploaded documents with their
		// originals, are copied with the records (#624, #1168).
		let stored_text = documents.as_array().is_some_and(|documents| {
			documents.iter().any(|document| {
				document.get("text_digest").is_some() || document.get("original").is_some()
			})
		});
		scope.insert_documents(entry, documents).await?;
		if stored_text {
			scope.copy_texts(&original, entry).await?;
		}
	}
	scope.save_provenance(entry, &staged.provenance).await?;
	let mut copies = scope
		.copy_provenance(entry, &staged.installation.tenant)
		.await?;
	copies.extend(staged.provenance);
	scope
		.save_copy_provenance(entry, &staged.installation.tenant, &copies)
		.await?;
	scope.installed_event(json!({"installation":staged.installation.id,"tenant":staged.installation.tenant,"revision":staged.revision.revision,"digest":staged.revision.digest,"actor":scope.actor()})).await?;
	Ok(staged.revision.revision)
}

#[cfg(test)]
pub(crate) mod tests;

/// Discovery/admission requires the selected pointer; retained runtime references
/// continue to use their immutable revision and current individual catalog grants.
pub async fn active(scope: &mut dyn InstallationRead, entry: &Entry) -> Result<bool> {
	let Some(projection) = &entry.installation else {
		return Ok(true);
	};
	if projection.tenant != scope.tenant() || projection.contract != 1 {
		return Ok(false);
	}
	scope.installation_lease().await?;
	let Some(installation) = scope
		.selected_installation(&projection.installation)
		.await?
	else {
		return Ok(false);
	};
	Ok(installation.tenant == projection.tenant
		&& installation.active_revision == Some(projection.revision))
}
/// Recheck every immutable dependency at each worker boundary.
pub async fn check_pinned(scope: &mut dyn DefinitionScope, entry: &Entry) -> Result<()> {
	if let Some(projection) = &entry.installation {
		let revision = scope
			.revision(&projection.installation, projection.revision)
			.await?;
		for dependency in revision.dependencies {
			scope.catalog(&dependency, "registry.read").await?;
		}
	}
	Ok(())
}

pub async fn propagate_provenance(
	scope: &mut dyn crate::ports::marketplace::ProvenanceScope,
	source: &EntityRef,
	target: &Entry,
	tenant: &str,
) -> Result<()> {
	let source = scope.raw_definition(source).await?;
	let edges = scope.provenance(&source, tenant).await?;
	if !edges.is_empty() {
		scope.save_provenance(target, &edges).await?;
	}
	Ok(())
}
