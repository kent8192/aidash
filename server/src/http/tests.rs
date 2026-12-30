use super::{
	MAX_RATE_BUCKETS, PRUNE_INTERVAL, Protection, ProxyNetwork, Settings, mark_sensitive_headers,
	private_response,
};
use futures_util::StreamExt as _;
use http::{HeaderValue, header};
use reinhardt::server::{RequestAdmission, RequestHead};
use reinhardt::{Request, Response};
use rstest::rstest;
use std::time::{Duration, Instant};

#[test]
fn rate_buckets_remain_bounded_without_scanning_on_every_admission() {
	let protection = Protection::new(Settings::default());
	for id in 0..MAX_RATE_BUCKETS {
		assert!(protection.admit(format!("auth:{id}"), 2, Duration::from_secs(60)));
	}
	assert!(!protection.admit("auth:overflow".into(), 2, Duration::from_secs(60)));
	assert!(protection.admit("auth:0".into(), 2, Duration::from_secs(60)));
	{
		let mut buckets = protection.buckets.lock().unwrap();
		assert_eq!(buckets.entries.len(), MAX_RATE_BUCKETS);
		for bucket in buckets.entries.values_mut() {
			bucket.updated = Instant::now() - Duration::from_secs(121);
		}
		buckets.admissions = PRUNE_INTERVAL - 1;
	}
	assert!(protection.admit("auth:new".into(), 2, Duration::from_secs(60)));
	assert_eq!(protection.buckets.lock().unwrap().entries.len(), 1);
}

/// A full map of expired buckets is pruned before a new key is refused,
/// even between periodic prunes.
#[test]
fn expired_buckets_never_lock_new_callers_out() {
	let protection = Protection::new(Settings::default());
	for id in 0..MAX_RATE_BUCKETS {
		assert!(protection.admit(format!("auth:{id}"), 2, Duration::from_secs(60)));
	}
	{
		let mut buckets = protection.buckets.lock().unwrap();
		for bucket in buckets.entries.values_mut() {
			bucket.updated = Instant::now() - Duration::from_secs(121);
		}
		buckets.admissions = 1;
		buckets.pruned_at = None;
	}
	assert!(protection.admit("auth:new".into(), 2, Duration::from_secs(60)));
	assert_eq!(protection.buckets.lock().unwrap().entries.len(), 1);
}

#[test]
fn federation_commands_keep_the_senders_budget_but_other_routes_keep_the_default() {
	let default = Duration::from_secs(30);
	assert_eq!(
		super::response_timeout("/federation/v0.1/scoped/execution/commands", default),
		aidash_application::federation::authority::HOME_COMMAND_TIMEOUT
	);
	// A single-call Home path and a non-Federation route stay at the default.
	assert_eq!(
		super::response_timeout("/federation/v0.1/scoped/execution/grants/describe", default),
		default
	);
	assert_eq!(super::response_timeout("/api/tasks/1", default), default);
	// A deployment that configured a longer deadline keeps it.
	let longer = Duration::from_secs(120);
	assert_eq!(
		super::response_timeout("/federation/v0.1/scoped/execution/commands", longer),
		longer
	);
	// A peer discovery read must be allowed the sender's composite budget even
	// when the deployment configured a shorter general deadline.
	let shorter = Duration::from_secs(10);
	assert_eq!(
		super::response_timeout("/federation/v0.1/scoped/discover", shorter),
		aidash_application::federation::authority::PEER_DISCOVERY_TIMEOUT
	);
	assert_eq!(
		super::response_timeout("/federation/v0.1/scoped/task-models", shorter),
		shorter
	);
}

#[tokio::test]
async fn body_admission_owns_the_request_slot_and_uses_route_limits() {
	assert_eq!(
		super::request_body_limit(&http::Method::POST, "/api/agents/personal"),
		12 * 1024 * 1024
	);
	assert_eq!(
		super::request_body_limit(&http::Method::PUT, "/api/workbench/drafts/123"),
		12 * 1024 * 1024
	);
	assert_eq!(
		super::request_body_limit(&http::Method::POST, "/api/workbench/drafts/123/register"),
		super::BODY_LIMIT
	);
	let protection = Protection::new(Settings {
		concurrency: 1,
		..Default::default()
	});
	let method = http::Method::POST;
	let headers = http::HeaderMap::new();
	let uri = "/api/threads/scoped/files/file/chunks".parse().unwrap();
	let admitted = RequestAdmission::admit(
		&protection,
		RequestHead {
			method: &method,
			uri: &uri,
			headers: &headers,
			remote_addr: None,
		},
	)
	.await
	.unwrap();
	assert_eq!(admitted.max_body_size, 6 * 1024 * 1024);
	let denied = RequestAdmission::admit(
		&protection,
		RequestHead {
			method: &method,
			uri: &uri,
			headers: &headers,
			remote_addr: None,
		},
	)
	.await;
	assert_eq!(
		denied.err().unwrap().status,
		http::StatusCode::SERVICE_UNAVAILABLE
	);
	drop(admitted);
	// One tus part (ADR 0168) may carry 16 MiB; the former single-body
	// attachment route is gone, so it is an ordinary request now.
	let patch = http::Method::PATCH;
	let part = "/api/uploads/00000000-0000-0000-0000-000000000001"
		.parse()
		.unwrap();
	let admitted = RequestAdmission::admit(
		&protection,
		RequestHead {
			method: &patch,
			uri: &part,
			headers: &headers,
			remote_addr: None,
		},
	)
	.await
	.unwrap();
	assert_eq!(admitted.max_body_size, 16 * 1024 * 1024);
	drop(admitted);
	assert_eq!(
		super::request_body_limit(&http::Method::POST, "/api/uploads"),
		super::BODY_LIMIT
	);
	assert_eq!(
		super::request_body_limit(&http::Method::PATCH, "/api/uploads/not-an-id"),
		super::BODY_LIMIT
	);
	assert_eq!(
		super::request_body_limit(
			&http::Method::POST,
			"/api/threads/00000000-0000-0000-0000-000000000001/attachments"
		),
		super::BODY_LIMIT
	);
	assert_eq!(
		super::request_body_limit(&http::Method::POST, "/api/references/batch"),
		super::BODY_LIMIT
	);
	assert_eq!(
		super::request_body_limit(
			&http::Method::POST,
			"/federation/v0.1/scoped/execution/deliveries/chunks"
		),
		6 * 1024 * 1024
	);
	assert_eq!(
		super::request_body_limit(&http::Method::POST, "/api/nodes/n/drive/uploads/x/chunks"),
		super::BODY_LIMIT
	);
	let ordinary = "/api/tasks".parse().unwrap();
	let admitted = RequestAdmission::admit(
		&protection,
		RequestHead {
			method: &method,
			uri: &ordinary,
			headers: &headers,
			remote_addr: None,
		},
	)
	.await
	.unwrap();
	assert_eq!(admitted.max_body_size, super::BODY_LIMIT as u64);
}

#[tokio::test]
async fn pre_body_overload_rejection_is_correlated_private_and_measured() {
	// Arrange: a thread-local recorder avoids modifying process-global telemetry.
	let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
	let handle = recorder.handle();
	let _recorder = metrics::set_default_local_recorder(&recorder);
	let protection = Protection::new(Settings {
		concurrency: 1,
		..Default::default()
	});
	let method = http::Method::POST;
	let mut headers = http::HeaderMap::new();
	let id = "7bb1b620-7b40-4bf5-b5b0-0a59f0c29ffb";
	headers.insert("x-request-id", HeaderValue::from_static(id));
	let uri = "/api/threads".parse().unwrap();
	let head = || RequestHead {
		method: &method,
		uri: &uri,
		headers: &headers,
		remote_addr: None,
	};
	let _held = RequestAdmission::admit(&protection, head()).await.unwrap();

	// Act
	let denied = RequestAdmission::admit(&protection, head())
		.await
		.err()
		.unwrap();

	// Assert
	assert_eq!(denied.status, http::StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(denied.headers["x-request-id"], id);
	assert_eq!(denied.headers[header::CACHE_CONTROL], "no-store");
	assert_eq!(denied.headers["retry-after"], "1");
	let metrics = handle.render();
	assert!(metrics.lines().any(|line| {
		line.starts_with("aidash_http_requests_total{")
			&& line.contains("route=\"/api/threads\"")
			&& line.contains("status=\"503\"")
			&& line.ends_with(" 1")
	}));
}

#[rstest]
#[case(true)]
#[case(false)]
fn every_response_cookie_is_redacted_without_changing_its_wire_value(#[case] private: bool) {
	// Arrange: the callback sets session, CSRF and login cookies independently.
	let cookies = [
		"aidash-session=session-secret; HttpOnly",
		"aidash-csrf=csrf-secret",
		"aidash-login=; Max-Age=0",
	];
	let mut response = Response::ok();
	for cookie in cookies {
		response
			.headers
			.append(header::SET_COOKIE, HeaderValue::from_static(cookie));
	}
	response
		.headers
		.insert(header::LOCATION, HeaderValue::from_static("/dashboard"));

	// Act
	let response = private_response(response, "00000000-0000-0000-0000-000000000000", private);

	// Assert: every cookie remains usable on the wire and is hidden from Debug.
	let values: Vec<_> = response
		.headers
		.get_all(header::SET_COOKIE)
		.iter()
		.collect();
	assert_eq!(
		values
			.iter()
			.map(|value| value.to_str().unwrap())
			.collect::<Vec<_>>(),
		cookies
	);
	assert!(values.iter().all(|value| value.is_sensitive()));
	let diagnostic = format!("{:?}", response.headers);
	assert!(!diagnostic.contains("session-secret"));
	assert!(!diagnostic.contains("csrf-secret"));
	assert_eq!(response.headers[header::LOCATION], "/dashboard");
	assert!(!response.headers[header::LOCATION].is_sensitive());
}

#[test]
fn every_response_rejects_framing_without_replacing_its_content_policy() {
	// Arrange: endpoint-specific CSP directives must remain enforced alongside
	// the application-wide anti-framing policy.
	let response = Response::ok().with_header("Content-Security-Policy", "default-src 'none'");

	// Act
	let response = private_response(response, "00000000-0000-0000-0000-000000000000", false);

	// Assert
	assert_eq!(
		response
			.headers
			.get_all("content-security-policy")
			.iter()
			.map(|value| value.to_str().unwrap())
			.collect::<Vec<_>>(),
		["default-src 'none'", "frame-ancestors 'none'"]
	);
	assert_eq!(response.headers["x-frame-options"], "DENY");
}

#[rstest]
fn every_request_credential_field_is_redacted() {
	let names = ["authorization", "cookie", "x-aidash-csrf"];
	let mut request = Request::builder().uri("/auth/logout").build().unwrap();
	for name in names {
		request
			.headers
			.append(name, HeaderValue::from_static("first-secret"));
		request
			.headers
			.append(name, HeaderValue::from_static("second-secret"));
	}
	request.headers.insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static("application/json"),
	);

	mark_sensitive_headers(&mut request.headers, &names);

	for name in names {
		let values: Vec<_> = request.headers.get_all(name).iter().collect();
		assert_eq!(values.len(), 2);
		assert!(values.iter().all(|value| value.is_sensitive()));
	}
	let diagnostic = format!("{:?}", request.headers);
	assert!(!diagnostic.contains("first-secret"));
	assert!(!diagnostic.contains("second-secret"));
	assert!(!request.headers[header::CONTENT_TYPE].is_sensitive());
}

#[rstest]
#[case::inside_pod_range("10.4.0.0/14", "10.7.255.254", true)]
#[case::past_pod_range("10.4.0.0/14", "10.8.0.1", false)]
#[case::before_pod_range("10.4.0.0/14", "10.3.255.255", false)]
#[case::exact_ip("127.0.0.1", "127.0.0.1", true)]
#[case::other_ip("127.0.0.1", "127.0.0.2", false)]
#[case::exact_ipv6("::1", "::1", true)]
#[case::ipv6_prefix("2001:db8::/32", "2001:db8:ffff::1", true)]
#[case::ipv4_any_excludes_ipv6("0.0.0.0/0", "::1", false)]
#[case::ipv6_any_excludes_ipv4("::/0", "198.51.100.1", false)]
fn only_peers_inside_a_trusted_network_supply_the_client_address(
	#[case] network: &str,
	#[case] peer: &str,
	#[case] trusted: bool,
) {
	let protection = Protection::new(Settings {
		auth_trusted_proxy_ips: vec![network.parse().unwrap()],
		..Default::default()
	});
	let mut request = Request::builder()
		.uri("/auth/config")
		.header("x-real-ip", "198.51.100.9")
		.build()
		.unwrap();
	let peer: std::net::IpAddr = peer.parse().unwrap();
	request.remote_addr = Some(std::net::SocketAddr::new(peer, 1));

	let client = protection.auth_ip(&request).unwrap();

	let expected = if trusted {
		"198.51.100.9".parse().unwrap()
	} else {
		peer
	};
	assert_eq!(client, expected);
}

#[rstest]
#[case::host_bits("10.4.0.1/14")]
#[case::ipv4_prefix_too_long("10.0.0.0/33")]
#[case::ipv6_prefix_too_long("::/129")]
#[case::empty_prefix("10.0.0.0/")]
#[case::signed_prefix("10.0.0.0/+8")]
#[case::hostname("proxy.internal")]
fn malformed_trusted_proxy_entries_are_rejected(#[case] raw: &str) {
	assert!(raw.parse::<ProxyNetwork>().is_err());
}

fn test_acp_token(seed: &[u8; 32], operation_id: uuid::Uuid, tenant: &str, exp: i64) -> String {
	use crate::apps::execution::services::acp_control::{AcpOperationClaims, mint_token};
	let claims = AcpOperationClaims {
		operation_id,
		run_id: uuid::Uuid::from_u128(10),
		tenant: tenant.to_owned(),
		requester_subject: "user-1".to_owned(),
		harness: "claude_code".to_owned(),
		credential_generation: 1,
		allow_profile_write: true,
		allow_session_write: true,
		exp,
	};
	mint_token(seed, &claims).unwrap()
}

#[tokio::test]
async fn large_acp_put_admits_by_memory_budget_before_body_and_releases_on_drop() {
	use aidash_application::worker_budget::WorkingMemoryBudget;
	use http::{Method, StatusCode, Uri};

	let seed = [7u8; 32];
	let op = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
	let token = test_acp_token(
		&seed,
		op,
		"tenant-alpha",
		chrono::Utc::now().timestamp() + 300,
	);
	let budget = WorkingMemoryBudget::new(40 * 1024 * 1024);
	let protection = Protection::with_memory_budget(Settings::default(), budget.clone())
		.with_acp_token_key(seed)
		.with_memory_wait(Duration::from_millis(30));
	let http_budget = protection.http_memory().clone();
	let expected_half = 20 * 1024 * 1024;
	assert_eq!(http_budget.ceiling_bytes(), expected_half);
	let uri: Uri = format!("/internal/acp/v1/jobs/{op}/session")
		.parse()
		.unwrap();
	let mut headers = http::HeaderMap::new();
	headers.insert(
		header::CONTENT_LENGTH,
		HeaderValue::from_static("31457280"), // 30 MiB
	);
	headers.insert(
		header::AUTHORIZATION,
		HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
	);
	let head = RequestHead {
		method: &Method::PUT,
		uri: &uri,
		headers: &headers,
		remote_addr: None,
	};

	let first = RequestAdmission::admit(&protection, head)
		.await
		.expect("first 30 MiB PUT fits");
	assert_eq!(http_budget.snapshot().used_bytes, expected_half);
	assert_eq!(budget.snapshot().used_bytes, expected_half);
	assert_eq!(
		budget
			.snapshot()
			.per_tenant_used
			.get("tenant-alpha")
			.copied(),
		Some(expected_half)
	);
	assert_eq!(
		http_budget
			.snapshot()
			.per_tenant_used
			.get("tenant-alpha")
			.copied(),
		Some(expected_half)
	);
	assert!(
		!budget
			.snapshot()
			.per_tenant_used
			.contains_key("http_large_body")
	);

	// With the HTTP half full, a Step-sized acquire on the shared budget still succeeds.
	let step = budget
		.try_acquire(
			"tenant-step",
			aidash_application::worker_budget::STEP_INITIAL_MEMORY_BYTES,
			"step",
		)
		.expect("Step-sized acquire must succeed while HTTP half is full");
	assert_eq!(
		budget.snapshot().used_bytes,
		expected_half + aidash_application::worker_budget::STEP_INITIAL_MEMORY_BYTES
	);

	let head2 = RequestHead {
		method: &Method::PUT,
		uri: &uri,
		headers: &headers,
		remote_addr: None,
	};
	let refused = RequestAdmission::admit(&protection, head2)
		.await
		.err()
		.expect("second 30 MiB PUT must be refused before body collection");
	assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(
		refused
			.headers
			.get("retry-after")
			.and_then(|v| v.to_str().ok()),
		Some("1")
	);

	drop(step);
	// Dropping the first guard (completed, errored, or disconnected) frees both budgets.
	drop(first);
	assert_eq!(http_budget.snapshot().used_bytes, 0);
	assert_eq!(budget.snapshot().used_bytes, 0);

	let head3 = RequestHead {
		method: &Method::PUT,
		uri: &uri,
		headers: &headers,
		remote_addr: None,
	};
	let third = RequestAdmission::admit(&protection, head3)
		.await
		.expect("third 30 MiB PUT fits after first drops");
	drop(third);
	assert_eq!(http_budget.snapshot().used_bytes, 0);
	assert_eq!(budget.snapshot().used_bytes, 0);
}

#[tokio::test]
async fn large_acp_put_cost_above_ceiling_is_capped_and_admitted_when_idle() {
	use aidash_application::worker_budget::WorkingMemoryBudget;
	use http::{Method, Uri};

	let seed = [9u8; 32];
	let op = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
	let token = test_acp_token(
		&seed,
		op,
		"tenant-cap",
		chrono::Utc::now().timestamp() + 300,
	);
	// 128 MiB shared budget => 64 MiB HTTP half ceiling vs 100 MiB PUT (2x cost = 200 MiB).
	let ceiling = 128 * 1024 * 1024;
	let half = ceiling / 2;
	let budget = WorkingMemoryBudget::new(ceiling);
	let protection = Protection::with_memory_budget(Settings::default(), budget.clone())
		.with_acp_token_key(seed)
		.with_memory_wait(Duration::from_millis(30));
	let http_budget = protection.http_memory().clone();
	let uri: Uri = format!("/internal/acp/v1/jobs/{op}/session")
		.parse()
		.unwrap();
	let mut headers = http::HeaderMap::new();
	headers.insert(
		header::CONTENT_LENGTH,
		HeaderValue::from_static("104857600"), // 100 MiB
	);
	headers.insert(
		header::AUTHORIZATION,
		HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
	);
	let head = RequestHead {
		method: &Method::PUT,
		uri: &uri,
		headers: &headers,
		remote_addr: None,
	};

	let admitted = RequestAdmission::admit(&protection, head)
		.await
		.expect("cost above half ceiling must be capped and admitted when idle");
	assert_eq!(http_budget.snapshot().used_bytes, half);
	assert_eq!(budget.snapshot().used_bytes, half);
	drop(admitted);
	assert_eq!(http_budget.snapshot().used_bytes, 0);
	assert_eq!(budget.snapshot().used_bytes, 0);
}

#[tokio::test]
async fn large_acp_put_rejects_unauthenticated_and_unconfigured_requests_without_reserving() {
	use aidash_application::worker_budget::WorkingMemoryBudget;
	use http::{Method, StatusCode, Uri};

	let seed = [11u8; 32];
	let op = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
	let other_op = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
	let now = chrono::Utc::now().timestamp();
	let forged = test_acp_token(&[12u8; 32], op, "acme", now + 300);
	let expired = test_acp_token(&seed, op, "acme", now - 1);
	let wrong_op = test_acp_token(&seed, other_op, "acme", now + 300);
	let uri: Uri = format!("/internal/acp/v1/jobs/{op}/session")
		.parse()
		.unwrap();

	let budget = WorkingMemoryBudget::new(64 * 1024 * 1024);
	let protection = Protection::with_memory_budget(Settings::default(), budget.clone())
		.with_acp_token_key(seed)
		.with_memory_wait(Duration::from_millis(30));
	let http_budget = protection.http_memory().clone();

	let cases: Vec<(Option<String>, StatusCode, &str)> = vec![
		(None, StatusCode::UNAUTHORIZED, "unauthorized"),
		(
			Some(format!("Bearer {forged}")),
			StatusCode::UNAUTHORIZED,
			"unauthorized",
		),
		(
			Some(format!("Bearer {expired}")),
			StatusCode::UNAUTHORIZED,
			"unauthorized",
		),
		(
			Some(format!("Bearer {wrong_op}")),
			StatusCode::FORBIDDEN,
			"forbidden",
		),
	];
	for (auth, expected_status, expected_error) in cases {
		let mut headers = http::HeaderMap::new();
		headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("31457280"));
		if let Some(value) = auth {
			headers.insert(
				header::AUTHORIZATION,
				HeaderValue::from_str(&value).unwrap(),
			);
		}
		let mut response = RequestAdmission::admit(
			&protection,
			RequestHead {
				method: &Method::PUT,
				uri: &uri,
				headers: &headers,
				remote_addr: None,
			},
		)
		.await
		.err()
		.expect("invalid token must be refused before reserving");
		assert_eq!(response.status, expected_status);
		assert!(response.headers.get(header::RETRY_AFTER).is_none());
		assert_eq!(
			response
				.headers
				.get(header::CONTENT_TYPE)
				.and_then(|v| v.to_str().ok()),
			Some("application/json")
		);
		let mut stream = response.take_stream_body().unwrap();
		let mut body = Vec::new();
		while let Some(chunk) = stream.next().await {
			body.extend_from_slice(&chunk.unwrap());
		}
		let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
		assert_eq!(body, serde_json::json!({ "error": expected_error }));
		assert_eq!(http_budget.snapshot().used_bytes, 0);
		assert_eq!(budget.snapshot().used_bytes, 0);
	}

	// Without a verifier configured, large ACP bodies must fail closed.
	let unconfigured = Protection::with_memory_budget(Settings::default(), budget.clone())
		.with_memory_wait(Duration::from_millis(30));
	let valid = test_acp_token(&seed, op, "acme", now + 300);
	let mut headers = http::HeaderMap::new();
	headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("31457280"));
	headers.insert(
		header::AUTHORIZATION,
		HeaderValue::from_str(&format!("Bearer {valid}")).unwrap(),
	);
	let response = RequestAdmission::admit(
		&unconfigured,
		RequestHead {
			method: &Method::PUT,
			uri: &uri,
			headers: &headers,
			remote_addr: None,
		},
	)
	.await
	.err()
	.expect("missing verifier must refuse large ACP body");
	assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(unconfigured.http_memory().snapshot().used_bytes, 0);
	assert_eq!(budget.snapshot().used_bytes, 0);
}
