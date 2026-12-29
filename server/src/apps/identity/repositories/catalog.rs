//! Original catalog joins and locks implement portable admission/discovery ports.
use crate::{
	Result,
	apps::identity::models::AuthorizationCatalog,
	authorization::access::Access,
	database::{
		gateway_locks,
		lock_order::{self, GatewayLock, LockKey, LockMode, LockResource},
	},
	registry::{EntityRef, Entry},
};
use aidash_application::ports::catalog::CatalogScope;
use aidash_domain::identity::catalog::CatalogRestriction;
use aidash_domain::policy::Resource;
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as _;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, TableRef,
};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) struct NativeCatalog<'a>(pub(crate) &'a mut Access, Option<Box<ListRestrictions>>);

/// Only the raw inputs from one listing's FOR SHARE OF c. Missing keys still need
/// a lookup (notably built-ins), while a present SQL NULL is unrestricted.
#[derive(Default)]
struct ListRestrictions {
	tenant: String,
	node: String,
	epoch: u64,
	rows: BTreeMap<(String, String), Option<Value>>,
}

impl<'a> NativeCatalog<'a> {
	pub(crate) fn new(access: &'a mut Access) -> Self {
		Self(access, None)
	}

	pub(crate) fn for_list(mut self) -> Self {
		if !self.0.inherited_lease && !self.0.read_lookups.walking() && !self.0.has_state_preload()
		{
			self.1 = Some(Box::default());
		}
		self
	}
}

fn agent_tail_matches(tail: &str, reference: &EntityRef) -> bool {
	tail == format!("{}@{}", reference.id, reference.version)
}

/// A tool that an app version bundles, whoever published the app.
async fn bundled_tool(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<Option<(aidash_domain::registry::Entry, EntityRef)>> {
	// `<app>.<tool>`: an identifier without a dot names no bundled tool.
	if !reference.id.contains('.') {
		return Ok(None);
	}
	let stored = match access.state_definition(reference) {
		Some(stored) => stored,
		None => {
			crate::apps::registry::models::Definition::read_in(
				&mut **access.tx,
				&reference.id,
				&reference.version,
			)
			.await
		}
	};
	let entry = match stored {
		Ok(entry) => entry,
		Err(crate::Error::NotFound(_)) => return Ok(None),
		Err(error) => return Err(error),
	};
	if entry.kind != "tool" {
		return Ok(None);
	}
	Ok(
		aidash_domain::tool::script::ScriptToolConfig::from_tool(&entry.config)
			.ok()
			.flatten()
			.and_then(|config| config.bundled_app)
			.map(|app| (entry, app)),
	)
}

/// The definition of `reference` where the Node may use it. An app version and
/// its bundled tools are approved in one step (#1657 d30), so a tool follows its
/// app; a built-in app's tool needs no approval, whichever release stored it.
async fn document(access: &mut Access, reference: &EntityRef) -> Result<Option<Value>> {
	if let Some(document) = own_document(access, reference).await? {
		return Ok(Some(document));
	}
	let Some((entry, app)) = bundled_tool(access, reference).await? else {
		return Ok(None);
	};
	if aidash_application::registry::system::is_builtin_app_tool(&entry)
		|| (!decided_alone(access, reference).await? && own_document(access, &app).await?.is_some())
	{
		return Ok(Some(serde_json::to_value(entry)?));
	}
	Ok(None)
}

/// Whether someone decided this version's approval on the Node by itself. A
/// withdrawal of one bundled tool then stands beside its app's approval.
async fn decided_alone(access: &mut Access, reference: &EntityRef) -> Result<bool> {
	let node = access.catalog_node().await?;
	let tenant = access.identity.tenant.clone();
	Ok(
		decision(&mut **access.tx, &tenant, node.as_str(), reference)
			.await?
			.is_some(),
	)
}

/// What was decided about this version on the Node: approved, withdrawn, or
/// nothing yet.
async fn decision(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	reference: &EntityRef,
) -> Result<Option<bool>> {
	let rows = AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant.to_owned()))
		.filter(AuthorizationCatalog::field_entry_key().eq(reference.id.clone()))
		.filter(AuthorizationCatalog::field_entry_version().eq(reference.version.clone()))
		.filter(AuthorizationCatalog::field_node().eq(node.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	Ok((!rows.is_empty()).then(|| rows.iter().any(|row| row.enabled)))
}

/// Whether the Node may still run this Script tool, by the rule of [`document`]:
/// a command that runs already is held to what admitted it.
pub(crate) async fn script_tool_approved(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	entry: &Entry,
	bundled_app: Option<&EntityRef>,
) -> Result<bool> {
	if aidash_application::registry::system::is_builtin_app_tool(entry) {
		return Ok(true);
	}
	if let Some(decided) = decision(&mut *tx, tenant, node, &EntityRef::from(entry)).await? {
		return Ok(decided);
	}
	match bundled_app {
		Some(app) => Ok(decision(tx, tenant, node, app).await? == Some(true)),
		None => Ok(false),
	}
}

/// The Marketplace app whose version bundles `reference`, if one does.
async fn marketplace_app_of(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<Option<EntityRef>> {
	let reserved = ["aidash.", "core.", "provider."];
	if !reference.id.contains('.') || reserved.iter().any(|p| reference.id.starts_with(p)) {
		return Ok(None);
	}
	let entry = crate::apps::registry::models::Definition::read_in_unlocked(
		&mut **access.tx,
		&reference.id,
		&reference.version,
	)
	.await?;
	Ok(entry
		.filter(|entry| entry.kind == "tool")
		.and_then(|entry| {
			aidash_domain::tool::script::ScriptToolConfig::from_tool(&entry.config)
				.ok()
				.flatten()
		})
		.and_then(|config| config.bundled_app))
}

async fn own_document(access: &mut Access, reference: &EntityRef) -> Result<Option<Value>> {
	use aidash_application::registry::system::{
		builtin_reference, can_admit_without_catalog_approval,
	};
	let declared =
		crate::bootstrap::system_declaration(&access.node_id, &reference.id, &reference.version)?;
	if let Some(expected) = &declared {
		if super::execution_settings::tool_disabled(
			&mut **access.tx,
			&access.identity.tenant,
			expected,
		)
		.await?
		{
			return Ok(None);
		}
		if can_admit_without_catalog_approval(expected) {
			return system_document(access, reference, declared).await.map(Some);
		}
	}
	if builtin_reference(reference) {
		return system_document(access, reference, declared).await.map(Some);
	}
	let node = access.catalog_node().await?;
	let query = Query::select()
		.column((Alias::new("r"), Alias::new("metadata")))
		.from_as(Alias::new("authorization_catalog"), Alias::new("c"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("registry"), Alias::new("r")),
			Condition::all()
				.add(Expr::col(("r", "tenant")).equals(("c", "tenant")))
				.add(Expr::col(("r", "id")).equals(("c", "entry_id")))
				.add(Expr::col(("r", "version")).equals(("c", "entry_version"))),
		)
		.and_where(Expr::col(("c", "tenant")).eq(Expr::value(access.identity.tenant.as_str())))
		.and_where(Expr::col(("c", "entry_id")).eq(Expr::value(reference.id.as_str())))
		.and_where(Expr::col(("c", "entry_version")).eq(Expr::value(reference.version.as_str())))
		.and_where(Expr::col(("c", "node")).eq(Expr::value(node.as_str())))
		.and_where(Expr::col(("c", "enabled")))
		.to_owned();
	let row = if !access.lease_holds_locks() && gateway_locks::deployment(&access.tx) {
		let keys = vec![LockKey::Text(format!(
			"{}:{}@{}",
			node.as_str(),
			reference.id,
			reference.version
		))];
		let behavior = lock_order::late(&mut access.tx, LockResource::AuthorizationCatalog, &keys);
		lock_order::query_optional(
			&mut **access.tx,
			LockResource::AuthorizationCatalog,
			keys,
			LockMode::Share,
			behavior,
			query,
			Some(&["c"]),
		)
		.await?
	} else {
		if !access.lease_holds_locks()
			&& !lock_order::gateway_found_late(
				&mut **access.tx,
				GatewayLock::CatalogApproval {
					node: node.as_str().to_owned(),
					entry: reference.id.clone(),
					version: reference.version.clone(),
				},
			)
			.await?
		{
			return Ok(None);
		}
		crate::database::native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **access.tx)
			.await?
	};
	let document: Option<Value> = row.map(|row| row.try_get("metadata")).transpose()?;

	if document.is_some()
		&& let Some(entry) = declared
	{
		return Ok(Some(serde_json::to_value(entry)?));
	}
	Ok(document)
}
async fn documents(
	access: &mut Access,
	mut restrictions: Option<&mut ListRestrictions>,
) -> Result<Vec<Value>> {
	let node = access.catalog_node().await?;
	let mut documents: Vec<Value> = if access.lease_holds_locks() {
		let query = Query::select()
			.column((Alias::new("r"), Alias::new("metadata")))
			.from_as(Alias::new("authorization_catalog"), Alias::new("c"))
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("registry"), Alias::new("r")),
				Condition::all()
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("tenant"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("tenant")))),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("id"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("entry_id")))),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("version"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("entry_version")))),
					),
			)
			.and_where(
				Condition::all()
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("tenant"),
						)))
						.eq(Expr::cust("$1")),
					)
					.add(Expr::col((Alias::new("c"), Alias::new("enabled"))))
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("node"),
						)))
						.eq(Expr::cust("$2")),
					),
			)
			.order_by((Alias::new("c"), Alias::new("entry_id")), Order::Asc)
			.order_by((Alias::new("c"), Alias::new("entry_version")), Order::Asc)
			.to_string(PostgresQueryBuilder);
		crate::database::native::query_scalar(&query)
			.bind(&access.identity.tenant)
			.bind(node.as_str())
			.scalar_all(&mut **access.tx)
			.await?
	} else {
		let mut query = Query::select()
			.column((Alias::new("r"), Alias::new("metadata")))
			.from_as(Alias::new("authorization_catalog"), Alias::new("c"))
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("registry"), Alias::new("r")),
				Condition::all()
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("tenant"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("tenant")))),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("id"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("entry_id")))),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("r"),
							Alias::new("version"),
						)))
						.eq(Expr::col((Alias::new("c"), Alias::new("entry_version")))),
					),
			)
			.and_where(
				Condition::all()
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("tenant"),
						)))
						.eq(Expr::value(access.identity.tenant.as_str())),
					)
					.add(Expr::col((Alias::new("c"), Alias::new("enabled"))))
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("node"),
						)))
						.eq(Expr::value(node.as_str())),
					),
			)
			.order_by((Alias::new("c"), Alias::new("entry_id")), Order::Asc)
			.order_by((Alias::new("c"), Alias::new("entry_version")), Order::Asc)
			.to_owned();

		if let Some(list) = restrictions.as_deref_mut() {
			list.tenant.clone_from(&access.identity.tenant);
			list.node = node.to_string();
			list.epoch = access.tx.lock_epoch();
			query.columns(["entry_id", "entry_version", "restriction"].map(|column| ("c", column)));
		}
		let keys = vec![LockKey::Text(format!("{}:*", node.as_str()))];
		let behavior = lock_order::late(&mut access.tx, LockResource::AuthorizationCatalog, &keys);
		lock_order::query_all(
			&mut **access.tx,
			LockResource::AuthorizationCatalog,
			keys,
			LockMode::Share,
			behavior,
			query,
			Some(&["c"]),
			None,
		)
		.await?
		.into_iter()
		.map(|row| {
			if let Some(list) = restrictions.as_deref_mut() {
				let key = (row.try_get("entry_id")?, row.try_get("entry_version")?);
				list.rows.insert(key, row.try_get("restriction")?);
			}
			row.try_get("metadata")
		})
		.collect::<Result<Vec<Value>>>()?
	};

	// The approvals (920) precede the built-in definitions (1300) they name.
	if access.has_state_preload() {
		access.prepare_state_builtin_definitions().await?;
	}
	// Hold the build's declarations across the read even if a concurrent
	// request for another Deployment replaces the shared cache.
	let pinned = crate::bootstrap::pinned_system_catalog(&access.node_id)?;
	// The join proves the approved version exists, including historical
	// versions that the current build no longer lists by default.
	for document in &mut documents {
		if let (Some(id), Some(version)) = (document["id"].as_str(), document["version"].as_str())
			&& let Some(entry) = pinned
				.iter()
				.find(|entry| entry.id == id && entry.version == version)
		{
			*document = serde_json::to_value(entry)?;
		}
	}
	let validation = crate::bootstrap::registry_validation();
	let mut declared =
		aidash_application::registry::system::declarations(&validation, &access.node_id)?;
	declared.extend(
		aidash_application::registry::system::preinstalled_entries(&validation, &access.node_id)?
			.into_iter()
			.filter(aidash_application::registry::system::can_admit_without_catalog_approval),
	);
	declared.extend(crate::bootstrap::builtin_app_tools(&access.node_id)?);
	declared.sort_by(|left, right| {
		format!("{}@{}", left.id, left.version).cmp(&format!("{}@{}", right.id, right.version))
	});
	for entry in declared.into_iter().filter(|entry| {
		!aidash_application::registry::system::is_preinstalled(entry)
			|| aidash_application::registry::system::can_admit_without_catalog_approval(entry)
	}) {
		let reference = EntityRef::from(&entry);
		if !documents.iter().any(|existing| {
			existing["id"] == reference.id && existing["version"] == reference.version
		}) {
			documents.push(system_document(access, &reference, Some(entry)).await?);
		}
	}
	let disabled = super::execution_settings::disabled_preinstalled_tools(
		&mut **access.tx,
		&access.identity.tenant,
	)
	.await?;
	documents.retain(|document| {
		document["id"]
			.as_str()
			.is_none_or(|id| !aidash_domain::tool::preinstalled::disabled(id, &disabled))
	});
	Ok(documents)
}

/// A reserved name needs a declaration from this build and a registered row.
async fn system_document(
	access: &mut Access,
	reference: &EntityRef,
	declared: Option<Entry>,
) -> Result<Value> {
	if let Some(definition) = aidash_domain::registry::bindings::memory_defaults::definition(
		&reference.id,
		&reference.version,
	)? {
		return Ok(serde_json::to_value(definition)?);
	}
	let entry = match declared {
		Some(entry) => entry,
		None => crate::bootstrap::system_declaration(
			&access.node_id,
			&reference.id,
			&reference.version,
		)?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?,
	};
	if let Some(stored) = access.state_definition(reference) {
		stored?;
	} else {
		crate::apps::registry::models::transaction_records::require_definition(
			&mut **access.tx,
			&reference.id,
			&reference.version,
		)
		.await?;
	}
	Ok(serde_json::to_value(entry)?)
}
impl NativeCatalog<'_> {
	/// Whether the restriction on this version's own approval lets the user in.
	async fn permits_own_restriction(
		&mut self,
		reference: &EntityRef,
		direct_user: &str,
	) -> aidash_application::Result<bool> {
		let node = self.0.catalog_node().await?;
		// Each user is still judged below. What one walk remembers is the restriction.
		let restriction = match self
			.0
			.state_restriction(node.as_str(), reference)
			.or_else(|| self.0.read_lookups.restriction(node.as_str(), reference))
			.or_else(|| {
				let list = self.1.as_ref()?;
				if list.tenant != self.0.identity.tenant
					|| list.node != node.as_str()
					|| list.epoch != self.0.tx.lock_epoch()
				{
					return None;
				}
				list.rows
					.get(&(reference.id.clone(), reference.version.clone()))
					.cloned()
			}) {
			Some(restriction) => restriction,
			None => {
				let restriction: Option<Value> = crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("restriction"))
						.from(Alias::new("authorization_catalog"))
						.and_where(Expr::col(Alias::new("tenant")).eq(Expr::cust("$1")))
						.and_where(Expr::col(Alias::new("entry_id")).eq(Expr::cust("$2")))
						.and_where(Expr::col(Alias::new("entry_version")).eq(Expr::cust("$3")))
						.and_where(Expr::col(Alias::new("node")).eq(Expr::cust("$4")))
						.and_where(Expr::col(Alias::new("enabled")))
						.to_string(PostgresQueryBuilder),
				)
				.bind(&self.0.identity.tenant)
				.bind(&reference.id)
				.bind(&reference.version)
				.bind(node.as_str())
				.scalar_optional(&mut **self.0.tx)
				.await?;
				self.0
					.read_lookups
					.remember_restriction(node.as_str(), reference, &restriction);
				restriction
			}
		};
		let Some(restriction) = restriction.filter(|value| !value.is_null()) else {
			return Ok(true);
		};
		let restriction: CatalogRestriction =
			serde_json::from_value(restriction).map_err(aidash_application::Error::from)?;
		let groups = self
			.0
			.snapshot
			.bundle
			.subjects
			.get(direct_user)
			.map(|subject| subject.groups.clone())
			.unwrap_or_default();
		Ok(restriction.allows(direct_user, &groups))
	}
}

#[async_trait]
impl CatalogScope for NativeCatalog<'_> {
	fn tenant(&self) -> &str {
		&self.0.identity.tenant
	}
	fn inherited_lease(&self) -> bool {
		self.0.inherited_lease
	}
	fn lease_holds_locks(&self) -> bool {
		self.0.lease_holds_locks()
	}
	fn approved(&self, reference: &EntityRef) -> bool {
		self.0
			.approved_catalog
			.contains(&(reference.id.clone(), reference.version.clone()))
	}
	fn remember(&mut self, reference: &EntityRef) {
		self.0
			.approved_catalog
			.insert((reference.id.clone(), reference.version.clone()));
	}
	fn direct_user(&self, reference: &EntityRef) -> String {
		// A Run's subject chain ends with the agent that is executing. The
		// agent version itself is used by the subject before it (whoever
		// started or delegated the Run); a dependency is used by the agent.
		let identity = self.0.identity.subject.clone();
		let Some(last) = self.0.subjects.last() else {
			return identity;
		};
		let agent = last
			.rsplit_once("/agents/")
			.is_some_and(|(_, tail)| agent_tail_matches(tail, reference));
		if agent {
			self.0
				.subjects
				.iter()
				.rev()
				.nth(1)
				.cloned()
				.unwrap_or(identity)
		} else {
			last.clone()
		}
	}
	fn agent_subject(&self, agent: &EntityRef) -> Option<String> {
		// Closure agents run on the executing agent's Node.
		let (node, _) = self.0.subjects.last()?.rsplit_once("/agents/")?;
		Some(aidash_domain::agent_subject(
			node,
			&agent.id,
			&agent.version,
		))
	}
	async fn permits_restriction(
		&mut self,
		reference: &EntityRef,
		direct_user: &str,
	) -> aidash_application::Result<bool> {
		if !self.permits_own_restriction(reference, direct_user).await? {
			return Ok(false);
		}
		// A bundled tool is approved with its app version, so whoever that
		// approval leaves out may not use the tool either.
		match marketplace_app_of(self.0, reference).await? {
			Some(app) => self.permits_own_restriction(&app, direct_user).await,
			None => Ok(true),
		}
	}
	fn admitted(&self, reference: &EntityRef, action: &str) -> Option<Entry> {
		// Approval caching does not pin a Tenant's execution settings.
		self.0
			.tx
			.admitted(&self.0.catalog_admission(reference, action))
			.filter(|entry| !aidash_application::registry::system::switchable(entry))
	}
	fn admit(&mut self, reference: &EntityRef, action: &str, entry: &Entry) {
		let admission = self.0.catalog_admission(reference, action);
		self.0.tx.admit(admission, entry.clone());
	}
	async fn distribution_lock(&mut self) -> aidash_application::Result<()> {
		// The state preload is scoped to this transaction. Its shared lock was
		// already taken before loading Catalog rows and is invalidated on rollback.
		if self.0.has_state_preload() && self.0.tx.distribution_hold().held() {
			return Ok(());
		}
		crate::marketplace::lock_catalog(&mut self.0.tx, false)
			.await
			.map_err(Into::into)
	}
	async fn document(
		&mut self,
		reference: &EntityRef,
	) -> aidash_application::Result<Option<Value>> {
		if self.0.has_state_preload()
			&& !reference.id.starts_with("aidash.")
			&& !reference.id.starts_with("provider.openrouter.")
		{
			let node = self.0.catalog_node().await?;
			if let Some(document) = self.0.state_catalog_document(node.as_str(), reference) {
				return Ok(document);
			}
		}
		document(self.0, reference).await.map_err(Into::into)
	}
	async fn registered(&mut self, reference: &EntityRef) -> aidash_application::Result<bool> {
		let query = Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::cust("1"))
					.from(Alias::new("registry"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::cust("$1")))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::cust("$2")))
					.and_where(Expr::col(Alias::new("version")).eq(Expr::cust("$3")))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query_scalar(&query)
			.bind(&self.0.identity.tenant)
			.bind(&reference.id)
			.bind(&reference.version)
			.scalar_one(&mut **self.0.tx)
			.await
			.map_err(Into::into)
	}
	async fn documents(&mut self) -> aidash_application::Result<Vec<Value>> {
		let rows = documents(self.0, self.1.as_deref_mut()).await?;
		self.0.prepare_state_restrictions().await?;
		self.0.remember_state_documents(&rows).await?;
		self.0.prepare_state_marketplace(&rows).await?;
		Ok(rows)
	}
	fn resource(&self, entry: &Entry) -> Resource {
		crate::authorization::catalog::resource(self.0, entry)
	}
	async fn require(
		&mut self,
		resource: &Resource,
		action: &str,
	) -> aidash_application::Result<()> {
		self.0.require(resource, action).await.map_err(Into::into)
	}
	async fn decide(
		&mut self,
		resource: &Resource,
		action: &str,
	) -> aidash_application::Result<bool> {
		self.0.decide(resource, action).await.map_err(Into::into)
	}
	async fn active(&mut self, entry: &Entry) -> aidash_application::Result<bool> {
		crate::marketplace::active(self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn check_pinned(&mut self, entry: &Entry) -> aidash_application::Result<()> {
		crate::marketplace::check_pinned(self.0, entry)
			.await
			.map_err(Into::into)
	}
}
