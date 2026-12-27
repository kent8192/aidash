//! Reconstruct dispatch from durable Bindings while checking live Node authority.
use crate::{
	Error, Result,
	ports::{bindings::*, execution::*, tools::PluginSessions},
	tools::{agent_plugin::pinned_tools, validate_arguments},
};
use aidash_domain::registry::bindings::builtin_agents::optional_tool;
use aidash_domain::tool::KnowledgeRefusal;
use aidash_domain::{
	Run,
	provider::ToolSpec,
	registry::{bindings::*, rules::digest},
	tool::{
		ToolConfig, ToolContract,
		concurrency::{ConcurrentCall, batchable},
		providers::ToolDescriptor,
	},
};
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub struct PinnedResolver {
	pub providers: Arc<dyn ProviderSet>,
	pub authority: Arc<dyn BindingAuthority>,
	/// The Run's sessions with its Agent Plugins' remote servers. Without them, a Run offers no
	/// plugin tool.
	pub sessions: Option<Arc<dyn PluginSessions>>,
}
#[async_trait]
impl BindingResolver for PinnedResolver {
	async fn tools(&self, outside: &mut crate::OutsideTx, run: &Run) -> Result<Tools> {
		let snapshot = run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
		snapshot.validate()?;
		if snapshot.remote == run.is_local(&snapshot.agent.registry_deployment)
			|| snapshot.agent.id != run.agent_id
			|| snapshot.agent.version != run.agent_version
		{
			return Err(Error::Conflict(
				"Run Agent differs from its Binding snapshot".into(),
			));
		}
		let agent = snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
			.ok_or_else(|| Error::Invalid("snapshot lacks Agent".into()))?;
		let config: AgentBindings = AgentBindings::from_stored(agent.definition.config.clone())?;
		let snapshot_digest = digest(&serde_json::to_value(snapshot)?);
		self.authority.refresh(outside, run).await?;
		let mut tools = Tools::new();
		for binding in &snapshot.bindings {
			if binding.excluded_reason.is_some()
				|| config.excludes_memory_tool(&snapshot.agent, &binding.identity.id)
				|| is_retired_capability_unload(&binding.definition)
			{
				continue;
			}
			if aidash_domain::registry::bindings::sources::is_selection_decider(&binding.definition)
			{
				self.authority.check_metadata(outside, run, binding).await?;
				continue;
			}
			if optional_tool(&snapshot.agent, &binding.identity)
				|| super::super::system::switchable(&binding.definition)
			{
				// A disabled page reader or unapproved Runner tool stays out of
				// the model's tools. Check availability again at the next step.
				let (check, _) = crate::authorization::refusal_note::scoped(
					self.authority.check(outside, run, binding),
				)
				.await;
				match check {
					Err(Error::ForbiddenBecause(_)) => continue,
					result => result?,
				}
			} else {
				self.authority.check(outside, run, binding).await?;
			}
			let Some(alias) = &binding.alias else {
				continue;
			};
			let provider = super::recheck_provider(self.providers.as_ref(), binding)?;
			let inner: Arc<dyn ExecutionTool> = if binding.definition.config["tier"] == "provider" {
				Arc::new(ProviderOwnedTool {
					contract: provider.clone(),
					spec: provider_specification(binding),
				})
			} else {
				self.providers.bind(run, binding).await?
			};
			let pinned = binding
				.provider_contract_digest
				.as_deref()
				.unwrap_or_default();
			if inner.contract().pinned(pinned)?.as_ref() != Some(&provider) {
				return Err(Error::Conflict(
					"Provider dispatch differs from its admitted operation contract".into(),
				));
			}
			let mut contract = provider;
			contract.behavior.concurrency = contract
				.behavior
				.concurrency
				.narrowed(binding.narrow.concurrency);
			tools.insert(
				alias.clone(),
				Arc::new(BoundTool {
					spec: agent_specification(snapshot, binding, inner.specification()),
					inner,
					binding: binding.clone(),
					contract,
					run: run.id,
					snapshot_digest: snapshot_digest.clone(),
					providers: self.providers.clone(),
					authority: self.authority.clone(),
				}) as Arc<dyn ExecutionTool>,
			);
		}
		if let Some(sessions) = &self.sessions {
			for (alias, tool) in pinned_tools(sessions, run, snapshot)? {
				if tools.insert(alias.clone(), tool).is_some() {
					return Err(Error::Conflict(format!(
						"plugin tool {alias} has the alias of another tool"
					)));
				}
			}
		}
		Ok(tools)
	}
}
struct BoundTool {
	spec: ToolSpec,
	inner: Arc<dyn ExecutionTool>,
	binding: ResolvedBinding,
	contract: ToolContract,
	run: uuid::Uuid,
	snapshot_digest: String,
	providers: Arc<dyn ProviderSet>,
	authority: Arc<dyn BindingAuthority>,
}
#[async_trait]
impl ExecutionTool for BoundTool {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		self.inner.agent_result(receipt, replay_safe)
	}
	fn connection_scopes(&self) -> Vec<String> {
		self.inner.connection_scopes()
	}

	fn specification(&self) -> ToolSpec {
		self.spec.clone()
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn external_target(&self) -> Option<String> {
		let config = &self.binding.definition.config;
		let transport = aidash_domain::tool::legacy_config(config)
			.ok()?
			.or_else(|| {
				serde_json::from_value::<ToolDescriptor>(config.clone())
					.ok()?
					.transport
			})?;
		match transport {
			ToolConfig::Http { endpoint, .. } | ToolConfig::Mcp { endpoint, .. } => Some(endpoint),
			ToolConfig::Native { .. } | ToolConfig::Agent { .. } | ToolConfig::Script { .. } => {
				None
			}
		}
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	fn validate_input(&self, input: &Value) -> Result<()> {
		validate_bound_input(&self.binding, input)
	}
	async fn invoke(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let admitted = self.admit(outside, run, input).await?;
		self.dispatch(outside, run, admitted, key).await
	}
	fn concurrent_call(&self, input: &Value) -> Option<ConcurrentCall> {
		if !batchable(&self.contract.behavior) {
			return None;
		}
		let mut narrowed = input.clone();
		self.binding.narrow.apply(&mut narrowed).ok()?;
		self.inner.concurrent_call(&narrowed)
	}
	async fn recorded(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> Result<CallRecord> {
		let admitted = self.admit(outside, run, input).await?;
		self.inner.recorded(outside, run, admitted, key).await
	}
	async fn admit(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		mut input: Value,
	) -> Result<Value> {
		if run.id != self.run
			|| run
				.context
				.binding_snapshot
				.as_ref()
				.is_none_or(|snapshot| {
					serde_json::to_value(snapshot)
						.map_or(true, |value| digest(&value) != self.snapshot_digest)
				}) {
			return Err(Error::Conflict(
				"tool dispatch belongs to a different admitted Run".into(),
			));
		}
		super::recheck_provider(self.providers.as_ref(), &self.binding)?;
		self.authority.refresh(outside, run).await?;
		self.authority.check(outside, run, &self.binding).await?;
		self.validate_input(&input)?;
		self.binding.narrow.apply(&mut input)?;
		Ok(input)
	}
	async fn dispatch(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		admitted: Value,
		key: &str,
	) -> Result<Value> {
		// A Tool Batch can be admitted before the administrator switches
		// a loaded tool off. Check again at the actual dispatch boundary.
		if super::super::system::switchable(&self.binding.definition) {
			self.authority.check(outside, run, &self.binding).await?;
		}
		self.inner.invoke(outside, run, admitted, key).await
	}
}

/// Validate calls to core providers against the exact declaration in the Run's Binding.
pub fn validate_bound_input(binding: &ResolvedBinding, input: &Value) -> Result<()> {
	if binding.definition.config["provider"]
		.as_str()
		.is_some_and(|provider| provider.starts_with("core."))
	{
		let identity = &binding.identity;
		validate_arguments(&binding.definition.schema, input).map_err(|error| {
			Error::Invalid(format!(
				"Arguments do not match {}@{}. {error}",
				identity.id, identity.version,
			))
		})?;
		// A malformed selector is a correctable call, not evidence that a Skill changed.
		// Leave well-formed digests to the provider's exact comparison with the pin.
		let config = &binding.definition.config;
		if config["provider"] == "core.skills@1" {
			let requested = match config["operation"].as_str() {
				Some("skill_load") => input.get("expected_digest"),
				Some("skill_read") if input.get("skill").is_none() => input.get("digest"),
				_ => None,
			};
			if let Some(value) = requested.filter(|value| !value.is_null())
				&& !value
					.as_str()
					.is_some_and(aidash_domain::registry::rules::valid_digest)
			{
				return Err(Error::ToolRefused(
					KnowledgeRefusal::SkillDigestInvalid.boxed(),
				));
			}
		}
	}
	Ok(())
}

/// The model-visible specification of an aliased tool Binding over its
/// provider's own specification. Dispatch advertises exactly this, and the
/// deferred exposure catalog measures it, so both always agree.
pub fn bound_specification(binding: &ResolvedBinding, mut inner: ToolSpec) -> ToolSpec {
	if binding.definition.config["tier"] == "provider" {
		return provider_specification(binding);
	}
	let operation = std::mem::take(&mut inner.name);
	inner.name = binding.alias.clone().unwrap_or_else(|| operation.clone());
	inner.parameters = binding.definition.schema.clone();
	// The Registry declaration stays as registered; the selector rule of a core tool only
	// joins what the model is shown (#1420, #1422).
	if binding.definition.config["transport"].is_null() {
		crate::tools::with_selector_rule(&operation, &mut inner.parameters);
	}
	// Admitted Runs pin the 1.0.0 description in the Binding digest.
	if binding.identity.id == "aidash.task_outcome" && binding.identity.version == "1.0.0" {
		inner.description = "Declare your own Task's outcome. Call with could_not and a reason only when a blocker outside your control, such as missing access, missing information or a failing tool, prevents the work; the amount of remaining work is not such a blocker. Ask a person if you need a decision or permission. Your last declaration takes effect when you give your final answer.".into();
	} else if operation == "queue_enqueue"
		&& binding.identity.id == "aidash.queue_enqueue"
		&& matches!(binding.identity.version.as_str(), "1.1.0" | "1.2.0")
		&& binding.definition.config["operation"] == operation
		&& inner.parameters["properties"]["final"].is_object()
	{
		// Earlier declarations without final cannot offer the handoff choice.
		inner.description = crate::tools::QUEUE_ENQUEUE_DESCRIPTION.into();
	} else if let Some(description) = binding.definition.description.get("en") {
		inner.description = description.clone();
	}
	if binding.definition.config["provider"] == aidash_domain::tool::preinstalled::MEMORY_PROVIDER {
		let detail = match operation.as_str() {
			"memory_list" => {
				" Returns data.entries (path, title, revision), cursor and truncated. Use node only with Node scope."
			}
			"memory_grep" => concat!(
				" Returns data.entries with first hit per document, 1-based LF lines and snippet. Continue with cursor.",
				" Limit 1-20. Filter by fact, preference, procedure or failure and RFC3339 validity overlap.",
				" Literal search uses NFKC and Unicode lowercase unless case_sensitive.",
				" POSIX ERE preserves width and uses Unicode simple folding unless case_sensitive, ASCII named classes,",
				" LF anchors, no backreferences or lookarounds. No synonyms in regex mode.",
				" A truncated scan is incomplete."
			),
			"memory_read" => concat!(
				" Returns untrusted data.text, inclusive 1-based LF lines and revision.",
				" Resume with next_line as from_line and char_offset (Unicode scalars, default 0)."
			),
			_ => "",
		};
		inner.description.push_str(detail);
	}
	inner
}

fn agent_specification(
	snapshot: &BindingSnapshot,
	binding: &ResolvedBinding,
	inner: ToolSpec,
) -> ToolSpec {
	let mut spec = bound_specification(binding, inner);
	// Keep provider declarations immutable. The Configurator describes its
	// workspace by what it can do, without prescribing a stack for the task.
	if let Some(description) =
		super::super::system::configurator::sandbox_operation(&snapshot.agent, &binding.identity)
			.and_then(super::super::system::configurator::sandbox_description)
	{
		spec.description = description.into();
	}
	// A Drive search accepts scope=drive. A read instead selects the file
	// directly. Describe this after any agent-specific wording is applied.
	if binding.identity.id == "aidash.file_read"
		&& binding.definition.config["transport"].is_null()
		&& spec.parameters.pointer("/properties/drive").is_some()
		&& spec.parameters.pointer("/properties/scope").is_some()
	{
		spec.description.push_str(
			" For a Drive read, set drive and use scope = null. Only file_search uses scope = drive.",
		);
	}
	aidash_domain::tool::contract::describe_scratch_paths(&binding.identity, &mut spec);
	spec
}

/// [`bound_specification`] of every non-excluded aliased tool Binding, by
/// alias. `inner` yields the provider's own specification of one Binding.
pub fn bound_specifications(
	snapshot: &BindingSnapshot,
	mut inner: impl FnMut(&ResolvedBinding, ToolDescriptor) -> Result<ToolSpec>,
) -> Result<BTreeMap<String, ToolSpec>> {
	let mut specifications = BTreeMap::new();
	for binding in &snapshot.bindings {
		if binding.excluded_reason.is_some()
			|| binding.definition.kind != "tool"
			|| is_retired_capability_unload(&binding.definition)
		{
			continue;
		}
		let Some(alias) = &binding.alias else {
			continue;
		};
		let descriptor = serde_json::from_value(binding.definition.config.clone())?;
		let specification = if binding.definition.config["tier"] == "provider" {
			provider_specification(binding)
		} else {
			agent_specification(snapshot, binding, inner(binding, descriptor)?)
		};
		specifications.insert(alias.clone(), specification);
	}
	Ok(specifications)
}

fn provider_specification(binding: &ResolvedBinding) -> ToolSpec {
	let kind = binding.definition.config["provider"]
		.as_str()
		.and_then(aidash_domain::tool::provider_tools::declaration)
		.map(|tool| tool.tool_type)
		.unwrap_or_default();
	ToolSpec {
		name: binding.alias.clone().unwrap_or_default(),
		description: format!(
			"OpenRouter executes {kind} inside inference, with fixed Binding configuration {}. Loading exposes the provider-owned tool; this alias is not a client function. Results are not Research evidence.",
			serde_json::json!(binding.narrow.provider_tool)
		),
		parameters: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
	}
}

struct ProviderOwnedTool {
	contract: ToolContract,
	spec: ToolSpec,
}
#[async_trait]
impl ExecutionTool for ProviderOwnedTool {
	// Never called: the model provider runs these inside inference.
	fn agent_result(
		&self,
		receipt: Value,
		_replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::Done { data: receipt }
	}
	fn replay_safe(&self) -> bool {
		false
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn specification(&self) -> ToolSpec {
		self.spec.clone()
	}
	async fn invoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		_: Value,
		_: &str,
	) -> Result<Value> {
		Err(Error::Invalid(
			"Provider tools execute only inside the model request".into(),
		))
	}
}
