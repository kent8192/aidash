// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_application::{sign_in::Callback, tenants::token_hash};
use aidash_gcp::gcip::issuer;
use aidash_server::{
	database::scope::DatabaseScope::Global,
	http::{Reply, Request},
	models::OidcExchanges,
};
use chrono::Utc;
use http::{
	HeaderValue, StatusCode,
	header::{CACHE_CONTROL, LOCATION, REFERRER_POLICY, SET_COOKIE},
};
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::json;
use url::form_urlencoded;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
	state: String,
	id_token: String,
}

pub(super) fn cookie(req: &Request, name: &str) -> Result<SecretString> {
	let mut matches = req
		.headers
		.get_all("cookie")
		.iter()
		.filter_map(|h| h.to_str().ok())
		.flat_map(|line| line.split(';'))
		.filter_map(|pair| pair.trim().split_once('='))
		.filter(|(key, _)| *key == name);
	match (matches.next(), matches.next()) {
		(Some((_, value)), None) if !value.is_empty() => Ok(value.to_owned().into()),
		_ => Err(Error::Unauthorized),
	}
}

fn set(reply: &mut Reply, name: &str, value: &str, age: i64) -> Result<()> {
	let private = if name == "aidash-csrf" {
		""
	} else {
		"; HttpOnly"
	};
	let cookie = format!("{name}={value}; Path=/; Max-Age={age}; SameSite=Lax; Secure{private}");
	reply.headers.append(
		SET_COOKIE,
		HeaderValue::from_str(&cookie)
			.map_err(|_| Error::Internal("Invalid login cookie".into()))?,
	);
	Ok(())
}

pub(super) fn sign_in_redirect(params: &[(&str, &str)]) -> Result<Reply> {
	sign_in_page(params)
}

fn sign_in_page(params: &[(&str, &str)]) -> Result<Reply> {
	let query = form_urlencoded::Serializer::new(String::new())
		.extend_pairs(params)
		.finish();
	let mut reply = Reply::empty(StatusCode::SEE_OTHER);
	reply.headers.insert(
		LOCATION,
		HeaderValue::from_str(&format!("/sign-in?{query}"))
			.map_err(|_| Error::Invalid("Invalid login destination".into()))?,
	);
	Ok(reply)
}

impl Gcip {
	pub(super) fn origin<'a>(&self, req: &'a Request) -> Result<&'a str> {
		req.header("origin")
			.filter(|origin| {
				*origin == self.config.public_origin
					&& req.headers.get_all("origin").iter().count() == 1
			})
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	}

	pub async fn handle(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		req: &Request,
	) -> Result<Reply> {
		let login = Login { gcip: self, store };
		let mut reply = match (req.method.as_str(), req.path.as_str()) {
			("GET", "/auth/config") => Reply::json(json!({"enabled":true,"provider":"gcip"}))?,
			("GET" | "POST", "/auth/login") => login.start(outside, req).await?,
			("GET", "/auth/gcip/transaction") => {
				let state = req.query.get("state").ok_or(Error::Unauthorized)?;
				let browser = cookie(req, "aidash-login")?;
				let issuer = login.pending(outside, state, &browser).await?;
				let pool = self.pool(&issuer).ok_or(Error::Unauthorized)?;
				Reply::json(json!({
					"project_id": self.config.project_id,
					"api_key": self.config.web_api_key,
					"auth_domain": self.config.auth_domain(),
					"pool_id": pool,
					"providers": self.providers(pool),
					"password_sign_up": self.config.password_sign_up.contains(pool),
					"mfa_mandatory": self.config.mfa_mandatory.contains(pool),
				}))?
			}
			("POST", "/auth/gcip/exchange") => login.exchange(outside, req).await?,
			("GET", "/api/session") => {
				let who = login.profile(outside, req).await?;
				Reply::json(
					json!({"identity_id":who.id,"display_name":who.display_name,"email":who.verified_email}),
				)?
			}
			("POST", "/auth/activity" | "/auth/logout" | "/auth/logout-all") => {
				login.profile(outside, req).await?;
				let mut reply = Reply::empty(StatusCode::NO_CONTENT);
				if req.path != "/auth/activity" {
					set(&mut reply, "aidash-session", "", 0)?;
					set(&mut reply, "aidash-csrf", "", 0)?;
				}
				reply
			}
			_ => return Err(Error::NotFound("GCIP route".into())),
		};
		reply
			.headers
			.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
		reply
			.headers
			.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
		Ok(reply)
	}
}

impl Login<'_> {
	async fn start(&self, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
		let config = &self.gcip.config;
		let (fields, pool) = if req.method == "POST" {
			self.gcip.origin(req)?;
			let form = form_urlencoded::parse(&req.body)
				.into_owned()
				.collect::<std::collections::HashMap<_, _>>();
			let pool = form
				.get("email")
				.and_then(|email| settings::routed_pool(&config.sign_in_domains, email))
				.or(config.shared_pool.as_deref())
				.map(str::to_owned);
			(form, pool)
		} else {
			let pool = match self.profile(outside, req).await {
				Ok(person) => self.gcip.pool(&person.issuer).map(str::to_owned),
				Err(Error::Unauthorized) => None,
				Err(error) => return Err(error),
			};
			(req.query.clone(), pool)
		};
		let destination = fields.get("return_to").map_or("/", String::as_str);
		if destination.len() > 1024
			|| !destination.starts_with('/')
			|| destination.starts_with("//")
			|| destination.contains('\\')
			|| destination.chars().any(char::is_control)
		{
			return Err(Error::Invalid("Invalid return destination".into()));
		}
		let Some(pool) = pool else {
			return if req.method == "GET" {
				sign_in_page(&[("return_to", destination)])
			} else {
				sign_in_page(&[("error", "not_found"), ("return_to", destination)])
			};
		};
		let login = self
			.service(&issuer(&config.project_id, &pool))
			.start(outside, destination, Utc::now())
			.await?;
		let mut reply = sign_in_page(&[("state", login.state.expose_secret())])?;
		set(
			&mut reply,
			"aidash-login",
			login.browser.expose_secret(),
			600,
		)?;
		Ok(reply)
	}

	/// Resolve the original issuer from the bound exchange, never the submitted token.
	/// Service::callback repeats the comparison while consuming the row under lock.
	async fn pending(
		&self,
		outside: &mut OutsideTx,
		state: &str,
		browser: &SecretString,
	) -> Result<String> {
		if state.is_empty() || state.len() > 256 {
			return Err(Error::Unauthorized);
		}
		let state_hash = token_hash(&SecretString::from(state.to_owned()));
		self.store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let row = OidcExchanges::objects()
					.filter(OidcExchanges::field_state_hash().eq(state_hash.to_vec()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or(Error::Unauthorized)?;
				let now = Utc::now();
				if row.consumed_at.is_some()
					|| row.created_at > now
					|| row.expires_at <= now
					|| row.browser_hash != token_hash(browser)
					|| row.callback_uri != self.gcip.callback.as_str()
				{
					return Err(Error::Unauthorized);
				}
				Ok(row.issuer)
			})
			.await
	}

	async fn exchange(&self, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
		let origin = self.gcip.origin(req)?;
		let Exchange { state, id_token } = serde_json::from_slice(&req.body)
			.map_err(|_| Error::Invalid("Invalid GCIP exchange".into()))?;
		let browser = cookie(req, "aidash-login")?;
		let issuer = self.pending(outside, &state, &browser).await?;
		let signed = self
			.service(&issuer)
			.callback(
				outside,
				Callback {
					state: &state.into(),
					browser: &browser,
					origin,
					proof: &id_token.into(),
				},
				Utc::now(),
			)
			.await
			.map_err(|e| match e {
				aidash_application::Error::IdentityStatusUnavailable => {
					Error::Unavailable("GCIP status unavailable".into())
				}
				aidash_application::Error::IdentityDisabled => Error::Unauthorized,
				error => error.into(),
			})?;
		let mut reply = Reply::json(json!({"return_to":signed.return_to}))?;
		let age = self.gcip.config.session_absolute_seconds;
		set(
			&mut reply,
			"aidash-session",
			signed.token.expose_secret(),
			age,
		)?;
		set(&mut reply, "aidash-csrf", signed.csrf.expose_secret(), age)?;
		set(&mut reply, "aidash-login", "", 0)?;
		Ok(reply)
	}
}
