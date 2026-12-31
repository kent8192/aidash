use super::*;
use serde_json::json;

fn plan_model(modalities: &[&str]) -> ModelConfig {
	serde_json::from_value(json!({
		"provider": "chatgpt",
		"model_id": "gpt-fixture",
		"endpoint": "https://api.openai.com/v1",
		"plan_connection": "chatgpt",
		"context_window": 128000,
		"provider_max_output_tokens": 16384,
		"modalities": modalities,
		"cost": {},
	}))
	.unwrap()
}

/// A plan model has no OpenRouter routes; its declared image modality is
/// still advertised so clients can offer image uploads, and audio never is.
#[test]
fn plan_models_advertise_their_declared_image_route() {
	let routes = plan_model(&["text", "image"]).current_media_input_routes();
	assert_eq!(routes.len(), 1);
	assert!(
		routes[0]
			.iter()
			.all(|media_type| media_type.starts_with("image/"))
	);
	assert!(routes[0].contains(&"image/png".to_owned()));
	assert!(
		plan_model(&["text"])
			.current_media_input_routes()
			.is_empty()
	);
}

/// Native is a supported plan projection without relaxing the plan's stream,
/// media or cache restrictions.
#[test]
fn native_plan_models_keep_the_plan_usage_restrictions() {
	let model = plan_model(&["text", "image"]);
	model.validate_plan_usage().unwrap();
	for (field, value) in [
		("streaming", json!(false)),
		("cache_mode", json!("explicit")),
		("modalities", json!(["text", "audio"])),
		(
			"media_routes",
			json!([{
				"tag":"fixture", "formats":["image/png"], "source":"fixture",
				"verified_at":"2026-10-23T00:00:00Z", "expires_at":"2026-10-24T00:00:00Z"
			}]),
		),
	] {
		let mut value_model = serde_json::to_value(&model).unwrap();
		value_model[field] = value;
		let invalid: ModelConfig = serde_json::from_value(value_model).unwrap();
		assert!(invalid.validate_plan_usage().is_err(), "{field}");
	}
}

#[rstest::rstest]
#[case::exact("fixture/region", "approval record", -60, 3600, "openrouter", true)]
#[case::wildcard("fixture/*", "approval record", -60, 3600, "openrouter", false)]
#[case::empty_segment("fixture/", "approval record", -60, 3600, "openrouter", false)]
#[case::no_evidence("fixture/region", " ", -60, 3600, "openrouter", false)]
#[case::future("fixture/region", "approval record", 3600, 7200, "openrouter", false)]
#[case::expired("fixture/region", "approval record", -3600, -60, "openrouter", false)]
#[case::unsupported("fixture/region", "approval record", -60, 3600, "chatgpt", false)]
fn route_approval_rejects_stale_or_unsupported_pins(
	#[case] tag: &str,
	#[case] source: &str,
	#[case] verified: i64,
	#[case] expires: i64,
	#[case] provider: &str,
	#[case] accepted: bool,
) {
	let mut model = plan_model(&["text"]);
	model.provider = provider.into();
	model.plan_connection = None;
	let now = chrono::Utc::now();
	model.provider_route = Some(ProviderRouteEvidence {
		tag: tag.into(),
		source: source.into(),
		verified_at: now + chrono::Duration::seconds(verified),
		expires_at: now + chrono::Duration::seconds(expires),
	});
	assert_eq!(model.validate_provider_route().is_ok(), accepted);
	if verified > 0 || expires < 0 {
		assert!(model.validate_provider_route_structure().is_ok());
	}
}

/// OpenRouter model IDs name one exact model (#651): `:online` would add
/// web search outside Provider tool approval, and only `:free` is a model of
/// its own. Keyless endpoints keep their own `name:tag` syntax.
#[rstest::rstest]
#[case::exact(
	"https://openrouter.ai/api/v1",
	"deepseek/deepseek-v4.1-flash-1017",
	None
)]
#[case::free("https://openrouter.ai/api/v1", "fixture/model:free", None)]
#[case::online(
	"https://openrouter.ai/api/v1",
	"fixture/model:online",
	Some("Provider tool")
)]
#[case::nitro(
	"https://openrouter.ai/api/v1",
	"fixture/model:nitro",
	Some("only :free")
)]
#[case::empty("https://openrouter.ai/api/v1", "fixture/model:", Some("only :free"))]
#[case::keyless("http://127.0.0.1:11434/v1", "llama3:8b", None)]
fn openrouter_model_ids_refuse_variant_suffixes(
	#[case] endpoint: &str,
	#[case] model_id: &str,
	#[case] refusal: Option<&str>,
) {
	let mut model = plan_model(&["text"]);
	model.provider = "openrouter".into();
	model.plan_connection = None;
	model.endpoint = endpoint.into();
	model.model_id = model_id.into();
	match (model.validate_model_variant(), refusal) {
		(Ok(()), None) => {}
		(Err(Error::Invalid(message)), Some(expected)) => {
			assert!(message.contains(expected), "{message}");
		}
		(result, _) => panic!("{model_id}: {result:?}"),
	}
}

#[rstest::rstest]
fn omitted_observability_options_do_not_add_model_fields() {
	let model = plan_model(&["text"]);
	let value = serde_json::to_value(model).unwrap();
	assert!(value.get("provider_route").is_none());
	assert!(value.get("estimate_diagnostics").is_none());
	assert!(value.get("wire_api").is_none());
}

fn openrouter_model(wire_api: Option<&str>) -> ModelConfig {
	let mut value = json!({
		"provider":"openrouter","model_id":"vendor/model",
		"endpoint":"https://openrouter.ai/api/v1",
		"provider_credential":"openrouter","context_window":8192,
		"provider_max_output_tokens": 1024,
		"modalities":["text"],"cost":{}
	});
	if let Some(wire_api) = wire_api {
		value["wire_api"] = json!(wire_api);
	}
	serde_json::from_value(value).unwrap()
}

#[rstest::rstest]
#[case::omitted(None, true)]
#[case::chat(Some("chat"), true)]
#[case::responses(Some("responses"), true)]
fn provider_credential_models_may_declare_the_wire_api(
	#[case] wire_api: Option<&str>,
	#[case] accepted: bool,
) {
	let model = openrouter_model(wire_api);
	assert_eq!(model.validate_wire_api().is_ok(), accepted);
	assert_eq!(
		serde_json::to_value(&model)
			.unwrap()
			.get("wire_api")
			.and_then(serde_json::Value::as_str),
		wire_api
	);
}

#[rstest::rstest]
#[case::plan_connection("chatgpt", Some("chatgpt"), Some("responses"))]
#[case::keyless("openrouter", None, Some("chat"))]
fn wire_api_requires_an_openrouter_provider_credential(
	#[case] provider: &str,
	#[case] provider_credential: Option<&str>,
	#[case] wire_api: Option<&str>,
) {
	let mut model = openrouter_model(wire_api);
	model.provider = provider.into();
	model.provider_credential = provider_credential.map(str::to_owned);
	if provider == "chatgpt" {
		model.plan_connection = Some("chatgpt".into());
	}
	assert!(model.validate_wire_api().is_err());
}

fn media_route(formats: &[&str], opt_out: Option<&str>) -> MediaRouteEvidence {
	let now = chrono::Utc::now();
	MediaRouteEvidence {
		compression_opt_out: opt_out.map(str::to_owned),
		tag: "vendor/route".into(),
		formats: formats.iter().map(|format| (*format).to_owned()).collect(),
		source: "approval".into(),
		verified_at: now - chrono::Duration::minutes(1),
		expires_at: now + chrono::Duration::days(1),
	}
}

/// Only families the live probe found at parity default to Responses, and only
/// for the modalities at parity (ADR 0251).
#[rstest::rstest]
#[case::claude("anthropic/claude-haiku-5.5", &["image"], WireApi::Responses)]
#[case::claude_without_a_checked_salt("anthropic/claude-sonnet-5.6", &["image"], WireApi::Chat)]
#[case::gpt_5_6("openai/gpt-5.6-luna", &["image"], WireApi::Responses)]
#[case::gpt_6("openai/gpt-6.1-terra", &["image"], WireApi::Responses)]
#[case::gpt_with_audio("openai/gpt-6.3-astra", &["image", "audio"], WireApi::Responses)]
#[case::gpt_with_unprobed_audio("openai/gpt-6.1-terra", &["audio"], WireApi::Chat)]
#[case::gemini("google/gemini-4-hydrogen", &["image"], WireApi::Responses)]
#[case::gemini_with_audio("google/gemini-3.8-flash", &["image", "audio"], WireApi::Chat)]
#[case::gemini_without_a_checked_salt("google/gemini-3.1-flash-lite", &["image"], WireApi::Chat)]
#[case::older_gemini("google/gemini-2.5-pro", &[], WireApi::Chat)]
#[case::older_gpt("openai/gpt-5.5", &[], WireApi::Chat)]
#[case::audio_only_gpt("openai/gpt-audio-mini", &["audio"], WireApi::Chat)]
#[case::unprobed_vendor("deepseek/deepseek-v4", &[], WireApi::Chat)]
fn the_default_wire_api_follows_the_probed_family_and_its_modalities(
	#[case] model_id: &str,
	#[case] modalities: &[&str],
	#[case] expected: WireApi,
) {
	let mut model = openrouter_model(None);
	model.model_id = model_id.into();
	model
		.modalities
		.extend(modalities.iter().map(|kind| (*kind).to_owned()));
	assert_eq!(model.default_wire_api(), Some(expected));
	model.wire_api = model.default_wire_api();
	model.validate_wire_api().unwrap();
}

#[rstest::rstest]
#[case::accepted_formats(&["wav", "mp3", "m4a", "ogg", "webm"], None, WireApi::Responses)]
#[case::aac(&["wav", "aac"], None, WireApi::Chat)]
#[case::flac(&["flac"], None, WireApi::Chat)]
#[case::approved_for_chat(&["image/png"], Some("sha256:approval"), WireApi::Chat)]
fn a_media_route_responses_cannot_serve_keeps_chat(
	#[case] formats: &[&str],
	#[case] opt_out: Option<&str>,
	#[case] expected: WireApi,
) {
	let mut model = openrouter_model(None);
	model.model_id = "openai/gpt-6.3-astra".into();
	model.modalities.push("audio".into());
	model.media_routes = vec![media_route(formats, opt_out)];
	assert_eq!(model.default_wire_api(), Some(expected));
}

#[test]
fn only_an_openrouter_provider_credential_model_has_a_default_wire_api() {
	let mut keyless = openrouter_model(None);
	keyless.model_id = "openai/gpt-6.1-terra".into();
	keyless.provider_credential = None;
	assert_eq!(keyless.default_wire_api(), None);
	assert_eq!(plan_model(&["text"]).default_wire_api(), None);
}

/// OpenRouter's Responses API answers these formats with HTTP 400, so an
/// explicit choice is refused before any upload can reach it.
#[rstest::rstest]
#[case::aac("aac")]
#[case::flac("flac")]
fn responses_refuses_a_media_route_with_an_unsupported_audio_format(#[case] format: &str) {
	let mut model = openrouter_model(Some("responses"));
	model.modalities.push("audio".into());
	model.media_routes = vec![media_route(&["wav", format], None)];
	let error = model.validate_wire_api().unwrap_err().to_string();
	assert!(
		error.contains(&format!("a {format} media route")),
		"{error}"
	);
	model.wire_api = Some(WireApi::Chat);
	model.validate_wire_api().unwrap();
}

#[test]
fn input_formats_follow_the_model_wire_api() {
	use crate::provider::InputFormat;
	assert_eq!(
		InputFormat::for_model(&openrouter_model(None)),
		InputFormat::Chat
	);
	assert_eq!(
		InputFormat::for_model(&openrouter_model(Some("responses"))),
		InputFormat::Responses
	);
	assert_eq!(
		InputFormat::for_model(&plan_model(&["text"])),
		InputFormat::Responses
	);
}

/// ADR 0251: the wire API decides neither modality nor Cache Mode. The slug
/// allowlist still decides which models may declare explicit caching.
#[test]
fn responses_definitions_may_declare_audio_and_explicit_caching() {
	let mut model = openrouter_model(Some("responses"));
	model.modalities.push("audio".into());
	model.model_id = "anthropic/claude-fixture".into();
	model.cache_mode = Some(CacheMode::Explicit);
	model.validate_wire_api().unwrap();
	model.validate_cache_mode().unwrap();
	assert!(model.accepts_cache_breakpoints());
	model.model_id = "google/gemini-fixture".into();
	assert!(!model.accepts_cache_breakpoints());
	assert!(model.validate_cache_mode().is_err());
}

#[rstest::rstest]
fn pinned_media_admission_advertises_only_the_selected_route() {
	let mut model = plan_model(&["text", "image"]);
	model.provider = "openrouter".into();
	model.plan_connection = None;
	let now = chrono::Utc::now();
	let verified_at = now - chrono::Duration::minutes(1);
	let expires_at = now + chrono::Duration::hours(1);
	model.provider_route = Some(ProviderRouteEvidence {
		tag: "fixture/selected".into(),
		source: "approval".into(),
		verified_at,
		expires_at,
	});
	model.media_routes = [
		("fixture/selected", "image/png"),
		("fixture/other", "image/jpeg"),
	]
	.into_iter()
	.map(|(tag, format)| MediaRouteEvidence {
		compression_opt_out: None,
		tag: tag.into(),
		formats: vec![format.into()],
		source: "media probe".into(),
		verified_at,
		expires_at,
	})
	.collect();
	assert_eq!(
		model.current_media_input_routes(),
		vec![vec!["image/png".to_owned()]]
	);
	assert!(model.require_media_types(["image/png"]).is_ok());
	assert!(model.require_media_types(["image/jpeg"]).is_err());
}

#[test]
fn only_current_verified_openrouter_routes_can_supply_page_evidence() {
	use crate::provider::ContentPart;
	use uuid::Uuid;
	let parts = [ContentPart::Image {
		media_type: "image/png".into(),
		bytes: b"\x89PNG\r\n\x1a\nimage".to_vec(),
	}];
	let pin = Some((Uuid::from_u128(1), 2));
	let mut model = openrouter_model(None);
	model.modalities.push("image".into());
	let route = json!({
		"tag":"vendor/leaf", "source":"probe 7", "formats":["image/png"],
		"verified_at":"2025-01-01T00:00:00Z", "expires_at":"2100-01-01T00:00:00Z"
	});
	model
		.media_routes
		.push(serde_json::from_value(route.clone()).unwrap());
	// An existing media approval still permits dispatch and round-trips unchanged.
	assert!(model.has_current_media_route_for_parts(&parts));
	assert_eq!(serde_json::to_value(&model.media_routes[0]).unwrap(), route);
	assert!(!model.permits_delivery_evidence(&parts, pin));

	// Independent digests from the documented operator protocol.
	model.media_routes[0].compression_opt_out =
		Some("sha256:c51805daeccaee044b451dd8f71284c170575d22d8f8b0ab32a05ff21102fcb4".into());
	assert!(model.permits_delivery_evidence(&parts, pin));
	assert!(!model.permits_delivery_evidence(&parts, None));
	assert!(!model.permits_delivery_evidence(&parts, Some((Uuid::from_u128(2), 2))));
	assert!(!model.permits_delivery_evidence(&parts, Some((Uuid::from_u128(1), 3))));
	model.wire_api = Some(WireApi::Responses);
	assert!(!model.permits_delivery_evidence(&parts, pin));
	model.media_routes[0].compression_opt_out =
		Some("sha256:eb77b2cd574916f594b4d68ab574fd4aa51b2d93ca6bb17e188ee1eb0ead7e6e".into());
	assert!(model.permits_delivery_evidence(&parts, pin));
	let mut fallback = model.media_routes[0].clone();
	fallback.tag = "vendor/other".into();
	model.media_routes.push(fallback);
	assert!(!model.permits_delivery_evidence(&parts, pin));
	model.media_routes[1].formats = vec!["image/jpeg".into()];
	assert!(model.permits_delivery_evidence(&parts, pin));
	model.model_id = "vendor/changed".into();
	assert!(!model.permits_delivery_evidence(&parts, pin));
	model.model_id = "vendor/model".into();
	model.media_routes[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
	assert!(!model.permits_delivery_evidence(&parts, pin));
	assert!(plan_model(&["text", "image"]).permits_delivery_evidence(&parts, None));
}

fn cached_model(model_id: &str, cache_mode: Option<&str>) -> ModelConfig {
	let mut config = serde_json::json!({
		"provider": "openrouter",
		"model_id": model_id,
		"endpoint": "https://openrouter.ai/api/v1",
		"context_window": 100_000,
		"provider_max_output_tokens": 1024,
		"modalities": ["text"],
		"cost": {},
	});
	if let Some(mode) = cache_mode {
		config["cache_mode"] = serde_json::json!(mode);
	}
	serde_json::from_value(config).unwrap()
}

#[rstest::rstest]
#[case::claude("anthropic/claude-haiku-5.5", true)]
#[case::gpt_5_6("openai/gpt-5.6-sol", true)]
#[case::gpt_6("openai/gpt-6.1-terra", true)]
#[case::gpt_5_5("openai/gpt-5.5", false)]
#[case::gemini("google/gemini-3.8-flash", false)]
#[case::deepseek("deepseek/deepseek-v4.1-flash-1017", false)]
fn only_checked_routes_accept_breakpoints_or_default_to_them(
	#[case] model_id: &str,
	#[case] accepted: bool,
) {
	// A declaration alone never sends markers to a route nobody checked.
	assert_eq!(
		cached_model(model_id, Some("explicit")).accepts_cache_breakpoints(),
		accepted
	);
	assert_eq!(
		cached_model(model_id, Some("explicit"))
			.validate_cache_mode()
			.is_ok(),
		accepted
	);
	assert_eq!(
		cached_model(model_id, None).explicit_cache_by_default(),
		accepted
	);
}

#[rstest::rstest]
#[case::keyless_endpoint(
	"anthropic/claude-haiku-5.5",
	"endpoint",
	"http://127.0.0.1:11434/v1",
	false
)]
#[case::chat_api("anthropic/claude-haiku-5.5", "wire_api", "chat", true)]
#[case::probed_responses_api("anthropic/claude-haiku-5.5", "wire_api", "responses", true)]
#[case::unprobed_responses_api("anthropic/unprobed-fixture", "wire_api", "responses", false)]
#[case::unestablished_responses_api("anthropic/claude-sonnet-5.6", "wire_api", "responses", false)]
#[case::unestablished_chat_api("anthropic/claude-sonnet-5.6", "wire_api", "chat", true)]
fn only_a_checked_route_defaults_to_explicit_caching(
	#[case] model_id: &str,
	#[case] field: &str,
	#[case] value: &str,
	#[case] explicit: bool,
) {
	let mut config = serde_json::to_value(cached_model(model_id, None)).unwrap();
	config[field] = serde_json::json!(value);
	let config: ModelConfig = serde_json::from_value(config).unwrap();
	assert_eq!(config.explicit_cache_by_default(), explicit);
}

#[rstest::rstest]
#[case::explicit("openai/gpt-6.1-terra", Some("explicit"), true)]
#[case::declared_off("openai/gpt-6.1-terra", Some("none"), true)]
#[case::implicit_kept("openai/gpt-6.1-terra", Some("automatic"), false)]
#[case::omitted_keeps_stored_bytes("openai/gpt-6.1-terra", None, false)]
#[case::claude("anthropic/claude-haiku-5.5", Some("explicit"), false)]
fn explicit_mode_follows_the_slug_and_the_declaration(
	#[case] model_id: &str,
	#[case] cache_mode: Option<&str>,
	#[case] explicit_only: bool,
) {
	assert_eq!(
		cached_model(model_id, cache_mode).explicit_cache_only(),
		explicit_only
	);
}

/// Every reason a Cache Diagnostic can give, and the same answer for an Agent
/// that omits the field and one stored with `explicit` (ADR 0115).
#[rstest::rstest]
#[case::claude(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	CacheResolution::Markers
)]
#[case::gpt("openai/gpt-6.1-terra", Some("explicit"), CacheResolution::Markers)]
#[case::claude_undeclared("anthropic/claude-haiku-5.5", None, CacheResolution::Unsupported)]
#[case::claude_model_opt_out("anthropic/claude-haiku-5.5", Some("none"), CacheResolution::Off)]
#[case::gpt_model_opt_out("openai/gpt-6.1-terra", Some("none"), CacheResolution::Off)]
#[case::gpt_implicit("openai/gpt-6.1-terra", None, CacheResolution::ProviderAutomatic)]
#[case::gemini("google/gemini-3.8-flash", None, CacheResolution::ProviderAutomatic)]
#[case::gemini_none_changes_nothing(
	"google/gemini-3.8-flash",
	Some("none"),
	CacheResolution::ProviderAutomatic
)]
#[case::deepseek(
	"deepseek/deepseek-v4.1-flash-1017",
	None,
	CacheResolution::ProviderAutomatic
)]
#[case::declared_automatic("vendor/model", Some("automatic"), CacheResolution::ProviderAutomatic)]
#[case::unknown_route("vendor/model", None, CacheResolution::Unsupported)]
fn prompt_caching_follows_the_effective_model(
	#[case] model_id: &str,
	#[case] cache_mode: Option<&str>,
	#[case] expected: CacheResolution,
) {
	let model = cached_model(model_id, cache_mode);
	assert_eq!(model.resolve_prompt_cache(None), expected);
	assert_eq!(
		model.resolve_prompt_cache(Some(PromptCache::Explicit)),
		expected
	);
	assert_eq!(
		model.resolve_prompt_cache(Some(PromptCache::Off)),
		CacheResolution::Off
	);
}

#[test]
fn plan_and_keyless_routes_resolve_without_breakpoints() {
	assert_eq!(
		plan_model(&["text"]).resolve_prompt_cache(None),
		CacheResolution::ProviderAutomatic
	);
	// Its ID names a listed prefix, but the endpoint may be anything.
	let keyless = grant_model("openai_compatible", false, None);
	assert_eq!(
		keyless.resolve_prompt_cache(None),
		CacheResolution::Unsupported
	);
}

#[rstest::rstest]
#[case("anthropic/claude-haiku-5.5", "anthropic")]
#[case("openai/gpt-6.1-terra", "openai")]
#[case("google/gemini-3.8-flash", "google")]
#[case("deepseek/deepseek-v4.1-flash-1017", "deepseek")]
#[case("workspace-chosen/anything", "other")]
#[case("no-slash", "other")]
fn metric_family_stays_bounded(#[case] model_id: &str, #[case] family: &str) {
	assert_eq!(cached_model(model_id, None).metric_family(), family);
}

fn grant_model(provider: &str, credential: bool, cache_mode: Option<&str>) -> ModelConfig {
	let mut value = json!({
		"provider": provider,
		"model_id": "anthropic/claude-sonnet-4.6",
		"endpoint": "https://openrouter.ai/api/v1",
		"context_window": 32768,
		"provider_max_output_tokens": 1024,
		"modalities": ["text"],
		"cost": {},
	});
	if credential {
		value["provider_credential"] = json!("openrouter");
	}
	if let Some(mode) = cache_mode {
		value["cache_mode"] = json!(mode);
	}
	serde_json::from_value(value).unwrap()
}

/// A Keyless endpoint says so in `provider`; `openrouter` needs its
/// Provider Credential, and no Keyless route takes cache breakpoints (#1169).
#[rstest::rstest]
#[case::keyless("openai_compatible", false, None, None)]
#[case::byok("openrouter", true, Some("explicit"), None)]
#[case::keyless_openrouter("openrouter", false, None, Some("requires provider_credential"))]
#[case::keyless_with_credential("openai_compatible", true, None, Some("names neither"))]
#[case::keyless_explicit_cache(
	"openai_compatible",
	false,
	Some("explicit"),
	Some("explicit prompt caching")
)]
fn the_provider_names_its_grant(
	#[case] provider: &str,
	#[case] credential: bool,
	#[case] cache_mode: Option<&str>,
	#[case] refusal: Option<&str>,
) {
	let model = grant_model(provider, credential, cache_mode);
	match refusal {
		None => model.validate_provider_grant().unwrap(),
		Some(reason) => assert!(
			model
				.validate_provider_grant()
				.unwrap_err()
				.to_string()
				.contains(reason)
		),
	}
}

fn direct_model(provider: &str, extra: serde_json::Value) -> ModelConfig {
	let entry = Provider::parse(provider).unwrap();
	let mut value = json!({
		"provider": provider,
		"model_id": "fixture",
		"endpoint": entry.base_url(),
		"provider_credential": provider,
		"context_window": 32768,
		"provider_max_output_tokens": 1024,
		"modalities": ["text"],
		"cost": {},
	});
	for (key, field) in extra.as_object().unwrap() {
		value[key] = field.clone();
	}
	serde_json::from_value(value).unwrap()
}

#[rstest::rstest]
#[case("anthropic", CacheResolution::Off, false)]
#[case("google", CacheResolution::ProviderAutomatic, false)]
#[case("openai", CacheResolution::ProviderAutomatic, true)]
fn a_direct_model_is_called_as_its_maker_wants(
	#[case] provider: &str,
	#[case] unmarked: CacheResolution,
	#[case] responses: bool,
) {
	let model = direct_model(provider, json!({}));
	model.validate_provider_grant().unwrap();
	model.validate_direct_usage().unwrap();
	assert_eq!(model.direct_provider().unwrap().id(), provider);
	assert_eq!(model.metric_family(), provider);
	assert_eq!(model.model_family().unwrap().0, provider);
	assert_eq!(
		crate::provider::InputFormat::for_model(&model) == crate::provider::InputFormat::Responses,
		responses
	);
	// Anthropic caches what Aidash marks; the others cache by themselves.
	assert_eq!(model.accepts_cache_breakpoints(), provider == "anthropic");
	assert_eq!(model.supports_extended_cache_ttl(), provider == "anthropic");
	let plain = direct_model(provider, json!({"cache_mode": "none"}));
	assert!(!plain.accepts_cache_breakpoints());
	assert_eq!(plain.resolve_prompt_cache(None), unmarked);

	let mut keyless = model.clone();
	keyless.provider_credential = None;
	assert!(keyless.direct_provider().is_none());
	assert!(
		keyless
			.validate_provider_grant()
			.unwrap_err()
			.to_string()
			.contains("requires provider_credential")
	);
	for refused in [
		json!({"streaming": false}),
		json!({"modalities": ["text", "image"]}),
	] {
		assert!(
			direct_model(provider, refused)
				.validate_direct_usage()
				.is_err()
		);
	}
}

#[test]
fn keyless_routes_never_take_cache_breakpoints() {
	assert!(grant_model("openrouter", true, Some("explicit")).accepts_cache_breakpoints());
	let keyless = grant_model("openai_compatible", false, Some("explicit"));
	assert!(!keyless.accepts_cache_breakpoints());
	assert!(keyless.validate_cache_mode().is_err());
	let mut gpt = grant_model("openai_compatible", false, Some("none"));
	gpt.model_id = "openai/gpt-6".into();
	assert!(!gpt.explicit_cache_only());
}

/// A Keyless model copied into a Binding snapshot before registry/0083 reads as
/// `openai_compatible` without its OpenRouter-only keys; granted models keep
/// their provider (#1169).
#[test]
fn stored_keyless_openrouter_models_read_as_openai_compatible() {
	let stored = |grant: Option<(&str, &str)>| {
		let mut value = json!({
			"provider": "openrouter",
			"model_id": "anthropic/claude-fixture",
			"endpoint": "https://example.com/v1",
			"context_window": 128000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cache_mode": "explicit",
			"cost": {},
		});
		match grant {
			Some((key, slot)) => value[key] = json!(slot),
			// Removed before decoding, so its shape is never checked.
			None => value["provider_route"] = json!({"legacy": true}),
		}
		value
	};
	let keyless = ModelConfig::from_stored(stored(None)).unwrap();
	assert_eq!(keyless.provider, OPENAI_COMPATIBLE);
	assert!(!keyless.is_openrouter());
	assert!(!keyless.accepts_cache_breakpoints());
	let granted = ModelConfig::from_stored(stored(Some(("provider_credential", "openrouter"))));
	assert_eq!(granted.unwrap().provider, "openrouter");
}

#[test]
fn stored_models_keep_the_best_known_provider_maximum() {
	for (legacy, provider) in [(Some(1024), None), (Some(1024), Some(8192)), (None, None)] {
		let mut config = json!({
			"provider": "openai_compatible",
			"model_id": "fixture",
			"endpoint": "https://provider.invalid/v1",
			"context_window": 16384,
			"provider_max_output_tokens": provider,
			"modalities": ["text"],
			"cost": {}
		});
		if let Some(legacy) = legacy {
			config["max_output_tokens"] = json!(legacy);
		}
		assert_eq!(
			serde_json::from_value::<ModelConfig>(config.clone()).is_err(),
			legacy.is_some()
		);
		let admitted = ModelConfig::from_stored(config).unwrap();
		assert_eq!(admitted.provider_max_output_tokens, provider.or(legacy));
		assert!(
			serde_json::to_value(admitted)
				.unwrap()
				.get("max_output_tokens")
				.is_none()
		);
	}
}

/// Each wire route has its own Exposure Entry switch, and none is on until its
/// live probe passes (ADR 0188).
#[rstest::rstest]
#[case::anthropic_chat(
	"openrouter",
	None,
	"anthropic/claude-haiku-5.5",
	Some(ExposureRoute::OpenRouterChatAnthropic)
)]
#[case::other_chat(
	"openrouter",
	None,
	"openai/gpt-6.1-terra",
	Some(ExposureRoute::OpenRouterChat)
)]
#[case::responses(
	"openrouter",
	Some("responses"),
	"openai/gpt-6.1-terra",
	Some(ExposureRoute::OpenRouterResponses)
)]
#[case::keyless("openai_compatible", None, "anthropic/claude-haiku-5.5", None)]
fn exposure_routes_are_off_until_probed(
	#[case] provider: &str,
	#[case] wire_api: Option<&str>,
	#[case] model_id: &str,
	#[case] route: Option<ExposureRoute>,
) {
	let mut config = grant_model(provider, provider == "openrouter", None);
	config.model_id = model_id.into();
	if wire_api.is_some() {
		config.wire_api = Some(WireApi::Responses);
	}
	assert_eq!(config.exposure_route(), route);
	assert_eq!(
		config.supports_in_history_exposure(),
		route.is_some_and(|route| IN_HISTORY_EXPOSURE_ROUTES.contains(&route))
	);
	assert!(
		IN_HISTORY_EXPOSURE_ROUTES.is_empty(),
		"no route is enabled before its probe"
	);
}

#[rstest::rstest]
#[case::below_automatic_ceiling(272_000, None, 272_000)]
#[case::at_automatic_ceiling(400_000, None, 400_000)]
#[case::above_automatic_ceiling(872_000, None, 400_000)]
#[case::maximum_on_smaller_window(272_000, Some(json!("maximum")), 272_000)]
#[case::maximum_on_large_window(872_000, Some(json!("maximum")), 872_000)]
#[case::custom_equal_to_window(272_000, Some(json!(272_000)), 272_000)]
#[case::custom_positive(872_000, Some(json!(500_000)), 500_000)]
#[case::custom_one(272_000, Some(json!(1)), 1)]
#[case::null_uses_automatic(872_000, Some(Value::Null), 400_000)]
fn compaction_threshold_resolves_per_setting_and_context_window(
	#[case] context_window: usize,
	#[case] threshold: Option<Value>,
	#[case] expected: usize,
) {
	let mut raw = json!({
		"provider": "openrouter",
		"model_id": "openai/gpt-5.4",
		"endpoint": "https://openrouter.ai/api/v1",
		"provider_credential": "openrouter",
		"context_window": context_window,
		"provider_max_output_tokens": 128_000,
		"modalities": ["text"],
		"cost": {},
	});
	if let Some(value) = &threshold {
		raw["compaction_threshold"] = value.clone();
	}
	let model: ModelConfig = serde_json::from_value(raw.clone()).unwrap();
	model.validate_compaction_threshold().unwrap();
	assert_eq!(model.compaction_threshold(), expected);
	let serialized = serde_json::to_value(&model).unwrap();
	match threshold {
		None | Some(Value::Null) => assert!(serialized.get("compaction_threshold").is_none()),
		Some(value) => assert_eq!(serialized["compaction_threshold"], value),
	}
	let stored = ModelConfig::from_stored(raw).unwrap();
	assert_eq!(stored.compaction_threshold(), expected);
}

#[rstest::rstest]
#[case::zero(272_000, json!(0))]
#[case::above_window(272_000, json!(272_001))]
fn compaction_threshold_rejects_zero_or_values_above_context_window(
	#[case] context_window: usize,
	#[case] threshold: Value,
) {
	let model: ModelConfig = serde_json::from_value(json!({
		"provider": "chatgpt",
		"model_id": "gpt-fixture",
		"endpoint": "https://api.openai.com/v1",
		"plan_connection": "chatgpt",
		"context_window": context_window,
		"provider_max_output_tokens": 128_000,
		"modalities": ["text"],
		"cost": {},
		"compaction_threshold": threshold,
	}))
	.unwrap();
	assert!(model.validate_compaction_threshold().is_err());
}

#[rstest::rstest]
#[case::automatic_string(json!("automatic"))]
#[case::unknown_string(json!("custom"))]
#[case::negative(json!(-1))]
#[case::float(json!(272000.5))]
#[case::boolean(json!(true))]
#[case::numeric_string(json!("272000"))]
fn compaction_threshold_rejects_invalid_wire_representations(#[case] threshold: Value) {
	let raw = json!({
		"provider": "openai_compatible",
		"model_id": "fixture",
		"endpoint": "https://example.test/v1",
		"context_window": 272_000,
		"provider_max_output_tokens": 4096,
		"modalities": ["text"],
		"cost": {},
		"compaction_threshold": threshold,
	});
	assert!(serde_json::from_value::<ModelConfig>(raw).is_err());
}

#[rstest::rstest]
#[case::claude_opus(
	"openrouter",
	Some("openrouter"),
	None,
	"anthropic/claude-opus-4.1",
	None,
	Some("anthropic")
)]
#[case::claude_sonnet(
	"openrouter",
	Some("openrouter"),
	None,
	"anthropic/claude-sonnet-4.5",
	None,
	Some("anthropic")
)]
#[case::gpt_6_3(
	"openrouter",
	Some("openrouter"),
	None,
	"openai/gpt-6.3-astra",
	None,
	Some("openai")
)]
#[case::gpt_6_1(
	"openrouter",
	Some("openrouter"),
	None,
	"openai/gpt-6.1-terra",
	None,
	Some("openai")
)]
#[case::google(
	"openrouter",
	Some("openrouter"),
	None,
	"google/gemini-3-flash",
	None,
	Some("google")
)]
#[case::deepseek(
	"openrouter",
	Some("openrouter"),
	None,
	"deepseek/deepseek-v4",
	None,
	Some("deepseek")
)]
#[case::qwen(
	"openrouter",
	Some("openrouter"),
	None,
	"qwen/qwen3-coder",
	None,
	Some("qwen")
)]
#[case::meta_llama(
	"openrouter",
	Some("openrouter"),
	None,
	"meta-llama/llama-4-maverick",
	None,
	Some("meta")
)]
#[case::mistral(
	"openrouter",
	Some("openrouter"),
	None,
	"mistralai/mistral-large",
	None,
	Some("mistral")
)]
#[case::xai(
	"openrouter",
	Some("openrouter"),
	None,
	"x-ai/grok-4",
	None,
	Some("xai")
)]
#[case::cohere(
	"openrouter",
	Some("openrouter"),
	None,
	"cohere/command-a",
	None,
	Some("cohere")
)]
#[case::other_vendor(
	"openrouter",
	Some("openrouter"),
	None,
	"Custom_Vendor/model-1",
	None,
	Some("custom_vendor")
)]
#[case::plan_chatgpt("chatgpt", None, Some("chatgpt"), "gpt-5.4", None, Some("openai"))]
#[case::keyless_undeclared(
	"openai_compatible",
	None,
	None,
	"anthropic/claude-sonnet-4.5",
	None,
	None
)]
#[case::keyless_declared(
	"openai_compatible",
	None,
	None,
	"local-qwen",
	Some("qwen"),
	Some("qwen")
)]
fn model_family_derives_vendor_or_declared_keyless_family(
	#[case] provider: &str,
	#[case] provider_credential: Option<&str>,
	#[case] plan_connection: Option<&str>,
	#[case] model_id: &str,
	#[case] model_family: Option<&str>,
	#[case] expected: Option<&str>,
) {
	let mut raw = json!({
		"provider": provider,
		"model_id": model_id,
		"endpoint": "https://example.test/v1",
		"context_window": 128_000,
		"provider_max_output_tokens": 4096,
		"modalities": ["text"],
		"cost": {},
	});
	if let Some(cred) = provider_credential {
		raw["provider_credential"] = json!(cred);
	}
	if let Some(plan) = plan_connection {
		raw["plan_connection"] = json!(plan);
	}
	if let Some(family) = model_family {
		raw["model_family"] = json!(family);
	}
	let config = ModelConfig::from_stored(raw).unwrap();
	config.validate_model_family().unwrap();
	assert_eq!(config.model_family().as_deref(), expected);
	let serialized = serde_json::to_value(&config).unwrap();
	match model_family {
		None => assert!(serialized.get("model_family").is_none()),
		Some(family) => assert_eq!(serialized["model_family"], family),
	}
}

#[rstest::rstest]
#[case::padded("openai_compatible", None, None, Some(" anthropic "))]
#[case::uppercase("openai_compatible", None, None, Some("Anthropic"))]
#[case::empty("openai_compatible", None, None, Some("   "))]
#[case::slash("openai_compatible", None, None, Some("anthropic/claude"))]
#[case::too_long(
	"openai_compatible",
	None,
	None,
	Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
)]
#[case::openrouter_disallowed("openrouter", Some("openrouter"), None, Some("anthropic"))]
#[case::plan_disallowed("chatgpt", None, Some("chatgpt"), Some("openai"))]
fn validate_model_family_rejects_invalid_and_non_keyless_models(
	#[case] provider: &str,
	#[case] provider_credential: Option<&str>,
	#[case] plan_connection: Option<&str>,
	#[case] model_family: Option<&str>,
) {
	let mut raw = json!({
		"provider": provider,
		"model_id": "fixture/model",
		"endpoint": "https://example.test/v1",
		"context_window": 128_000,
		"provider_max_output_tokens": 4096,
		"modalities": ["text"],
		"cost": {},
	});
	if let Some(cred) = provider_credential {
		raw["provider_credential"] = json!(cred);
	}
	if let Some(plan) = plan_connection {
		raw["plan_connection"] = json!(plan);
	}
	if let Some(family) = model_family {
		raw["model_family"] = json!(family);
	}
	let config: ModelConfig = serde_json::from_value(raw).unwrap();
	assert!(config.validate_model_family().is_err());
}

#[rstest::rstest]
#[case::anthropic_auto_long(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	None,
	None,
	true,
	Some(ResolvedCacheTtl::OneHour)
)]
#[case::anthropic_auto_short(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	None,
	Some(PromptCacheTtl::Auto),
	false,
	Some(ResolvedCacheTtl::FiveMinutes)
)]
#[case::anthropic_override_5m(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	None,
	Some(PromptCacheTtl::FiveMinutes),
	true,
	Some(ResolvedCacheTtl::FiveMinutes)
)]
#[case::anthropic_override_1h(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	None,
	Some(PromptCacheTtl::OneHour),
	false,
	Some(ResolvedCacheTtl::OneHour)
)]
#[case::anthropic_agent_opted_out(
	"anthropic/claude-haiku-5.5",
	Some("explicit"),
	Some(PromptCache::Off),
	Some(PromptCacheTtl::OneHour),
	true,
	None
)]
#[case::openai_gpt6_clamps_1h_to_5m(
	"openai/gpt-6.1-terra",
	Some("explicit"),
	None,
	Some(PromptCacheTtl::OneHour),
	true,
	Some(ResolvedCacheTtl::FiveMinutes)
)]
#[case::openai_gpt56_clamps_auto_long_to_5m(
	"openai/gpt-5.6-codex",
	Some("explicit"),
	None,
	None,
	true,
	Some(ResolvedCacheTtl::FiveMinutes)
)]
#[case::gemini_automatic_ignores_1h(
	"google/gemini-3.8-flash",
	None,
	None,
	Some(PromptCacheTtl::OneHour),
	true,
	None
)]
#[case::unsupported_ignores_1h(
	"vendor/model",
	None,
	None,
	Some(PromptCacheTtl::OneHour),
	true,
	None
)]
fn prompt_cache_ttl_resolves_per_role_and_clamps_non_anthropic_routes(
	#[case] model_id: &str,
	#[case] cache_mode: Option<&str>,
	#[case] agent_cache: Option<PromptCache>,
	#[case] agent_ttl: Option<PromptCacheTtl>,
	#[case] long_lived_role: bool,
	#[case] expected: Option<ResolvedCacheTtl>,
) {
	let model = cached_model(model_id, cache_mode);
	assert_eq!(
		model.resolve_prompt_cache_ttl(agent_cache, agent_ttl, long_lived_role),
		expected
	);
	let expected_standalone = (expected.is_some()).then_some(ResolvedCacheTtl::FiveMinutes);
	assert_eq!(
		model.resolve_standalone_prompt_cache_ttl(agent_cache),
		expected_standalone
	);
}

#[test]
fn a_model_family_is_a_short_lowercase_name() {
	let family = ModelFamily::parse("acme-labs").unwrap();
	assert_eq!(
		(family.as_str(), family.as_ref(), &*family),
		("acme-labs", "acme-labs", "acme-labs")
	);
	assert_eq!(family.to_string(), "acme-labs");
	assert_eq!(String::from(family.clone()), "acme-labs");
	assert_eq!(
		ModelFamily::try_from("acme-labs".to_owned()).unwrap(),
		family
	);
	for name in ["", " acme", "Acme", "acme labs", &"a".repeat(65)] {
		assert!(ModelFamily::try_from(name.to_owned()).is_err(), "{name:?}");
	}
}

#[test]
fn time_limits_have_defaults_and_refuse_zero() {
	let model = openrouter_model(None);
	assert_eq!(model.request_timeout().unwrap(), Duration::from_secs(900));
	assert_eq!(
		model.stream_stall_timeout().unwrap(),
		Duration::from_secs(120)
	);
	let with = |field: &str, seconds: u32| {
		let mut value = serde_json::to_value(&model).unwrap();
		value[field] = json!(seconds);
		serde_json::from_value::<ModelConfig>(value).unwrap()
	};
	assert!(with("request_timeout_secs", 0).request_timeout().is_err());
	assert_eq!(
		with("request_timeout_secs", 3600)
			.request_timeout()
			.unwrap(),
		Duration::from_secs(3600)
	);
	let refused = with("request_timeout_secs", 3601).request_timeout();
	assert!(refused.unwrap_err().to_string().contains("at most 3600"));
	// A Keyless endpoint may be as slow as its owner wants.
	let mut keyless = grant_model("openai_compatible", false, None);
	keyless.request_timeout_secs = Some(3601);
	assert_eq!(
		keyless.request_timeout().unwrap(),
		Duration::from_secs(3601)
	);
	assert!(
		with("stream_stall_timeout_secs", 0)
			.stream_stall_timeout()
			.is_err()
	);
}

#[test]
fn a_recipient_must_accept_every_selected_medium() {
	let refused = |model: &ModelConfig, media: &[&str]| {
		model
			.require_media_types(media.iter().copied())
			.unwrap_err()
			.to_string()
	};
	let plan = plan_model(&["text", "image"]);
	plan.require_media_types(["text/plain", "application/pdf"])
		.unwrap();
	plan.require_media_types(["image/png", "image/webp"])
		.unwrap();
	assert!(refused(&plan, &["audio/wav"]).contains("does not support audio"));
	assert!(refused(&plan, &["image/svg+xml"]).contains("unsupported model media type"));

	let mut routed = openrouter_model(None);
	routed.modalities = vec!["text".into(), "image".into()];
	assert!(refused(&routed, &["image/png"]).contains("no current media route"));
	routed.media_routes = vec![media_route(&["image/png"], None)];
	let now = chrono::Utc::now();
	routed.media_routes[0].verified_at = now - chrono::Duration::minutes(1);
	routed.media_routes[0].expires_at = now + chrono::Duration::hours(1);
	routed.require_media_types(["image/png"]).unwrap();
	// One route must take every format of the request.
	assert!(refused(&routed, &["image/png", "image/gif"]).contains("every selected format"));
	assert!(routed.has_current_media_route_for_parts(&[]));
}
