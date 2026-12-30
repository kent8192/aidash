use super::{Authorization, access::Access, identity::SubjectIdentity};
use crate::apps::identity::services::policies::catalog_row;
use crate::{
	Result,
	registry::{EntityRef, Entry, Search},
	store::Store,
};
use aidash_application::OutsideTx;

impl Authorization {
	#[allow(clippy::too_many_arguments)]
	pub async fn set_catalog(
		&self,
		outside: &mut OutsideTx,
		tenant: &str,
		node: &aidash_domain::nodes::NodeName,
		entry: &EntityRef,
		expected_revision: i64,
		enabled: bool,
		actor: &str,
	) -> Result<Binding> {
		aidash_domain::identity::catalog::validate_revision(expected_revision)?;
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		self.pool
			.scoped_with(outside, &scope, async |tx| {
				// Follow ADR 0256 order: AuthorizationBundles (140) -> AdvisoryNodeCreation (150) -> Registry (1300).
				// Check the immutable `kind` without taking a Registry lock before deciding whether to lock Nodes.
				Authorization::load(tx, tenant).await?;

				let model =
					crate::apps::identity::repositories::catalog_approvals::is_model(tx, entry)
						.await?;
				if model {
					crate::apps::identity::repositories::nodes::lock_tenant(&mut **tx, tenant)
						.await?;
				}
				let binding = aidash_application::authorization::catalog::set_catalog(
					&mut crate::bootstrap::catalog_administrator_scope(
						tx,
						aidash_domain::identity::Principal::DeploymentAdministrator,
					),
					tenant,
					node,
					entry,
					expected_revision,
					enabled,
					actor,
				)
				.await?;
				if model {
					use crate::apps::identity::repositories::{catalog_mutation, nodes};
					use aidash_domain::identity::catalog::ApprovalScope;
					catalog_mutation::set_scope(tx, &binding, ApprovalScope::Deployment).await?;
					for target in nodes::list_live(&mut **tx, tenant).await? {
						if target.name == *node {
							continue;
						}
						let row = catalog_row(&mut **tx, tenant, &target.name, entry).await?;
						let revision = row.as_ref().map_or(0, |r| r.revision);
						if row.is_none() && !enabled {
							continue;
						}
						// An administrator's unrestricted write never drops an existing restriction.
						let other = aidash_application::authorization::catalog::set_catalog(
							&mut crate::bootstrap::catalog_administrator_scope(
								tx,
								aidash_domain::identity::Principal::DeploymentAdministrator,
							),
							tenant,
							&target.name,
							entry,
							revision,
							enabled,
							actor,
						)
						.await?;
						catalog_mutation::set_scope(tx, &other, ApprovalScope::Deployment).await?;
					}
				}
				Ok(binding)
			})
			.await
	}

	pub async fn catalog(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		node: &aidash_domain::nodes::NodeName,
	) -> Result<Vec<Binding>> {
		crate::apps::identity::repositories::catalog_mutation::bindings(
			outside, &self.pool, tenant, node,
		)
		.await
	}
}

pub(crate) async fn entry(
	access: &mut Access,
	reference: &EntityRef,
	action: &str,
) -> Result<Entry> {
	aidash_application::authorization::catalog::entry(
		&mut crate::bootstrap::catalog_scope(access),
		reference,
		action,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn resolve(
	access: &mut Access,
	reference: &EntityRef,
	kind: &str,
	action: &str,
) -> Result<Entry> {
	aidash_application::authorization::catalog::resolve(
		&mut crate::bootstrap::catalog_scope(access),
		reference,
		kind,
		action,
	)
	.await
	.map_err(Into::into)
}

/// Pin a Task Model selector before its Task or Run is stored.
pub(crate) async fn pin_task_model(
	access: &mut Access,
	selection: &mut aidash_domain::TaskModel,
) -> Result<()> {
	if selection.model.is_latest() {
		let entry = resolve(access, &selection.model, "model", "registry.read").await?;
		selection.model = EntityRef::from(&entry);
	}
	Ok(())
}

/// [`entry`] for a definition of an executing agent's Binding closure that
/// only the closure agents `users` use directly.
pub(crate) async fn closure_entry(
	access: &mut Access,
	reference: &EntityRef,
	action: &str,
	users: &[EntityRef],
) -> Result<Entry> {
	aidash_application::authorization::catalog::closure_entry(
		&mut crate::bootstrap::catalog_scope(access),
		reference,
		action,
		users,
	)
	.await
	.map_err(Into::into)
}

/// [`entry`] for the call of `tool`: a policy denial is not reported as a Catalog Approval refusal.
pub(crate) async fn tool_entry(
	access: &mut Access,
	reference: &EntityRef,
	action: &str,
	tool: &str,
) -> Result<Entry> {
	aidash_application::authorization::catalog::tool_entry(
		&mut crate::bootstrap::catalog_scope(access),
		reference,
		action,
		tool,
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn participant_tool_entry(
	access: &mut Access,
	reference: &EntityRef,
	tool: &str,
	node: &aidash_domain::nodes::NodeAddress,
	participant: &EntityRef,
) -> Result<Entry> {
	aidash_application::authorization::catalog::participant_tool_entry(
		&mut crate::bootstrap::catalog_scope(access),
		reference,
		tool,
		node,
		participant,
	)
	.await
	.map_err(Into::into)
}

/// Raw rows for just one call to registry_entries and its immediately
/// following catalog reads. Nothing here is a policy or approval decision.
/// A key requested but absent must not cause another query.
#[derive(Default)]
pub(crate) struct PinnedDefinitions {
	asked: std::collections::BTreeSet<(String, String)>,
	found: std::collections::BTreeMap<(String, String), serde_json::Value>,
}

impl PinnedDefinitions {
	pub(crate) async fn load(
		access: &mut Access,
		entries: &[(String, String)],
		deciders: &[(EntityRef, &str)],
	) -> Result<Self> {
		let mut asked = std::collections::BTreeSet::new();
		for (id, version) in entries {
			if aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
				.is_some()
			{
				continue;
			}
			let reference = EntityRef {
				id: id.clone(),
				version: version.clone(),
			};
			let (_, admitted) = read_admission(access, &reference);
			if admitted.is_none() {
				asked.insert((id.clone(), version.clone()));
			}
		}
		// A Decider always rechecks the metadata and the installation, even
		// if its registry.read policy was already checked.
		asked.extend(
			deciders
				.iter()
				.map(|(r, _)| (r.id.clone(), r.version.clone())),
		);
		Self::read(access, asked).await
	}

	/// Lock `asked` and read them, in one statement.
	pub(crate) async fn read(
		access: &mut Access,
		mut asked: std::collections::BTreeSet<(String, String)>,
	) -> Result<Self> {
		access.exclude_preloaded_definitions(&mut asked);
		let found = crate::apps::registry::models::Definition::pinned_in(
			access.tx.native_mut(),
			&access.identity.tenant,
			asked.clone(),
		)
		.await?;
		Ok(Self { asked, found })
	}

	/// Whether this definition is registered and held.
	pub(crate) fn holds(&self, reference: &EntityRef) -> bool {
		self.found
			.contains_key(&(reference.id.clone(), reference.version.clone()))
	}

	pub(crate) fn get(&self, reference: &EntityRef) -> Option<Result<Entry>> {
		let key = (reference.id.clone(), reference.version.clone());
		self.asked.contains(&key).then(|| {
			let value = self.found.get(&key).ok_or_else(|| {
				crate::Error::NotFound(format!("entity {}@{}", reference.id, reference.version))
			})?;
			Ok(serde_json::from_value(value.clone())?)
		})
	}
}

async fn read_definition(
	access: &mut Access,
	reference: &EntityRef,
	pins: Option<&PinnedDefinitions>,
) -> Result<Entry> {
	// Built-in Memory is composed by the Node, not stored as a Registry row
	// (#1022), so the state preload never finds it and must not refuse it.
	if let Some(entry) = aidash_domain::registry::bindings::memory_defaults::definition(
		&reference.id,
		&reference.version,
	)? {
		return Ok(entry);
	}
	let stored = if let Some(entry) = access
		.state_definition(reference)
		.or_else(|| pins.and_then(|pins| pins.get(reference)))
	{
		entry?
	} else {
		crate::apps::registry::models::Definition::read_in(
			&mut **access.tx,
			&reference.id,
			&reference.version,
		)
		.await?
	};
	Ok(
		crate::bootstrap::system_declaration(&access.node_id, &reference.id, &reference.version)?
			.unwrap_or(stored),
	)
}

/// A pinned dormant Decider still needs readable immutable Registry metadata.
/// This path neither acquires Catalog Approval nor records an invocation/read
/// grant; the decision gate must separately authorize every disclosure.
pub(crate) async fn metadata(access: &mut Access, reference: &EntityRef) -> Result<Entry> {
	metadata_from(access, reference, None).await
}

pub(crate) async fn metadata_from(
	access: &mut Access,
	reference: &EntityRef,
	pins: Option<&PinnedDefinitions>,
) -> Result<Entry> {
	let entry = read_definition(access, reference, pins).await?;
	if !aidash_domain::registry::bindings::sources::is_selection_decider(&entry) {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	if let Some(projection) = &entry.installation
		&& (projection.contract != 1 || projection.tenant != access.identity.tenant)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	// Decided once per transaction, like `readable`: a walk reaches the same Decider through
	// every Run that pins it.
	let read_check = access.catalog_admission(
		reference,
		aidash_application::authorization::catalog::READ_CHECK,
	);
	if access.tx.admitted(&read_check).is_none() {
		access
			.require(&resource(access, &entry), "registry.read")
			.await?;
		access.tx.admit(read_check, entry.clone());
	}
	crate::marketplace::check_pinned(access, &entry).await?;
	Ok(entry)
}

/// A definition a Run read, as its reader may see it: `registry.read` decides, and a Catalog
/// Approval or its restriction does not (#769). Unlike [`entry`], this takes no distribution
/// lock, admits no use and leaves the approved set alone ([`read_recorded`] adds to it). A
/// missing definition is `Forbidden`, as for [`entry`].
///
/// The decision is kept for the transaction under its own key, so a walk over many Runs with
/// overlapping Bindings decides each definition once. A read-check result never counts as an
/// approval; a `registry.read` admission already made by [`entry`] counts as a read check.
pub(crate) async fn readable(access: &mut Access, reference: &EntityRef) -> Result<Entry> {
	readable_from(access, reference, None).await
}

fn read_admission(
	access: &Access,
	reference: &EntityRef,
) -> (super::access::CatalogAdmission, Option<Entry>) {
	let read_check = access.catalog_admission(
		reference,
		aidash_application::authorization::catalog::READ_CHECK,
	);
	let entry = access.tx.admitted(&read_check).or_else(|| {
		access
			.tx
			.admitted(&access.catalog_admission(reference, "registry.read"))
	});
	(read_check, entry)
}

async fn readable_from(
	access: &mut Access,
	reference: &EntityRef,
	pins: Option<&PinnedDefinitions>,
) -> Result<Entry> {
	let (read_check, admitted) = read_admission(access, reference);
	if let Some(entry) = admitted {
		return Ok(entry);
	}
	let entry = read_definition(access, reference, pins)
		.await
		.map_err(|error| match error {
			crate::Error::NotFound(_) => {
				crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
			}
			other => other,
		})?;
	if let Some(projection) = &entry.installation
		&& (projection.contract != 1 || projection.tenant != access.identity.tenant)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	access
		.require(&resource(access, &entry), "registry.read")
		.await?;
	access.tx.admit(read_check, entry.clone());
	Ok(entry)
}

/// [`readable`] for a definition a Run recorded as read (its Binding, `agent_discover`, memory).
///
/// A read of the Run's own authority also puts the definition in the set a retained lease may
/// admit a delegated Run from. The read walk used to do this as a side effect of approving each
/// definition; admission still reads the current approval, so membership alone admits nothing.
/// A read under an inherited lease must not enlarge that lease, so it adds nothing there.
pub(crate) async fn read_recorded(
	access: &mut Access,
	reference: &EntityRef,
	pins: &PinnedDefinitions,
) -> Result<Entry> {
	let entry = readable_from(access, reference, Some(pins)).await?;
	if !access.inherited_lease {
		access
			.approved_catalog
			.insert((reference.id.clone(), reference.version.clone()));
	}
	Ok(entry)
}

pub(crate) fn resource(access: &Access, entry: &Entry) -> super::policy::Resource {
	if entry.kind == "tool"
		&& let Ok(descriptor) = serde_json::from_value::<
			aidash_domain::tool::providers::ToolDescriptor,
		>(entry.config.clone())
	{
		let identity = aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: descriptor.registry_deployment,
			id: entry.id.clone(),
			version: entry.version.clone(),
		};
		return access.resource(
			"tool",
			identity.resource_id(),
			aidash_application::authorization::catalog::attributes(entry),
		);
	}
	access.resource(
		&entry.kind,
		&entry.id,
		aidash_application::authorization::catalog::attributes(entry),
	)
}

pub(crate) async fn pin_for_delegation(access: &mut Access) -> Result<()> {
	aidash_application::authorization::catalog::pin_for_delegation(
		&mut crate::bootstrap::catalog_scope(access),
	)
	.await
	.map_err(Into::into)
}

pub(crate) async fn list_in(access: &mut Access, search: &Search) -> Result<Vec<Entry>> {
	aidash_application::authorization::catalog::list(
		&mut crate::bootstrap::catalog_scope(access).for_list(),
		search,
	)
	.await
	.map_err(Into::into)
}

pub async fn list(
	outside: &mut OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	search: &Search,
) -> Result<Vec<Entry>> {
	Access::scoped(outside, store, identity, async |access| {
		list_in(access, search).await
	})
	.await
}

pub async fn get(
	outside: &mut OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	reference: &EntityRef,
) -> Result<Entry> {
	Access::scoped(outside, store, identity, async |access| {
		aidash_application::authorization::catalog::get(
			&mut crate::bootstrap::catalog_scope(access),
			reference,
		)
		.await
		.map_err(Into::into)
	})
	.await
}

pub use crate::apps::identity::serializers::catalog::Binding;
