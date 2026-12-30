use super::*;
use crate::tenant::{TenantKind, fixtures};
use rstest::rstest;

const REDIRECT: &str = "http://127.0.0.1:43123/auth/callback";
const OWNER: IdentityId = IdentityId::new(Uuid::from_u128(0xa));
const OTHER: IdentityId = IdentityId::new(Uuid::from_u128(0xb));

fn tenant(kind: TenantKind) -> Tenant {
	fixtures::tenant(0xc, kind, OWNER)
}

fn scope() -> Scope {
	Scope::of(&tenant(TenantKind::Personal), OWNER).unwrap()
}

#[test]
fn unavailable_reasons_read_as_guidance_and_keep_their_codes() {
	for (reason, code, next_step) in [
		(
			Unavailable::NeedsPostgresSecretStore,
			"needs_postgres_secret_store",
			"PostgreSQL Secret Store",
		),
		(
			Unavailable::ForbiddenByDeployment,
			"forbidden_by_deployment",
			"This Deployment forbids",
		),
	] {
		assert!(
			reason.to_string().contains(next_step),
			"{reason}: the message names the next step"
		);
		assert_eq!(
			serde_json::to_value(reason).unwrap(),
			serde_json::json!(code)
		);
	}
}

fn connection(state: State) -> PlanConnection {
	let now = Utc::now();
	PlanConnection {
		id: Uuid::now_v7(),
		tenant_id: scope().tenant_id(),
		owner_identity_id: OWNER,
		provider: Provider::Chatgpt,
		client_id: "oaiapp_fixture".into(),
		account: "user-fixture".into(),
		secret_resource: "aidash-store/plan-connections/fixture".into(),
		pinned_version: Some("aidash-store/plan-connections/fixture/versions/1".into()),
		state,
		access_expires_at: now + Duration::hours(1),
		earliest_refresh_at: None,
		refresh_expires_at: now + refresh_lifetime(),
		connected_at: now,
		refreshed_at: None,
		revision: 1,
	}
}

#[rstest]
#[case(
	429,
	Some("subscription_sharing_usage_limit_exceeded"),
	Disposition::Fail(Failure::UsageLimit)
)]
#[case(
	503,
	Some("subscription_sharing_usage_unavailable"),
	Disposition::Transient
)]
#[case(
	503,
	Some("subscription_sharing_user_unavailable"),
	Disposition::Transient
)]
#[case(
	403,
	Some("subscription_sharing_user_not_eligible"),
	Disposition::MarkIneligible
)]
#[case(
	401,
	Some("subscription_sharing_invalid_user"),
	Disposition::RefreshThenReconnect
)]
#[case(
	403,
	Some("subscription_sharing_route_not_supported"),
	Disposition::Fail(Failure::Misconfigured)
)]
#[case(
	403,
	Some("chatpass_v2_scope_not_authorized"),
	Disposition::Fail(Failure::Misconfigured)
)]
#[case(
	403,
	Some("chatpass_v2_invalid_authorization_context"),
	Disposition::Fail(Failure::Misconfigured)
)]
// Pre-stream failures may carry only `{"detail": ...}`: the status decides.
#[case(401, None, Disposition::RefreshThenReconnect)]
#[case(403, None, Disposition::Fail(Failure::Restricted))]
#[case(503, None, Disposition::Transient)]
// A 429 without the usage-limit code is an ordinary rate limit, retried.
#[case(429, None, Disposition::Transient)]
#[case(418, Some("unknown_code"), Disposition::Fail(Failure::Misconfigured))]
fn plan_errors_follow_openais_recovery_table(
	#[case] status: u16,
	#[case] code: Option<&str>,
	#[case] expected: Disposition,
) {
	assert_eq!(classify(status, code, None), expected);
}

#[rstest]
#[case(Some("model"), Unsupported::Model)]
#[case(Some("tools[0].type"), Unsupported::Tools)]
#[case(Some("input[1].content"), Unsupported::Input)]
#[case(Some("reasoning.effort"), Unsupported::Reasoning)]
#[case(Some("service_tier"), Unsupported::Other)]
#[case(None, Unsupported::Other)]
fn unsupported_capabilities_name_a_fixed_class(
	#[case] param: Option<&str>,
	#[case] expected: Unsupported,
) {
	assert_eq!(
		classify(
			400,
			Some("subscription_sharing_unsupported_capability"),
			param
		),
		Disposition::Fail(Failure::Unsupported(expected))
	);
}

#[test]
fn usage_limit_message_links_to_chatgpt_usage_settings() {
	let message = Failure::UsageLimit.to_string();
	assert!(message.starts_with("usage limit reached"));
	assert!(message.contains(USAGE_SETTINGS_URL));
}

#[rstest]
#[case("invalid_grant", true)]
#[case("invalid_refresh_token", true)]
#[case("token_expired", true)]
#[case("refresh_token_expired", true)]
#[case("refresh_token_invalidated", true)]
#[case("refresh_token_reused", true)]
#[case("invalid_client", false)]
#[case("server_error", false)]
fn only_unusable_refresh_tokens_end_the_grant(#[case] code: &str, #[case] terminal: bool) {
	assert_eq!(refresh_is_terminal(Some(code)), terminal);
	assert!(!refresh_is_terminal(None));
}

#[test]
fn plan_usage_needs_the_direct_token_scope() {
	assert!(grants_plan_usage(
		"openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
	));
	assert!(!grants_plan_usage("openid profile email offline_access"));
	assert!(!grants_plan_usage("chatgpt.tokens.use.direct.extra"));
}

#[test]
fn redirect_uris_use_the_loopback_address_and_callback_path() {
	assert_eq!(redirect_uri(43123).unwrap(), REDIRECT);
	assert!(redirect_uri(0).is_err());
	assert_eq!(
		redirect_uri(PASTE_PORT).unwrap(),
		"http://127.0.0.1:1457/auth/callback"
	);
	assert_ne!(PASTE_PORT, 1455, "Codex CLI listens on 1455");
}

#[test]
fn host_ids_are_uuid_urns_of_random_uuids() {
	let id = Uuid::new_v4();
	assert_eq!(host_id(id).unwrap(), format!("urn:uuid:{id}"));
	assert!(host_id(Uuid::now_v7()).is_err());
}

#[test]
fn callbacks_carry_code_state_and_the_issued_client() {
	let callback = parse_callback(
		"http://127.0.0.1:43123/auth/callback?code=abc&state=xyz&client_id=oaiapp_123",
		REDIRECT,
	)
	.unwrap();
	assert_eq!(callback.state, "xyz");
	assert_eq!(
		callback.result,
		CallbackResult::Code {
			code: "abc".into(),
			client_id: Some("oaiapp_123".into())
		}
	);
	// Surrounding whitespace from a paste is ignored.
	let reauthorized = parse_callback(
		" http://127.0.0.1:43123/auth/callback?state=s&code=c \n",
		REDIRECT,
	)
	.unwrap();
	assert_eq!(
		reauthorized.result,
		CallbackResult::Code {
			code: "c".into(),
			client_id: None
		}
	);
}

#[test]
fn declined_and_failed_consents_never_reach_an_exchange() {
	let denied = parse_callback(
		"http://127.0.0.1:43123/auth/callback?error=access_denied&state=s",
		REDIRECT,
	)
	.unwrap();
	assert_eq!(denied.result, CallbackResult::Denied);
	let failed = parse_callback(
		"http://127.0.0.1:43123/auth/callback?error=server_error&state=s&code=c",
		REDIRECT,
	)
	.unwrap();
	assert_eq!(failed.result, CallbackResult::Failed);
}

#[rstest]
#[case("http://localhost:43123/auth/callback?code=c&state=s")]
#[case("http://127.0.0.1:43124/auth/callback?code=c&state=s")]
#[case("http://127.0.0.1/auth/callback?code=c&state=s")]
#[case("https://127.0.0.1:43123/auth/callback?code=c&state=s")]
#[case("http://127.0.0.1:43123/callback?code=c&state=s")]
#[case("http://127.0.0.1:43123/auth/callback?code=c&state=s#fragment")]
#[case("http://user@127.0.0.1:43123/auth/callback?code=c&state=s")]
#[case("http://127.0.0.1:43123/auth/callback?code=c")]
#[case("http://127.0.0.1:43123/auth/callback?state=s")]
#[case("http://127.0.0.1:43123/auth/callback?code=c&state=s&state=t")]
#[case("http://127.0.0.1:43123/auth/callback?code=c&state=s&client_id=bad%20id")]
#[case("https://aidash.example/auth/callback?code=c&state=s")]
#[case("not a url")]
#[case("")]
fn other_urls_are_refused_before_their_parameters_are_read(#[case] url: &str) {
	assert!(parse_callback(url, REDIRECT).is_err());
}

#[test]
fn oversized_callbacks_are_refused() {
	let url = format!(
		"http://127.0.0.1:43123/auth/callback?state=s&code={}",
		"a".repeat(MAX_CALLBACK_BYTES)
	);
	assert!(parse_callback(&url, REDIRECT).is_err());
}

#[test]
fn reauthorization_keeps_the_saved_client() {
	assert_eq!(issued_client(None, Some("oaiapp_1")).unwrap(), "oaiapp_1");
	// A first registration must return an issued client.
	assert!(issued_client(None, None).is_err());
	assert!(issued_client(None, Some(DYNAMIC_CLIENT)).is_err());
	assert_eq!(issued_client(Some("oaiapp_1"), None).unwrap(), "oaiapp_1");
	assert_eq!(
		issued_client(Some("oaiapp_1"), Some("oaiapp_1")).unwrap(),
		"oaiapp_1"
	);
	assert!(issued_client(Some("oaiapp_1"), Some("oaiapp_2")).is_err());
}

#[test]
fn only_active_connections_with_live_refresh_tokens_serve_calls() {
	let now = Utc::now();
	let active = connection(State::Active);
	assert_eq!(
		active.require_usable(scope(), now).unwrap(),
		"aidash-store/plan-connections/fixture/versions/1"
	);
	let mut idle = connection(State::Active);
	idle.refresh_expires_at = now - Duration::seconds(1);
	assert_eq!(
		idle.require_usable(scope(), now),
		Err(Failure::NeedsReconnection)
	);
	let mut unpinned = connection(State::Active);
	unpinned.pinned_version = None;
	assert_eq!(
		unpinned.require_usable(scope(), now),
		Err(Failure::NeedsReconnection)
	);
	assert_eq!(
		connection(State::NeedsReconnection).require_usable(scope(), now),
		Err(Failure::NeedsReconnection)
	);
	assert_eq!(
		connection(State::Ineligible).require_usable(scope(), now),
		Err(Failure::Ineligible)
	);
}

#[test]
fn calls_refresh_tokens_shortly_before_they_expire() {
	let now = Utc::now();
	let mut value = connection(State::Active);
	assert!(!value.needs_refresh(now));
	value.access_expires_at = now + Duration::seconds(REFRESH_MARGIN_SECONDS);
	assert!(value.needs_refresh(now));
	value.access_expires_at = now - Duration::seconds(1);
	assert!(value.needs_refresh(now));
}

/// OpenAI's `earliest_refresh_at` defers a refresh while the access token
/// still works; an expired token is refreshed regardless.
#[test]
fn refreshes_wait_for_the_earliest_refresh_time() {
	let now = Utc::now();
	let mut value = connection(State::Active);
	value.access_expires_at = now + Duration::seconds(REFRESH_MARGIN_SECONDS);
	value.earliest_refresh_at = Some(now + Duration::seconds(30));
	assert!(!value.may_refresh(now));
	assert!(!value.needs_refresh(now));
	value.earliest_refresh_at = Some(now);
	assert!(value.may_refresh(now));
	assert!(value.needs_refresh(now));
	value.earliest_refresh_at = Some(now + Duration::seconds(30));
	value.access_expires_at = now;
	assert!(value.needs_refresh(now));
}

#[test]
fn revisions_detect_stale_writers() {
	let value = connection(State::Active);
	assert!(value.check_revision(1).is_ok());
	assert!(value.check_revision(0).is_err());
}

/// A plan pays for every Workspace of its person's Personal Tenant. It never pays in a Shared
/// Tenant, not even for its Owner's own Runs there, nor for anybody else (ADR 0285).
#[test]
fn a_plan_serves_all_workspaces_of_its_persons_personal_tenant_and_nothing_else() {
	for (kind, person) in [(TenantKind::Shared, OWNER), (TenantKind::Personal, OTHER)] {
		let refused = Scope::of(&tenant(kind), person).unwrap_err();
		assert_eq!(
			refused.forbidden_reason(),
			Some(ForbiddenReason::WrongScope)
		);
	}
	let home = tenant(TenantKind::Personal);
	for id in [1, 2] {
		scope()
			.require_workspace(&fixtures::workspace(id, &home))
			.unwrap();
	}
	let other = fixtures::tenant(0xd, TenantKind::Personal, OWNER);
	let refused = scope()
		.require_workspace(&fixtures::workspace(1, &other))
		.unwrap_err();
	assert_eq!(
		refused.forbidden_reason(),
		Some(ForbiddenReason::WrongScope)
	);

	// A row of another Tenant gives nothing to this scope.
	let mut elsewhere = connection(State::Active);
	elsewhere.tenant_id = other.id;
	assert_eq!(
		elsewhere.require_usable(scope(), Utc::now()),
		Err(Failure::NotConnected)
	);
}

#[test]
fn pins_hold_only_the_account_they_were_admitted_for() {
	let mut value = connection(State::Active);
	let pin = value.pin();
	assert!(value.holds(&pin));
	// A reconnection to another ChatGPT account keeps the connection's id, but not the pins
	// admitted before it.
	value.account = "another-user".into();
	assert!(!value.holds(&pin));
	assert!(value.holds(&value.pin()));
	assert!(!connection(State::Active).holds(&pin));
}
