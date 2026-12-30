//! Exact installed revisions are admitted under the caller's transaction.
use crate::{
	Error, Result,
	apps::{
		identity::models::AuthorizationCatalog,
		marketplace::models::{InstalledPackage, InstalledRevision},
	},
};
use aidash_application::{
	ports::{
		bindings::{BindingCatalog, StoredAgentPlugin},
		registry::DefinitionLookup,
	},
	registry::bindings::catalog::{LocalCatalog, LookupCatalog},
};
use aidash_domain::registry::{
	Entry,
	bindings::{
		QualifiedRef,
		builtin_agents::{self, optional_tool},
	},
};
use aidash_domain::{
	marketplace::{Installation, Revision, definitions::key},
	registry::Projection,
};
use reinhardt::db::orm::{Model, OrmExecutor};

/// A snapshot needs the same declaration as Catalog authorization. Look up the
/// stored row first so a missing dependency still fails and seeding sees raw rows.
struct SnapshotCatalog<'a>(&'a mut dyn BindingCatalog);

#[async_trait::async_trait]
impl BindingCatalog for SnapshotCatalog<'_> {
	async fn definition(&mut self, reference: &QualifiedRef) -> aidash_application::Result<Entry> {
		let stored = self.0.definition(reference).await?;
		Ok(crate::bootstrap::system_declaration(
			&reference.registry_deployment,
			&reference.id,
			&reference.version,
		)?
		.unwrap_or(stored))
	}

	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> aidash_application::Result<Option<StoredAgentPlugin>> {
		self.0.agent_plugin(digest).await
	}

	async fn installation(&mut self, projection: &Projection) -> aidash_application::Result<()> {
		self.0.installation(projection).await
	}

	async fn source(&mut self, definition: &Entry) -> aidash_application::Result<()> {
		self.0.source(definition).await
	}
}

pub(crate) async fn snapshot(
	tx: &mut crate::database::native::Transaction,
	node: &str,
	agent: &aidash_domain::registry::Entry,
	remote: bool,
	configured: bool,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	snapshot_mode(tx, node, agent, remote, true, configured, None).await
}
struct DiscoveringScope<'a> {
	tx: &'a mut crate::database::native::Transaction,
	discovered: std::collections::BTreeMap<String, Entry>,
}

#[async_trait::async_trait]
impl DefinitionLookup for DiscoveringScope<'_> {
	async fn unsettled_documents(
		&mut self,
		entry: &Entry,
	) -> aidash_application::Result<aidash_domain::registry::knowledge::extraction::Unsettled> {
		super::sql::SqlScope(self.tx)
			.unsettled_documents(entry)
			.await
	}
	async fn definition(&mut self, id: &str, version: &str) -> aidash_application::Result<Entry> {
		if let Some(builtin) =
			aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
		{
			return Ok(builtin);
		}
		let entry = crate::apps::registry::models::Definition::read_in_unlocked(
			&mut **self.tx,
			id,
			version,
		)
		.await?
		.expect("non-builtin definition returns Entry or NotFound");
		self.discovered
			.insert(format!("{id}@{version}"), entry.clone());
		Ok(entry)
	}
	async fn agent_plugin(
		&mut self,
		digest: &str,
	) -> aidash_application::Result<Option<StoredAgentPlugin>> {
		super::sql::SqlScope(self.tx).agent_plugin(digest).await
	}
	async fn binding_installation(
		&mut self,
		projection: &Projection,
	) -> aidash_application::Result<()> {
		super::sql::SqlScope(self.tx)
			.binding_installation(projection)
			.await
	}
	async fn executor_kind(
		&mut self,
		id: &str,
		version: &str,
	) -> aidash_application::Result<Option<String>> {
		match self.definition(id, version).await {
			Ok(entry) => Ok(Some(entry.kind)),
			Err(aidash_application::Error::NotFound(_)) => Ok(None),
			Err(error) => Err(error),
		}
	}
	async fn tenant_secret_hosts(
		&mut self,
		name: &str,
	) -> aidash_application::Result<Option<Vec<String>>> {
		super::sql::SqlScope(self.tx)
			.tenant_secret_hosts(name)
			.await
	}
}

pub(crate) async fn snapshot_mode(
	tx: &mut crate::database::native::Transaction,
	node: &str,
	agent: &aidash_domain::registry::Entry,
	remote: bool,
	foreign: bool,
	configured: bool,
	task_model: Option<&aidash_domain::TaskModel>,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	snapshot_mode_with_embeddings(
		tx,
		node,
		agent,
		remote,
		foreign,
		configured,
		task_model,
		&[],
	)
	.await
	.map(|(snapshot, _)| snapshot)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn snapshot_mode_with_embeddings(
	tx: &mut crate::database::native::Transaction,
	node: &str,
	agent: &aidash_domain::registry::Entry,
	remote: bool,
	foreign: bool,
	configured: bool,
	task_model: Option<&aidash_domain::TaskModel>,
	embedding_refs: &[aidash_application::embedding::EmbeddingRef],
) -> Result<(
	aidash_domain::registry::bindings::BindingSnapshot,
	std::collections::BTreeSet<String>,
)> {
	// Discover the binding closure without taking Registry locks, then lock
	// every referenced Registry (1300) key (plus any Tenant embedding refs) in
	// ascending "{id}@{version}" order and verify none changed (ADR 0256).
	let (snapshot, discovered) = {
		let mut definitions = DiscoveringScope {
			tx,
			discovered: std::collections::BTreeMap::new(),
		};
		let mut catalog = LocalCatalog(LookupCatalog {
			definitions: &mut definitions,
			node,
		});
		let snapshot = aidash_application::registry::bindings::resolve_with_model(
			&mut SnapshotCatalog(if foreign {
				&mut catalog.0
			} else {
				&mut catalog
			}),
			&crate::bootstrap::registry_validation().with_provider_credentials(configured),
			QualifiedRef {
				registry_deployment: node.into(),
				id: agent.id.clone(),
				version: agent.version.clone(),
			},
			agent,
			remote,
			task_model,
		)
		.await?;
		(snapshot, definitions.discovered)
	};
	let mut lock_keys: std::collections::BTreeSet<String> = discovered.keys().cloned().collect();
	let mut embedding_keys: std::collections::BTreeMap<
		String,
		&aidash_application::embedding::EmbeddingRef,
	> = std::collections::BTreeMap::new();
	for reference in embedding_refs {
		let key = format!("{}@{}", reference.id, reference.version);
		lock_keys.insert(key.clone());
		embedding_keys.insert(key, reference);
	}
	let mut embedding_providers = std::collections::BTreeSet::new();
	for key in lock_keys {
		if let Some(expected) = discovered.get(&key) {
			let locked = crate::apps::registry::models::Definition::read_in(
				&mut **tx,
				&expected.id,
				&expected.version,
			)
			.await?;
			if locked != *expected {
				return Err(Error::Conflict(format!(
					"definition {}@{} changed during binding resolution",
					expected.id, expected.version
				)));
			}
			if embedding_keys.contains_key(&key)
				&& let Some(provider) =
					crate::apps::identity::repositories::provider_credentials::embedding_provider_of(
						&locked,
					)? {
				embedding_providers.insert(provider);
			}
		} else if let Some(reference) = embedding_keys.get(&key) {
			match crate::apps::registry::models::Definition::read_in(
				&mut **tx,
				&reference.id,
				&reference.version,
			)
			.await
			{
				Ok(locked) => {
					if let Some(provider) =
						crate::apps::identity::repositories::provider_credentials::embedding_provider_of(
							&locked,
						)? {
						embedding_providers.insert(provider);
					}
				}
				Err(Error::NotFound(_)) => {}
				Err(error) => return Err(error),
			}
		}
	}
	Ok((snapshot, embedding_providers))
}

/// Registration previews check current pointers without a row lease; execution
/// admission uses installation_executor under its caller-owned transaction.
pub(crate) async fn installation<E: OrmExecutor>(
	db: &mut E,
	projection: &Projection,
) -> Result<()> {
	if projection.contract != 1 {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let row = InstalledPackage::objects()
		.filter(InstalledPackage::field_key().eq(projection.installation.clone()))
		.all_with_db(db)
		.await?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let installed: Installation = serde_json::from_value(row.document.0)?;
	if installed.tenant != projection.tenant
		|| installed.active_revision != Some(projection.revision)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let row = InstalledRevision::objects()
		.filter(
			InstalledRevision::field_key()
				.eq(key(&(&projection.installation, projection.revision))),
		)
		.all_with_db(db)
		.await?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let revision: Revision = serde_json::from_value(row.document.0)?;
	let approved = AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(projection.tenant.clone()))
		.filter(AuthorizationCatalog::field_entry_key().eq(revision.entry.id))
		.filter(AuthorizationCatalog::field_entry_version().eq(revision.entry.version))
		.filter(AuthorizationCatalog::field_enabled().eq(true))
		.all_with_db(db)
		.await?;
	if approved.is_empty() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	Ok(())
}

/// Native transaction adapters reuse Marketplace's retained-revision reads.
pub(crate) async fn installation_native(
	tx: &mut crate::database::native::Transaction,
	projection: &Projection,
) -> Result<()> {
	installation_executor(&mut **tx, projection).await
}

/// Framework transactions use the same rows and shared distribution fence.
pub(crate) async fn installation_executor(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	projection: &Projection,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use reinhardt::{
		core::exception::Error as FrameworkError,
		query::{Alias, ColumnRef, Expr, ExprTrait, Query},
	};
	lock_order::queries::advisory_xact_shared_late(
		tx,
		LockResource::AdvisoryDistribution,
		LockKey::Int(74_003_201),
		vec![Expr::value(74_003_201_i64).into()],
	)
	.await?;
	if projection.contract != 1 {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	// A published revision never changes, so it names the approval before either
	// row is locked. The approval ranks before the installation (ADR 0256), and
	// a closure with several installed entries reaches later approvals late.
	let row = InstalledRevision::objects()
		.filter(
			InstalledRevision::field_key()
				.eq(key(&(&projection.installation, projection.revision))),
		)
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let revision: Revision = serde_json::from_value(row.document.0)?;
	let approval = vec![LockKey::Text(format!(
		"{}:{}@{}",
		projection.tenant, revision.entry.id, revision.entry.version
	))];
	let behavior = lock_order::late_in(tx, LockResource::AuthorizationCatalog, &approval).await?;
	let approved = lock_order::query_all(
		tx,
		LockResource::AuthorizationCatalog,
		approval,
		LockMode::Share,
		behavior,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(AuthorizationCatalog::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(&projection.tenant)))
			.and_where(Expr::col("entry_id").eq(Expr::value(&revision.entry.id)))
			.and_where(Expr::col("entry_version").eq(Expr::value(&revision.entry.version)))
			.and_where(Expr::col("enabled").eq(true))
			.order_by(Alias::new("node"), reinhardt::query::Order::Asc)
			.to_owned(),
		None,
		None,
	)
	.await?;
	if approved.is_empty() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	// Validation is read-only. Shared row leases fence activation changes while
	// allowing a Host operation's inherited transaction to recheck the same
	// installed definition without waiting on its own outer authority lease.
	let installation = vec![LockKey::Text(projection.installation.clone())];
	let behavior =
		lock_order::late_in(tx, LockResource::MarketplaceInstallations, &installation).await?;
	let row: InstalledPackage = lock_order::queries::query_optional_model(
		tx,
		LockResource::MarketplaceInstallations,
		installation,
		LockMode::Share,
		behavior,
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(InstalledPackage::table_name()))
			.and_where(Expr::col("key").eq(Expr::value(&projection.installation)))
			.to_owned(),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let installed: Installation = serde_json::from_value(row.document.0)?;
	if installed.tenant != projection.tenant
		|| installed.active_revision != Some(projection.revision)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(())
}

pub(crate) async fn check_task_model(
	store: &crate::store::Store,
	remote: bool,
	access: &mut crate::authorization::access::Access,
	agent: &aidash_domain::registry::Entry,
	selection: Option<&aidash_domain::TaskModel>,
	caller_subjects: &[String],
) -> Result<()> {
	use crate::apps::identity::repositories::catalog_approvals;
	use aidash_domain::TaskModelRefusal::*;
	// An agent with its own model ignores any supplied or inherited selection
	// (`resolve_with_model`), so a model it will never run is not checked.
	if !agent.config["model"].is_null() {
		return Ok(());
	}
	let Some(selection) = selection else {
		if builtin_agents::runs_without_model(&agent.id, &agent.version) {
			return Ok(());
		}
		return Err(TaskModelRequired.into());
	};
	selection.validate().map_err(|error| TaskModelUnusable {
		reasons: vec![error.to_string()],
	})?;
	let model = match catalog_approvals::definition(&mut access.tx, &selection.model).await {
		Ok(model) if model.kind == "model" => model,
		Ok(_) | Err(aidash_application::Error::NotFound(_)) => {
			return Err(TaskModelNotRegistered.into());
		}
		Err(other) => return Err(other.into()),
	};
	let node = access.catalog_node().await?;
	if !catalog_approvals::approved(
		&mut access.tx,
		&access.identity.tenant,
		&node,
		&selection.model,
	)
	.await?
	{
		let tenant = access.identity.tenant.clone();
		let nodes =
			crate::apps::identity::repositories::nodes::list_live(&mut *access.tx, &tenant).await?;
		let previous = std::mem::replace(&mut access.subjects, caller_subjects.to_vec());
		let allowed: Result<bool> = async {
			for target in nodes {
				access.set_node(target.name);
				let resource = access.resource(
					"registry",
					format!("model/{}@{}", model.id, model.version),
					aidash_application::authorization::catalog::attributes(&model),
				);
				if !access.decide_hint(&resource, "catalog.approve").await? {
					return Ok(false);
				}
			}
			Ok(true)
		}
		.await;
		access.set_node(node);
		access.subjects = previous;
		return Err(TaskModelNotApproved {
			model: selection.model.clone(),
			can_approve: allowed?,
		}
		.into());
	}
	match crate::authorization::catalog::entry(access, &selection.model, "model.infer").await {
		Ok(_) => {
			let config = aidash_domain::model::ModelConfig::from_stored(model.config)?;
			match crate::apps::identity::repositories::provider_credentials::check_task_route(
				&mut *access.tx,
				store,
				&access.identity.tenant,
				&access.identity.subject,
				&config,
				selection.reasoning_effort,
				remote,
			)
			.await
			{
				Err(e @ (Error::Invalid(_) | Error::Plan(_))) => Err(TaskModelUnusable {
					reasons: vec![e.to_string()],
				}
				.into()),
				result => result,
			}
		}
		Err(Error::ForbiddenBecause(_) | Error::AuthorityRefused(_)) => Err(TaskModelUnusable {
			reasons: vec!["The current authority cannot use this model".into()],
		}
		.into()),
		Err(error) => Err(error),
	}
}

pub(crate) async fn authorized(
	task_model: Option<&aidash_domain::TaskModel>,
	access: &mut crate::authorization::access::Access,
	entry: &aidash_domain::registry::Entry,
	remote: bool,
	configured: bool,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	authorized_mode(access, entry, remote, configured, false, None, task_model).await
}

/// [`authorized`] for a child agent's closure prepared under its delegating
/// Run's lease, before child admission appends the child to the subject
/// chain: the child's own direct dependencies are checked against the child,
/// not against the delegating agent that still ends the chain.
pub(crate) async fn authorized_child(
	selection: Option<&aidash_domain::TaskModel>,
	access: &mut crate::authorization::access::Access,
	entry: &aidash_domain::registry::Entry,
	configured: bool,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	authorized_mode(access, entry, false, configured, true, None, selection).await
}

/// Resolve the receiver closure while retaining the failed dependency for refusal auditing.
pub(crate) async fn authorized_peer(
	selection: Option<&aidash_domain::TaskModel>,
	access: &mut crate::authorization::access::Access,
	entry: &aidash_domain::registry::Entry,
	configured: bool,
	failure: &mut Option<(aidash_domain::registry::EntityRef, u64)>,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	authorized_mode(
		access,
		entry,
		true,
		configured,
		false,
		Some(failure),
		selection,
	)
	.await
}

async fn authorized_mode(
	access: &mut crate::authorization::access::Access,
	entry: &aidash_domain::registry::Entry,
	remote: bool,
	configured: bool,
	child: bool,
	mut failure: Option<&mut Option<(aidash_domain::registry::EntityRef, u64)>>,
	task_model: Option<&aidash_domain::TaskModel>,
) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
	let node = access.node_id.clone();
	let snapshot = snapshot_mode(
		&mut access.tx,
		&node,
		entry,
		remote,
		false,
		configured,
		task_model,
	)
	.await
	.map_err(|error| match error {
		Error::Invalid(reason) if entry.config["model"].is_null() && task_model.is_some() => {
			aidash_domain::TaskModelRefusal::TaskModelUnusable {
				reasons: vec![reason],
			}
			.into()
		}
		other => other,
	})?;
	if snapshot.task_model.is_some() {
		crate::bootstrap::registry_validation()
			.with_provider_credentials(configured)
			.bound_prompt_headroom(&snapshot, &serde_json::Value::Null)
			.map_err(|error| aidash_domain::TaskModelRefusal::TaskModelUnusable {
				reasons: vec![error.to_string()],
			})?;
	}
	// A delegated agent's own dependencies are checked against that agent.
	let delegated = snapshot.delegated_users()?;
	let root = [snapshot.agent.local()];
	for definition in &snapshot.definitions {
		if definition.identity.registry_deployment != node {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if aidash_domain::registry::bindings::sources::is_selection_decider(&definition.definition)
		{
			// Metadata disclosure remains policy-controlled. Catalog Approval
			// for sending classification state is checked only when needed.
			let resource = crate::authorization::catalog::resource(access, &definition.definition);
			access.require(&resource, "registry.read").await?;
			continue;
		}
		let users = match delegated.get(&definition.identity) {
			Some(users) => users.iter().map(|user| user.local()).collect::<Vec<_>>(),
			// The root agent itself is used by the delegating subject.
			None if child && definition.identity != snapshot.agent => root.to_vec(),
			None => vec![],
		};
		let reference = definition.identity.local();
		let serial = access.decision_serial;
		let current = if optional_tool(&snapshot.agent, &definition.identity)
			|| aidash_application::registry::system::switchable(&definition.definition)
		{
			// Pin readable metadata before the first Catalog Approval. Dispatch
			// still requires the ordinary approval on each use.
			crate::authorization::catalog::readable(access, &reference).await
		} else {
			crate::authorization::catalog::closure_entry(
				access,
				&reference,
				"registry.read",
				&users,
			)
			.await
		};
		let mut current = match current {
			Ok(current) => current,
			Err(error) => {
				if let Some(failure) = failure.as_deref_mut() {
					*failure = Some((reference, serial));
				}
				return Err(error);
			}
		};
		// A Built-in agent is stored without binding normalization; admission
		// normalized the same bindings, so compare it in that form (#1155).
		if current.binding_normalization.is_none() && definition.identity == snapshot.agent {
			current.binding_normalization = definition.definition.binding_normalization.clone();
		}
		if aidash_domain::registry::rules::digest(&serde_json::to_value(&current)?)
			!= definition.digest
		{
			return Err(Error::Conflict(format!(
				"Binding definition changed during admission: {}@{}",
				reference.id, reference.version
			)));
		}
	}
	Ok(snapshot)
}

/// Resolve a preview/template closure in an existing framework transaction.
pub(crate) async fn preview(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	node: &str,
	entry: &aidash_domain::registry::Entry,
	configured: bool,
) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
	preview_mode(tx, node, entry, false, configured).await
}
async fn preview_mode(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	node: &str,
	entry: &aidash_domain::registry::Entry,
	remote: bool,
	configured: bool,
) -> aidash_application::Result<aidash_domain::registry::bindings::BindingSnapshot> {
	aidash_application::registry::bindings::resolve(
		&mut SnapshotCatalog(&mut LocalCatalog(LookupCatalog {
			definitions: &mut super::NativeScope(tx),
			node,
		})),
		&crate::bootstrap::registry_validation().with_provider_credentials(configured),
		QualifiedRef {
			registry_deployment: node.into(),
			id: entry.id.clone(),
			version: entry.version.clone(),
		},
		entry,
		remote,
	)
	.await
}

/// System visibility returns this build's declaration and grants no resource
/// permission. The stored row must exist, but its bytes are not compared: the
/// running build owns its system declarations (ADR 0202), so during a rolling
/// deploy each server serves its own text.
pub(crate) async fn system_definition(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	node: &str,
	reference: &aidash_domain::registry::EntityRef,
) -> crate::Result<aidash_domain::registry::Entry> {
	if let Some(definition) = aidash_domain::registry::bindings::memory_defaults::definition(
		&reference.id,
		&reference.version,
	)? {
		return Ok(definition);
	}
	let entry = crate::bootstrap::system_declaration(node, &reference.id, &reference.version)?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	crate::apps::registry::models::transaction_records::require_definition(
		tx,
		&reference.id,
		&reference.version,
	)
	.await?;
	Ok(entry)
}
