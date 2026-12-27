//! Native adapters for Registry scopes; business admission lives in application.
use super::models::{records, transaction_records};
use crate::apps::execution::models::event_records;
use crate::database::native::Pool;
use crate::{
	Result,
	registry::{Entry, Search},
};
use aidash_application::ports::registry::{
	DefinitionDocument, DefinitionLookup, DefinitionWriter, RegistrationScope, RegistryRead,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::tenancy::TenantName;
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::OrmExecutor;
use serde_json::Value;
use uuid::Uuid;
pub mod agent_plugins;
pub(crate) mod bindings;
pub(crate) mod requests;
pub(crate) mod sql;
pub(crate) mod versions;

/// The scope of one Tenant's Registry (ADR 0029).
fn scope(tenant: &TenantName) -> TenancyScope {
	TenancyScope::Tenant(tenant.clone())
}

#[derive(Clone)]
pub struct Registry {
	pool: Pool,
	deployment: aidash_domain::nodes::DeploymentId,
	provider_credentials: bool,
	plan_connections: bool,
	/// The Deployment's permitted private origins; absent means the settings'.
	keyless: Option<aidash_application::provider_access::KeylessAccess>,
	tenant_secrets: bool,
}
impl Registry {
	pub(crate) fn with_pool(mut self, pool: Pool) -> Self {
		self.pool = pool;
		self
	}

	/// Share the Store's permitted origins, which tests extend after startup.
	pub fn with_keyless_origins(
		mut self,
		origins: aidash_application::provider_access::KeylessAccess,
	) -> Self {
		self.keyless = Some(origins);
		self
	}
	/// Whether definitions may name Tenant Secrets (ADR 0051).
	pub fn with_tenant_secrets(mut self, enabled: bool) -> Self {
		self.tenant_secrets = enabled;
		self
	}
	pub fn with_provider_credentials(mut self, configured: bool) -> Self {
		self.provider_credentials = configured;
		self
	}
	/// Whether `chatgpt` model definitions may be registered (ADR 0007).
	pub fn with_plan_connections(mut self, enabled: bool) -> Self {
		self.plan_connections = enabled;
		self
	}
	pub(crate) fn validation(&self) -> aidash_application::registry::DefinitionValidation {
		let validation = crate::bootstrap::registry_validation()
			.with_provider_credentials(self.provider_credentials)
			.with_plan_connections(self.plan_connections)
			.with_tenant_secrets(self.tenant_secrets);
		match &self.keyless {
			Some(origins) => validation.with_keyless_origins(origins.clone()),
			None => validation,
		}
	}
	/// Writes the built-in definitions into one Tenant's Registry. Tenant
	/// creation also preinstalls the Office Skills, which this does not.
	pub async fn seed(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				seed_tenant(tx, self.deployment.as_str(), tenant).await
			})
			.await
	}
	/// Re-seeds the built-in definitions into every Tenant's Registry, one
	/// Tenant per transaction (ADR 0033).
	pub async fn seed_system(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let listing = TenancyScope::Deployment(DeploymentScopeReason::BuiltInSeeding);
		let tenants = self
			.pool
			.atomic_with(outside, &listing, async |tx| {
				// A Tenant restored within its grace period keeps working with
				// current definitions, but a purged one must not be given back
				// the rows its purge removed.
				let names = crate::apps::identity::models::Tenant::names(tx).await?;
				let purged = crate::apps::identity::repositories::tenant_deletions::purged_of(
					tx,
					names.iter().map(|name| name.to_string()).collect(),
				)
				.await?;
				Ok(names
					.into_iter()
					.filter(|name| !purged.contains(name.as_str()))
					.collect::<Vec<_>>())
			})
			.await?;
		for tenant in tenants {
			let needs_subject =
				self.pool
					.atomic_with(outside, &scope(&tenant), async |tx| {
						use crate::apps::identity::{
							models::AuthorizationBundle, repositories::nodes,
						};
						use aidash_application::registry::system::{agent_subjects, configurator};
						let snapshot =
							match AuthorizationBundle::lock_snapshot(tx, tenant.as_str(), false)
								.await
							{
								Ok(s) => s,
								Err(crate::Error::NotFound(_) | crate::Error::TenantDeleted) => {
									return Ok(false);
								}
								Err(e) => return Err(e),
							};
						Ok(nodes::list_live(tx, tenant.as_str())
							.await?
							.iter()
							.any(|n| {
								std::iter::once((configurator::ID, configurator::VERSION))
									.chain(agent_subjects())
									.any(|(id, version)| {
										!snapshot.bundle.subjects.contains_key(
											&aidash_domain::qualified_agent(
												&self.deployment.node(n.name.clone()),
												id,
												version,
											),
										)
									})
							}))
					})
					.await?;
			if needs_subject {
				self.pool
					.atomic_with(outside, &scope(&tenant), async |tx| {
						use crate::apps::identity::{
							models::AuthorizationBundle, repositories::nodes,
						};
						use aidash_application::registry::system::install_subjects;
						if crate::apps::identity::repositories::tenant_deletions::is_deleted(
							tx,
							tenant.as_str(),
						)
						.await?
						{
							return Ok(());
						}

						let mut snapshot =
							match AuthorizationBundle::lock_snapshot(tx, tenant.as_str(), true)
								.await
							{
								Ok(snapshot) => snapshot,
								Err(crate::Error::NotFound(_) | crate::Error::TenantDeleted) => {
									return Ok(());
								}
								Err(e) => return Err(e),
							};
						let mut changed = false;
						for node in nodes::list_live(tx, tenant.as_str()).await? {
							changed |= install_subjects(
								&mut snapshot.bundle,
								&self.deployment.node(node.name),
							);
						}
						if changed {
							snapshot.bundle.validate()?;
							AuthorizationBundle::replace(
								tx,
								tenant.as_str(),
								snapshot.revision,
								serde_json::to_value(snapshot.bundle)?,
								"tenant-configurator",
								None,
							)
							.await?;
						}
						Ok(())
					})
					.await?;
			}
			self.pool
				.scoped_with(outside, &scope(&tenant), async |tx| {
					// Configurator subjects were seeded above. Carrying other built-ins changes
					// no policy: the shared hold keeps approvals from changing while
					// sources are read, and never waits on the Tenant's running work.
					let snapshot =
						match crate::apps::identity::models::AuthorizationBundle::lock_frozen(
							&mut **tx,
							tenant.as_str(),
							false,
						)
						.await
						{
							Ok(snapshot) => Some(snapshot),
							Err(crate::Error::NotFound(_)) => None,
							Err(error) => return Err(error),
						};
					// A deleted Tenant's policy stays frozen. Restore seeds and carries
					// any missed definitions atomically before making it available again.
					if crate::apps::identity::repositories::tenant_deletions::is_deleted(
						&mut **tx,
						tenant.as_str(),
					)
					.await?
					{
						return Ok(());
					}
					let Some(mut snapshot) = snapshot else {
						// A Tenant without a policy has no approval to carry.
						return Ok(aidash_application::registry::system::seed(
							&mut NativeScope(&mut **tx),
							&crate::bootstrap::registry_validation(),
							self.deployment.as_str(),
							&crate::bootstrap::builtin_app_tools(self.deployment.as_str())?,
						)
						.await?);
					};
					seed_with_carry(tx, &mut snapshot, tenant.as_str(), &self.deployment).await
				})
				.await?;
		}
		Ok(())
	}
	pub fn new(
		pool: impl Into<Pool>,
		deployment: &aidash_domain::nodes::DeploymentId,
	) -> Result<Self> {
		Ok(Self {
			pool: pool.into(),
			deployment: deployment.clone(),
			provider_credentials: false,
			plan_connections: false,
			keyless: None,
			tenant_secrets: false,
		})
	}
	pub async fn get(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		id: &str,
		version: &str,
	) -> Result<Entry> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(OrmScope::new(tx, tenant).definition(id, version).await?)
			})
			.await
	}
	/// The definition an External Agent seat's Run pins, in the Tenant of that Run.
	pub(crate) async fn seat_definition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		seat: &aidash_domain::registry::EntityRef,
	) -> Result<Entry> {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let lookup = TenancyScope::Deployment(DeploymentScopeReason::RunTenant);
		let tenant: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(self.pool.in_scope_with(outside, &lookup))
		.await?;
		let tenant = tenant.ok_or_else(|| crate::Error::NotFound("run".into()))?;
		self.get(outside, &TenantName::new(tenant)?, &seat.id, &seat.version)
			.await
	}
	pub(crate) async fn get_for_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		run: impl Into<aidash_domain::RunMetadata>,
		id: &str,
		version: &str,
	) -> Result<Entry> {
		let run = run.into();
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(aidash_application::registry::get_for_run(
					&mut OrmScope::new(tx, tenant),
					run,
					id,
					version,
				)
				.await?)
			})
			.await
	}
	pub async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		search: &Search,
	) -> Result<Vec<Entry>> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(
					aidash_application::registry::list(&mut OrmScope::new(tx, tenant), search)
						.await?,
				)
			})
			.await
	}
	pub async fn register(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		entry: Entry,
	) -> Result<Entry> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(aidash_application::registry::register(
					&mut OrmScope::new(tx, tenant),
					&self.validation(),
					entry,
					None,
					false,
					self.deployment.as_str(),
				)
				.await?)
			})
			.await
	}
	pub async fn validate_references(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		entry: &Entry,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				validate_references_with(
					tx,
					tenant,
					entry,
					self.deployment.as_str(),
					&self.validation(),
				)
				.await
			})
			.await
	}
	/// The private documents an Agent's definition carries.
	pub(crate) async fn private_documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		entry: &Entry,
	) -> Result<Value> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				private_documents(tx, tenant, entry).await
			})
			.await
	}
	/// Automatic context excludes OnDemand before private payload reads. A
	/// set too large to send whole becomes its table of contents (#624).
	pub(crate) async fn automatic_documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	) -> Result<Value> {
		let budget = aidash_application::registry::personal::reference_budget(snapshot)?;
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(aidash_application::registry::personal::automatic_documents(
					&mut OrmScope::new(tx, tenant),
					&snapshot.bindings,
					&budget,
				)
				.await?)
			})
			.await
	}
	/// The `reference_documents` value for these private Sources under `budget`.
	pub(crate) async fn deliver_documents(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		sources: &[Entry],
		budget: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				Ok(aidash_application::registry::personal::deliver(
					&mut OrmScope::new(tx, tenant),
					sources,
					budget,
				)
				.await?)
			})
			.await
	}
	/// The Reference Documents of these private Sources, with their stored
	/// texts when `texts` is set.
	pub(crate) async fn reference_listed(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		sources: &[Entry],
		texts: bool,
	) -> Result<Vec<aidash_domain::registry::knowledge::delivery::Listed>> {
		self.pool
			.atomic_with(outside, &scope(tenant), async |tx| {
				let mut scope = OrmScope::new(tx, tenant);
				let mut listed =
					aidash_application::registry::personal::listed(&mut scope, sources).await?;
				if texts {
					for source in sources {
						aidash_application::registry::personal::load_texts(
							&mut scope,
							source,
							&mut listed,
						)
						.await?;
					}
				}
				Ok(listed)
			})
			.await
	}
}

/// Startup holds the Tenant's policy shared while seeding and carrying.
struct CarryingSeed<'a> {
	tx: &'a mut crate::database::native::Transaction,
	snapshot: &'a mut aidash_application::authorization::Snapshot,
	tenant: &'a str,
	deployment: &'a aidash_domain::nodes::DeploymentId,
}

pub(crate) async fn seed_with_carry(
	tx: &mut crate::database::native::Transaction,
	snapshot: &mut aidash_application::authorization::Snapshot,
	tenant: &str,
	deployment: &aidash_domain::nodes::DeploymentId,
) -> Result<()> {
	aidash_application::registry::system::seed(
		&mut CarryingSeed {
			tx,
			snapshot,
			tenant,
			deployment,
		},
		&crate::bootstrap::registry_validation(),
		deployment.as_str(),
		&crate::bootstrap::builtin_app_tools(deployment.as_str())?,
	)
	.await?;
	crate::apps::tenant_apps::builtin_placements::ensure(&mut **tx, tenant).await
}

#[async_trait]
impl DefinitionLookup for CarryingSeed<'_> {
	async fn definition(&mut self, id: &str, version: &str) -> aidash_application::Result<Entry> {
		sql::SqlScope(self.tx).definition(id, version).await
	}
}

#[async_trait]
impl DefinitionWriter for CarryingSeed<'_> {
	async fn prepare_seed(
		&mut self,
		entries: &[Entry],
	) -> aidash_application::Result<Vec<(String, String)>> {
		let mut sources = Vec::new();
		for entry in entries {
			sources.extend(
				crate::apps::identity::repositories::catalog_carry::source_keys(
					self.tx,
					self.tenant,
					entry,
				)
				.await?,
			);
		}
		// Lock Node inventory (150) before Registry (1300) whenever carry-over
		// may run; entries without a source leave the inventory lock untouched.
		if !sources.is_empty() {
			crate::apps::identity::repositories::nodes::lock_tenant(&mut **self.tx, self.tenant)
				.await?;
		}
		Ok(sources)
	}
	async fn insert_definition(&mut self, entry: &Entry) -> aidash_application::Result<bool> {
		let inserted = sql::SqlScope(self.tx).insert_definition(entry).await?;
		if inserted {
			crate::apps::identity::repositories::catalog_carry::carry_best_effort(
				&mut crate::apps::identity::repositories::catalog_carry::TenantCarry {
					tx: self.tx,
					snapshot: self.snapshot,
					tenant: self.tenant,
					deployment: self.deployment,
				},
				entry,
			)
			.await?;
		}
		Ok(inserted)
	}
	async fn replace_system_definition(&mut self, entry: &Entry) -> aidash_application::Result<()> {
		sql::SqlScope(self.tx)
			.replace_system_definition(entry)
			.await
	}
}

pub(crate) struct OrmScope<'a, E: OrmExecutor> {
	db: &'a mut E,
	tenant: &'a TenantName,
}
impl<'a, E: OrmExecutor> OrmScope<'a, E> {
	pub(crate) fn new(db: &'a mut E, tenant: &'a TenantName) -> Self {
		Self { db, tenant }
	}
}
#[async_trait]
impl<E: OrmExecutor> DefinitionLookup for OrmScope<'_, E> {
	async fn definition(&mut self, id: &str, version: &str) -> aidash_application::Result<Entry> {
		Ok(serde_json::from_value(
			records::definition(self.db, self.tenant, id, version)
				.await?
				.metadata
				.0,
		)?)
	}
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> aidash_application::Result<Option<aidash_application::ports::bindings::StoredAgentPlugin>>
	{
		agent_plugins::get_of(self.db, self.tenant.as_str(), digest)
			.await
			.map_err(Into::into)
	}
	async fn binding_installation(
		&mut self,
		projection: &aidash_domain::registry::Projection,
	) -> aidash_application::Result<()> {
		bindings::installation(self.db, projection)
			.await
			.map_err(Into::into)
	}
	async fn tenant_secret_hosts(
		&mut self,
		name: &str,
	) -> aidash_application::Result<Option<Vec<String>>> {
		crate::apps::identity::repositories::tenant_secrets::active_hosts_in(
			self.db,
			self.tenant.as_str(),
			name,
		)
		.await
	}
}
#[async_trait]
impl<E: OrmExecutor> DefinitionWriter for OrmScope<'_, E> {
	async fn insert_definition(&mut self, entry: &Entry) -> aidash_application::Result<bool> {
		marketplace_recalls::check_acquisition(self.db, self.tenant.as_str(), entry).await?;
		records::insert_definition(self.db, self.tenant, entry)
			.await
			.map_err(Into::into)
	}
	async fn replace_system_definition(&mut self, entry: &Entry) -> aidash_application::Result<()> {
		records::replace_definition(self.db, self.tenant, entry)
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl<E: OrmExecutor + TransactionExecutor> RegistrationScope for OrmScope<'_, E> {
	async fn assign_id(
		&mut self,
		entry: &mut Entry,
		key: Option<Uuid>,
	) -> aidash_application::Result<()> {
		if key.is_some() {
			return Err(aidash_application::Error::Internal(
				"the node-local registry takes no registration key".into(),
			));
		}
		records::assign_id(self.db, self.tenant, "", entry, None)
			.await
			.map_err(Into::into)
	}
	async fn authorize(&mut self, _: &Entry) -> aidash_application::Result<()> {
		Err(aidash_application::Error::Internal(
			"the node-local registry authorizes no registration".into(),
		))
	}
	async fn append_event(&mut self, kind: &str, payload: Value) -> aidash_application::Result<()> {
		event_records::append(self.db, None, kind, payload)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}
#[async_trait]
impl<E: OrmExecutor> RegistryRead for OrmScope<'_, E> {
	async fn definitions(
		&mut self,
		kind: Option<&str>,
		offset: usize,
		limit: Option<usize>,
	) -> aidash_application::Result<Vec<DefinitionDocument>> {
		Ok(
			records::definitions(self.db, self.tenant, kind, offset, limit)
				.await?
				.into_iter()
				.map(|row| DefinitionDocument {
					id: row.id,
					version: row.version,
					metadata: row.metadata.0,
				})
				.collect(),
		)
	}
	async fn generated(&mut self, id: &str, version: &str) -> aidash_application::Result<bool> {
		crate::apps::execution::generation::models::is_generated_agent(
			self.db,
			self.tenant,
			id,
			version,
		)
		.await
		.map_err(Into::into)
	}
}
/// Reads and writes the Registry of the transaction's Tenant scope.
pub(crate) struct NativeScope<'a>(pub(crate) &'a mut dyn TransactionExecutor);
#[async_trait]
impl DefinitionLookup for NativeScope<'_> {
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> aidash_application::Result<Option<aidash_application::ports::bindings::StoredAgentPlugin>>
	{
		agent_plugins::get(self.0, digest).await.map_err(Into::into)
	}

	async fn binding_installation(
		&mut self,
		p: &aidash_domain::registry::Projection,
	) -> aidash_application::Result<()> {
		bindings::installation_executor(self.0, p)
			.await
			.map_err(Into::into)
	}

	async fn definition(&mut self, id: &str, version: &str) -> aidash_application::Result<Entry> {
		Ok(crate::apps::registry::models::Definition::read_in(self.0, id, version).await?)
	}
	async fn tenant_secret_hosts(
		&mut self,
		name: &str,
	) -> aidash_application::Result<Option<Vec<String>>> {
		crate::apps::identity::repositories::tenant_secrets::active_hosts(self.0, name).await
	}
}
#[async_trait]
impl DefinitionWriter for NativeScope<'_> {
	async fn insert_definition(&mut self, entry: &Entry) -> aidash_application::Result<bool> {
		marketplace_recalls::check_acquisition_native(self.0, entry).await?;
		transaction_records::insert_definition(self.0, entry)
			.await
			.map_err(Into::into)
	}
	async fn replace_system_definition(&mut self, entry: &Entry) -> aidash_application::Result<()> {
		transaction_records::replace_definition(self.0, entry)
			.await
			.map_err(Into::into)
	}
}

/// Writes the built-in definitions into one Tenant's Registry in the caller's
/// transaction, at Tenant creation and at startup. Changed bytes fail.
pub(crate) async fn seed_tenant<E: OrmExecutor>(
	db: &mut E,
	node: &str,
	tenant: &TenantName,
) -> Result<()> {
	Ok(aidash_application::registry::system::seed(
		&mut OrmScope::new(db, tenant),
		&crate::bootstrap::registry_validation(),
		node,
		&crate::bootstrap::builtin_app_tools(node)?,
	)
	.await?)
}

/// Preinstall optional tenant-owned Skills only when creating a Tenant.
pub(crate) async fn preinstall_office_skills<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
) -> Result<()> {
	Ok(aidash_application::registry::office::preinstall(&mut OrmScope::new(db, tenant)).await?)
}

pub(crate) async fn validate_references_with<E: OrmExecutor>(
	db: &mut E,
	tenant: &TenantName,
	entry: &Entry,
	node: &str,
	validation: &aidash_application::registry::DefinitionValidation,
) -> Result<()> {
	Ok(aidash_application::registry::validate_references(
		&mut OrmScope::new(db, tenant),
		validation,
		entry,
		node,
	)
	.await?)
}
pub(crate) async fn register_in(
	tx: &mut crate::database::native::Transaction,
	entry: &Entry,
	node: &str,
	validation: &aidash_application::registry::DefinitionValidation,
) -> Result<bool> {
	Ok(aidash_application::registry::register_definition(
		&mut sql::SqlScope(tx),
		validation,
		entry,
		node,
	)
	.await?)
}

use aidash_application::ports::registry::PrivateKnowledgeRead;
#[async_trait]
impl<E: OrmExecutor> PrivateKnowledgeRead for OrmScope<'_, E> {
	async fn documents(&mut self, entry: &Entry) -> aidash_application::Result<Option<Value>> {
		records::documents(self.db, self.tenant, entry)
			.await
			.map_err(Into::into)
	}
	async fn image_index(&mut self, entry: &Entry) -> aidash_application::Result<Option<Value>> {
		records::image_index(self.db, self.tenant, entry)
			.await
			.map_err(Into::into)
	}
	async fn texts(&mut self, entry: &Entry) -> aidash_application::Result<Vec<(usize, String)>> {
		records::texts(self.db, self.tenant, entry)
			.await
			.map_err(Into::into)
	}
	async fn extractions(
		&mut self,
		entry: &Entry,
	) -> aidash_application::Result<
		Vec<(
			usize,
			aidash_domain::registry::knowledge::extraction::DocumentExtraction,
		)>,
	> {
		crate::apps::registry::models::extraction_records::read(
			self.db,
			self.tenant.as_str(),
			entry,
		)
		.await
		.map_err(Into::into)
	}
}
async fn private_documents<E: OrmExecutor>(
	connection: &mut E,
	tenant: &TenantName,
	entry: &Entry,
) -> Result<Value> {
	let mut sources = vec![];
	if entry.kind == "agent" {
		let input: aidash_domain::registry::bindings::AgentBindings =
			aidash_domain::registry::bindings::AgentBindings::from_stored(entry.config.clone())?;
		let node = entry
			.binding_normalization
			.as_ref()
			.ok_or_else(|| {
				crate::Error::Invalid("Agent lacks registered Binding provenance".into())
			})?
			.registry_deployment
			.as_str();
		for binding in input
			.bindings
			.iter()
			.filter(|b| b.kind == aidash_domain::registry::bindings::BindingKind::Source)
		{
			if binding.target.registry_deployment != node {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let source = records::definition(
				&mut *connection,
				tenant,
				&binding.target.id,
				&binding.target.version,
			)
			.await?;
			let source: Entry = serde_json::from_value(source.metadata.into_inner())?;
			if source.config.get("schema_version").is_none() {
				continue;
			}
			let context: aidash_domain::registry::bindings::sources::NativeContext =
				serde_json::from_value(source.config.clone())?;
			if !matches!(
				context.source,
				aidash_domain::registry::bindings::sources::NativeSource::PrivateReferences { .. }
			) {
				continue;
			}
			sources.push(source);
		}
	} else {
		sources.push(entry.clone());
	}
	// A manual read sees every document whole, its stored text included.
	let mut scope = OrmScope::new(&mut *connection, tenant);
	let mut listed = aidash_application::registry::personal::listed(&mut scope, &sources).await?;
	for source in &sources {
		aidash_application::registry::personal::load_texts(&mut scope, source, &mut listed).await?;
	}
	let documents = listed
		.into_iter()
		.map(|item| item.document)
		.collect::<Vec<_>>();
	Ok(aidash_domain::registry::knowledge::visible_documents(
		&documents,
	)?)
}

pub(crate) mod data_flows;
pub mod marketplace_recalls;
pub mod script_tools;

#[cfg(test)]
#[path = "repositories/system_declarations_tests.rs"]
mod system_declarations_tests;
