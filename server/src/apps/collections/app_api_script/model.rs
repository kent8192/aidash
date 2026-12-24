//! `generateWithModel`: one question, one answer, no tools and no history
//! (#1657 d17).
use super::{UNDECLARED, audited, node_of, refuse_inline};
use crate::apps::collections::service::open_app_access;
use crate::apps::execution::repositories::model_calls::{
	Attempt, Attribution, Auxiliary, finish_auxiliary, reported, start_auxiliary,
};
use crate::apps::execution::repositories::tools::script::completion::answer;
use crate::apps::identity::repositories::{budgets, provider_credentials};
use crate::apps::registry::repositories::script_tools::hold_running;
use crate::authorization::{catalog, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::ports::NoProgress;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::AppCallerScope;
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::model::ModelConfig;
use aidash_domain::model_call::Purpose;
use aidash_domain::provider::{ModelContext, ModelRequest, ModelResponse, usage::UsageOutcome};
use aidash_domain::registry::EntityRef;
use async_graphql::{ID, InputObject, Json, SimpleObject};
use chrono::Utc;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 4096;

/// GraphQL input for `generateWithModel`.
#[derive(Debug, Clone, InputObject)]
pub struct GenerateWithModelInput {
	pub node: String,
	/// `<id>` or `<id>@<version>`. An ID alone means the newest version the
	/// Node approves. There is no default model.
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
	/// The exact version that answered.
	pub model: String,
	pub text: String,
	pub structured_output: Option<Json<Value>>,
	pub input_tokens: i64,
	pub output_tokens: i64,
}

pub(super) fn require_declared(scope: &AppCallerScope, model: &str) -> Result<()> {
	refuse_inline(scope, "ask a model")?;
	if scope
		.declared_effects
		.as_ref()
		.is_some_and(|effects| !effects.allows_model(model))
	{
		return Err(UNDECLARED);
	}
	Ok(())
}

/// Resolves `generateWithModel(input)`.
pub async fn generate_with_model(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: GenerateWithModelInput,
) -> Result<GenerateWithModelResultObject> {
	let declared = require_declared(scope, &input.model);
	audited(f, identity, scope, ("model", &input.node), declared).await?;
	let node = node_of(scope, &input.node)?;
	let named = EntityRef::parse_short(&input.model)
		.ok_or_else(|| Error::Invalid("model must be '<id>' or '<id>@<version>'".into()))?;
	let schema = input.schema.map(|Json(schema)| schema);
	if let Some(schema) = &schema {
		jsonschema::validator_for(schema)
			.map_err(|error| Error::Invalid(format!("invalid output schema: {error}")))?;
	}
	let max_output_tokens = match input.max_output_tokens {
		None => DEFAULT_MAX_OUTPUT_TOKENS,
		Some(tokens) => u32::try_from(tokens)
			.ok()
			.filter(|tokens| *tokens > 0)
			.ok_or_else(|| Error::Invalid("max_output_tokens must be a positive integer".into()))?,
	};
	let request = ModelRequest {
		instructions: input.instructions.unwrap_or_default(),
		context: ModelContext::native_data(&input.input.0),
		tools: Vec::new(),
		max_output_tokens: Some(max_output_tokens),
		response_format: schema.clone(),
		..Default::default()
	};
	let tenant = &identity.tenant;
	crate::http::waiting::admit(tenant)?;
	let mut access = open_app_access(&f.store, identity, scope).await?;
	let admitted = async {
		let resource = access.node_resource(&node).await?;
		access.require(&resource, NODE_USE).await?;
		access.set_node(node.clone());
		if let Some(invocation) = scope.invocation_id {
			hold_running(&mut **access.tx, tenant, invocation).await?;
		}
		let entry = catalog::resolve(&mut access, &named, "model", "model.infer").await?;
		let model = EntityRef::from(&entry);
		let config = ModelConfig::from_stored(entry.config)?;
		provider_credentials::check_task_route(
			&mut **access.tx,
			&f.store,
			tenant,
			&identity.subject,
			&config,
			None,
			false,
		)
		.await?;
		let (charge, owner) =
			match scope.run_id {
				Some(run) => (
					budgets::charge_of(&mut **access.tx, run).await?.ok_or(
						Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
					)?,
					Attribution::for_run(&mut **access.tx, run).await?,
				),
				None => (
					budgets::Charge {
						tenant: tenant.clone(),
						node: node.as_str().to_owned(),
						root_subject: identity.subject.clone(),
						duty: budgets::NO_DUTY,
					},
					Attribution::node(tenant.clone(), node.as_str().to_owned()),
				),
			};
		let (gate, _) = budgets::gate_for(&mut **access.tx, &charge, Utc::now()).await?;
		budgets::admit(gate)?;
		let attempt = start_auxiliary(
			&mut **access.tx,
			&owner,
			Auxiliary {
				deployment: &f.store.deployment,
				model: &model,
				config: &config,
				request: &request,
				purpose: Purpose::ScriptTool,
				replay_key: input.retry_key.as_deref(),
				timeout: TIMEOUT,
			},
			Uuid::new_v4(),
			&[],
		)
		.await?;
		Ok((model, config, charge, attempt))
	}
	.await;
	let (model, config, charge, attempt) = access.finish(admitted).await?;
	let call = attempt.call;
	// The answer is paid for even when the caller hangs up, so asking and
	// charging do not end with the request.
	let (f, tenant) = (f.clone(), tenant.clone());
	let response = tokio::spawn(crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			ask(outside, f, tenant, config, request, attempt, charge).await
		}),
	))
	.await
	.map_err(|error| Error::Internal(format!("the model request stopped: {error}")))??;
	let structured_output = schema
		.map(|schema| answer(&response.text, Some(&schema)).map_err(Error::Unprocessable))
		.transpose()?
		.map(Json);
	Ok(GenerateWithModelResultObject {
		model_call_id: call.into(),
		model: format!("{}@{}", model.id, model.version),
		text: response.text,
		structured_output,
		input_tokens: i64::try_from(response.input_tokens).unwrap_or(i64::MAX),
		output_tokens: i64::try_from(response.output_tokens).unwrap_or(i64::MAX),
	})
}

/// Asks the model, then records the answer's usage and charges the Budget.
async fn ask(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	tenant: String,
	config: ModelConfig,
	request: ModelRequest,
	attempt: Attempt,
	charge: budgets::Charge,
) -> Result<ModelResponse> {
	let provider = aidash_integrations::inference::provider(
		aidash_integrations::keyless::Clients {
			direct: f.client.clone(),
			permitted: f.store.provider_clients.permitted.clone(),
			public: f.store.provider_clients.public.clone(),
		},
		config,
		Arc::new(provider_credentials::AdmittedAccess {
			store: f.store.clone(),
		}),
		aidash_application::provider_access::Context {
			tenant: tenant.clone(),
			..Default::default()
		},
	);
	let result = match provider {
		Ok(provider) => outside
			.deadline(TIMEOUT)
			.run(provider.infer(outside, request, &NoProgress))
			.await
			.unwrap_or_else(|_| {
				Err(aidash_application::Error::upstream(
					aidash_application::upstream::Service::ModelProvider,
					"infer",
					"Script tool model request timed out",
				))
			}),
		Err(error) => Err(error),
	};
	let usage = aidash_application::model_calls::usage(&result);
	f.store
		.control_pool
		.atomic_with(outside, &TenancyScope::tenant(&tenant)?, async |tx| {
			if finish_auxiliary(tx, &attempt, &result).await?
				&& !matches!(usage, UsageOutcome::Rejected { .. })
			{
				budgets::record_charge(
					tx,
					&charge,
					reported(&usage)
						.and_then(|usage| usage.cost)
						.map(|cost| cost.nanocredits),
					Utc::now(),
				)
				.await?;
			}
			Ok(())
		})
		.await?;
	Ok(result?)
}
