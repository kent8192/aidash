//! Approval Review reads one Tenant's exact definitions and approvals on one
//! Node under the requester's authorization transaction.
use crate::{
	apps::identity::models::AuthorizationCatalog,
	authorization::access::Access,
	registry::{EntityRef, Entry},
};
use aidash_application::Result;
use aidash_application::ports::catalog_review::{
	ApprovalReviewScope, ApprovalSnapshot, InstalledRevision,
};
use aidash_domain::{marketplace::Installation, nodes::NodeAddress, registry::Projection};
use async_trait::async_trait;
use reinhardt::db::orm::Model;

pub(crate) struct ReviewScope<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) node: NodeAddress,
	pub(crate) validation: aidash_application::registry::DefinitionValidation,
	pub(crate) include_node_revisions: bool,
	pub(crate) live_nodes: Option<Vec<aidash_domain::nodes::NodeName>>,
}

#[async_trait]
impl ApprovalReviewScope for ReviewScope<'_> {
	fn tenant(&self) -> &str {
		&self.access.identity.tenant
	}
	fn node(&self) -> &NodeAddress {
		&self.node
	}
	async fn definition(&mut self, reference: &EntityRef) -> Result<Option<Entry>> {
		match crate::apps::registry::models::Definition::read_in(
			self.access.tx.native_mut(),
			&reference.id,
			&reference.version,
		)
		.await
		{
			Ok(entry) => Ok(Some(entry)),
			Err(crate::Error::NotFound(_)) => Ok(None),
			Err(error) => Err(error.into()),
		}
	}
	async fn approval(&mut self, reference: &EntityRef) -> Result<Option<ApprovalSnapshot>> {
		Ok(AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(self.tenant().to_owned()))
			.filter(AuthorizationCatalog::field_node().eq(self.node.node.as_str().to_owned()))
			.filter(AuthorizationCatalog::field_entry_key().eq(reference.id.clone()))
			.filter(AuthorizationCatalog::field_entry_version().eq(reference.version.clone()))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?
			.pop()
			.map(|row| ApprovalSnapshot {
				enabled: row.enabled,
				revision: row.revision,
				carry_over: row.carry_over,
				scope: if row.scope == "deployment" {
					aidash_domain::identity::catalog::ApprovalScope::Deployment
				} else {
					aidash_domain::identity::catalog::ApprovalScope::Node
				},
				restriction: row
					.restriction
					.and_then(|value| serde_json::from_value(value.0).ok()),
			}))
	}
	async fn node_revisions(
		&mut self,
		reference: &EntityRef,
	) -> Result<std::collections::BTreeMap<String, i64>> {
		if !self.include_node_revisions {
			return Ok(Default::default());
		}
		Ok(AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(self.tenant().to_owned()))
			.filter(AuthorizationCatalog::field_entry_key().eq(reference.id.clone()))
			.filter(AuthorizationCatalog::field_entry_version().eq(reference.version.clone()))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?
			.into_iter()
			.map(|row| (row.node, row.revision))
			.collect())
	}
	async fn unapproved_nodes(&mut self, reference: &EntityRef) -> Result<Vec<String>> {
		let tenant = self.tenant().to_owned();
		let approved: std::collections::BTreeSet<String> = AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(tenant.clone()))
			.filter(AuthorizationCatalog::field_entry_key().eq(reference.id.clone()))
			.filter(AuthorizationCatalog::field_entry_version().eq(reference.version.clone()))
			.filter(AuthorizationCatalog::field_enabled().eq(true))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?
			.into_iter()
			.map(|row| row.node)
			.collect();
		Ok(crate::apps::identity::repositories::nodes::list_live(
			&mut **self.access.tx.native_mut(),
			&tenant,
		)
		.await?
		.into_iter()
		.map(|node| node.name.as_str().to_owned())
		.filter(|node| node != self.node.node.as_str() && !approved.contains(node))
		.collect())
	}
	async fn previous_approved(&mut self, entry: &Entry) -> Result<Option<Entry>> {
		let rows = AuthorizationCatalog::objects()
			.filter(AuthorizationCatalog::field_tenant().eq(self.tenant().to_owned()))
			.filter(AuthorizationCatalog::field_node().eq(self.node.node.as_str().to_owned()))
			.filter(AuthorizationCatalog::field_entry_key().eq(entry.id.clone()))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		let candidates: Vec<_> = rows
			.iter()
			.map(|row| aidash_domain::catalog::carry_over::CarryCandidate {
				version: &row.entry_version,
				enabled: row.enabled,
				carry_over: true,
			})
			.collect();
		let Some(version) =
			aidash_domain::catalog::carry_over::source_version(&entry.version, &candidates)?
		else {
			return Ok(None);
		};
		let previous = self
			.definition(&EntityRef {
				id: entry.id.clone(),
				version: version.to_owned(),
			})
			.await?;
		match previous {
			Some(old) if self.can_read(&old).await? => Ok(Some(old)),
			_ => Ok(None),
		}
	}
	async fn app(
		&mut self,
		entry: &Entry,
	) -> Result<Option<aidash_application::authorization::catalog::review::AppReview>> {
		Ok(crate::apps::tenant_apps::agents::review(self.access, entry).await?)
	}
	async fn installed(&mut self, projection: &Projection) -> Result<Option<InstalledRevision>> {
		if projection.contract != 1 || projection.tenant != self.tenant() {
			return Ok(None);
		}
		let Some(installation): Option<Installation> =
			crate::apps::marketplace::repositories::storage::get(
				self.access.tx.native_mut(),
				"marketplace_installations",
				&projection.installation,
			)
			.await?
		else {
			return Ok(None);
		};
		if installation.tenant != self.tenant() {
			return Ok(None);
		}
		let revision = match crate::apps::marketplace::repositories::installations::revision(
			self.access.tx.native_mut(),
			&projection.installation,
			projection.revision,
		)
		.await
		{
			Ok(revision) => revision,
			Err(crate::Error::Forbidden | crate::Error::ForbiddenBecause(_)) => return Ok(None),
			Err(error) => return Err(error.into()),
		};
		if revision.tenant != self.tenant()
			|| revision.installation != projection.installation
			|| revision.revision != projection.revision
			|| aidash_domain::marketplace::definitions::key(&revision.entry) != revision.digest
		{
			return Ok(None);
		}
		Ok(Some(InstalledRevision {
			revision: projection.revision,
			digest: revision.digest,
			activation_revision: installation.activation_revision,
			active: installation.active_revision == Some(projection.revision),
			installation,
		}))
	}
	async fn can_read(&mut self, entry: &Entry) -> Result<bool> {
		let resource = super::super::services::catalog::resource(self.access, entry);
		self.access
			.decide(&resource, "registry.read")
			.await
			.map_err(Into::into)
	}
	async fn require_read(&mut self, entry: &Entry) -> Result<()> {
		let resource = super::super::services::catalog::resource(self.access, entry);
		self.access
			.require(&resource, "registry.read")
			.await
			.map_err(Into::into)
	}
	async fn can_approve(&mut self, entry: &Entry) -> Result<bool> {
		// The same `registry` resource `TenantCatalog::require` and Marketplace
		// `require_approval` check, so a denial on it is never missed here.
		let resource = self.access.resource(
			"registry",
			format!("{}/{}@{}", entry.kind, entry.id, entry.version),
			aidash_application::authorization::catalog::attributes(entry),
		);
		self.access
			.decide(
				&resource,
				aidash_application::authorization::catalog::approvals::CATALOG_APPROVE,
			)
			.await
			.map_err(Into::into)
	}
	async fn can_approve_everywhere(&mut self, entry: &Entry) -> Result<bool> {
		if self.live_nodes.is_none() {
			let tenant = self.tenant().to_owned();
			self.live_nodes = Some(
				super::nodes::list_live(&mut **self.access.tx.native_mut(), &tenant)
					.await?
					.into_iter()
					.map(|n| n.name)
					.filter(|n| n != &self.node.node)
					.collect(),
			);
		}
		let nodes = self.live_nodes.clone().unwrap_or_default();
		for other in nodes {
			self.access.set_node(other);
			let allowed = self.can_approve(entry).await;
			self.access.set_node(self.node.node.clone());
			if !allowed? {
				return Ok(false);
			}
		}
		Ok(true)
	}
	async fn provider_available(&mut self, entry: &Entry) -> Result<bool> {
		Ok(self.validation.provider_available(entry).is_ok())
	}
	async fn subject_groups(
		&mut self,
		subject: &str,
	) -> Result<std::collections::BTreeSet<String>> {
		Ok(self
			.access
			.snapshot
			.bundle
			.subjects
			.get(subject)
			.map(|subject| subject.groups.clone())
			.unwrap_or_else(|| {
				aidash_domain::identity::tenant_administration::default_agent_groups(
					&self.access.snapshot.bundle,
				)
			}))
	}
	async fn source_slot_available(&mut self, entry: &Entry) -> Result<bool> {
		if let Some((secret, endpoint)) = aidash_domain::tenant_secrets::definition_target(entry) {
			let hosts = crate::apps::identity::repositories::tenant_secrets::active_hosts(
				self.access.tx.native_mut(),
				&secret,
			)
			.await?;
			if aidash_application::tenant_secrets::admit(&secret, &endpoint, hosts.as_deref())
				.is_err()
			{
				return Ok(false);
			}
		}
		self.validation.source_slot_available(entry)
	}
}
