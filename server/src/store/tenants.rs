//! One Tenant under its own lock: people, invitations, the names of its Workspaces and the
//! Registry. What belongs to a Workspace is written in the scope of that Workspace.
use super::*;
use crate::database::{postgres_timestamp, scope};
use aidash_application::{
	ports::TenantRepository,
	tenants::{InvitationRecord, TenantState},
};
use aidash_domain::{
	Tenant, TenantAccess, TenantId, TenantInvitation, TenantMembership, WorkspaceMembership,
	budgets::BudgetMonth,
	ids::IdentityId,
	workspace::{Access, HistoryDisclosure},
};
use serde_json::{from_value, json, to_value};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) fn tenant_row(tenant: &Tenant) -> Tenants {
	Tenants {
		registry_proposals: json!({}),
		id: tenant.id.get(),
		tenant_id: tenant.id.get(),
		slug: tenant.slug.as_str().into(),
		label: tenant.label.clone(),
		kind: tenant.kind.to_string(),
		owner_identity_id: tenant.owner_identity_id.get(),
		mcp_clients_enabled: tenant.mcp_clients_enabled,
		separate_image_approver: tenant.separate_image_approver,
		created_at: tenant.created_at,
		updated_at: tenant.updated_at,
	}
}

pub(super) fn tenant_member_row(member: &TenantMembership) -> TenantMembers {
	TenantMembers {
		tenant_id: member.tenant_id.get(),
		identity_id: member.identity_id.get(),
		role: member.role.to_string(),
		joined_at: postgres_timestamp(member.joined_at),
	}
}

pub(super) fn workspace_row(workspace: &Workspace) -> Workspaces {
	Workspaces {
		discovery_policy: json!({}),
		id: workspace.id.get(),
		workspace_id: workspace.id.get(),
		tenant_id: workspace.tenant_id.get(),
		slug: workspace.slug.as_str().into(),
		label: workspace.label.clone(),
		access_mode: workspace.access_mode.to_string(),
		created_by: workspace.created_by.get(),
		dreaming_enabled: workspace.dreaming_enabled,
		network: json!(workspace.network),
		created_at: workspace.created_at,
		updated_at: workspace.updated_at,
	}
}

pub(super) fn workspace_member_row(
	tenant: TenantId,
	member: &WorkspaceMembership,
) -> WorkspaceMembers {
	WorkspaceMembers {
		workspace_id: member.workspace_id.get(),
		tenant_id: tenant.get(),
		identity_id: member.identity_id.get(),
		added_by: member.added_by.get(),
		history_disclosure_accepted: member.history_disclosure_accepted,
		admin_self_join: member.admin_self_join,
		joined_at: postgres_timestamp(member.joined_at),
	}
}

pub(crate) async fn read_tenant(tx: &mut Tx, id: TenantId) -> Result<Tenant> {
	let row = Tenants::rows(tx, id.get())
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Tenant".into()))?;
	Ok(from_value(to_value(row)?)?)
}

/// The Tenant of the Workspace whose scope this is.
pub(crate) async fn workspace_tenant(tx: &mut Tx, id: WorkspaceId) -> Result<TenantId> {
	Workspaces::rows(tx, id.get())
		.await?
		.pop()
		.map(|row| row.tenant_id.into())
		.ok_or_else(|| Error::NotFound("Workspace".into()))
}

pub(crate) async fn read_members(
	tx: &mut Tx,
	id: TenantId,
) -> Result<BTreeMap<IdentityId, TenantMembership>> {
	TenantMembers::rows(tx, id.get())
		.await?
		.into_iter()
		.map(|row| {
			Ok((
				row.identity_id.into(),
				TenantMembership {
					tenant_id: row.tenant_id.into(),
					identity_id: row.identity_id.into(),
					role: row.role.parse()?,
					joined_at: row.joined_at,
				},
			))
		})
		.collect()
}

/// What `person` may do in the Tenant of the scope right now.
pub(crate) async fn tenant_access(
	tx: &mut Tx,
	tenant: TenantId,
	person: IdentityId,
) -> Result<TenantAccess> {
	let members = read_members(tx, tenant).await?;
	Ok(TenantAccess::read(
		&read_tenant(tx, tenant).await?,
		members.get(&person),
	)?)
}

/// What `person` may do in the Workspace of the scope right now. Whoever is in the Tenant is in
/// its Open Workspaces without a row there.
pub(crate) async fn access(tx: &mut Tx, id: WorkspaceId, person: IdentityId) -> Result<Access> {
	let workspace = read_workspace(tx, id).await?;
	let tenant = tenant_access(tx, workspace.tenant_id, person).await?;
	let member = WorkspaceMembers::rows(tx, id.get())
		.await?
		.into_iter()
		.find(|row| row.identity_id == person.get())
		.map(workspace_member);
	Ok(Access::read(&workspace, tenant, member.as_ref())?)
}

pub(crate) async fn read_workspace(tx: &mut Tx, id: WorkspaceId) -> Result<Workspace> {
	let row = Workspaces::rows(tx, id.get())
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Workspace".into()))?;
	Ok(from_value(to_value(row)?)?)
}

pub(super) fn workspace_member(row: WorkspaceMembers) -> WorkspaceMembership {
	WorkspaceMembership {
		workspace_id: row.workspace_id.into(),
		identity_id: row.identity_id.into(),
		added_by: row.added_by.into(),
		history_disclosure_accepted: row.history_disclosure_accepted,
		admin_self_join: row.admin_self_join,
		joined_at: row.joined_at,
	}
}

/// The Workspaces of the scope's Tenant as `person` sees them, with whether each is open to them.
pub(crate) async fn read_workspaces(
	tx: &mut Tx,
	person: IdentityId,
) -> Result<Vec<(Workspace, bool)>> {
	scope::tenant_workspaces(tx, person.get())
		.await?
		.into_iter()
		.map(|row| {
			let workspace = Workspace {
				id: row.id.into(),
				tenant_id: row.tenant_id.into(),
				slug: row.slug.try_into()?,
				label: row.label,
				access_mode: row.access_mode.parse()?,
				created_by: row.created_by.into(),
				dreaming_enabled: row.dreaming_enabled,
				network: from_value(row.network)?,
				created_at: row.created_at,
				updated_at: row.updated_at,
			};
			Ok((workspace, row.is_member))
		})
		.collect()
}

async fn read_invitations(
	tx: &mut Tx,
	id: TenantId,
) -> Result<BTreeMap<aidash_domain::ids::InvitationId, InvitationRecord>> {
	TenantInvitations::rows(tx, id.get())
		.await?
		.into_iter()
		.map(|row| {
			let invited_by = row.invited_by.into();
			let invitation = TenantInvitation {
				id: row.id.into(),
				tenant_id: row.tenant_id.into(),
				role: row.role.parse()?,
				workspace_ids: from_value(row.workspace_ids)?,
				invited_by,
				inviter_disclosure: HistoryDisclosure::recorded(invited_by, row.created_at),
				created_at: row.created_at,
				expires_at: row.expires_at,
				accepted: row
					.accepted_by
					.zip(row.accepted_at)
					.map(|(by, at)| HistoryDisclosure::recorded(by.into(), at)),
				revoked_at: row.revoked_at,
			};
			let token_hash = row
				.token_hash
				.try_into()
				.map_err(|_| Error::Internal("invalid invitation digest".into()))?;
			Ok((
				invitation.id,
				InvitationRecord {
					invitation,
					token_hash,
				},
			))
		})
		.collect()
}

fn invitation_row(record: &InvitationRecord) -> Result<TenantInvitations> {
	let invitation = &record.invitation;
	Ok(TenantInvitations {
		id: invitation.id.get(),
		tenant_id: invitation.tenant_id.get(),
		token_hash: record.token_hash.to_vec(),
		role: invitation.role.to_string(),
		workspace_ids: to_value(&invitation.workspace_ids)?,
		invited_by: invitation.invited_by.get(),
		history_disclosure_accepted: true,
		expires_at: postgres_timestamp(invitation.expires_at),
		accepted_by: invitation.accepted.map(|by| by.accepted_by().get()),
		accepted_at: invitation
			.accepted
			.map(|by| postgres_timestamp(by.accepted_at())),
		revoked_at: invitation.revoked_at.map(postgres_timestamp),
		created_at: postgres_timestamp(invitation.created_at),
	})
}

/// Take the first lock of every transaction that changes something of a Tenant or its Workspaces.
pub async fn lock_tenant(tx: &mut Tx, id: TenantId) -> Result<DateTime<Utc>> {
	use crate::database::lock_order::{self, SortedIds};
	if lock_order::lock_rows::<lock_order::Tenants, lock_order::Update>(
		tx,
		SortedIds::new([id.get()]),
	)
	.await?
	.is_empty()
	{
		return Err(Error::NotFound("Tenant".into()));
	}
	clock(tx).await
}

/// The state of a Tenant, and a time before everything in it. Its parts are sure to fit together only
/// under the Tenant's lock or in one snapshot.
pub(crate) async fn load(tx: &mut Tx, id: TenantId) -> Result<(TenantState, DateTime<Utc>)> {
	let now = clock(tx).await?;
	let month = BudgetMonth::of(now);
	let tenant = read_tenant(tx, id).await?;
	let owner = tenant.owner_identity_id;
	let mut registry = registry::load(tx, &tenant).await?;
	registry.operator = super::configurator::operator(tx, id).await?;
	let storage_used_bytes: u64 = registry
		.images
		.values()
		.filter(|img| img.bytes_deleted_at.is_none())
		.map(|img| img.size_bytes)
		.sum();
	let state = TenantState {
		registry_proposals: from_value(
			Tenants::rows(tx, id.get())
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("Tenant".into()))?
				.registry_proposals,
		)?,

		members: read_members(tx, id).await?,
		invitations: read_invitations(tx, id).await?,
		// An Owner sees every Workspace, those that they have not joined as well.
		workspaces: read_workspaces(tx, owner)
			.await?
			.into_iter()
			.map(|(workspace, _)| (workspace.id, workspace))
			.collect(),
		joined: Vec::new(),
		registry,
		offering: offering(),
		isolation: aidash_domain::external_agent::IsolationFacts::default(),
		spending: scope::tenant_month_spend(tx, month.starts_at(), month.ends_at()).await?,
		storage_used_bytes,
		audit: Vec::new(),
		tenant,
	};
	let mut state = state;
	state.isolation = crate::registry::Runner::configured_isolation_for_tenant_workspaces(
		id,
		state.workspaces.keys().copied(),
	);
	Ok((state, now))
}

fn same_invitation(a: &InvitationRecord, b: &InvitationRecord) -> bool {
	a.invitation == b.invitation && a.token_hash == b.token_hash
}

/// Write what the change left. It ends in the scope of a Workspace if it wrote there, so nothing of
/// the Tenant can be read after it.
pub(crate) async fn save(
	tx: &mut Tx,
	before: &TenantState,
	state: &TenantState,
	now: DateTime<Utc>,
) -> Result<()> {
	let tenant = state.tenant.id;
	if tenant != before.tenant.id || state.tenant.kind != before.tenant.kind {
		return Err(Error::Internal("The identity of a Tenant changed".into()));
	}
	let removed: Vec<_> = before
		.members
		.values()
		.filter(|member| !state.members.contains_key(&member.identity_id))
		.collect();
	if !removed.is_empty() {
		// Their Duties name them, in every Workspace. The rows of the membership cannot go before.
		for workspace in before.workspaces.keys() {
			enter_workspace(tx, tenant, *workspace).await?;
			lock_workspace(tx, *workspace).await?;
			for member in &removed {
				resources::remove_requester(tx, *workspace, member.identity_id, now).await?;
			}
		}
		// `enter` is meant for the beginning of a transaction. One that changes a Tenant and some
		// of its Workspaces together has to move between their scopes, always within this Tenant.
		scope::enter(tx, &DatabaseScope::Tenant(tenant.get()), None).await?;
	}
	if state.tenant != before.tenant || state.registry_proposals != before.registry_proposals {
		let mut row = tenant_row(&state.tenant);
		row.registry_proposals = to_value(&state.registry_proposals)?;
		row.put(tx).await?;
	}
	for (person, member) in &state.members {
		match before.members.get(person) {
			None => tenant_member_row(member).add(tx).await?,
			Some(old) if old != member => tenant_member_row(member).put(tx).await?,
			_ => {}
		}
	}
	for member in removed {
		tenant_member_row(member).remove(tx).await?;
	}
	for (id, record) in &state.invitations {
		match before.invitations.get(id) {
			None => invitation_row(record)?.add(tx).await?,
			Some(old) if !same_invitation(old, record) => invitation_row(record)?.put(tx).await?,
			_ => {}
		}
	}
	registry::save(tx, tenant, &before.registry, &state.registry, now).await?;
	let (old, new) = (&before.registry.operator, &state.registry.operator);
	super::configurator::save_operator(tx, tenant, old, new, now).await?;
	let mut entered_workspace = false;
	for (id, workspace) in &state.workspaces {
		if before.workspaces.contains_key(id) {
			continue;
		}
		enter_workspace(tx, tenant, *id).await?;
		entered_workspace = true;
		workspace_row(workspace).add(tx).await?;
	}
	for member in &state.joined {
		enter_workspace(tx, tenant, member.workspace_id).await?;
		entered_workspace = true;
		let is_in = WorkspaceMembers::rows(tx, member.workspace_id.get())
			.await?
			.iter()
			.any(|row| row.identity_id == member.identity_id.get());
		// Whoever is in already stays as they came in.
		if !is_in {
			workspace_member_row(tenant, member).add(tx).await?;
		}
	}
	if state.audit.len() > before.audit.len() {
		if entered_workspace {
			scope::enter(tx, &DatabaseScope::Tenant(tenant.get()), None).await?;
		}
		registry::write_audit_events(tx, tenant, &state.audit[before.audit.len()..]).await?;
	}
	Ok(())
}

pub(super) async fn enter_workspace(
	tx: &mut Tx,
	tenant: TenantId,
	workspace: WorkspaceId,
) -> Result<()> {
	let scope = DatabaseScope::Workspace {
		tenant_id: tenant.get(),
		workspace_id: workspace.get(),
	};
	scope::enter(tx, &scope, None).await
}

impl Store {
	/// Run `work` in the scope of one Tenant. It takes no lock by itself.
	pub(crate) async fn tenant_tx<T>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		work: impl for<'t> AsyncFnOnce(&'t mut Tx) -> Result<T>,
	) -> app::Result<T> {
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), work)
			.await?)
	}

	/// Run `read` in the scope of one Tenant, in the way of [`Store::look`].
	pub(crate) async fn look_at_tenant<T>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		read: impl for<'t> AsyncFnOnce(&'t mut Tx) -> Result<T>,
	) -> app::Result<T> {
		let scope = DatabaseScope::Tenant(tenant.get());
		Ok(self
			.pool
			.atomic_read_only_with(outside, &scope, read)
			.await?)
	}

	/// Look at a Tenant without a lock and without writing anything, in the way of
	/// [`Store::read_workspace`].
	pub(crate) async fn read_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		read: impl FnOnce(&TenantState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let store = self.clone();
		let (state, now) = self
			.look_at_tenant(outside, tenant, async |tx| {
				let (mut state, now) = Box::pin(load(tx, tenant)).await?;
				state.registry.image_settings = store.image_settings();
				state.isolation =
					store.isolation_for_tenant_workspaces(tenant, state.workspaces.keys().copied());
				Ok((state, now))
			})
			.await?;
		read(&state, now)
	}

	/// Run `work` under the lock of one Tenant and in its scope.
	pub(crate) async fn in_tenant<T>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		work: impl for<'t> AsyncFnOnce(&'t mut Tx) -> Result<T>,
	) -> app::Result<T> {
		self.tenant_tx(outside, tenant, async |tx| {
			lock_tenant(tx, tenant).await?;
			work(tx).await
		})
		.await
	}

	/// Bring every Workspace of a Tenant in line with it, after a change of the Tenant took
	/// something away. One that fails is brought in line by its next transaction that does this:
	/// nothing it should have lost works in the meantime.
	pub(crate) async fn settle_tenant(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
	) -> app::Result<()> {
		let workspaces = self
			.in_tenant(outside, tenant, async |tx| {
				let owner = read_tenant(tx, tenant).await?.owner_identity_id;
				read_workspaces(tx, owner).await
			})
			.await?;
		for (workspace, _) in workspaces {
			match self
				.transact(outside, workspace.id, |state, now| {
					state.apply_tenant_changes(now)
				})
				.await
			{
				// Somebody deleted it meanwhile.
				Err(app::Error::NotFound(_)) => {}
				other => other?,
			}
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl TenantRepository for Store {
	async fn transact_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		change: impl for<'a> FnOnce(&'a mut TenantState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		let store = self.clone();
		self.in_tenant(outside, tenant, async |tx| {
			let (mut state, now) = load(tx, tenant).await?;
			state.registry.image_settings = store.image_settings();
			state.isolation =
				store.isolation_for_tenant_workspaces(tenant, state.workspaces.keys().copied());
			let before = state.clone();
			let output = change(&mut state, now)?;
			save(tx, &before, &state, now).await?;
			Ok(output)
		})
		.await
	}

	async fn read_tenant<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		inspect: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> app::Result<T> + Send,
	) -> app::Result<T> {
		Store::read_tenant(self, outside, tenant, inspect).await
	}
}

impl Store {
	/// The two reviews share a lock order. Copy only the approved fields into the Tenant.
	pub(crate) async fn review_improvement(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: IdentityId,
		origin: aidash_domain::TaskId,
		id: Uuid,
		decision: serde_json::Value,
	) -> app::Result<serde_json::Value> {
		let DatabaseScope::Workspace { tenant_id, .. } = self.scope(outside, ws).await? else {
			return Err(app::Error::Unauthorized);
		};
		let tenant = TenantId::from(tenant_id);
		self.in_tenant(outside, tenant, async |tx| {
			let (mut directory, now) = load(tx, tenant).await?;
			let prior = directory.clone();
			enter_workspace(tx, tenant, ws).await?;
			lock_workspace(tx, ws).await?;
			let (mut state, meta) = Box::pin(super::load(tx, ws)).await?;
			let before = state.clone();
			let p = state.review_revision(person, origin, id)?;
			if decision != json!({"decline":true}) {
				if decision != json!({"approve":p}) {
					return Err(Error::Conflict("Review the latest revision".into()));
				}
				if p.change.kind == "duty" {
					let duty = state
						.duties
						.duties
						.values()
						.find(|d| d.id.to_string() == p.change.target)
						.ok_or_else(|| Error::NotFound("Duty".into()))?;
					let mut definition = duty.definition.clone();
					definition.goal = aidash_domain::task::GoalText::parse(&p.change.replacement)?;
					state.draft_duty(
						aidash_domain::identity::Principal::Person(person),
						definition,
						now,
					)?;
				} else if !directory.registry_proposals.values().any(|prior| {
					prior.change.kind == p.change.kind
						&& prior.change.target == p.change.target
						&& prior.change.replacement == p.change.replacement
						&& prior.version == p.version
				}) {
					directory.registry_proposals.insert(Uuid::new_v4(), p);
				}
			}
			state.task_mut(origin)?.discovery.improvements.remove(&id);
			Box::pin(super::save(tx, &before, &state, meta, now)).await?;
			scope::enter(tx, &DatabaseScope::Tenant(tenant.get()), None).await?;
			save(tx, &prior, &directory, now).await?;
			Ok(json!({"resolved":true}))
		})
		.await
	}
}
