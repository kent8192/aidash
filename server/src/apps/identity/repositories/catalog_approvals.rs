//! A Tenant subject's Catalog Approvals run on its exclusive Access, so each
//! `catalog.approve` decision, the approvals, their history and any agent
//! subject they create commit together or not at all.
use super::catalog_mutation::NativeMutation;
use crate::apps::identity::models::{AuthorizationBundle, AuthorizationCatalog};
use crate::apps::registry::models::Definition;
use crate::authorization::access::Access;
use aidash_application::{
	Result,
	ports::catalog::{CatalogApprovalScope, CatalogMutation},
};
use aidash_domain::{
	identity::catalog::{Binding, RestrictionChange},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) struct TenantCatalog<'a> {
	pub(crate) access: &'a mut Access,
	/// The Node the approvals apply to.
	pub(crate) node: aidash_domain::nodes::NodeAddress,
	pub(crate) deployment_scope_orchestrated: bool,
}

#[async_trait]
impl CatalogMutation for TenantCatalog<'_> {
	async fn registered(&mut self, reference: &EntityRef) -> Result<bool> {
		NativeMutation(&mut self.access.tx)
			.registered(reference)
			.await
	}
	async fn compare_and_set(
		&mut self,
		tenant: &str,
		node: &aidash_domain::nodes::NodeName,
		reference: &EntityRef,
		expected_revision: i64,
		enabled: bool,
		restriction: RestrictionChange,
	) -> Result<Option<Binding>> {
		NativeMutation(&mut self.access.tx)
			.compare_and_set(
				tenant,
				node,
				reference,
				expected_revision,
				enabled,
				restriction,
			)
			.await
	}
	async fn carry_options(
		&mut self,
		binding: &Binding,
		carry_over: bool,
		scope: aidash_domain::identity::catalog::ApprovalScope,
	) -> aidash_application::Result<()> {
		NativeMutation(&mut self.access.tx)
			.carry_options(binding, carry_over, scope)
			.await
	}

	async fn stop_carrying(&mut self, binding: &Binding) -> Result<()> {
		NativeMutation(&mut self.access.tx)
			.stop_carrying(binding)
			.await
	}

	async fn history(
		&mut self,
		binding: &Binding,
		actor: &str,
		provider_warning_acknowledgment: Option<&str>,
	) -> Result<()> {
		NativeMutation(&mut self.access.tx)
			.history(binding, actor, provider_warning_acknowledgment)
			.await
	}
}

/// Any version in the Tenant's Registry, approved or not.
pub(crate) async fn definition(
	tx: &mut crate::database::native::Transaction,
	reference: &EntityRef,
) -> Result<Entry> {
	Ok(Definition::read_in(&mut **tx, &reference.id, &reference.version).await?)
}

/// Checks a definition's immutable `kind` without taking a `Registry` lock so
/// callers can order `AdvisoryNodeCreation` (150) before `Registry` (1300).
pub(crate) async fn is_model(
	tx: &mut crate::database::native::Transaction,
	reference: &EntityRef,
) -> Result<bool> {
	if let Some(definition) = aidash_domain::registry::bindings::memory_defaults::definition(
		&reference.id,
		&reference.version,
	)
	.map_err(crate::Error::from)?
	{
		return Ok(definition.kind == "model");
	}
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let (sql, values) = Query::select()
		.column(Alias::new("kind"))
		.from(Alias::new("registry"))
		.and_where(Expr::col("tenant").eq(Expr::cust("current_setting('aidash.tenant', true)")))
		.and_where(Expr::col("id").eq(Expr::value(&reference.id)))
		.and_where(Expr::col("version").eq(Expr::value(&reference.version)))
		.build(PostgresQueryBuilder);
	let Some(row) = reinhardt::db::backends::TransactionExecutor::fetch_optional(
		&mut **tx,
		&sql,
		reinhardt::db::orm::execution::convert_values(values),
	)
	.await
	.map_err(crate::Error::from)?
	else {
		return Err(crate::Error::NotFound(format!(
			"entity {}@{}",
			reference.id, reference.version
		))
		.into());
	};
	let kind: String = row
		.get("kind")
		.map_err(reinhardt::core::exception::Error::from)
		.map_err(crate::Error::from)?;
	Ok(kind == "model")
}

/// Whether a Run may use this system definition without a Catalog Approval, such
/// as the preinstalled memory tools every Agent binds by default. A Tenant that
/// switched the tool off is the caller's check.
pub(crate) fn needs_no_approval(deployment: &str, reference: &EntityRef) -> crate::Result<bool> {
	use aidash_application::registry::system::can_admit_without_catalog_approval;
	let declared = crate::bootstrap::pinned_system_declarations(deployment, reference)?;
	Ok(!declared.is_empty() && declared.iter().all(can_admit_without_catalog_approval))
}

/// Whether the Tenant may use this exact version on this Node: a system declaration
/// that needs no approval, or an enabled approval.
pub(super) async fn usable(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	node: &aidash_domain::nodes::NodeAddress,
	reference: &EntityRef,
) -> Result<bool> {
	if needs_no_approval(node.deployment.as_str(), reference)? {
		// The stored row must exist; its bytes are not compared, because
		// the running build owns its system declarations (ADR 0202).
		definition(tx, reference).await?;
		return Ok(true);
	}
	approved(tx, tenant, &node.node, reference).await
}

/// Whether this Node of the Tenant currently approves this exact version.
pub(crate) async fn approved(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	reference: &EntityRef,
) -> Result<bool> {
	Ok(!AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()))
		.filter(AuthorizationCatalog::field_entry_key().eq(reference.id.clone()))
		.filter(AuthorizationCatalog::field_entry_version().eq(reference.version.clone()))
		.filter(AuthorizationCatalog::field_enabled().eq(true))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)
		.map_err(crate::Error::from)?
		.is_empty())
}

pub(crate) async fn require_current(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	reference: &EntityRef,
) -> crate::Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::query::{Alias, Expr, ExprTrait, Query};
	let query = Query::select()
		.column(Alias::new("entry_id"))
		.from(Alias::new(AuthorizationCatalog::table_name()))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("node").eq(node.as_str()))
		.and_where(Expr::col("entry_id").eq(reference.id.as_str()))
		.and_where(Expr::col("entry_version").eq(reference.version.as_str()))
		.and_where(Expr::col("enabled").eq(true))
		.to_owned();
	if lock_order::late::query_optional(
		&mut **tx,
		LockResource::AuthorizationCatalog,
		vec![LockKey::Text(format!(
			"{}:{}@{}",
			node.as_str(),
			reference.id,
			reference.version
		))],
		LockMode::Share,
		query,
	)
	.await?
	.is_none()
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	Ok(())
}

#[async_trait]
impl CatalogApprovalScope for TenantCatalog<'_> {
	fn tenant(&self) -> &str {
		&self.access.identity.tenant
	}
	fn node(&self) -> &aidash_domain::nodes::NodeAddress {
		&self.node
	}
	fn deployment_scope_orchestrated(&self) -> bool {
		self.deployment_scope_orchestrated
	}
	fn actor(&self) -> &str {
		&self.access.identity.subject
	}
	fn direct_person(&self) -> bool {
		let subject = &self.access.identity.subject;
		self.access.subjects.as_slice() == std::slice::from_ref(subject)
			&& self
				.access
				.snapshot
				.bundle
				.subjects
				.get(subject)
				.is_some_and(|s| s.kind == aidash_domain::policy::SubjectKind::User)
	}
	async fn definition(&mut self, reference: &EntityRef) -> Result<Entry> {
		definition(&mut self.access.tx, reference).await
	}
	async fn approved(&mut self, reference: &EntityRef) -> Result<bool> {
		let tenant = self.access.identity.tenant.clone();
		usable(&mut self.access.tx, &tenant, &self.node, reference).await
	}
	async fn require(&mut self, entry: &Entry, action: &str) -> Result<()> {
		let resource = self.access.resource(
			"registry",
			format!("{}/{}@{}", entry.kind, entry.id, entry.version),
			aidash_application::authorization::catalog::attributes(entry),
		);
		self.access
			.require(&resource, action)
			.await
			.map_err(Into::into)
	}
	async fn require_subject(
		&mut self,
		subject: &str,
		action: &str,
		groups: &BTreeSet<String>,
	) -> Result<()> {
		let resource = self
			.access
			.resource("subject", subject, json!({"groups": groups}));
		self.access
			.require(&resource, action)
			.await
			.map_err(Into::into)
	}
	fn policy(&mut self) -> &mut aidash_domain::policy::PolicyBundle {
		&mut self.access.snapshot.bundle
	}
	async fn save_policy(&mut self) -> Result<()> {
		let tenant = self.access.identity.tenant.clone();
		let subject = self.access.identity.subject.clone();
		let revision = AuthorizationBundle::replace(
			&mut **self.access.tx,
			&tenant,
			self.access.snapshot.revision,
			serde_json::to_value(&self.access.snapshot.bundle)?,
			&subject,
			None,
		)
		.await?;
		self.access.snapshot.revision = revision;
		Ok(())
	}
}

/// Agent versions approved through a Marketplace activation become subjects of
/// the Tenant's policy too, in the default groups (ADR 0062).
pub(crate) async fn admit_agents(
	access: &mut Access,
	node: &aidash_domain::nodes::NodeAddress,
	entries: &[Entry],
) -> Result<()> {
	use aidash_domain::identity::tenant_administration as rules;
	let mut changed = false;
	for entry in entries.iter().filter(|entry| entry.kind == "agent") {
		let subject = aidash_domain::qualified_agent(node, &entry.id, &entry.version);
		if access.snapshot.bundle.subjects.contains_key(&subject) {
			continue;
		}
		let groups = rules::default_agent_groups(&access.snapshot.bundle);
		rules::add_agent_subject(&mut access.snapshot.bundle, &subject, &node.node, &groups)?;
		changed = true;
	}
	if changed {
		TenantCatalog {
			access,
			node: node.clone(),
			deployment_scope_orchestrated: false,
		}
		.save_policy()
		.await?;
	}
	Ok(())
}
