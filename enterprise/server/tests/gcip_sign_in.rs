// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Signed tokens at the GCIP HTTP boundary, backed by the real Workspace database.
#[path = "gcip_sign_in/routes.rs"]
mod routes;
#[path = "support/database.rs"]
mod support;

use aidash_application::{
	OutsideTx,
	tenants::{TenantDirectory, token_hash},
};
use aidash_domain::{
	TenantId, WorkspaceId, identity::dashboard::AccountState, ids::IdentityId, tenant::TenantKind,
};
use aidash_enterprise_server::gcip::Gcip;
use aidash_gcp::gcip::{AccountStatus, Services, TokenVerifier};
use aidash_integrations::jwks::SigningKeys;
use aidash_server::{
	Error, Store,
	database::{scope::DatabaseScope::Global, test_root},
	http::{Reply, Request},
	models::{Identities, OidcExchanges},
};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use http::HeaderValue;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
use reinhardt::db::orm::Model;
use secrecy::SecretString;
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicI64, Ordering},
};

const ORIGIN: &str = "https://127.0.0.1:8080";

struct Keys;
#[async_trait]
impl SigningKeys for Keys {
	async fn key(&self, kid: &str) -> aidash_application::Result<DecodingKey> {
		if kid != "fixture" {
			return Err(aidash_application::Error::Unauthorized);
		}
		Ok(DecodingKey::from_rsa_pem(include_bytes!(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/../crates/aidash-gcp/src/gcip/signing-test-only-public.pem"
		)))
		.unwrap())
	}
}
#[derive(Default)]
struct Status {
	disabled: AtomicBool,
	since: AtomicI64,
	outage: AtomicBool,
}

#[async_trait]
impl AccountStatus for Status {
	async fn lookup(
		&self,
		issuer: &str,
		subject: &str,
	) -> aidash_application::Result<AccountState> {
		assert!(matches!(
			aidash_gcp::gcip::pool("fixture-project", issuer),
			Some("pool-a" | "pool-b")
		));
		assert_eq!(subject, "person");
		if self.outage.load(Ordering::SeqCst) {
			return Err(aidash_application::Error::IdentityStatusUnavailable);
		}
		Ok(AccountState {
			disabled: self.disabled.load(Ordering::SeqCst),
			valid_since: chrono::DateTime::from_timestamp(self.since.load(Ordering::SeqCst), 0),
		})
	}
}

fn provider(status: Arc<Status>) -> Gcip {
	let config = serde_json::from_value(json!({
		"project_id": "fixture-project",
		"web_api_key": "public-key",
		"public_origin": ORIGIN,
		"mfa_mandatory": ["pool-b"],
		"sign_in_domains": {"acme.example": "pool-a", "xn--bcher-kva.example": "pool-b"},
	}))
	.unwrap();
	Gcip::new(
		&config,
		Services {
			verifier: TokenVerifier {
				project: "fixture-project".into(),
				keys: Arc::new(Keys),
			},
			status,
		},
	)
	.unwrap()
}

fn token(pool: &str, name: &str, auth_time: i64) -> String {
	token_with_provider(pool, name, auth_time, "password")
}

fn token_with_provider(pool: &str, name: &str, auth_time: i64, provider: &str) -> String {
	let now = Utc::now().timestamp();
	let mut header = Header::new(Algorithm::RS256);
	header.kid = Some("fixture".into());
	let claims = json!({
		"iss": "https://securetoken.google.com/fixture-project",
		"aud": "fixture-project",
		"sub": "person",
		"iat": now,
		"exp": now + 3600,
		"auth_time": auth_time,
		"firebase": {"tenant": pool, "sign_in_provider": provider},
		"email_verified": true,
		"email": "person@example.test",
		"name": name,
		"deployment_administrator": true,
	});
	let key = EncodingKey::from_rsa_pem(include_bytes!(
		"../../crates/aidash-gcp/src/gcip/signing-test-only.pem"
	))
	.unwrap();
	encode(&header, &claims, &key).unwrap()
}

fn request(method: &str, path: &str, cookie: &str) -> Request {
	let mut headers = http::HeaderMap::new();
	headers.insert("origin", HeaderValue::from_static(ORIGIN));
	headers.insert("cookie", HeaderValue::from_str(cookie).unwrap());
	Request {
		method: method.into(),
		path: path.into(),
		headers,
		body: Default::default(),
		query: Default::default(),
	}
}
fn cookie(reply: &Reply, key: &str) -> String {
	let header = reply
		.headers
		.get_all("set-cookie")
		.iter()
		.map(|v| v.to_str().unwrap())
		.find(|v| v.starts_with(key))
		.unwrap();
	assert!(header.contains("; Secure"));
	assert_eq!(header.contains("; HttpOnly"), key != "aidash-csrf=");
	header.split(';').next().unwrap().to_owned()
}
fn body(reply: &Reply) -> Value {
	serde_json::from_slice(&reply.body).unwrap()
}
struct Browser<'a> {
	auth: &'a Gcip,
	store: &'a Store,
}
impl Browser<'_> {
	async fn login(&self, outside: &mut OutsideTx, domain: &str) -> Reply {
		let mut req = request("POST", "/auth/login", "");
		req.body = format!("email=person%40{domain}&return_to=%2Fsettings").into();
		let page = self.auth.handle(self.store, outside, &req).await.unwrap();
		assert_eq!(page.status, 303);
		assert_eq!(page.headers["cache-control"], "no-store");
		page
	}
	async fn begin(&self, outside: &mut OutsideTx, domain: &str) -> (String, String) {
		let page = self.login(outside, domain).await;
		let state = page.headers["location"]
			.to_str()
			.unwrap()
			.strip_prefix("/sign-in?state=")
			.unwrap()
			.to_owned();
		let login = cookie(&page, "aidash-login=");
		(state, login)
	}
	async fn exchange(
		&self,
		outside: &mut OutsideTx,
		state: &str,
		login: &str,
		jwt: &str,
		origin: Option<&'static str>,
	) -> aidash_server::Result<Reply> {
		let mut req = request("POST", "/auth/gcip/exchange", login);
		req.headers.remove("origin");
		if let Some(origin) = origin {
			req.headers
				.insert("origin", HeaderValue::from_static(origin));
		}
		req.body = serde_json::to_vec(&json!({"state":state,"id_token":jwt}))
			.unwrap()
			.into();
		self.auth.handle(self.store, outside, &req).await
	}
}

/// All that a first sign-in makes: one Personal Tenant with one Workspace, both of this person.
async fn personal_tenant(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> (TenantId, WorkspaceId) {
	let tenants = store.identity_tenants(outside, person).await.unwrap();
	assert_eq!(tenants.len(), 1);
	let (tenant, member) = &tenants[0];
	assert_eq!(tenant.kind, TenantKind::Personal);
	assert_eq!(tenant.owner_identity_id, person);
	assert_eq!(member.identity_id, person);
	let workspaces = store
		.tenant_workspaces(outside, tenant.id, person)
		.await
		.unwrap();
	assert_eq!(workspaces.len(), 1);
	assert_eq!(workspaces[0].0.tenant_id, tenant.id);
	assert!(workspaces[0].1, "the Workspace is open to its person");
	(tenant.id, workspaces[0].0.id)
}

#[tokio::test]
async fn browser_bound_exchange_rejects_bad_origin_browser_pool_auth_time_expiry_and_replay() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let auth = provider(Arc::default());
	let browser = Browser { store, auth: &auth };
	test_root(async |outside| {
		let config = auth
			.handle(store, outside, &request("GET", "/auth/config", ""))
			.await
			.unwrap();
		assert_eq!(body(&config)["provider"], "gcip");
		let page = auth
			.handle(store, outside, &request("GET", "/auth/login", ""))
			.await
			.unwrap();
		assert!(
			page.headers["location"]
				.to_str()
				.unwrap()
				.starts_with("/sign-in?")
		);
		let (state, login) = browser.begin(outside, "acme.example").await;
		let valid = token("pool-a", "Person", Utc::now().timestamp());
		for origin in [None, Some("https://attacker.example")] {
			assert!(matches!(
				browser
					.exchange(outside, &state, &login, &valid, origin)
					.await,
				Err(Error::ForbiddenBecause(_))
			));
		}
		let duplicate = format!("{login}; {login}");
		for (id, browser_cookie) in [
			("missing-transaction", login.as_str()),
			(&state, "aidash-login=wrong"),
			(&state, ""),
			(&state, duplicate.as_str()),
		] {
			assert!(matches!(
				browser
					.exchange(outside, id, browser_cookie, &valid, Some(ORIGIN))
					.await,
				Err(Error::Unauthorized)
			));
		}
		// A proof is verified only after the matching exchange is consumed.
		for jwt in [
			"invalid-token".to_owned(),
			token("pool-b", "Person", Utc::now().timestamp()),
			token("pool-a", "Person", 1),
			token("pool-a", "Person", Utc::now().timestamp() + 120),
		] {
			let (bad_state, bad_login) = browser.begin(outside, "acme.example").await;
			assert!(matches!(
				browser
					.exchange(outside, &bad_state, &bad_login, &jwt, Some(ORIGIN))
					.await,
				Err(Error::Unauthorized)
			));
		}
		let signed = browser
			.exchange(outside, &state, &login, &valid, Some(ORIGIN))
			.await
			.unwrap();
		assert_eq!(signed.status, 200);
		assert_eq!(body(&signed), json!({"return_to":"/settings"}));
		assert!(matches!(
			browser
				.exchange(outside, &state, &login, &valid, Some(ORIGIN))
				.await,
			Err(Error::Unauthorized)
		));
		let session = cookie(&signed, "aidash-session=");
		let who = auth
			.authenticate(store, outside, &request("GET", "/api/workspaces", &session))
			.await
			.unwrap();
		personal_tenant(store, outside, who.person).await;
		let (state, login) = browser.begin(outside, "acme.example").await;
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let mut row = OidcExchanges::objects()
					.filter(
						OidcExchanges::field_state_hash()
							.eq(token_hash(&SecretString::from(state.clone())).to_vec()),
					)
					.all_with_executor(tx)
					.await?
					.pop()
					.unwrap();
				row.created_at -= Duration::minutes(11);
				row.expires_at = row.created_at + Duration::minutes(10);
				row.put(tx).await
			})
			.await
			.unwrap();
		assert!(matches!(
			browser
				.exchange(outside, &state, &login, &valid, Some(ORIGIN))
				.await,
			Err(Error::Unauthorized)
		));
		let mut logout = request("POST", "/auth/logout", &session);
		assert!(matches!(
			auth.handle(store, outside, &logout).await,
			Err(Error::Unauthorized)
		));
		let csrf = cookie(&signed, "aidash-csrf=");
		logout.headers.insert(
			"x-aidash-csrf",
			HeaderValue::from_str(csrf.strip_prefix("aidash-csrf=").unwrap()).unwrap(),
		);
		assert_eq!(
			auth.handle(store, outside, &logout).await.unwrap().status,
			204
		);
		assert!(matches!(
			auth.handle(store, outside, &request("GET", "/api/session", &session))
				.await,
			Err(Error::Unauthorized)
		));
	})
	.await;
}

#[tokio::test]
async fn domain_routes_to_the_configured_pool_and_never_grants_membership() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let status = Arc::new(Status::default());
	let auth = provider(status.clone());
	let browser = Browser { store, auth: &auth };
	test_root(async |outside| {
		for domain in ["unknown.example", "eng.acme.example", "acme%252eexample"] {
			let reply = browser.login(outside, domain).await;
			assert_eq!(
				reply.headers["location"],
				"/sign-in?error=not_found&return_to=%2Fsettings"
			);
			assert!(!reply.headers.contains_key("set-cookie"));
		}
		let mut ids = Vec::new();
		for (domain, pool) in [
			("ACME.example", "pool-a"),
			("b%C3%BCcher.example", "pool-b"),
		] {
			let (state, login) = browser.begin(outside, domain).await;
			let mut req = request("GET", "/auth/gcip/transaction", &login);
			req.query.insert("state".into(), state.clone());
			let config = body(&auth.handle(store, outside, &req).await.unwrap());
			assert_eq!(config["pool_id"], pool);
			assert_eq!(config["mfa_mandatory"], pool == "pool-b");
			req.headers.remove("cookie");
			assert!(matches!(
				auth.handle(store, outside, &req).await,
				Err(Error::Unauthorized)
			));
			let signed = browser
				.exchange(
					outside,
					&state,
					&login,
					&token(pool, "Same Person", Utc::now().timestamp()),
					Some(ORIGIN),
				)
				.await
				.unwrap();
			let session = cookie(&signed, "aidash-session=");
			let identity = auth
				.authenticate(store, outside, &request("GET", "/api/workspaces", &session))
				.await
				.unwrap();
			let (tenant, workspace) = personal_tenant(store, outside, identity.person).await;
			ids.push((identity.person, tenant, workspace));
		}
		assert_ne!(ids[0].0, ids[1].0);
		assert_ne!(ids[0].1, ids[1].1);
		assert_ne!(ids[0].2, ids[1].2);
		status.outage.store(true, Ordering::SeqCst);
		let (state, login) = browser.begin(outside, "acme.example").await;
		let forbidden =
			token_with_provider("pool-a", "Person", Utc::now().timestamp(), "saml.unlisted");
		assert!(matches!(
			browser
				.exchange(outside, &state, &login, &forbidden, Some(ORIGIN))
				.await,
			Err(Error::ForbiddenBecause(_))
		));
		let (state, login) = browser.begin(outside, "acme.example").await;
		let token = token("pool-a", "Person", Utc::now().timestamp());
		assert!(matches!(
			browser
				.exchange(outside, &state, &login, &token, Some(ORIGIN))
				.await,
			Err(Error::Unavailable(_))
		));
	})
	.await;
}

async fn last_checked(store: &Store, outside: &mut OutsideTx, minutes: i64) {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let mut row = Identities::objects()
				.filter(Identities::field_subject().eq("person"))
				.all_with_executor(tx)
				.await?
				.pop()
				.unwrap();
			row.last_valid_at = Some(Utc::now() - Duration::minutes(minutes));
			row.put(tx).await
		})
		.await
		.unwrap();
}

#[tokio::test]
async fn a_status_outage_has_a_deadline_and_a_revoked_session_stays_revoked() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let status = Arc::new(Status::default());
	let auth = provider(status.clone());
	let browser = Browser { store, auth: &auth };
	test_root(async |outside| {
		let (state, login) = browser.begin(outside, "acme.example").await;
		let now = Utc::now().timestamp();
		let signed = browser
			.exchange(
				outside,
				&state,
				&login,
				&token("pool-a", "Person", now),
				Some(ORIGIN),
			)
			.await
			.unwrap();
		let session = request("GET", "/api/session", &cookie(&signed, "aidash-session="));
		status.outage.store(true, Ordering::SeqCst);
		last_checked(store, outside, 6).await;
		assert_eq!(
			body(&auth.handle(store, outside, &session).await.unwrap())["display_name"],
			"Person"
		);
		last_checked(store, outside, 16).await;
		assert!(matches!(
			auth.handle(store, outside, &session).await,
			Err(Error::Unavailable(_))
		));
		status.outage.store(false, Ordering::SeqCst);
		status.since.store(now + 1, Ordering::SeqCst);
		assert!(matches!(
			auth.handle(store, outside, &session).await,
			Err(Error::Unauthorized)
		));
		status.since.store(0, Ordering::SeqCst);
		assert!(matches!(
			auth.handle(store, outside, &session).await,
			Err(Error::Unauthorized)
		));
	})
	.await;
}

#[tokio::test]
async fn a_disabled_account_at_sign_in_also_loses_its_recent_session() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let status = Arc::new(Status::default());
	let auth = provider(status.clone());
	let browser = Browser { store, auth: &auth };
	test_root(async |outside| {
		let (state, login) = browser.begin(outside, "acme.example").await;
		let jwt = token("pool-a", "Person", Utc::now().timestamp());
		let signed = browser
			.exchange(outside, &state, &login, &jwt, Some(ORIGIN))
			.await
			.unwrap();
		let session = request("GET", "/api/session", &cookie(&signed, "aidash-session="));
		assert_eq!(
			auth.handle(store, outside, &session).await.unwrap().status,
			200
		);
		status.disabled.store(true, Ordering::SeqCst);
		let (state, login) = browser.begin(outside, "acme.example").await;
		let fresh = token("pool-a", "Person", Utc::now().timestamp());
		assert!(matches!(
			browser
				.exchange(outside, &state, &login, &fresh, Some(ORIGIN))
				.await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AccountSuspended
			))
		));
		assert!(matches!(
			auth.handle(store, outside, &session).await,
			Err(Error::Unauthorized)
		));
	})
	.await;
}
