//! Tenants, their people and their Workspaces, for the person who is signed in (ADR 0284).
use super::*;
use crate::models::Identities;
use aidash_application::{
	ports::TenantRepository,
	registry::TenantConnection,
	tenants::{self as service, NewTenant, NewWorkspace, TenantDirectory, TenantSettings},
};
use aidash_domain::{
	Tenant, TenantId, TenantRole, TenantSlug, Workspace, WorkspaceAccessMode, WorkspaceSlug,
	egress::AllowedHosts, tenant::InvitedRole,
};
use chrono::Utc;
use reinhardt::db::orm::{AtomicTransaction, Model};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// PATCH leaves an absent property as it is. A present null is not the same, and refused.
pub(crate) fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
	d: D,
) -> std::result::Result<Option<T>, D::Error> {
	T::deserialize(d).map(Some)
}

/// A Tenant as one of its Members sees it.
#[derive(Serialize)]
struct Summary {
	#[serde(flatten)]
	tenant: Tenant,
	role: TenantRole,
	harnesses: &'static [aidash_domain::external_agent::Harness],
	subscription_harnesses: Vec<aidash_domain::external_agent::Harness>,
}

/// A Workspace as somebody of its Tenant sees it.
#[derive(Serialize)]
pub(super) struct View {
	#[serde(flatten)]
	workspace: Workspace,
	tenant_kind: aidash_domain::TenantKind,
	is_member: bool,
	my_tenant_role: TenantRole,
	harnesses: &'static [aidash_domain::external_agent::Harness],
	subscription_harnesses: Vec<aidash_domain::external_agent::Harness>,
}

#[derive(Serialize)]
pub(super) struct Member {
	pub identity_id: IdentityId,
	pub role: TenantRole,
	pub display_name: Option<String>,
	pub email: Option<String>,
	pub joined_at: chrono::DateTime<Utc>,
}

/// Name and address of each of `people`. Never an issuer, a subject or other OIDC metadata.
pub(super) async fn profiles(
	tx: &mut AtomicTransaction,
	people: impl IntoIterator<Item = IdentityId>,
) -> Result<BTreeMap<IdentityId, (Option<String>, Option<String>)>> {
	Ok(Identities::objects()
		.filter(Identities::field_id().is_in(people.into_iter().map(|id| id.get())))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.map(|row| (row.id.into(), (row.display_name, row.verified_email)))
		.collect())
}

async fn summarize(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: Tenant,
	role: TenantRole,
) -> Result<Summary> {
	let base_isolation = store.isolation_for(tenant.id, None);
	let isolation = if base_isolation.has_gateway {
		base_isolation
	} else {
		let workspaces: Vec<WorkspaceId> = store
			.tenant_workspaces(outside, tenant.id, person)
			.await?
			.into_iter()
			.map(|(ws, _)| ws.id)
			.collect();
		store.isolation_for_tenant_workspaces(tenant.id, workspaces)
	};
	let harnesses = crate::identity::runnable_harnesses_for(isolation);
	let subscription_harnesses =
		crate::identity::subscription_harnesses_for(store, &tenant, isolation);
	Ok(Summary {
		tenant,
		role,
		harnesses,
		subscription_harnesses,
	})
}

async fn own(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	id: TenantId,
) -> Result<Summary> {
	let (tenant, member) = store
		.identity_tenants(outside, person)
		.await?
		.into_iter()
		.find(|(tenant, _)| tenant.id == id)
		.ok_or_else(|| Error::NotFound("Tenant".into()))?;
	summarize(store, outside, person, tenant, member.role).await
}

async fn views(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	summary: &Summary,
) -> Result<Vec<View>> {
	Ok(store
		.tenant_workspaces(outside, summary.tenant.id, person)
		.await?
		.into_iter()
		.map(|(workspace, is_member)| {
			let isolation = store.isolation_for(summary.tenant.id, Some(workspace.id));
			let harnesses = crate::identity::runnable_harnesses_for(isolation);
			let subscription_harnesses =
				crate::identity::subscription_harnesses_for(store, &summary.tenant, isolation);
			View {
				workspace,
				tenant_kind: summary.tenant.kind,
				is_member,
				my_tenant_role: summary.role,
				harnesses,
				subscription_harnesses,
			}
		})
		.collect())
}

/// Every Workspace that `person` knows of, in all of their Tenants.
pub(super) async fn every_view(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> Result<Vec<View>> {
	let mut all = Vec::new();
	for (tenant, member) in store.identity_tenants(outside, person).await? {
		let summary = summarize(store, outside, person, tenant, member.role).await?;
		all.extend(views(store, outside, person, &summary).await?);
	}
	Ok(all)
}

pub(super) async fn view(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
) -> Result<View> {
	let unknown = || Error::NotFound("Workspace".into());
	let tenant = store
		.workspace_tenant(outside, ws)
		.await?
		.ok_or_else(unknown)?;
	// Whoever is not in the Tenant learns no more than that there is nothing for them.
	let summary = own(store, outside, person, tenant)
		.await
		.map_err(|error| match error {
			Error::NotFound(_) => unknown(),
			other => other,
		})?;
	views(store, outside, person, &summary)
		.await?
		.into_iter()
		.find(|view| view.workspace.id == ws)
		.ok_or_else(unknown)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
	label: String,
	slug: Option<TenantSlug>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	#[serde(default, deserialize_with = "present")]
	label: Option<String>,
	#[serde(default, deserialize_with = "present")]
	mcp_clients_enabled: Option<bool>,
	#[serde(default, deserialize_with = "present")]
	separate_image_approver: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
	role: TenantRole,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invite {
	role: InvitedRole,
	#[serde(default)]
	workspace_ids: BTreeSet<WorkspaceId>,
	history_disclosure_accepted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
	label: String,
	slug: Option<WorkspaceSlug>,
	#[serde(default = "open")]
	access_mode: WorkspaceAccessMode,
	dreaming_enabled: Option<bool>,
	network: Option<AllowedHosts>,
	/// Nothing is in a new Workspace yet, so its maker has nothing to accept.
	#[serde(default = "yes")]
	history_disclosure_accepted: bool,
}

fn open() -> WorkspaceAccessMode {
	WorkspaceAccessMode::Open
}

fn yes() -> bool {
	true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Accept {
	pub history_disclosure_accepted: bool,
}

/// `/api/tenants` and everything below it.
pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let person = by.person;
	let method = req.method.as_str();
	let (id, tail) = match (method, path) {
		("GET", []) => {
			let tenants = store.identity_tenants(outside, person).await?;
			let mut summaries = Vec::with_capacity(tenants.len());
			for (tenant, member) in tenants {
				summaries.push(summarize(store, outside, person, tenant, member.role).await?);
			}
			return Reply::json(summaries);
		}
		("POST", []) => {
			let new: Create = serde_json::from_slice(&req.body)?;
			let new = NewTenant {
				label: new.label,
				slug: new.slug,
			};
			let (tenant, first) =
				service::create_shared(outside, store, person, new, Utc::now()).await?;
			let tenant = own(store, outside, person, tenant.id).await?;
			let first = view(store, outside, person, first.id).await?;
			return Reply::json(json!({"tenant": tenant, "default_workspace": first}));
		}
		(_, [id, tail @ ..]) => (id.parse::<TenantId>()?, tail),
		_ => return Err(absent()),
	};
	match (method, tail) {
		("GET", []) => {
			let summary = own(store, outside, person, id).await?;
			let usage = store
				.read_tenant(outside, id, move |state, now| {
					state.access(person)?;
					Ok(state.usage_summary(now))
				})
				.await?;
			let mut detail = serde_json::to_value(summary)?;
			detail["usage_summary"] = json!(usage);
			Reply::json(detail)
		}
		("PATCH", []) => {
			let patch: Patch = serde_json::from_slice(&req.body)?;
			let settings = TenantSettings {
				label: patch.label,
				mcp_clients_enabled: patch.mcp_clients_enabled,
				separate_image_approver: patch.separate_image_approver,
			};
			store
				.transact_tenant(outside, id, move |state, now| {
					state.change_settings(person, settings, now)
				})
				.await?;
			Reply::json(own(store, outside, person, id).await?)
		}
		("DELETE", []) => {
			service::delete_tenant(outside, store, store, person, id).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		("GET", ["members"]) => Reply::json(members(store, outside, person, id).await?),
		("PATCH", ["members", other]) => {
			let other: IdentityId = other.parse()?;
			let Role { role } = serde_json::from_slice(&req.body)?;
			service::change_tenant(outside, store, id, move |state, now| {
				state.assign_role(person, other, role, now)
			})
			.await?;
			// An Owner may have given up what it takes to look at the list, but not the row.
			members(store, outside, person, id)
				.await?
				.into_iter()
				.find(|member| member.identity_id == other)
				.map(Reply::json)
				.ok_or_else(|| Error::NotFound("Tenant Member".into()))?
		}
		("DELETE", ["members", other]) => {
			let other: IdentityId = other.parse()?;
			service::change_tenant(outside, store, id, move |state, now| {
				state.remove_member(person, other, now)
			})
			.await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		("POST", ["invitations"]) => {
			let invite: Invite = serde_json::from_slice(&req.body)?;
			let (token, expires_at) = store
				.transact_tenant(outside, id, move |state, now| {
					let (invitation, token) = state.invite(
						person,
						invite.role,
						&invite.workspace_ids,
						invite.history_disclosure_accepted,
						now,
					)?;
					Ok((token, state.invitations[&invitation].invitation.expires_at))
				})
				.await?;
			Reply::json(json!({"token": token.expose_secret(), "expires_at": expires_at}))
		}
		("GET", ["workspaces"]) => {
			let summary = own(store, outside, person, id).await?;
			Reply::json(views(store, outside, person, &summary).await?)
		}
		("POST", ["workspaces"]) => {
			let new: Open = serde_json::from_slice(&req.body)?;
			let new = NewWorkspace {
				label: new.label,
				slug: new.slug,
				access_mode: new.access_mode,
				dreaming_enabled: new.dreaming_enabled,
				network: new.network,
				member_ids: BTreeSet::new(),
				history_disclosure_accepted: new.history_disclosure_accepted,
			};
			let made = store
				.transact_tenant(outside, id, move |state, now| {
					state.create_workspace(person, new, now)
				})
				.await?;
			Reply::json(view(store, outside, person, made.id).await?)
		}
		(_, ["models" | "skills" | "agents" | "improvements", ..]) => {
			definitions::handle(store, outside, person, id, tail, req).await
		}
		(_, ["plugins" | "scripts", ..]) => {
			Box::pin(registry::tenant(store, outside, person, id, tail, req)).await
		}
		(_, ["connections" | "secrets" | "plan-connections", ..]) => {
			let reply = Box::pin(identity::handle(store, outside, by, id, tail, req)).await?;
			if method != "GET" && tail[0] == "connections" {
				store.settle_tenant(outside, id).await?;
			}
			Ok(reply)
		}
		(_, ["external-agent-profiles", tail @ ..]) => {
			Box::pin(crate::acp::profiles::handle(
				store, outside, person, id, tail, req,
			))
			.await
		}
		(_, ["configurator", tail @ ..]) => {
			Box::pin(configurator::handle(store, outside, person, id, tail, req)).await
		}
		(_, ["dependency-policy", ..]) => {
			Box::pin(dependencies::handle(store, outside, person, id, tail, req)).await
		}
		(_, ["audit"]) => Box::pin(audit::handle(store, outside, person, id, tail, req)).await,
		(_, ["images", ..]) => {
			Box::pin(images::handle_tenant(store, outside, person, id, tail, req)).await
		}
		_ => Err(absent()),
	}
}

async fn members(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	id: TenantId,
) -> Result<Vec<Member>> {
	Ok(store
		.tenant_tx(outside, id, async |tx| {
			crate::store::tenants::tenant_access(tx, id, person).await?;
			let members = crate::store::tenants::read_members(tx, id).await?;
			let mut profiles = profiles(tx, members.keys().copied()).await?;
			Ok(members
				.into_values()
				.map(|member| {
					let (display_name, email) =
						profiles.remove(&member.identity_id).unwrap_or_default();
					Member {
						identity_id: member.identity_id,
						role: member.role,
						display_name,
						email,
						joined_at: member.joined_at,
					}
				})
				.collect())
		})
		.await?)
}

/// `/api/invitations/{token}` and its `accept`.
pub(super) async fn invitation(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match (req.method.as_str(), path) {
		("GET", [token]) => {
			let token = SecretString::from((*token).to_owned());
			let preview = service::preview_invitation(outside, store, store, &token).await?;
			let inviter = preview.invited_by;
			let name = store
				.tenant_tx(outside, preview.tenant_id, async |tx| {
					Ok(profiles(tx, [inviter])
						.await?
						.remove(&inviter)
						.and_then(|(name, _)| name))
				})
				.await?;
			Reply::json(json!({
				"tenant_id": preview.tenant_id,
				"tenant_label": preview.tenant_label,
				"inviter_name": name,
				"role": preview.role,
				"workspace_labels": preview.workspace_labels,
				"expires_at": preview.expires_at,
			}))
		}
		("POST", [token, "accept"]) => {
			let accept: Accept = serde_json::from_slice(&req.body)?;
			let token = SecretString::from((*token).to_owned());
			let (tenant, workspace) = service::accept_invitation(
				outside,
				store,
				store,
				person,
				&token,
				accept.history_disclosure_accepted,
			)
			.await?;
			Reply::json(json!({"tenant_id": tenant, "workspace_id": workspace}))
		}
		_ => Err(absent()),
	}
}

/// The Connections that a Workspace may use, in the shape of the Tenant's own list.
pub(super) fn connections<'a>(
	all: impl Iterator<Item = &'a TenantConnection>,
	workspace: &Workspace,
) -> Vec<Value> {
	all.filter(|connection| {
		connection.scope.revoked_at.is_none() && connection.scope.for_workspace(workspace).is_ok()
	})
	.map(identity::connection_summary)
	.collect()
}
