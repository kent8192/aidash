//! Stream a Web request to node storage, then publish it as a Run output.
use crate::{
	Error, Result,
	provider::ToolSpec,
	tool::{Tool, ToolContext},
};
use aidash_domain::tool::{ToolContract, preinstalled::WEB_REQUEST_OPERATION};
use async_trait::async_trait;
use serde_json::Value;

pub(crate) struct WebRequest {
	pub specification: ToolSpec,
}

#[async_trait]
impl Tool for WebRequest {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::from_untyped(receipt, replay_safe)
	}
	fn contract(&self) -> ToolContract {
		aidash_domain::tool::builtin_contract(WEB_REQUEST_OPERATION).expect("Web request contract")
	}

	fn specification(&self) -> ToolSpec {
		self.specification.clone()
	}

	fn replay_safe(&self) -> bool {
		false
	}

	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		_key: &str,
	) -> Result<Value> {
		let authority = ctx.home.tool_authority().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		authority
			.web_request(outside, &ctx.store, &ctx.run, input)
			.await
	}
}
