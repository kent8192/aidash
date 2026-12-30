//! What a Run's stdio MCP sessions need from this Deployment (ADR 0073), read under the Run's
//! own authority: its Execution Pod with the Run credential, the Tenant's approval of the
//! built-in `mcp_stdio` group, the plugin copy's files and `${PLUGIN_DATA}`.
//!
//! Validated plugin data is saved on the Run's Task Layer. Older database snapshots
//! are used until a Task first Folds a layered version for that Agent and plugin.
use super::{Access, Guard, session_host::SessionHost};
use crate::apps::execution::models::agent_plugin_data::AgentPluginData;
use crate::{apps::registry::repositories::agent_plugins, store::Store};
use aidash_application::{
	Error, Result,
	ports::tools::{StdioPluginHost, StdioPod},
};
use aidash_domain::agent_plugin::{
	PluginFile, PluginName,
	stdio_session::{self, mcp_stdio_bundle},
};
use async_trait::async_trait;

use reinhardt::db::orm::Model as _;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use uuid::Uuid;

impl Guard {
	/// The host of this Run's stdio sessions, reading under the step's authority.
	pub(crate) fn stdio_host(&self, store: &Store) -> Arc<dyn StdioPluginHost> {
		Arc::new(SessionHost {
			store: store.clone(),
			remote: self.authority.remote().cloned(),
			run: self.run.clone(),
			tenancy: self.tenancy.clone(),
		})
	}
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl SessionHost {
	/// The bound shell's dispatch checks under the Run's lease: a writable Subnode and
	/// `tool.invoke` for the Run's principals on the `mcp_stdio` operation
	/// (capabilities/files.rs `admit`), recorded like any decision.
	async fn gate(&self, access: &mut Access) -> crate::Result<()> {
		if !self.store.capabilities.0.admission {
			return Err(crate::Error::Conflict("CAPABILITIES_DISABLED".into()));
		}
		crate::apps::execution::repositories::subnodes::require_writable(
			access.tx.native_mut(),
			self.run.thread_id,
		)
		.await?;
		let operation = stdio_session::mcp_stdio_operation();
		let entry = crate::apps::identity::repositories::catalog_approvals::definition(
			&mut access.tx,
			&operation,
		)
		.await?;
		let resource = access.resource(
			"tool",
			format!(
				"{}/tools/{}@{}",
				self.store.deployment.as_str(),
				operation.id,
				operation.version
			),
			aidash_application::authorization::catalog::attributes(&entry),
		);
		access.require(&resource, "tool.invoke").await
	}

	/// The Run's Scratch Space, whose Pod holds the live data, while the Run
	/// may still use it.
	async fn space(&self, access: &mut Access) -> crate::Result<Uuid> {
		crate::apps::execution::repositories::operations::pods::readable_space(
			&self.store,
			access,
			&self.run.metadata(),
			crate::apps::execution::repositories::operations::pods::space_refused,
		)
		.await?
		.map(|(space, _)| space)
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))
	}

	async fn check_data_access(&self, access: &mut Access, pod: &StdioPod) -> crate::Result<()> {
		self.gate(access).await?;
		let space = self.space(access).await?;
		if space.to_string() != pod.settings.scratch_space_id {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}

	async fn authorize_data(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pod: &StdioPod,
	) -> Result<()> {
		let mut access = self.access(outside).await?;
		let result = self.check_data_access(&mut access, pod).await;
		Ok(access.finish(result).await?)
	}
}

#[async_trait]
impl StdioPluginHost for SessionHost {
	async fn pod(&self, outside: &mut aidash_application::OutsideTx) -> Result<Option<StdioPod>> {
		Ok(self.session_pod(outside).await?)
	}

	async fn approved(&self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		let mut access = self.access(outside).await?;
		let tenant = access.identity.tenant.clone();
		let result = crate::apps::identity::repositories::catalog_approvals::approved(
			&mut access.tx,
			&tenant,
			&self.run.node,
			&mcp_stdio_bundle(),
		)
		.await
		.map_err(Into::into);
		Ok(access.finish(result).await?)
	}

	async fn admit_call(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		if !self.store.capabilities.0.admission {
			return Err(Error::Refused("CAPABILITIES_DISABLED".into()));
		}
		let mut access = self.access(outside).await?;
		let result = self.gate(&mut access).await;
		let tenant = access.identity.tenant.clone();
		access.finish(result).await?;
		aidash_application::usage::require(
			self.store.admission.as_ref(),
			&tenant,
			aidash_application::usage::Work::SandboxedTool,
		)
		.await
	}

	async fn recheck_call(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let mut access = self.access(outside).await?;
		let tenant = access.identity.tenant.clone();
		let result = async {
			crate::apps::identity::repositories::catalog_approvals::require_current(
				&mut access.tx,
				&tenant,
				&self.run.node,
				&mcp_stdio_bundle(),
			)
			.await?;
			self.gate(&mut access).await?;
			self.require_session_worker(&mut access).await
		}
		.await;
		Ok(access.finish(result).await?)
	}

	async fn plugin_files(
		&self,
		outside: &mut aidash_application::OutsideTx,
		digest: &str,
	) -> Result<Vec<PluginFile>> {
		let mut access = self.access(outside).await?;
		let tenant = access.identity.tenant.clone();
		let result = agent_plugins::files_of(&mut **access.tx, &tenant, digest)
			.await
			.and_then(|files| {
				files.ok_or_else(|| crate::Error::NotFound("Agent Plugin copy".into()))
			});
		Ok(access.finish(result).await?)
	}

	async fn load_data(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pod: &StdioPod,
		plugin: &PluginName,
	) -> Result<Option<Vec<PluginFile>>> {
		let path = format!(
			"{}/{}",
			stdio_session::saved_data_directory(&self.run.agent_id),
			plugin.as_str()
		);
		self.authorize_data(outside, pod).await?;
		if let Some(files) =
			aidash_application::plugin_stdio::read_layer_data(outside, pod, &path).await?
		{
			return Ok(Some(files));
		}
		// Read with the same checks as a call.
		let mut access = self.access(outside).await?;
		let tenant = access.identity.tenant.clone();
		let result = async {
			self.gate(&mut access).await?;
			let space = self.space(&mut access).await?;
			AgentPluginData::objects()
				.filter(AgentPluginData::field_tenant().eq(tenant))
				.filter(AgentPluginData::field_scratch_space_id().eq(space))
				.filter(AgentPluginData::field_agent_id().eq(self.run.agent_id.clone()))
				.filter(AgentPluginData::field_plugin().eq(plugin.as_str().to_owned()))
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)
				.map_err(crate::Error::from)
		}
		.await;
		let saved = access.finish(result).await?;
		let Some(saved) = saved.into_iter().next() else {
			return Ok(None);
		};
		// A damaged version is refused rather than restored.
		if hex(&Sha256::digest(&saved.data)) != saved.sha256 {
			return Err(Error::Conflict("PLUGIN_DATA_CORRUPT".into()));
		}
		stdio_session::unpack_data(&saved.data)
			.map(Some)
			.ok_or_else(|| Error::Conflict("PLUGIN_DATA_CORRUPT".into()))
	}

	async fn save_data(
		&self,
		outside: &mut aidash_application::OutsideTx,
		pod: &StdioPod,
		plugin: &PluginName,
		files: Vec<PluginFile>,
	) -> Result<()> {
		self.authorize_data(outside, pod).await?;
		let path = format!(
			"{}/{}",
			stdio_session::saved_data_directory(&self.run.agent_id),
			plugin.as_str()
		);
		aidash_application::plugin_stdio::save_layer_data(outside, pod, self.run.id, &path, &files)
			.await
	}

	async fn data_not_saved(&self, plugin: &PluginName, cause: &str) {
		let thread = self
			.run
			.is_local(self.store.deployment.as_str())
			.then_some(self.run.thread_id);
		let data = json!({"plugin": plugin.as_str(), "cause": cause});
		let store = self.store.clone();
		let tenancy = self.tenancy.clone();
		let run_id = self.run.id;
		let result = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &tenancy, async |tx| {
						store
							.run_event(tx, run_id, thread, "agent_plugin_data_not_saved", data)
							.await
					})
					.await
			})
		})
		.await;
		match result {
			Ok(output) => {
				output.apply_refusal_note();
				if let Err(error) = output.value {
					tracing::warn!(run_id = %self.run.id, %error, "plugin data failure not recorded");
				}
			}
			Err(error) => {
				tracing::warn!(run_id = %self.run.id, %error, "plugin data failure not recorded");
			}
		}
	}
}
