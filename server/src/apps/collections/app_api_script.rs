//! Standalone GraphQL resolver helpers for Script tool, event, model, Agent,
//! and log operations on the App API (`POST /api/app`, #1657 d12–d24).
//!
//! Designed to be delegated from `server/src/apps/collections/graphql.rs` once
//! Stage 2 wires the fields into `QueryRoot` and `MutationRoot`. Every call
//! enforces [`AppCallerScope`] Declared Effects, Placement Node narrowing, and
//! explicitly refuses `AppCallerKind::InlineScript` on model, Agent, notify,
//! and Aidash data operations (#1657 d23, #1866 d6).

use crate::apps::collections::service::open_app_access;
use crate::apps::execution::repositories::model_calls::{
	Attribution, Auxiliary, finish_auxiliary, reported, start_auxiliary,
};
use crate::apps::identity::repositories::{budgets, provider_credentials};
use crate::apps::registry::repositories::script_tools::{
	InvocationRecord, NewInvocation, ScriptToolDependency, ScriptToolTestReceipt,
	StartInvocationOutcome, append_log, list_dependencies, list_tests, start_invocation,
};
use crate::apps::workspaces::repositories::{duties as duty_repo, duty_events as duty_event_repo};
use crate::apps::workspaces::services::duty_events as duty_event_service;
use crate::authorization::{catalog, identity::SubjectIdentity};
use crate::database::native;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::generation::assignment::{
	AssignmentOptions, assign_in_drafted_with_options,
};
use aidash_application::model_calls as app_model_calls;
use aidash_application::ports::NoProgress;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::{AidashDataKind, AppCallerKind, AppCallerScope};
use aidash_domain::duties::events::{self as duty_events, DutyEvent, EventOutcome, EventSource};
use aidash_domain::duties::scripts::validate_script_tool_ref;
use aidash_domain::generation::policy::Draft;
use aidash_domain::identity::tenant_administration::{NODE_READ, NODE_USE};
use aidash_domain::model::ModelConfig;
use aidash_domain::model_call::Purpose;
use aidash_domain::nodes::NodeName;
use aidash_domain::provider::{ModelContext, ModelRequest, usage::UsageOutcome};
use aidash_domain::registry::EntityRef;
use aidash_domain::tool::ToolConfig;
use aidash_domain::tool::providers::ToolDescriptor;
use aidash_domain::tool::script::{ScriptLanguage, ScriptReplay, parse_declared_effects};
use async_graphql::{ErrorExtensions, ID, InputObject, Json, SimpleObject};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const DEFAULT_SCRIPT_MODEL_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_SCRIPT_MODEL_MAX_TOKENS: u32 = 4096;
const AGENT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_LOG_MESSAGE_BYTES: usize = 8192;

/// GraphQL error helper mapping `crate::Error` into structured `extensions.code`.
pub fn gql_error(error: Error) -> async_graphql::Error {
	let code = match &error {
		Error::Unauthorized | Error::CredentialUnauthorized(_) => "UNAUTHORIZED",
		Error::Forbidden | Error::CredentialForbidden(_) | Error::AuthorityRefused(_) => {
			"FORBIDDEN"
		}
		Error::NotFound(_) => "NOT_FOUND",
		Error::Conflict(_) => "CONFLICT",
		Error::BudgetExhausted { .. } => "BUDGET_EXHAUSTED",
		Error::Refused(_) => "REFUSED",
		Error::Unprocessable(_) => "UNPROCESSABLE",
		Error::Invalid(_) | Error::InvalidDocument(_) => "INVALID",
		_ => "INTERNAL",
	};
	async_graphql::Error::new(error.to_string()).extend_with(|_, ext| {
		ext.set("code", code);
	})
}

/// Refuses `AppCallerKind::InlineScript` on model, Agent, notify, and Aidash operations (#1657 d23).
pub fn require_not_inline(scope: &AppCallerScope, operation: &str) -> Result<()> {
	if scope.caller_kind == AppCallerKind::InlineScript {
		return Err(Error::Forbidden);
	}
	let _ = operation;
	Ok(())
}

/// Checks `InlineScript` refusal and `DeclaredEffect::Model(model_ref)` authorization.
pub fn require_declared_model(scope: &AppCallerScope, model_ref: &str) -> Result<()> {
	if scope.caller_kind == AppCallerKind::InlineScript {
		return Err(Error::Invalid(
			"inline scripts may not call models directly; invoke an approved Script tool".into(),
		));
	}
	if let Some(effects) = &scope.declared_effects
		&& !effects.allows_model(model_ref)
	{
		return Err(Error::Invalid(format!(
			"declared effect 'model:{model_ref}' is required"
		)));
	}
	Ok(())
}

/// Checks `InlineScript` refusal and `DeclaredEffect::Agent(target)` authorization.
pub fn require_declared_agent(scope: &AppCallerScope, target: &str) -> Result<()> {
	if scope.caller_kind == AppCallerKind::InlineScript {
		return Err(Error::Invalid(
			"inline scripts may not run Agents directly; invoke an approved Script tool".into(),
		));
	}
	if let Some(effects) = &scope.declared_effects
		&& !effects.allows_agent(target)
	{
		return Err(Error::Invalid(format!(
			"declared effect 'agent:{target}' is required"
		)));
	}
	Ok(())
}

/// Explicitly enforces `InlineScript` refusal and `DeclaredEffect::Notify`.
pub fn require_notify_allowed(scope: &AppCallerScope) -> Result<()> {
	scope
		.require_notify()
		.map_err(|err| Error::Invalid(err.to_string()))
}

/// Explicitly enforces `InlineScript` refusal and `DeclaredEffect::Aidash(kind)`.
pub fn require_aidash_allowed(scope: &AppCallerScope, kind: AidashDataKind) -> Result<()> {
	scope
		.require_aidash(kind)
		.map_err(|err| Error::Invalid(err.to_string()))
}

fn require_node_allowed(scope: &AppCallerScope, node: &NodeName) -> Result<()> {
	scope
		.require_node(node)
		.map_err(|err| Error::Invalid(err.to_string()))
}

fn parse_entity_ref(raw: &str, label: &str) -> Result<EntityRef> {
	let Some((id, version)) = raw.split_once('@') else {
		return Err(Error::Invalid(format!(
			"{label} '{raw}' must pin an exact version (<id>@<version>)"
		)));
	};
	if id.trim().is_empty() || version.trim().is_empty() {
		return Err(Error::Invalid(format!(
			"{label} '{raw}' must include non-empty id and version"
		)));
	}
	Ok(EntityRef {
		id: id.to_owned(),
		version: version.to_owned(),
	})
}

fn deterministic_event_id(scope_id: &str, key: &str) -> Uuid {
	let mut hasher = Sha256::new();
	hasher.update(b"aidash-app-api-event-v1\0");
	hasher.update(scope_id.as_bytes());
	hasher.update(b"\0");
	hasher.update(key.as_bytes());
	let digest = hasher.finalize();
	let mut bytes = [0_u8; 16];
	bytes.copy_from_slice(&digest[..16]);
	bytes[6] = (bytes[6] & 0x0f) | 0x80;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	Uuid::from_bytes(bytes)
}

struct LoadedScriptTool {
	id: String,
	version: String,
	language: ScriptLanguage,
	replay: ScriptReplay,
	declared_effects: Vec<String>,
	bundled_app: Option<EntityRef>,
	image: Option<String>,
	input_schema: Value,
	output_schema: Value,
}

fn extract_script_tool(entry: &crate::registry::Entry) -> Result<LoadedScriptTool> {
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
	Ok(LoadedScriptTool {
		id: entry.id.clone(),
		version: entry.version.clone(),
		language,
		replay,
		declared_effects,
		bundled_app,
		image,
		input_schema,
		output_schema,
	})
}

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
	pub status: String,
	pub deduplicated: bool,
	pub replay: String,
	pub image_digest: String,
	pub output: Option<Json<Value>>,
	pub error: Option<String>,
	pub logs: Json<Value>,
}

/// GraphQL projection for `emitEvent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct EmitEventResultObject {
	pub event_id: ID,
	pub delayed: bool,
	pub deliver_at: Option<String>,
	pub receivers: i64,
}

/// GraphQL projection for `cancelEvent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct CancelEventResultObject {
	pub cancelled: bool,
}

/// GraphQL input for `generateWithModel`.
#[derive(Debug, Clone, InputObject)]
pub struct GenerateWithModelInput {
	pub node: String,
	/// Exact Registry model pin `<id>@<version>` (no default model, #1657 d17).
	pub model: String,
	pub instructions: Option<String>,
	pub input: Json<Value>,
	/// Optional JSON Schema; output must parse as JSON matching this schema.
	pub schema: Option<Json<Value>>,
	pub max_output_tokens: Option<i32>,
	/// Optional retry key for retrying when a previous outcome was unknown.
	pub retry_key: Option<String>,
}

/// GraphQL projection for `generateWithModel`.
#[derive(Debug, Clone, SimpleObject)]
pub struct GenerateWithModelResultObject {
	pub model_call_id: ID,
	pub model: String,
	pub text: String,
	pub structured_output: Option<Json<Value>>,
	pub input_tokens: i64,
	pub output_tokens: i64,
}

/// GraphQL input for `runAgent` / `startAgent`.
#[derive(Debug, Clone, InputObject)]
pub struct ScriptAgentCallInput {
	pub node: String,
	/// Registry Agent pin (`<id>@<version>`) when invoking a Registry Agent.
	pub agent: Option<String>,
	/// Generation Policy id when requesting a Generated Agent (#1657 d19).
	pub policy_id: Option<String>,
	/// Required explanation when requesting a Generated Agent.
	pub reason: Option<String>,
	/// Optional free-form Generation Policy draft JSON.
	pub draft: Option<Json<Value>>,
	pub title: String,
	pub prompt: String,
	/// Optional JSON Schema that the child Agent's final answer must satisfy (#1657 d21).
	pub output_schema: Option<Json<Value>>,
	/// Caller-chosen correlation key delivered with `agent.completed` on `startAgent`.
	pub event_key: Option<String>,
	/// Explicit Thread id when not running inside an existing Run.
	pub thread_id: Option<ID>,
	pub idempotency_key: Option<String>,
}

/// GraphQL projection for `startAgent` / `runAgent`.
#[derive(Debug, Clone, SimpleObject)]
pub struct ScriptAgentResultObject {
	pub task_id: ID,
	pub run_id: Option<ID>,
	pub status: String,
	pub event_topic: Option<String>,
	pub event_key: Option<String>,
	pub output: Option<Json<Value>>,
	pub output_text: Option<String>,
	pub topology_participant_added: bool,
}

/// GraphQL input for `writeLog`.
#[derive(Debug, Clone, InputObject)]
pub struct WriteLogInput {
	pub invocation_id: Option<ID>,
	pub level: String,
	pub message: String,
	pub fields: Option<Json<Value>>,
}

/// GraphQL projection for `writeLog`.
#[derive(Debug, Clone, SimpleObject)]
pub struct WriteLogResultObject {
	pub recorded: bool,
	pub timestamp: String,
}

/// Outcome of validating a child Agent's final answer against `output_schema` (#1657 d21).
#[derive(Debug, Clone, PartialEq)]
pub enum CompletionCheck {
	Accepted(Value),
	Mismatch { feedback: String },
}

/// Validates a child Agent's final answer against an optional JSON Schema (#1657 d21).
/// Returns mismatch feedback for the Agent to retry when the answer fails validation.
pub fn verify_agent_completion_output(
	output_text: &str,
	schema: Option<&Value>,
) -> CompletionCheck {
	let Some(schema) = schema else {
		return CompletionCheck::Accepted(Value::String(output_text.to_owned()));
	};
	let validator = match jsonschema::validator_for(schema) {
		Ok(validator) => validator,
		Err(error) => {
			return CompletionCheck::Mismatch {
				feedback: format!("invalid output_schema configured for completion check: {error}"),
			};
		}
	};
	let parsed: Value = match serde_json::from_str(output_text) {
		Ok(value) => value,
		Err(error) => {
			return CompletionCheck::Mismatch {
				feedback: format!(
					"final answer must be valid JSON matching the required schema (parse error: {error})"
				),
			};
		}
	};
	if !validator.is_valid(&parsed) {
		let detail = validator
			.iter_errors(&parsed)
			.next()
			.map(|err| err.to_string())
			.unwrap_or_else(|| "schema validation failed".into());
		return CompletionCheck::Mismatch {
			feedback: format!("final answer does not match the required JSON Schema: {detail}"),
		};
	}
	CompletionCheck::Accepted(parsed)
}

async fn check_inline_duty_allowlist(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty_id: Uuid,
	tool_ref: &str,
) -> Result<()> {
	let allowed_raw: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("allowed_script_tools"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(duty_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(allowed_raw) = allowed_raw else {
		return Err(Error::Forbidden);
	};
	let allowed: Vec<String> = serde_json::from_value(allowed_raw).map_err(|_| Error::Forbidden)?;
	if !allowed.iter().any(|entry| entry == tool_ref) {
		return Err(Error::Forbidden);
	}
	Ok(())
}

/// Resolves `scriptTool(id, version, node)`.
pub async fn script_tool(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	id: &str,
	version: &str,
) -> Result<ScriptToolInfoObject> {
	let node_name = NodeName::parse(node)?;
	require_node_allowed(scope, &node_name)?;
	let tenant = identity.tenant.clone();
	let mut access = open_app_access(&f.store, identity).await?;
	let res = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_READ).await?;
		access.set_node(node_name);
		let entry = catalog::entry(
			&mut access,
			&EntityRef {
				id: id.to_owned(),
				version: version.to_owned(),
			},
			"registry.read",
		)
		.await?;
		let loaded = extract_script_tool(&entry)?;
		let deps: Vec<ScriptToolDependency> =
			list_dependencies(&mut **access.tx, &tenant, id, version).await?;
		let receipts: Vec<ScriptToolTestReceipt> =
			list_tests(&mut **access.tx, &tenant, id, version).await?;
		let pure = loaded.declared_effects.is_empty();
		Ok(ScriptToolInfoObject {
			id: loaded.id,
			version: loaded.version,
			language: loaded.language.as_str().to_owned(),
			replay: loaded.replay.as_str().to_owned(),
			declared_effects: loaded.declared_effects,
			pure,
			input_schema: Json(loaded.input_schema),
			output_schema: Json(loaded.output_schema),
			image: loaded.image,
			bundled_app: loaded
				.bundled_app
				.map(|app_ref| format!("{}@{}", app_ref.id, app_ref.version)),
			dependencies: Json(serde_json::to_value(deps)?),
			tests: Json(serde_json::to_value(receipts)?),
		})
	}
	.await;
	access.finish(res).await
}

/// Resolves `callScriptTool(node, toolRef, input, idempotencyKey, callChain)`.
/// Enforces exact version pins, inline Duty allowlist (#1657 d10), cycle
/// rejection (#1657 d22), input schema validation, Catalog approval, and
/// ADR 0106 idempotency/uncertain conflict refusal.
#[allow(clippy::too_many_arguments)]
pub async fn call_script_tool(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	tool_ref_raw: &str,
	input: Value,
	idempotency_key: Option<&str>,
	call_chain: &[String],
) -> Result<ScriptCallResultObject> {
	let (id, version) = validate_script_tool_ref(tool_ref_raw)?;
	if call_chain.iter().any(|item| item == tool_ref_raw) {
		return Err(Error::Invalid(format!(
			"script tool call cycle detected for '{tool_ref_raw}'"
		)));
	}
	let node_name = NodeName::parse(node)?;
	require_node_allowed(scope, &node_name)?;
	let tenant = identity.tenant.clone();
	let mut access = open_app_access(&f.store, identity).await?;
	let res = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_USE).await?;
		access.set_node(node_name.clone());

		if scope.caller_kind == AppCallerKind::InlineScript {
			let duty_id = scope.duty_id.ok_or(Error::Forbidden)?;
			check_inline_duty_allowlist(&mut **access.tx, &tenant, duty_id, tool_ref_raw).await?;
		}

		let entry = catalog::entry(
			&mut access,
			&EntityRef {
				id: id.to_owned(),
				version: version.to_owned(),
			},
			"tool.invoke",
		)
		.await?;
		let loaded = extract_script_tool(&entry)?;
		if scope.caller_kind == AppCallerKind::ViewerToken {
			let Some(calling_version_id) = scope.app_version_id else {
				return Err(Error::Forbidden);
			};
			let Some(bundled) = loaded.bundled_app.as_ref() else {
				return Err(Error::Forbidden);
			};
			let expected_id =
				crate::apps::tenant_apps::builtins::builtin_version_id(&bundled.id, &bundled.version);
			if expected_id != calling_version_id {
				let matched: Option<String> = native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("registry"))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
						.and_where(Expr::col("kind").eq(Expr::value("app")))
						.and_where(Expr::col("id").eq(Expr::value(bundled.id.as_str())))
						.and_where(Expr::col("version").eq(Expr::value(bundled.version.as_str())))
						.and_where(Expr::cust_with_values(
							"metadata->>'version_id' = $1",
							[reinhardt::db::backends::QueryValue::String(Some(Box::new(
								calling_version_id.to_string(),
							)))],
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?;
				if matched.is_none() {
					return Err(Error::Forbidden);
				}
			}
		}
		// #1657 d16: inline scripts cannot indirectly trigger disallowed effects through Declared Effects escalation?
		// Approved Script tool versions declare their own effects and run under their own command credential;
		// only inline calls must be listed in the Duty's allowed_script_tools (checked above).
		let validator = jsonschema::validator_for(&loaded.input_schema)
			.map_err(|error| Error::Invalid(format!("invalid input_schema: {error}")))?;
		if !validator.is_valid(&input) {
			let detail = validator
				.iter_errors(&input)
				.next()
				.map(|err| err.to_string())
				.unwrap_or_else(|| "input does not match input_schema".into());
			return Err(Error::Invalid(format!(
				"script tool input rejected by input_schema: {detail}"
			)));
		}

		let caller_kind = match scope.caller_kind {
			AppCallerKind::BrowserSession => "browser_session",
			AppCallerKind::ViewerToken => "viewer_token",
			AppCallerKind::ScriptRun => "script_run",
			AppCallerKind::InlineScript => "inline_script",
		};
		let image_digest = loaded.image.unwrap_or_else(|| "pending".to_owned());
		let started = start_invocation(
			&mut **access.tx,
			NewInvocation {
				id: Uuid::now_v7(),
				tenant: &tenant,
				node: node_name.as_str(),
				tool_id: id,
				tool_version: version,
				run_id: scope.run_id,
				task_id: scope.run_task_id,
				duty_id: scope.duty_id,
				caller_kind,
				image_digest: &image_digest,
				idempotency_key,
				replay: loaded.replay,
				started_at: Utc::now(),
			},
		)
		.await?;
		let (record, deduplicated): (InvocationRecord, bool) = match started {
			StartInvocationOutcome::Started(record) => (record, false),
			StartInvocationOutcome::Deduplicated(record) => (record, true),
			StartInvocationOutcome::UncertainConflict(existing) => {
				return Err(Error::Conflict(format!(
					"script tool invocation {} for idempotency_key has uncertain outcome and cannot be silently replayed (ADR 0106)",
					existing.id
				)));
			}
		};
		let mut run_id = record.run_id;
		let mut task_id = record.task_id;
		if !deduplicated {
			// Dispatch execution via the model-less `aidash.script-runner` built-in agent
			// so the invocation never stalls in `running` without a worker Run (#1657 d9).
			let runner_ref = EntityRef {
				id: aidash_domain::registry::bindings::builtin_agents::SCRIPT_RUNNER_ID.to_owned(),
				version: aidash_domain::registry::bindings::builtin_agents::SCRIPT_RUNNER_VERSION
					.to_owned(),
			};
			let title = format!("Script tool {id}@{version}");
			let thread_key = format!("script-call:{}", record.id);
			let target_thread = match resolve_thread_for_agent_call(
				&mut **access.tx,
				&tenant,
				scope,
				None,
			)
			.await
			{
				Ok(thread) => thread,
				Err(_) => {
					let mut thread_scope =
						crate::bootstrap::thread_mutations(&mut access, &f.store);
					thread_scope.scratch_policy = Some(&f.config.scratch_policy);
					aidash_application::threads::mutations::create(
						&mut thread_scope,
						record.id,
						&title,
						Some(&node_name),
					)
					.await?
					.id
				}
			};
			let mut thread_scope = crate::bootstrap::thread_mutations(&mut access, &f.store);
			thread_scope.scratch_policy = Some(&f.config.scratch_policy);
			let task = aidash_application::threads::mutations::create_task(
				&mut thread_scope,
				target_thread,
				&aidash_domain::NewTask {
					task_model: None,
					title: title.clone(),
					description: serde_json::to_string(&json!({
						"script_tool": tool_ref_raw,
						"invocation_id": record.id,
						"input": input,
					}))?,
					goal: Some(format!("Execute Script tool {id}@{version} once.")),
					requirements: json!({
						"script_invocation_id": record.id,
						"script_tool_id": id,
						"script_tool_version": version,
						"script_output_schema": loaded.output_schema,
					}),
					dependencies: vec![],
					parent_id: scope.run_task_id,
				},
				Some(&thread_key),
			)
			.await?;
			crate::authorization::execution::delegate_in(&f, &mut access, task.id, &runner_ref)
				.await?;
			let run = crate::apps::execution::capabilities::services::endpoints::run_of_task(
				&mut access,
				task.id,
			)
			.await?;
			run_id = Some(run.id);
			task_id = Some(task.id);
			native::query(
				&Query::update()
					.table(Alias::new("script_tool_invocations"))
					.value_expr(Alias::new("run_id"), Expr::value(run_id))
					.value_expr(Alias::new("task_id"), Expr::value(task_id))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
					.and_where(Expr::col("id").eq(Expr::value(record.id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **access.tx)
			.await?;
		}
		Ok(ScriptCallResultObject {
			invocation_id: ID(record.id.to_string()),
			tool: tool_ref_raw.to_owned(),
			status: record.status.as_str().to_owned(),
			deduplicated,
			replay: record.replay.as_str().to_owned(),
			image_digest: record.image_digest,
			output: None,
			error: record.error,
			logs: Json(record.logs),
		})
	}
	.await;
	access.finish(res).await
}

/// Resolves `emitEvent(node, topic, payload, key, deliverAt)`.
#[allow(clippy::too_many_arguments)]
pub async fn emit_event(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	topic: &str,
	payload: Value,
	key: Option<&str>,
	deliver_at: Option<DateTime<Utc>>,
) -> Result<EmitEventResultObject> {
	require_not_inline(scope, "emitEvent")?;
	let topic = topic.trim();
	if topic.is_empty() || topic.len() > duty_events::MAX_TOPIC_BYTES {
		return Err(Error::Invalid(format!(
			"topic must be 1 to {} bytes",
			duty_events::MAX_TOPIC_BYTES
		)));
	}
	let normalized_key = duty_events::normalize_event_key(key)?;
	if serde_json::to_vec(&payload)?.len() > duty_events::MAX_EVENT_BYTES {
		return Err(Error::Invalid(format!(
			"an event may be at most {} bytes",
			duty_events::MAX_EVENT_BYTES
		)));
	}
	let node_name = NodeName::parse(node)?;
	require_node_allowed(scope, &node_name)?;
	let tenant = identity.tenant.clone();
	let event_id = match (scope.run_id, normalized_key.as_deref()) {
		(Some(run_id), Some(k)) => deterministic_event_id(&run_id.to_string(), k),
		(None, Some(k)) => deterministic_event_id(&identity.subject, k),
		_ => Uuid::now_v7(),
	};
	let now = Utc::now();
	let mut access = open_app_access(&f.store, identity).await?;

	if let Some(deliver_at) = deliver_at {
		let delay_key = normalized_key
			.ok_or_else(|| Error::Invalid("delayed events require a non-empty key".into()))?;
		let res = async {
			let node_res = access.node_resource(&node_name).await?;
			access.require(&node_res, NODE_USE).await?;
			let cause = if let Some(task_id) = scope.run_task_id {
				duty_event_repo::resolve_cause(&mut **access.tx, &tenant, task_id).await?
			} else {
				duty_event_repo::EventCause {
					cause_task_id: None,
					cause_duty_id: None,
					chain_depth: 0,
				}
			};
			duty_event_repo::upsert_delayed_event(
				&mut **access.tx,
				&tenant,
				node_name.as_str(),
				topic,
				&delay_key,
				event_id,
				payload,
				deliver_at,
				&cause,
				now,
			)
			.await?;
			Ok(())
		}
		.await;
		access.finish(res).await?;
		return Ok(EmitEventResultObject {
			event_id: ID(event_id.to_string()),
			delayed: true,
			deliver_at: Some(deliver_at.to_rfc3339()),
			receivers: 0,
		});
	}

	let mut wake_duties = Vec::new();
	let res: Result<usize> = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_USE).await?;
		let existing =
			duty_event_repo::count_by_event_id(&mut **access.tx, &tenant, event_id).await?;
		if existing > 0 {
			return Ok(existing);
		}
		let cause = if let Some(task_id) = scope.run_task_id {
			duty_event_repo::resolve_cause(&mut **access.tx, &tenant, task_id).await?
		} else {
			duty_event_repo::EventCause {
				cause_task_id: None,
				cause_duty_id: None,
				chain_depth: 0,
			}
		};
		let subscribers = duty_event_repo::topic_subscribers(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			topic,
		)
		.await?;
		let too_deep = cause.chain_depth > duty_events::MAX_CHAIN_DEPTH;
		let mut delivered = 0_usize;
		for sub in subscribers {
			if cause.cause_duty_id == Some(sub.duty_id) && !sub.allow_own_events {
				continue;
			}
			let Some(duty) = duty_repo::load(&mut **access.tx, &tenant, sub.duty_id, true).await?
			else {
				continue;
			};
			if duty_event_repo::has_event_id(&mut **access.tx, &tenant, duty.id, event_id).await? {
				delivered += 1;
				continue;
			}
			let row = DutyEvent {
				id: Uuid::now_v7(),
				duty_id: duty.id,
				trigger_id: sub.trigger_id,
				seq: 0,
				source: EventSource::Topic,
				topic: Some(topic.to_owned()),
				event_key: normalized_key.clone(),
				event_id,
				cause_task_id: cause.cause_task_id,
				cause_duty_id: cause.cause_duty_id,
				chain_depth: cause.chain_depth,
				redelivered_from: None,
				attempts: 0,
				next_retry_at: None,
				received_at: now,
				payload: payload.clone(),
				payload_visible: false,
				outcome: if too_deep {
					EventOutcome::Skipped
				} else {
					EventOutcome::Pending
				},
				reason: too_deep.then(|| aidash_domain::duties::skip::CHAIN_TOO_DEEP.to_owned()),
				task_id: None,
				router: None,
			};
			duty_event_repo::insert_event(
				&mut **access.tx,
				&tenant,
				duty.thread_id,
				&row,
				None,
				duty_event_repo::StorageCheck::Refuse,
			)
			.await?;
			delivered += 1;
			if !too_deep {
				wake_duties.push(duty.id);
			}
		}
		Ok(delivered)
	}
	.await;
	let receivers = access.finish(res).await?;
	if receivers == 0 {
		metrics::counter!("aidash_duty_unreceived_events_total", "source" => "topic").increment(1);
	} else {
		for duty_id in wake_duties {
			if let Err(error) =
				duty_event_service::process_duty(f, &tenant, duty_id, Utc::now()).await
			{
				tracing::warn!(
					%error,
					%duty_id,
					%event_id,
					"App API topic event delivery deferred; staying pending"
				);
			}
		}
		f.notify.notify_waiters();
	}
	Ok(EmitEventResultObject {
		event_id: ID(event_id.to_string()),
		delayed: false,
		deliver_at: None,
		receivers: i64::try_from(receivers).unwrap_or(i64::MAX),
	})
}

/// Resolves `cancelEvent(node, topic, key)`.
pub async fn cancel_event(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	topic: &str,
	key: &str,
) -> Result<CancelEventResultObject> {
	require_not_inline(scope, "cancelEvent")?;
	let topic = topic.trim();
	if topic.is_empty() || topic.len() > duty_events::MAX_TOPIC_BYTES {
		return Err(Error::Invalid(
			"cancelEvent requires a non-empty topic".into(),
		));
	}
	let normalized_key = duty_events::normalize_event_key(Some(key))?
		.ok_or_else(|| Error::Invalid("cancelEvent requires a non-empty key".into()))?;
	let node_name = NodeName::parse(node)?;
	require_node_allowed(scope, &node_name)?;
	let tenant = identity.tenant.clone();
	let mut access = open_app_access(&f.store, identity).await?;
	let res = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_USE).await?;
		duty_event_repo::cancel_delayed_event(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			topic,
			&normalized_key,
		)
		.await
	}
	.await;
	let cancelled = access.finish(res).await?;
	Ok(CancelEventResultObject { cancelled })
}

/// Resolves `generateWithModel`: one question, one answer, no tools, no history
/// (#1657 d17). Enforces `InlineScript` refusal, `DeclaredEffect::Model`, Node
/// Catalog approval (`model.infer`), Data Protection, Budget admission/charge,
/// `model_calls` recording with `Purpose::ScriptTool`, and JSON Schema validation.
pub async fn generate_with_model(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: GenerateWithModelInput,
) -> Result<GenerateWithModelResultObject> {
	require_declared_model(scope, &input.model)?;
	let node_name = NodeName::parse(&input.node)?;
	require_node_allowed(scope, &node_name)?;
	let model_ref = parse_entity_ref(&input.model, "model")?;

	let schema_validator = match &input.schema {
		Some(Json(schema)) => Some(
			jsonschema::validator_for(schema)
				.map_err(|error| Error::Invalid(format!("invalid output schema: {error}")))?,
		),
		None => None,
	};

	let max_output_tokens = match input.max_output_tokens {
		Some(n) if n > 0 => n as u32,
		Some(_) => {
			return Err(Error::Invalid(
				"max_output_tokens must be a positive integer".into(),
			));
		}
		None => DEFAULT_SCRIPT_MODEL_MAX_TOKENS,
	};

	let tenant = identity.tenant.clone();
	let subject = identity.subject.clone();
	let now = Utc::now();

	let request = ModelRequest {
		instructions: input.instructions.unwrap_or_default(),
		context: ModelContext::native_data(&input.input.0),
		tools: Vec::new(),
		max_output_tokens,
		response_format: input.schema.as_ref().map(|s| s.0.clone()),
		..Default::default()
	};

	let mut access = open_app_access(&f.store, identity).await?;
	let admitted = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_USE).await?;
		access.set_node(node_name.clone());

		let model_entry = catalog::entry(&mut access, &model_ref, "model.infer").await?;
		let model_config = ModelConfig::from_stored(model_entry.config)?;
		provider_credentials::check_task_route(
			&mut **access.tx,
			&f.store,
			&tenant,
			&subject,
			&model_config,
			None,
			false,
		)
		.await?;

		let charge = if let Some(run_id) = scope.run_id {
			budgets::charge_of(&mut **access.tx, run_id)
				.await?
				.unwrap_or_else(|| budgets::Charge {
					tenant: tenant.clone(),
					node: node_name.as_str().to_owned(),
					root_subject: subject.clone(),
					duty: scope.duty_id.unwrap_or_else(Uuid::nil),
				})
		} else {
			budgets::Charge {
				tenant: tenant.clone(),
				node: node_name.as_str().to_owned(),
				root_subject: subject.clone(),
				duty: scope.duty_id.unwrap_or_else(Uuid::nil),
			}
		};
		let (gate, _) = budgets::gate_for(&mut **access.tx, &charge, now).await?;
		budgets::admit(gate)?;

		let owner = match scope.run_id {
			Some(run_id) => Attribution::awake(&mut **access.tx, run_id)
				.await
				.unwrap_or_else(|_| {
					Attribution::node(tenant.clone(), node_name.as_str().to_owned())
				}),
			None => Attribution::node(tenant.clone(), node_name.as_str().to_owned()),
		};
		let attempt = start_auxiliary(
			&mut **access.tx,
			&owner,
			Auxiliary {
				deployment: &f.store.deployment,
				model: &model_ref,
				config: &model_config,
				request: &request,
				purpose: Purpose::ScriptTool,
				replay_key: input.retry_key.as_deref(),
				timeout: DEFAULT_SCRIPT_MODEL_TIMEOUT,
			},
			Uuid::new_v4(),
			&[],
		)
		.await?;
		Ok((model_config, charge, attempt))
	}
	.await;
	let (model_config, charge, attempt) = access.finish(admitted).await?;

	let provider = aidash_integrations::inference::provider(
		aidash_integrations::keyless::Clients {
			direct: f.client.clone(),
			permitted: f.store.provider_clients.permitted.clone(),
			public: f.store.provider_clients.public.clone(),
		},
		model_config,
		Arc::new(provider_credentials::AdmittedAccess {
			store: f.store.clone(),
		}),
		aidash_application::provider_access::Context {
			tenant: tenant.clone(),
			..Default::default()
		},
	)?;

	let result = tokio::time::timeout(
		DEFAULT_SCRIPT_MODEL_TIMEOUT,
		provider.infer(request, &NoProgress),
	)
	.await
	.unwrap_or_else(|_| {
		Err(aidash_application::Error::upstream(
			aidash_application::upstream::Service::ModelProvider,
			"infer",
			"Script tool model request timed out",
		))
	});

	let usage = app_model_calls::usage(&result);
	let settle_scope = TenancyScope::tenant(&tenant)?;
	f.store
		.control_pool
		.atomic(&settle_scope, async |tx| {
			if finish_auxiliary(tx, &attempt, &result).await?
				&& !matches!(usage, UsageOutcome::Rejected { .. })
			{
				budgets::record_charge(
					tx,
					&charge,
					reported(&usage)
						.and_then(|u| u.cost)
						.map(|cost| cost.nanocredits),
					Utc::now(),
				)
				.await?;
			}
			Ok(())
		})
		.await?;

	let response = result?;
	let structured_output = if let Some(validator) = schema_validator {
		let parsed: Value = serde_json::from_str(&response.text).map_err(|error| {
			Error::Unprocessable(format!(
				"model response is not valid JSON matching schema: {error}"
			))
		})?;
		if !validator.is_valid(&parsed) {
			let detail = validator
				.iter_errors(&parsed)
				.next()
				.map(|err| err.to_string())
				.unwrap_or_else(|| "schema validation failed".into());
			return Err(Error::Unprocessable(format!(
				"model response does not match schema: {detail}"
			)));
		}
		Some(Json(parsed))
	} else {
		None
	};

	Ok(GenerateWithModelResultObject {
		model_call_id: ID(attempt.call.to_string()),
		model: input.model,
		text: response.text,
		structured_output,
		input_tokens: i64::try_from(response.input_tokens).unwrap_or(i64::MAX),
		output_tokens: i64::try_from(response.output_tokens).unwrap_or(i64::MAX),
	})
}

async fn resolve_thread_for_agent_call(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope: &AppCallerScope,
	explicit_thread: Option<&ID>,
) -> Result<Uuid> {
	if let Some(raw) = explicit_thread {
		return Uuid::parse_str(raw.as_str())
			.map_err(|_| Error::Invalid("invalid thread_id UUID".into()));
	}
	if let Some(run_id) = scope.run_id {
		let thread_id: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("thread_id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(thread_id) = thread_id {
			return Ok(thread_id);
		}
	}
	Err(Error::Invalid(
		"startAgent/runAgent requires either an active Run context or an explicit thread_id".into(),
	))
}

async fn dispatch_script_agent(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: &ScriptAgentCallInput,
	require_event_key: bool,
) -> Result<(Uuid, Option<Uuid>, Option<String>)> {
	let target_name = match (&input.agent, &input.policy_id) {
		(Some(agent), None) => agent.as_str(),
		(None, Some(policy_id)) => policy_id.as_str(),
		_ => {
			return Err(Error::Invalid(
				"specify exactly one of 'agent' or 'policy_id'".into(),
			));
		}
	};
	require_declared_agent(scope, target_name)?;
	let node_name = NodeName::parse(&input.node)?;
	require_node_allowed(scope, &node_name)?;
	if let Some(Json(schema)) = &input.output_schema {
		jsonschema::validator_for(schema)
			.map_err(|error| Error::Invalid(format!("invalid output_schema: {error}")))?;
	}
	let event_key = if require_event_key {
		let key = input
			.event_key
			.as_deref()
			.and_then(|raw| {
				let trimmed = raw.trim();
				(!trimmed.is_empty() && !trimmed.contains('\0')).then_some(trimmed.to_owned())
			})
			.ok_or_else(|| {
				Error::Invalid(
					"startAgent requires a non-empty event_key for agent.completed".into(),
				)
			})?;
		Some(key)
	} else {
		input.event_key.clone()
	};

	let tenant = identity.tenant.clone();
	let mut access = open_app_access(&f.store, identity).await?;
	let res = async {
		let node_res = access.node_resource(&node_name).await?;
		access.require(&node_res, NODE_USE).await?;
		access.set_node(node_name.clone());

		let thread_id = resolve_thread_for_agent_call(
			&mut **access.tx,
			&tenant,
			scope,
			input.thread_id.as_ref(),
		)
		.await?;
		let mut requirements = serde_json::Map::new();
		requirements.insert("script_tool_child".into(), Value::Bool(true));
		requirements.insert("topology_participant".into(), Value::Bool(false));
		if let Some(Json(schema)) = &input.output_schema {
			requirements.insert("script_output_schema".into(), schema.clone());
		}
		if let Some(ref key) = event_key {
			requirements.insert("script_event_key".into(), Value::String(key.clone()));
		}
		if let Some(ref tool_ver) = scope.script_tool_version {
			requirements.insert("caller_script_tool".into(), Value::String(tool_ver.clone()));
		}

		// Create the child Task directly under the calling Thread without
		// modifying the Topology or registering any Topology Participant (#1657 d20).
		let task = aidash_application::threads::mutations::create_task(
			&mut crate::bootstrap::thread_mutations(&mut access, &f.store),
			thread_id,
			&aidash_domain::NewTask {
				task_model: None,
				title: input.title.clone(),
				description: input.prompt.clone(),
				goal: Some(input.prompt.clone()),
				requirements: Value::Object(requirements),
				dependencies: vec![],
				parent_id: scope.run_task_id,
			},
			input.idempotency_key.as_deref(),
		)
		.await?;

		let run_id = if let Some(agent_raw) = &input.agent {
			let agent_ref = parse_entity_ref(agent_raw, "agent")?;
			catalog::entry(&mut access, &agent_ref, "agent.execute").await?;
			crate::authorization::execution::delegate_in(f, &mut access, task.id, &agent_ref)
				.await?;
			let run = crate::apps::execution::capabilities::services::endpoints::run_of_task(
				&mut access,
				task.id,
			)
			.await?;
			Some(run.id)
		} else {
			let policy_id = input.policy_id.as_deref().expect("checked above");
			let reason = input
				.reason
				.as_deref()
				.filter(|r| !r.trim().is_empty())
				.unwrap_or("Script tool Generated Agent request");
			let draft: Option<Draft> = match &input.draft {
				Some(Json(raw)) => Some(serde_json::from_value(raw.clone()).map_err(|error| {
					Error::Invalid(format!("invalid generation draft: {error}"))
				})?),
				None => None,
			};
			// #1657 d19: explicitly refuse any Generation Policy requiring human approval.
			let assignment = assign_in_drafted_with_options(
				&mut crate::bootstrap::generation_assignment_scope(f, &mut access),
				task.id,
				policy_id,
				reason,
				&crate::bootstrap::registry_validation_for(&f.store),
				AssignmentOptions {
					members: None,
					draft: draft.as_ref(),
					require_no_approval: true,
				},
			)
			.await?;
			let _ = assignment;
			match crate::apps::execution::capabilities::services::endpoints::run_of_task(
				&mut access,
				task.id,
			)
			.await
			{
				Ok(run) => Some(run.id),
				Err(_) => None,
			}
		};

		Ok((task.id, run_id, event_key))
	}
	.await;
	access.finish(res).await
}

/// Resolves `startAgent`: returns immediately and arranges for `agent.completed`
/// to be emitted under `event_key` via [`complete_started_agent`] once the child
/// Task finishes (#1657 d18, d20, d21).
pub async fn start_agent(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: ScriptAgentCallInput,
) -> Result<ScriptAgentResultObject> {
	let (task_id, run_id, event_key) =
		dispatch_script_agent(f, identity, scope, &input, true).await?;
	Ok(ScriptAgentResultObject {
		task_id: ID(task_id.to_string()),
		run_id: run_id.map(|id| ID(id.to_string())),
		status: "started".to_owned(),
		event_topic: Some("agent.completed".to_owned()),
		event_key,
		output: None,
		output_text: None,
		topology_participant_added: false,
	})
}

/// Completion verification hook for a child Task started with `startAgent`:
/// verifies the final answer against `output_schema` and emits `agent.completed`
/// under the caller's chosen `event_key` only after validation passes (#1657 d18, d21).
pub async fn complete_started_agent(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	task_id: Uuid,
	event_key: &str,
	output_text: &str,
	output_schema: Option<&Value>,
) -> Result<CompletionCheck> {
	let check = verify_agent_completion_output(output_text, output_schema);
	if let CompletionCheck::Accepted(ref value) = check {
		emit_event(
			f,
			identity,
			scope,
			node,
			"agent.completed",
			json!({
				"task_id": task_id,
				"event_key": event_key,
				"output": value,
			}),
			Some(event_key),
			None,
		)
		.await?;
	}
	Ok(check)
}

/// Resolves `runAgent`: dispatches the child Agent Task (without adding a
/// Topology Participant), waits for completion, and validates the final answer
/// against `output_schema` (#1657 d18–d21).
pub async fn run_agent(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: ScriptAgentCallInput,
	timeout: Duration,
) -> Result<ScriptAgentResultObject> {
	let schema = input.output_schema.as_ref().map(|Json(v)| v.clone());
	let (task_id, run_id, event_key) =
		dispatch_script_agent(f, identity, scope, &input, false).await?;
	let tenant = identity.tenant.clone();
	let deadline = tokio::time::Instant::now() + timeout;

	loop {
		let read_scope = TenancyScope::tenant(&tenant)?;
		let row = f
			.store
			.pool
			.scoped(&read_scope, async |tx| {
				native::query(
					&Query::select()
						.columns(["status", "outcome", "outcome_reason"].map(Alias::new))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
						.and_where(Expr::col("id").eq(Expr::value(task_id)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await
			})
			.await?;
		let Some(row) = row else {
			return Err(Error::NotFound(format!("child task {task_id}")));
		};
		let status: String = row.try_get("status")?;
		match status.as_str() {
			"COMPLETED" => {
				let output_text: String = row
					.try_get::<Option<String>, _>("outcome")?
					.unwrap_or_default();
				return match verify_agent_completion_output(&output_text, schema.as_ref()) {
					CompletionCheck::Accepted(value) => Ok(ScriptAgentResultObject {
						task_id: ID(task_id.to_string()),
						run_id: run_id.map(|id| ID(id.to_string())),
						status: "completed".to_owned(),
						event_topic: None,
						event_key,
						output: Some(Json(value)),
						output_text: Some(output_text),
						topology_participant_added: false,
					}),
					CompletionCheck::Mismatch { feedback } => Err(Error::Unprocessable(feedback)),
				};
			}
			"FAILED" | "CANCELLED" | "ABANDONED" => {
				let reason: Option<String> = row.try_get("outcome_reason")?;
				return Err(Error::Unprocessable(format!(
					"child agent task {task_id} ended with status '{}'{}",
					status.to_ascii_lowercase(),
					reason
						.as_deref()
						.map(|r| format!(": {r}"))
						.unwrap_or_default()
				)));
			}
			_ => {}
		}
		if tokio::time::Instant::now() >= deadline {
			// Cancel the child Run when the caller's wait stops (#1657 d18).
			let cancel_scope = TenancyScope::tenant(&tenant)?;
			if let Some(run_id) = run_id {
				let _ = f
					.store
					.pool
					.atomic(&cancel_scope, async |tx| {
						native::query_scalar::<String>(
							&Query::select()
								.expr(Expr::cust(
									"set_config('aidash.input_ledger_worker', 'true', true)",
								))
								.to_string(PostgresQueryBuilder),
						)
						.scalar_one(&mut *tx)
						.await?;
						native::query(
							&Query::update()
								.table(Alias::new("task_executions"))
								.value_expr(Alias::new("control"), Expr::value("CANCELLED"))
								.value_expr(
									Alias::new("control_source"),
									Expr::value("script_agent_timeout"),
								)
								.value_expr(
									Alias::new("control_revision"),
									Expr::col("control_revision").add(Expr::value(1_i64)),
								)
								.value_expr(
									Alias::new("revision"),
									Expr::col("revision").add(Expr::value(1_i64)),
								)
								.value_expr(
									Alias::new("updated_at"),
									Expr::cust("CURRENT_TIMESTAMP"),
								)
								.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
								.and_where(Expr::col("id").eq(Expr::value(run_id)))
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut *tx)
						.await?;
						Ok(())
					})
					.await;
			}
			return Err(Error::Unavailable(format!(
				"runAgent timed out after {}s waiting for task {task_id}",
				timeout.as_secs()
			)));
		}
		tokio::time::sleep(AGENT_WAIT_POLL_INTERVAL).await;
	}
}

/// Resolves `writeLog`: records a structured log line on the active Script tool
/// invocation and emits a matching `tracing` event (#1657 d14).
pub async fn write_log(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: WriteLogInput,
) -> Result<WriteLogResultObject> {
	let level = input.level.trim().to_ascii_lowercase();
	if !matches!(level.as_str(), "debug" | "info" | "warn" | "error") {
		return Err(Error::Invalid(format!(
			"unsupported log level '{level}'; expected debug, info, warn, or error"
		)));
	}
	if input.message.is_empty()
		|| input.message.len() > MAX_LOG_MESSAGE_BYTES
		|| input.message.contains('\0')
	{
		return Err(Error::Invalid(format!(
			"log message must be 1..={MAX_LOG_MESSAGE_BYTES} bytes without NUL"
		)));
	}
	let now = Utc::now();
	let tenant = identity.tenant.clone();
	let entry = json!({
		"ts": now.to_rfc3339(),
		"level": level,
		"message": input.message,
		"fields": input.fields.as_ref().map(|Json(v)| v.clone()).unwrap_or_else(|| json!({})),
	});
	match level.as_str() {
		"debug" => tracing::debug!(
			%tenant,
			run_id = ?scope.run_id,
			tool = ?scope.script_tool_version,
			message = %input.message,
			"script tool log"
		),
		"warn" => tracing::warn!(
			%tenant,
			run_id = ?scope.run_id,
			tool = ?scope.script_tool_version,
			message = %input.message,
			"script tool log"
		),
		"error" => tracing::error!(
			%tenant,
			run_id = ?scope.run_id,
			tool = ?scope.script_tool_version,
			message = %input.message,
			"script tool log"
		),
		_ => tracing::info!(
			%tenant,
			run_id = ?scope.run_id,
			tool = ?scope.script_tool_version,
			message = %input.message,
			"script tool log"
		),
	}
	if let Some(raw_id) = input.invocation_id {
		let invocation_id = Uuid::parse_str(raw_id.as_str())
			.map_err(|_| Error::Invalid("invalid invocation_id UUID".into()))?;
		let tx_scope = TenancyScope::tenant(&tenant)?;
		f.store
			.pool
			.atomic(&tx_scope, async |tx| {
				append_log(&mut *tx, &tenant, invocation_id, entry).await
			})
			.await?;
	}
	Ok(WriteLogResultObject {
		recorded: true,
		timestamp: now.to_rfc3339(),
	})
}
