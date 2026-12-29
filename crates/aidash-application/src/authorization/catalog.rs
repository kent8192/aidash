//! Exact definition admission and discovery share current policy and inherited approval fences.
use crate::{Error, Result, ports::catalog::CatalogScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::catalog::{CatalogRestriction, RestrictionChange},
	registry::{
		EntityRef, Entry, Search,
		rules::{REGISTRY_KINDS, stored_kinds},
	},
};
/// The admission key of a read check that decided `registry.read` without a Catalog Approval.
/// It is separate from the `registry.read` admission of [`entry`] so that a read-only result
/// never counts as an approval; [`admit`] may reuse it to decide `registry.read` once (#769).
pub const READ_CHECK: &str = "registry.read:read-check";
pub async fn entry(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
) -> Result<Entry> {
	admit(scope, reference, action, None, &[]).await
}

/// Resolve a selector under the current Node's Catalog authority. The caller
/// persists the returned definition's reference at its admission boundary.
pub async fn resolve(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	kind: &str,
	action: &str,
) -> Result<Entry> {
	resolve_for(scope, reference, kind, action, &[]).await
}

/// Resolve a dependency for its direct consumers while retaining the caller's
/// policy and credential scope. Apply the restriction to every candidate.
/// `subjects` are the consumers' full subjects, so a caller whose own subject
/// chain names no Agent (the Conductor acts as the requester) can still plan for
/// an Agent. Empty when the caller uses the definition itself.
pub async fn resolve_for(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	kind: &str,
	action: &str,
	subjects: &[String],
) -> Result<Entry> {
	use aidash_domain::registry::{bindings::reference_kind_matches, newest_stable};

	if !reference.is_latest() {
		let entry = consumer_entry(scope, reference, action, subjects).await?;
		return if reference_kind_matches(kind, &entry.kind) {
			Ok(entry)
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		};
	}
	if !scope.lease_holds_locks() {
		scope.distribution_lock().await?;
	}
	let mut candidates = std::collections::BTreeMap::new();
	for document in scope.documents().await? {
		let candidate: Entry = serde_json::from_value(document)?;
		if candidate.id == reference.id && reference_kind_matches(kind, &candidate.kind) {
			candidates.insert(candidate.version.clone(), candidate);
		}
	}
	for version in newest_stable(candidates.keys().map(String::as_str)) {
		let candidate = &candidates[version];
		if !scope.active(candidate).await? {
			continue;
		}
		let candidate = EntityRef::from(candidate);
		let admitted = match consumer_entry(scope, &candidate, action, subjects).await {
			Ok(admitted) => admitted,
			Err(
				Error::ForbiddenBecause(_)
				| Error::AuthorityRefused(_)
				| Error::Refused(_)
				| Error::ToolRefused(_),
			) => continue,
			Err(error) => return Err(error),
		};
		match scope.check_pinned(&admitted).await {
			Ok(()) => return Ok(admitted),
			Err(Error::ForbiddenBecause(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Err(catalog_refusal(action))
}

/// [`entry`] for the named `subjects`, or for the scope's own direct user.
async fn consumer_entry(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	subjects: &[String],
) -> Result<Entry> {
	if subjects.is_empty() {
		return admit(scope, reference, action, None, &[]).await;
	}
	admit_for(scope, reference, action, None, subjects).await
}

/// [`entry`] for a definition pinned in an executing agent's Binding closure.
/// `users` are the closure agents that use it directly
/// ([`BindingSnapshot::delegated_users`]); empty when the executing agent uses
/// it itself. A definition only delegated agents use is pinned as metadata by
/// the executing agent: its restriction must admit those agents, who are
/// checked again as the direct user when their own delegated Runs start.
///
/// [`BindingSnapshot::delegated_users`]: aidash_domain::registry::bindings::BindingSnapshot::delegated_users
pub async fn closure_entry(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	users: &[EntityRef],
) -> Result<Entry> {
	admit(scope, reference, action, None, users).await
}

/// `Forbidden`, with a note that Catalog Approval refused `action`.
fn catalog_refusal(action: &str) -> Error {
	super::refusal_note::set(super::refusal_note::Note::new(
		aidash_domain::tool::RefusalCheck::Catalog,
		Some(action),
	));
	Error::ForbiddenBecause(ForbiddenReason::NotVisible)
}

/// The refusal of a Tenant policy denial met while admitting a Catalog entry for `tool`'s call.
pub fn policy_refusal(tool: &str, action: &str) -> Error {
	Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
		tool: tool.to_owned(),
		check: aidash_domain::tool::RefusalCheck::Policy,
		action: Some(action.to_owned()),
		subject: None,
		call: None,
	}))
}

/// [`entry`] for the call of `tool`. A policy denial becomes [`policy_refusal`].
/// A caller with its own lease can correct an unregistered reference from `NotFound`.
pub async fn tool_entry(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	tool: &str,
) -> Result<Entry> {
	admit(scope, reference, action, Some(tool), &[]).await
}

/// Plan a conducted Participant's tool allowance. Only the Catalog restriction
/// names the Participant (ADR 0095). The requester still needs tool.invoke under
/// the current policy (ADR 0174) and the Run checks the grant again on use.
pub async fn participant_tool_entry(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	tool: &str,
	node: &aidash_domain::nodes::NodeAddress,
	participant: &EntityRef,
) -> Result<Entry> {
	let subject = aidash_domain::qualified_agent(node, &participant.id, &participant.version);
	admit_for(scope, reference, "tool.invoke", Some(tool), &[subject]).await
}

/// Why a Run may not go on using `reference`, one of its Binding's definitions. `entry` is
/// its raw definition, approved or not; the version is named only to a holder of
/// `registry.read` on it. A definition that is still approved is not named at all.
pub async fn use_block(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	entry: Option<&Entry>,
) -> Result<aidash_domain::run_state::RunReadsBlock> {
	use aidash_domain::run_state::RunReadsBlock;
	if scope.document(reference).await?.is_some() {
		return Ok(RunReadsBlock::DefinitionNotUsable);
	}
	let readable = match entry {
		Some(entry) => {
			let resource = scope.resource(entry);
			scope.decide(&resource, "registry.read").await?
		}
		None => false,
	};
	Ok(RunReadsBlock::DefinitionNotApproved {
		definition: readable.then(|| reference.clone()),
	})
}

async fn admit(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	tool: Option<&str>,
	users: &[EntityRef],
) -> Result<Entry> {
	let delegated = users
		.iter()
		.map(|agent| scope.agent_subject(agent))
		.collect::<Option<Vec<_>>>()
		.filter(|subjects| !subjects.is_empty());
	let direct_users = delegated.unwrap_or_else(|| vec![scope.direct_user(reference)]);
	admit_for(scope, reference, action, tool, &direct_users).await
}

async fn admit_for(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	tool: Option<&str>,
	direct_users: &[String],
) -> Result<Entry> {
	use crate::registry::system::{can_admit_without_catalog_approval, may_have_implicit_approval};

	let requires_implicit_approval = scope.inherited_lease() && !scope.approved(reference);
	if requires_implicit_approval && !may_have_implicit_approval(reference) {
		return Err(catalog_refusal(action));
	}
	// A cache hit already holds the distribution lock taken by its first
	// admission in this transaction; a new admission takes it before reading
	// the restriction so a concurrent change cannot slip in between.
	if !scope.lease_holds_locks() && scope.admitted(reference, action).is_none() {
		scope.distribution_lock().await?;
	}
	// The restriction is checked on every use, including a cached or inherited
	// admission: an agent's approved closure does not make a dependency usable
	// by another agent that a delegated Run adds to the subject chain.
	for direct_user in direct_users {
		if !scope.permits_restriction(reference, direct_user).await? {
			// A restriction narrows the Tenant policy; refuse exactly as an
			// unapproved version does, without disclosing the restriction.
			return Err(catalog_refusal(action));
		}
	}
	// The distribution, catalog and policy locks taken by the first admission keep it
	// current for the rest of the scope's transaction; repeating it re-proves nothing.
	if let Some(entry) = scope.admitted(reference, action) {
		if requires_implicit_approval && !can_admit_without_catalog_approval(&entry) {
			return Err(catalog_refusal(action));
		}
		scope.remember(reference);
		return Ok(entry);
	}
	let entry =
		current_definition(scope, reference, action, tool, requires_implicit_approval).await?;
	scope.remember(reference);
	scope.admit(reference, action, &entry);
	Ok(entry)
}

/// The approved definition, when current policy allows `action` on it.
async fn current_definition(
	scope: &mut dyn CatalogScope,
	reference: &EntityRef,
	action: &str,
	tool: Option<&str>,
	requires_implicit_approval: bool,
) -> Result<Entry> {
	let document = match scope.document(reference).await? {
		Some(document) => document,
		None if tool.is_some()
			&& !scope.inherited_lease()
			&& !scope.registered(reference).await? =>
		{
			return Err(Error::NotFound(format!(
				"registry entry {}@{} was not found",
				reference.id, reference.version
			)));
		}
		None => return Err(catalog_refusal(action)),
	};
	let entry: Entry = serde_json::from_value(document)?;
	if requires_implicit_approval
		&& !crate::registry::system::can_admit_without_catalog_approval(&entry)
	{
		return Err(catalog_refusal(action));
	}
	if let Some(projection) = &entry.installation
		&& (projection.contract != 1 || projection.tenant != scope.tenant())
	{
		return Err(catalog_refusal(action));
	}
	let resource = scope.resource(&entry);
	// A read check already decided `registry.read` for this reference under this authority in
	// this transaction: the approval and its document are still read above, the policy
	// decision is not repeated.
	let decided = action == "registry.read" && scope.admitted(reference, READ_CHECK).is_some();
	if !decided {
		scope
			.require(&resource, action)
			.await
			.map_err(|error| match error {
				error @ Error::ForbiddenBecause(_) => {
					tool.map_or(error, |tool| policy_refusal(tool, action))
				}
				error => error,
			})?;
	}
	Ok(entry)
}

pub async fn list(scope: &mut dyn CatalogScope, search: &Search) -> Result<Vec<Entry>> {
	walk(scope, Walk::Discover(search)).await
}

/// Lock the versions a delegated Run may need before opening its transaction. The
/// delegate may be the only subject named by a restriction (ADR 0095). This returns
/// no definitions and grants no use: `admit` still checks each actual direct user.
pub async fn pin_for_delegation(scope: &mut dyn CatalogScope) -> Result<()> {
	walk(scope, Walk::PinForDelegation).await.map(|_| ())
}

enum Walk<'a> {
	Discover(&'a Search),
	PinForDelegation,
}

async fn walk(scope: &mut dyn CatalogScope, purpose: Walk<'_>) -> Result<Vec<Entry>> {
	if !scope.lease_holds_locks() {
		scope.distribution_lock().await?;
	}
	let documents = scope.documents().await?;
	let mut entries = vec![];
	for document in documents {
		let entry: Entry = serde_json::from_value(document)?;
		if !REGISTRY_KINDS.contains(&entry.kind.as_str()) {
			continue;
		}
		let reference = EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		};
		if scope.inherited_lease()
			&& !scope.approved(&reference)
			&& !crate::registry::system::can_admit_without_catalog_approval(&entry)
		{
			continue;
		}
		let direct_user = scope.direct_user(&reference);
		let visible = scope.permits_restriction(&reference, &direct_user).await?;
		if !visible && (scope.inherited_lease() || matches!(purpose, Walk::Discover(_))) {
			continue;
		}
		if !scope.active(&entry).await?
			|| matches!(purpose, Walk::Discover(search) if !search.matches(&entry))
			|| !scope
				.decide(&scope.resource(&entry), "registry.read")
				.await?
		{
			continue;
		}
		if visible {
			scope.remember(&reference);
		}
		match scope.check_pinned(&entry).await {
			Ok(()) if !visible => scope.remember(&reference),
			Ok(()) if matches!(purpose, Walk::Discover(_)) => entries.push(entry),
			Ok(()) | Err(Error::ForbiddenBecause(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(entries)
}
pub async fn get(scope: &mut dyn CatalogScope, reference: &EntityRef) -> Result<Entry> {
	let entry = entry(scope, reference, "registry.read").await?;
	if !stored_kinds().any(|kind| kind == entry.kind) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	scope.check_pinned(&entry).await?;
	Ok(entry)
}
#[cfg(test)]
mod tests;

/// One exact Catalog Approval mutation. Shared with Marketplace activation,
/// whose caller already holds its writer and admission lease.
pub struct CatalogChange<'a> {
	pub tenant: &'a str,
	pub node: &'a aidash_domain::nodes::NodeName,
	pub reference: &'a EntityRef,
	pub expected_revision: i64,
	pub enabled: bool,
	pub restriction: RestrictionChange,
	pub actor: &'a str,
}

/// Apply one mutation. All effects and the resulting history remain in the
/// caller's transaction.
pub async fn set_in_with_restriction(
	scope: &mut dyn crate::ports::catalog::CatalogMutation,
	change: CatalogChange<'_>,
) -> Result<aidash_domain::identity::catalog::Binding> {
	set_in_with_restriction_acknowledged(scope, change, false).await
}

pub(super) fn validate_provider_acknowledgment(
	reference: &EntityRef,
	enabled: bool,
	acknowledged: bool,
) -> Result<()> {
	if enabled
		&& aidash_domain::tool::provider_tools::warning_reference(&reference.id, &reference.version)
		&& !acknowledged
	{
		return Err(Error::Invalid(
			"PROVIDER_TOOL_ACKNOWLEDGMENT_REQUIRED".into(),
		));
	}
	Ok(())
}

pub(super) async fn set_in_with_restriction_acknowledged(
	scope: &mut dyn crate::ports::catalog::CatalogMutation,
	change: CatalogChange<'_>,
	acknowledged: bool,
) -> Result<aidash_domain::identity::catalog::Binding> {
	validate_provider_acknowledgment(change.reference, change.enabled, acknowledged)?;
	let disclosure = if change.enabled && acknowledged {
		aidash_domain::tool::provider_tools::warning_acknowledgment(
			&change.reference.id,
			&change.reference.version,
		)
	} else {
		None
	};
	aidash_domain::identity::catalog::validate_revision(change.expected_revision)?;
	if let RestrictionChange::Replace(Some(restriction)) = &change.restriction {
		restriction.validate()?;
	}
	if !scope.registered(change.reference).await? {
		return Err(Error::NotFound("registry entry".into()));
	}
	let binding = scope
		.compare_and_set(
			change.tenant,
			change.node,
			change.reference,
			change.expected_revision,
			change.enabled,
			change.restriction,
		)
		.await?
		.ok_or_else(|| Error::Conflict("catalog revision changed".into()))?;
	scope
		.history(&binding, change.actor, disclosure.as_deref())
		.await?;
	Ok(binding)
}

/// Create or change an approval without naming a restriction. The stored one
/// stays as it is, so re-enabling never silently widens an approval.
pub async fn set_in(
	scope: &mut dyn crate::ports::catalog::CatalogMutation,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	reference: &EntityRef,
	expected_revision: i64,
	enabled: bool,
	actor: &str,
) -> Result<aidash_domain::identity::catalog::Binding> {
	set_in_preserving(
		scope,
		tenant,
		node,
		reference,
		expected_revision,
		enabled,
		actor,
	)
	.await
}

pub async fn set_in_preserving(
	scope: &mut dyn crate::ports::catalog::CatalogMutation,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	reference: &EntityRef,
	expected_revision: i64,
	enabled: bool,
	actor: &str,
) -> Result<aidash_domain::identity::catalog::Binding> {
	set_in_with_restriction(
		scope,
		CatalogChange {
			tenant,
			node,
			reference,
			expected_revision,
			enabled,
			restriction: RestrictionChange::Preserve,
			actor,
		},
	)
	.await
}

/// Normalize a requested restriction so an empty one is stored as absent.
pub fn restriction_change(restriction: Option<CatalogRestriction>) -> RestrictionChange {
	match restriction {
		Some(restriction) => RestrictionChange::Replace(restriction.normalized()),
		None => RestrictionChange::Preserve,
	}
}

pub async fn set_catalog(
	scope: &mut dyn crate::ports::catalog::CatalogAdministrator,
	tenant: &str,
	node: &aidash_domain::nodes::NodeName,
	reference: &EntityRef,
	expected_revision: i64,
	enabled: bool,
	actor: &str,
) -> Result<aidash_domain::identity::catalog::Binding> {
	set_catalog_with_restriction(
		scope,
		CatalogChange {
			tenant,
			node,
			reference,
			expected_revision,
			enabled,
			restriction: RestrictionChange::Preserve,
			actor,
		},
	)
	.await
}

pub async fn set_catalog_with_restriction(
	scope: &mut dyn crate::ports::catalog::CatalogAdministrator,
	change: CatalogChange<'_>,
) -> Result<aidash_domain::identity::catalog::Binding> {
	super::require_deployment_administrator(scope.principal())?;
	aidash_domain::identity::catalog::validate_revision(change.expected_revision)?;
	scope.load_tenant(change.tenant).await?;
	let definition = scope.definition(change.reference).await?;
	if !aidash_domain::marketplace::installations::catalog_update_allowed(&definition) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	set_in_with_restriction(scope, change).await
}

#[cfg(test)]
mod mutation_tests;

pub mod approvals;
pub mod carry_over;
pub mod review;
pub mod withdrawal;

pub fn attributes(entry: &Entry) -> serde_json::Value {
	serde_json::json!({"version":entry.version,"capabilities":entry.capabilities,"tags":entry.tags,"languages":entry.languages,"config":entry.config})
}
