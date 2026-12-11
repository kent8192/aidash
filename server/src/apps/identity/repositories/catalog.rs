//! Original catalog joins and locks implement portable admission/discovery ports.
use crate::{
	Result,
	authorization::access::Access,
	registry::{EntityRef, Entry},
};
use aidash_application::ports::catalog::CatalogScope;
use aidash_domain::identity::catalog::CatalogRestriction;
use aidash_domain::policy::Resource;
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, JoinType, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, TableRef,
};
use serde_json::Value;
pub(crate) struct NativeCatalog<'a>(pub(crate) &'a mut Access);
fn agent_tail_matches(tail: &str, reference: &EntityRef) -> bool {
	tail == format!("{}@{}", reference.id, reference.version)
}

async fn document(access: &mut Access, reference: &EntityRef) -> Result<Option<Value>> {
	if aidash_application::registry::system::builtin_reference(reference) {
		return system_document(access, reference, None).await.map(Some);
	}
	if (reference.id.starts_with("aidash.") || reference.id.starts_with("provider.openrouter."))
		&& let Some(expected) =
			crate::bootstrap::pinned_system_declarations(&access.node_id, reference)?
				.into_iter()
				.next()
	{
		if aidash_application::registry::system::is_preinstalled(&expected) {
			let settings =
				super::execution_settings::get(&mut **access.tx, &access.identity.tenant).await?;
			if settings.disabled_preinstalled_tools.contains(&reference.id) {
				return Ok(None);
			}
		}
		if aidash_application::registry::system::can_admit_without_catalog_approval(&expected) {
			return system_document(access, reference, None).await.map(Some);
		}
	}
	let node = access.catalog_node().await?;
	let query = if access.inherited_lease {
		Query::select()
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
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("entry_id"),
						)))
						.eq(Expr::cust("$2")),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("entry_version"),
						)))
						.eq(Expr::cust("$3")),
					)
					.add(Expr::col((Alias::new("c"), Alias::new("enabled"))))
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("node"),
						)))
						.eq(Expr::cust("$4")),
					),
			)
			.to_string(PostgresQueryBuilder)
	} else {
		Query::select()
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
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("entry_id"),
						)))
						.eq(Expr::cust("$2")),
					)
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("entry_version"),
						)))
						.eq(Expr::cust("$3")),
					)
					.add(Expr::col((Alias::new("c"), Alias::new("enabled"))))
					.add(
						reinhardt::query::SimpleExpr::from(Expr::col((
							Alias::new("c"),
							Alias::new("node"),
						)))
						.eq(Expr::cust("$4")),
					),
			)
			.lock(LockType::Share)
			.lock_tables([Alias::new("c")])
			.to_string(PostgresQueryBuilder)
	};
	let document: Option<Value> = crate::database::native::query_scalar(&query)
		.bind(&access.identity.tenant)
		.bind(&reference.id)
		.bind(&reference.version)
		.bind(node.as_str())
		.scalar_optional(&mut **access.tx)
		.await?;

	Ok(document)
}
async fn documents(access: &mut Access) -> Result<Vec<Value>> {
	let node = access.catalog_node().await?;
	let query = if access.inherited_lease {
		Query::select()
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
			.to_string(PostgresQueryBuilder)
	} else {
		Query::select()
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
			.lock(LockType::Share)
			.lock_tables([Alias::new("c")])
			.to_string(PostgresQueryBuilder)
	};
	let mut documents: Vec<Value> = crate::database::native::query_scalar(&query)
		.bind(&access.identity.tenant)
		.bind(node.as_str())
		.scalar_all(&mut **access.tx)
		.await?;

	let validation = crate::bootstrap::registry_validation();
	let mut declared =
		aidash_application::registry::system::declarations(&validation, &access.node_id)?;
	declared.extend(
		aidash_application::registry::system::preinstalled_entries(&validation, &access.node_id)?
			.into_iter()
			.filter(aidash_application::registry::system::can_admit_without_catalog_approval),
	);
	let pinned = crate::bootstrap::pinned_system_catalog(&access.node_id)?;
	for entry in declared.into_iter().filter(|entry| {
		!aidash_application::registry::system::is_preinstalled(entry)
			|| aidash_application::registry::system::can_admit_without_catalog_approval(entry)
	}) {
		let reference = EntityRef {
			id: entry.id,
			version: entry.version,
		};
		let document = system_document(access, &reference, Some(&pinned)).await?;
		if !documents.iter().any(|existing| {
			existing["id"] == document["id"] && existing["version"] == document["version"]
		}) {
			documents.push(document);
		}
	}
	let disabled = super::execution_settings::get(&mut **access.tx, &access.identity.tenant)
		.await?
		.disabled_preinstalled_tools;
	documents.retain(|document| {
		document["id"]
			.as_str()
			.is_none_or(|id| !disabled.iter().any(|disabled| disabled == id))
	});
	Ok(documents)
}

/// Reserved spelling alone is insufficient: persisted bytes must match Node composition.
async fn system_document(
	access: &mut Access,
	reference: &EntityRef,
	pinned: Option<&[Entry]>,
) -> Result<Value> {
	if let Some(definition) = aidash_domain::registry::bindings::memory_defaults::definition(
		&reference.id,
		&reference.version,
	)? {
		return Ok(serde_json::to_value(definition)?);
	}
	let catalog;
	let pinned = if let Some(pinned) = pinned {
		pinned
	} else {
		catalog = crate::bootstrap::pinned_system_catalog(&access.node_id)?;
		&catalog
	};
	let mut expected = pinned
		.iter()
		.filter(|entry| entry.id == reference.id && entry.version == reference.version)
		.peekable();
	if expected.peek().is_none() {
		return Err(crate::Error::Forbidden);
	}
	let entry: Entry = if let Some(entry) = access.state_definition(reference) {
		entry?
	} else {
		let stored = crate::apps::registry::models::transaction_records::definition(
			&mut **access.tx,
			&reference.id,
			&reference.version,
		)
		.await?;
		serde_json::from_value(stored.metadata.0)?
	};
	if !expected.any(|expected| expected == &entry) {
		return Err(crate::Error::Conflict(
			"system declaration bytes differ from admitted Node composition".into(),
		));
	}
	Ok(serde_json::to_value(entry)?)
}
#[async_trait]
impl CatalogScope for NativeCatalog<'_> {
	fn tenant(&self) -> &str {
		&self.0.identity.tenant
	}
	fn inherited_lease(&self) -> bool {
		self.0.inherited_lease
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
		let node = self.0.catalog_node().await?;
		// Each user is still judged below. What one walk remembers is the restriction.
		let restriction = match self
			.0
			.state_restriction(node.as_str(), reference)
			.or_else(|| self.0.read_lookups.restriction(node.as_str(), reference))
		{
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
	fn admitted(&self, reference: &EntityRef, action: &str) -> Option<Entry> {
		self.0
			.tx
			.admitted(&self.0.catalog_admission(reference, action))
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
		let rows = documents(self.0).await?;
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
