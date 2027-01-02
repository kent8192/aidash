//! What the Configurator can do. [`catalog`] is all of it, whichever engine asks.
use super::{
	ActionCard, Configurator, ConfiguratorDiff, ConfiguratorRepository, PurgeTarget, TargetKind,
	administrator, drafts::DraftChange, view,
};
use crate::{
	Error, OutsideTx, Result,
	images::NewImage,
	plugins::{self, Caller, Needs},
	ports::{TenantRepository, WorkspaceRepository},
	registry::{AgentDraft, ConnectionDraft, ModelDraft, SkillDraft},
	script_tools::{self, ScriptVersion},
	tenants::{NewWorkspace, TenantState},
	workspaces::Settings,
};
use aidash_domain::{
	PluginSource, TenantId, TenantPlugin, WorkspaceAccessMode, WorkspaceId, WorkspaceSlug,
	agent_plugin::{CheckReport, check::TrialCall},
	audit::AuditActor,
	dependency_policy::{NewPolicyException, Policy},
	egress::AllowedHosts,
	ids::{DutyId, IdentityId, PluginId},
	provider::ToolSpec,
	registry::bindings::QualifiedRef,
	tenant::InvitedRole,
	tool::{
		Replay,
		script::{DeclaredEffect, ScriptExampleTest, ScriptLanguage, ScriptToolConfig},
	},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The most items of one listing.
const SHOWN: usize = 200;

/// Name each tool once. The catalog and the only way to read a call both come from that, so there
/// is no tool that a model is not told of, and none that takes what the catalog does not name.
macro_rules! tools {
	($($(#[$meta:meta])* $group:ident {
		$($name:literal => $variant:ident($arguments:ty): $description:literal,)+
	})+) => {
		$($(#[$meta])*
		pub(super) enum $group {
			$($variant($arguments),)+
		})+

		pub(super) enum Call {
			$($group($group),)+
		}

		/// Every tool, as an engine gets it.
		pub fn catalog() -> Vec<ToolSpec> {
			vec![$($(ToolSpec {
				name: $name.into(),
				description: $description.into(),
				parameters: parameters::<$arguments>(),
			},)+)+]
		}

		impl Call {
			pub(super) fn read(name: &str, arguments: &Value) -> Result<Self> {
				match name {
					$($($name => read(arguments).map(|it| Self::$group($group::$variant(it))),)+)+
					_ => Err(Error::Invalid(format!("There is no tool {name}."))),
				}
			}
		}
	};
}

tools! {
	/// Take one transaction of the Tenant and nothing else.
	TenantCall {
		"connection_draft" => Connection(ConnectionDraft):
			"Write down a Connection to an outside service, or change one of the same name. This never takes a key: the person gets a form in which they give the key and settle the hosts it goes to. Never ask for a key in the conversation.",
		"model_upsert" => Model(ModelDraft):
			"Save a Model, or change the one of the same label. Its Connection must allow the operation `inference`.",
		"skill_upsert" => Skill(SkillDraft):
			"Save a Skill: instructions that Agents load. A Skill of the same name gets a new version. Agents stay on the version they have until they are saved again.",
		"agent_upsert" => Agent(AgentDraft):
			"Save an Agent that Tasks can start with. An Agent of the same name gets a new version. Its engine is a Model of the Registry or an External Agent (`claude_code`, `codex` or `antigravity`). An External Agent of a Shared Tenant needs a Connection. Send all fields: what you leave out is gone in the new version.",
		"workspace_create" => WorkspaceCreate(WorkspaceDraft):
			"Make a Workspace.",
		"tenant_invite_prepare" => Invitation(InvitationArguments):
			"Check whether an invitation can be made. This invites nobody. The link lets in whoever has it, so the person makes it themselves in the settings of the Tenant.",
		"request_human_gate" => Gate(GateArguments):
			"Ask the person to do what no tool can do: see the signing secret of a Duty's webhook, or delete a Workspace or the Tenant with all that is in it.",
		"dependency_policy_set" => DependencyPolicySet(DependencyPolicySetArguments):
			"Replace the Tenant's dependency policy. Send the current `expected_revision` from `registry_list` (`dependency_policy`). Rules marked mandatory by the Deployment still stand.",
		"dependency_policy_import" => DependencyPolicyImport(DependencyPolicyImportArguments):
			"Replace the Tenant's dependency policy by parsing a TOML document. Send the current `expected_revision`.",
		"dependency_exception_grant" => DependencyExceptionGrant(NewPolicyException):
			"Grant a scoped, expiring exception (at most 90 days) for one dependency policy rule. Mandatory Deployment rules, malware, recalls, and stale evidence cannot be waived.",
		"dependency_exception_revoke" => DependencyExceptionRevoke(DependencyExceptionRevokeArguments):
			"Revoke an active Tenant dependency policy exception by id.",
		"image_register" => ImageRegister(NewImage):
			"Register a custom OCI image by reference so Aidash imports and inspects it in the Tenant Registry. For a private registry, name a Connection whose sole operation is `image_import`.",
	}
	/// Read other tables, run something in isolation or change a Workspace.
	OutsideCall {
		"registry_list" => List(ListArguments):
			"Look up what the Tenant has, with the ids that the other tools take. With `name` one item comes in full, such as the instructions of an Agent, the code of a Script or the files of a Plugin.",
		"script_upsert" => Script(ScriptArguments):
			"Test a Script tool in isolation and save it if all test cases pass. A Script of the same name gets a new version.",
		"plugin_files_write" => PluginDraft(DraftChange):
			"Write files of an Agent Plugin, with its Skills and MCP servers, into a draft of this conversation. Nobody can use a draft. As soon as it can be tested, this answers a `source` for `plugin_register_and_test`. Never write a Secret into a file.",
		"plugin_register_and_test" => Plugin(PluginArguments):
			"Test an Agent Plugin in isolation and keep a copy of it in the Registry. A draft is kept only if it passes. Agents can use the Plugin only after `plugin_set_enabled`.",
		"plugin_set_enabled" => PluginSwitch(PluginSwitch):
			"Let Agents use a Plugin of the Registry, or stop that.",
		"workspace_update" => WorkspaceUpdate(WorkspaceChange):
			"Change the settings of a Workspace, or let people of the Tenant into a restricted one. What you leave out stays as it is.",
		"image_approve" => ImageApprove(ImageApproveArguments):
			"Approve an inspected custom image digest for a Workspace. When the decision requires approval, list every High finding id in `acknowledge`.",
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ListKind {
	Models,
	Skills,
	Agents,
	Plugins,
	Scripts,
	Connections,
	Workspaces,
	Members,
	Images,
	DependencyPolicy,
}

impl ListKind {
	pub(super) fn name(self) -> &'static str {
		match self {
			Self::Models => "models",
			Self::Skills => "skills",
			Self::Agents => "agents",
			Self::Plugins => "plugins",
			Self::Scripts => "scripts",
			Self::Connections => "connections",
			Self::Workspaces => "workspaces",
			Self::Members => "members",
			Self::Images => "images",
			Self::DependencyPolicy => "dependency_policy",
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ListArguments {
	kind: ListKind,
	#[serde(default)]
	name: Option<String>,
}

impl ListArguments {
	pub(super) fn all(kind: ListKind) -> Self {
		Self { kind, name: None }
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceDraft {
	label: String,
	/// Its name in URLs. Left out, it is made from the label.
	#[serde(default)]
	slug: Option<WorkspaceSlug>,
	/// `open` to everyone in the Tenant, which is the default, or `restricted` to its own members.
	#[serde(default)]
	access_mode: Option<WorkspaceAccessMode>,
	/// Whether Aidash keeps facts from ended Tasks for later ones.
	#[serde(default)]
	dreaming_enabled: Option<bool>,
	/// Where its sandboxed tools and External Agents can connect to. Left out, every public host.
	#[serde(default)]
	network: Option<AllowedHosts>,
	/// People of the Tenant who are in it from the start, beside the person you answer.
	#[serde(default)]
	member_ids: BTreeSet<IdentityId>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceChange {
	/// Which Workspace to change.
	slug: WorkspaceSlug,
	#[serde(default)]
	label: Option<String>,
	#[serde(default)]
	access_mode: Option<WorkspaceAccessMode>,
	#[serde(default)]
	dreaming_enabled: Option<bool>,
	/// Where its sandboxed tools and External Agents can connect to. This replaces the whole list
	/// of hosts. `allow_all` false without hosts blocks every connection.
	#[serde(default)]
	network: Option<AllowedHosts>,
	/// People of the Tenant to let in.
	#[serde(default)]
	member_ids: BTreeSet<IdentityId>,
	/// Has to be true to let people in: they will read everything that was ever written there. Set
	/// it only if the person agreed to that in this conversation.
	#[serde(default)]
	history_disclosure_accepted: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct InvitationArguments {
	/// Only an Owner invites an `admin`.
	role: InvitedRole,
	/// Restricted Workspaces that it opens as well.
	#[serde(default)]
	workspace_ids: BTreeSet<WorkspaceId>,
}

/// Providers take no tool whose arguments are one of several objects, so the choice is a field.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GateArguments {
	gate: Gate,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Gate {
	IssueWebhookSecret {
		workspace_id: WorkspaceId,
		duty_id: DutyId,
	},
	ConfirmPurge {
		target_kind: PurgeTarget,
		target_id: Uuid,
	},
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ScriptArguments {
	/// Letters, digits, `.`, `_` and `-`.
	name: String,
	description: String,
	language: ScriptLanguage,
	/// Reads its input as JSON from standard input and writes its output as JSON to standard output.
	source_code: String,
	/// At least one. Each gives an input and the output or the error that has to come of it.
	test_cases: Vec<ScriptExampleTest>,
	/// JSON schema of the input.
	input_schema: Value,
	/// JSON schema of the output.
	output_schema: Value,
	/// What it reaches beyond its input: `records:read`, `records:write`, `scripts:invoke`,
	/// `aidash:tasks` or `external:` with the name of a service.
	#[serde(default)]
	declared_effects: BTreeSet<DeclaredEffect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PluginArguments {
	/// Where the Plugin comes from. An `authored` one is a draft of this conversation.
	source: PluginSource,
	/// Where an Artifact is. The other kinds of source have no Workspace.
	#[serde(default)]
	workspace_id: Option<WorkspaceId>,
	/// Calls to try. A server passes only if one of its tools was called.
	#[serde(default)]
	trial: Vec<TrialCall>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PluginSwitch {
	plugin_id: PluginId,
	enabled: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DependencyPolicySetArguments {
	expected_revision: i64,
	policy: Policy,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DependencyPolicyImportArguments {
	expected_revision: i64,
	toml: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DependencyExceptionRevokeArguments {
	exception_id: Uuid,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ImageApproveArguments {
	workspace_id: WorkspaceId,
	image_id: Uuid,
	digest: String,
	#[serde(default)]
	acknowledge: BTreeSet<String>,
}

/// The JSON schema of `T`, without room for a field that `T` does not have.
fn parameters<T: JsonSchema>() -> Value {
	let mut schema = schemars::schema_for!(T).to_value();
	if let Some(schema) = schema.as_object_mut() {
		schema.remove("$schema");
		schema.remove("title");
	}
	close(&mut schema);
	schema
}

fn close(schema: &mut Value) {
	match schema {
		Value::Object(map) => {
			map.values_mut().for_each(close);
			if map.contains_key("properties") {
				map.insert("additionalProperties".into(), json!(false));
			}
		}
		Value::Array(items) => items.iter_mut().for_each(close),
		_ => {}
	}
}

/// What is wrong is told without the value: that may be a key somebody put into the wrong place.
fn read<T: JsonSchema + DeserializeOwned>(arguments: &Value) -> Result<T> {
	jsonschema::validator_for(&parameters::<T>())
		.map_err(|error| Error::Internal(error.to_string()))?
		.validate(arguments)
		.map_err(|error| {
			let place = error.instance_path.to_string();
			let place = if place.is_empty() { "/" } else { &place };
			Error::Invalid(format!("{place}: {}", error.masked()))
		})?;
	T::deserialize(arguments).map_err(|error| Error::Invalid(error.to_string()))
}

/// What a call did, for the engine and for the person.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Effect {
	pub(super) result: Value,
	pub(super) diff: Option<ConfiguratorDiff>,
	pub(super) card: Option<ActionCard>,
}

impl Effect {
	fn told(result: Value) -> Self {
		Self {
			result,
			diff: None,
			card: None,
		}
	}

	fn changed(
		kind: TargetKind,
		id: String,
		label: &str,
		before: Option<&Value>,
		after: &Value,
	) -> Self {
		let diff = ConfiguratorDiff::of(kind, Some(id.clone()), label, before, after);
		let done = match before {
			None => "Created",
			Some(_) if diff.fields.is_empty() => "Unchanged",
			Some(_) => "Changed",
		};
		Self {
			result: json!({"message": format!("{done}: {label}"), "id": id}),
			diff: (!diff.fields.is_empty()).then_some(diff),
			card: None,
		}
	}
}

impl TenantCall {
	/// `state` is a copy of `before` to work on. The rows decide what `person` may do.
	pub(super) fn apply(
		self,
		before: &TenantState,
		state: &mut TenantState,
		person: IdentityId,
		session: Uuid,
		now: DateTime<Utc>,
	) -> Result<Effect> {
		let known = &before.registry;
		let actor = AuditActor::Configurator {
			identity_id: person,
			session_id: session,
			name: None,
		};
		Ok(match self {
			Self::Connection(draft) => {
				let (id, suggested) = state.draft_connection(person, draft, now)?;
				let row = state.registry.connection(id)?;
				let mut effect = Effect::changed(
					TargetKind::Connection,
					id.to_string(),
					&row.name,
					known.connections.get(&id).map(view::connection).as_ref(),
					&view::connection(row),
				);
				if let Some(suggested_hosts) = suggested {
					effect.result["next"] = json!(
						"The person has to give the key now, in the form that this answer shows them."
					);
					effect.card = Some(ActionCard::SecretInput {
						connection_id: id,
						name: row.name.clone(),
						provider: row.provider.clone(),
						suggested_hosts,
					});
				}
				effect
			}
			Self::Model(draft) => {
				let row = state.save_model(person, &draft, now)?;
				Effect::changed(
					TargetKind::Model,
					row.id.to_string(),
					&row.name,
					known.models.get(&row.id).map(view::model).as_ref(),
					&view::model(&row),
				)
			}
			Self::Skill(draft) => {
				let row = state.write_skill(person, draft, now)?;
				let former = known
					.current_skills()
					.into_iter()
					.find(|skill| skill.definition.id == row.definition.id)
					.map(view::skill);
				let after = view::skill(&row);
				Effect::changed(
					TargetKind::Skill,
					row.id.to_string(),
					view::title(&after),
					former.as_ref(),
					&after,
				)
			}
			Self::Agent(draft) => {
				let pin = state.save_agent(person, draft, now)?;
				let former = known
					.current_agents()
					.into_iter()
					.find(|agent| agent.definition.agent.agent_id == pin.agent_id)
					.map(|agent| view::agent(agent, known));
				let after = view::agent(&state.registry.agents[&pin], &state.registry);
				Effect::changed(
					TargetKind::Agent,
					pin.agent_id,
					view::title(&after),
					former.as_ref(),
					&after,
				)
			}
			Self::WorkspaceCreate(draft) => {
				let row = state.create_workspace(
					person,
					NewWorkspace {
						label: draft.label,
						slug: draft.slug,
						access_mode: draft.access_mode.unwrap_or(WorkspaceAccessMode::Open),
						dreaming_enabled: draft.dreaming_enabled,
						network: draft.network,
						member_ids: draft.member_ids.clone(),
						// Nothing was written there yet that anybody could read.
						history_disclosure_accepted: true,
					},
					now,
				)?;
				workspace_changed(None, view::workspace(&row), &draft.member_ids)
			}
			Self::Invitation(new) => {
				// What becomes of the copy is thrown away, the token with it.
				before
					.clone()
					.invite(person, new.role, &new.workspace_ids, true, now)?;
				let workspaces = new
					.workspace_ids
					.iter()
					.map(|id| Ok(before.workspace(*id)?.label.as_str()))
					.collect::<Result<Vec<_>>>()?;
				let plan = json!({"role": new.role, "workspaces": workspaces});
				Effect {
					diff: Some(ConfiguratorDiff::of(
						TargetKind::Invitation,
						None,
						"no link yet",
						None,
						&plan,
					)),
					..Effect::told(json!({
						"message": "This invitation can be made. Nobody is invited until the person makes its link in the settings of the Tenant.",
						"invitation": plan,
					}))
				}
			}
			Self::Gate(GateArguments { gate }) => {
				let card = gate.card(state, person)?;
				Effect {
					card: Some(card),
					..Effect::told(
						json!({"message": "The person was asked to do this themselves."}),
					)
				}
			}
			Self::DependencyPolicySet(args) => {
				let before_view = view::dependency_policy(&before.registry.dependencies, now);
				let revision = state.set_dependency_policy(
					person,
					args.expected_revision,
					args.policy,
					actor,
					now,
				)?;
				let after_view = view::dependency_policy(&state.registry.dependencies, now);
				let mut effect = Effect::changed(
					TargetKind::DependencyPolicy,
					state.tenant.id.to_string(),
					"Dependency policy",
					Some(&before_view),
					&after_view,
				);
				effect.result["revision"] = json!(revision);
				effect
			}
			Self::DependencyPolicyImport(args) => {
				let before_view = view::dependency_policy(&before.registry.dependencies, now);
				let revision = state.import_dependency_policy_toml(
					person,
					args.expected_revision,
					&args.toml,
					actor,
					now,
				)?;
				let after_view = view::dependency_policy(&state.registry.dependencies, now);
				let mut effect = Effect::changed(
					TargetKind::DependencyPolicy,
					state.tenant.id.to_string(),
					"Dependency policy",
					Some(&before_view),
					&after_view,
				);
				effect.result["revision"] = json!(revision);
				effect
			}
			Self::DependencyExceptionGrant(new) => {
				let id = state.grant_dependency_exception(person, new, actor, now)?;
				let row = &state.registry.dependencies.exceptions[&id];
				let label = row.rule.stable_id();
				Effect::changed(
					TargetKind::DependencyException,
					id.to_string(),
					&label,
					None,
					&view::dependency_exception(row),
				)
			}
			Self::DependencyExceptionRevoke(args) => {
				let former = before
					.registry
					.dependencies
					.exceptions
					.get(&args.exception_id)
					.map(view::dependency_exception);
				state.revoke_dependency_exception(person, args.exception_id, actor, now)?;
				let row = &state.registry.dependencies.exceptions[&args.exception_id];
				let label = row.rule.stable_id();
				Effect::changed(
					TargetKind::DependencyException,
					args.exception_id.to_string(),
					&label,
					former.as_ref(),
					&view::dependency_exception(row),
				)
			}
			Self::ImageRegister(new) => {
				let id = state.register_image(person, new, actor, now)?;
				let row = &state.registry.images[&id];
				Effect::changed(
					TargetKind::Image,
					id.to_string(),
					row.name.as_str(),
					None,
					&view::image(row),
				)
			}
		})
	}
}

impl Gate {
	/// The label is the row's own, so that nobody confirms one thing and deletes another.
	fn card(self, state: &TenantState, person: IdentityId) -> Result<ActionCard> {
		Ok(match self {
			Self::IssueWebhookSecret {
				workspace_id,
				duty_id,
			} => {
				state.workspace(workspace_id)?;
				ActionCard::IssueWebhookSecret {
					workspace_id,
					duty_id,
				}
			}
			Self::ConfirmPurge {
				target_kind,
				target_id,
			} => {
				let label = match target_kind {
					PurgeTarget::Tenant if state.tenant.id.get() == target_id => {
						state.require_deletion(person)?;
						state.tenant.label.clone()
					}
					PurgeTarget::Tenant => return Err(Error::NotFound("Tenant".into())),
					PurgeTarget::Workspace => {
						let id = target_id.into();
						state.require_workspace_deletion(person, id)?;
						state.workspace(id)?.label.clone()
					}
				};
				ActionCard::ConfirmPurge {
					target_kind,
					target_id,
					label,
				}
			}
		})
	}
}

fn workspace_changed(
	before: Option<Value>,
	mut after: Value,
	let_in: &BTreeSet<IdentityId>,
) -> Effect {
	if !let_in.is_empty() {
		after["member_ids"] = json!(let_in);
	}
	Effect::changed(
		TargetKind::Workspace,
		after["id"].as_str().unwrap_or_default().to_owned(),
		view::title(&after),
		before.as_ref(),
		&after,
	)
}

impl<R: TenantRepository + WorkspaceRepository + ConfiguratorRepository> Configurator<'_, R> {
	pub(super) async fn reach_out(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
		call: OutsideCall,
	) -> Result<Effect> {
		match call {
			OutsideCall::PluginDraft(change) => {
				self.write_plugin(outside, tenant, person, session, change)
					.await
			}
			OutsideCall::List(wanted) => self.list(outside, tenant, person, wanted).await,
			OutsideCall::Script(new) => self.save_script(outside, tenant, person, new).await,
			OutsideCall::Plugin(new) => {
				self.test_plugin(outside, tenant, person, session, new)
					.await
			}
			OutsideCall::PluginSwitch(PluginSwitch { plugin_id, enabled }) => {
				let by = self.access(outside, tenant, person).await?;
				let former = self.plugins.get(Caller::Tenant(by), plugin_id).await?;
				let row = if enabled {
					plugins::save_and_enable(self.plugins, by, plugin_id, None).await?
				} else {
					plugins::disable(self.plugins, by, plugin_id).await?
				};
				Ok(Effect::changed(
					TargetKind::Plugin,
					plugin_id.to_string(),
					&row.package.name.to_string(),
					Some(&view::plugin(&former)),
					&view::plugin(&row),
				))
			}
			OutsideCall::WorkspaceUpdate(change) => {
				self.update_workspace(outside, tenant, person, change).await
			}
			OutsideCall::ImageApprove(args) => {
				self.approve_image(outside, tenant, person, session, args)
					.await
			}
		}
	}

	async fn list(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		ListArguments { kind, name }: ListArguments,
	) -> Result<Effect> {
		let by = self.access(outside, tenant, person).await?;
		let items: Vec<Value> = match kind {
			ListKind::Plugins => {
				let mut rows = self.plugins.list(Caller::Tenant(by)).await?;
				// Packages can share a name. People mean the one that came last.
				rows.sort_by_key(|row| std::cmp::Reverse((row.created_at, row.id)));
				if let Some(named) = &name
					&& let Some(row) = rows
						.iter()
						.find(|row| row.package.name.as_str() == named.trim())
				{
					let files = self
						.plugins
						.pinned_files(outside, Caller::Tenant(by), row)
						.await?;
					vec![view::plugin_with(row, &files)]
				} else {
					rows.iter().map(view::plugin).collect()
				}
			}
			ListKind::Scripts => newest(self.scripts.list(by).await?)
				.iter()
				.map(view::script)
				.collect(),
			_ => {
				let people = if kind == ListKind::Members {
					self.repository.people(outside, by).await?
				} else {
					Default::default()
				};
				self.repository
					.read_tenant(outside, tenant, move |state, now| {
						administrator(state, person)?;
						let registry = &state.registry;
						Ok(match kind {
							ListKind::Models => registry.models.values().map(view::model).collect(),
							ListKind::Skills => registry
								.current_skills()
								.into_iter()
								.map(view::skill)
								.collect(),
							ListKind::Agents => registry
								.current_agents()
								.into_iter()
								.map(|agent| view::agent(agent, registry))
								.collect(),
							ListKind::Connections => registry
								.connections
								.values()
								.map(view::connection)
								.collect(),
							ListKind::Workspaces => {
								state.workspaces.values().map(view::workspace).collect()
							}
							ListKind::Members => state
								.members
								.values()
								.map(|row| view::member(row, people.get(&row.identity_id)))
								.collect(),
							ListKind::Images => registry
								.images
								.values()
								.filter(|img| img.removed_at.is_none())
								.map(view::image)
								.collect(),
							ListKind::DependencyPolicy => {
								vec![view::dependency_policy(&registry.dependencies, now)]
							}
							ListKind::Plugins | ListKind::Scripts => Vec::new(),
						})
					})
					.await?
			}
		};
		if let Some(name) = name {
			let item = items
				.into_iter()
				.find(|item| view::title(item) == name.trim())
				.ok_or_else(|| {
					Error::Invalid(format!("No item of that name in {}.", kind.name()))
				})?;
			return Ok(Effect::told(
				json!({"message": view::title(&item), "item": item}),
			));
		}
		let total = items.len();
		let shown: Vec<_> = items.into_iter().take(SHOWN).map(view::brief).collect();
		Ok(Effect::told(json!({kind.name(): shown, "total": total})))
	}

	async fn save_script(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		new: ScriptArguments,
	) -> Result<Effect> {
		let by = self.access(outside, tenant, person).await?;
		let former = newest(self.scripts.list(by).await?)
			.into_iter()
			.find(|script| script.reference.id == new.name);
		let version = match &former {
			Some(former) => {
				let mut version = semver::Version::parse(&former.reference.version)
					.map_err(|_| Error::Conflict("the Script's version cannot be raised".into()))?;
				version.minor += 1;
				version.patch = 0;
				version.to_string()
			}
			None => "1.0.0".into(),
		};
		let only_reads = new.declared_effects.iter().all(|effect| {
			matches!(
				effect,
				DeclaredEffect::RecordsRead | DeclaredEffect::Aidash(_)
			)
		});
		let script = ScriptVersion {
			tenant_id: tenant,
			id: Uuid::new_v4(),
			reference: QualifiedRef {
				id: new.name,
				version,
			},
			description: new.description,
			config: ScriptToolConfig {
				language: new.language,
				source: new.source_code,
				dependencies: Vec::new(),
				declared_effects: new.declared_effects,
				replay: if only_reads {
					Replay::ReadOnly
				} else {
					Replay::Unsafe
				},
				input_schema: new.input_schema,
				output_schema: new.output_schema,
				examples: new.test_cases,
				image: None,
			},
			artifacts: Vec::new(),
		};
		script_tools::register(outside, self.scripts, self.runner, by, &script).await?;
		Ok(Effect::changed(
			TargetKind::Script,
			script.id.to_string(),
			&script.reference.id,
			former.as_ref().map(view::script).as_ref(),
			&view::script(&script),
		))
	}

	async fn test_plugin(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
		new: PluginArguments,
	) -> Result<Effect> {
		let by = self.access(outside, tenant, person).await?;
		let known = self.plugins.list(Caller::Tenant(by)).await?;
		let tested = match &new.source {
			// The Registry may have the very files already, from here or from elsewhere.
			PluginSource::Authored { digest } => {
				match known.iter().find(|row| row.package.digest == *digest) {
					Some(row) => Some(row.id),
					None => {
						let files = self.drafted(outside, by, session, digest).await?;
						let (kept, report) = plugins::author(
							outside,
							self.plugins,
							self.trials,
							by,
							&files,
							new.trial,
						)
						.await?;
						return Ok(match kept {
							Some(row) => plugin_tested(None, &row, &report),
							None => Effect::told(json!({
								"message": "The draft did not pass, so the Registry has no copy of it. Repair the files and test the new source.",
								"passed": false,
								"report": report,
							})),
						});
					}
				}
			}
			_ => None,
		};
		let from = match new.workspace_id {
			Some(id) => Some(
				self.repository
					.read_workspace(outside, id, |state, _| state.access(person))
					.await?,
			),
			None => None,
		};
		let id = match tested {
			Some(id) => id,
			None => {
				plugins::pin(outside, self.plugins, by, new.source, from)
					.await?
					.id
			}
		};
		let report = plugins::test(
			outside,
			self.plugins,
			self.trials,
			by,
			id,
			Needs::Everything(new.trial),
		)
		.await?;
		let row = self.plugins.get(Caller::Tenant(by), id).await?;
		let former = known.iter().find(|known| known.id == id);
		Ok(plugin_tested(former, &row, &report))
	}

	async fn update_workspace(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		change: WorkspaceChange,
	) -> Result<Effect> {
		let slug = change.slug;
		let id = self
			.repository
			.read_tenant(outside, tenant, |state, _| {
				administrator(state, person)?;
				state
					.workspaces
					.values()
					.find(|workspace| workspace.slug == slug)
					.map(|workspace| workspace.id)
					.ok_or_else(|| Error::Invalid("There is no Workspace of this slug.".into()))
			})
			.await?;
		let settings = Settings {
			label: change.label,
			access_mode: change.access_mode,
			dreaming_enabled: change.dreaming_enabled,
			network: change.network,
		};
		let (members, accepted) = (change.member_ids, change.history_disclosure_accepted);
		self.repository
			.transact(outside, id, |state, now| {
				let before = view::workspace(&state.workspace);
				state.change_settings(person, settings, now)?;
				for member in &members {
					state.add_member(person, *member, accepted, now)?;
				}
				Ok(workspace_changed(
					Some(before),
					view::workspace(&state.workspace),
					&members,
				))
			})
			.await
	}

	async fn approve_image(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
		args: ImageApproveArguments,
	) -> Result<Effect> {
		self.repository
			.read_tenant(outside, tenant, |state, _| {
				administrator(state, person)?;
				state.workspace(args.workspace_id)?;
				Ok(())
			})
			.await?;
		let actor = AuditActor::Configurator {
			identity_id: person,
			session_id: session,
			name: None,
		};
		self.repository
			.transact(outside, args.workspace_id, |state, now| {
				let former = state
					.image_approvals
					.get(&args.image_id)
					.map(view::image_approval);
				let label = state
					.registry
					.images
					.get(&args.image_id)
					.map(|img| img.name.as_str().to_owned())
					.unwrap_or_else(|| args.image_id.to_string());
				let approval = state.approve_image(
					person,
					args.image_id,
					&args.digest,
					args.acknowledge,
					actor,
					now,
				)?;
				Ok(Effect::changed(
					TargetKind::Image,
					args.image_id.to_string(),
					&label,
					former.as_ref(),
					&view::image_approval(&approval),
				))
			})
			.await
	}
}

fn plugin_tested(
	former: Option<&TenantPlugin>,
	row: &TenantPlugin,
	report: &CheckReport,
) -> Effect {
	let mut effect = Effect::changed(
		TargetKind::Plugin,
		row.id.to_string(),
		row.package.name.as_str(),
		former.map(view::plugin).as_ref(),
		&view::plugin(row),
	);
	effect.result = json!({
		"message": if report.passed() {
			"The copy in the Registry passed. Agents can use it once it is enabled."
		} else {
			"The copy is in the Registry, but it did not pass."
		},
		"id": row.id,
		"passed": report.passed(),
		"report": report,
	});
	effect
}

/// The newest version of each Script.
fn newest(scripts: Vec<ScriptVersion>) -> Vec<ScriptVersion> {
	let mut newest = std::collections::BTreeMap::<String, ScriptVersion>::new();
	let number = |script: &ScriptVersion| semver::Version::parse(&script.reference.version).ok();
	for script in scripts {
		if newest
			.get(&script.reference.id)
			.is_none_or(|known| number(known) < number(&script))
		{
			newest.insert(script.reference.id.clone(), script);
		}
	}
	newest.into_values().collect()
}
