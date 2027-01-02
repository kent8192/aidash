//! Model configuration and accepted media-route invariants.
use crate::{
	Error, Result,
	projection::{PromptCache, PromptCacheTtl},
	provider::cache::{CacheResolution, ResolvedCacheTtl},
	provider_credentials::Provider,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Streaming applies to model configs that do not choose explicitly.
pub const STREAMING_DEFAULT: bool = true;
/// Default ordinary-inference compaction ceiling in tokens when
/// `compaction_threshold` is omitted (ADR 0125).
pub const AUTOMATIC_COMPACTION_THRESHOLD: usize = 400_000;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
	/// `openrouter`, `anthropic`, `google` or `openai` for a Provider Credential,
	/// `chatgpt` for a Plan Connection, or `openai_compatible` for a Keyless endpoint, which receives only Chat
	/// Completions fields and nothing that only OpenRouter understands (#1169).
	pub provider: String,
	pub model_id: String,
	pub endpoint: String,
	/// The Provider Catalog entry whose Workspace Provider Credential authenticates
	/// calls (ADR 0006). Without it the endpoint is called without a key; model
	/// configurations never name an environment key.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider_credential: Option<String>,
	/// The Provider Catalog entry served by the Plan Connection of the subject
	/// at the root of each Run's delegation chain (ADR 0007). A model names at
	/// most one of `provider_credential` and `plan_connection`, and neither
	/// ever falls back to the other.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub plan_connection: Option<String>,
	/// The provider API this route speaks (ADR 0103). Registration writes
	/// [`Self::default_wire_api`] into a new definition that names none; a
	/// stored definition that omits it keeps its bytes and means `chat`.
	/// `responses` is accepted only for an OpenRouter model served by a Provider
	/// Credential; Plan Connections already use the Responses API and Keyless
	/// endpoints never do.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wire_api: Option<WireApi>,
	/// Total inference request timeout in seconds, including the response body.
	/// Omitted or null values use 900 seconds; configured values must be positive.
	/// BYOK configurations are capped at the broker's 3600-second deadline.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_timeout_secs: Option<u32>,
	/// Stream the provider response and publish Inference Progress. Omitted
	/// values use the release default; `false` keeps the non-streamed path.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub streaming: Option<bool>,
	/// Longest silence, in seconds, in a streamed response. Provider comments
	/// count as liveness before the first text, reasoning or tool-call output;
	/// afterward only data counts. The request timeout bounds both phases.
	/// Omitted values use 120 seconds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stream_stall_timeout_secs: Option<u32>,
	#[serde(default)]
	pub reasoning_effort: Option<ReasoningEffort>,
	/// Record the provider's reasoning with each Model Turn and resend it on
	/// every later request of a Native Run (#942). Omitted means `true` and is
	/// not serialized, so existing model definitions keep their bytes; `false`
	/// turns a route off without code changes. A Run's model version is
	/// immutable, so the choice holds for the whole Run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reasoning_passback: Option<bool>,
	/// Planning reference. Only the provider can reject an oversized input.
	pub context_window: usize,
	/// Compaction Threshold for ordinary Run inference (ADR 0125). Omitted
	/// means Automatic (`min(400_000, context_window)`), `"maximum"` means the
	/// entire `context_window`, and a positive integer sets a custom trigger up
	/// to `context_window`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub compaction_threshold: Option<CompactionThreshold>,
	/// Maximum completion size supported by the provider.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider_max_output_tokens: Option<u32>,
	pub modalities: Vec<String>,
	/// Maximum images accepted in one request. Omitted when the route has no declared cap.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_images_per_request: Option<u32>,
	/// Administrator-approved evidence for exact OpenRouter route tags. The
	/// catalog and ZDR APIs are checked again before every media inference.
	#[serde(default)]
	pub media_routes: Vec<MediaRouteEvidence>,
	/// Administrator-approved evidence pinning every inference to one exact
	/// OpenRouter endpoint tag. Requested routing is never a reported identity.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub provider_route: Option<ProviderRouteEvidence>,
	pub cost: Value,
	/// How the provider route caches prompt prefixes (ADR 0019). Omitted means
	/// `none` and is not serialized, so existing model definitions keep bytes.
	/// Runs send cache breakpoints only on `explicit`, unless the Agent turns
	/// them off.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_mode: Option<CacheMode>,
	/// Optional vendor family identifier declared on Keyless (`openai_compatible`)
	/// model definitions (ADR 0270). Omitted when absent so stored digests stay
	/// unchanged.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model_family: Option<String>,
}

/// Canonical vendor family identifier used for cross-model Goal judgment
/// separation (ADR 0270).
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct ModelFamily(String);

impl ModelFamily {
	pub fn parse(raw: &str) -> Result<Self> {
		let trimmed = raw.trim();
		if trimmed != raw
			|| trimmed.is_empty()
			|| trimmed.len() > 64
			|| !trimmed
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
		{
			return Err(Error::Invalid(
				"model_family must be 1 to 64 lowercase ASCII letters, digits, hyphens, or underscores"
					.into(),
			));
		}
		Ok(Self(normalize_vendor_family(trimmed)))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Display for ModelFamily {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl AsRef<str> for ModelFamily {
	fn as_ref(&self) -> &str {
		&self.0
	}
}

impl std::ops::Deref for ModelFamily {
	type Target = str;
	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl TryFrom<String> for ModelFamily {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(&value)
	}
}

impl From<ModelFamily> for String {
	fn from(value: ModelFamily) -> Self {
		value.0
	}
}

fn normalize_vendor_family(raw: &str) -> String {
	let lower = raw.trim().to_ascii_lowercase();
	match lower.as_str() {
		"anthropic" => "anthropic".into(),
		"openai" => "openai".into(),
		"google" => "google".into(),
		"deepseek" => "deepseek".into(),
		"qwen" => "qwen".into(),
		"meta" | "meta-llama" => "meta".into(),
		"mistral" | "mistralai" => "mistral".into(),
		"x-ai" | "xai" => "xai".into(),
		"cohere" => "cohere".into(),
		_ => lower,
	}
}

/// The provider API a model route speaks. The transport never switches
/// implicitly, so a Run's prompt prefix and digests do not
/// change mid-Run (ADR 0103).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireApi {
	/// OpenRouter's Chat Completions API, the behavior when omitted.
	Chat,
	/// OpenRouter's Responses API. Plan Connections already use it.
	Responses,
}

/// Configured Compaction Threshold for ordinary Run inference (ADR 0125).
/// Omitting the field selects Automatic (`min(400_000, context_window)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "CompactionThresholdWire", into = "CompactionThresholdWire")]
#[schemars(with = "CompactionThresholdWire")]
pub enum CompactionThreshold {
	/// Compact only at the Registered Context Window.
	Maximum,
	/// Explicit positive token count up to and including `context_window`.
	Custom(usize),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum CompactionThresholdWire {
	Named(CompactionThresholdName),
	Custom(usize),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CompactionThresholdName {
	Maximum,
}

impl From<CompactionThresholdWire> for CompactionThreshold {
	fn from(value: CompactionThresholdWire) -> Self {
		match value {
			CompactionThresholdWire::Named(CompactionThresholdName::Maximum) => Self::Maximum,
			CompactionThresholdWire::Custom(tokens) => Self::Custom(tokens),
		}
	}
}

impl From<CompactionThreshold> for CompactionThresholdWire {
	fn from(value: CompactionThreshold) -> Self {
		match value {
			CompactionThreshold::Maximum => Self::Named(CompactionThresholdName::Maximum),
			CompactionThreshold::Custom(tokens) => Self::Custom(tokens),
		}
	}
}

/// A model route's declared prompt-caching behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
	/// No prompt caching is assumed; the same as omitting the field.
	None,
	/// The provider caches matching prefixes without request markers.
	Automatic,
	/// The provider caches only up to request breakpoints (`cache_control`).
	Explicit,
}

/// The provider of a model or embedding definition Aidash calls without a
/// grant: a Keyless endpoint speaking the OpenAI-compatible API (#1169).
pub const OPENAI_COMPATIBLE: &str = "openai_compatible";

/// OpenRouter model slug prefixes whose routes accept `cache_control`
/// breakpoints. A declaration alone never sends them elsewhere (ADR 0019,
/// ADR 0115). Each prefix here was confirmed on a live route.
pub const EXPLICIT_CACHE_PREFIXES: &[&str] = &["anthropic/", "openai/gpt-5.6", "openai/gpt-6"];

/// OpenRouter model slug prefixes whose explicit cache breakpoints accept
/// the extended one-hour TTL (`"1h"`) (ADR 0267).
pub const EXTENDED_CACHE_TTL_PREFIXES: &[&str] = &["anthropic/"];

/// Other OpenRouter slug prefixes whose providers cache matching prefixes
/// without markers (ADR 0019, ADR 0115).
const AUTOMATIC_CACHE_PREFIXES: &[&str] = &["deepseek/", "google/gemini", "openai/"];

/// The prefixes above whose provider also writes through the last message of
/// every unmarked request, at the same premium. Their requests use explicit mode.
const EXPLICIT_ONLY_CACHE_PREFIXES: &[&str] = &["openai/gpt-5.6", "openai/gpt-6"];

/// An OpenRouter model family that the live probe called over both APIs.
struct ResponsesFamily {
	/// The model slug prefix.
	prefix: &'static str,
	parity: ResponsesParity,
}

/// What the probe established about a family's Responses route.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponsesParity {
	/// One of the criteria was not established, so new definitions keep `chat`.
	NotEstablished,
	/// At parity with Chat Completions, except for audio input.
	WithoutAudio,
	/// At parity with Chat Completions, audio input included.
	WithAudio,
}

/// Families whose live probe found the Responses API at parity with Chat
/// Completions for cache reads, writes and cost, Workspace Cache Salt separation,
/// tool calls, replayed reasoning, structured output, images and usage. The
/// first matching prefix decides, so a model that missed a criterion comes
/// before its family. Every other family keeps `chat` until it is probed.
///
/// Evidence: `docs/operations/evidence/2026-12-22-openrouter-responses-probes`.
const RESPONSES_FAMILIES: &[ResponsesFamily] = &[
	// Workspace Cache Salt not established: the model refused every call that
	// would have shown it (README, "Workspace Cache Salt").
	ResponsesFamily {
		prefix: "anthropic/claude-sonnet-5.6",
		parity: ResponsesParity::NotEstablished,
	},
	ResponsesFamily {
		prefix: "anthropic/claude-",
		parity: ResponsesParity::WithoutAudio,
	},
	ResponsesFamily {
		prefix: "openai/gpt-5.6",
		parity: ResponsesParity::WithoutAudio,
	},
	// Its Chat route takes the same audio formats as its Responses route.
	ResponsesFamily {
		prefix: "openai/gpt-6.3-astra",
		parity: ResponsesParity::WithAudio,
	},
	ResponsesFamily {
		prefix: "openai/gpt-6",
		parity: ResponsesParity::WithoutAudio,
	},
	// Workspace Cache Salt not established: even the repeated body read nothing,
	// so a miss under another salt proves nothing (same section).
	ResponsesFamily {
		prefix: "google/gemini-3.1-flash-lite",
		parity: ResponsesParity::NotEstablished,
	},
	// Chat also takes `aac` and `flac` from these, so their audio stays there.
	ResponsesFamily {
		prefix: "google/gemini-3",
		parity: ResponsesParity::WithoutAudio,
	},
	ResponsesFamily {
		prefix: "google/gemini-4",
		parity: ResponsesParity::WithoutAudio,
	},
];

/// Audio formats OpenRouter's Responses API refuses for every model with HTTP
/// 400 "Invalid Responses API request". Chat Completions takes them where the
/// provider does.
const RESPONSES_REFUSED_AUDIO: &[&str] = &["aac", "flac"];

/// Whether OpenRouter's Responses API refuses `input_audio` of this format.
/// Registration and the Credential Broker both ask here.
pub fn responses_refuses_audio(format: &str) -> bool {
	RESPONSES_REFUSED_AUDIO.contains(&format)
}

/// A wire route that could carry Exposure Entries instead of rebuilding the
/// Request Head (ADR 0188). Each has its own live probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExposureRoute {
	/// The ChatGPT plan backend, through the Responses API.
	ChatGptPlan,
	/// OpenRouter's Responses API.
	OpenRouterResponses,
	/// OpenRouter Chat Completions with an `anthropic/` model.
	OpenRouterChatAnthropic,
	/// OpenRouter Chat Completions with any other model family.
	OpenRouterChat,
}

/// Routes whose live probe confirmed cache reads past the Request Head and
/// correct calls to appended tools. A route stays off until it is listed; its
/// Runs then keep rebuilding the head on every Load and Unload.
///
/// `OpenRouterResponses` was probed on 2026-12-22 and failed: GPT models called
/// appended tools correctly but rewrote the whole cached head.
pub const IN_HISTORY_EXPOSURE_ROUTES: &[ExposureRoute] = &[];

/// OpenRouter's normalized reasoning levels; omission retains the model default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
	None,
	Minimal,
	Low,
	Medium,
	High,
	Xhigh,
	Max,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaRouteEvidence {
	/// Administrator's time-bounded verification that the OpenRouter account
	/// and this route honor the context-compression opt-out (ADR 0245).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub compression_opt_out: Option<String>,
	/// A leaf endpoint tag: no other endpoint tag may be nested under it.
	pub tag: String,
	/// Image MIME types or OpenRouter input_audio format names.
	pub formats: Vec<String>,
	pub source: String,
	pub verified_at: chrono::DateTime<chrono::Utc>,
	pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl MediaRouteEvidence {
	fn covers(&self, formats: &[&str]) -> bool {
		formats
			.iter()
			.all(|format| self.formats.iter().any(|approved| approved == format))
	}
}

/// Time-bounded approval of an upstream route. The adapter checks the current
/// model catalog and ZDR list again before sending a completion request.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderRouteEvidence {
	/// A leaf endpoint tag: no other endpoint tag may be nested under it.
	pub tag: String,
	pub source: String,
	pub verified_at: chrono::DateTime<chrono::Utc>,
	pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl ModelConfig {
	/// Explicit restrictions are supported only on OpenRouter and never
	/// silently disappear on another adapter or after their approval expires.
	pub fn validate_provider_route(&self) -> Result<()> {
		self.validate_provider_route_structure()?;
		let now = chrono::Utc::now();
		if self
			.provider_route
			.as_ref()
			.is_some_and(|route| route.verified_at > now || route.expires_at <= now)
		{
			return Err(Error::Invalid(
				"provider_route requires current exact leaf-tag approval evidence".into(),
			));
		}
		Ok(())
	}

	/// Validate the permanent shape of route approval independently of its age.
	pub fn validate_provider_route_structure(&self) -> Result<()> {
		let Some(route) = &self.provider_route else {
			return Ok(());
		};
		if self.provider != "openrouter" || self.uses_plan_connection() {
			return Err(Error::Invalid(
				"provider_route requires OpenRouter API usage".into(),
			));
		}
		if route.tag.len() > 256
			|| route.tag.split('/').any(|segment| {
				segment.is_empty()
					|| matches!(segment, "." | "..")
					|| !segment.bytes().all(|byte| {
						byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
					})
			}) || route.source.trim().is_empty()
			|| route.source.len() > 1024
			|| route.source.chars().any(char::is_control)
			|| route.expires_at <= route.verified_at
		{
			return Err(Error::Invalid(
				"provider_route requires current exact leaf-tag approval evidence".into(),
			));
		}
		Ok(())
	}

	/// An OpenRouter model ID names one exact model. Variant suffixes change
	/// routing or add behavior: `:online` runs web search, a Provider tool that
	/// needs an explicit binding and Data Protection Level, and sort
	/// shortcuts such as `:nitro` contradict a Provider Route. Only `:free`
	/// names a model of its own in OpenRouter's catalogs. Keyless endpoints
	/// elsewhere keep their own ID syntax, such as `llama3:8b`.
	pub fn validate_model_variant(&self) -> Result<()> {
		let openrouter = url::Url::parse(&self.endpoint)
			.ok()
			.and_then(|url| url.host_str().map(str::to_owned))
			.is_some_and(|host| host == "openrouter.ai" || host.ends_with(".openrouter.ai"));
		let Some((_, variant)) = self.model_id.split_once(':') else {
			return Ok(());
		};
		if !openrouter || variant == "free" {
			return Ok(());
		}
		if variant == "online" {
			return Err(Error::Invalid(format!(
				"model {} uses the :online variant; register the base model and approve web search as a Provider tool",
				self.model_id
			)));
		}
		Err(Error::Invalid(format!(
			"model {} uses an OpenRouter variant suffix; only :free is accepted",
			self.model_id
		)))
	}

	/// Decode a persisted definition without changing the JSON that is pinned
	/// into its digest. New definitions use the strict deserializer directly.
	///
	/// A Keyless model copied into a Run's Binding snapshot before registry/0083
	/// still says `openrouter` without a grant. It is read as
	/// `openai_compatible` without its OpenRouter-only keys, as the migration
	/// rewrote the Registry copy, so a resumed Run sends a Keyless endpoint only
	/// Chat Completions fields (#1169).
	pub fn from_stored(mut value: Value) -> Result<Self> {
		if let Some(fields) = value.as_object_mut() {
			let absent = |key: &str| fields.get(key).is_none_or(Value::is_null);
			if fields.get("provider").and_then(Value::as_str) == Some("openrouter")
				&& absent("provider_credential")
				&& absent("plan_connection")
			{
				fields.insert("provider".into(), Value::from(OPENAI_COMPATIBLE));
				fields.remove("provider_route");
				if fields.get("cache_mode").and_then(Value::as_str) == Some("explicit") {
					fields.remove("cache_mode");
				}
			}
			fields.remove("estimate_diagnostics");
			if let Some(limit) = fields.remove("max_output_tokens")
				&& fields
					.get("provider_max_output_tokens")
					.is_none_or(Value::is_null)
			{
				fields.insert("provider_max_output_tokens".into(), limit);
			}
		}
		Ok(serde_json::from_value(value)?)
	}

	/// Whether calls are served by a Plan Connection (ADR 0007).
	pub fn uses_plan_connection(&self) -> bool {
		self.plan_connection.is_some()
	}

	/// Whether requests may carry fields only OpenRouter understands
	/// (`provider`, `session_id`, `transforms`, `prompt_cache_options`,
	/// `reasoning`). A Keyless endpoint never receives them (#1169).
	pub fn is_openrouter(&self) -> bool {
		self.provider == "openrouter"
	}

	/// The maker of the model, when calls go to its own API with the Tenant's
	/// key rather than through OpenRouter.
	pub fn direct_provider(&self) -> Option<Provider> {
		let provider = Provider::parse(self.provider_credential.as_deref()?).ok()?;
		(provider.is_direct() && provider.id() == self.provider).then_some(provider)
	}

	/// What the adapters of the direct providers can send: text, on a stream.
	pub fn validate_direct_usage(&self) -> Result<()> {
		if self.direct_provider().is_none() {
			return Ok(());
		}
		let invalid = |reason: &str| {
			Err(Error::Invalid(format!(
				"model {} is called at its own maker, so {reason}",
				self.model_id
			)))
		};
		if self.streaming == Some(false) {
			return invalid("it must stream");
		}
		if self.modalities.iter().any(|modality| modality != "text") {
			return invalid("it accepts text only");
		}
		if !self.media_routes.is_empty() || self.provider_route.is_some() {
			return invalid("it has no OpenRouter routes");
		}
		Ok(())
	}

	/// The provider names its grant: `chatgpt` for a Plan Connection,
	/// `openrouter` for a Provider Credential and `openai_compatible` for a
	/// Keyless endpoint, which names neither (#1169). Registration checks this;
	/// the grant's own catalog checks stay in
	/// [`crate::provider_credentials::validate_grants`].
	pub fn validate_provider_grant(&self) -> Result<()> {
		validate_provider_grant(
			"model",
			&self.provider,
			self.provider_credential.is_some(),
			self.plan_connection.is_some(),
		)?;
		if self.provider == OPENAI_COMPATIBLE && self.cache_mode == Some(CacheMode::Explicit) {
			return Err(Error::Invalid(format!(
				"model {} is a Keyless endpoint (openai_compatible), which cannot declare explicit prompt caching",
				self.model_id
			)));
		}
		Ok(())
	}

	/// The declared wire API is meaningful only for an OpenRouter model served
	/// by a Provider Credential. Plan Connections already use the Responses API,
	/// and a Keyless endpoint has no such choice, so neither may declare one.
	/// An explicit `chat` is accepted on a Provider Credential model because it
	/// keeps the model on that API. Both APIs take the same modalities and Cache
	/// Modes (ADR 0251), except that Responses refuses some audio formats; a
	/// media route naming one is rejected here rather than on the first call.
	pub fn validate_wire_api(&self) -> Result<()> {
		if self.wire_api.is_none() {
			return Ok(());
		}
		if self.uses_plan_connection() {
			return Err(Error::Invalid(format!(
				"model {} uses a Plan Connection, which already speaks the Responses API; wire_api must be omitted",
				self.model_id
			)));
		}
		if self.provider_credential.is_none() {
			return Err(Error::Invalid(format!(
				"model {} declares wire_api without an OpenRouter Provider Credential",
				self.model_id
			)));
		}
		if self.provider != "openrouter" {
			return Err(Error::Invalid(format!(
				"model {} declares wire_api, which requires OpenRouter",
				self.model_id
			)));
		}
		if self.wire_api == Some(WireApi::Responses)
			&& let Some(format) = self.responses_refused_format()
		{
			return Err(Error::Invalid(format!(
				"model {} declares wire_api responses with a {format} media route, which OpenRouter's Responses API refuses; use wire_api chat or remove {format} from the route",
				self.model_id
			)));
		}
		Ok(())
	}

	fn responses_refused_format(&self) -> Option<&str> {
		self.media_routes
			.iter()
			.flat_map(|route| &route.formats)
			.map(String::as_str)
			.find(|format| responses_refuses_audio(format))
	}

	/// The wire API a new definition of this model declares when it names none
	/// (ADR 0251). `None` for a model that may not declare one: a Keyless
	/// endpoint or a Plan Connection.
	///
	/// `responses` needs a family found at parity for everything the definition
	/// declares. A media route's compression opt-out approval also keeps `chat`:
	/// its digest names the API the operator approved, and an omitted field has
	/// always meant `chat` there.
	pub fn default_wire_api(&self) -> Option<WireApi> {
		if !self.is_openrouter() || self.provider_credential.is_none() {
			return None;
		}
		let audio = self.modalities.iter().any(|kind| kind == "audio");
		let at_parity = self
			.responses_parity()
			.is_some_and(|parity| parity == ResponsesParity::WithAudio || !audio);
		let approved_for_chat = self
			.media_routes
			.iter()
			.any(|route| route.compression_opt_out.is_some());
		Some(
			if at_parity && !approved_for_chat && self.responses_refused_format().is_none() {
				WireApi::Responses
			} else {
				WireApi::Chat
			},
		)
	}

	/// Plan usage reaches only OpenAI's Responses API, which needs a stream and
	/// supports neither OpenRouter media routes, cache breakpoints nor audio
	/// input. The request carries the Run’s model turns and recorded reasoning.
	pub fn validate_plan_usage(&self) -> Result<()> {
		if !self.uses_plan_connection() {
			return Ok(());
		}
		let invalid = |reason: &str| {
			Err(Error::Invalid(format!(
				"model {} uses a Plan Connection, so {reason}",
				self.model_id
			)))
		};
		if self.streaming == Some(false) {
			return invalid("it must stream");
		}
		if !self.media_routes.is_empty() {
			return invalid("it has no OpenRouter media routes");
		}
		if self.provider_route.is_some() {
			return invalid("it has no OpenRouter provider route");
		}
		if self.cache_mode == Some(CacheMode::Explicit) {
			return invalid("it cannot declare explicit prompt caching");
		}
		if self.modalities.iter().any(|modality| modality == "audio") {
			return invalid("it cannot accept audio input");
		}
		Ok(())
	}

	/// The Exposure Entry route this model's requests take, if any. A Keyless
	/// endpoint has none.
	pub fn exposure_route(&self) -> Option<ExposureRoute> {
		if self.uses_plan_connection() {
			return Some(ExposureRoute::ChatGptPlan);
		}
		if !self.is_openrouter() {
			return None;
		}
		Some(if self.wire_api == Some(WireApi::Responses) {
			ExposureRoute::OpenRouterResponses
		} else if self.model_id.starts_with("anthropic/") {
			ExposureRoute::OpenRouterChatAnthropic
		} else {
			ExposureRoute::OpenRouterChat
		})
	}

	/// Whether Runs on this model deliver Load/Unload as Exposure Entries.
	/// Off for every route until its probe passes (ADR 0188).
	pub fn supports_in_history_exposure(&self) -> bool {
		self.exposure_route()
			.is_some_and(|route| IN_HISTORY_EXPOSURE_ROUTES.contains(&route))
	}

	/// Whether this route may receive cache breakpoints, over Chat or the
	/// Responses API. Only an OpenRouter route does; a Keyless endpoint never
	/// receives them (#1169).
	pub fn accepts_cache_breakpoints(&self) -> bool {
		// Anthropic's own API takes the markers on every model.
		if self.direct_provider() == Some(Provider::Anthropic) {
			return self.cache_mode != Some(CacheMode::None);
		}
		self.is_openrouter()
			&& self.cache_mode == Some(CacheMode::Explicit)
			&& EXPLICIT_CACHE_PREFIXES
				.iter()
				.any(|prefix| self.model_id.starts_with(prefix))
	}

	/// Whether this route supports one-hour explicit cache TTL (`"1h"`)
	/// (ADR 0267). Only OpenRouter `anthropic/` explicit-cache routes do.
	pub fn supports_extended_cache_ttl(&self) -> bool {
		self.accepts_cache_breakpoints()
			&& (self.direct_provider().is_some()
				|| EXTENDED_CACHE_TTL_PREFIXES
					.iter()
					.any(|prefix| self.model_id.starts_with(prefix)))
	}

	/// Whether this route needs `prompt_cache_options: {mode: "explicit"}`. Its
	/// implicit write would otherwise cover the volatile last message of every
	/// request, which the next request can never read. Declaring `none` sends it
	/// too, since only explicit mode with no markers really turns caching off on
	/// these routes. An omitted Cache Mode keeps the bytes of stored definitions
	/// (ADR 0115).
	pub fn explicit_cache_only(&self) -> bool {
		self.is_openrouter()
			&& matches!(self.cache_mode, Some(CacheMode::Explicit | CacheMode::None))
			&& EXPLICIT_ONLY_CACHE_PREFIXES
				.iter()
				.any(|prefix| self.model_id.starts_with(prefix))
	}

	/// Whether a new definition of this model declares `explicit` when it names
	/// no Cache Mode: an OpenRouter route on an allowlisted slug, over Chat, or
	/// over Responses for a family found at parity there. Any other Responses definition
	/// may declare `explicit` but never gets it by default (ADR 0251). A keyless
	/// endpoint may be anything, so it keeps the omitted default (ADR 0115).
	pub fn explicit_cache_by_default(&self) -> bool {
		self.provider == "openrouter"
			&& self.endpoint.starts_with("https://openrouter.ai/")
			&& !self.uses_plan_connection()
			&& (self.wire_api != Some(WireApi::Responses) || self.responses_parity().is_some())
			&& EXPLICIT_CACHE_PREFIXES
				.iter()
				.any(|prefix| self.model_id.starts_with(prefix))
	}

	/// The parity the probe established for this model's family, if any.
	fn responses_parity(&self) -> Option<ResponsesParity> {
		RESPONSES_FAMILIES
			.iter()
			.find(|family| self.model_id.starts_with(family.prefix))
			.map(|family| family.parity)
			.filter(|parity| *parity != ResponsesParity::NotEstablished)
	}

	/// A bounded `family` label for the token counters. A model ID is Workspace
	/// input, so it never becomes a metric label itself.
	pub fn metric_family(&self) -> &'static str {
		if let Some(provider) = self.direct_provider() {
			return provider.id();
		}
		match self.model_id.split('/').next() {
			Some("anthropic") => "anthropic",
			Some("openai") => "openai",
			Some("google") => "google",
			Some("deepseek") => "deepseek",
			_ => "other",
		}
	}

	/// Validate optional `model_family` on registration (ADR 0270). Only
	/// Keyless (`openai_compatible`) definitions may declare one.
	pub fn validate_model_family(&self) -> Result<()> {
		let Some(raw) = &self.model_family else {
			return Ok(());
		};
		if self.provider != OPENAI_COMPATIBLE {
			return Err(Error::Invalid(format!(
				"model {} cannot declare model_family; only Keyless (openai_compatible) models may declare it",
				self.model_id
			)));
		}
		ModelFamily::parse(raw)?;
		Ok(())
	}

	/// Derive the canonical `ModelFamily` for cross-model Goal judgment
	/// separation (ADR 0270). Returns `None` for Keyless models without a
	/// declared `model_family` or any unclassifiable route.
	pub fn model_family(&self) -> Option<ModelFamily> {
		if self.uses_plan_connection() || self.provider == "chatgpt" {
			return Some(ModelFamily("openai".into()));
		}
		if let Some(provider) = self.direct_provider() {
			return ModelFamily::parse(provider.id()).ok();
		}
		if self.is_openrouter() {
			let prefix = self.model_id.split_once('/')?.0.trim().to_ascii_lowercase();
			return ModelFamily::parse(&prefix).ok();
		}
		if self.provider == OPENAI_COMPATIBLE {
			return self
				.model_family
				.as_deref()
				.and_then(|raw| ModelFamily::parse(raw).ok());
		}
		None
	}

	/// An `explicit` declaration is accepted only for allowlisted slugs.
	pub fn validate_cache_mode(&self) -> Result<()> {
		if self.cache_mode == Some(CacheMode::Explicit) && !self.accepts_cache_breakpoints() {
			return Err(Error::Invalid(format!(
				"model {} cannot declare explicit prompt caching; supported slug prefixes: {}",
				self.model_id,
				EXPLICIT_CACHE_PREFIXES.join(", ")
			)));
		}
		Ok(())
	}

	/// How an Agent's Runs cache prompts on this model, the only place that
	/// combines the Agent's choice with the route (ADR 0115). `off` covers both
	/// opt-outs: the Agent's, and `cache_mode: none` on a route that would
	/// otherwise take breakpoints.
	pub fn resolve_prompt_cache(&self, agent: Option<PromptCache>) -> CacheResolution {
		match agent {
			Some(PromptCache::Off) => return CacheResolution::Off,
			None | Some(PromptCache::Explicit) => {}
		}
		if self.accepts_cache_breakpoints() {
			return CacheResolution::Markers;
		}
		if self.uses_plan_connection()
			|| self.cache_mode == Some(CacheMode::Automatic)
			|| matches!(
				self.direct_provider(),
				Some(Provider::Google | Provider::Openai)
			) {
			return CacheResolution::ProviderAutomatic;
		}
		if self.direct_provider().is_some() {
			return CacheResolution::Off;
		}
		let on = |prefixes: &[&str]| {
			self.is_openrouter()
				&& prefixes
					.iter()
					.any(|prefix| self.model_id.starts_with(prefix))
		};
		if self.cache_mode == Some(CacheMode::None) && on(EXPLICIT_CACHE_PREFIXES) {
			CacheResolution::Off
		} else if on(AUTOMATIC_CACHE_PREFIXES) {
			CacheResolution::ProviderAutomatic
		} else {
			CacheResolution::Unsupported
		}
	}

	/// Resolve the effective explicit prompt-cache TTL for a main Run step on
	/// this model (ADR 0267). Returns `None` when explicit breakpoints are
	/// inactive. Routes that only support 5-minute markers (`openai/gpt-5.6`,
	/// `openai/gpt-6`) or non-marker modes ignore/clamp an explicit `1h`
	/// request without failing admission.
	pub fn resolve_prompt_cache_ttl(
		&self,
		agent_cache: Option<PromptCache>,
		agent_ttl: Option<PromptCacheTtl>,
		long_lived_role: bool,
	) -> Option<ResolvedCacheTtl> {
		if self.resolve_prompt_cache(agent_cache) != CacheResolution::Markers {
			return None;
		}
		let requested = match agent_ttl.unwrap_or_default() {
			PromptCacheTtl::Auto => {
				if long_lived_role {
					ResolvedCacheTtl::OneHour
				} else {
					ResolvedCacheTtl::FiveMinutes
				}
			}
			PromptCacheTtl::FiveMinutes => ResolvedCacheTtl::FiveMinutes,
			PromptCacheTtl::OneHour => ResolvedCacheTtl::OneHour,
		};
		Some(match requested {
			ResolvedCacheTtl::OneHour if self.supports_extended_cache_ttl() => {
				ResolvedCacheTtl::OneHour
			}
			_ => ResolvedCacheTtl::FiveMinutes,
		})
	}

	/// Resolve the effective explicit prompt-cache TTL for a standalone `Model Call`
	/// (Goal judgment, compaction summary, auxiliary inference, MCP sampling,
	/// memory calls). Standalone calls never sleep across Runs and always use
	/// `5m` when explicit breakpoints are active (ADR 0267).
	pub fn resolve_standalone_prompt_cache_ttl(
		&self,
		agent_cache: Option<PromptCache>,
	) -> Option<ResolvedCacheTtl> {
		(self.resolve_prompt_cache(agent_cache) == CacheResolution::Markers)
			.then_some(ResolvedCacheTtl::FiveMinutes)
	}

	pub fn require_media_types<'a>(
		&self,
		media_types: impl IntoIterator<Item = &'a str>,
	) -> Result<()> {
		let mut formats = Vec::new();
		for media_type in media_types {
			if !media_type.starts_with("image/") && !media_type.starts_with("audio/") {
				continue;
			}
			let modality = crate::provider::ContentPart::modality_for_media_type(media_type)?;
			if !self
				.modalities
				.iter()
				.any(|available| available == modality)
			{
				return Err(Error::Invalid(format!(
					"recipient model {} does not support {modality} input",
					self.model_id
				)));
			}
			formats.push(crate::provider::ContentPart::format_for_media_type(
				media_type,
			)?);
		}
		if formats.is_empty() {
			return Ok(());
		}
		// Plan usage has no OpenRouter routes; the declared modalities decide.
		if self.uses_plan_connection() {
			return Ok(());
		}
		if !self.has_current_media_route(formats) {
			return Err(Error::Invalid(format!(
				"recipient model {} has no current media route for every selected format",
				self.model_id
			)));
		}
		Ok(())
	}

	pub fn has_current_media_route_for_parts(
		&self,
		parts: &[crate::provider::ContentPart],
	) -> bool {
		self.has_current_media_route(
			parts
				.iter()
				.filter_map(crate::provider::ContentPart::route_format),
		)
	}

	pub fn has_current_media_route<'a>(&self, formats: impl IntoIterator<Item = &'a str>) -> bool {
		let formats: Vec<_> = formats.into_iter().collect();
		if formats.is_empty() || self.uses_plan_connection() {
			return true;
		}
		self.current_media_routes()
			.any(|route| route.covers(&formats))
	}

	/// ADR 0211 evidence requires every possible fallback to honor the opt-out.
	/// Dispatch still uses the ordinary media approvals and live leaf-tag checks.
	pub fn permits_delivery_evidence(
		&self,
		parts: &[crate::provider::ContentPart],
		credential: Option<(uuid::Uuid, i64)>,
	) -> bool {
		if !self.is_openrouter() {
			return true;
		}
		let Some((id, revision)) = credential else {
			return false;
		};
		if self.provider_credential.as_deref() != Some("openrouter")
			|| self.endpoint != crate::provider_credentials::Provider::Openrouter.base_url()
			|| id.is_nil()
			|| revision < 1
		{
			return false;
		}
		let formats: Vec<_> = parts
			.iter()
			.filter_map(crate::provider::ContentPart::route_format)
			.collect();
		let mut eligible = self
			.current_media_routes()
			.filter(|route| route.covers(&formats))
			.peekable();
		!formats.is_empty()
			&& eligible.peek().is_some()
			&& eligible.all(|route| {
				let Some(approval) = route.compression_opt_out.as_ref() else {
					return false;
				};
				// A route approval must not follow a different credential, key
				// rotation, model, API, endpoint tag, or extended approval period.
				let expected = crate::registry::rules::digest(&serde_json::json!([
					"openrouter/context-compression:disabled/v1",
					id,
					revision,
					self.model_id,
					self.wire_api.unwrap_or(WireApi::Chat),
					self.provider_route.as_ref().map(|pin| &pin.tag),
					route.tag,
					route.formats,
					route.source,
					route.verified_at.timestamp_millis(),
					route.expires_at.timestamp_millis(),
				]));
				*approval == expected
			})
	}

	fn current_media_routes(&self) -> impl Iterator<Item = &MediaRouteEvidence> {
		let now = chrono::Utc::now();
		self.media_routes.iter().filter(move |route| {
			route.verified_at <= now
				&& route.expires_at > now
				&& self.provider_route.as_ref().is_none_or(|pin| {
					pin.tag == route.tag && pin.verified_at <= now && pin.expires_at > now
				})
		})
	}

	/// Current routes expressed as MIME types the run-message upload accepts.
	pub fn current_media_input_routes(&self) -> Vec<Vec<String>> {
		const MEDIA_TYPES: [&str; 14] = [
			"image/png",
			"image/jpeg",
			"image/gif",
			"image/webp",
			"audio/wav",
			"audio/x-wav",
			"audio/mpeg",
			"audio/mp4",
			"audio/x-m4a",
			"audio/aac",
			"audio/ogg",
			"audio/webm",
			"audio/flac",
			"audio/x-flac",
		];
		// Plan usage has no OpenRouter routes; its declared image modality
		// is the one route, and it never accepts audio.
		if self.uses_plan_connection() {
			return if self.modalities.iter().any(|modality| modality == "image") {
				vec![
					MEDIA_TYPES
						.into_iter()
						.filter(|media_type| media_type.starts_with("image/"))
						.map(str::to_owned)
						.collect(),
				]
			} else {
				Vec::new()
			};
		}
		self.current_media_routes()
			.map(|route| {
				MEDIA_TYPES
					.into_iter()
					.filter(|media_type| {
						let modality =
							crate::provider::ContentPart::modality_for_media_type(media_type)
								.expect("supported media type");
						let format =
							crate::provider::ContentPart::format_for_media_type(media_type)
								.expect("supported media type");
						self.modalities
							.iter()
							.any(|available| available == modality)
							&& route.formats.iter().any(|supported| supported == format)
					})
					.map(str::to_owned)
					.collect::<Vec<_>>()
			})
			.filter(|route| !route.is_empty())
			.collect()
	}
	/// Resolve the provider's inference deadline without inheriting the shared
	/// HTTP client's shorter default. Validate at registration and before use.
	pub fn request_timeout(&self) -> Result<Duration> {
		let seconds = self.request_timeout_secs.unwrap_or(900);
		if seconds == 0 {
			return Err(Error::Invalid(
				"model request_timeout_secs must be greater than zero".into(),
			));
		}
		if self.provider_credential.is_some() && seconds > 3600 {
			return Err(Error::Invalid(
				"BYOK model request_timeout_secs must be at most 3600".into(),
			));
		}
		Ok(Duration::from_secs(u64::from(seconds)))
	}

	/// Whether inference streams progress. The release default applies when the
	/// immutable config omits the choice.
	pub fn streaming(&self) -> bool {
		self.streaming.unwrap_or(STREAMING_DEFAULT)
	}

	/// Whether this route passes the provider's reasoning back (#942).
	pub fn reasoning_passback(&self) -> bool {
		self.reasoning_passback.unwrap_or(true)
	}

	/// Resolve the streamed-response stall timeout. Validate at registration and
	/// before use.
	pub fn stream_stall_timeout(&self) -> Result<Duration> {
		let seconds = self.stream_stall_timeout_secs.unwrap_or(120);
		if seconds == 0 {
			return Err(Error::Invalid(
				"model stream_stall_timeout_secs must be greater than zero".into(),
			));
		}
		Ok(Duration::from_secs(u64::from(seconds)))
	}

	/// Validate that a custom Compaction Threshold is a positive integer within
	/// the Registered Context Window (ADR 0125).
	pub fn validate_compaction_threshold(&self) -> Result<()> {
		if let Some(CompactionThreshold::Custom(tokens)) = self.compaction_threshold
			&& (tokens == 0 || tokens > self.context_window)
		{
			return Err(Error::Invalid(format!(
				"model {} compaction_threshold ({tokens}) must be between 1 and context_window ({})",
				self.model_id, self.context_window
			)));
		}
		Ok(())
	}

	/// Resolved ordinary-inference Compaction Threshold in tokens, bounded by
	/// `context_window` (ADR 0125).
	pub fn compaction_threshold(&self) -> usize {
		match self.compaction_threshold {
			None => self.context_window.min(AUTOMATIC_COMPACTION_THRESHOLD),
			Some(CompactionThreshold::Maximum) => self.context_window,
			Some(CompactionThreshold::Custom(tokens)) => {
				if self.context_window == 0 {
					0
				} else {
					tokens.clamp(1, self.context_window)
				}
			}
		}
	}
}

/// The grant rule shared by model and embedding definitions (#1169): a
/// Keyless endpoint names `openai_compatible` and no grant, and `openrouter`
/// is reached only with a Provider Credential. Each definition kind checks its
/// own provider allowlist separately.
pub fn validate_provider_grant(
	kind: &str,
	provider: &str,
	provider_credential: bool,
	plan_connection: bool,
) -> Result<()> {
	match provider {
		OPENAI_COMPATIBLE if provider_credential || plan_connection => {
			Err(Error::Invalid(format!(
				"a Keyless {kind} (provider openai_compatible) names neither provider_credential nor plan_connection"
			)))
		}
		"openrouter" | "anthropic" | "google" | "openai" if !provider_credential => {
			Err(Error::Invalid(format!(
				"a {provider} {kind} requires provider_credential; a Keyless endpoint names provider openai_compatible"
			)))
		}
		_ => Ok(()),
	}
}

#[cfg(test)]
mod tests;
