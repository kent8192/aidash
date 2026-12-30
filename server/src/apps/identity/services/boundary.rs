//! Authentication and transaction visibility at the HTTP boundary.
use super::deployment_administrator_token;
use super::http_auth::{InboundCall, bearer, browser_deployment_administrator_allowed};
use crate::apps::identity::models::DashboardRegistrationRequest;
use crate::{
	Error, Result, authorization::identity::Actor, config::PROTOCOL_VERSION, dashboard_auth,
	database::visibility::VisibilityEpoch, federation::Federation,
};
use aidash_application::{
	federation::inbound::{Inbound, Proof},
	tenancy::TenancyScope,
};
use aidash_capability::federation::FederationClaims;
use aidash_domain::federation::protocol::compatible;
use aidash_domain::nodes::NodeAddress;
use async_trait::async_trait;
use http::Method;
use http::header::{AUTHORIZATION, CACHE_CONTROL};
use reinhardt::http::{Handler, Middleware, ViewResult};
use reinhardt::{Injectable, InjectionContext, Request, Response};
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Requirement {
	Public,
	Authenticated,
	Administered,
	DeploymentAdministrator,
	Peer,
	AcpOperation,
}

/// Whether a request waits behind an Authority Change before it holds anything
/// (ADR 0121).
#[derive(Clone, Copy)]
enum Entrance {
	/// New work.
	Waits,
	/// A stop, which a person can always make.
	Open,
	/// A stop unless the request starts work again, which the function tells from
	/// the request, since the boundary decides before the route can.
	OpenUnlessStarting(fn(&Request) -> bool),
}

impl Entrance {
	fn waits(self, request: &Request) -> bool {
		match self {
			Self::Waits => true,
			Self::Open => false,
			Self::OpenUnlessStarting(starts_work) => starts_work(request),
		}
	}
}

/// Route policy evaluated before resolving request-scoped services.
#[derive(Clone, Copy)]
pub struct AccessBoundary {
	requirement: Requirement,
	visibility: bool,
	entrance: Entrance,
}

impl AccessBoundary {
	pub fn public() -> Self {
		Self {
			requirement: Requirement::Public,
			visibility: false,
			entrance: Entrance::Waits,
		}
	}
	/// A Tenant route: only a Tenant Subject (browser Mapping or Subject
	/// Credential) is admitted. A Deployment Administrator, whether a browser
	/// grant context or a Host Access token, is refused with 403
	/// before the handler runs, so Tenant content never reaches it (#484, #301).
	pub fn authenticated() -> Self {
		Self {
			requirement: Requirement::Authenticated,
			visibility: false,
			entrance: Entrance::Waits,
		}
	}
	/// A route that is part of administering the Deployment: both Tenant
	/// Subjects and Deployment Administrators are admitted, and the handler
	/// keeps its own per-actor checks. Use it only where an administrator is
	/// meant to act, never for Tenant content (#484, #301).
	pub fn administered() -> Self {
		Self {
			requirement: Requirement::Administered,
			visibility: false,
			entrance: Entrance::Waits,
		}
	}
	pub fn deployment_administrator() -> Self {
		Self {
			requirement: Requirement::DeploymentAdministrator,
			visibility: false,
			entrance: Entrance::Waits,
		}
	}
	pub fn peer() -> Self {
		Self {
			requirement: Requirement::Peer,
			visibility: false,
			entrance: Entrance::Waits,
		}
	}
	/// Internal ACP control endpoint authenticated strictly by a short-lived,
	/// single-Operation bearer token scoped to the Operation ID in the URL path
	/// (ADR 0279).
	pub fn acp_operation() -> Self {
		Self {
			requirement: Requirement::AcpOperation,
			visibility: false,
			entrance: Entrance::Open,
		}
	}
	pub fn with_visibility(mut self) -> Self {
		self.visibility = true;
		self
	}
	/// A route that stops work, so that a person can always stop it while an
	/// Authority Change waits (ADR 0121).
	pub fn stops_work(mut self) -> Self {
		self.entrance = Entrance::Open;
		self
	}
	/// [`Self::stops_work`] for a route that also starts work again, such as one
	/// that resumes a Run. `starts_work` tells those requests, which wait at the
	/// entrance like any new work, before starting their Visibility Epoch.
	pub fn stops_work_unless(mut self, starts_work: fn(&Request) -> bool) -> Self {
		self.entrance = Entrance::OpenUnlessStarting(starts_work);
		self
	}

	async fn authorize(
		&self,
		outside: &mut aidash_application::OutsideTx,
		runtime: &Federation,
		request: &Request,
	) -> Result<()> {
		match self.requirement {
			Requirement::Public => return Ok(()),
			Requirement::Peer => {
				if !request
					.headers
					.get("x-aidash-protocol")
					.and_then(|v| v.to_str().ok())
					.is_some_and(|peer| compatible(PROTOCOL_VERSION, peer))
				{
					return Err(Error::Invalid("unsupported federation protocol".into()));
				}
				admit_peer(outside, runtime, request).await?;
				return Ok(());
			}
			Requirement::AcpOperation => {
				let token = bearer(&request.headers).ok_or(Error::Unauthorized)?;
				if !crate::apps::execution::services::acp_control::recognizes(token) {
					return Err(Error::Unauthorized);
				}
				let expected = crate::apps::execution::services::acp_control::path_operation_id(
					request.uri.path(),
				)
				.ok_or(Error::Unauthorized)?;
				let claims = crate::apps::execution::services::acp_control::verify_token(
					&runtime.config.transaction_seed_key,
					token,
					expected,
					chrono::Utc::now().timestamp(),
				)?;
				request.extensions.insert(claims);
				return Ok(());
			}
			Requirement::Authenticated
			| Requirement::Administered
			| Requirement::DeploymentAdministrator => {}
		}
		let token = bearer(&request.headers);
		let mut binding = runtime.store.pool.clone();
		let mut app_token = false;
		let actor = if let Some(caller) = request.extensions.get::<super::configurator::Caller>() {
			Actor::Subject(caller.identity)
		} else if let Some(token) =
			token.filter(|token| crate::apps::collections::scope_token::recognizes(token))
		{
			if !matches!(request.uri.path(), "/api/app" | "/api/app/drive/content") {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let (identity, scope) = crate::apps::collections::scope_token::verify(runtime, token)?;
			let scope = crate::apps::tenant_apps::reach::current_scope(
				outside,
				&runtime.store,
				&identity,
				scope,
			)
			.await?;
			request.extensions.insert(scope);
			app_token = true;
			Actor::Subject(identity)
		} else if let Some(token) =
			token.filter(|token| deployment_administrator_token::recognizes(token))
		{
			let origin = deployment_administrator_token::origin(outside, runtime, token).await?;
			// Preserve the former bearer route policy. The browser has its own
			// write allowlist because it acts in an interactive context.
			if !matches!(
				self.requirement,
				Requirement::Administered | Requirement::DeploymentAdministrator
			) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			request.extensions.insert(origin);
			Actor::DeploymentAdministrator
		} else if request.headers.contains_key(AUTHORIZATION)
			&& crate::apps::identity::repositories::desktop::access_token(&request.headers)
				.is_none()
		{
			let (actor, owner) = super::credential_cells::authenticate(
				outside,
				&runtime.store,
				token.ok_or(Error::Unauthorized)?,
			)
			.await?;
			binding = owner;
			actor
		} else {
			if runtime.config.dashboard_session().is_none() {
				return Err(Error::Unauthorized);
			}
			let (actor, origin) = dashboard_auth::actor_from_headers(
				outside,
				runtime,
				&request.headers,
				&request.method,
			)
			.await?;
			if matches!(actor, Actor::DeploymentAdministrator)
				&& !browser_deployment_administrator_allowed(&request.method, request.uri.path())
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			request.extensions.insert(origin);
			actor
		};
		if !app_token && let Actor::Subject(identity) = &actor {
			// Even identity-only endpoints that do not open an Access transaction
			// are new protected operations. User-issued bearer credentials retain
			// their original source Mapping and must check the common authority.
			identity.check_binding(outside, &binding).await?;
		}
		if matches!(self.requirement, Requirement::DeploymentAdministrator)
			&& !matches!(actor, Actor::DeploymentAdministrator)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if matches!(self.requirement, Requirement::Authenticated)
			&& matches!(actor, Actor::DeploymentAdministrator)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		request.extensions.insert(actor);
		Ok(())
	}
}

#[async_trait]
impl Middleware for AccessBoundary {
	async fn process(&self, request: Request, next: Arc<dyn Handler>) -> ViewResult<Response> {
		let auth_response = request.uri.path().starts_with("/auth/");
		let result: Result<Response> = async {
			let context = request
				.get_di_context::<Arc<InjectionContext>>()
				.ok_or_else(|| {
					Error::Unavailable("HTTP dependency context is unavailable".into())
				})?;
			let runtime = Federation::inject(&context)
				.await
				.map_err(|error| Error::Unavailable(error.to_string()))?;
			crate::database::run_owner(crate::database::run_root(async |outside| {
				self.authorize(outside, &runtime, &request).await
			}))
			.await?;
			let protection = reinhardt::Depends::<crate::http::Protection>::resolve_from_registry(
				&context, true,
			)
			.await
			.map_err(|e| Error::Unavailable(e.to_string()))?;
			let actor = request.extensions.get::<Actor>();
			if !protection.authenticated(&request, actor.as_ref()) {
				return Ok(Response::new(reinhardt::StatusCode::TOO_MANY_REQUESTS)
					.with_header("Retry-After", "1"));
			}
			// New work waits behind an Authority Change before starting its
			// Visibility Epoch. A peer request may be a callback from work this
			// Node is running, so it skips the wait (ADR 0121).
			if self.entrance.waits(&request)
				&& let Some(Actor::Subject(identity)) = actor.as_ref()
			{
				crate::database::authority_change::enter(&runtime.store.pool, &identity.tenant)
					.await;
			}
			let browser = request.extensions.get::<dashboard_auth::BrowserOrigin>();
			let self_identity_write = browser.as_ref().is_some_and(|origin| {
				request
					.uri
					.path()
					.strip_prefix("/api/dashboard/identities/")
					.and_then(|path| {
						path.strip_suffix("/deployment-administrator-grant")
							.or_else(|| path.strip_suffix("/restore"))
							.or_else(|| path.strip_suffix("/display-erasure"))
					})
					.and_then(|id| uuid::Uuid::parse_str(id).ok())
					== Some(origin.identity_id)
			});
			if self_identity_write && request.method != Method::GET {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let registration_decision = request
				.uri
				.path()
				.strip_prefix("/api/dashboard/registrations/")
				.and_then(|path| {
					path.strip_suffix("/approve")
						.or_else(|| path.strip_suffix("/reject"))
				})
				.and_then(|id| uuid::Uuid::parse_str(id).ok());
			if let (Some(origin), Some(registration)) = (browser.as_ref(), registration_decision)
				&& request.method != Method::GET
			{
				// Nobody decides their own registration. Every other write checks the
				// Deployment Administrator's grant in the transaction that writes
				// (ADR 0234), so no transaction of this boundary is open beside it.
				let identity =
					crate::database::run_owner(crate::database::run_root(async |outside| {
						runtime
							.store
							.pool
							.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
								DashboardRegistrationRequest::identity_of(tx, registration).await
							})
							.await
					}))
					.await?;
				if identity == Some(origin.identity_id) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
			}
			let _visibility = if self.visibility {
				Some(
					crate::database::run_owner(crate::database::run_root(async |outside| {
						VisibilityEpoch::begin_for(outside, &runtime.store, "http").await
					}))
					.await?,
				)
			} else {
				None
			};
			let mut response = next.handle(request).await?;
			if matches!(
				self.requirement,
				Requirement::Authenticated
					| Requirement::Administered
					| Requirement::DeploymentAdministrator
			) {
				response
					.headers
					.insert(CACHE_CONTROL, "no-store".parse().expect("static header"));
			}
			Ok(response)
		}
		.await;
		let mut response = result.unwrap_or_else(Error::http_response);
		if auth_response {
			super::oidc::no_store(&mut response);
		}
		Ok(response)
	}
}

/// Decides who a Federation request is, from the token it carries and the
/// request it is bound to (ADR 0064). Every refusal up to the signature is the
/// same `Unauthorized`.
async fn admit_peer(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	request: &Request,
) -> Result<()> {
	let token = bearer(&request.headers).ok_or(Error::Unauthorized)?;
	let claims = FederationClaims::unverified(token).map_err(|_| Error::Unauthorized)?;
	let digest = super::http_auth::peer_request(request).ok_or(Error::Unauthorized)?;
	let (Ok(sender), Ok(receiver)) = (
		NodeAddress::parse(&claims.sub),
		NodeAddress::parse(&claims.aud),
	) else {
		return Err(Error::Unauthorized);
	};
	let inbound = Inbound {
		receiver,
		sender: sender.clone(),
		subject: claims.subject,
		proof: Proof::Token(token.to_owned()),
	};
	let admitted = crate::apps::federation::remote::services::inbound::accept(
		outside, inbound, &digest, runtime,
	)
	.await?;
	request
		.extensions
		.insert(crate::http::AuthenticatedPeer(sender.to_string()));
	request.extensions.insert(InboundCall(admitted));
	Ok(())
}
