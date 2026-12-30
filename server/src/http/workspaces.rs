//! One Workspace: its settings and who is in it (ADR 0281, ADR 0282).
use super::{
	tenants::{Accept, Member, present, profiles, view},
	*,
};
use aidash_application::{tenants as service, workspaces::Settings};
use aidash_domain::{WorkspaceAccessMode, workspace::HistoryDisclosure};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	#[serde(default, deserialize_with = "present")]
	label: Option<String>,
	#[serde(default, deserialize_with = "present")]
	access_mode: Option<WorkspaceAccessMode>,
	#[serde(default, deserialize_with = "present")]
	dreaming_enabled: Option<bool>,
	#[serde(default, deserialize_with = "present")]
	monthly_budget_nanocredits: Option<Option<i64>>,
	#[serde(default)]
	history_disclosure_accepted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
	identity_id: IdentityId,
	history_disclosure_accepted: bool,
}

/// Everybody who can read the Workspace now. In an Open one that is the whole Tenant.
async fn members(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
) -> Result<Vec<Member>> {
	store
		.workspace_tx(outside, ws, async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
			state.access(by.person)?;
			if let Some(run) = by.run {
				state.participant(run, now)?;
			}
			let people: Vec<_> = state
				.tenant_members
				.values()
				.filter(|person| state.access(person.identity_id).is_ok())
				.collect();
			let mut profiles = profiles(tx, people.iter().map(|person| person.identity_id)).await?;
			Ok(people
				.into_iter()
				.map(|person| {
					let (display_name, email) =
						profiles.remove(&person.identity_id).unwrap_or_default();
					Member {
						identity_id: person.identity_id,
						role: person.role,
						display_name,
						email,
						joined_at: state
							.members
							.get(&person.identity_id)
							.map_or(person.joined_at, |member| member.joined_at),
					}
				})
				.collect())
		})
		.await
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if matches!((req.method.as_str(), path), ("GET", ["members"])) {
		return Reply::json(members(store, outside, by, ws).await?);
	}
	if by.run.is_some() || by.script.is_some() {
		return Err(denied());
	}
	let person = by.person;
	match (req.method.as_str(), path) {
		("GET", []) => {}
		("PATCH", []) => {
			let patch: Patch = serde_json::from_slice(&req.body)?;
			let settings = Settings {
				label: patch.label,
				access_mode: patch.access_mode,
				dreaming_enabled: patch.dreaming_enabled,
				monthly_budget_nanocredits: patch.monthly_budget_nanocredits,
			};
			store
				.transact(outside, ws, move |state, now| {
					if settings.access_mode == Some(WorkspaceAccessMode::Open)
						&& state.workspace.access_mode == WorkspaceAccessMode::Restricted
					{
						HistoryDisclosure::accept(patch.history_disclosure_accepted, person, now)?;
					}
					state.change_settings(person, settings, now)
				})
				.await?;
		}
		("DELETE", []) => {
			service::delete_workspace(outside, store, store, person, ws).await?;
			return Ok(Reply::empty(StatusCode::NO_CONTENT));
		}
		("POST", ["join"]) => {
			let accept: Accept = serde_json::from_slice(&req.body)?;
			store
				.transact(outside, ws, move |state, now| {
					state.join(person, accept.history_disclosure_accepted, now)
				})
				.await?;
		}
		("POST", ["members"]) => {
			let add: Add = serde_json::from_slice(&req.body)?;
			let other = add.identity_id;
			let (member, role) = store
				.transact(outside, ws, move |state, now| {
					let accepted = add.history_disclosure_accepted;
					let member = state.add_member(person, other, accepted, now)?;
					Ok((member, state.tenant_members[&other].role))
				})
				.await?;
			let (display_name, email) = store
				.workspace_tx(outside, ws, async |tx| profiles(tx, [other]).await)
				.await?
				.remove(&other)
				.unwrap_or_default();
			return Reply::json(Member {
				identity_id: other,
				role,
				display_name,
				email,
				joined_at: member.joined_at,
			});
		}
		("DELETE", ["members", other]) => {
			let other = other.parse()?;
			store
				.transact(outside, ws, move |state, now| {
					state.remove_member(person, other, now)
				})
				.await?;
			return Ok(Reply::empty(StatusCode::NO_CONTENT));
		}
		_ => return Err(absent()),
	}
	Reply::json(view(store, outside, person, ws).await?)
}

#[cfg(test)]
mod tests;
