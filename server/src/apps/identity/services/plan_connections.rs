//! Plan Connection endpoints (#159, ADR 0007, ADR 0031, ADR 0201). The server
//! runs Sign in with ChatGPT: it keeps `state`, `nonce` and the PKCE verifier,
//! and the callback URL reaches it from a desktop relay, the server's own
//! loopback listener, or a paste. Only the owner's own dashboard or desktop
//! session may use these endpoints; a Subject Credential never can.
use super::oidc::{self, BrowserOrigin};
use crate::apps::identity::models::plan_connections::{PlanAuthorization, PlanConnectionHost};
use crate::apps::identity::serializers::plan_connections::{
	Complete, Completed, Disconnect, Models, Received, Start, Started, Status,
};
use crate::{Error, Result, authorization::identity::Actor, federation::Federation};
use aidash_application::plan_connections::{self as application, Disconnection, Owner, Pending};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::plan_connections::{self as domain, PASTE_PORT};
use aidash_domain::provider_credentials::Provider;
use chrono::{Duration, Utc};
use http::HeaderMap;
use reinhardt::{Response, injectable};
use secrecy::{ExposeSecret, SecretString};

mod loopback;

#[derive(Clone)]
pub struct PlanConnections {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> PlanConnections {
	PlanConnections { runtime }
}

fn hex_digest(value: &str) -> String {
	oidc::digest(value)
		.iter()
		.map(|b| format!("{b:02x}"))
		.collect()
}

/// The provider in the path: only Provider Catalog entries a Plan Connection
/// serves.
fn plan_provider(provider: &str) -> Result<Provider> {
	Provider::plan(provider).map_err(|_| Error::NotFound("Plan Connection provider".into()))
}

/// The owner is the subject of the caller's own Mapping in the path's Tenant,
/// acting through a dashboard or desktop session.
fn owner(actor: &Actor, origin: Option<&BrowserOrigin>, tenant: &str) -> Result<Owner> {
	let origin = origin.ok_or(Error::Forbidden)?;
	match actor {
		Actor::Subject(identity) if identity.tenant == tenant && origin.mapping_id.is_some() => {
			Ok(Owner {
				tenant: identity.tenant.clone(),
				subject: identity.subject.clone(),
			})
		}
		_ => Err(Error::Forbidden),
	}
}

/// The listener key of the owner's pending authorization in this session.
fn listener_key(origin: &BrowserOrigin, owner: &Owner, provider: Provider) -> loopback::Key {
	loopback::Key {
		session: origin.session.id,
		tenant: owner.tenant.clone(),
		subject: owner.subject.clone(),
		provider: provider.id().to_owned(),
	}
}

/// Recorded on Plan Connection events: the External Identity that acted.
fn actor_label(origin: &BrowserOrigin) -> String {
	format!("oidc:{}", origin.identity_id)
}

impl PlanConnections {
	pub(crate) async fn status(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		provider: String,
	) -> Result<Status> {
		plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let connection = match &self.runtime.store.plan_connections {
			Some(service) => service.status(&owner).await?,
			None => None,
		};
		let unavailable = self.runtime.store.plan_service().err();
		Ok(Status {
			enabled: unavailable.is_none(),
			unavailable,
			connection,
		})
	}

	/// Starts one authorization for the owner's session. A desktop client
	/// names its loopback listener's port. Otherwise the server listens on a
	/// free loopback port itself; when it cannot, the owner pastes the
	/// callback URL from a port nothing listens on.
	pub(crate) async fn start(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		headers: HeaderMap,
		tenant: String,
		provider: String,
		input: Start,
	) -> Result<Response> {
		let provider = plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let service = self
			.runtime
			.store
			.plan_service()
			.map_err(domain::Failure::from)?;
		let origin = origin.ok_or(Error::Forbidden)?;
		let context = headers
			.get("x-aidash-context")
			.and_then(|value| value.to_str().ok())
			.ok_or(Error::Forbidden)?
			.to_owned();
		// Refuses a shared subject before OpenAI issues anything.
		let saved_client = service.check(&owner, origin.identity_id).await?;
		let pool = &self.runtime.store.pool;
		let host = domain::host_id(PlanConnectionHost::current(pool).await?)?;
		let key = listener_key(&origin, &owner, provider);
		// Bound before `begin`, so the redirect URI names the real port.
		let listener = match input.port {
			Some(_) => None,
			None => loopback::bind().await,
		};
		let port = input
			.port
			.or(listener.as_ref().map(|bound| bound.port))
			.unwrap_or(PASTE_PORT);
		let request = application::begin(&host, port, saved_client.as_deref())?;
		let state_hash = hex_digest(request.state.expose_secret());
		PlanAuthorization::build()
			.state_hash(state_hash.clone())
			.session_id(origin.session.id)
			.context(context)
			.tenant(owner.tenant)
			.subject(owner.subject)
			.provider(provider.id().to_owned())
			.saved_client(saved_client)
			.nonce(request.nonce.expose_secret().to_owned())
			.pkce_verifier(request.verifier.expose_secret().to_owned())
			.redirect_uri(request.redirect_uri.clone())
			.expires_at(Utc::now() + Duration::minutes(application::LIFETIME_MINUTES))
			.finish()
			.reserve(pool)
			.await?;
		let listening = listener.is_some();
		match listener {
			Some(bound) => bound.serve(
				key,
				state_hash,
				std::time::Duration::from_secs(application::LIFETIME_MINUTES as u64 * 60),
			),
			// The new pending row replaced the one an earlier listener served.
			None => loopback::close(&key),
		}
		let mut response = Response::ok().with_json(&Started {
			authorization_url: request.url,
			redirect_uri: request.redirect_uri,
			listening,
		})?;
		oidc::no_store(&mut response);
		Ok(response)
	}

	/// Completes the pending authorization the callback URL's `state` names.
	/// The URL must come from the session that started it, for the same
	/// owner; anything else is refused before OpenAI is called.
	pub(crate) async fn complete(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		provider: String,
		input: Complete,
	) -> Result<Response> {
		let provider = plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let origin = origin.ok_or(Error::Forbidden)?;
		let completed = self
			.finish(&owner, &origin, provider, &input.callback_url)
			.await;
		// A paste or relay ends this session's listener, whatever happened.
		loopback::close(&listener_key(&origin, &owner, provider));
		let mut response = Response::ok().with_json(&completed?)?;
		oidc::no_store(&mut response);
		Ok(response)
	}

	/// Completes the pending authorization with the callback URL the
	/// server's loopback listener received for this session, if one arrived.
	/// The dashboard polls it; `completed` stays empty until then.
	pub(crate) async fn received(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		provider: String,
	) -> Result<Response> {
		let provider = plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let origin = origin.ok_or(Error::Forbidden)?;
		let completed = match loopback::take(&listener_key(&origin, &owner, provider)) {
			Some(callback_url) => Some(
				self.finish(&owner, &origin, provider, &callback_url)
					.await?,
			),
			None => None,
		};
		let mut response = Response::ok().with_json(&Received { completed })?;
		oidc::no_store(&mut response);
		Ok(response)
	}

	/// Consumes the pending authorization `callback_url` names and exchanges
	/// its code. Only the session, owner and provider that started it may.
	async fn finish(
		&self,
		owner: &Owner,
		origin: &BrowserOrigin,
		provider: Provider,
		callback_url: &str,
	) -> Result<Completed> {
		let service = self
			.runtime
			.store
			.plan_service()
			.map_err(domain::Failure::from)?;
		let state = callback_state(callback_url)?;
		let pending =
			PlanAuthorization::consume(&self.runtime.store.pool, hex_digest(&state)).await?;
		if pending.session_id != origin.session.id
			|| pending.tenant != owner.tenant
			|| pending.subject != owner.subject
			|| pending.provider != provider.id()
		{
			return Err(Error::Unauthorized);
		}
		let callback = domain::parse_callback(callback_url, &pending.redirect_uri)?;
		let verifier = SecretString::from(pending.pkce_verifier);
		let outcome = service
			.complete(
				owner,
				origin.identity_id,
				Pending {
					state: &state,
					verifier: &verifier,
					nonce: &pending.nonce,
					redirect_uri: &pending.redirect_uri,
					saved_client: pending.saved_client.as_deref(),
				},
				&callback,
				&actor_label(origin),
			)
			.await?;
		Ok(Completed {
			outcome,
			connection: service.status(owner).await?,
		})
	}

	/// Revokes the grant at OpenAI and deletes Aidash's copy. Works after the
	/// capability is turned off, so owners can always end their grant here.
	pub(crate) async fn disconnect(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		provider: String,
		input: Disconnect,
	) -> Result<Disconnection> {
		plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let origin = origin.ok_or(Error::Forbidden)?;
		Ok(self
			.runtime
			.store
			.plan_connections
			.as_ref()
			.ok_or(domain::Failure::Unavailable(
				domain::Unavailable::NeedsPostgresSecretStore,
			))?
			.disconnect(&owner, input.expected_revision, &actor_label(&origin))
			.await?)
	}

	/// The owner's ChatGPT model list, read with their own Plan Connection.
	pub(crate) async fn models(
		&self,
		actor: Actor,
		origin: Option<BrowserOrigin>,
		tenant: String,
		provider: String,
	) -> Result<Models> {
		plan_provider(&provider)?;
		let owner = owner(&actor, origin.as_ref(), &tenant)?;
		let service = self
			.runtime
			.store
			.plan_service()
			.map_err(domain::Failure::from)?;
		Ok(Models {
			models: service.models(&owner).await?,
		})
	}
}

/// Ends the Plan Connection of a subject once the External Identity that
/// connected it holds no enabled Mapping to it: its owner's Mapping was
/// disabled, including leaving the Tenant (ADR 0007). A remaining Mapping of
/// another identity does not keep the connection: that identity never
/// connected it. Identity Disablement alone keeps the Mapping and only pauses
/// the connection. Runs after the Mapping change commits; a connection left
/// behind cannot serve calls, and the next approval for the subject retries
/// before it may map anyone else.
pub(crate) async fn retire_unmapped(
	f: &Federation,
	tenant: &str,
	subject: &str,
	actor: &str,
) -> Result<()> {
	super::oauth_connections::retire_unmapped(f, tenant, subject, actor).await?;
	super::oauth_clients::retire_subject(f, tenant, subject).await?;
	super::site_signins::retire_unmapped(f, tenant, subject).await?;
	let Some(service) = &f.store.plan_connections else {
		return Ok(());
	};
	Ok(service
		.retire_unmapped(
			&Owner {
				tenant: tenant.to_owned(),
				subject: subject.to_owned(),
			},
			actor,
		)
		.await?)
}

/// [`retire_unmapped`] after a Mapping was disabled. The disable already
/// committed, so a failure is logged rather than reported as the
/// administrator's.
pub(crate) async fn retire_disabled_mapping(f: &Federation, mapping: uuid::Uuid, actor: &str) {
	let result = async {
		// The disabled Mapping names its Tenant only once it is read.
		let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityTenants);
		let Some(mapping) = f
			.store
			.pool
			.atomic(&scope, async |tx| {
				crate::apps::identity::models::DashboardMapping::find(tx, mapping).await
			})
			.await?
		else {
			return Ok(());
		};
		retire_unmapped(f, &mapping.tenant, &mapping.subject, actor).await
	}
	.await;
	if result.is_err() {
		tracing::warn!("the Plan Connection of a disabled Mapping was not retired");
	}
}

/// The `state` of a relayed, received or pasted callback URL, read only to find its
/// pending authorization. The URL is parsed strictly against that
/// authorization's redirect URI afterwards.
fn callback_state(value: &str) -> Result<String> {
	let refused = || Error::Invalid("the URL is not a Sign in with ChatGPT callback".into());
	if value.len() > 8192 {
		return Err(refused());
	}
	let url = reqwest::Url::parse(value.trim()).map_err(|_| refused())?;
	let mut states = url
		.query_pairs()
		.filter(|(name, _)| name == "state")
		.map(|(_, value)| value.into_owned());
	match (states.next(), states.next()) {
		(Some(state), None) if !state.is_empty() && state.len() <= 512 => Ok(state),
		_ => Err(refused()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn callback_states_are_read_once_and_bounded() {
		assert_eq!(
			callback_state("http://127.0.0.1:1457/auth/callback?code=c&state=s1").unwrap(),
			"s1"
		);
		for refused in [
			"http://127.0.0.1:1457/auth/callback?code=c",
			"http://127.0.0.1:1457/auth/callback?state=a&state=b",
			"http://127.0.0.1:1457/auth/callback?state=",
			"not a url",
		] {
			assert!(callback_state(refused).is_err(), "{refused}");
		}
		assert!(
			callback_state(&format!("http://127.0.0.1:1457/?state={}", "s".repeat(513))).is_err()
		);
	}
}
