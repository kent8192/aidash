//! Provider implementations dispatch only exact admitted Binding operations.
use crate::{
	federation::{Federation, Home},
	store::Store,
	tool::{PluginTool, Tool, ToolContext},
};
use aidash_application::{
	Error, Result,
	ports::{
		bindings::{ProviderCatalog, ProviderSet},
		execution::{CallRecord, ExecutionTool},
	},
	registry::bindings::execution::{bound_specification, validate_bound_input},
};
use aidash_domain::{
	Run,
	provider::ToolSpec,
	registry::bindings::{QualifiedRef, ResolvedBinding},
	tool::{
		ToolContract,
		concurrency::{ConcurrentCall, ReadCeilings, batchable, core_call},
		providers::ToolDescriptor,
	},
};
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone)]
pub(crate) struct Providers {
	pub federation: Federation,
	pub home: Home,
	/// The Run's Tenant scope, which every bound tool works in.
	pub scope: aidash_application::tenancy::TenancyScope,
}
impl ProviderCatalog for Providers {
	fn decision_implementation(
		&self,
		config: &aidash_domain::decision::DeciderConfig,
	) -> Result<String> {
		crate::bootstrap::registry_validation_for(&self.federation.store)
			.decision_implementation(config)
	}
	fn contract(
		&self,
		descriptor: &ToolDescriptor,
		identity: &QualifiedRef,
	) -> Result<ToolContract> {
		crate::bootstrap::registry_validation().contract(descriptor, identity)
	}
	fn implementation(&self, descriptor: &ToolDescriptor) -> Result<String> {
		crate::bootstrap::registry_validation().implementation(descriptor)
	}
}
#[async_trait]
impl ProviderSet for Providers {
	async fn bind(&self, run: &Run, binding: &ResolvedBinding) -> Result<Arc<dyn ExecutionTool>> {
		let descriptor: ToolDescriptor = serde_json::from_value(binding.definition.config.clone())?;
		self.implementation(&descriptor)?;
		let contract = self.contract(&descriptor, &binding.identity)?;
		let connection_scopes = match &descriptor.transport {
			Some(aidash_domain::tool::ToolConfig::Mcp { scopes, .. }) => {
				scopes.clone().unwrap_or_default()
			}
			_ => Vec::new(),
		};
		let operation = descriptor
			.transport
			.is_none()
			.then(|| descriptor.operation.clone());
		Ok(Arc::new(ProviderTool {
			tool: self.tool(binding, descriptor, &implementations())?,
			description_note: None,
			pinned: None,
			tool_shape: None,
			contract,
			operation,
			connection_scopes,
			read_bytes: super::files::run_read_bytes(Some(run)),
			store: self.federation.store.clone(),
			home: self.home.clone(),
			scope: self.scope.clone(),
		}))
	}
}
fn implementations() -> BTreeMap<String, Arc<dyn Tool>> {
	let mut implementations = crate::tool::builtins();
	implementations.extend(crate::capabilities::tools::implementations());
	implementations
}
impl Providers {
	/// Delivery tools injected for a remote Execution Node whose authenticated
	/// admission carries Work Queue `delivery_refs` (shared between live tool
	/// binding and deferred exposure catalog construction, ADR 0272).
	pub(crate) async fn remote_delivery_tools(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<&'static [&'static str]> {
		if run.is_local(self.federation.store.deployment.as_str()) {
			return Ok(&[]);
		}
		use aidash_application::ports::authorization::peer::PeerAdmissionRecords;
		let Some(record) = crate::bootstrap::peer_admission_records(&self.federation.store)
			.record(outside, run.id)
			.await?
		else {
			return Ok(&[]);
		};
		let desc: aidash_domain::federation::execution::Description =
			serde_json::from_value(record.description.clone())?;
		if record.matches_run(&run.metadata(), &desc)
			&& desc
				.node_handoff
				.is_some_and(|route| !route.delivery_refs.is_empty())
		{
			Ok(&["queue_delivery_read", "queue_delivery_decide"])
		} else {
			Ok(&[])
		}
	}

	/// Coordination tools are intrinsic to a Subnode, independent of a member's Bindings.
	pub(crate) fn coordination_tool(
		&self,
		run: &Run,
		name: &str,
		tool_shape: Option<aidash_domain::topology::team::TeamToolShape>,
	) -> Result<Arc<dyn ExecutionTool>> {
		let pinned = run.context.binding_snapshot.as_ref().and_then(|snapshot| {
			snapshot.bindings.iter().find(|binding| {
				binding.excluded_reason.is_none()
					&& binding.alias.as_deref() == Some(name)
					&& binding.definition.config["operation"] == name
					&& binding.definition.config["provider"]
						.as_str()
						.is_some_and(|provider| provider.starts_with("core."))
			})
		});
		self.intrinsic(
			name,
			None,
			pinned.cloned(),
			tool_shape,
			super::files::run_read_bytes(Some(run)),
		)
	}

	pub(crate) fn intrinsic_tool(
		&self,
		name: &str,
		description_note: Option<String>,
	) -> Result<Arc<dyn ExecutionTool>> {
		// Without a Run there is no window: reads get the floor.
		self.intrinsic(
			name,
			description_note,
			None,
			None,
			super::files::run_read_bytes(None),
		)
	}

	fn intrinsic(
		&self,
		name: &str,
		description_note: Option<String>,
		pinned: Option<ResolvedBinding>,
		tool_shape: Option<aidash_domain::topology::team::TeamToolShape>,
		read_bytes: usize,
	) -> Result<Arc<dyn ExecutionTool>> {
		let tool = implementations()
			.remove(name)
			.ok_or_else(|| Error::Invalid(format!("missing coordination tool: {name}")))?;
		let mut contract = tool.contract();
		contract.authorization.flag = None;
		contract.authorization.core = None;
		Ok(Arc::new(ProviderTool {
			tool,
			description_note,
			pinned,
			tool_shape,
			contract,
			operation: Some(name.into()),
			connection_scopes: Vec::new(),
			read_bytes,
			store: self.federation.store.clone(),
			home: self.home.clone(),
			scope: self.scope.clone(),
		}))
	}
	fn tool(
		&self,
		binding: &ResolvedBinding,
		descriptor: ToolDescriptor,
		implementations: &BTreeMap<String, Arc<dyn Tool>>,
	) -> Result<Arc<dyn Tool>> {
		if descriptor.provider == aidash_domain::tool::preinstalled::WEB_REQUEST_PROVIDER {
			return Ok(Arc::new(
				crate::apps::execution::services::web_request::WebRequest {
					specification: ToolSpec {
						name: descriptor.default_alias,
						description: binding
							.definition
							.description
							.get("en")
							.cloned()
							.unwrap_or_default(),
						parameters: binding.definition.schema.clone(),
					},
				},
			));
		}
		if let Some(research) =
			crate::apps::execution::services::research::ResearchTool::bind(&descriptor)
		{
			return Ok(Arc::new(research));
		}
		Ok(if let Some(transport) = descriptor.transport {
			Arc::new(PluginTool {
				entry: binding.definition.clone(),
				alias: binding
					.alias
					.clone()
					.ok_or_else(|| Error::Invalid("missing tool alias".into()))?,
				config: transport,
				transport: crate::bootstrap::tool_transport(&self.federation.store)
					.with_preinstalled(
						aidash_application::registry::system::is_external_preinstalled(
							&binding.definition,
						),
					),
			})
		} else {
			implementations
				.get(&descriptor.operation)
				.cloned()
				.ok_or_else(|| {
					Error::Invalid(format!("PROVIDER_UNAVAILABLE: {}", descriptor.provider))
				})?
		})
	}
	/// Tool specifications of a Run's aliased Bindings exactly as `bind` and
	/// `BoundTool` advertise them, without binding authority checks.
	pub(crate) fn specifications(&self, run: &Run) -> Result<BTreeMap<String, ToolSpec>> {
		let snapshot = run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
		let implementations = implementations();
		aidash_application::registry::bindings::execution::bound_specifications(
			snapshot,
			|binding, descriptor| {
				self.implementation(&descriptor)?;
				Ok(self
					.tool(binding, descriptor, &implementations)?
					.specification())
			},
		)
	}
}
struct ProviderTool {
	tool: Arc<dyn Tool>,
	description_note: Option<String>,
	/// The declaration of a coordination alias that the Agent also bound.
	pinned: Option<ResolvedBinding>,
	/// Static Topology role shape for narrowing model-facing coordination
	/// tool specifications without altering Registry declarations (ADR 0272).
	tool_shape: Option<aidash_domain::topology::team::TeamToolShape>,
	contract: ToolContract,
	/// The core provider operation; integrations carry a transport instead.
	operation: Option<String>,
	connection_scopes: Vec<String>,
	/// What one file call of the Run returns (#1168 decision 9), so batching
	/// plans with the same size the call will have.
	read_bytes: usize,
	store: Store,
	home: Home,
	scope: aidash_application::tenancy::TenancyScope,
}
#[async_trait]
impl ExecutionTool for ProviderTool {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		self.tool.agent_result(receipt, replay_safe)
	}
	fn connection_scopes(&self) -> Vec<String> {
		self.connection_scopes.clone()
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn specification(&self) -> ToolSpec {
		let mut spec = self.tool.specification();
		if let Some(pinned) = &self.pinned {
			spec = bound_specification(pinned, spec);
		}
		spec = aidash_application::tools::narrow_team_specification(spec, self.tool_shape);
		if let Some(note) = &self.description_note {
			spec.description.push_str(note);
		}
		spec
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	fn validate_input(&self, input: &Value) -> Result<()> {
		if let Some(pinned) = &self.pinned {
			validate_bound_input(pinned, input)?;
		}
		Ok(())
	}
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> Result<Value> {
		self.validate_input(&input)?;
		self.tool
			.invoke(
				outside,
				&ToolContext {
					home: self.home.clone(),
					store: self.store.clone(),
					run: run.clone(),
					scope: self.scope.clone(),
				},
				input,
				key,
			)
			.await
			.map_err(Into::into)
	}
	async fn recorded(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> aidash_application::Result<CallRecord> {
		self.validate_input(&input)?;
		self.tool
			.recorded(
				outside,
				&ToolContext {
					home: self.home.clone(),
					store: self.store.clone(),
					run: run.clone(),
					scope: self.scope.clone(),
				},
				input,
				key,
			)
			.await
			.map_err(Into::into)
	}
	fn concurrent_call(&self, input: &Value) -> Option<ConcurrentCall> {
		if !batchable(&self.contract.behavior) {
			return None;
		}
		core_call(
			self.operation.as_deref()?,
			input,
			ReadCeilings {
				read_bytes: self.read_bytes,
				search_bytes: self.read_bytes,
			},
		)
	}
}
