// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Real Pages + server_fn + OIDC/BFF + PostgreSQL workflows. Only the external
//! GCIP browser module/key/status dependencies are fixtures; product handlers,
//! sessions, cookies, CSRF, migrations and distribution remain production code.
use super::*;
use reinhardt::test::fixtures::wasm::e2e::{BrowserClient, Locator, browser_client};
use std::path::PathBuf;

pub(super) struct BrowserUpstream(pub crate::config::urls::Application);
#[async_trait::async_trait]
impl Handler for BrowserUpstream {
	async fn handle(
		&self,
		request: reinhardt::Request,
	) -> reinhardt::core::exception::Result<reinhardt::Response> {
		if request.uri.path() == "/assets/gcip-sdk.js" {
			let primary = upstream_flow::signed_token(
				"browser-primary",
				Utc::now().timestamp() - 1,
				json!({}),
			);
			let other =
				upstream_flow::signed_token("browser-other", Utc::now().timestamp() - 1, json!({}));
			let source = format!(
				r#"
export async function createClient() {{
 let pending;
 const proof = email => email.startsWith('other') ? {other:?} : {primary:?};
 return {{
  password:async email=>{{ pending=proof(email); if(globalThis.fixtureFactor) throw Object.assign(new Error('factor due'),{{code:globalThis.fixtureFactor==='challenge'?'aidash/second-factor-required':'aidash/enrollment-required'}}); return pending; }},
  popup:async()=>{primary:?},redirectResult:async()=>null,
  register:async()=>true,resend:async()=>true,
  resolveSecondFactor:async()=>pending,
  startEnrollment:async()=>({{secret:'FIXTURESETUPKEY',uri:'otpauth://totp/Aidash:test?secret=FIXTURESETUPKEY'}}),
  finishEnrollment:async()=>pending,close:async()=>{{}}
 }};
}}
"#
			);
			return Ok(reinhardt::Response::ok()
				.with_body(source)
				.with_header("content-type", "text/javascript"));
		}
		self.0.handle(request).await
	}
}

fn assets() -> PathBuf {
	PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dist")
}
async fn product_fixture() -> Fixture {
	assert!(
		assets().join("index.html").is_file(),
		"build Auth and Marketplace Pages first"
	);
	fixture(|auth| {
		Arc::make_mut(&mut auth.config).assets_dir = Some(assets());
		auth.verifier = Arc::new(aidash_gcp::gcip::TokenVerifier {
			project: "fixture-project".into(),
			keys: Arc::new(upstream_flow::FixtureKeys),
		});
		auth.upstream = Arc::new(upstream_flow::EnabledSource);
	})
	.await
}
async fn text(browser: &BrowserClient, selector: &str, expected: &str) {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
	loop {
		if browser
			.get_text(selector)
			.await
			.is_ok_and(|value| value.contains(expected))
		{
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"missing {expected} in {selector}; page: {}",
			browser.source().await.unwrap_or_default()
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
}
async fn click(browser: &BrowserClient, label: &str) {
	browser
		.inner()
		.wait()
		.at_most(Duration::from_secs(20))
		.for_element(Locator::XPath(&format!(
			"//button[normalize-space()='{label}']"
		)))
		.await
		.unwrap()
		.click()
		.await
		.unwrap();
}
async fn password(browser: &BrowserClient, email: &str) {
	browser
		.wait_for("input[type=email]:not([disabled])")
		.await
		.unwrap();
	browser.type_into("input[type=email]", email).await.unwrap();
	browser
		.type_into("input[type=password]", "fixture-password")
		.await
		.unwrap();
	browser
		.click("form button[type=submit]:not([disabled])")
		.await
		.unwrap();
}
async fn no_product_tokens(browser: &BrowserClient) {
	let visible = browser
		.execute_js(
			"return {local: {...localStorage}, session: {...sessionStorage}, cookie:document.cookie}",
			vec![],
		)
		.await
		.unwrap()
		.to_string();
	assert!(
		!visible.contains("access_token")
			&& !visible.contains("refresh_token")
			&& !visible.contains("id_token")
	);
	assert!(
		!visible.contains("marketplace-session=") && !visible.contains("aidash-auth="),
		"opaque session cookies must remain HttpOnly"
	);
}
