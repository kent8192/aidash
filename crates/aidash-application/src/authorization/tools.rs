//! Current tool authority, plugin delegation, and builtin visibility are use cases.
use crate::{
	Error, OutsideTx, Result,
	capabilities::approvals::{CALL_UNAPPROVED, INVOKE},
	ports::authorization::tools::{AgentToolRepository, AgentToolScope, MemberAuthority},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::coordination::{call::CallRefusal, task::TaskRefusal};
use aidash_domain::{
	RunMetadata,
	exposure::{self, CapabilityIdentity},
	federation::tool_lists::{
		OwnedRemoteToolLists, ToolVerdict, UNAVAILABLE_TOOL, call_keys, list_key,
		registry_operation,
	},
	provider::ToolCall,
	registry::{
		AgentConfig, EntityRef,
		bindings::{QualifiedRef, SKILL_ASSET_READ},
	},
	tool::{
		AuthorityRefusal, AuthorizationRequirement, CorePermission, RefusalCheck, ResourceTarget,
		ToolConfig, ToolContract, ToolIdentity, ToolReach,
	},
};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Replace foreign authority before evaluating a tool flag.
pub async fn refresh(
	outside: &mut crate::OutsideTx,
	repository: &dyn AgentToolRepository,
) -> Result<()> {
	if !repository.is_remote() {
		return Ok(());
	}

	if !repository.replace_remote_authority(outside).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	Ok(())
}

/// The model named a task the Run cannot address. Absent and hidden read the same.
fn task_not_found() -> Error {
	Error::ToolRefused(TaskRefusal::NotVisible.refused())
}

/// Foreign execution can address only its admitted Task and Thread.
pub fn remote_identifier(run: &RunMetadata, kind: &str, id: &str) -> Result<String> {
	// `memory` is no longer refused: a remote Run's memory tools are served by its Home (ADR 0126).
	if kind == "run" && id != run.id.to_string() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if (kind == "task" && id != run.task_id.to_string())
		|| (kind == "thread" && id != run.thread_id.to_string())
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(format!("{}/{kind}s/{id}", run.home_node))
}

/// The `<id>@<version>` an approval names for the tool, when the tool is one the
/// Tenant's HTTP, MCP or Agent Plugin policy approves outside its contract.
fn approval_reference(contract: &ToolContract) -> Option<(String, String)> {
	match &contract.identity {
		ToolIdentity::Descriptor(reference) => {
			Some((reference.id.clone(), reference.version.clone()))
		}
		ToolIdentity::Registry(reference) => {
			Some((reference.id.clone(), reference.version.clone()))
		}
		ToolIdentity::AgentPlugin(tool) => {
			let digest = tool.digest.strip_prefix("sha256:").unwrap_or(&tool.digest);
			Some((
				format!("agent-plugin:{}/{}/{}", tool.plugin, tool.server, tool.tool),
				digest.chars().take(12).collect(),
			))
		}
		ToolIdentity::Builtin(_) => None,
	}
}

/// The Run's authority refused `call`: an Authority Pause that names the tool and the check.
fn refused(call: &ToolCall, check: RefusalCheck, action: Option<&str>) -> Error {
	Error::AuthorityRefused(Box::new(AuthorityRefusal {
		tool: call.name.clone(),
		check,
		action: action.map(str::to_owned),
		subject: None,
		call: None,
	}))
}

/// What the Federation tool lists decide for a remote Run's call (ADR 0139). Without lists
/// (the Home shares the receiver's Tenant) only Reach never refuses, which `authorize` did
/// already. A tool that is blocked or Reach never answers the same words as a tool that does
/// not exist; one that a side merely lacks stops the Run so that side's people can answer.
///
/// `member` is a Subnode member of a Run that a Remote Grant started: it answers to the lists of
/// that creating Run (ADR 0110), except for the coordination tools, which act only inside the
/// Subnode. Nobody can be asked on a member's behalf, so a tool a side merely lacks is refused.
fn federation_gate(
	call: &ToolCall,
	lists: Option<&OwnedRemoteToolLists>,
	contract: &ToolContract,
	operation: &str,
	member: bool,
) -> Result<()> {
	let Some(lists) = lists else {
		return Ok(());
	};
	let key = list_key(contract, operation);
	if member && aidash_domain::subnodes::COORDINATION_TOOLS.contains(&key.as_str()) {
		return Ok(());
	}
	// A message that sends files needs its own key as well as the plain one (decision 6).
	for key in call_keys(key, &call.arguments) {
		match lists.lists().decide(contract.reach, &key) {
			ToolVerdict::Usable => {}
			ToolVerdict::Unavailable => return Err(Error::Invalid(UNAVAILABLE_TOOL.into())),
			ToolVerdict::Ask(_) if member => {
				return Err(Error::Refused(
					"this tool is not available to Subnode members of this Run".into(),
				));
			}
			// The key the lists matched travels as the refusal's action, so the pause can say
			// which pattern its answer adds without resolving the tool again.
			ToolVerdict::Ask(lacking) => {
				return Err(refused(
					call,
					RefusalCheck::FederationTools {
						home: lacking.home,
						receiver: lacking.receiver,
					},
					Some(&key),
				));
			}
		}
	}
	Ok(())
}

/// Whether work a remote Run started with the builtin tool `tool`, a running command, a Live
/// preview or a Subnode member's call, must now stop: the tool is no longer usable under both
/// Nodes' lists (ADR 0139, decision 12). A Block added, an Allowance or a Request that no
/// longer names it, or a Reach that never answers all withdraw it, as a list change acts like a
/// withdrawal of authority. Without lists (the Home shares the receiver's Tenant) the Tenant's
/// policy decides and nothing is withdrawn here. A tool the table does not know withdraws too,
/// so a new tool must be classified before work depends on it.
pub fn tool_withdrawn(lists: Option<&OwnedRemoteToolLists>, tool: &str) -> bool {
	let Some(lists) = lists else {
		return false;
	};
	let Some(reach) = aidash_domain::tool::builtin_reach(tool) else {
		return true;
	};
	!matches!(lists.lists().decide(reach, tool), ToolVerdict::Usable)
}

/// Name the check behind a plain refusal (`Forbidden` or `Unauthorized`); every other outcome,
/// a refusal already named included, passes through.
fn named<T>(
	result: Result<T>,
	call: &ToolCall,
	check: RefusalCheck,
	action: Option<&str>,
) -> Result<T> {
	result.map_err(|error| match error {
		Error::ForbiddenBecause(_) | Error::Unauthorized => refused(call, check, action),
		error => error,
	})
}

/// Resolve the pinned tool identity, never the model-chosen alias, against a Subnode allowance.
fn allowed_in_subnode(
	repository: &dyn AgentToolRepository,
	contract: &ToolContract,
	member: &MemberAuthority,
) -> Result<bool> {
	let journal = matches!(&contract.identity, ToolIdentity::Builtin(name)
		if ["builtin:journal_query", "builtin:journal_search", "builtin:journal_read"].contains(&name.as_str()));
	let (name, secret) = match &contract.identity {
		ToolIdentity::Builtin(name) => (
			name.strip_prefix("builtin:").unwrap_or(name).to_owned(),
			None,
		),
		ToolIdentity::Registry(reference) => {
			let Some(snapshot) = repository.binding_snapshot() else {
				return Ok(false);
			};
			let mut matches = snapshot.bindings.iter().filter(|binding| {
				binding.identity.local() == *reference
					&& binding.definition.kind == "tool"
					&& binding.excluded_reason.is_none()
			});
			let Some(binding) = matches.next() else {
				return Ok(false);
			};
			if matches.next().is_some() {
				return Ok(false);
			}
			(
				binding.identity.resource_id(),
				aidash_domain::tenant_secrets::definition_secret(&binding.definition),
			)
		}
		ToolIdentity::Descriptor(reference) => {
			let Some(binding) = repository.binding_snapshot().and_then(|snapshot| {
				snapshot.bindings.iter().find(|binding| {
					binding.identity == *reference && binding.excluded_reason.is_none()
				})
			}) else {
				return Ok(false);
			};
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(binding.definition.config.clone())?;
			let name = if descriptor.provider.starts_with("core.") {
				descriptor.operation
			} else {
				reference.resource_id()
			};
			(
				name,
				aidash_domain::tenant_secrets::definition_secret(&binding.definition),
			)
		}
		ToolIdentity::AgentPlugin(_) => return Ok(false),
	};
	// A conducted Participant reads the Skills its Agent version binds even when
	// its ordinary tool allowance is narrower (#1339). Only the support operations
	// of a Skill this Run actually holds are added; an unrelated Skill stays out.
	use aidash_domain::registry::bindings::{EXPOSURE_TOOLS, SKILL_ASSET_READ, SKILL_TOOLS};
	let skill_support = member.conducted
		&& (SKILL_TOOLS.contains(&name.as_str())
			|| EXPOSURE_TOOLS.contains(&name.as_str())
			|| name == SKILL_ASSET_READ)
		&& repository.binding_snapshot().is_some_and(|snapshot| {
			snapshot
				.agent_plugins
				.iter()
				.any(|plugin| !plugin.skills.is_empty())
				|| snapshot.bindings.iter().any(|binding| {
					binding.excluded_reason.is_none()
						&& (binding.definition.kind == "skill"
							|| aidash_domain::registry::bindings::sources::validate_definition(
								&binding.definition,
							)
							.is_ok_and(|source| {
								source.is_some_and(|source| source.requires_skill_support())
							}))
				})
		});
	Ok(((journal && !member.conducted)
		|| skill_support
		|| member.coordination().contains(&name.as_str())
		|| member.allowance.tools.contains(&name))
		&& secret.is_none_or(|secret| member.allowance.secrets.contains(&secret)))
}

pub async fn authorize(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	run: &RunMetadata,
	configuration: &AgentConfig,
	call: &ToolCall,
	contract: &ToolContract,
) -> Result<()> {
	named(
		refresh(outside, repository).await,
		call,
		RefusalCheck::RemoteAuthority,
		None,
	)?;
	// Reach never needs no list; the answer is the one a blocked or unknown tool gets.
	if repository.is_remote() && contract.reach == ToolReach::Never {
		return Err(Error::Invalid(UNAVAILABLE_TOOL.into()));
	}
	if contract
		.authorization
		.flag
		.is_some_and(|flag| !flag.permitted(configuration))
	{
		return Err(refused(call, RefusalCheck::AgentFlag, None));
	}
	// A Run started by a Remote Grant hands on only a Task its grant created at
	// the Home (#654): the Home's record of the grant's outputs says which, and
	// it is asked before this Node's lease is taken.
	let delegated = delegated_output(outside, repository, run, call, contract).await?;
	let mut scope = repository.lease(outside).await?;
	let result = authorize_in(
		scope.as_mut(),
		repository,
		run,
		configuration,
		call,
		contract,
		delegated,
	)
	.await;
	scope.finish(result).await
}

async fn authorize_in(
	scope: &mut (dyn AgentToolScope + '_),
	repository: &dyn AgentToolRepository,
	run: &RunMetadata,
	configuration: &AgentConfig,
	call: &ToolCall,
	contract: &ToolContract,
	delegated: Option<Uuid>,
) -> Result<()> {
	if repository.is_remote()
		&& scope.context()["named_topology_participant"] == true
		&& outside_topology(repository, contract)
	{
		return Err(refused(call, RefusalCheck::Policy, None));
	}
	let allowance = scope.subnode_allowance().await?;
	if let Some(allowance) = &allowance
		&& !allowed_in_subnode(repository, contract, allowance)?
	{
		return Err(refused(call, RefusalCheck::Policy, None));
	}
	// The refresh above read the Home's current Request; the receiver's lists are its own rows.
	// A Subnode member is local, but answers to the lists of the Run that created its Subnode,
	// which the repository finds; it has none when that Run is not a remote one.
	let member = !repository.is_remote() && allowance.is_some();
	let lists = if repository.is_remote() || member {
		scope.remote_tool_lists().await?
	} else {
		None
	};
	let mut current;
	let mut operation = None;
	let authorization = match &contract.identity {
		ToolIdentity::Descriptor(reference) => {
			let entry = named(
				scope
					.catalog(&reference.local(), "tool.invoke", &call.name)
					.await,
				call,
				RefusalCheck::Catalog,
				Some("tool.invoke"),
			)?;
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(entry.config)?;
			current = descriptor
				.declared_contract(reference.clone())?
				.for_call(&call.arguments);
			if current.is_web_request() && current.behavior.tool_call_approval {
				named(
					scope.require_effect_approval(&reference.local()).await,
					call,
					RefusalCheck::Catalog,
					Some("tool.invoke"),
				)?;
			}
			// Registry narrowing (or a Run pinned before the provider declared
			// it) may only lower Concurrency; every other attribute must match.
			current.behavior.concurrency = current
				.behavior
				.concurrency
				.narrowed(Some(contract.behavior.concurrency));
			if current != *contract {
				return Err(Error::Conflict("admitted provider contract changed".into()));
			}
			// A remote Run's `task_delegate` and `agent_discover` go through its Home
			// (#654, #1013) and are listed like any Home tool (ADR 0139).
			federation_gate(
				call,
				lists.as_ref(),
				contract,
				&descriptor.operation,
				member,
			)?;
			operation = Some(descriptor.operation);
			&current.authorization
		}
		ToolIdentity::Registry(reference) => {
			// The model picks tools from the Run's own tool list, so a Registry tool the
			// configuration lacks means the agent's configuration changed: an authority change,
			// unlike a `skill` argument, which the model types.
			if !configuration.tools.contains(reference) {
				return Err(refused(call, RefusalCheck::RegistryTool, None));
			}
			let entry = named(
				scope.catalog(reference, "tool.invoke", &call.name).await,
				call,
				RefusalCheck::Catalog,
				Some("tool.invoke"),
			)?;
			let config: ToolConfig = serde_json::from_value(entry.config)?;
			federation_gate(
				call,
				lists.as_ref(),
				contract,
				registry_operation(&config),
				member,
			)?;
			current = ToolContract::registry(reference.clone(), &config);
			&current.authorization
		}
		ToolIdentity::Builtin(grant) => {
			federation_gate(call, lists.as_ref(), contract, "", member)?;
			let resource = scope.resource("tool", grant, json!({}));
			named(
				scope.require(&resource, "tool.invoke").await,
				call,
				RefusalCheck::Policy,
				Some("tool.invoke"),
			)?;
			operation = grant.strip_prefix("builtin:").map(str::to_owned);
			&contract.authorization
		}
		// The Agent version's Catalog Approval covers the servers of its plugin copies (ADR 0072),
		// so a plugin tool has no Registry entry. It needs the copy to be referenced and the Run
		// to have pinned exactly this server and tool.
		ToolIdentity::AgentPlugin(identity) => {
			let pinned = configuration
				.agent_plugins
				.iter()
				.any(|plugin| plugin.name == identity.plugin && plugin.digest == identity.digest)
				.then(|| {
					repository
						.plugin_tools()?
						.servers
						.iter()
						.filter(|server| {
							server.plugin == identity.plugin
								&& server.digest == identity.digest
								&& server.server == identity.server
						})
						.flat_map(|server| &server.tools)
						.find(|tool| tool.name == identity.tool)
				})
				.flatten()
				.ok_or_else(|| refused(call, RefusalCheck::PluginTool, None))?;
			// A stdio server's tools need no Tool call approval (ADR 0073).
			let stdio = configuration
				.agent_plugins
				.iter()
				.find(|plugin| plugin.name == identity.plugin && plugin.digest == identity.digest)
				.and_then(|plugin| plugin.servers.get(&identity.server))
				.is_some_and(|server| {
					matches!(server, aidash_domain::agent_plugin::McpServer::Stdio(_))
				});
			// The `mcp_stdio` approval and the shell's dispatch gates are checked by the
			// session host at every call, outside this Run-lease Catalog scope, whose
			// approvals hold only the Run's Binding closure.
			current = if stdio {
				ToolContract::agent_plugin_stdio(identity.clone())
			} else {
				ToolContract::agent_plugin(identity.clone(), pinned.read_only)
			};
			if current != *contract {
				return Err(Error::Conflict(
					"admitted plugin tool contract changed".into(),
				));
			}
			&current.authorization
		}
	};
	let configured_skill = authorization
		.requirements
		.contains(&AuthorizationRequirement::ConfiguredSkill);
	// Skill asset reads name a Discoverable capability alias; authority follows
	// the identity kind behind it.
	let asset_read = configured_skill && operation.as_deref() == Some(SKILL_ASSET_READ);
	let legacy_skill = configured_skill && !asset_read && call.arguments.get("skill_id").is_none();
	if !legacy_skill
		&& !asset_read
		&& authorization
			.core
			.is_some_and(|permission| !permission.permitted(&configuration.core_capabilities))
	{
		return Err(refused(call, RefusalCheck::CoreCapability, None));
	}
	for requirement in &authorization.requirements {
		match requirement {
			AuthorizationRequirement::AgentExecution { node_id, agent } => {
				// The Node comes from the agent's configuration, not from the model.
				if !aidash_domain::tool::contract::AgentFlag::Delegation.permitted(configuration)
					|| !aidash_domain::nodes::names_home(node_id, &run.home_node)
				{
					return Err(refused(call, RefusalCheck::AgentExecution, None));
				}
				named(
					scope.catalog(agent, "agent.execute", &call.name).await,
					call,
					RefusalCheck::Catalog,
					Some("agent.execute"),
				)?;
				let resource = scope.resource("thread", &run.thread_id.to_string(), json!({}));
				named(
					scope.require(&resource, "task.create").await,
					call,
					RefusalCheck::Policy,
					Some("task.create"),
				)?;
			}
			AuthorizationRequirement::ConfiguredSkill => {
				if asset_read {
					match asset_skill(repository, call)? {
						Some(reference) => {
							let reference = reference.local();
							if !configuration.skills.contains(&reference) {
								return Err(unconfigured_skill(&reference));
							}
							let entry = named(
								scope.catalog(&reference, "skill.use", &call.name).await,
								call,
								RefusalCheck::Catalog,
								Some("skill.use"),
							)?;
							if entry.kind != "skill" {
								return Err(not_a_skill(&reference));
							}
						}
						None => {
							// Direct Skills require the core Skills capability. Without
							// direct Skill sources the alias names no asset, and the
							// tool returns its recoverable capability_unknown.
							let direct = !configuration.skill_attachments.is_empty()
								|| !configuration.skill_roots.is_empty();
							if direct
								&& !CorePermission::Skills
									.permitted(&configuration.core_capabilities)
							{
								return Err(refused(call, RefusalCheck::CoreCapability, None));
							}
						}
					}
					continue;
				}
				if !legacy_skill {
					continue;
				}
				let reference: EntityRef = serde_json::from_value(call.arguments["skill"].clone())
					.map_err(|e| Error::Invalid(e.to_string()))?;
				if !configuration.skills.contains(&reference) {
					return Err(unconfigured_skill(&reference));
				}
				let entry = named(
					scope.catalog(&reference, "skill.use", &call.name).await,
					call,
					RefusalCheck::Catalog,
					Some("skill.use"),
				)?;
				if entry.kind != "skill" {
					return Err(not_a_skill(&reference));
				}
			}
			AuthorizationRequirement::ExternalAgentDirection => {
				crate::external_agent::authorize_direction(scope, &call.arguments).await?;
			}
			AuthorizationRequirement::LocalDelegation => {
				call.arguments["task_id"]
					.as_str()
					.and_then(|s| s.parse::<Uuid>().ok())
					.ok_or_else(|| Error::ToolRefused(CallRefusal::TaskIdInvalid.refused()))?;
				// A Goal-only update still requires task.delegate on the child,
				// but has no destination Agent or Node to authorize.
				if call.arguments["goal"].is_string()
					&& call.arguments.get("node_id").is_none()
					&& call.arguments.get("agent").is_none()
				{
					continue;
				}
				let node = call.arguments["node_id"]
					.as_str()
					.ok_or_else(|| Error::ToolRefused(CallRefusal::NodeIdMissing.refused()))?;
				let reference: EntityRef = serde_json::from_value(call.arguments["agent"].clone())
					.map_err(|e| {
						Error::ToolRefused(
							CallRefusal::ArgumentsNotDecoded {
								words: e.to_string(),
							}
							.refused(),
						)
					})?;
				if repository.is_remote() {
					// A Run started by a Remote Grant hands work on through its Home, which
					// owns the Task and prepares the next grant itself (#654, ADR 0109): the
					// Home checks the agent and the target Node by its own policy, and the
					// target decides by its own consent. This Node consented through the
					// tool's policy check, the Agent's delegation flag and `task.delegate`
					// on the Home's Task below.
					aidash_domain::nodes::NodeAddress::parse(node)?;
					continue;
				}
				if aidash_domain::nodes::names_home(node, &run.home_node) {
					named(
						scope.catalog(&reference, "agent.execute", &call.name).await,
						call,
						RefusalCheck::Catalog,
						Some("agent.execute"),
					)?;
				} else {
					aidash_domain::nodes::NodeAddress::parse(node)?;
					let resource = scope.resource("node", node, json!({"remote_node":node}));
					let denied = scope
						.explicitly_denied(&resource, "federation.execute")
						.await?;
					let decision = scope.require(&resource, "federation.execute").await;
					if denied && matches!(decision, Err(Error::ForbiddenBecause(_))) {
						return Err(Error::ToolRefused(CallRefusal::TargetNodeDenied.refused()));
					}
					named(
						decision,
						call,
						RefusalCheck::Policy,
						Some("federation.execute"),
					)?;
				}
			}
			AuthorizationRequirement::Resource {
				action,
				kind,
				target,
			} => {
				let mut named_task = false;
				let id = match target {
					ResourceTarget::Thread => run.thread_id.to_string(),
					ResourceTarget::Task => run.task_id.to_string(),
					ResourceTarget::Agent => run.agent_id.clone(),
					ResourceTarget::Run => run.id.to_string(),
					ResourceTarget::ArgumentUuid(field) => {
						named_task = *kind == "task";
						call.arguments[field]
							.as_str()
							.and_then(|s| s.parse::<Uuid>().ok())
							.ok_or_else(|| {
								Error::ToolRefused(CallRefusal::TaskIdInvalid.refused())
							})?
							.to_string()
					}
					ResourceTarget::Argument(field) => call.arguments[field]
						.as_str()
						.ok_or_else(|| {
							Error::ToolRefused(CallRefusal::GenerationPolicyMissing.refused())
						})?
						.to_owned(),
				};
				let resource = protected_resource(
					scope,
					repository.is_remote(),
					run,
					kind,
					&id,
					named_task,
					delegated,
				)
				.await;
				let resource = named(
					resource,
					call,
					if repository.is_remote() {
						RefusalCheck::RemoteAuthority
					} else {
						RefusalCheck::Policy
					},
					Some(action),
				)?;
				named(
					scope.require(&resource, action).await,
					call,
					RefusalCheck::Policy,
					Some(action),
				)?;
			}
		}
	}
	// A Read-only operation needs no approval, but the explicit deny of
	// `tool.call_unapproved` still refuses it. The capability approval path
	// checks this on the Run's home Node; doing it with the contract authority
	// also covers a Run executing for another Node.
	// A stdio plugin tool needs no approval either (ADR 0073), so the same deny refuses it.
	let unapproved_plugin_call = matches!(contract.identity, ToolIdentity::AgentPlugin(_))
		&& !contract.behavior.tool_call_approval;
	if (contract.behavior.read_only_operation || unapproved_plugin_call)
		&& let Some((id, version)) = approval_reference(contract)
	{
		let resource = scope.resource(
			"tool",
			&id,
			json!({
				"version": version,
				"operation": INVOKE,
				"run_id": run.id,
				"action": CALL_UNAPPROVED,
			}),
		);
		let denied = named(
			scope.explicitly_denied(&resource, CALL_UNAPPROVED).await,
			call,
			RefusalCheck::CallUnapprovedDeny,
			Some(CALL_UNAPPROVED),
		)?;
		if denied {
			return Err(refused(
				call,
				RefusalCheck::CallUnapprovedDeny,
				Some(CALL_UNAPPROVED),
			));
		}
	}
	Ok(())
}

/// A Skill the agent is not configured with is the model's mistake, not a change of authority.
fn unconfigured_skill(reference: &EntityRef) -> Error {
	Error::Invalid(format!(
		"skill {} is not configured for this agent; use a skill listed for this agent",
		reference_label(reference),
	))
}

fn not_a_skill(reference: &EntityRef) -> Error {
	Error::Invalid(format!(
		"{} is not a skill; use a skill listed for this agent",
		reference_label(reference),
	))
}

fn reference_label(reference: &EntityRef) -> String {
	format!("{}@{}", reference.id, reference.version)
}

/// The Registry Skill a `skill_asset_read` alias names in the Run's snapshot;
/// `None` means any other alias: a direct Skill or nothing.
fn asset_skill(
	repository: &dyn AgentToolRepository,
	call: &ToolCall,
) -> Result<Option<QualifiedRef>> {
	let alias = call.arguments["alias"]
		.as_str()
		.ok_or_else(|| Error::Invalid("alias must be a string".into()))?;
	let snapshot = repository
		.binding_snapshot()
		.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
	Ok(exposure::catalog(snapshot, &BTreeMap::new(), &[], None)?
		.into_iter()
		.find(|capability| capability.alias == alias)
		.and_then(|capability| match capability.identity {
			CapabilityIdentity::Registry(reference) => Some(reference),
			CapabilityIdentity::DirectSkill { .. } | CapabilityIdentity::AgentPluginTool { .. } => {
				None
			}
		}))
}

/// Filter the assembled tools against the current Subnode allowance, if any.
pub async fn filter_subnode<T: Send>(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract,
) -> Result<Option<crate::ports::authorization::tools::SubnodeCoordination>> {
	let allowance = current_allowance(outside, repository).await?;
	let Some(allowance) = allowance else {
		return Ok(None);
	};
	retain_allowed(repository, tools, &contract, &allowance)?;
	Ok(Some(allowance.subnode_coordination()))
}

/// The Subnode allowance the executing Task works under now.
async fn current_allowance(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
) -> Result<Option<MemberAuthority>> {
	let mut scope = repository.lease(outside).await?;
	let mut allowance = None;
	let result = scope
		.subnode_allowance()
		.await
		.map(|current| allowance = current);
	scope.finish(result).await?;
	Ok(allowance)
}

/// Remove what the Subnode allowance does not name.
fn retain_allowed<T>(
	repository: &dyn AgentToolRepository,
	tools: &mut BTreeMap<String, T>,
	contract: &impl Fn(&T) -> ToolContract,
	allowance: &MemberAuthority,
) -> Result<()> {
	for name in tools.keys().cloned().collect::<Vec<_>>() {
		if !allowed_in_subnode(repository, &contract(&tools[&name]), allowance)? {
			tools.remove(&name);
		}
	}
	Ok(())
}

/// The operation `list_key` needs for a tool, read from the Run's pinned Binding snapshot the
/// way `authorize` reads it from the Catalog entry; `None` when the snapshot does not name it.
fn pinned_operation(
	repository: &dyn AgentToolRepository,
	contract: &ToolContract,
) -> Option<String> {
	let snapshot = repository.binding_snapshot();
	match &contract.identity {
		ToolIdentity::Builtin(_) => Some(String::new()),
		ToolIdentity::Registry(reference) => {
			let binding = snapshot?.bindings.iter().find(|binding| {
				binding.identity.local() == *reference
					&& binding.definition.kind == "tool"
					&& binding.excluded_reason.is_none()
			})?;
			let config: ToolConfig =
				serde_json::from_value(binding.definition.config.clone()).ok()?;
			Some(registry_operation(&config).to_owned())
		}
		ToolIdentity::Descriptor(reference) => {
			let binding = snapshot?.bindings.iter().find(|binding| {
				binding.identity == *reference && binding.excluded_reason.is_none()
			})?;
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(binding.definition.config.clone()).ok()?;
			Some(descriptor.operation)
		}
		ToolIdentity::AgentPlugin(_) => None,
	}
}

fn outside_topology(repository: &dyn AgentToolRepository, contract: &ToolContract) -> bool {
	pinned_operation(repository, contract).is_some_and(|operation| {
		aidash_domain::topology::team::prohibited_tool(&list_key(contract, &operation))
	})
}

/// Take from a remote Run's tool map what it may never call: tools of Reach never, and tools the
/// receiving Node blocks for the Home. Every other candidate stays, even one a side has yet to
/// list, since calling it asks that side. A Block names only listable tools: a tool of Reach Run
/// stays whatever the Block says, as `RemoteToolLists::decide` lets it run (ADR 0139).
pub async fn filter_remote<T: Send>(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract,
) -> Result<()> {
	if !repository.is_remote() {
		return Ok(());
	}
	let mut scope = repository.lease(outside).await?;
	let named_participant = scope.context()["named_topology_participant"] == true;
	let mut block = None;
	let result = scope
		.remote_tool_block()
		.await
		.map(|current| block = current);
	scope.finish(result).await?;
	for name in tools.keys().cloned().collect::<Vec<_>>() {
		let declaration = contract(&tools[&name]);
		let blocked = declaration.reach.listable()
			&& block.as_ref().is_some_and(|block| {
				pinned_operation(repository, &declaration)
					.is_some_and(|operation| block.matches(&list_key(&declaration, &operation)))
			});
		if declaration.reach == ToolReach::Never
			|| blocked
			|| (named_participant && outside_topology(repository, &declaration))
		{
			tools.remove(&name);
		}
	}
	Ok(())
}

/// Apply removals immediately so a later adapter failure retains earlier filtering.
pub async fn filter<T: Send>(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	agent: &AgentConfig,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract + Send + Sync,
) -> Result<()> {
	let mut scope = repository.lease(outside).await?;
	let result = filter_in(scope.as_mut(), repository, agent, tools, contract).await;
	scope.finish(result).await
}

async fn filter_in<T: Send>(
	scope: &mut (dyn AgentToolScope + '_),
	repository: &dyn AgentToolRepository,
	agent: &AgentConfig,
	tools: &mut BTreeMap<String, T>,
	contract: impl Fn(&T) -> ToolContract + Send + Sync,
) -> Result<()> {
	if let Some(allowance) = scope.subnode_allowance().await? {
		retain_allowed(repository, tools, &contract, &allowance)?;
	}
	for name in tools.keys().cloned().collect::<Vec<_>>() {
		let declaration = contract(&tools[&name]);
		if !declaration
			.authorization
			.core
			.is_some_and(|permission| permission.permitted(&agent.core_capabilities))
		{
			continue;
		}
		let ToolIdentity::Builtin(grant) = declaration.identity else {
			continue;
		};
		let resource = scope.resource("tool", &grant, json!({}));
		match scope.require(&resource, "tool.invoke").await {
			Ok(()) => {}
			Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
				tools.remove(&name);
			}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

/// The Task a Remote Grant Run's `task_delegate` names, when it is not the
/// Run's own: only a Task the Home records as this grant's output may be
/// handed on (#654); any other is the model's mistake, answered like a Task
/// that does not exist. `None` for every other call.
async fn delegated_output(
	outside: &mut crate::OutsideTx,
	repository: &dyn AgentToolRepository,
	run: &RunMetadata,
	call: &ToolCall,
	contract: &ToolContract,
) -> Result<Option<Uuid>> {
	if !repository.is_remote()
		|| !contract
			.authorization
			.requirements
			.contains(&AuthorizationRequirement::LocalDelegation)
	{
		return Ok(None);
	}
	let Some(named) = call.arguments["task_id"].as_str() else {
		return Ok(None);
	};
	let task: Uuid = named.parse().map_err(|_| task_not_found())?;
	if task == run.task_id {
		return Ok(None);
	}
	if !repository.grant_output(outside, task).await? {
		return Err(task_not_found());
	}
	Ok(Some(task))
}

async fn protected_resource(
	scope: &mut (dyn AgentToolScope + '_),
	remote: bool,
	run: &RunMetadata,
	kind: &str,
	id: &str,
	named_task: bool,
	delegated: Option<Uuid>,
) -> Result<aidash_domain::policy::Resource> {
	Ok(if remote {
		if named_task && kind == "task" && id != run.task_id.to_string() {
			// Only `task_delegate` names another Task, and only one the Home
			// recorded as this grant's output (#654). It is judged as that Task,
			// never with the admitted Task's attributes.
			let Some(task) = delegated.filter(|task| task.to_string() == id) else {
				return Err(task_not_found());
			};
			return Ok(scope.resource(
				kind,
				&format!("{}/tasks/{task}", run.home_node),
				json!({
					"source_thread_id": run.thread_id,
					"source_task_id": task,
					"source_parent_task_id": run.task_id,
				}),
			));
		}
		scope.resource(
			kind,
			&remote_identifier(run, kind, id)?,
			scope.context().clone(),
		)
	} else {
		match kind {
			"task" => {
				let task = scope
					.task_read(
						id.parse()
							.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::NotVisible))?,
						named_task.then_some(run),
					)
					.await;
				// The model named this task. One it cannot read looks like one that
				// does not exist, the same answer for both.
				let task = if named_task {
					task.map_err(|error| match error {
						Error::ForbiddenBecause(_) | Error::NotFound(_) => task_not_found(),
						// Named Task refusals are recoverable errors at the tool gate.
						Error::Refused(message) => Error::Invalid(message),
						error => error,
					})?
				} else {
					task?
				};
				scope.task_resource(&task).await?
			}
			"memory" => scope.memory_resource(run).await?,
			_ => scope.resource(kind, id, json!({})),
		}
	})
}

/// Apply the same resource authority to worker effects and explicit control-plane actions.
pub async fn action(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	run: &RunMetadata,
	action: &str,
	kind: &str,
	id: &str,
) -> Result<()> {
	refresh(outside, repository).await?;
	let mut scope = repository.lease(outside).await?;
	let result = async {
		let resource = protected_resource(
			scope.as_mut(),
			repository.is_remote(),
			run,
			kind,
			id,
			false,
			None,
		)
		.await?;
		scope.require(&resource, action).await
	}
	.await;
	scope.finish(result).await
}

/// A worker may disclose only a saved request for its own Run and Thread.
pub async fn human_read(
	outside: &mut OutsideTx,
	repository: &dyn AgentToolRepository,
	run: &RunMetadata,
	id: Uuid,
) -> Result<()> {
	if repository.is_remote() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::LocalRunOnly));
	}
	let mut scope = repository.lease(outside).await?;
	let result = async {
		let request = scope
			.human_request(run, id)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		let resource = scope.human_resource(&request).await?;
		scope.require(&resource, "human.read").await
	}
	.await;
	scope.finish(result).await
}

#[cfg(test)]
mod tests;
