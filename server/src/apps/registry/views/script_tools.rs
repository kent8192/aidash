//! REST endpoints for inspecting and directly running Script tools (#1657 d9, d29).
//!
//! Exposes Declared Effects, deterministic example test receipts, invocation
//! audit history (with runtime image digest), and a direct "try it" action that
//! validates input and dispatches a Run of `aidash.script-runner`.

use super::super::repositories::script_tools::{
	InvocationRecord, ScriptToolDependency, ScriptToolTestReceipt, all_tests_passed,
	list_dependencies, list_tests,
};
use super::super::services::script_calls::{self, script_config, script_runner};
use super::super::services::script_data_flows::{
	self, DecideDataFlowRequest, ScriptDataFlowsResponse,
};
use crate::authorization::{access::Access, catalog, identity::Actor};
use crate::federation::Federation;
use crate::http::json::Json;
use crate::{Error, Result};
use aidash_domain::app_api::AppCallerScope;
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::script::{ScriptLanguage, ScriptReplay};
use reinhardt::http::ViewResult;
use reinhardt::{Path, Query, Response, StatusCode, get, post, put};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Query parameters for paginated Script tool invocation history.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct InvocationsQuery {
	/// Only the invocation with this ID, however old it is. The list is empty
	/// when the reader may not see it or it belongs to another version.
	#[serde(default)]
	pub invocation: Option<Uuid>,
	pub limit: Option<u64>,
	#[serde(default)]
	pub offset: u64,
}

/// Which Node's Runs the approvals are for.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct DataFlowsQuery {
	/// The default Node when absent.
	#[serde(default)]
	pub node: Option<String>,
}

/// Request payload for directly running a Script tool version ("try it").
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TryScriptToolRequest {
	pub node: String,
	pub input: Value,
	#[serde(default)]
	pub idempotency_key: Option<String>,
}

/// Response body describing a Script tool version's Declared Effects and schemas.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ScriptEffectsResponse {
	pub id: String,
	pub version: String,
	pub language: ScriptLanguage,
	pub replay: ScriptReplay,
	pub declared_effects: Vec<String>,
	pub pure: bool,
	pub bundled_app: Option<EntityRef>,
	pub image: Option<String>,
	pub input_schema: Value,
	pub output_schema: Value,
	pub dependencies: Vec<ScriptToolDependency>,
}

/// Response body listing deterministic example test receipts.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ScriptTestsResponse {
	pub id: String,
	pub version: String,
	pub all_passed: bool,
	pub tests: Vec<ScriptToolTestReceipt>,
}

/// Response body listing invocation audit records.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ScriptInvocationsResponse {
	pub id: String,
	pub version: String,
	pub invocations: Vec<InvocationRecord>,
}

/// Response body for a direct "try it" Script tool dispatch.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct TryScriptToolResponse {
	pub invocation_id: Uuid,
	pub status: String,
	pub deduplicated: bool,
	pub tool: EntityRef,
	pub agent: EntityRef,
	pub task_id: Option<Uuid>,
	pub thread_id: Option<Uuid>,
	pub replay: ScriptReplay,
	/// The image the command ran in. Empty until the command ended.
	pub image_digest: Option<String>,
	pub output: Option<Value>,
	pub error: Option<String>,
	pub logs: Value,
}

fn require_subject(actor: Actor) -> Result<crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(identity) => Ok(identity),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		)),
	}
}

/// Returns Declared Effects, replay mode, schemas, and pinned dependencies for a Script tool version.
#[get(
	"/api/registry/{id}/{version}/script/effects",
	name = "script-tool-effects",
	auth = "protected"
)]
pub async fn effects(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
) -> ViewResult<Response> {
	let result: Result<ScriptEffectsResponse> = async {
		let identity = require_subject(actor)?;
		let tenant = identity.tenant.clone();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let reference = EntityRef {
						id: id.clone(),
						version: version.clone(),
					};
					let entry = catalog::entry(access, &reference, "registry.read").await?;
					let config = script_config(&entry)?;
					let dependencies =
						list_dependencies(&mut **access.tx, &tenant, &id, &version).await?;
					let pure = config.declared_effects.is_empty();
					Ok(ScriptEffectsResponse {
						id,
						version,
						language: config.language,
						replay: config.replay,
						declared_effects: config.declared_effects,
						pure,
						bundled_app: config.bundled_app,
						image: config.image,
						input_schema: config.input_schema,
						output_schema: config.output_schema,
						dependencies,
					})
				})
				.await
			},
		))
		.await
	}
	.await;
	crate::http::json(result)
}

/// Returns deterministic example test receipts recorded for a Script tool version.
#[get(
	"/api/registry/{id}/{version}/script/tests",
	name = "script-tool-tests",
	auth = "protected"
)]
pub async fn tests(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
) -> ViewResult<Response> {
	let result: Result<ScriptTestsResponse> = async {
		let identity = require_subject(actor)?;
		let tenant = identity.tenant.clone();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let reference = EntityRef {
						id: id.clone(),
						version: version.clone(),
					};
					let entry = catalog::entry(access, &reference, "registry.read").await?;
					script_config(&entry)?;
					let receipts = list_tests(&mut **access.tx, &tenant, &id, &version).await?;
					let all_passed = all_tests_passed(&receipts);
					Ok(ScriptTestsResponse {
						id,
						version,
						all_passed,
						tests: receipts,
					})
				})
				.await
			},
		))
		.await
	}
	.await;
	crate::http::json(result)
}

/// Returns the invocations of a Script tool version the reader may see now,
/// newest first.
#[get(
	"/api/registry/{id}/{version}/script/invocations",
	name = "script-tool-invocations",
	auth = "protected"
)]
pub async fn invocations(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
	Query(query): Query<InvocationsQuery>,
) -> ViewResult<Response> {
	let result: Result<ScriptInvocationsResponse> = async {
		let identity = require_subject(actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					let reference = EntityRef {
						id: id.clone(),
						version: version.clone(),
					};
					let entry = catalog::entry(access, &reference, "registry.read").await?;
					script_config(&entry)?;
					let records = match query.invocation {
						Some(id) => script_calls::visible_invocation(access, &reference, id)
							.await?
							.into_iter()
							.collect(),
						None => {
							script_calls::visible_invocations(
								access,
								&reference,
								query.offset,
								query.limit,
							)
							.await?
						}
					};
					Ok(ScriptInvocationsResponse {
						id,
						version,
						invocations: records,
					})
				})
				.await
			},
		))
		.await
	}
	.await;
	crate::http::json(result)
}

/// Returns the data flows a Script tool version declares, who reads each
/// destination, and which sources are approved.
#[get(
	"/api/registry/{id}/{version}/script/data-flows",
	name = "script-tool-data-flows",
	auth = "protected"
)]
pub async fn data_flows(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
	Query(query): Query<DataFlowsQuery>,
) -> ViewResult<Response> {
	let result: Result<ScriptDataFlowsResponse> = async {
		let identity = require_subject(actor)?;
		let node = query.node.as_deref().map(NodeName::parse).transpose()?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					script_data_flows::list(access, EntityRef { id, version }, node.as_ref()).await
				})
				.await
			},
		))
		.await
	}
	.await;
	crate::http::json(result)
}

/// Approves or withdraws one source for one destination of a Script tool
/// version. Only a Tenant Administrator may.
#[put(
	"/api/registry/{id}/{version}/script/data-flows",
	name = "script-tool-data-flow-decide",
	auth = "protected"
)]
pub async fn decide_data_flow(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
	Json(body): Json<DecideDataFlowRequest>,
) -> ViewResult<Response> {
	let result: Result<StatusCode> = async {
		let identity = require_subject(actor)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					script_data_flows::decide(access, EntityRef { id, version }, body).await
				})
				.await
			},
		))
		.await?;
		Ok(StatusCode::NO_CONTENT)
	}
	.await;
	crate::http::status(result)
}

/// Validates input and dispatches a direct Script tool execution via the
/// model-less `aidash.script-runner` built-in agent (#1657 d9, d29).
#[post(
	"/api/registry/{id}/{version}/script/try",
	name = "script-tool-try",
	auth = "protected"
)]
pub async fn try_script(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
	Json(body): Json<TryScriptToolRequest>,
) -> ViewResult<Response> {
	let result: Result<(StatusCode, TryScriptToolResponse)> = async {
		let identity = require_subject(actor)?;
		let node = NodeName::parse(&body.node)?;
		let tool = EntityRef { id, version };
		let call = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				Access::scoped(outside, &f.store, &identity, async |access| {
					script_calls::start(
						&f,
						access,
						&AppCallerScope::browser_session(),
						&node,
						&tool,
						&body.input,
						body.idempotency_key.as_deref(),
					)
					.await
				})
				.await
			},
		))
		.await?;
		f.notify.notify_waiters();
		let status = if call.deduplicated {
			StatusCode::OK
		} else {
			StatusCode::ACCEPTED
		};
		Ok((
			status,
			TryScriptToolResponse {
				invocation_id: call.record.id,
				status: call.record.status.as_str().to_owned(),
				deduplicated: call.deduplicated,
				tool,
				agent: script_runner(),
				task_id: call.record.task_id,
				thread_id: call.thread,
				replay: call.record.replay,
				image_digest: call.record.image_digest,
				output: call.record.output,
				error: call.record.error,
				logs: call.record.logs,
			},
		))
	}
	.await;
	match result {
		Ok((status, payload)) => crate::http::json_status(Ok(payload), status),
		Err(error) => Ok(error.http_response()),
	}
}
