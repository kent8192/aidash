//! The Registry rows of one Tenant. A Workspace reads them, and only a transaction of the
//! Tenant writes them.
use super::*;
use crate::identity::{LOCAL_CREDENTIAL, purge_credential};
use aidash_application::{
	ports::inspection::{AuditFilter, AuditLog, AuditPage},
	registry::{
		ConnectionState, Registry, Subscription, TenantAgent, TenantConnection, TenantModel,
		TenantSkill,
	},
};
use aidash_domain::{
	AuditEvent, ConnectionScope, Tenant, TenantId, TenantKind,
	custom_image::{HoldReason, ImageName, ImageStatus, TenantImage, Withdrawal, WithdrawalKind},
	dependency_policy::{DeploymentPolicy, PolicyException},
	ids::ConnectionId,
	task::{AgentRef, specialist::NewSpecialist},
};
use serde_json::{Value, from_value, json, to_value};
use uuid::Uuid;

/// Where the object store keeps the files of a Tenant's Registry, such as Plugin packages. The
/// store separates objects by Workspace, and no Workspace has the id of a Tenant.
pub(crate) fn files_of(tenant: TenantId) -> WorkspaceId {
	tenant.get().into()
}

fn text<T: serde::Serialize>(value: T) -> Result<String> {
	match to_value(value)? {
		Value::String(text) => Ok(text),
		_ => Err(Error::Internal("Expected a text value".into())),
	}
}

pub(crate) fn connection(row: TenantConnections) -> Result<TenantConnection> {
	Ok(TenantConnection {
		scope: ConnectionScope {
			connection_id: row.id.into(),
			tenant_id: row.tenant_id.into(),
			workspace_scope: from_value(row.workspace_scope)?,
			destinations: from_value(row.destinations)?,
			operations: from_value(row.operations)?,
			revoked_at: row.revoked_at,
		},
		name: row.name,
		provider: row.provider,
		account: row.account,
		state: from_value(json!(row.state))?,
		created_by: row.created_by.map(Into::into),
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

fn agent(row: TenantAgents) -> Result<TenantAgent> {
	let mut definition = row.definition;
	Ok(TenantAgent {
		id: row.id,
		tenant_id: row.tenant_id.into(),
		definition: NewSpecialist {
			agent: AgentRef {
				agent_id: row.agent_id,
				agent_version: row.agent_version,
			},
			name: row.name,
			instructions: from_value(definition["instructions"].take())?,
			engine: from_value(row.engine)?,
			uses: from_value(definition["uses"].take())?,
		},
		description: row.description,
		removed_default_tools: from_value(definition["removed_default_tools"].take())?,
		created_by_run_id: row.created_by_run_id.map(Into::into),
		saved_by: row.saved_by.into(),
		created_at: row.created_at,
	})
}

pub(crate) async fn load(tx: &mut Tx, tenant: &Tenant) -> Result<Registry> {
	let id = tenant.id.get();
	let mut registry = Registry::default();
	for row in TenantConnections::rows(tx, id).await? {
		registry.connections.insert(row.id.into(), connection(row)?);
	}
	for row in TenantModels::rows(tx, id).await? {
		registry.models.insert(
			row.id,
			TenantModel {
				id: row.id,
				tenant_id: tenant.id,
				name: row.name,
				connection_id: row.connection_id.map(Into::into),
				definition: from_value(row.definition)?,
				enabled: row.enabled,
				created_by: row.created_by.map(Into::into),
				created_at: row.created_at,
			},
		);
	}
	for row in TenantSkills::rows(tx, id).await? {
		registry.skills.insert(
			format!("{}@{}", row.skill_id, row.version),
			TenantSkill {
				id: row.id,
				tenant_id: tenant.id,
				definition: from_value(row.definition)?,
				sha256: row.sha256,
				enabled: row.enabled,
				saved_by: row.saved_by.into(),
				created_at: row.created_at,
			},
		);
	}
	for row in TenantAgents::rows(tx, id).await? {
		let agent = agent(row)?;
		registry
			.agents
			.insert(agent.definition.agent.clone(), agent);
	}
	registry.enabled_plugins = TenantPlugins::rows(tx, id)
		.await?
		.into_iter()
		.filter(|row| row.enabled && row.saved_by.is_some())
		.map(|row| row.id.into())
		.collect();
	if tenant.kind == TenantKind::Personal {
		if PlanConnections::rows(tx, id)
			.await?
			.iter()
			.any(|row| row.state == "active")
		{
			registry.subscriptions.insert(Subscription::ChatgptPlan);
		}
		for row in ExternalAgentProfiles::rows(tx, id).await? {
			if row.state == "active" {
				match row.harness.as_str() {
					"claude_code" => {
						registry.subscriptions.insert(Subscription::ExternalAgent(
							aidash_domain::external_agent::Harness::ClaudeCode,
						));
					}
					"antigravity" => {
						registry.subscriptions.insert(Subscription::ExternalAgent(
							aidash_domain::external_agent::Harness::Antigravity,
						));
					}
					_ => {}
				}
			}
		}
	}
	// Dependency policy (Deployment singleton + Tenant policy + exceptions).
	let (deployment_policy, _) = load_deployment_policy(tx).await?;
	registry.dependencies.deployment = deployment_policy;
	if let Some(row) = TenantDependencyPolicies::rows(tx, id).await?.pop() {
		registry.dependencies.tenant = from_value(row.policy)?;
		registry.dependencies.revision = row.revision;
	}
	for row in TenantDependencyExceptions::rows(tx, id).await? {
		let ex = exception_from_row(row)?;
		registry.dependencies.exceptions.insert(ex.id, ex);
	}
	// Custom OCI images and active Deployment-wide withdrawals.
	for row in TenantImages::rows(tx, id).await? {
		let image = image_from_row(row)?;
		registry.images.insert(image.id, image);
	}
	for row in ImageWithdrawals::objects()
		.all()
		.all_with_executor(tx)
		.await?
	{
		if row.reinstated_at.is_none() {
			let withdrawal = withdrawal_from_row(&row)?;
			registry.withdrawn_digests.insert(row.digest, withdrawal);
		}
	}
	Ok(registry)
}

pub(crate) async fn load_deployment_policy(tx: &mut Tx) -> Result<(DeploymentPolicy, i64)> {
	let row = DeploymentDependencyPolicy::objects()
		.filter(DeploymentDependencyPolicy::field_singleton().eq(1))
		.all_with_executor(tx)
		.await?
		.pop();
	match row {
		Some(row) => {
			let policy: DeploymentPolicy = from_value(row.policy)?;
			Ok((policy, row.revision))
		}
		None => Ok((DeploymentPolicy::default(), 0)),
	}
}

pub(crate) async fn save_deployment_policy(
	tx: &mut Tx,
	policy: &DeploymentPolicy,
	now: DateTime<Utc>,
) -> Result<i64> {
	policy.validate()?;
	let existing = DeploymentDependencyPolicy::objects()
		.filter(DeploymentDependencyPolicy::field_singleton().eq(1))
		.all_with_executor(tx)
		.await?
		.pop();
	let next_revision = existing.as_ref().map_or(1, |r| r.revision + 1);
	let row = DeploymentDependencyPolicy {
		singleton: 1,
		policy: to_value(policy)?,
		revision: next_revision,
		updated_at: now,
	};
	if existing.is_some() {
		row.put(tx).await?;
	} else {
		row.add(tx).await?;
	}
	Ok(next_revision)
}

fn exception_from_row(row: TenantDependencyExceptions) -> Result<PolicyException> {
	Ok(PolicyException {
		id: row.id,
		rule: from_value(row.rule)?,
		scope: from_value(row.scope)?,
		reason: row.reason,
		approved_by: from_value(row.approved_by)?,
		approved_at: row.approved_at,
		expires_at: row.expires_at,
		revoked_at: row.revoked_at,
		revoked_by: row.revoked_by.map(from_value).transpose()?,
	})
}

fn exception_to_row(tenant: TenantId, ex: &PolicyException) -> Result<TenantDependencyExceptions> {
	Ok(TenantDependencyExceptions {
		id: ex.id,
		tenant_id: tenant.get(),
		rule: to_value(&ex.rule)?,
		scope: to_value(&ex.scope)?,
		reason: ex.reason.clone(),
		approved_by: to_value(&ex.approved_by)?,
		approved_at: ex.approved_at,
		expires_at: ex.expires_at,
		revoked_at: ex.revoked_at,
		revoked_by: ex.revoked_by.as_ref().map(to_value).transpose()?,
	})
}

pub(crate) fn withdrawal_from_row(row: &ImageWithdrawals) -> Result<Withdrawal> {
	let kind = match row.kind.as_str() {
		"retired" => WithdrawalKind::Retired,
		"emergency" => WithdrawalKind::Emergency,
		"malware" => WithdrawalKind::Malware,
		other => {
			return Err(Error::Internal(format!(
				"Unknown withdrawal kind in database: {other}"
			)));
		}
	};
	Ok(Withdrawal {
		kind,
		reason: row.reason.clone(),
		at: row.withdrawn_at,
		grace_until: row.grace_until,
		successor_digest: row.successor_digest.clone(),
	})
}

fn status_from_columns(status: &str, detail: Option<String>) -> Result<ImageStatus> {
	match status {
		"importing" => Ok(ImageStatus::Importing),
		"held" => {
			let reason = match detail.as_deref() {
				Some("monthly_volume") => HoldReason::MonthlyVolume,
				Some("new_digests") => HoldReason::NewDigests,
				Some("concurrent_inspections") => HoldReason::ConcurrentInspections,
				Some("storage_quota") => HoldReason::StorageQuota,
				_ => HoldReason::MonthlyVolume,
			};
			Ok(ImageStatus::Held { reason })
		}
		"inspecting" => Ok(ImageStatus::Inspecting),
		"ready" => Ok(ImageStatus::Ready),
		"failed" => Ok(ImageStatus::Failed {
			reason: detail.unwrap_or_default(),
		}),
		"rejected" => Ok(ImageStatus::Rejected {
			reason: detail.unwrap_or_default(),
		}),
		other => Err(Error::Internal(format!("Unknown image status: {other}"))),
	}
}

fn status_to_columns(status: &ImageStatus) -> (String, Option<String>) {
	match status {
		ImageStatus::Importing => ("importing".into(), None),
		ImageStatus::Held { reason } => ("held".into(), Some(reason.as_str().to_owned())),
		ImageStatus::Inspecting => ("inspecting".into(), None),
		ImageStatus::Ready => ("ready".into(), None),
		ImageStatus::Failed { reason } => ("failed".into(), Some(reason.clone())),
		ImageStatus::Rejected { reason } => ("rejected".into(), Some(reason.clone())),
	}
}

pub(crate) fn image_from_row(row: TenantImages) -> Result<TenantImage> {
	Ok(TenantImage {
		id: row.id,
		tenant_id: row.tenant_id.into(),
		name: ImageName::parse(&row.name)?,
		source: from_value(row.source)?,
		digest: row.digest,
		stored_reference: row.stored_reference,
		platforms: from_value(row.platforms)?,
		size_bytes: u64::try_from(row.size_bytes).unwrap_or(0),
		is_public: row.is_public,
		status: status_from_columns(&row.status, row.status_detail)?,
		decision: row.decision.map(from_value).transpose()?,
		evaluated_at: row.evaluated_at,
		withdrawal: row.withdrawal.map(from_value).transpose()?,
		approve_for: from_value(row.approve_for)?,
		registered_by: row.registered_by.into(),
		created_at: row.created_at,
		last_used_at: row.last_used_at,
		removed_at: row.removed_at,
		bytes_deleted_at: row.bytes_deleted_at,
	})
}

fn image_to_row(img: &TenantImage, existing: Option<&TenantImages>) -> Result<TenantImages> {
	let (status, status_detail) = status_to_columns(&img.status);
	Ok(TenantImages {
		id: img.id,
		tenant_id: img.tenant_id.get(),
		name: img.name.as_str().to_owned(),
		source: to_value(&img.source)?,
		digest: img.digest.clone(),
		stored_reference: img.stored_reference.clone(),
		platforms: to_value(&img.platforms)?,
		size_bytes: i64::try_from(img.size_bytes).unwrap_or(i64::MAX),
		is_public: img.is_public,
		status,
		status_detail,
		decision: img.decision.as_ref().map(to_value).transpose()?,
		evaluated_at: img.evaluated_at,
		withdrawal: img.withdrawal.as_ref().map(to_value).transpose()?,
		approve_for: to_value(&img.approve_for)?,
		registered_by: img.registered_by.get(),
		import_attempts: existing.map_or(0, |r| r.import_attempts),
		import_lease_until: existing.and_then(|r| r.import_lease_until),
		import_next_attempt_at: existing.and_then(|r| r.import_next_attempt_at),
		created_at: img.created_at,
		last_used_at: img.last_used_at,
		removed_at: img.removed_at,
		bytes_deleted_at: img.bytes_deleted_at,
	})
}

pub(crate) async fn write_audit_events(
	tx: &mut Tx,
	tenant: TenantId,
	events: &[AuditEvent],
) -> Result<()> {
	for event in events {
		if event.tenant_id != tenant {
			return Err(Error::Internal(
				"Audit event belongs to another Tenant".into(),
			));
		}
		TenantAuditEvents {
			id: event.id,
			tenant_id: event.tenant_id.get(),
			about_workspace_id: event.about_workspace_id.map(|w| w.get()),
			actor: to_value(&event.actor)?,
			action: event.action.as_str().to_owned(),
			target: event.target.clone(),
			details: Value::Object(event.details.clone()),
			created_at: event.recorded_at,
		}
		.add(tx)
		.await?;
	}
	Ok(())
}

#[async_trait::async_trait]
impl AuditLog for Store {
	async fn page(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		filter: AuditFilter,
	) -> app::Result<AuditPage> {
		let limit = filter.limit.clamp(1, 200) as usize;
		let subject = filter.subject_id.clone();
		let before = filter.before;
		self.look_at_tenant(outside, tenant, async |tx| {
			let mut rows = TenantAuditEvents::rows(tx, tenant.get()).await?;
			rows.sort_by_key(|r| std::cmp::Reverse(r.id));
			let mut events = Vec::new();
			let mut next = None;
			for row in rows {
				if let Some(cursor) = before
					&& row.id >= cursor
				{
					continue;
				}
				if let Some(subj) = &subject {
					let target_id = row.target.get("id").and_then(Value::as_str);
					let target_digest = row.target.get("digest").and_then(Value::as_str);
					let target_name = row.target.get("name").and_then(Value::as_str);
					let ws_match = row.about_workspace_id.map(|w| w.to_string()).as_deref()
						== Some(subj.as_str());
					if target_id != Some(subj.as_str())
						&& target_digest != Some(subj.as_str())
						&& target_name != Some(subj.as_str())
						&& !ws_match
					{
						continue;
					}
				}
				if events.len() == limit {
					next = events.last().map(|e: &AuditEvent| e.id);
					break;
				}
				let action: aidash_domain::audit::AuditAction =
					from_value(Value::String(row.action))?;
				let details = match row.details {
					Value::Object(map) => map,
					_ => serde_json::Map::new(),
				};
				events.push(AuditEvent {
					id: row.id,
					tenant_id: row.tenant_id.into(),
					about_workspace_id: row.about_workspace_id.map(Into::into),
					actor: from_value(row.actor)?,
					action,
					target: row.target,
					details,
					recorded_at: row.created_at,
				});
			}
			Ok(AuditPage { events, next })
		})
		.await
	}
}

fn new_connection(new: &TenantConnection) -> Result<TenantConnections> {
	Ok(TenantConnections {
		id: new.id().get(),
		tenant_id: new.scope.tenant_id.get(),
		name: new.name.clone(),
		provider: new.provider.clone(),
		account: new.account.clone(),
		destinations: to_value(&new.scope.destinations)?,
		operations: to_value(&new.scope.operations)?,
		workspace_scope: to_value(&new.scope.workspace_scope)?,
		state: text(new.state)?,
		credential_resource: None,
		settings: json!({}),
		revision: 1,
		access_expires_at: None,
		refresh_expires_at: None,
		refresh_state: "idle".into(),
		refresh_generation: 1,
		refresh_owner: None,
		refresh_lease_until: None,
		refresh_base_revision: None,
		refresh_intent_version: None,
		revoked_at: new.scope.revoked_at,
		created_by: new.created_by.map(|person| person.get()),
		created_at: new.created_at,
		updated_at: new.updated_at,
	})
}

async fn stored_connection(
	tx: &mut Tx,
	tenant: TenantId,
	id: ConnectionId,
) -> Result<TenantConnections> {
	TenantConnections::objects()
		.filter(TenantConnections::field_tenant_id().eq(tenant.get()))
		.filter(TenantConnections::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Connection".into()))
}

impl Store {
	/// The service refused the key of a call that began at `asked`. A Worker says so too, and it
	/// may not read the rest of a Tenant.
	pub(crate) async fn connection_refused(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: ConnectionId,
		asked: DateTime<Utc>,
	) -> app::Result<()> {
		self.in_tenant(outside, tenant, async |tx| {
			let known = connection(stored_connection(tx, tenant, id).await?)?;
			let mut connection = known.clone();
			connection.refused(asked, clock(tx).await?);
			if connection == known {
				return Ok(());
			}
			save_connection(tx, &connection).await
		})
		.await
	}
}

/// The credential and the state of its refresh belong to `identity`. They stay in the row, except
/// that a revoked Connection keeps neither.
async fn save_connection(tx: &mut Tx, new: &TenantConnection) -> Result<()> {
	let stored = stored_connection(tx, new.scope.tenant_id, new.id()).await?;
	let mut row = TenantConnections {
		credential_resource: stored.credential_resource,
		settings: stored.settings,
		revision: stored.revision + 1,
		access_expires_at: stored.access_expires_at,
		refresh_expires_at: stored.refresh_expires_at,
		refresh_state: stored.refresh_state,
		refresh_generation: stored.refresh_generation,
		refresh_owner: stored.refresh_owner,
		refresh_lease_until: stored.refresh_lease_until,
		refresh_base_revision: stored.refresh_base_revision,
		refresh_intent_version: stored.refresh_intent_version,
		created_at: stored.created_at,
		..new_connection(new)?
	};
	if new.state != ConnectionState::Revoked {
		return row.put(tx).await;
	}
	// A broker still has to erase what it keeps elsewhere, and finds it by this reference.
	let resource = row
		.credential_resource
		.take_if(|name| name.starts_with(LOCAL_CREDENTIAL));
	row.access_expires_at = None;
	row.refresh_expires_at = None;
	row.refresh_state = "idle".into();
	row.refresh_generation += 1;
	row.refresh_owner = None;
	row.refresh_lease_until = None;
	row.refresh_base_revision = None;
	row.refresh_intent_version = None;
	row.put(tx).await?;
	if let Some(resource) = resource {
		purge_credential(tx, new.scope.tenant_id, &resource).await?;
	}
	Ok(())
}

fn model_row(model: &TenantModel) -> Result<TenantModels> {
	Ok(TenantModels {
		id: model.id,
		tenant_id: model.tenant_id.get(),
		name: model.name.clone(),
		connection_id: model.connection_id.map(|id| id.get()),
		definition: to_value(&model.definition)?,
		enabled: model.enabled,
		created_by: model.created_by.map(|person| person.get()),
		created_at: model.created_at,
	})
}

fn skill_row(skill: &TenantSkill) -> Result<TenantSkills> {
	Ok(TenantSkills {
		id: skill.id,
		tenant_id: skill.tenant_id.get(),
		skill_id: skill.definition.id.clone(),
		version: skill.definition.version.clone(),
		definition: to_value(&skill.definition)?,
		sha256: skill.sha256.clone(),
		enabled: skill.enabled,
		saved_by: skill.saved_by.get(),
		created_at: skill.created_at,
	})
}

fn agent_row(agent: &TenantAgent) -> Result<TenantAgents> {
	let definition = &agent.definition;
	Ok(TenantAgents {
		id: agent.id,
		tenant_id: agent.tenant_id.get(),
		agent_id: definition.agent.agent_id.clone(),
		agent_version: definition.agent.agent_version.clone(),
		name: definition.name.clone(),
		description: agent.description.clone(),
		engine: to_value(&definition.engine)?,
		definition: json!({
			"instructions": definition.instructions,
			"uses": definition.uses,
			"removed_default_tools": agent.removed_default_tools,
		}),
		saved_by: agent.saved_by.get(),
		created_by_run_id: agent.created_by_run_id.map(|run| run.get()),
		created_at: agent.created_at,
	})
}

pub(super) async fn save(
	tx: &mut Tx,
	tenant: TenantId,
	before: &Registry,
	registry: &Registry,
	now: DateTime<Utc>,
) -> Result<()> {
	// Deployment policy is owned solely by Host Access CLI (`PO.md`).
	if before.dependencies.deployment != registry.dependencies.deployment {
		return Err(Error::Internal(
			"Deployment dependency policy cannot be modified from a Tenant transaction".into(),
		));
	}
	// Each belongs to the Tenant whose rows are locked, whatever the change put there.
	if registry
		.connections
		.values()
		.map(|connection| connection.scope.tenant_id)
		.chain(registry.models.values().map(|model| model.tenant_id))
		.chain(registry.skills.values().map(|skill| skill.tenant_id))
		.chain(registry.agents.values().map(|agent| agent.tenant_id))
		.chain(registry.images.values().map(|img| img.tenant_id))
		.any(|id| id != tenant)
	{
		return Err(Error::Internal("A Registry entry of another Tenant".into()));
	}
	for (id, connection) in &registry.connections {
		match before.connections.get(id) {
			None => new_connection(connection)?.add(tx).await?,
			Some(old) if old != connection => save_connection(tx, connection).await?,
			_ => {}
		}
	}
	for (id, model) in &registry.models {
		let row = model_row(model)?;
		match before.models.get(id).map(model_row).transpose()? {
			None => row.add(tx).await?,
			Some(old) if old != row => row.put(tx).await?,
			_ => {}
		}
	}
	for (key, skill) in &registry.skills {
		match before.skills.get(key) {
			None => skill_row(skill)?.add(tx).await?,
			Some(old) if old != skill => skill_row(skill)?.put(tx).await?,
			_ => {}
		}
	}
	for (key, agent) in &before.agents {
		if registry
			.agents
			.get(key)
			.is_none_or(|new| new.id != agent.id)
		{
			agent_row(agent)?.remove(tx).await?;
		}
	}
	for (key, agent) in &registry.agents {
		if before.agents.get(key).is_none_or(|old| old.id != agent.id) {
			agent_row(agent)?.add(tx).await?;
		}
	}
	// Tenant dependency policy.
	if before.dependencies.tenant != registry.dependencies.tenant
		|| before.dependencies.revision != registry.dependencies.revision
	{
		let existing = TenantDependencyPolicies::rows(tx, tenant.get())
			.await?
			.pop();
		let row = TenantDependencyPolicies {
			tenant_id: tenant.get(),
			policy: to_value(&registry.dependencies.tenant)?,
			revision: registry.dependencies.revision,
			updated_at: now,
		};
		if existing.is_some() {
			row.put(tx).await?;
		} else {
			row.add(tx).await?;
		}
	}
	// Tenant dependency policy exceptions.
	for (id, ex) in &registry.dependencies.exceptions {
		match before.dependencies.exceptions.get(id) {
			None => exception_to_row(tenant, ex)?.add(tx).await?,
			Some(old) if old != ex => exception_to_row(tenant, ex)?.put(tx).await?,
			_ => {}
		}
	}
	// Custom OCI images.
	let stored_images: std::collections::HashMap<Uuid, TenantImages> =
		if before.images != registry.images {
			TenantImages::rows(tx, tenant.get())
				.await?
				.into_iter()
				.map(|r| (r.id, r))
				.collect()
		} else {
			Default::default()
		};
	for (id, img) in &registry.images {
		match before.images.get(id) {
			None => image_to_row(img, None)?.add(tx).await?,
			Some(old) if old != img => {
				let mut row = image_to_row(img, stored_images.get(id))?;
				if matches!(img.status, ImageStatus::Importing)
					&& !matches!(old.status, ImageStatus::Importing)
				{
					row.import_attempts = 0;
					row.import_lease_until = None;
					row.import_next_attempt_at = None;
				}
				row.put(tx).await?;
			}
			_ => {}
		}
	}
	Ok(())
}
