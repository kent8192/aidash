//! Tenant and Node Instructions (#1010) are edited by the person or their local Tenant Configurator (ADR 0151).
use super::tenant_administration::TenantAdministrations;
use crate::apps::identity::{
	models::{AdministrationActor, AdministrationEvent, deferred},
	oidc::BrowserOrigin,
	repositories::standing_instructions::{self as repository, Target},
	serializers::standing_instructions::{Instructions, Update},
};
use crate::{Result, authorization::identity::Actor, database::lock_order::LockMode};
use aidash_domain::identity::tenant_administration::{
	NODE_ADMINISTER, NODE_READ, TENANT_INSTRUCTIONS_UPDATE,
};

impl TenantAdministrations {
	/// Every member of the Tenant reads its Tenant Instructions, which every
	/// Agent of the Tenant receives anyway; writing needs
	/// `tenant.instructions.update`.
	pub(crate) async fn tenant_instructions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		update: Option<Update>,
	) -> Result<Instructions> {
		let home = self.home_for(outside, &actor, &tenant).await?;
		let administrator = home.administrator(outside, actor, origin, &tenant).await?;
		let store = &home.runtime.store;
		let result = store
			.pool
			.atomic_with(outside, &administrator.scope()?, async |tx| {
				let audit = if let Some(update) = update {
					let (_, audit) = administrator
						.locked_settings(tx, TENANT_INSTRUCTIONS_UPDATE, true)
						.await?;
					if !store.cells.is_directory() {
						crate::database::cells::Cells::require_local_tenant_home(tx, &tenant)
							.await?;
					}
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					repository::set(
						tx,
						&tenant,
						Target::Tenant,
						&update.text,
						update.expected_revision,
						&by.decision_actor(),
					)
					.await?;
					by.record(
						tx,
						AdministrationEvent {
							action: TENANT_INSTRUCTIONS_UPDATE,
							identity: None,
							registration: None,
							mapping: None,
							tenant: Some(&tenant),
							subject: None,
							invitation: None,
						},
					)
					.await?;
					Some(audit)
				} else {
					None
				};
				let instructions = repository::get(tx, &tenant, Target::Tenant).await?.into();
				if let Some((evaluation, decision)) = audit {
					crate::apps::identity::models::AuthorizationDecision::append(
						tx,
						administrator.tenant(),
						&evaluation,
						&decision,
					)
					.await?;
				}
				Ok(instructions)
			})
			.await;
		home.finish(&administrator, result).await
	}

	/// Reading a Node's Instructions needs `node.read` on that Node, as listing
	/// it does; writing needs `node.administer` on it.
	pub(crate) async fn node_instructions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		node: String,
		update: Option<Update>,
	) -> Result<Instructions> {
		let administrator = self.administrator(outside, actor, origin, &tenant).await?;
		let store = &self.runtime.store;
		let (pool, placement) = store
			.cells
			.work_with_home(
				outside,
				&store.pool,
				&tenant,
				crate::database::cells::Data::TenantAndNode(&node),
			)
			.await?;
		let home = if let Some(home) = &placement.home {
			let read = update.is_none();
			let binding = administrator
				.identity
				.check_home_binding(outside, store, &pool, home, read)
				.await?;
			Some((home, binding))
		} else {
			None
		};
		// Keep a separate credential lease only if this subject requires one.
		let scope = administrator.scope()?;
		let mut policy = None;
		let result = pool
			.atomic_with(outside, &scope, async |tx| {
				let snapshot = administrator.lock_policy(tx, false).await?;
				let owned = deferred(
					repository::lock_owner(
						tx,
						&tenant,
						Target::Node(&node),
						if update.is_some() {
							LockMode::Update
						} else {
							LockMode::KeyShare
						},
					)
					.await,
				)?;
				placement.lock_serving(tx, &tenant, &node).await?;
				let snapshot = if let Some((home, binding)) = home {
					let (snapshot, guard) = administrator
						.identity
						.lock_on_copy(binding, store, tx, &node, home)
						.await?;
					policy = guard;
					snapshot
				} else {
					administrator.hold(tx, snapshot).await?
				};
				let current =
					crate::apps::identity::repositories::nodes::get_live(tx, &tenant, &node)
						.await?;
				let attributes =
					serde_json::json!({"label": current.label, "default": current.default});
				let audit = administrator.authorize(
					&snapshot,
					if update.is_some() {
						NODE_ADMINISTER
					} else {
						NODE_READ
					},
					&node,
					attributes,
				)?;
				owned?;
				if let Some(update) = update {
					let by = AdministrationActor::TenantAdministrator(administrator.clone());
					repository::set(
						tx,
						&tenant,
						Target::Node(&node),
						&update.text,
						update.expected_revision,
						&by.decision_actor(),
					)
					.await?;
					by.record_node(
						tx,
						AdministrationEvent {
							action: NODE_ADMINISTER,
							identity: None,
							registration: None,
							mapping: None,
							tenant: Some(&tenant),
							subject: None,
							invitation: None,
						},
						&node,
					)
					.await?;
				}
				let instructions = repository::get(tx, &tenant, Target::Node(&node))
					.await?
					.into();
				administrator.append(tx, vec![audit]).await?;
				Ok(instructions)
			})
			.await;
		drop(policy);
		self.finish(&administrator, result).await
	}
}
