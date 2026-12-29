// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Refresh upstream validity outside locks. Never move a revocation cutoff backwards.
use super::*;
use aidash_application::{sign_in::Repository, workspaces::token_hash};
use aidash_domain::identity::{
	authority::{DashboardStatusFailure, dashboard_status},
	dashboard::AccountState,
};
use aidash_server::{
	database::scope::DatabaseScope::Global,
	http::{Actor, Request},
	models::{Identities, OidcExchanges},
};
use chrono::Utc;
use reinhardt::db::orm::Model;

impl Gcip {
	pub(super) async fn status(
		&self,
		outside: &mut OutsideTx,
		store: Option<&Store>,
		issuer: &str,
		subject: &str,
	) -> Result<Option<AccountState>> {
		let started = Utc::now();
		let Ok(status) = outside
			.exclusive(async || self.services.status.lookup(issuer, subject).await)
			.await
		else {
			// An existing session can use its last check up to the domain deadline.
			return Ok(None);
		};
		let Some(store) = store else {
			return Ok(Some(status));
		};
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let row = Identities::objects()
					.filter(Identities::field_issuer().eq(issuer))
					.filter(Identities::field_subject().eq(subject))
					.select_for_update()
					.all_with_executor(tx)
					.await?
					.pop();
				if let Some(mut row) = row {
					if status.disabled {
						row.disabled_at.get_or_insert(started);
					} else if row.disabled_at.is_none() {
						row.last_valid_at = row.last_valid_at.max(Some(started));
					}
					row.valid_since = row.valid_since.max(status.valid_since);
					row.updated_at = row.updated_at.max(started);
					row.put(tx).await?;
				}
				Ok(Some(status))
			})
			.await
	}
}

impl Login<'_> {
	pub(super) async fn profile(
		&self,
		outside: &mut OutsideTx,
		req: &Request,
	) -> Result<Identities> {
		if req.headers.contains_key("authorization") {
			return Err(Error::Unauthorized);
		}
		let csrf = if matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
			None
		} else {
			self.gcip.origin(req)?;
			Some(token_hash(&SecretString::from(
				req.header("x-aidash-csrf")
					.ok_or(Error::Unauthorized)?
					.to_owned(),
			)))
		};
		let hash = token_hash(&views::cookie(req, "aidash-session")?);
		let (person, session) = self
			.store
			.session(outside, hash)
			.await?
			.ok_or(Error::Unauthorized)?;
		let now = Utc::now();
		let idle = Duration::seconds(self.gcip.config.session_idle_seconds);
		if self.gcip.pool(&person.issuer).is_none()
			|| person.disabled_at.is_some()
			|| session.session_expires_at <= now
			|| session.session_ended_at.is_some()
			|| session
				.session_last_seen_at
				.is_none_or(|seen| now - seen >= idle)
			|| session_revoked(session.auth_time, person.valid_since)
			|| csrf.is_some_and(|c| c != session.csrf_hash)
		{
			return Err(Error::Unauthorized);
		}
		if person
			.last_valid_at
			.is_none_or(|checked| now - checked >= Duration::minutes(5))
		{
			let _ = self
				.gcip
				.status(outside, Some(self.store), &person.issuer, &person.subject)
				.await?;
		}
		self.store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let mut current = Identities::objects()
					.filter(Identities::field_id().eq(person.id))
					.select_for_update()
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or(Error::Unauthorized)?;
				let mut row = OidcExchanges::objects()
					.filter(OidcExchanges::field_id().eq(session.exchange_id))
					.select_for_update()
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or(Error::Unauthorized)?;
				let now = Utc::now();
				dashboard_status(
					Some((
						current.issuer.clone(),
						current.last_valid_at,
						current.disabled_at,
					)),
					now,
					|_| true,
				)
				.map_err(|error| match error {
					DashboardStatusFailure::Forbidden => Error::Unauthorized,
					DashboardStatusFailure::Unavailable => {
						Error::Unavailable("GCIP status unavailable".into())
					}
				})?;
				if current.issuer != person.issuer
					|| row.issuer != current.issuer
					|| row.identity_id != Some(current.id)
					|| row.callback_uri != self.gcip.callback.as_str()
					|| row.session_token_hash.as_deref() != Some(hash.as_slice())
					|| row
						.auth_time
						.is_none_or(|at| session_revoked(at, current.valid_since))
					|| row.session_expires_at.is_none_or(|end| end <= now)
					|| row.session_ended_at.is_some()
					|| row
						.session_last_seen_at
						.is_none_or(|seen| now - seen >= idle)
					|| csrf.is_some_and(|c| row.csrf_hash.as_deref() != Some(c.as_slice()))
				{
					return Err(Error::Unauthorized);
				}
				if req.method == "POST" {
					match req.path.as_str() {
						"/auth/activity" => {
							row.session_last_seen_at = row.session_last_seen_at.max(Some(now));
							row.put(tx).await?;
						}
						"/auth/logout" => {
							row.session_ended_at = Some(now);
							row.put(tx).await?;
						}
						"/auth/logout-all" => {
							current.valid_since = current.valid_since.max(Some(now));
							current.updated_at = now;
							current.put(tx).await?;
							for mut exchange in OidcExchanges::objects()
								.filter(OidcExchanges::field_identity_id().eq(Some(current.id)))
								.select_for_update()
								.all_with_executor(tx)
								.await?
							{
								if exchange.session_ended_at.is_none() {
									exchange.session_ended_at = Some(now);
									exchange.put(tx).await?;
								}
							}
						}
						_ => {}
					}
				}
				Ok(current)
			})
			.await
	}
}

impl Gcip {
	pub async fn authenticate(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		req: &Request,
	) -> Result<Actor> {
		let person = Login { gcip: self, store }.profile(outside, req).await?;
		Ok(Actor {
			person: person.id.into(),
			subject: person.subject,
			email: person.verified_email,
			run: None,
			script: None,
		})
	}
}
