//! A Workspace's own settings, who is in it, and what ends there with somebody's access (ADR 0281,
//! ADR 0282).
use crate::{Error, Result, coordination::WorkspaceState};
use aidash_domain::{
	TaskId, TenantKind, WorkspaceAccessMode, WorkspaceMembership,
	ids::{ConnectionId, ConsentId, IdentityId},
	workspace::HistoryDisclosure,
};
use chrono::{DateTime, Utc};
use std::collections::{BTreeSet, btree_map::Entry};

/// A change of a Workspace's settings. Absent means unchanged.
#[derive(Debug, Clone, Default)]
pub struct Settings {
	pub label: Option<String>,
	pub access_mode: Option<WorkspaceAccessMode>,
	pub dreaming_enabled: Option<bool>,
	/// A present null removes the limit.
	pub monthly_budget_nanocredits: Option<Option<i64>>,
}

impl WorkspaceState {
	/// An administrator may do this without being in the Workspace. To open a restricted one they
	/// have to be in it.
	pub fn change_settings(
		&mut self,
		person: IdentityId,
		change: Settings,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.tenant_access(person)?;
		by.require_administrator(self.tenant.id)?;
		let mut updated = self.workspace.clone();
		if let Some(label) = change.label {
			updated.rename(by, label, now)?;
		}
		if let Some(mode) = change.access_mode {
			let closes = self.workspace.access_mode == WorkspaceAccessMode::Open
				&& mode == WorkspaceAccessMode::Restricted;
			if closes && self.tenant.kind == TenantKind::Shared {
				// Whoever closes the door stays inside. They could read all of it until now.
				self.join(person, true, now)?;
			}
			updated.set_access_mode(by, self.members.get(&person), mode, now)?;
		}
		if let Some(limit) = change.monthly_budget_nanocredits {
			updated.set_monthly_budget(by, limit, now)?;
		}
		if let Some(enabled) = change.dreaming_enabled {
			updated.set_dreaming(by, enabled, now)?;
		}
		self.workspace = updated;
		if !self.workspace.dreaming_enabled {
			self.stop_dreaming(now);
		}
		if change.monthly_budget_nanocredits.is_some() {
			for id in self.tasks.keys().copied().collect::<Vec<_>>() {
				self.end_finished_waits(id, now)?;
				self.advance(id, now)?;
			}
		}
		self.apply_tenant_changes(now)
	}

	/// Let somebody of the Tenant into the Workspace. They will read all of it, which `by` has to
	/// accept.
	pub fn add_member(
		&mut self,
		by: IdentityId,
		person: IdentityId,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<WorkspaceMembership> {
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, by, now)?;
		let member = self
			.tenant_members
			.get(&person)
			.ok_or_else(|| Error::NotFound("Tenant Member".into()))?;
		let added = self
			.workspace
			.add_member(self.tenant_access(by)?, member, disclosure, now)?;
		Ok(self.keep_member(added))
	}

	/// An administrator lets themselves in. The membership records that.
	pub fn join(
		&mut self,
		person: IdentityId,
		history_disclosure_accepted: bool,
		now: DateTime<Utc>,
	) -> Result<WorkspaceMembership> {
		let disclosure = HistoryDisclosure::accept(history_disclosure_accepted, person, now)?;
		let joined = self
			.workspace
			.join(self.tenant_access(person)?, disclosure, now)?;
		Ok(self.keep_member(joined))
	}

	/// Whoever is in already stays as they came in.
	fn keep_member(&mut self, member: WorkspaceMembership) -> WorkspaceMembership {
		match self.members.entry(member.identity_id) {
			Entry::Occupied(before) => before.get().clone(),
			Entry::Vacant(place) => place.insert(member).clone(),
		}
	}

	/// An administrator takes anybody out, and everybody themselves.
	pub fn remove_member(
		&mut self,
		by: IdentityId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let member = self
			.members
			.get(&person)
			.ok_or_else(|| Error::NotFound("member".into()))?;
		self.workspace
			.require_removal_of(self.tenant_access(by)?, member)?;
		self.members.remove(&person);
		self.apply_tenant_changes(now)
	}

	/// End what has lost its ground: the Tasks and Duties of everyone who can no longer read the
	/// Workspace, consents in advance by somebody who no longer administrates it, and calls that
	/// wait for a Connection it no longer has.
	///
	/// None of that could go on in any case, since each step reads the current rows. Run it after a
	/// change of the Tenant; it may be repeated.
	pub fn apply_tenant_changes(&mut self, now: DateTime<Utc>) -> Result<()> {
		let present = self.tenant_members.clone();
		self.members
			.retain(|person, _| present.contains_key(person));
		let gone: BTreeSet<IdentityId> = self
			.tasks
			.values()
			.map(|state| state.task.requester_identity_id)
			.chain(
				self.duties
					.duties
					.values()
					.filter_map(|duty| duty.requester_identity_id),
			)
			.filter(|person| self.access(*person).is_err())
			.collect();
		let orphans: Vec<TaskId> = self
			.tasks
			.values()
			.map(|state| &state.task)
			.filter(|task| gone.contains(&task.requester_identity_id))
			.map(|task| task.id)
			.collect();
		for id in orphans {
			let state = self.task_mut(id)?;
			if state.task.status.is_open() {
				state.task.fail(now).map_err(aidash_domain::Error::from)?;
			}
			state.end_all(now);
			state.dreaming_pending = false;
		}
		for duty in self.duties.duties.values_mut() {
			if let Some(person) = duty.requester_identity_id
				&& gone.contains(&person)
			{
				duty.requester_removed(self.workspace.id, person, now);
			}
		}
		let ended: BTreeSet<ConsentId> = self
			.duties
			.advance_consents
			.iter()
			.filter(|grant| {
				let stands = self
					.access(grant.granted_by)
					.is_ok_and(|by| by.role().administrates());
				let has_requester = self
					.duties
					.duties
					.get(&grant.duty_id)
					.is_some_and(|duty| duty.requester_identity_id.is_some());
				!stands || !has_requester || self.has_lost(grant.connection_id)
			})
			.map(|grant| grant.id)
			.collect();
		for grant in &mut self.duties.advance_consents {
			if ended.contains(&grant.id) {
				grant.revoked_at.get_or_insert(now);
			}
		}
		self.stop_lost_operations(now)
	}

	/// Whether this Workspace has lost a Connection for good. One that waits for a new key has not.
	pub(crate) fn has_lost(&self, id: ConnectionId) -> bool {
		!self.registry.connection(id).is_ok_and(|connection| {
			connection.scope.revoked_at.is_none()
				&& connection.scope.for_workspace(&self.workspace).is_ok()
		})
	}
}

#[cfg(test)]
mod tests;
