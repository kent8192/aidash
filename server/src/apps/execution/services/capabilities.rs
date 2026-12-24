//! Tool adapters bind portable execution to native repositories and bootstrap.
use crate::{
	Result, domain::Run, federation::Home, provider::ToolSpec, registry::Entry, store::Store,
};
use aidash_application::ports::execution::CallRecord;
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
#[derive(Clone)]
pub struct ToolContext {
	pub home: Home,
	pub store: Store,
	pub run: Run,
	/// The Run's Tenant scope; every transaction the tool opens uses it.
	pub scope: aidash_application::tenancy::TenancyScope,
}
#[async_trait]
pub trait Tool: Send + Sync {
	fn specification(&self) -> ToolSpec;
	fn contract(&self) -> aidash_domain::tool::ToolContract;
	fn replay_safe(&self) -> bool;
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<Value>;
	/// See `ExecutionTool::recorded`.
	async fn recorded(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_context: &ToolContext,
		_input: Value,
		_key: &str,
	) -> Result<CallRecord> {
		Ok(CallRecord::Unknown)
	}
	/// See `ExecutionTool::agent_result`.
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult;
}
pub fn validate_config(value: &Value) -> Result<()> {
	crate::bootstrap::registry_validation()
		.validate_tool(value)
		.map_err(Into::into)
}

pub struct PluginTool {
	pub entry: Entry,
	pub alias: String,
	pub config: ToolConfig,
	pub transport: aidash_integrations::tools::HttpTools,
}
impl PluginTool {
	fn application(&self) -> aidash_application::tools::Plugin {
		aidash_application::tools::Plugin {
			entry: self.entry.clone(),
			alias: self.alias.clone(),
			config: self.config.clone(),
		}
	}
}
#[async_trait]
impl Tool for PluginTool {
	fn agent_result(
		&self,
		receipt: Value,
		_replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		self.application().agent_result(receipt)
	}
	fn contract(&self) -> aidash_domain::tool::ToolContract {
		self.application().contract()
	}
	fn specification(&self) -> ToolSpec {
		self.application().specification()
	}
	fn replay_safe(&self) -> bool {
		self.application().replay_safe()
	}
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let operations = crate::apps::execution::repositories::tools::Operations(ctx.clone());
		let context = aidash_application::tools::ToolContext {
			operations: &operations,
			run: &ctx.run,
		};
		self.application()
			.invoke(outside, &context, &self.transport, input, key)
			.await
			.map_err(Into::into)
	}
}
struct Builtin(aidash_application::tools::Builtin);
#[async_trait]
impl Tool for Builtin {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::tool::builtin_result(self.0.name, receipt, replay_safe)
	}
	fn contract(&self) -> aidash_domain::tool::ToolContract {
		self.0.contract()
	}
	fn specification(&self) -> ToolSpec {
		self.0.specification()
	}
	fn replay_safe(&self) -> bool {
		self.0.replay_safe()
	}
	async fn recorded(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<CallRecord> {
		let operations = crate::apps::execution::repositories::tools::Operations(ctx.clone());
		self.0
			.recorded(
				outside,
				&aidash_application::tools::ToolContext {
					operations: &operations,
					run: &ctx.run,
				},
				input,
				key,
			)
			.await
			.map_err(Into::into)
	}
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<Value> {
		// A call outside a batch runs under its step's authority lease (ADR 0010),
		// so this does not ask for a task without a transaction. Whatever does
		// external I/O asks for itself.
		let operations = crate::apps::execution::repositories::tools::Operations(ctx.clone());
		let name = self.0.name;
		let result = self
			.0
			.invoke(
				outside,
				&aidash_application::tools::ToolContext {
					operations: &operations,
					run: &ctx.run,
				},
				input,
				key,
			)
			.await;
		aidash_application::tools::knowledge::settle(name, result).map_err(Into::into)
	}
}
pub fn builtins() -> BTreeMap<String, Arc<dyn Tool>> {
	aidash_application::tools::builtins()
		.into_iter()
		.map(|(name, tool)| (name, Arc::new(Builtin(tool)) as Arc<dyn Tool>))
		.collect()
}
pub fn required<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
	aidash_application::tools::required(value, key).map_err(Into::into)
}
#[cfg(test)]
use aidash_application::execution::bounded_utf8_end;
pub use aidash_application::tools::plugin_specification;
pub use aidash_domain::tool::ToolConfig;
#[cfg(test)]
#[path = "../tests/services_capabilities_tests.rs"]
mod tests;
