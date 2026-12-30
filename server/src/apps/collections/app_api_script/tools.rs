//! `scriptTool` and `callScriptTool` (#1657 d9, d12, d13).
use super::{node_of, record_child_read};
use crate::apps::collections::{data_flows::open_app_output, service::open_app_access};
use crate::apps::registry::repositories::script_tools::{
	InvocationRecord, list_dependencies, list_tests,
};
use crate::apps::registry::services::screen_calls::{self, ScreenCall};
use crate::apps::registry::services::script_calls::{self, Call, script_config};
use crate::apps::registry::services::script_tests::COMMAND_SECONDS;
use crate::apps::tenant_apps::trials;
use crate::authorization::identity::SubjectIdentity;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_domain::app_api::{AppCallerKind, AppCallerScope};
use aidash_domain::duties::scripts::validate_script_tool_ref;
use aidash_domain::identity::tenant_administration::NODE_READ;
use aidash_domain::registry::EntityRef;
use async_graphql::{ID, Json, SimpleObject};
use serde_json::Value;
use std::time::Duration;

/// GraphQL projection for `scriptTool`.
#[derive(Debug, Clone, SimpleObject)]
pub struct ScriptToolInfoObject {
	pub id: String,
	pub version: String,
	pub language: String,
	pub replay: String,
	pub declared_effects: Vec<String>,
	pub pure: bool,
	pub input_schema: Json<Value>,
	pub output_schema: Json<Value>,
	pub image: Option<String>,
	pub bundled_app: Option<String>,
	pub dependencies: Json<Value>,
	pub tests: Json<Value>,
}

/// GraphQL projection for `callScriptTool`.
#[derive(Debug, Clone, SimpleObject)]
pub struct ScriptCallResultObject {
	pub invocation_id: ID,
	pub tool: String,
	/// `succeeded`, `refused` (it never started), `failed`, `cancelled` or
	/// `uncertain` (it was sent and its end is not known); `running` when the
	/// call had not ended when the request stopped waiting.
	pub status: String,
	pub deduplicated: bool,
	pub replay: String,
	/// The image the command ran in. Empty until the command ended.
	pub image_digest: Option<String>,
	pub output: Option<Json<Value>>,
	pub error: Option<String>,
	pub logs: Json<Value>,
}

/// Resolves `scriptTool(node, id, version)`.
pub async fn script_tool(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	id: &str,
	version: &str,
) -> Result<ScriptToolInfoObject> {
	let node = node_of(scope, node)?;
	let tool = EntityRef {
		id: id.to_owned(),
		version: version.to_owned(),
	};
	let deployment = f.config.deployment.as_str();
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let result = async {
		let resource = access.node_resource(&node).await?;
		access.require(&resource, NODE_READ).await?;
		access.set_node(node);
		let config = script_config(
			&trials::script_tool(&mut access, scope, deployment, &tool, "registry.read").await?,
		)?;
		let dependencies =
			list_dependencies(&mut **access.tx, &identity.tenant, id, version).await?;
		let tests = list_tests(&mut **access.tx, &identity.tenant, id, version).await?;
		Ok(ScriptToolInfoObject {
			id: tool.id,
			version: tool.version,
			language: config.language.as_str().to_owned(),
			replay: config.replay.as_str().to_owned(),
			pure: config.declared_effects.is_empty(),
			declared_effects: config.declared_effects,
			input_schema: Json(config.input_schema),
			output_schema: Json(config.output_schema),
			image: config.image,
			bundled_app: config
				.bundled_app
				.map(|app| format!("{}@{}", app.id, app.version)),
			dependencies: Json(serde_json::to_value(dependencies)?),
			tests: Json(serde_json::to_value(tests)?),
		})
	}
	.await;
	access.finish(result).await
}

/// Resolves `callScriptTool(node, toolRef, input, idempotencyKey)`: runs the
/// tool in a Run of its own, waits for it and returns what it recorded.
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
pub async fn call_script_tool(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	tool_ref: &str,
	input: Value,
	idempotency_key: Option<&str>,
) -> Result<ScriptCallResultObject> {
	let (id, version) = validate_script_tool_ref(tool_ref)?;
	let tool = EntityRef {
		id: id.to_owned(),
		version: version.to_owned(),
	};
	let node = node_of(scope, node)?;
	crate::http::waiting::admit(&identity.tenant)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_output(&opening, &f.store, identity, scope, None).await
	})
	.await?;
	let call = if scope.caller_kind == AppCallerKind::ViewerToken {
		let deployment = f.config.deployment.as_str();
		let started = screen_calls::start(
			&mut access,
			scope,
			deployment,
			&node,
			&tool,
			&input,
			idempotency_key,
		)
		.await;
		run_for_screen(f, identity, scope, access.finish(started).await?).await?
	} else {
		let started =
			script_calls::start(f, &mut access, scope, &node, &tool, &input, idempotency_key).await;
		let call = access.finish(started).await?;
		f.notify.notify_waiters();
		call
	};
	let ended = script_calls::wait(
		outside,
		f,
		&identity.tenant,
		call.record.id,
		Duration::from_secs(u64::from(COMMAND_SECONDS.get())),
	)
	.await?;
	// Rights may have changed while the request waited.
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let readable = match script_calls::visible(&mut access, &ended).await {
		Ok(true) => match ended.run_id {
			Some(run) => record_child_read(&mut access, scope, run).await,
			None => Ok(()),
		},
		Ok(false) => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		)),
		Err(error) => Err(error),
	};
	access.finish(readable).await?;
	Ok(result(ended, tool_ref, call.deduplicated))
}

/// Runs a new call of an app's screen to its end. The tool may change something,
/// so its ending is recorded even when the caller hangs up.
async fn run_for_screen(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	started: ScreenCall,
) -> Result<Call> {
	let call = started.call.clone();
	if call.deduplicated {
		return Ok(call);
	}
	let (f, identity, scope) = (f.clone(), identity.clone(), scope.clone());
	let (done, ended) = tokio::sync::oneshot::channel();
	crate::database::provider_io::spawn_detached_root_under(
		f.store.run_drains.service_slot("screen_tools"),
		move |outside| {
			Box::pin(async move {
				let result = screen_calls::run(outside, &f, &identity, &scope, started).await;
				let _ = done.send(result);
			})
		},
	)
	.map_err(|_| Error::Unavailable("this server is stopping".into()))?;
	ended
		.await
		.map_err(|_| Error::Internal("the tool call stopped".into()))??;
	Ok(call)
}

fn result(record: InvocationRecord, tool: &str, deduplicated: bool) -> ScriptCallResultObject {
	ScriptCallResultObject {
		invocation_id: record.id.into(),
		tool: tool.to_owned(),
		status: record.status.as_str().to_owned(),
		deduplicated,
		replay: record.replay.as_str().to_owned(),
		image_digest: record.image_digest,
		output: record.output.map(Json),
		error: record.error,
		logs: Json(record.logs),
	}
}
