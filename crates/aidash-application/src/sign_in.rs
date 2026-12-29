//! Browser-bound sign-in. An issuer and subject identify a person globally.
//! A session grants no Workspace authority. Each request still needs membership.
use crate::{
	Error, OutsideTx, Result,
	provider_authorization::{challenge, random_secret},
	workspaces::{WorkspaceDirectory, first_login, token_hash},
};
use aidash_domain::{
	Workspace,
	identity::{
		Principal,
		authority::{DashboardStatusFailure, dashboard_status},
		dashboard::{Account, LogoutClaims, SignIn, session_revoked},
	},
	ids::IdentityId,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use secrecy::SecretString;
use subtle::ConstantTimeEq;
use url::Url;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Binding {
	pub state_hash: [u8; 32],
	pub browser_hash: [u8; 32],
}

/// The unconsumed part of one oidc_exchanges row, held only by the server.
pub struct Pending {
	pub id: Uuid,
	pub binding: Binding,
	pub issuer: String,
	pub nonce: SecretString,
	pub pkce_verifier: SecretString,
	pub callback_uri: Url,
	pub return_to: String,
	pub created_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
}

pub struct Started {
	pub state: SecretString,
	pub browser: SecretString,
	pub nonce: SecretString,
	pub pkce_challenge: String,
}

pub struct Callback<'a> {
	pub origin: &'a str,
	pub state: &'a SecretString,
	pub browser: &'a SecretString,
	pub proof: &'a SecretString,
}

pub struct Verified {
	pub sign_in: SignIn,
	pub provider_session: Option<String>,
}

#[async_trait]
pub trait Verifier: Send + Sync {
	/// The trusted adapter checks the signature, audience, issuer, lifetime and
	/// login binding (OIDC nonce, PKCE verifier and redirect URI, or SSO pool).
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		pending: &Pending,
		proof: &SecretString,
	) -> Result<Verified>;
	fn reports_status(&self, issuer: &str) -> bool;
}

/// The session columns become visible together on the consumed exchange.
#[derive(Clone)]
pub struct Session {
	pub exchange_id: Uuid,
	pub identity_id: IdentityId,
	pub auth_time: DateTime<Utc>,
	pub provider_session: Option<String>,
	pub session_token_hash: [u8; 32],
	pub csrf_hash: [u8; 32],
	pub session_expires_at: DateTime<Utc>,
	pub session_last_seen_at: Option<DateTime<Utc>>,
	pub session_ended_at: Option<DateTime<Utc>>,
}

/// Provider logout follows signature and audience verification. Scope the
/// subject and session to this issuer and consume its replay id atomically.
pub enum Revocation<'a> {
	Browser {
		exchange_id: Uuid,
		token_hash: [u8; 32],
	},
	Provider {
		issuer: &'a str,
		claims: &'a LogoutClaims,
	},
}

#[async_trait]
pub trait Repository: Send + Sync {
	async fn reserve(&self, outside: &mut OutsideTx, pending: Pending) -> Result<()>;
	/// Compare both hashes, issuer and callback URI, and set consumed_at iff
	/// still pending and unexpired, in one short transaction before provider I/O.
	async fn consume(
		&self,
		outside: &mut OutsideTx,
		binding: Binding,
		issuer: &str,
		callback_uri: &Url,
		now: DateTime<Utc>,
	) -> Result<Option<Pending>>;
	/// Upsert by the exact (issuer, subject) only. Persist display attributes
	/// independently of account status. Never reset disabled_at or valid_since.
	async fn identify(
		&self,
		outside: &mut OutsideTx,
		verified: &SignIn,
		now: DateTime<Utc>,
	) -> Result<Account>;
	/// Recheck the identity and revocation cutoff under lock. Set session
	/// columns only once, on this issuer's consumed exchange.
	async fn open(&self, outside: &mut OutsideTx, session: Session) -> Result<()>;
	/// Load the account and exchange together, including current revocations.
	async fn session(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> Result<Option<(Account, Session)>>;
	async fn revoke(
		&self,
		outside: &mut OutsideTx,
		target: Revocation<'_>,
		now: DateTime<Utc>,
	) -> Result<()>;
}

pub struct SignedIn {
	pub identity_id: IdentityId,
	pub personal: Workspace,
	pub return_to: String,
	pub token: SecretString,
	pub csrf: SecretString,
}

pub struct Service<'a> {
	pub repository: &'a dyn Repository,
	pub directory: &'a dyn WorkspaceDirectory,
	pub verifier: &'a dyn Verifier,
	/// Both values are deployment configuration, never callback parameters.
	pub issuer: &'a str,
	pub callback_uri: &'a Url,
	pub session_lifetime: Duration,
}

impl Service<'_> {
	pub async fn start(
		&self,
		outside: &mut OutsideTx,
		return_to: &str,
		now: DateTime<Utc>,
	) -> Result<Started> {
		if self.issuer.is_empty()
			|| self.session_lifetime <= Duration::zero()
			|| !matches!(self.callback_uri.scheme(), "https" | "http")
			|| self.callback_uri.host_str().is_none()
			|| !return_to.starts_with('/')
			|| return_to.starts_with("//")
			|| return_to.contains('\\')
			|| return_to.chars().any(char::is_control)
		{
			return Err(Error::Invalid(
				"invalid sign-in destination or configuration".into(),
			));
		}
		let state = SecretString::from(random_secret());
		let browser = SecretString::from(random_secret());
		let nonce = SecretString::from(random_secret());
		let pkce_verifier = SecretString::from(random_secret());
		let pkce_challenge = challenge(&pkce_verifier);
		self.repository
			.reserve(
				outside,
				Pending {
					id: Uuid::now_v7(),
					binding: Binding {
						state_hash: token_hash(&state),
						browser_hash: token_hash(&browser),
					},
					issuer: self.issuer.into(),
					nonce: nonce.clone(),
					pkce_verifier,
					callback_uri: self.callback_uri.clone(),
					return_to: return_to.into(),
					created_at: now,
					expires_at: now + Duration::minutes(10),
				},
			)
			.await?;
		Ok(Started {
			state,
			browser,
			nonce,
			pkce_challenge,
		})
	}

	fn origin(&self, actual: &str) -> Result<()> {
		if actual != self.callback_uri.origin().ascii_serialization() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		Ok(())
	}

	fn current(
		&self,
		account: &Account,
		auth_time: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Result<IdentityId> {
		if account.id.is_nil()
			|| account.issuer != self.issuer
			|| account.subject.is_empty()
			|| session_revoked(auth_time, account.valid_since)
		{
			return Err(Error::Unauthorized);
		}
		dashboard_status(
			Some((
				account.issuer.clone(),
				account.last_valid_at,
				account.disabled_at,
			)),
			now,
			|issuer| self.verifier.reports_status(issuer),
		)
		.map_err(|failure| match failure {
			DashboardStatusFailure::Forbidden => Error::IdentityDisabled,
			DashboardStatusFailure::Unavailable => Error::IdentityStatusUnavailable,
		})?;
		Ok(account.id.into())
	}

	pub async fn callback(
		&self,
		outside: &mut OutsideTx,
		callback: Callback<'_>,
		now: DateTime<Utc>,
	) -> Result<SignedIn> {
		self.origin(callback.origin)?;
		let binding = Binding {
			state_hash: token_hash(callback.state),
			browser_hash: token_hash(callback.browser),
		};
		let pending = self
			.repository
			.consume(outside, binding, self.issuer, self.callback_uri, now)
			.await?
			.filter(|p| {
				p.binding == binding
					&& p.issuer == self.issuer
					&& &p.callback_uri == self.callback_uri
					&& p.created_at <= now
					&& now < p.expires_at
			})
			.ok_or(Error::Unauthorized)?;
		let Verified {
			sign_in,
			provider_session,
		} = self
			.verifier
			.verify(outside, &pending, callback.proof)
			.await?;
		let skew = Duration::seconds(30);
		if sign_in.issuer != self.issuer
			|| sign_in.subject.is_empty()
			|| sign_in.auth_time < pending.created_at - skew
			|| sign_in.auth_time > now + skew
		{
			return Err(Error::Unauthorized);
		}
		let account = self.repository.identify(outside, &sign_in, now).await?;
		if account.subject != sign_in.subject {
			return Err(Error::Unauthorized);
		}
		let identity_id = self.current(&account, sign_in.auth_time, now)?;
		let personal = first_login(outside, self.directory, identity_id, now).await?;
		let token = SecretString::from(random_secret());
		let csrf = SecretString::from(random_secret());
		self.repository
			.open(
				outside,
				Session {
					exchange_id: pending.id,
					identity_id,
					auth_time: sign_in.auth_time,
					provider_session,
					session_token_hash: token_hash(&token),
					csrf_hash: token_hash(&csrf),
					session_expires_at: now
						.checked_add_signed(self.session_lifetime)
						.ok_or(Error::Unauthorized)?,
					session_last_seen_at: Some(now),
					session_ended_at: None,
				},
			)
			.await?;
		Ok(SignedIn {
			identity_id,
			personal,
			return_to: pending.return_to,
			token,
			csrf,
		})
	}

	async fn live(
		&self,
		outside: &mut OutsideTx,
		token: &SecretString,
		now: DateTime<Utc>,
	) -> Result<Session> {
		let hash = token_hash(token);
		let (account, session) = self
			.repository
			.session(outside, hash)
			.await?
			.ok_or(Error::Unauthorized)?;
		if session.session_ended_at.is_some()
			|| session.session_expires_at <= now
			|| !bool::from(session.session_token_hash.ct_eq(&hash))
			|| self.current(&account, session.auth_time, now)? != session.identity_id
		{
			return Err(Error::Unauthorized);
		}
		Ok(session)
	}

	pub async fn session(
		&self,
		outside: &mut OutsideTx,
		token: &SecretString,
		now: DateTime<Utc>,
	) -> Result<Principal> {
		Ok(Principal::Person(
			self.live(outside, token, now).await?.identity_id,
		))
	}

	pub async fn logout(
		&self,
		outside: &mut OutsideTx,
		origin: &str,
		token: &SecretString,
		csrf: &SecretString,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.origin(origin)?;
		let session = self.live(outside, token, now).await?;
		if !bool::from(session.csrf_hash.ct_eq(&token_hash(csrf))) {
			return Err(Error::Unauthorized);
		}
		self.repository
			.revoke(
				outside,
				Revocation::Browser {
					exchange_id: session.exchange_id,
					token_hash: session.session_token_hash,
				},
				now,
			)
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{WorkspaceId, workspace::Membership};
	use secrecy::ExposeSecret;
	use std::sync::Mutex;

	#[derive(Default)]
	struct Fixture {
		pending: Mutex<Option<Pending>>,
		account: Mutex<Option<Account>>,
		session: Mutex<Option<Session>>,
		personal: Mutex<Option<Workspace>>,
	}

	#[async_trait]
	impl WorkspaceDirectory for Fixture {
		async fn identity_workspaces(
			&self,
			_: &mut OutsideTx,
			person: IdentityId,
		) -> Result<Vec<(Workspace, Membership)>> {
			Ok(self
				.personal
				.lock()
				.unwrap()
				.iter()
				.filter(|w| w.owner_identity_id == person)
				.map(|w| (w.clone(), w.owner_membership()))
				.collect())
		}
		async fn invitation_workspace(
			&self,
			_: &mut OutsideTx,
			_: [u8; 32],
		) -> Result<Option<WorkspaceId>> {
			Ok(None)
		}
		async fn create(
			&self,
			_: &mut OutsideTx,
			workspace: Workspace,
			member: Membership,
		) -> Result<Workspace> {
			assert_eq!(member, workspace.owner_membership());
			let mut existing = self.personal.lock().unwrap();
			assert!(existing.is_none());
			*existing = Some(workspace.clone());
			Ok(workspace)
		}
		async fn delete_owned(
			&self,
			_: &mut OutsideTx,
			id: WorkspaceId,
			owner: IdentityId,
		) -> Result<()> {
			self.personal
				.lock()
				.unwrap()
				.take_if(|w| w.id == id && w.owner_identity_id == owner)
				.map(drop)
				.ok_or(Error::Unauthorized)
		}
	}

	#[async_trait]
	impl Verifier for Fixture {
		async fn verify(
			&self,
			_: &mut OutsideTx,
			pending: &Pending,
			proof: &SecretString,
		) -> Result<Verified> {
			let issuer = if proof.expose_secret() == "other" {
				"other"
			} else {
				&pending.issuer
			};
			Ok(Verified {
				sign_in: SignIn {
					issuer: issuer.into(),
					subject: "person".into(),
					auth_time: pending.created_at,
					verified_email: None,
					display_name: None,
				},
				provider_session: Some("provider-session".into()),
			})
		}
		fn reports_status(&self, issuer: &str) -> bool {
			issuer == "status"
		}
	}

	#[async_trait]
	impl Repository for Fixture {
		async fn reserve(&self, _: &mut OutsideTx, pending: Pending) -> Result<()> {
			*self.pending.lock().unwrap() = Some(pending);
			Ok(())
		}
		async fn consume(
			&self,
			_: &mut OutsideTx,
			binding: Binding,
			issuer: &str,
			uri: &Url,
			now: DateTime<Utc>,
		) -> Result<Option<Pending>> {
			Ok(self.pending.lock().unwrap().take_if(|p| {
				p.binding == binding
					&& p.issuer == issuer
					&& &p.callback_uri == uri
					&& p.expires_at > now
			}))
		}
		async fn identify(
			&self,
			_: &mut OutsideTx,
			verified: &SignIn,
			now: DateTime<Utc>,
		) -> Result<Account> {
			Ok(self
				.account
				.lock()
				.unwrap()
				.get_or_insert_with(|| Account {
					id: Uuid::new_v4(),
					issuer: verified.issuer.clone(),
					subject: verified.subject.clone(),
					valid_since: None,
					disabled_at: None,
					last_valid_at: Some(now),
				})
				.clone())
		}
		async fn open(&self, _: &mut OutsideTx, session: Session) -> Result<()> {
			*self.session.lock().unwrap() = Some(session);
			Ok(())
		}
		async fn session(
			&self,
			_: &mut OutsideTx,
			hash: [u8; 32],
		) -> Result<Option<(Account, Session)>> {
			let account = self.account.lock().unwrap().clone();
			let session = self
				.session
				.lock()
				.unwrap()
				.clone()
				.filter(|s| s.session_token_hash == hash);
			Ok(account.zip(session))
		}
		async fn revoke(
			&self,
			_: &mut OutsideTx,
			target: Revocation<'_>,
			now: DateTime<Utc>,
		) -> Result<()> {
			let account = self.account.lock().unwrap().clone().unwrap();
			let mut current = self.session.lock().unwrap();
			let session = current.as_mut().ok_or(Error::Unauthorized)?;
			let matches = match target {
				Revocation::Browser {
					exchange_id,
					token_hash,
				} => exchange_id == session.exchange_id && token_hash == session.session_token_hash,
				Revocation::Provider { issuer, claims } => {
					issuer == account.issuer
						&& claims
							.subject
							.as_ref()
							.is_none_or(|s| s == &account.subject)
						&& claims
							.session
							.as_ref()
							.is_none_or(|sid| Some(sid) == session.provider_session.as_ref())
				}
			};
			if matches {
				session.session_ended_at = Some(now);
			}
			Ok(())
		}
	}

	fn service<'a>(store: &'a Fixture, url: &'a Url) -> Service<'a> {
		Service {
			repository: store,
			directory: store,
			verifier: store,
			issuer: "status",
			callback_uri: url,
			session_lifetime: Duration::hours(1),
		}
	}

	#[tokio::test]
	async fn only_the_bound_browser_signs_in_once_and_returns_to_its_personal_workspace() {
		OutsideTx::test_root(async |outside| {
			let store = Fixture::default();
			let url = Url::parse("https://aidash.example/auth/oidc/callback").unwrap();
			let service = service(&store, &url);
			let now = Utc::now();
			let proof = SecretString::from("ok");
			let origin = "https://aidash.example";
			assert!(
				service
					.start(outside, "//other.example", now)
					.await
					.is_err()
			);
			let start = service.start(outside, "/home", now).await.unwrap();
			let callback = || Callback {
				origin,
				state: &start.state,
				browser: &start.browser,
				proof: &proof,
			};
			assert!(
				service
					.callback(
						outside,
						Callback {
							origin: "https://other.example",
							..callback()
						},
						now
					)
					.await
					.is_err()
			);
			assert!(
				service
					.callback(
						outside,
						Callback {
							browser: &proof,
							..callback()
						},
						now
					)
					.await
					.is_err()
			);
			let signed = service.callback(outside, callback(), now).await.unwrap();
			assert!(service.callback(outside, callback(), now).await.is_err());
			assert_eq!(signed.return_to, "/home");
			assert_eq!(
				service.session(outside, &signed.token, now).await.unwrap(),
				Principal::Person(signed.identity_id)
			);
			assert!(
				service
					.logout(outside, origin, &signed.token, &proof, now)
					.await
					.is_err()
			);
			service
				.logout(outside, origin, &signed.token, &signed.csrf, now)
				.await
				.unwrap();
			assert!(service.session(outside, &signed.token, now).await.is_err());
			let next = service.start(outside, "/", now).await.unwrap();
			let again = service
				.callback(
					outside,
					Callback {
						origin,
						state: &next.state,
						browser: &next.browser,
						proof: &proof,
					},
					now,
				)
				.await
				.unwrap();
			assert_eq!(again.personal.id, signed.personal.id);
			assert_ne!(token_hash(&signed.token), token_hash(&again.token));
		})
		.await;
	}

	#[tokio::test]
	async fn expiration_issuer_mismatch_and_revocation_never_grant_access() {
		OutsideTx::test_root(async |outside| {
			let store = Fixture::default();
			let url = Url::parse("https://aidash.example/auth/oidc/callback").unwrap();
			let service = service(&store, &url);
			let now = Utc::now();
			for (proof, at) in [("other", now), ("ok", now + Duration::minutes(10))] {
				let start = service.start(outside, "/", now).await.unwrap();
				let callback = Callback {
					origin: "https://aidash.example",
					state: &start.state,
					browser: &start.browser,
					proof: &SecretString::from(proof),
				};
				assert!(matches!(
					service.callback(outside, callback, at).await,
					Err(Error::Unauthorized)
				));
				assert!(store.personal.lock().unwrap().is_none());
			}
			let start = service.start(outside, "/", now).await.unwrap();
			let callback = Callback {
				origin: "https://aidash.example",
				state: &start.state,
				browser: &start.browser,
				proof: &SecretString::from("ok"),
			};
			let login = service.callback(outside, callback, now).await.unwrap();
			assert!(matches!(
				service
					.session(outside, &login.token, now + Duration::minutes(15))
					.await,
				Err(Error::IdentityStatusUnavailable)
			));
			assert!(matches!(
				service
					.session(outside, &login.token, now + Duration::hours(1))
					.await,
				Err(Error::Unauthorized)
			));
			store.account.lock().unwrap().as_mut().unwrap().valid_since =
				Some(now + Duration::seconds(1));
			assert!(matches!(
				service.session(outside, &login.token, now).await,
				Err(Error::Unauthorized)
			));
			{
				let mut account = store.account.lock().unwrap();
				let account = account.as_mut().unwrap();
				account.valid_since = None;
				account.disabled_at = Some(now);
			}
			assert!(matches!(
				service.session(outside, &login.token, now).await,
				Err(Error::IdentityDisabled)
			));
		})
		.await;
	}
}
