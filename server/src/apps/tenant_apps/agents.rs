//! The Agents an app asks: what its approver sees and chooses, which Agent a
//! place asks now, and who is told when one can no longer be used (#1658 d46).
use super::{
	builtins,
	repository::{self, StoredAppVersion},
};
use crate::apps::collections::{
	aidash_data::insert_notification, aidash_models::AppNotificationRow, service::open_app_access,
};
use crate::apps::identity::models::AuthorizationCatalog;
use crate::apps::registry::{
	models::Definition,
	repositories::{bindings, marketplace_recalls},
};
use crate::authorization::{access::Access, catalog, identity::SubjectIdentity};
use crate::store::Store;
use crate::{Error, Result};
use aidash_application::{
	authorization::{
		catalog::{
			approvals::{self, Approval},
			review::{AppReview, AppReviewAgent, AppReviewTool},
		},
		execution::require_agent,
	},
	registry::system,
};
use aidash_domain::{
	app_api::AppCallerScope,
	apps::{AppManifest, ChosenAgents, REGISTRY_KIND, choose_agents},
	identity::{tenancy::has_unconditional_administrator, tenant_administration::NODE_USE},
	nodes::{DeploymentId, NodeName},
	policy::SubjectKind,
	qualified_agent,
	registry::{AgentConfig, EntityRef, Entry, newest_stable},
};
use async_graphql::SimpleObject;
use chrono::Utc;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::Model;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Where a Tenant Administrator manages apps.
const APPS_PAGE: &str = "/settings?view=apps";

/// The choices made for the approved versions of an app, the version under
/// approval last so that its own choices win.
fn kept_agents(versions: &[StoredAppVersion], version: &str) -> ChosenAgents {
	let mut approved: Vec<_> = versions
		.iter()
		.filter(|stored| stored.approved_at.is_some())
		.collect();
	approved.sort_by_key(|stored| (stored.manifest.version == version, stored.approved_at));
	approved
		.into_iter()
		.flat_map(|stored| stored.chosen_agents.clone())
		.collect()
}

/// What the approver of `entry` reads, when it is an app version.
pub(crate) async fn review(access: &mut Access, entry: &Entry) -> Result<Option<AppReview>> {
	if entry.kind != REGISTRY_KIND {
		return Ok(None);
	}
	let tenant = access.identity.tenant.clone();
	let versions =
		repository::list_app_versions(access.tx.native_mut(), &tenant, &entry.id).await?;
	let stored = versions
		.iter()
		.find(|stored| stored.manifest.version == entry.version)
		.ok_or_else(|| Error::NotFound("app version".into()))?;
	let kept = kept_agents(&versions, &entry.version);
	let manifest = &stored.manifest;
	let open = manifest
		.agents
		.iter()
		.any(|place| place.agent.is_none() && !kept.contains_key(&place.id));
	Ok(Some(AppReview {
		builtin_agents: if open {
			builtin_agents(&access.node_id)?
				.into_iter()
				.map(|agent| agent.id)
				.collect()
		} else {
			Vec::new()
		},
		effects: manifest.declared_effects.clone(),
		nodes: stored
			.allowed_nodes
			.as_ref()
			.map(|nodes| nodes.iter().map(ToString::to_string).collect()),
		agents: manifest
			.agents
			.iter()
			.map(|place| AppReviewAgent {
				id: place.id.clone(),
				purpose: place.purpose.clone(),
				agent: place.agent.clone(),
				kept: match place.agent {
					Some(_) => None,
					None => kept.get(&place.id).cloned(),
				},
			})
			.collect(),
		tools: manifest
			.bundled_tools
			.iter()
			.map(|tool| AppReviewTool {
				name: tool.name.clone(),
				description: tool.description.clone(),
				effects: tool.declared_effects.clone(),
			})
			.collect(),
	}))
}

/// The built-in Agents an app may ask. They need no approval. The Conductor and
/// the Tenant Configurator do no work for an app.
fn builtin_agents(deployment: &str) -> Result<Vec<Entry>> {
	Ok(
		system::declarations(&crate::bootstrap::registry_validation(), deployment)?
			.into_iter()
			.filter(|entry| {
				entry.kind == "agent"
					&& system::approval_exempt(entry)
					&& ![system::conductor::ID, system::configurator::ID]
						.contains(&entry.id.as_str())
			})
			.collect(),
	)
}

async fn definition(access: &mut Access, reference: &EntityRef) -> Result<Option<Entry>> {
	match Definition::read_in_unlocked(&mut **access.tx, &reference.id, &reference.version).await {
		Ok(entry) => Ok(entry),
		Err(Error::NotFound(_)) => Ok(None),
		Err(error) => Err(error),
	}
}

/// The versions of `id` that `node`, or some Node, approves.
async fn approved_versions(
	access: &mut Access,
	node: Option<&NodeName>,
	id: &str,
) -> Result<BTreeSet<String>> {
	let mut rows = AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(access.identity.tenant.clone()))
		.filter(AuthorizationCatalog::field_entry_key().eq(id.to_owned()))
		.filter(AuthorizationCatalog::field_enabled().eq(true));
	if let Some(node) = node {
		rows = rows.filter(AuthorizationCatalog::field_node().eq(node.as_str().to_owned()));
	}
	Ok(rows
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.map(|row| row.entry_version)
		.collect())
}

/// The Agent `name` stands for where `node`, or some Node, lets an app ask it:
/// the newest version that is approved or built in, as a start resolves it.
async fn approved(
	access: &mut Access,
	node: Option<&NodeName>,
	name: &str,
) -> Result<Option<Entry>> {
	let Some(agent) = EntityRef::parse_short(name) else {
		return Ok(None);
	};
	let mut versions = approved_versions(access, node, &agent.id).await?;
	versions.extend(
		builtin_agents(&access.node_id)?
			.into_iter()
			.filter(|entry| entry.id == agent.id)
			.map(|entry| entry.version),
	);
	let wanted = if agent.is_latest() {
		newest_stable(versions.iter().map(String::as_str))
	} else {
		versions
			.get(&agent.version)
			.map(String::as_str)
			.into_iter()
			.collect()
	};
	for version in wanted {
		let version = EntityRef {
			id: agent.id.clone(),
			version: version.to_owned(),
		};
		if let Some(entry) = definition(access, &version).await?
			&& entry.kind == "agent"
		{
			return Ok(Some(entry));
		}
	}
	Ok(None)
}

/// Everything `agent` needs to work, such as its model and tools, with what
/// those need. A definition that is gone is None.
async fn needs(access: &mut Access, agent: &Entry) -> Result<Vec<(EntityRef, Option<Entry>)>> {
	let deployment = access.node_id.clone();
	let mut open = approvals::dependencies(agent, &deployment)?;
	let mut seen = BTreeSet::new();
	let mut needed = Vec::new();
	while let Some(reference) = open.pop() {
		if !seen.insert((reference.id.clone(), reference.version.clone())) {
			continue;
		}
		let entry = definition(access, &reference).await?;
		if let Some(entry) = &entry {
			open.extend(approvals::dependencies(entry, &deployment)?);
		}
		needed.push((reference, entry));
	}
	Ok(needed)
}

/// Brings the stored app versions in line with approvals just decided on `node`:
/// an approved one gets its Agents and Script tools, and one no Node approves any
/// more is no longer served. Entries that are no app version are left alone.
pub(crate) async fn settle_approvals(
	access: &mut Access,
	deployment: &DeploymentId,
	node: &NodeName,
	decided: &[Approval],
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	// A Recall changes app versions without the policy lease this transaction has.
	let mut apps = BTreeSet::new();
	for approval in decided {
		if repository::get_app_version(
			access.tx.native_mut(),
			&tenant,
			&approval.entry.id,
			&approval.entry.version,
		)
		.await?
		.is_some()
		{
			apps.insert((tenant.clone(), approval.entry.id.clone()));
		}
	}
	repository::lock_apps(&mut **access.tx, apps, true).await?;
	for approval in decided {
		let versions =
			repository::list_app_versions(access.tx.native_mut(), &tenant, &approval.entry.id)
				.await?;
		let Some(mut stored) = versions
			.iter()
			.find(|stored| stored.manifest.version == approval.entry.version)
			.cloned()
		else {
			continue;
		};
		if approval.enabled {
			if stored.withdrawn {
				return Err(Error::Conflict(format!(
					"app '{}@{}' has been withdrawn",
					approval.entry.id, approval.entry.version
				)));
			}
			let kept = kept_agents(&versions, &approval.entry.version);
			let chosen = choose_agents(&stored.manifest.agents, &kept, &approval.agents)?;
			for (place, agent) in chosen
				.iter()
				.filter(|(place, _)| !kept.contains_key(*place))
			{
				if approved(access, Some(node), agent).await?.is_none() {
					return Err(Error::Invalid(format!(
						"the Agent '{agent}' chosen for '{place}' is not approved on Node '{node}'"
					)));
				}
			}
			stored.chosen_agents = chosen;
			stored.approved = true;
			stored.approved_at = Some(Utc::now());
		} else {
			stored.approved = approved_somewhere(access, &approval.entry).await?;
		}
		repository::update_app_version(&mut **access.tx, &tenant, &stored).await?;
		if approval.enabled && !stored.manifest.bundled_tools.is_empty() {
			repository::register_bundled_script_tools(
				&mut **access.tx,
				&tenant,
				&stored.manifest,
				deployment.as_str(),
				&stored.bundled_tool_sources,
			)
			.await?;
		}
	}
	Ok(())
}

async fn approved_somewhere(access: &mut Access, entry: &EntityRef) -> Result<bool> {
	let tenant = access.identity.tenant.clone();
	Ok(!AuthorizationCatalog::objects()
		.filter(AuthorizationCatalog::field_tenant().eq(tenant))
		.filter(AuthorizationCatalog::field_entry_key().eq(entry.id.clone()))
		.filter(AuthorizationCatalog::field_entry_version().eq(entry.version.clone()))
		.filter(AuthorizationCatalog::field_enabled().eq(true))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(FrameworkError::from)?
		.is_empty())
}

/// The manifest and choices of an app version, built in or stored.
async fn version(
	access: &mut Access,
	app_id: &str,
	version: &str,
) -> Result<Option<(AppManifest, ChosenAgents)>> {
	if let Some(package) = builtins::find_builtin(builtins::shipped()?, app_id) {
		return Ok((package.manifest.version == version)
			.then(|| (package.manifest.clone(), ChosenAgents::new())));
	}
	let tenant = access.identity.tenant.clone();
	Ok(
		repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version)
			.await?
			.map(|stored| (stored.manifest, stored.chosen_agents)),
	)
}

/// Tells the Tenant Administrators about every app in service that asks one of
/// `withdrawn`, now that `node` approves it no longer.
pub(crate) async fn tell_about_lost_agents(
	access: &mut Access,
	node: &NodeName,
	withdrawn: &[EntityRef],
) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	let mut lost = Vec::new();
	for serving in repository::list_serving_versions(&mut **access.tx, &tenant).await? {
		let (Some(version_id), Some(served)) = (serving.version_id, serving.version) else {
			continue;
		};
		let Some((manifest, chosen)) = version(access, &serving.app_id, &served).await? else {
			continue;
		};
		for place in &manifest.agents {
			let Some(name) = manifest.agent_at(&place.id, &chosen) else {
				continue;
			};
			let asks = EntityRef::parse_short(&name).is_some_and(|asked| {
				withdrawn.iter().any(|gone| {
					gone.id == asked.id && (asked.is_latest() || gone.version == asked.version)
				})
			});
			let why = match approved(access, Some(node), &name).await? {
				None if !asks => continue,
				None if approved(access, None, &name).await?.is_some() => {
					format!("which is no longer approved on Node {node}")
				}
				None => "which is no longer approved".to_owned(),
				Some(agent) => {
					let missing = needs(access, &agent)
						.await?
						.into_iter()
						.find(|(needed, _)| withdrawn.contains(needed));
					let Some((missing, _)) = missing else {
						continue;
					};
					format!(
						"which needs {}@{}, no longer approved on Node {node}",
						missing.id, missing.version
					)
				}
			};
			lost.push((
				version_id,
				format!("{} can no longer ask an Agent", manifest.name),
				format!(
					"\"{}\" asks the Agent {name}, {why}. Its button stays disabled until that is approved again.",
					place.purpose
				),
			));
		}
	}
	if lost.is_empty() {
		return Ok(());
	}
	let administrators: Vec<String> = access
		.snapshot
		.bundle
		.subjects
		.iter()
		.filter(|(name, subject)| {
			subject.kind == SubjectKind::User
				&& has_unconditional_administrator(&access.snapshot.bundle, [name.as_str()])
		})
		.map(|(name, _)| name.clone())
		.collect();
	for (version_id, title, body) in lost {
		for recipient in &administrators {
			insert_notification(
				&mut **access.tx,
				&AppNotificationRow {
					id: Uuid::now_v7(),
					tenant: tenant.clone(),
					recipient: recipient.clone(),
					node: Some(node.to_string()),
					title: title.clone(),
					body: body.clone(),
					link: Some(APPS_PAGE.into()),
					source_kind: "tenant_app".into(),
					app_version_id: Some(version_id),
					placement_id: None,
					run_id: None,
					duty_id: None,
					created_at: Utc::now(),
					read_at: None,
				},
			)
			.await?;
		}
	}
	Ok(())
}

/// The Agent `place` of the calling app asks.
pub(crate) async fn agent_of_place(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	place: &str,
) -> Result<String> {
	let app = calling_app(scope)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, store, identity, scope).await
	})
	.await?;
	let found = version(&mut access, &app.id, &app.version).await;
	let (manifest, chosen) = access
		.finish(found)
		.await?
		.ok_or_else(|| Error::NotFound("app version".into()))?;
	manifest
		.agent_at(place, &chosen)
		.ok_or_else(|| Error::Invalid(format!("the app asks no Agent at '{place}'")))
}

fn calling_app(scope: &AppCallerScope) -> Result<&EntityRef> {
	scope
		.app
		.as_ref()
		.ok_or_else(|| Error::Invalid("only an app has places that ask an Agent".into()))
}

/// Why a button that asks an Agent is disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, async_graphql::Enum)]
pub enum AppAgentUnavailable {
	/// The Node does not approve the Agent, or its model or a tool it needs.
	/// Tenant Administrators know.
	NotApproved,
	/// This person may not use the Agent on the Node.
	NotAllowed,
}

/// An Agent the calling app asks, as this person can use it on one Node.
#[derive(Debug, Clone, SimpleObject)]
pub struct AppAgentObject {
	/// The place, as the app's manifest names it.
	pub id: String,
	/// `<id>` or `<id>@<version>`. Absent only when no Agent was chosen.
	pub agent: Option<String>,
	pub available: bool,
	/// Set when it is not available.
	pub reason: Option<AppAgentUnavailable>,
}

/// Resolves `appAgents`: whether each Agent the app asks can be used on `node`,
/// decided as `startAgent` decides it.
pub(crate) async fn app_agents(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &NodeName,
) -> Result<Vec<AppAgentObject>> {
	let app = calling_app(scope)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, store, identity, scope).await
	})
	.await?;
	let listed = async {
		let resource = access.node_resource(node).await?;
		access.require(&resource, NODE_USE).await?;
		access.set_node(node.clone());
		let (manifest, chosen) = version(&mut access, &app.id, &app.version)
			.await?
			.ok_or_else(|| Error::NotFound("app version".into()))?;
		let mut listed = Vec::new();
		for place in &manifest.agents {
			let agent = manifest.agent_at(&place.id, &chosen);
			let reason = match &agent {
				Some(name) => unavailable(store, &mut access, node, name).await?,
				None => Some(AppAgentUnavailable::NotApproved),
			};
			listed.push(AppAgentObject {
				id: place.id.clone(),
				agent,
				available: reason.is_none(),
				reason,
			});
		}
		Ok(listed)
	}
	.await;
	access.finish(listed).await
}

async fn unavailable(
	store: &Store,
	access: &mut Access,
	node: &NodeName,
	name: &str,
) -> Result<Option<AppAgentUnavailable>> {
	let Some(agent) = approved(access, Some(node), name).await? else {
		return Ok(Some(AppAgentUnavailable::NotApproved));
	};
	match startable(store, access, name).await {
		Ok(()) => return Ok(None),
		Err(
			Error::ForbiddenBecause(_)
			| Error::AuthorityRefused(_)
			| Error::Refused(_)
			| Error::ToolRefused(_)
			| Error::NotFound(_)
			| Error::Invalid(_)
			| Error::Conflict(_)
			| Error::TaskModel(_),
		) => {}
		Err(error) => return Err(error),
	}
	for (needed, entry) in needs(access, &agent).await? {
		let exempt = entry
			.as_ref()
			.is_some_and(system::can_admit_without_catalog_approval);
		if !exempt
			&& !approved_versions(access, Some(node), &needed.id)
				.await?
				.contains(&needed.version)
		{
			return Ok(Some(AppAgentUnavailable::NotApproved));
		}
	}
	Ok(Some(AppAgentUnavailable::NotAllowed))
}

/// Refuses as `startAgent` would before it starts the Agent `name`: the Agent
/// itself, then its model and everything bound to it, which the Agent uses as
/// its own subject.
async fn startable(store: &Store, access: &mut Access, name: &str) -> Result<()> {
	let agent = EntityRef::parse_short(name)
		.ok_or_else(|| Error::Invalid("invalid Agent reference".into()))?;
	let entry = catalog::resolve(access, &agent, "agent", "agent.execute").await?;
	let address = access.catalog_address().await?;
	let subject = qualified_agent(&address, &entry.id, &entry.version);
	require_agent(&access.snapshot.bundle, &subject)?;
	access.subjects.push(subject);
	let checked = async {
		let entry = catalog::entry(access, &EntityRef::from(&entry), "agent.execute").await?;
		if !crate::marketplace::active(access, &entry).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CapabilityUnapproved,
			));
		}
		marketplace_recalls::check(&mut **access.tx, &entry).await?;
		crate::marketplace::check_pinned(access, &entry).await?;
		let configured = store.provider_credentials.is_some();
		let snapshot = bindings::authorized(None, access, &entry, false, configured).await?;
		AgentConfig::from_snapshot(&snapshot)?.required_model()?;
		Ok(())
	}
	.await;
	access.subjects.pop();
	checked
}
