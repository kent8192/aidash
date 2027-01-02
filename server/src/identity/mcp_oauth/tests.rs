use super::*;
use crate::database::test_root;
use crate::identity::{People, auth, authenticate, mcp_token};
use aidash_application::{
	ports::TenantRepository,
	provider_access::KeylessAccess,
	tenants::{NewTenant, TenantDirectory, TenantSettings, create_shared},
};
use aidash_domain::keyless::PermittedOrigins;
use http_body_util::Full;
use hyper::{Response as HyperResponse, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tokio_rustls::rustls;

const ORIGIN: &str = "https://aidash.example.test";

struct CimdServer {
	origin: String,
	clients: keyless::Clients,
	task: tokio::task::JoinHandle<()>,
}

impl Drop for CimdServer {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl CimdServer {
	async fn start(client_name: &str, redirect_uris: Vec<&str>) -> (Self, String) {
		use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
		let mut ca_params = CertificateParams::default();
		ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
		let ca_key = KeyPair::generate().unwrap();
		let ca = ca_params.self_signed(&ca_key).unwrap();
		let issuer = Issuer::new(ca_params, ca_key);
		let leaf_key = KeyPair::generate().unwrap();
		let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned()])
			.unwrap()
			.signed_by(&leaf_key, &issuer)
			.unwrap();
		let provider = Arc::new(rustls::crypto::ring::default_provider());
		let server_config = Arc::new(
			rustls::ServerConfig::builder_with_provider(provider)
				.with_safe_default_protocol_versions()
				.unwrap()
				.with_no_client_auth()
				.with_single_cert(
					vec![leaf.der().clone()],
					rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
				)
				.unwrap(),
		);
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr: SocketAddr = listener.local_addr().unwrap();
		let origin = format!("https://127.0.0.1:{}", addr.port());
		let client_id = format!("{origin}/clients/editor.json");
		let document = Arc::new(
			serde_json::to_vec(&json!({
				"client_id": client_id,
				"client_name": client_name,
				"redirect_uris": redirect_uris,
				"token_endpoint_auth_method": "none",
				"grant_types": ["authorization_code", "refresh_token"],
				"response_types": ["code"],
			}))
			.unwrap(),
		);
		let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
		let task = tokio::spawn(async move {
			loop {
				let Ok((socket, _)) = listener.accept().await else {
					return;
				};
				let acceptor = acceptor.clone();
				let body = document.clone();
				tokio::spawn(async move {
					let Ok(tls) = acceptor.accept(socket).await else {
						return;
					};
					let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
						let body = body.clone();
						async move {
							let (status, payload) = if req.uri().path() == "/clients/editor.json" {
								(StatusCode::OK, (*body).clone())
							} else {
								(StatusCode::NOT_FOUND, Vec::new())
							};
							let response = HyperResponse::builder()
								.status(status)
								.header(CONTENT_TYPE, "application/json")
								.body(Full::new(bytes::Bytes::from(payload)))
								.unwrap();
							Ok::<_, std::convert::Infallible>(response)
						}
					});
					let _ = http1::Builder::new()
						.serve_connection(TokioIo::new(tls), service)
						.await;
				});
			}
		});
		let ca_cert = reqwest::Certificate::from_der(ca.der()).unwrap();
		let permitted = reqwest::Client::builder()
			.tls_certs_merge([ca_cert])
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.no_proxy()
			.timeout(std::time::Duration::from_secs(5))
			.build()
			.unwrap();
		let public = keyless::public_client(
			std::time::Duration::from_secs(5),
			std::time::Duration::from_secs(5),
		)
		.unwrap();
		let clients = keyless::Clients {
			direct: permitted.clone(),
			permitted,
			public,
		};
		(
			Self {
				origin,
				clients,
				task,
			},
			client_id,
		)
	}

	fn permit(&self, store: &mut Store) {
		store.keyless = Some(KeylessAccess::permitting(
			PermittedOrigins::parse([&self.origin]).unwrap(),
		));
	}
}

fn get_req(path: &str, query: Vec<(&str, &str)>, headers: http::HeaderMap) -> Request {
	Request {
		method: "GET".into(),
		path: path.into(),
		headers,
		body: Default::default(),
		query: query
			.into_iter()
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.collect(),
	}
}

fn form_post(path: &str, pairs: &[(&str, &str)], mut headers: http::HeaderMap) -> Request {
	headers.insert(
		CONTENT_TYPE,
		HeaderValue::from_static("application/x-www-form-urlencoded"),
	);
	let mut serializer = Url::parse("https://localhost/").unwrap();
	{
		let mut query = serializer.query_pairs_mut();
		for (k, v) in pairs {
			query.append_pair(k, v);
		}
	}
	let encoded = serializer.query().unwrap_or_default().to_owned();
	Request {
		method: "POST".into(),
		path: path.into(),
		headers,
		body: encoded.into(),
		query: Default::default(),
	}
}

fn json_req(method: &str, path: &str, body: Value, mut headers: http::HeaderMap) -> Request {
	headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
	Request {
		method: method.into(),
		path: path.into(),
		headers,
		body: serde_json::to_vec(&body).unwrap().into(),
		query: Default::default(),
	}
}

fn reply_json(reply: &Reply) -> Value {
	serde_json::from_slice(&reply.body).unwrap()
}

fn extract_hidden(html: &str, name: &str) -> String {
	let needle = format!(r#"name="{name}" value=""#);
	let start = html.find(&needle).unwrap() + needle.len();
	let rest = &html[start..];
	let end = rest.find('"').unwrap();
	rest[..end].to_owned()
}

struct SignedInClient {
	session_id: Uuid,
	access_token: String,
	refresh_token: String,
}

async fn complete_oauth_flow(
	store: &Store,
	outside: &mut OutsideTx,
	cimd: &CimdServer,
	client_id: &str,
	redirect_uri: &str,
	browser_headers: &http::HeaderMap,
	selected_tenants: &[TenantId],
) -> SignedInClient {
	let verifier = "v".repeat(64);
	let challenge = app::provider_authorization::challenge(&SecretString::from(verifier.clone()));
	let state = "state-opaque-123";
	let auth_req = get_req(
		"/oauth/authorize",
		vec![
			("response_type", "code"),
			("client_id", client_id),
			("redirect_uri", redirect_uri),
			("code_challenge", &challenge),
			("code_challenge_method", "S256"),
			("state", state),
			("resource", &format!("{ORIGIN}/mcp")),
		],
		http::HeaderMap::new(),
	);
	let auth_reply = handle_with(
		store,
		outside,
		&auth_req,
		Offering::SelfHosted,
		&cimd.clients,
	)
	.await
	.unwrap();
	assert_eq!(auth_reply.status, StatusCode::SEE_OTHER);
	let consent_loc = auth_reply.headers[LOCATION].to_str().unwrap();
	let consent_url = Url::parse(&format!("{ORIGIN}{consent_loc}")).unwrap();
	let request_id = consent_url
		.query_pairs()
		.find(|(k, _)| k == "request")
		.unwrap()
		.1
		.into_owned();
	let session_id: Uuid = request_id.parse().unwrap();

	let consent_get = get_req(
		"/oauth/consent",
		vec![("request", &request_id)],
		browser_headers.clone(),
	);
	let page = handle_with(
		store,
		outside,
		&consent_get,
		Offering::SelfHosted,
		&cimd.clients,
	)
	.await
	.unwrap();
	assert_eq!(page.status, StatusCode::OK);
	let html = std::str::from_utf8(&page.body).unwrap();
	let csrf = extract_hidden(html, "csrf");

	let tenant_strings: Vec<String> = selected_tenants.iter().map(ToString::to_string).collect();
	let mut form_pairs: Vec<(&str, &str)> = vec![
		("request", &request_id),
		("csrf", &csrf),
		("decision", "allow"),
	];
	for tid in &tenant_strings {
		form_pairs.push(("tenant_id", tid.as_str()));
	}
	let consent_post = form_post("/oauth/consent", &form_pairs, browser_headers.clone());
	let approved = handle_with(
		store,
		outside,
		&consent_post,
		Offering::SelfHosted,
		&cimd.clients,
	)
	.await
	.unwrap();
	assert_eq!(approved.status, StatusCode::SEE_OTHER);
	let callback_url = Url::parse(approved.headers[LOCATION].to_str().unwrap()).unwrap();
	let callback_params: HashMap<String, String> =
		callback_url.query_pairs().into_owned().collect();
	assert_eq!(callback_params["iss"], ORIGIN);
	assert_eq!(callback_params["state"], state);
	let code = callback_params["code"].clone();

	let token_req = form_post(
		"/oauth/token",
		&[
			("grant_type", "authorization_code"),
			("code", &code),
			("client_id", client_id),
			("redirect_uri", redirect_uri),
			("code_verifier", &verifier),
			("resource", &format!("{ORIGIN}/mcp")),
		],
		http::HeaderMap::new(),
	);
	let token_reply = handle_with(
		store,
		outside,
		&token_req,
		Offering::SelfHosted,
		&cimd.clients,
	)
	.await
	.unwrap();
	assert_eq!(token_reply.status, StatusCode::OK);
	let tokens = reply_json(&token_reply);
	assert_eq!(tokens["token_type"], "Bearer");
	assert_eq!(tokens["expires_in"], 300);
	SignedInClient {
		session_id,
		access_token: tokens["access_token"].as_str().unwrap().to_owned(),
		refresh_token: tokens["refresh_token"].as_str().unwrap().to_owned(),
	}
}

#[tokio::test]
async fn metadata_endpoints_reflect_self_hosted_and_cloud_offerings() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		// Before sign-in is configured, Self-hosted discovery returns 404.
		let as_req = get_req(
			"/.well-known/oauth-authorization-server",
			vec![],
			http::HeaderMap::new(),
		);
		assert!(matches!(
			authorization_server_metadata(&store, Offering::SelfHosted),
			Err(Error::NotFound(_))
		));
		assert!(matches!(
			protected_resource_metadata_with_env(&store, Offering::SelfHosted, None, None),
			Err(Error::NotFound(_))
		));

		let _ = people.sign_in(&mut store, outside, "alice").await;
		let as_reply = handle(&store, outside, &as_req).await.unwrap();
		assert_eq!(as_reply.status, StatusCode::OK);
		assert_eq!(as_reply.headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
		assert_eq!(as_reply.headers[CACHE_CONTROL], "no-store");
		let as_doc = reply_json(&as_reply);
		assert_eq!(as_doc["issuer"], ORIGIN);
		assert_eq!(
			as_doc["authorization_endpoint"],
			format!("{ORIGIN}/oauth/authorize")
		);
		assert_eq!(as_doc["token_endpoint"], format!("{ORIGIN}/oauth/token"));
		assert_eq!(
			as_doc["revocation_endpoint"],
			format!("{ORIGIN}/oauth/revoke")
		);
		assert_eq!(as_doc["response_types_supported"], json!(["code"]));
		assert_eq!(as_doc["response_modes_supported"], json!(["query"]));
		assert_eq!(
			as_doc["grant_types_supported"],
			json!(["authorization_code", "refresh_token"])
		);
		assert_eq!(as_doc["code_challenge_methods_supported"], json!(["S256"]));
		assert_eq!(
			as_doc["token_endpoint_auth_methods_supported"],
			json!(["none"])
		);
		assert_eq!(
			as_doc["revocation_endpoint_auth_methods_supported"],
			json!(["none"])
		);
		assert_eq!(as_doc["client_id_metadata_document_supported"], json!(true));

		for path in [
			"/.well-known/oauth-protected-resource",
			"/.well-known/oauth-protected-resource/mcp",
		] {
			let pr_req = get_req(path, vec![], http::HeaderMap::new());
			let pr_reply = handle(&store, outside, &pr_req).await.unwrap();
			assert_eq!(pr_reply.status, StatusCode::OK);
			assert_eq!(pr_reply.headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
			assert_eq!(pr_reply.headers[CACHE_CONTROL], "no-store");
			assert_eq!(
				reply_json(&pr_reply),
				json!({
					"resource": format!("{ORIGIN}/mcp"),
					"authorization_servers": [ORIGIN],
					"bearer_methods_supported": ["header"],
				})
			);
		}

		// Cloud: authorization server endpoints return 404, protected resource points to shared auth issuer.
		assert!(matches!(
			authorization_server_metadata(&store, Offering::Cloud),
			Err(Error::NotFound(_))
		));
		assert!(matches!(
			protected_resource_metadata_with_env(&store, Offering::Cloud, None, None),
			Err(Error::NotFound(_))
		));
		let cloud_pr = protected_resource_metadata_with_env(
			&store,
			Offering::Cloud,
			Some("https://cloud.aidash.example".into()),
			Some("https://auth.aidash.example".into()),
		)
		.unwrap();
		assert_eq!(cloud_pr.headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
		assert_eq!(cloud_pr.headers[CACHE_CONTROL], "no-store");
		assert_eq!(
			reply_json(&cloud_pr),
			json!({
				"resource": format!("{ORIGIN}/mcp"),
				"authorization_servers": ["https://auth.aidash.example"],
				"bearer_methods_supported": ["header"],
			})
		);

		// Cloud /oauth/* routes all answer 404.
		let clients = metadata_clients().unwrap();
		for (method, path) in [
			("GET", "/oauth/authorize"),
			("GET", "/oauth/consent"),
			("POST", "/oauth/consent"),
			("POST", "/oauth/token"),
			("POST", "/oauth/revoke"),
		] {
			let req = Request {
				method: method.into(),
				path: path.into(),
				headers: http::HeaderMap::new(),
				body: Default::default(),
				query: Default::default(),
			};
			assert!(matches!(
				handle_with(&store, outside, &req, Offering::Cloud, clients).await,
				Err(Error::NotFound(_))
			));
		}

		// Custom lifetimes validation.
		let custom = lifetimes_from(Some("600"), Some("3600"), Some("7200")).unwrap();
		assert_eq!(
			custom,
			mcp_clients::Lifetimes {
				access: 600,
				idle: 3600,
				absolute: 7200,
			}
		);
		assert!(lifetimes_from(Some("30"), None, None).is_err());
		assert!(lifetimes_from(Some("901"), None, None).is_err());
		assert!(lifetimes_from(None, Some("7200"), Some("3600")).is_err());
	})
	.await;
}

#[tokio::test]
async fn authorize_enforces_cimd_keyless_rule_and_rfc8252_loopback_matching() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	let (cimd, client_id) = CimdServer::start(
		"Editor <script>alert(1)</script>",
		vec!["http://127.0.0.1/callback"],
	)
	.await;
	test_root(async |outside| {
		let _ = people.sign_in(&mut store, outside, "alice").await;
		let verifier = "v".repeat(64);
		let challenge = app::provider_authorization::challenge(&SecretString::from(verifier));

		let make_auth = |redirect_uri: &str, resource: Option<&str>| {
			let mut query = vec![
				("response_type", "code"),
				("client_id", client_id.as_str()),
				("redirect_uri", redirect_uri),
				("code_challenge", challenge.as_str()),
				("code_challenge_method", "S256"),
			];
			if let Some(res) = resource {
				query.push(("resource", res));
			}
			get_req("/oauth/authorize", query, http::HeaderMap::new())
		};

		// Without permitted private origins, loopback CIMD fetch is refused.
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&make_auth("http://127.0.0.1:41234/callback", None),
				Offering::SelfHosted,
				&cimd.clients
			)
			.await,
			Err(Error::Invalid(_))
		));

		cimd.permit(&mut store);

		// Wrong resource indicator is refused.
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&make_auth(
					"http://127.0.0.1:41234/callback",
					Some("https://other.test/mcp")
				),
				Offering::SelfHosted,
				&cimd.clients
			)
			.await,
			Err(Error::Invalid(_))
		));

		// Unregistered redirect URI is refused.
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&make_auth("https://evil.example/callback", None),
				Offering::SelfHosted,
				&cimd.clients
			)
			.await,
			Err(Error::Invalid(_))
		));

		// RFC 8252 loopback port matching succeeds.
		let ok = handle_with(
			&store,
			outside,
			&make_auth(
				"http://127.0.0.1:41234/callback",
				Some(&format!("{ORIGIN}/mcp")),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(ok.status, StatusCode::SEE_OTHER);
		let loc = ok.headers[LOCATION].to_str().unwrap();
		assert!(loc.starts_with("/oauth/consent?request="));

		// Unauthenticated GET /oauth/consent redirects to browser login.
		let request_id = loc.strip_prefix("/oauth/consent?request=").unwrap();
		let unauth_consent = get_req(
			"/oauth/consent",
			vec![("request", request_id)],
			http::HeaderMap::new(),
		);
		let login_redirect = handle_with(
			&store,
			outside,
			&unauth_consent,
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(login_redirect.status, StatusCode::SEE_OTHER);
		assert!(
			login_redirect
				.headers
				.get_all("set-cookie")
				.iter()
				.any(|h| h.to_str().unwrap().starts_with("aidash-login="))
		);
	})
	.await;
}

#[tokio::test]
async fn consent_enforces_tenant_visibility_disabled_switch_empty_selection_and_browser_binding() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	let (cimd, client_id) =
		CimdServer::start("Editor <One>", vec!["http://127.0.0.1/callback"]).await;
	cimd.permit(&mut store);

	test_root(async |outside| {
		let (alice, alice_headers) = people.sign_in(&mut store, outside, "alice").await;
		let (bob, bob_headers) = people.sign_in(&mut store, outside, "bob").await;

		let alice_personal = store
			.identity_tenants(outside, alice)
			.await
			.unwrap()
			.into_iter()
			.find(|(t, _)| t.kind == TenantKind::Personal)
			.unwrap()
			.0
			.id;
		let (enabled_shared, _) = create_shared(
			outside,
			&store,
			alice,
			NewTenant {
				label: "Acme & Co".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		let (disabled_shared, _) = create_shared(
			outside,
			&store,
			alice,
			NewTenant {
				label: "Locked Org".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		store
			.transact_tenant(outside, disabled_shared.id, move |state, now| {
				state.change_settings(
					alice,
					TenantSettings {
						label: None,
						mcp_clients_enabled: Some(false),
					},
					now,
				)
			})
			.await
			.unwrap();
		let (bob_shared, _) = create_shared(
			outside,
			&store,
			bob,
			NewTenant {
				label: "Bob Secret Org".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();

		let verifier = "v".repeat(64);
		let challenge = app::provider_authorization::challenge(&SecretString::from(verifier));
		let redirect_uri = "http://127.0.0.1:45555/callback";

		let start = handle_with(
			&store,
			outside,
			&get_req(
				"/oauth/authorize",
				vec![
					("response_type", "code"),
					("client_id", &client_id),
					("redirect_uri", redirect_uri),
					("code_challenge", &challenge),
					("code_challenge_method", "S256"),
					("state", "st-1"),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		let request_id = start.headers[LOCATION]
			.to_str()
			.unwrap()
			.strip_prefix("/oauth/consent?request=")
			.unwrap()
			.to_owned();

		// Alice views consent page: binds browser_exchange_id, escapes HTML, shows only Alice's Tenants.
		let page = handle_with(
			&store,
			outside,
			&get_req(
				"/oauth/consent",
				vec![("request", &request_id)],
				alice_headers.clone(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(page.status, StatusCode::OK);
		let csp = page.headers["content-security-policy"].to_str().unwrap();
		assert!(csp.contains("default-src 'none'"));
		assert!(csp.contains("frame-ancestors 'none'"));
		assert!(csp.contains("form-action 'self' http://127.0.0.1:45555"));
		let html = std::str::from_utf8(&page.body).unwrap();
		assert!(html.contains("Editor &lt;One&gt;"));
		assert!(html.contains("Acme &amp; Co"));
		assert!(!html.contains("Bob Secret Org"));
		assert!(html.contains(&format!(
			r#"name="tenant_id" value="{alice_personal}" checked"#
		)));
		assert!(html.contains(&format!(
			r#"name="tenant_id" value="{}" disabled"#,
			disabled_shared.id
		)));
		let csrf = extract_hidden(html, "csrf");

		// Bob (different browser_exchange_id) and unauthenticated requests are refused once bound.
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&get_req(
					"/oauth/consent",
					vec![("request", &request_id)],
					bob_headers.clone(),
				),
				Offering::SelfHosted,
				&cimd.clients,
			)
			.await,
			Err(Error::Unauthorized)
		));
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&get_req(
					"/oauth/consent",
					vec![("request", &request_id)],
					http::HeaderMap::new(),
				),
				Offering::SelfHosted,
				&cimd.clients,
			)
			.await,
			Err(Error::Unauthorized)
		));

		// 0 Tenants selected -> 422 Unprocessable.
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&form_post(
					"/oauth/consent",
					&[
						("request", &request_id),
						("csrf", &csrf),
						("decision", "allow")
					],
					alice_headers.clone(),
				),
				Offering::SelfHosted,
				&cimd.clients,
			)
			.await,
			Err(Error::Unprocessable(_))
		));

		// Disabled Shared Tenant selected -> 422 Unprocessable.
		let disabled_id = disabled_shared.id.to_string();
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&form_post(
					"/oauth/consent",
					&[
						("request", &request_id),
						("csrf", &csrf),
						("decision", "allow"),
						("tenant_id", &disabled_id),
					],
					alice_headers.clone(),
				),
				Offering::SelfHosted,
				&cimd.clients,
			)
			.await,
			Err(Error::Unprocessable(_))
		));

		// Another person's Tenant selected -> 422 Unprocessable.
		let bob_id = bob_shared.id.to_string();
		assert!(matches!(
			handle_with(
				&store,
				outside,
				&form_post(
					"/oauth/consent",
					&[
						("request", &request_id),
						("csrf", &csrf),
						("decision", "allow"),
						("tenant_id", &bob_id),
					],
					alice_headers.clone(),
				),
				Offering::SelfHosted,
				&cimd.clients,
			)
			.await,
			Err(Error::Unprocessable(_))
		));

		// Deny revokes and redirects with error=access_denied, iss, and state.
		let denied = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/consent",
				&[
					("request", &request_id),
					("csrf", &csrf),
					("decision", "deny"),
				],
				alice_headers.clone(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(denied.status, StatusCode::SEE_OTHER);
		let denied_url = Url::parse(denied.headers[LOCATION].to_str().unwrap()).unwrap();
		let denied_query: HashMap<String, String> = denied_url.query_pairs().into_owned().collect();
		assert_eq!(denied_query["error"], "access_denied");
		assert_eq!(denied_query["iss"], ORIGIN);
		assert_eq!(denied_query["state"], "st-1");

		// Multi-Tenant allow flow succeeds and authenticates via mcp_token.
		let signed = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[alice_personal, enabled_shared.id],
		)
		.await;
		let mut bearer_headers = http::HeaderMap::new();
		bearer_headers.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {}", signed.access_token)).unwrap(),
		);
		let verified = mcp_token::authenticate_access_token(&store, outside, &bearer_headers)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(verified.session_id, signed.session_id);
		assert_eq!(verified.identity_id, alice);
		assert_eq!(verified.client_id, client_id);
		assert_eq!(verified.client_name, "Editor <One>");
		assert_eq!(
			verified.selected_tenants,
			BTreeSet::from([alice_personal, enabled_shared.id])
		);

		// Non-/mcp route rejects aidash_mcp_ bearer token.
		let api_req = get_req("/api/workspaces", vec![], bearer_headers);
		assert!(matches!(
			authenticate(&store, outside, &api_req).await,
			Err(Error::Unauthorized)
		));
	})
	.await;
}

#[tokio::test]
async fn token_exchange_refresh_recovery_post_use_revocation_and_logout_all() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	let (cimd, client_id) = CimdServer::start("Codex CLI", vec!["http://127.0.0.1/cb"]).await;
	cimd.permit(&mut store);

	test_root(async |outside| {
		let (alice, alice_headers) = people.sign_in(&mut store, outside, "alice").await;
		let personal = store
			.identity_tenants(outside, alice)
			.await
			.unwrap()
			.into_iter()
			.find(|(t, _)| t.kind == TenantKind::Personal)
			.unwrap()
			.0
			.id;

		// Test wrong verifier returns RFC 6749 400 JSON error without issuing tokens.
		let verifier = "x".repeat(64);
		let challenge =
			app::provider_authorization::challenge(&SecretString::from(verifier.clone()));
		let redirect_uri = "http://127.0.0.1:49999/cb";
		let start = handle_with(
			&store,
			outside,
			&get_req(
				"/oauth/authorize",
				vec![
					("response_type", "code"),
					("client_id", &client_id),
					("redirect_uri", redirect_uri),
					("code_challenge", &challenge),
					("code_challenge_method", "S256"),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		let req_id = start.headers[LOCATION]
			.to_str()
			.unwrap()
			.strip_prefix("/oauth/consent?request=")
			.unwrap()
			.to_owned();
		let page = handle_with(
			&store,
			outside,
			&get_req(
				"/oauth/consent",
				vec![("request", &req_id)],
				alice_headers.clone(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		let csrf = extract_hidden(std::str::from_utf8(&page.body).unwrap(), "csrf");
		let personal_str = personal.to_string();
		let allow = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/consent",
				&[
					("request", &req_id),
					("csrf", &csrf),
					("decision", "allow"),
					("tenant_id", &personal_str),
				],
				alice_headers.clone(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		let code = Url::parse(allow.headers[LOCATION].to_str().unwrap())
			.unwrap()
			.query_pairs()
			.find(|(k, _)| k == "code")
			.unwrap()
			.1
			.into_owned();
		let bad_verifier_reply = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "authorization_code"),
					("code", &code),
					("client_id", &client_id),
					("redirect_uri", redirect_uri),
					("code_verifier", &"y".repeat(64)),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(bad_verifier_reply.status, StatusCode::BAD_REQUEST);
		assert_eq!(bad_verifier_reply.headers[CACHE_CONTROL], "no-store");
		assert_eq!(bad_verifier_reply.headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
		assert_eq!(reply_json(&bad_verifier_reply)["error"], "invalid_grant");

		// Valid exchange succeeds; second use of same code fails with 400 invalid_grant.
		let ok_exchange = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "authorization_code"),
					("code", &code),
					("client_id", &client_id),
					("redirect_uri", redirect_uri),
					("code_verifier", &verifier),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(ok_exchange.status, StatusCode::OK);
		let replay_code = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "authorization_code"),
					("code", &code),
					("client_id", &client_id),
					("redirect_uri", redirect_uri),
					("code_verifier", &verifier),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(replay_code.status, StatusCode::BAD_REQUEST);
		assert_eq!(reply_json(&replay_code)["error"], "invalid_grant");

		// Insert an attached McpProtocolSessions row to prove revocation deletes it cleanly.
		let session_id: Uuid = req_id.parse().unwrap();
		let now = Utc::now();
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				McpProtocolSessions {
					id: Uuid::new_v4(),
					client_session_id: session_id,
					protocol_version: "2026-07-28".into(),
					elicitation_enabled: true,
					tasks_enabled: false,
					initialized: true,
					state_json: json!({}),
					created_at: now,
					updated_at: now,
					expires_at: now + Duration::hours(1),
				}
				.add(tx)
				.await
			})
			.await
			.unwrap();

		let first_tokens = reply_json(&ok_exchange);
		let refresh_1 = first_tokens["refresh_token"].as_str().unwrap().to_owned();

		// 1. Rotate refresh_1 -> (access_2, refresh_2).
		let rot_1 = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &refresh_1),
					("client_id", &client_id),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(rot_1.status, StatusCode::OK);
		let tokens_2 = reply_json(&rot_1);
		assert_ne!(tokens_2["refresh_token"], refresh_1);

		// 2. Replay refresh_1 within 60s while successor is UNUSED -> Recover issues (access_3, refresh_3).
		let recovered = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &refresh_1),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(recovered.status, StatusCode::OK);
		let tokens_3 = reply_json(&recovered);
		let access_3 = tokens_3["access_token"].as_str().unwrap().to_owned();
		let refresh_3 = tokens_3["refresh_token"].as_str().unwrap().to_owned();
		assert_ne!(refresh_3, tokens_2["refresh_token"].as_str().unwrap());

		// 3. Use access_3 on /mcp -> marks successor_used_at.
		let mut bearer_3 = http::HeaderMap::new();
		bearer_3.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {access_3}")).unwrap(),
		);
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &bearer_3)
				.await
				.unwrap()
				.is_some()
		);

		// 4. Replaying refresh_1 AFTER successor was used -> Revoke entire family + delete protocol sessions!
		let replay_after_use = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &refresh_1),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(replay_after_use.status, StatusCode::BAD_REQUEST);
		assert_eq!(reply_json(&replay_after_use)["error"], "invalid_grant");

		// Both access_3 and refresh_3 are now rejected, and McpProtocolSessions row is gone.
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &bearer_3)
				.await
				.unwrap()
				.is_none()
		);
		let after_revoke_refresh = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &refresh_3),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(after_revoke_refresh.status, StatusCode::BAD_REQUEST);
		assert_eq!(reply_json(&after_revoke_refresh)["error"], "invalid_grant");
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let protos = McpProtocolSessions::objects()
					.filter(McpProtocolSessions::field_client_session_id().eq(session_id))
					.all_with_executor(tx)
					.await?;
				assert!(protos.is_empty());
				Ok(())
			})
			.await
			.unwrap();

		// 5. Stale (> 60s) unused successor replay also revokes the family.
		let stale_client = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[personal],
		)
		.await;
		let rot = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &stale_client.refresh_token),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(rot.status, StatusCode::OK);
		let new_refresh = reply_json(&rot)["refresh_token"]
			.as_str()
			.unwrap()
			.to_owned();
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let mut row = McpClientSessions::objects()
					.filter(McpClientSessions::field_id().eq(stale_client.session_id))
					.all_with_executor(tx)
					.await?
					.pop()
					.unwrap();
				row.successor_issued_at = Some(Utc::now() - Duration::seconds(65));
				row.put(tx).await
			})
			.await
			.unwrap();
		let stale_replay = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &stale_client.refresh_token),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(stale_replay.status, StatusCode::BAD_REQUEST);
		let revoked_successor = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &new_refresh),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(revoked_successor.status, StatusCode::BAD_REQUEST);

		// 6. POST /oauth/revoke revokes by access/refresh token and always returns 200 OK.
		let revocable = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[personal],
		)
		.await;
		let unknown_revoke = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/revoke",
				&[("token", "aidash_mcp_unknown")],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(unknown_revoke.status, StatusCode::OK);
		let revoked = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/revoke",
				&[("token", &revocable.access_token)],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(revoked.status, StatusCode::OK);
		let mut rev_bearer = http::HeaderMap::new();
		rev_bearer.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {}", revocable.access_token)).unwrap(),
		);
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &rev_bearer)
				.await
				.unwrap()
				.is_none()
		);

		// 7. POST /auth/logout-all revokes all active MCP sessions for that Identity.
		let live = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[personal],
		)
		.await;
		let logout_all_req = json_req("POST", "/auth/logout-all", json!({}), alice_headers.clone());
		assert_eq!(
			auth(&store, outside, &logout_all_req).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		let mut live_bearer = http::HeaderMap::new();
		live_bearer.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {}", live.access_token)).unwrap(),
		);
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &live_bearer)
				.await
				.unwrap()
				.is_none()
		);
		let after_logout_refresh = handle_with(
			&store,
			outside,
			&form_post(
				"/oauth/token",
				&[
					("grant_type", "refresh_token"),
					("refresh_token", &live.refresh_token),
				],
				http::HeaderMap::new(),
			),
			Offering::SelfHosted,
			&cimd.clients,
		)
		.await
		.unwrap();
		assert_eq!(after_logout_refresh.status, StatusCode::BAD_REQUEST);
		assert_eq!(reply_json(&after_logout_refresh)["error"], "invalid_grant");
	})
	.await;
}

#[tokio::test]
async fn api_mcp_clients_lists_updates_and_revokes_sessions_independently() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	let (cimd, client_id) =
		CimdServer::start("Claude Code", vec!["http://127.0.0.1/callback"]).await;
	cimd.permit(&mut store);

	test_root(async |outside| {
		let (alice, alice_headers) = people.sign_in(&mut store, outside, "alice").await;
		let (_bob, bob_headers) = people.sign_in(&mut store, outside, "bob").await;

		let personal = store
			.identity_tenants(outside, alice)
			.await
			.unwrap()
			.into_iter()
			.find(|(t, _)| t.kind == TenantKind::Personal)
			.unwrap()
			.0
			.id;
		let (shared_a, _) = create_shared(
			outside,
			&store,
			alice,
			NewTenant {
				label: "Shared A".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		let (shared_disabled, _) = create_shared(
			outside,
			&store,
			alice,
			NewTenant {
				label: "Disabled Org".into(),
				slug: None,
			},
			Utc::now(),
		)
		.await
		.unwrap();
		store
			.transact_tenant(outside, shared_disabled.id, move |state, now| {
				state.change_settings(
					alice,
					TenantSettings {
						label: None,
						mcp_clients_enabled: Some(false),
					},
					now,
				)
			})
			.await
			.unwrap();

		let redirect_uri = "http://127.0.0.1:42000/callback";
		// Two independent sessions for the SAME client_id with different Tenant subsets.
		let session_1 = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[personal],
		)
		.await;
		let session_2 = complete_oauth_flow(
			&store,
			outside,
			&cimd,
			&client_id,
			redirect_uri,
			&alice_headers,
			&[personal, shared_a.id],
		)
		.await;

		// Attach a protocol session to session_1 to verify DELETE removes it.
		let now = Utc::now();
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				McpProtocolSessions {
					id: Uuid::new_v4(),
					client_session_id: session_1.session_id,
					protocol_version: "2026-07-28".into(),
					elicitation_enabled: false,
					tasks_enabled: true,
					initialized: true,
					state_json: json!({}),
					created_at: now,
					updated_at: now,
					expires_at: now + Duration::hours(1),
				}
				.add(tx)
				.await
			})
			.await
			.unwrap();

		// GET /api/mcp-clients lists both active sessions for Alice and none for Bob.
		let list_reply = handle(
			&store,
			outside,
			&get_req("/api/mcp-clients", vec![], alice_headers.clone()),
		)
		.await
		.unwrap();
		assert_eq!(list_reply.status, StatusCode::OK);
		let listed: Vec<AuthorizedMcpClient> = serde_json::from_slice(&list_reply.body).unwrap();
		assert_eq!(listed.len(), 2);
		assert_eq!(listed[0].id, session_2.session_id);
		assert_eq!(listed[1].id, session_1.session_id);
		assert_eq!(listed[1].selected_tenant_ids, vec![personal]);

		let bob_list: Vec<AuthorizedMcpClient> = serde_json::from_slice(
			&handle(
				&store,
				outside,
				&get_req("/api/mcp-clients", vec![], bob_headers.clone()),
			)
			.await
			.unwrap()
			.body,
		)
		.unwrap();
		assert!(bob_list.is_empty());

		// PATCH validation: CSRF, unknown fields, empty list, disabled Shared Tenant, foreign session.
		let patch_path = format!("/api/mcp-clients/{}", session_1.session_id);
		let mut no_csrf = alice_headers.clone();
		no_csrf.remove("x-aidash-csrf");
		assert!(matches!(
			handle(
				&store,
				outside,
				&json_req(
					"PATCH",
					&patch_path,
					json!({"selected_tenant_ids": [personal]}),
					no_csrf,
				),
			)
			.await,
			Err(Error::Unauthorized)
		));
		assert!(matches!(
			handle(
				&store,
				outside,
				&json_req(
					"PATCH",
					&patch_path,
					json!({"selected_tenant_ids": [personal], "extra": true}),
					alice_headers.clone(),
				),
			)
			.await,
			Err(Error::Json(_))
		));
		assert!(matches!(
			handle(
				&store,
				outside,
				&json_req(
					"PATCH",
					&patch_path,
					json!({"selected_tenant_ids": []}),
					alice_headers.clone(),
				),
			)
			.await,
			Err(Error::Unprocessable(_))
		));
		assert!(matches!(
			handle(
				&store,
				outside,
				&json_req(
					"PATCH",
					&patch_path,
					json!({"selected_tenant_ids": [shared_disabled.id]}),
					alice_headers.clone(),
				),
			)
			.await,
			Err(Error::Unprocessable(_))
		));
		let bob_personal = store
			.identity_tenants(outside, _bob)
			.await
			.unwrap()
			.into_iter()
			.find(|(t, _)| t.kind == TenantKind::Personal)
			.unwrap()
			.0
			.id;
		assert!(matches!(
			handle(
				&store,
				outside,
				&json_req(
					"PATCH",
					&patch_path,
					json!({"selected_tenant_ids": [bob_personal]}),
					bob_headers.clone(),
				),
			)
			.await,
			Err(Error::NotFound(_))
		));

		// Valid PATCH deduplicates and updates selected_tenant_ids.
		let patched = handle(
			&store,
			outside,
			&json_req(
				"PATCH",
				&patch_path,
				json!({"selected_tenant_ids": [shared_a.id, personal, shared_a.id]}),
				alice_headers.clone(),
			),
		)
		.await
		.unwrap();
		assert_eq!(patched.status, StatusCode::OK);
		let updated: AuthorizedMcpClient = serde_json::from_slice(&patched.body).unwrap();
		assert_eq!(updated.id, session_1.session_id);
		assert_eq!(
			updated
				.selected_tenant_ids
				.iter()
				.copied()
				.collect::<BTreeSet<_>>(),
			BTreeSet::from([personal, shared_a.id])
		);
		let mut bearer_1 = http::HeaderMap::new();
		bearer_1.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {}", session_1.access_token)).unwrap(),
		);
		let auth_1 = mcp_token::authenticate_access_token(&store, outside, &bearer_1)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(
			auth_1.selected_tenants,
			BTreeSet::from([personal, shared_a.id])
		);

		// Bob cannot DELETE Alice's session.
		assert!(matches!(
			handle(
				&store,
				outside,
				&Request {
					method: "DELETE".into(),
					path: patch_path.clone(),
					headers: bob_headers.clone(),
					body: Default::default(),
					query: Default::default(),
				},
			)
			.await,
			Err(Error::NotFound(_))
		));

		// Alice DELETEs session_1: 204 No Content, protocol sessions deleted, session_2 stays active.
		let deleted = handle(
			&store,
			outside,
			&Request {
				method: "DELETE".into(),
				path: patch_path,
				headers: alice_headers.clone(),
				body: Default::default(),
				query: Default::default(),
			},
		)
		.await
		.unwrap();
		assert_eq!(deleted.status, StatusCode::NO_CONTENT);
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &bearer_1)
				.await
				.unwrap()
				.is_none()
		);
		let mut bearer_2 = http::HeaderMap::new();
		bearer_2.insert(
			http::header::AUTHORIZATION,
			HeaderValue::from_str(&format!("Bearer {}", session_2.access_token)).unwrap(),
		);
		assert!(
			mcp_token::authenticate_access_token(&store, outside, &bearer_2)
				.await
				.unwrap()
				.is_some()
		);
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let protos = McpProtocolSessions::objects()
					.filter(McpProtocolSessions::field_client_session_id().eq(session_1.session_id))
					.all_with_executor(tx)
					.await?;
				assert!(protos.is_empty());
				Ok(())
			})
			.await
			.unwrap();
		let remaining: Vec<AuthorizedMcpClient> = serde_json::from_slice(
			&handle(
				&store,
				outside,
				&get_req("/api/mcp-clients", vec![], alice_headers),
			)
			.await
			.unwrap()
			.body,
		)
		.unwrap();
		assert_eq!(remaining.len(), 1);
		assert_eq!(remaining[0].id, session_2.session_id);
	})
	.await;
}
