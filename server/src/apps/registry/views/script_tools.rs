//! REST endpoints for inspecting and directly running Script tools (#1657 d9, d29).
//!
//! Exposes Declared Effects, deterministic example test receipts, invocation
//! audit history (with runtime image digest), and a direct "try it" action that
//! validates input and dispatches a Run of `aidash.script-runner`.

use super::super::repositories::script_tools::{
	InvocationRecord, NewInvocation, ScriptToolDependency, ScriptToolTestReceipt,
	StartInvocationOutcome, all_tests_passed, list_dependencies, list_invocations, list_tests,
	start_invocation,
};
use crate::authorization::{access::Access, catalog, identity::Actor};
use crate::federation::Federation;
use crate::http::json::Json;
use crate::{Error, Result};
use aidash_application::registry::system::agents::{SCRIPT_RUNNER_ID, SCRIPT_RUNNER_VERSION};
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::ToolConfig;
use aidash_domain::tool::providers::ToolDescriptor;
use aidash_domain::tool::script::{ScriptLanguage, ScriptReplay, parse_declared_effects};
use chrono::Utc;
use reinhardt::http::ViewResult;
use reinhardt::query::{ExprTrait, QueryStatementBuilder};
use reinhardt::{Path, Query, Response, StatusCode, get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Query parameters for paginated Script tool invocation history.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct InvocationsQuery {
	pub limit: Option<u64>,
	#[serde(default)]
	pub offset: u64,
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
	pub image_digest: String,
	pub error: Option<String>,
	pub logs: Value,
}

struct ScriptDefinition {
	language: ScriptLanguage,
	replay: ScriptReplay,
	declared_effects: Vec<String>,
	bundled_app: Option<EntityRef>,
	image: Option<String>,
	input_schema: Value,
	output_schema: Value,
}

fn extract_script_definition(entry: &crate::registry::Entry) -> Result<ScriptDefinition> {
	if entry.kind != "tool" {
		return Err(Error::NotFound(format!(
			"script tool {}@{}",
			entry.id, entry.version
		)));
	}
	let descriptor: ToolDescriptor =
		serde_json::from_value(entry.config.clone()).map_err(|_| {
			Error::Invalid(format!(
				"tool {}@{} does not carry a valid ToolDescriptor",
				entry.id, entry.version
			))
		})?;
	let Some(ToolConfig::Script {
		language,
		declared_effects,
		replay,
		input_schema,
		output_schema,
		bundled_app,
		image,
		..
	}) = descriptor.transport
	else {
		return Err(Error::Invalid(format!(
			"tool {}@{} is not a Script tool",
			entry.id, entry.version
		)));
	};
	parse_declared_effects(&declared_effects)?;
	Ok(ScriptDefinition {
		language,
		replay,
		declared_effects,
		bundled_app,
		image,
		input_schema,
		output_schema,
	})
}

fn require_subject(actor: Actor) -> Result<crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(identity) => Ok(identity),
		_ => Err(Error::Forbidden),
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
		let mut access = Access::begin(&f.store, &identity).await?;
		let res = async {
			let reference = EntityRef {
				id: id.clone(),
				version: version.clone(),
			};
			let entry = catalog::entry(&mut access, &reference, "registry.read").await?;
			let def = extract_script_definition(&entry)?;
			let dependencies = list_dependencies(&mut **access.tx, &tenant, &id, &version).await?;
			let pure = def.declared_effects.is_empty();
			Ok(ScriptEffectsResponse {
				id,
				version,
				language: def.language,
				replay: def.replay,
				declared_effects: def.declared_effects,
				pure,
				bundled_app: def.bundled_app,
				image: def.image,
				input_schema: def.input_schema,
				output_schema: def.output_schema,
				dependencies,
			})
		}
		.await;
		access.finish(res).await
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
		let mut access = Access::begin(&f.store, &identity).await?;
		let res = async {
			let reference = EntityRef {
				id: id.clone(),
				version: version.clone(),
			};
			let entry = catalog::entry(&mut access, &reference, "registry.read").await?;
			let _ = extract_script_definition(&entry)?;
			let receipts = list_tests(&mut **access.tx, &tenant, &id, &version).await?;
			let all_passed = all_tests_passed(&receipts);
			Ok(ScriptTestsResponse {
				id,
				version,
				all_passed,
				tests: receipts,
			})
		}
		.await;
		access.finish(res).await
	}
	.await;
	crate::http::json(result)
}

/// Returns invocation audit records for a Script tool version, newest first.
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
		let tenant = identity.tenant.clone();
		let mut access = Access::begin(&f.store, &identity).await?;
		let res = async {
			let reference = EntityRef {
				id: id.clone(),
				version: version.clone(),
			};
			let entry = catalog::entry(&mut access, &reference, "registry.read").await?;
			let _ = extract_script_definition(&entry)?;
			let records = list_invocations(
				&mut **access.tx,
				&tenant,
				&id,
				&version,
				query.limit,
				query.offset,
			)
			.await?;
			Ok(ScriptInvocationsResponse {
				id,
				version,
				invocations: records,
			})
		}
		.await;
		access.finish(res).await
	}
	.await;
	crate::http::json(result)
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
		use aidash_application::threads::mutations;
		let identity = require_subject(actor)?;
		let tenant = identity.tenant.clone();
		let node_name = NodeName::parse(&body.node)?;
		let tool_ref = EntityRef {
			id: id.clone(),
			version: version.clone(),
		};
		let runner_ref = EntityRef {
			id: SCRIPT_RUNNER_ID.to_owned(),
			version: SCRIPT_RUNNER_VERSION.to_owned(),
		};
		let mut access = Access::begin(&f.store, &identity).await?;
		let res: Result<(StatusCode, TryScriptToolResponse)> = async {
			let node_resource = access.node_resource(&node_name).await?;
			access.require(&node_resource, NODE_USE).await?;
			access.set_node(node_name.clone());

			let entry = catalog::entry(&mut access, &tool_ref, "tool.invoke").await?;
			let def = extract_script_definition(&entry)?;
			// #1657 d9: Script Runner is a Sandboxed built-in and requires Tenant approval.
			catalog::entry(&mut access, &runner_ref, "agent.execute").await?;

			let validator = jsonschema::validator_for(&def.input_schema)
				.map_err(|error| Error::Invalid(format!("invalid input_schema: {error}")))?;
			if !validator.is_valid(&body.input) {
				let detail = validator
					.iter_errors(&body.input)
					.next()
					.map(|err| err.to_string())
					.unwrap_or_else(|| "input does not match input_schema".into());
				return Err(Error::Invalid(format!(
					"script tool input rejected by input_schema: {detail}"
				)));
			}

			let invocation_id = Uuid::now_v7();
			let image_digest = def.image.clone().unwrap_or_else(|| "pending".to_owned());
			let started = start_invocation(
				&mut **access.tx,
				NewInvocation {
					id: invocation_id,
					tenant: &tenant,
					node: node_name.as_str(),
					tool_id: &id,
					tool_version: &version,
					run_id: None,
					task_id: None,
					duty_id: None,
					caller_kind: "browser_session",
					image_digest: &image_digest,
					idempotency_key: body.idempotency_key.as_deref(),
					replay: def.replay,
					started_at: Utc::now(),
				},
			)
			.await?;

			match started {
				StartInvocationOutcome::UncertainConflict(existing) => {
					Err(Error::Conflict(format!(
						"script tool invocation {} for this idempotency_key has uncertain outcome and cannot be silently replayed (ADR 0106)",
						existing.id
					)))
				}
				StartInvocationOutcome::Deduplicated(existing) => Ok((
					StatusCode::OK,
					TryScriptToolResponse {
						invocation_id: existing.id,
						status: existing.status.as_str().to_owned(),
						deduplicated: true,
						tool: tool_ref,
						agent: runner_ref,
						task_id: existing.task_id,
						thread_id: None,
						replay: existing.replay,
						image_digest: existing.image_digest,
						error: existing.error,
						logs: existing.logs,
					},
				)),
				StartInvocationOutcome::Started(record) => {
					let thread_key = format!("script-try:{invocation_id}");
					let title = format!("Script tool {id}@{version}");
					let mut thread_scope = crate::bootstrap::thread_mutations(&mut access, &f.store);
					thread_scope.scratch_policy = Some(&f.config.scratch_policy);
					let card = mutations::create(
						&mut thread_scope,
						invocation_id,
						&title,
						Some(&node_name),
					)
					.await?;
					let new_task = aidash_domain::NewTask {
						task_model: None,
						title: title.clone(),
						description: serde_json::to_string(&json!({
							"script_tool": format!("{id}@{version}"),
							"invocation_id": record.id,
							"input": body.input,
						}))?,
						goal: Some(format!("Execute Script tool {id}@{version} once.")),
						requirements: json!({
							"script_invocation_id": record.id,
							"script_tool_id": id,
							"script_tool_version": version,
							"script_output_schema": def.output_schema,
						}),
						dependencies: vec![],
						parent_id: None,
					};
					let task = mutations::create_task(
						&mut thread_scope,
						card.id,
						&new_task,
						Some(&thread_key),
					)
					.await?;
					crate::authorization::execution::delegate_in(
						&f,
						&mut access,
						task.id,
						&runner_ref,
					)
					.await?;
					let run =
						crate::apps::execution::capabilities::services::endpoints::run_of_task(
							&mut access,
							task.id,
						)
						.await?;
					// Bind the newly created Run and Task onto the invocation audit row.
					crate::database::native::query(
						&reinhardt::query::Query::update()
							.table(reinhardt::query::Alias::new("script_tool_invocations"))
							.value_expr(
								reinhardt::query::Alias::new("run_id"),
								reinhardt::query::Expr::value(Some(run.id)),
							)
							.value_expr(
								reinhardt::query::Alias::new("task_id"),
								reinhardt::query::Expr::value(Some(task.id)),
							)
							.and_where(
								reinhardt::query::Expr::col("tenant")
									.eq(reinhardt::query::Expr::value(tenant.as_str())),
							)
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(record.id)),
							)
							.to_string(reinhardt::query::PostgresQueryBuilder),
					)
					.execute(&mut **access.tx)
					.await?;
					Ok((
						StatusCode::ACCEPTED,
						TryScriptToolResponse {
							invocation_id: record.id,
							status: record.status.as_str().to_owned(),
							deduplicated: false,
							tool: tool_ref,
							agent: runner_ref,
							task_id: Some(task.id),
							thread_id: Some(card.id),
							replay: record.replay,
							image_digest: record.image_digest,
							error: record.error,
							logs: record.logs,
						},
					))
				}
			}
		}
		.await;
		access.finish(res).await
	}
	.await;
	match result {
		Ok((status, payload)) => crate::http::json_status(Ok(payload), status),
		Err(error) => Ok(error.http_response()),
	}
}
