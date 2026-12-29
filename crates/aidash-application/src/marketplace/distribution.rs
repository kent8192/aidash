//! Current audiences, ancestor consents and exact dependency disclosure govern reads.
use super::definitions;
use crate::{Error, Result, ports::marketplace::DistributionScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::marketplace::definitions::{
	installation_id, key, manifest, prospective_installation, reference,
};
use aidash_domain::marketplace::*;
use std::collections::BTreeSet;
pub async fn load(scope: &mut dyn DistributionScope, key: &str, action: &str) -> Result<Version> {
	let version: Version = scope
		.version(key)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	scope.operation(
		action,
		serde_json::json!({"key":key,"repository":version.repository,"owner_tenant":version.owner_tenant,"package_id":version.package_id,"version":version.version,"digest":version.digest}),
		None,
	);
	scope
		.require(&scope.package_resource(&version), action)
		.await?;
	let recipient = scope.tenant().to_owned();
	distributed(scope, &version, &recipient).await?;
	Ok(version)
}

pub async fn consent(
	scope: &mut dyn DistributionScope,
	edges: &BTreeSet<ConsentEdge>,
	recipients: &BTreeSet<String>,
) -> Result<()> {
	if edges.len() > 128 {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	for edge in edges {
		let source: Version = scope
			.version(&edge.source)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		// Source owners do not need their own onward permission, but an ancestor
		// owned by a different tenant always remains a live dependency.
		if source.owner_tenant == edge.redistributor {
			continue;
		}
		if edge.grant == SourceGrant::Audience {
			let audience: Audience = scope
				.audience(&edge.source)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			scope.authority(format!("audience:{}", edge.source), audience.revision);
			if !audience.tenants.contains(&edge.redistributor) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
			}
			continue;
		}
		let grant: Audience = scope
			.consent(&key(&(&edge.source, &edge.redistributor)))
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
		scope.authority(
			format!("consent:{}:{}", edge.source, edge.redistributor),
			grant.revision,
		);
		if !recipients.is_subset(&grant.tenants) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
	}
	Ok(())
}

pub async fn distributed(
	scope: &mut dyn DistributionScope,
	version: &Version,
	recipient: &str,
) -> Result<()> {
	let audience: Audience = scope
		.audience(&version.key)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	scope.authority(format!("audience:{}", version.key), audience.revision);
	if !audience.tenants.contains(recipient) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	consent(
		scope,
		&version.lineage,
		&BTreeSet::from([recipient.to_string()]),
	)
	.await
}

/// Every serialized reference needs a currently permitted disclosure path.
/// Pending local copies use their management reader; a live published dependency
/// can be read without being installed. The worklist is bounded and cycle-safe.
pub async fn readable(scope: &mut dyn DistributionScope, root: &Version, node: &str) -> Result<()> {
	let mut queue = vec![root.clone()];
	let mut seen = BTreeSet::new();
	while let Some(version) = queue.pop() {
		if !seen.insert(version.key.clone()) {
			continue;
		}
		if seen.len() > 128 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let package = manifest(&version)?;
		definitions::private_context(scope, &package.entity).await?;
		for dep in &version.dependencies {
			let local = if let Some(package) = &dep.package {
				let install = scope
					.installation(&installation_id(scope.tenant(), package))
					.await?;
				if let Some(install) = install {
					let revision = scope
						.revision(
							&install.id,
							install.active_revision.unwrap_or(install.latest_revision),
						)
						.await?;
					Some(reference(&revision.entry))
				} else {
					None
				}
			} else {
				Some(dep.reference.clone())
			};
			if let Some(local) = local {
				match definitions::local_graph(scope, vec![(local, dep.kind.clone())], node).await {
					Ok(entries) => {
						if dep.package.is_some() {
							continue;
						}
						if let Some(entry) = entries.first()
							&& definitions::matches_dependency_content(scope, entry, &dep.digest)
								.await?
						{
							continue;
						}
					}
					Err(Error::ForbiddenBecause(_)) => {}
					Err(error) => return Err(error),
				}
			}
			let package = dep
				.package
				.as_ref()
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
			queue.push(load(scope, package, "marketplace.read").await?);
		}
	}
	Ok(())
}

pub async fn summary(
	scope: &mut dyn DistributionScope,
	version: &Version,
	node: &str,
) -> Result<Summary> {
	let package = manifest(version)?;
	let mut actions = vec![];
	let resource = scope.package_resource(version);
	let can_read = scope.decide(&resource, "marketplace.read").await?
		&& match readable(scope, version, node).await {
			Ok(()) => true,
			Err(Error::ForbiddenBecause(_)) => false,
			Err(e) => return Err(e),
		};
	if can_read {
		actions.push("read".into());
	}
	if can_read && scope.decide(&resource, "marketplace.install").await? {
		// A Duty template becomes a Duty, whose own checks run when a person
		// picks the Thread; it makes no Marketplace installation (#1011 D4).
		if version.kind == aidash_domain::duties::templates::KIND {
			actions.push("install".into());
		} else if version.kind == aidash_domain::apps::REGISTRY_KIND {
			// An app enters the Registry as an app version for approval (#1658).
			if scope
				.playbook_recall(&version.key, &version.version)
				.await?
				.is_none()
			{
				actions.push("install".into());
			}
		} else {
			let prospective = prospective_installation(scope.tenant(), &version.key);
			let resource = scope.installation_resource(&prospective, None);
			if scope.decide(&resource, "installation.create").await?
				&& scope.decide(&resource, "installation.read").await?
			{
				actions.push("install".into());
			}
		}
	}
	if scope.tenant() == version.owner_tenant {
		for (action, label) in [
			("marketplace.share", "share"),
			("marketplace.redistribution.manage", "consent"),
		] {
			if scope.decide(&resource, action).await? {
				actions.push(label.into());
			}
		}
	}
	Ok(Summary {
		key: version.key.clone(),
		repository: version.repository.clone(),
		owner_tenant: version.owner_tenant.clone(),
		package_id: version.package_id.clone(),
		version: version.version.clone(),
		kind: version.kind.clone(),
		name: package.entity.name,
		description: package.entity.description,
		author: package.author,
		capabilities: package.entity.capabilities,
		permissions: package.permissions,
		languages: package.entity.languages,
		digest: version.digest.clone(),
		actions,
	})
}

pub async fn detail(scope: &mut dyn DistributionScope, key: &str, node: &str) -> Result<Detail> {
	let version = load(scope, key, "marketplace.read").await?;
	readable(scope, &version, node).await?;
	let summary = summary(scope, &version, node).await?;
	let mut audience: Audience = scope
		.audience(key)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if !summary.actions.iter().any(|a| a == "share") {
		audience.tenants.retain(|t| t == scope.tenant());
	}
	Ok(Detail {
		summary,
		manifest: manifest(&version)?,
		audience,
		recall: scope
			.playbook_recall(&version.key, &version.version)
			.await?
			.map(|recall| aidash_domain::marketplace::Recall {
				reason: recall.reason,
				recalled_at: recall.recalled_at,
			}),
	})
}

#[cfg(test)]
mod tests;
