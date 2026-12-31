//! Who answers in the Tenant Configurator, and who pays for it (ADR 0292).
//!
//! Nobody picks an engine. The model that an operator set comes first, since then the operator
//! pays. Without one, the accounts that the Tenant has connected follow in a fixed order, each with
//! the best model that it can use. The variants of [`EnginePayer`] are in that order.
use super::TurnPayer;
use crate::{
	Error,
	registry::{
		INFERENCE, Payer, Subscription, configurator_takes_keys, definition, inference_provider,
	},
	tenants::TenantState,
};
use aidash_domain::{
	AgentEngine, ConnectionWorkspaceScope,
	model::{CacheMode, ModelConfig},
	plan_connections::{Failure, Unsupported},
	provider_credentials::Provider,
	workspace_secrets::endpoint_host,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The models of each maker that the Configurator uses, the best first, with what people call them.
const CLAUDE: &[(&str, &str)] = &[
	("claude-opus-5-6", "Claude Opus 5.6"),
	("claude-opus-5-5", "Claude Opus 5.5"),
];
const GEMINI: &[(&str, &str)] = &[("gemini-4-neon", "Gemini 4 Neon")];
const GPT: &[(&str, &str)] = &[
	("gpt-6.3-astra", "GPT-6.3 Astra"),
	("gpt-6.2-sol", "GPT-6.2 Sol"),
];
const OPENROUTER: &[(&str, &str)] = &[
	("anthropic/claude-opus-5.6", "Claude Opus 5.6"),
	("google/gemini-4-neon", "Gemini 4 Neon"),
	("openai/gpt-6.3-astra", "GPT-6.3 Astra"),
];

/// Who pays for an answer. Each one is asked before those after it.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorPayer")]
pub enum EnginePayer {
	/// The operator of the deployment, for the model that they set for this Tenant.
	Deployment,
	/// Whoever pays for the Model that an administrator of the Tenant set.
	Tenant,
	/// The ChatGPT plan of the person whose Personal Tenant this is.
	ChatgptPlan,
	/// An API key of the Tenant, at the maker of the model.
	Anthropic,
	Google,
	Openai,
	/// The OpenRouter account of the Tenant.
	Openrouter,
}

impl EnginePayer {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Deployment => "deployment",
			Self::Tenant => "tenant",
			Self::ChatgptPlan => "chatgpt_plan",
			Self::Anthropic => "anthropic",
			Self::Google => "google",
			Self::Openai => "openai",
			Self::Openrouter => "openrouter",
		}
	}

	fn words(self) -> &'static str {
		match self {
			Self::Deployment => "the operator of this deployment",
			Self::Tenant => "the Model that an administrator set",
			Self::ChatgptPlan => "the ChatGPT plan",
			Self::Anthropic => "the Anthropic API key",
			Self::Google => "the Google API key",
			Self::Openai => "the OpenAI API key",
			Self::Openrouter => "the OpenRouter account",
		}
	}
}

impl std::fmt::Display for EnginePayer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.words())
	}
}

/// The model that answers, and who pays for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConfiguratorEngine")]
pub struct Engine {
	/// What people call the model.
	pub label: String,
	pub payer: EnginePayer,
}

/// Why whoever paid until now does not any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorPayerLoss")]
pub enum PayerLoss {
	/// The plan, the balance or the rate of the account is used up for now.
	UsageLimit,
	/// The key or the sign-in is gone, or no longer taken.
	Disconnected,
	/// The provider does not do this for that account.
	Refused,
	/// The provider did not answer.
	Unavailable,
}

impl PayerLoss {
	pub(super) fn of(error: &Error) -> Self {
		match error {
			Error::Plan(Failure::UsageLimit)
			| Error::ProviderRejected {
				status: 402 | 429, ..
			} => Self::UsageLimit,
			Error::Plan(Failure::NeedsReconnection | Failure::NotConnected)
			| Error::ProviderUnbound { .. }
			| Error::ProviderRejected { status: 401, .. } => Self::Disconnected,
			Error::Plan(Failure::Unavailable(_)) => Self::Unavailable,
			Error::Plan(_) | Error::ProviderRejected { .. } => Self::Refused,
			_ if error
				.provider_throttle()
				.is_some_and(|throttle| throttle.status == 429) =>
			{
				Self::UsageLimit
			}
			_ => Self::Unavailable,
		}
	}
}

/// Whether the account behind the engine cannot use this model, though maybe an earlier one.
pub(super) fn refuses_the_model(error: &Error) -> bool {
	matches!(
		error,
		Error::ProviderRejected {
			status: 400 | 403 | 404,
			..
		} | Error::Plan(Failure::Ineligible | Failure::Unsupported(Unsupported::Model))
	)
}

/// Whether another engine could still answer after `error`. What is wrong with the turn itself, or
/// with the rights of its person, stays wrong.
pub(super) fn is_of_the_engine(error: &Error) -> bool {
	matches!(
		error,
		Error::Plan(_)
			| Error::ProviderUnbound { .. }
			| Error::ProviderRejected { .. }
			| Error::ProviderRouteUnavailable { .. }
			| Error::DataProtectionRoute { .. }
			| Error::InferenceStalled
			| Error::Upstream(_)
			| Error::Port(_)
	)
}

#[derive(Debug, Clone)]
pub(super) struct EngineModel {
	pub(super) label: String,
	pub(super) definition: ModelConfig,
}

/// Somebody who could pay now, with the models to try there.
pub(super) struct Candidate {
	pub(super) payer: EnginePayer,
	pub(super) pays: TurnPayer,
	/// Never empty.
	pub(super) models: Vec<EngineModel>,
}

impl Candidate {
	/// The model at `index`, or the last one before it.
	pub(super) fn model(&self, index: usize) -> &EngineModel {
		&self.models[index.min(self.models.len() - 1)]
	}

	pub(super) fn engine(&self, index: usize) -> Engine {
		Engine {
			label: self.model(index).label.clone(),
			payer: self.payer,
		}
	}
}

fn table(provider: Provider, models: &[(&str, &str)]) -> Vec<EngineModel> {
	models
		.iter()
		.filter_map(|(slug, label)| {
			let mut definition = definition(provider, slug).ok()?;
			if provider == Provider::Openrouter && slug.starts_with("anthropic/") {
				// Each step of a turn sends the ones before it again.
				definition.cache_mode = Some(CacheMode::Explicit);
			}
			Some(EngineModel {
				label: (*label).to_owned(),
				definition,
			})
		})
		.collect()
}

/// Whoever can pay for an answer now, in the order in which they are asked.
pub(super) fn candidates(state: &TenantState) -> Vec<Candidate> {
	let registry = &state.registry;
	let operator = registry.operator.deployment.as_ref().and_then(|lent| {
		Some(Candidate {
			payer: EnginePayer::Deployment,
			pays: TurnPayer::Deployment,
			models: vec![EngineModel {
				label: lent.label.clone(),
				definition: lent.definition().ok()?,
			}],
		})
	});
	let plan = (registry.subscriptions.contains(&Subscription::ChatgptPlan)
		&& state.tenant.require_personal_account().is_ok())
	.then(|| Candidate {
		payer: EnginePayer::ChatgptPlan,
		pays: TurnPayer::Subscription(Subscription::ChatgptPlan),
		models: table(Provider::Chatgpt, GPT),
	});
	let keys = [
		(EnginePayer::Anthropic, Provider::Anthropic, CLAUDE),
		(EnginePayer::Google, Provider::Google, GEMINI),
		(EnginePayer::Openai, Provider::Openai, GPT),
		(EnginePayer::Openrouter, Provider::Openrouter, OPENROUTER),
	]
	.into_iter()
	.filter_map(|(payer, provider, models)| {
		Some(Candidate {
			payer,
			pays: connected(state, provider)?,
			models: table(provider, models),
		})
	});
	operator
		.into_iter()
		.chain(of_the_tenant(state))
		.chain(plan)
		.chain(keys)
		.filter(|candidate| {
			configurator_takes_keys(state.offering)
				|| !matches!(candidate.pays, TurnPayer::Connection { .. })
		})
		.collect()
}

fn of_the_tenant(state: &TenantState) -> Option<Candidate> {
	let registry = &state.registry;
	let model = registry.model(registry.operator.tenant?).ok()?;
	let engine = AgentEngine::InternalModel { model_id: model.id };
	let pays = match registry
		.admit_engine(&state.tenant, state.offering, None, &engine)
		.ok()?
	{
		Payer::Connection {
			connection,
			destination,
		} => TurnPayer::Connection {
			id: connection.id(),
			destination,
		},
		Payer::Subscription(subscription) => TurnPayer::Subscription(subscription),
		Payer::Nobody => TurnPayer::Nobody,
	};
	Some(Candidate {
		payer: EnginePayer::Tenant,
		pays,
		models: vec![EngineModel {
			label: model.name.clone(),
			definition: model.definition.clone(),
		}],
	})
}

/// The oldest Connection whose key pays for calls at `provider`. A key that is only for some
/// Workspaces is not for the Configurator, which is in none.
fn connected(state: &TenantState, provider: Provider) -> Option<TurnPayer> {
	let destination = endpoint_host(provider.base_url()).ok()?;
	state
		.registry
		.connections
		.values()
		.filter(|connection| {
			connection.is_active()
				&& inference_provider(&connection.provider) == Some(provider)
				&& connection.scope.workspace_scope == ConnectionWorkspaceScope::AllWorkspaces
				&& connection.scope.allows(INFERENCE, &destination).is_ok()
		})
		.min_by_key(|connection| (connection.created_at, connection.id()))
		.map(|connection| TurnPayer::Connection {
			id: connection.id(),
			destination: destination.clone(),
		})
}
