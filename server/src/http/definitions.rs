//! Models, Skills and Agents of the Tenant Registry, and what a Workspace may use of them
//! (ADR 0285, ADR 0291).
//!
//! Provider endpoints and credentials never come from a client.
use super::*;
use aidash_application::{
	Error as AppError, Result as AppResult,
	ports::TenantRepository,
	registry::{
		AgentDraft, ModelDraft, Registry, SkillDraft, TenantAgent, TenantModel, TenantSkill,
	},
	tenants::TenantState,
};
use aidash_domain::{
	AgentEngine, ForbiddenReason, TenantId,
	ids::PluginId,
	registry::{Entry, Localized},
	task::{
		AgentRef,
		specialist::{NewSpecialist, WorkingSet},
	},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn model(m: &TenantModel) -> Value {
	json!({
		"id": m.id,
		"version": "1",
		"slug": m.definition.model_id,
		"label": m.name,
		"provider": m.definition.provider,
		"source": m.source(),
	})
}

fn skill(s: &TenantSkill) -> Value {
	json!({
		"id": s.id,
		"version": s.definition.version,
		"name": s.definition.name.values().next(),
		"description": s.definition.description.values().next(),
		"instructions": s.definition.config["instructions"],
		"created_at": s.created_at,
	})
}

fn agent(a: &TenantAgent, skills: &BTreeMap<String, TenantSkill>) -> Value {
	let d = &a.definition;
	let model_id = match &d.engine {
		AgentEngine::InternalModel { model_id } => Some(model_id),
		AgentEngine::ExternalAcp { .. } => None,
	};
	let skill_ids: Vec<_> = d
		.uses
		.skills
		.iter()
		.filter_map(|key| skills.get(key).map(|skill| skill.id))
		.collect();
	json!({
		"id": d.agent.agent_id,
		"version": d.agent.agent_version,
		"name": d.name,
		"description": a.description,
		"instructions": d.instructions,
		"engine": d.engine,
		"model_id": model_id,
		"skill_ids": skill_ids,
		"plugin_ids": d.uses.plugins,
		"base_image": d.uses.base_image,
		"removed_default_tools": a.removed_default_tools,
		"created_at": a.created_at,
	})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillPatch {
	name: Option<String>,
	description: Option<String>,
	instructions: Option<String>,
}

fn deserialize_some<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
	T: Deserialize<'de>,
	D: serde::Deserializer<'de>,
{
	Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentPatch {
	#[serde(default, deserialize_with = "deserialize_some")]
	base_image: Option<Option<aidash_domain::custom_image::ImageChoice>>,
	name: Option<String>,
	description: Option<String>,
	instructions: Option<String>,
	engine: Option<AgentEngine>,
	skill_ids: Option<Vec<Uuid>>,
	plugin_ids: Option<Vec<PluginId>>,
	removed_default_tools: Option<BTreeSet<String>>,
}

/// A definition that names something the Tenant does not have, or that a Shared Tenant cannot pay
/// for, is one that its author can correct.
fn wrong_definition(error: AppError) -> AppError {
	match error {
		AppError::NotFound(what) => AppError::Unprocessable(format!("{what} is not available")),
		AppError::ForbiddenBecause(ForbiddenReason::WrongScope)
		| AppError::Domain(aidash_domain::Error::ForbiddenBecause(ForbiddenReason::WrongScope)) => {
			AppError::Unprocessable(
				"The definition needs a Connection of this Tenant that allows inference".into(),
			)
		}
		AppError::Invalid(reason) | AppError::Domain(aidash_domain::Error::Invalid(reason)) => {
			AppError::Unprocessable(reason)
		}
		other => other,
	}
}

/// The next version of a Skill, under the same id even if it gets another name.
fn change_skill(
	state: &mut TenantState,
	person: IdentityId,
	id: Uuid,
	patch: SkillPatch,
	now: DateTime<Utc>,
) -> AppResult<Value> {
	let former = state
		.registry
		.skills
		.values()
		.find(|skill| skill.id == id && skill.enabled)
		.map(|skill| skill.definition.clone())
		.ok_or_else(|| AppError::NotFound("Skill".into()))?;
	let mut version = state
		.registry
		.skills
		.values()
		.filter(|skill| skill.definition.id == former.id)
		.filter_map(|skill| semver::Version::parse(&skill.definition.version).ok())
		.max()
		.ok_or_else(|| AppError::Conflict("the Skill's version cannot be raised".into()))?;
	version.minor += 1;
	version.patch = 0;
	let localized = |text: String| Localized::from([("en".to_owned(), text)]);
	let mut next = Entry {
		version: version.to_string(),
		..former
	};
	if let Some(name) = patch.name {
		next.name = localized(name.trim().to_owned());
	}
	if let Some(description) = patch.description {
		next.description = localized(description);
	}
	if let Some(instructions) = patch.instructions {
		next.config["instructions"] = json!(instructions);
	}
	state
		.save_skill(person, next, now)
		.map(|saved| skill(&saved))
		.map_err(wrong_definition)
}

/// The next version of an Agent. Tasks go on with the one that they pinned.
fn change_agent(
	state: &mut TenantState,
	person: IdentityId,
	id: &str,
	patch: AgentPatch,
	now: DateTime<Utc>,
) -> AppResult<AgentRef> {
	let former = state
		.registry
		.current_agents()
		.into_iter()
		.find(|agent| agent.definition.agent.agent_id == id)
		.cloned()
		.ok_or_else(|| AppError::NotFound("Agent".into()))?;
	let mut number = former
		.definition
		.agent
		.agent_version
		.parse::<u64>()
		.map_or(2, |version| version + 1);
	let mut pin = former.definition.agent.clone();
	loop {
		pin.agent_version = number.to_string();
		if !state.registry.agents.contains_key(&pin) {
			break;
		}
		number += 1;
	}
	let change = |state: &mut TenantState| {
		let mut uses: WorkingSet = former.definition.uses.clone();
		if let Some(image) = patch.base_image {
			uses.base_image = image;
		}
		if let Some(skills) = patch.skill_ids {
			uses.skills = skills
				.into_iter()
				.map(|id| {
					state
						.registry
						.skills
						.iter()
						.find(|(_, skill)| skill.id == id && skill.enabled)
						.map(|(key, _)| key.clone())
						.ok_or_else(|| AppError::NotFound(format!("Skill {id}")))
				})
				.collect::<AppResult<_>>()?;
		}
		if let Some(plugins) = patch.plugin_ids {
			uses.plugins = plugins.iter().map(PluginId::to_string).collect();
		}
		let engine = match patch.engine {
			Some(engine) => {
				let pays = |engine: &AgentEngine| match engine {
					AgentEngine::InternalModel { model_id } => state
						.registry
						.models
						.get(model_id)
						.and_then(|model| model.connection_id),
					AgentEngine::ExternalAcp { connection_id, .. } => *connection_id,
				};
				// The Connection of the former engine came with it, and leaves with it.
				if let Some(former) = pays(&former.definition.engine) {
					uses.connections.remove(&former);
				}
				uses.connections.extend(pays(&engine));
				engine
			}
			None => former.definition.engine.clone(),
		};
		state.register_agent(
			person,
			NewSpecialist {
				agent: pin,
				name: patch
					.name
					.map_or_else(|| former.definition.name.clone(), |n| n.trim().to_owned()),
				instructions: patch
					.instructions
					.unwrap_or_else(|| former.definition.instructions.clone()),
				engine,
				uses,
			},
			now,
		)
	};
	let pin = change(state).map_err(wrong_definition)?;
	let saved = state
		.registry
		.agents
		.get_mut(&pin)
		.ok_or_else(|| AppError::Internal("Missing saved Agent".into()))?;
	saved.description = patch.description.unwrap_or(former.description);
	saved.removed_default_tools = patch
		.removed_default_tools
		.unwrap_or(former.removed_default_tools);
	Ok(pin)
}

/// What the Tenant has of one kind.
fn list(registry: &Registry, what: &str) -> Value {
	match what {
		"models" => {
			let models = registry.models.values().filter(|m| m.enabled);
			json!({"models": models.map(model).collect::<Vec<_>>()})
		}
		"skills" => {
			let skills = registry.current_skills();
			json!(skills.into_iter().map(skill).collect::<Vec<_>>())
		}
		_ => {
			let agents = registry.current_agents();
			json!(
				agents
					.into_iter()
					.map(|a| agent(a, &registry.skills))
					.collect::<Vec<_>>()
			)
		}
	}
}

enum Change {
	NewModel(ModelDraft),
	NewSkill(SkillDraft),
	NewAgent(AgentDraft),
	Skill(Uuid, SkillPatch),
	Agent(String, AgentPatch),
	NoModel(Uuid),
	NoSkill(Uuid),
	NoAgent(String),
}

/// `models`, `skills` and `agents` of `/api/tenants/{tenant}`. Everyone in the Tenant reads them.
pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let body = || -> Result<Value> { Ok(serde_json::from_slice(&req.body)?) };
	fn typed<T: serde::de::DeserializeOwned>(body: Value) -> Result<T> {
		serde_json::from_value(body).map_err(|error| Error::Unprocessable(error.to_string()))
	}
	let id = |text: &str| Uuid::parse_str(text).map_err(|_| Error::Invalid("invalid id".into()));
	if let ("GET", [what @ ("models" | "skills" | "agents")]) = (req.method.as_str(), path) {
		let listed = store
			.read_tenant(outside, tenant, |state, _| {
				state.access(person)?;
				Ok(list(&state.registry, what))
			})
			.await?;
		return Reply::json(listed);
	}
	if let ["improvements", item] = path {
		let item = id(item)?;
		if req.method == "GET" {
			return Reply::json(
				store
					.read_tenant(outside, tenant, |state, _| {
						state.access(person)?.require_administrator(tenant)?;
						state
							.registry_proposals
							.get(&item)
							.and_then(|r| r.current(&state.registry))
							.ok_or_else(|| AppError::NotFound("Registry proposal".into()))
					})
					.await?,
			);
		}
		if req.method != "POST" {
			return Err(absent());
		}
		let decision = body()?;
		return Reply::json(
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.access(person)?.require_administrator(tenant)?;
					let revision = state
						.registry_proposals
						.get(&item)
						.and_then(|r| r.current(&state.registry))
						.ok_or_else(|| AppError::NotFound("Registry proposal".into()))?;
					if decision != json!({"decline":true}) {
						if decision.get("approve") != Some(&json!(revision)) {
							return Err(AppError::Conflict("Review the latest diff".into()));
						}
						let change = revision.change;
						let patch = json!({"instructions":change.replacement});
						match change.kind.as_str() {
							"skill" => {
								let key = state
									.registry
									.current_skills()
									.into_iter()
									.find(|s| s.definition.id == change.target)
									.ok_or_else(|| AppError::NotFound("Skill".into()))?
									.id;
								change_skill(
									state,
									person,
									key,
									serde_json::from_value(patch)?,
									now,
								)?;
							}
							"agent" => {
								change_agent(
									state,
									person,
									&change.target,
									serde_json::from_value(patch)?,
									now,
								)?;
							}
							"new_agent" => {
								let engine = serde_json::from_value(decision["engine"].clone())?;
								state.save_agent(
									person,
									AgentDraft {
										base_image: None,
										name: change.target,
										description: change.benefit,
										instructions: change.replacement,
										engine,
										skill_ids: Vec::new(),
										plugin_ids: Vec::new(),
										removed_default_tools: Default::default(),
									},
									now,
								)?;
							}
							_ => return Err(AppError::Invalid("Unknown Registry target".into())),
						}
					}
					state.registry_proposals.remove(&item);
					Ok(json!({"resolved":true}))
				})
				.await?,
		);
	}
	let change = match (req.method.as_str(), path) {
		("POST", ["models"]) => Change::NewModel(typed(body()?)?),
		("POST", ["skills"]) => Change::NewSkill(typed(body()?)?),
		("POST", ["agents"]) => Change::NewAgent(typed(body()?)?),
		("PATCH", ["skills", skill]) => Change::Skill(id(skill)?, typed(body()?)?),
		("PATCH", ["agents", agent]) => Change::Agent((*agent).to_owned(), typed(body()?)?),
		("DELETE", ["models", model]) => Change::NoModel(id(model)?),
		("DELETE", ["skills", skill]) => Change::NoSkill(id(skill)?),
		("DELETE", ["agents", agent]) => Change::NoAgent((*agent).to_owned()),
		_ => return Err(absent()),
	};
	let value = store
		.transact_tenant(outside, tenant, move |state, now| {
			state.access(person)?.require_administrator(tenant)?;
			let saved = |state: &TenantState, pin: &AgentRef| {
				agent(&state.registry.agents[pin], &state.registry.skills)
			};
			Ok(match change {
				Change::NewModel(draft) => model(
					&state
						.save_model(person, &draft, now)
						.map_err(wrong_definition)?,
				),
				Change::NewSkill(draft) => skill(
					&state
						.write_skill(person, draft, now)
						.map_err(wrong_definition)?,
				),
				Change::NewAgent(draft) => {
					let pin = state
						.save_agent(person, draft, now)
						.map_err(wrong_definition)?;
					saved(state, &pin)
				}
				Change::Skill(id, patch) => change_skill(state, person, id, patch, now)?,
				Change::Agent(id, patch) => {
					let pin = change_agent(state, person, &id, patch, now)?;
					saved(state, &pin)
				}
				Change::NoModel(id) => {
					state.disable_model(person, id)?;
					Value::Null
				}
				Change::NoSkill(id) => {
					// An earlier version would come back if it stayed.
					let named = state
						.registry
						.skills
						.values()
						.find(|skill| skill.id == id)
						.map(|skill| skill.definition.id.clone())
						.ok_or_else(|| AppError::NotFound("Skill".into()))?;
					let versions: Vec<_> = state
						.registry
						.skills
						.values()
						.filter(|skill| skill.definition.id == named && skill.enabled)
						.map(|skill| skill.id)
						.collect();
					for version in versions {
						state.disable_skill(person, version)?;
					}
					Value::Null
				}
				Change::NoAgent(id) => {
					state.remove_agent(person, &id)?;
					Value::Null
				}
			})
		})
		.await?;
	if value.is_null() {
		return Ok(Reply::empty(StatusCode::NO_CONTENT));
	}
	Reply::json(value)
}

/// What the Runs of one Workspace may use, for whoever starts a Task there.
pub(super) async fn mirror(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let what = match (req.method.as_str(), path) {
		("GET", [what]) => (*what).to_owned(),
		_ => return Err(absent()),
	};
	let (person, run) = (by.person, by.run);
	let value = store
		.read_workspace(outside, ws, move |state, now| {
			state.access(person)?;
			if let Some(run) = run {
				state.participant(run, now)?;
			}
			let registry = &state.registry;
			Ok(match what.as_str() {
				"connections" => json!(tenants::connections(
					registry.connections.values(),
					&state.workspace
				)),
				"models" => {
					let here = |m: &&TenantModel| {
						m.enabled
							&& m.connection_id.is_none_or(|id| {
								registry
									.connection(id)
									.is_ok_and(|c| c.scope.for_workspace(&state.workspace).is_ok())
							})
					};
					let models = registry.models.values().filter(here);
					json!({"models": models.map(model).collect::<Vec<_>>()})
				}
				"skills" => {
					let skills = registry.current_skills();
					json!(skills.into_iter().map(skill).collect::<Vec<_>>())
				}
				"agents" => {
					let agents = state.offered_agents();
					json!(
						agents
							.into_iter()
							.map(|a| agent(a, &registry.skills))
							.collect::<Vec<_>>()
					)
				}
				_ => return Err(AppError::NotFound("Workspace route".into())),
			})
		})
		.await?;
	Reply::json(value)
}

#[cfg(test)]
mod tests;
