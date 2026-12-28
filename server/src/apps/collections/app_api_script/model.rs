//! `generateWithModel`: one question, one answer, no tools and no history
//! (#1657 d17).
use super::{UNDECLARED, audited, node_of, refuse_inline, request_key};
use crate::apps::collections::repository::request_keys::{self, Claim, RequestKey};
use crate::apps::collections::service::open_app_access;
use crate::apps::execution::repositories::model_calls::{
	Attempt, Attribution, Auxiliary, finish_auxiliary, is_open, reported, start_auxiliary,
};
use crate::apps::execution::repositories::tools::script::completion::answer;
use crate::apps::identity::repositories::{budgets, provider_credentials};
use crate::apps::registry::repositories::script_tools::hold_running;
use crate::authorization::{catalog, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::ports::NoProgress;
use aidash_application::provider_access::MaintenancePurpose;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::app_api::AppCallerScope;
use aidash_domain::identity::tenant_administration::NODE_USE;
use aidash_domain::model::ModelConfig;
use aidash_domain::model_call::Purpose;
use aidash_domain::provider::{ModelContext, ModelRequest, ModelResponse, usage::UsageOutcome};
use aidash_domain::registry::EntityRef;
use async_graphql::{ID, InputObject, Json, SimpleObject};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
	/// Asks once: a repeat gets the first answer, or asks again when the first
	/// request ended without one. Another request under the same key is refused.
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

/// What the first request under a `retry_key` left for its repeats.
#[derive(Serialize, Deserialize)]
struct Asked {
	call: Uuid,
	attempt: Uuid,
	model: String,
	answer: Option<Answer>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
	text: String,
	input_tokens: u64,
	output_tokens: u64,
}

impl From<&ModelResponse> for Answer {
	fn from(response: &ModelResponse) -> Self {
		Self {
			text: response.text.clone(),
			input_tokens: response.input_tokens,
			output_tokens: response.output_tokens,
		}
	}
}

/// One admitted model request awaiting dispatch.
struct AskRequest {
	model: String,
	config: ModelConfig,
	access: aidash_application::provider_access::Context,
	charge: budgets::Charge,
	attempt: Attempt,
}

/// What admission found: an answer given before, or a question to ask.
enum Admitted {
	Answered(Uuid, String, Answer),
	Ask(Box<AskRequest>),
}

/// The envelope providers take an output schema in.
fn response_format(schema: &Value) -> Value {
	json!({ "type": "json_schema", "json_schema": { "name": "script_output", "schema": schema } })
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
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	input: GenerateWithModelInput,
) -> Result<GenerateWithModelResultObject> {
	let declared = require_declared(scope, &input.model);
	audited(
		outside,
		f,
		identity,
		scope,
		("model", &input.node),
		declared,
	)
	.await?;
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
	let once = input
		.retry_key
		.as_deref()
		.map(|key| {
			request_key(
				"model",
				scope,
				identity,
				&[node.as_str()],
				key,
				&json!({
					"model": input.model,
					"instructions": input.instructions,
					"input": input.input.0,
					"schema": schema,
					"max_output_tokens": max_output_tokens,
				}),
			)
		})
		.transpose()?;
	let request = ModelRequest {
		instructions: input.instructions.unwrap_or_default(),
		context: ModelContext::native_data(&input.input.0),
		tools: Vec::new(),
		max_output_tokens: Some(max_output_tokens),
		response_format: schema.as_ref().map(response_format),
		..Default::default()
	};
	let tenant = &identity.tenant;
	crate::http::waiting::admit(tenant)?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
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
		let mut prior = vec![];
		if let Some(once) = &once
			&& let Claim::Repeated(Some(first)) =
				request_keys::claim(&mut **access.tx, tenant, node.as_str(), once).await?
		{
			let first: Asked = serde_json::from_value(first)?;
			if let Some(answer) = first.answer {
				return Ok(Admitted::Answered(first.call, first.model, answer));
			}
			if is_open(&mut **access.tx, tenant, first.call).await? {
				return Err(Error::Conflict(
					"the first request with this retry_key is still being answered".into(),
				));
			}
			prior.push(first.attempt);
		}
		// A Plan Connection serves only a Run's own inference (ADR 0041).
		if config.plan_connection.is_some() {
			return Err(Error::Refused(
				"a personal Plan Connection answers only an Agent's own Run; name a model the Tenant provides"
					.into(),
			));
		}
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
		// The question is sent with this credential or not at all.
		let provider_credential_id = match &config.provider_credential {
			Some(provider) => Some(
				provider_credentials::bound_credential_id(&mut **access.tx, tenant, provider)
					.await?,
			),
			None => None,
		};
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
			&prior,
		)
		.await?;
		let model = format!("{}@{}", model.id, model.version);
		if let Some(once) = &once {
			let asked = Asked {
				call: attempt.call,
				attempt: attempt.id,
				model: model.clone(),
				answer: None,
			};
			request_keys::keep(
				&mut **access.tx,
				tenant,
				once.id,
				serde_json::to_value(asked)?,
			)
			.await?;
		}
		Ok(Admitted::Ask(Box::new(AskRequest {
			model,
			config,
			access: aidash_application::provider_access::Context {
				tenant: tenant.clone(),
				maintenance: Some(MaintenancePurpose::ScriptTool),
				asked_by: scope.run_id,
				provider_credential_id,
				..Default::default()
			},
			charge,
			attempt,
		})))
	}
	.await;
	let (model, config, provider, charge, attempt) = match access.finish(admitted).await? {
		Admitted::Answered(call, model, answer) => {
			return result(call, model, answer, schema.as_ref());
		}
		Admitted::Ask(ask) => {
			let AskRequest {
				model,
				config,
				access,
				charge,
				attempt,
			} = *ask;
			(model, config, access, charge, attempt)
		}
	};
	let call = attempt.call;
	// The answer is paid for even when the caller hangs up, so asking and
	// charging do not end with the request.
	let f = f.clone();
	let response = tokio::spawn(async move {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async move |outside| {
				ask(
					outside,
					f,
					(config, provider),
					request,
					(attempt, once),
					charge,
				)
				.await
			},
		))
		.await
	})
	.await
	.map_err(|error| Error::Internal(format!("the model request stopped: {error}")))??;
	result(call, model, Answer::from(&response), schema.as_ref())
}

fn result(
	call: Uuid,
	model: String,
	given: Answer,
	schema: Option<&Value>,
) -> Result<GenerateWithModelResultObject> {
	let structured_output = schema
		.map(|schema| answer(&given.text, Some(schema)).map_err(Error::Unprocessable))
		.transpose()?
		.map(Json);
	Ok(GenerateWithModelResultObject {
		model_call_id: call.into(),
		model,
		text: given.text,
		structured_output,
		input_tokens: i64::try_from(given.input_tokens).unwrap_or(i64::MAX),
		output_tokens: i64::try_from(given.output_tokens).unwrap_or(i64::MAX),
	})
}

/// Asks the model, then records the answer, its usage and what the Budget pays.
async fn ask(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	(config, access): (ModelConfig, aidash_application::provider_access::Context),
	request: ModelRequest,
	(attempt, once): (Attempt, Option<RequestKey>),
	charge: budgets::Charge,
) -> Result<ModelResponse> {
	let tenant = access.tenant.clone();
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
		access,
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
			if let (Some(once), Ok(response)) = (&once, &result) {
				let kept = request_keys::kept(tx, &tenant, once.id).await?;
				let asked = kept.map(serde_json::from_value::<Asked>).transpose()?;
				// A later attempt may have taken this one's place.
				if let Some(asked) = asked.filter(|asked| asked.attempt == attempt.id) {
					let answered = Asked {
						answer: Some(response.into()),
						..asked
					};
					let answered = serde_json::to_value(answered)?;
					request_keys::keep(tx, &tenant, once.id, answered).await?;
				}
			}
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

#[cfg(test)]
mod tests {
	use super::*;

	/// Both provider protocols send the caller's schema, and neither the bare
	/// schema, which the one passes on and the other refuses.
	#[test]
	fn an_output_schema_reaches_the_provider_in_its_envelope() {
		let schema = json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } });
		let format = response_format(&schema);
		assert_eq!(format["type"], "json_schema");
		assert_eq!(format["json_schema"]["schema"], schema);
		assert!(format["json_schema"]["name"].is_string());
	}
}
