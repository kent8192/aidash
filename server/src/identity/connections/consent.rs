//! A model provider whose own page gives Aidash a key (ADR 0006), which is OpenRouter today. Only the
//! administrator who began can end it, and only in the same browser. No network call spans the
//! Tenant lock.
use super::{
	mcp::{Attempt, redirect, token},
	*,
};
use aidash_domain::provider_credentials::Provider;
use aidash_integrations::provider_authorization::OpenRouterAuthorization;
use app::{
	provider_authorization::{Exchange, LIFETIME_MINUTES, challenge, key_label},
	registry::{inference_host, inference_provider},
};

/// The page where a person agrees, and where it sends their browser back to.
struct Offer {
	page: Url,
	redirect: Url,
	browser: SecretString,
}

/// The provider sends browsers back only to HTTPS and to `localhost`. A caller without a browser
/// session could not come back either.
fn offer(store: &Store, provider: &str, req: &Request) -> Option<Offer> {
	let page = inference_provider(provider)?.authorization_url()?;
	let redirect = redirect(store).ok()?;
	if redirect.scheme() != "https" && redirect.host_str() != Some("localhost") {
		return None;
	}
	Some(Offer {
		page: Url::parse(page).ok()?,
		redirect,
		browser: login::cookie(req, "aidash-session").ok()?,
	})
}

/// The key is for calls at the provider itself, so no other host may be in the Connection.
fn is_only_for_the_provider(row: &Connection) -> Result<bool> {
	let hosts = hosts(row)?;
	Ok(inference_host(&row.provider).is_some_and(|own| hosts == [own]))
}

/// Add a Connection that has no key yet. A person gives one separately, or gets it at the
/// `authorization_url` of the answer if there is any.
pub(super) async fn begin(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	body: &New,
	req: &Request,
) -> Result<Reply> {
	let created = store
		.in_tenant(outside, tenant, async |tx| {
			let (state, mut row) = changed(tx, tenant, person, |state, now| {
				Ok(prepare(state, person, body, ConnectionState::Pending, now)?.id())
			})
			.await?;
			let id = ConnectionId::from(row.id);
			let mut created = summary(state.registry.connection(id)?);
			let Some(offer) = offer(store, &row.provider, req) else {
				return Ok(created);
			};
			if !is_only_for_the_provider(&row)? {
				return Ok(created);
			}
			let state = SecretString::from(format!("{tenant}.{id}.{}", token()?.expose_secret()));
			let verifier = token()?;
			let attempt = Attempt::new(
				&state,
				&offer.browser,
				&verifier,
				&offer.redirect,
				LIFETIME_MINUTES,
			);
			let sealed = SecretString::from(serde_json::to_string(&attempt)?);
			let stored = resource(tenant, credential_key(id));
			row.credential_resource = Some(write(store, tx, stored, &sealed).await?.resource);
			row.settings = json!({ "consent": true });
			let mut url = offer.page;
			url.query_pairs_mut()
				.append_pair("callback_url", offer.redirect.as_str())
				.append_pair("key_label", &key_label(&row.name))
				.append_pair("state", state.expose_secret())
				.append_pair("code_challenge_method", "S256")
				.append_pair("code_challenge", &challenge(&verifier));
			row.put(tx).await?;
			created["authorization_url"] = json!(url.as_str());
			Ok(created)
		})
		.await?;
	Reply::json(created)
}

/// Whether the Connection waits for a browser that is at its provider.
pub(super) fn waits(row: &Connection) -> bool {
	row.settings["consent"] == true
}

pub(super) fn exchange() -> Result<OpenRouterAuthorization> {
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.no_proxy()
		.build()?;
	Ok(OpenRouterAuthorization::new(client))
}

pub(super) async fn finish(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	req: &Request,
	exchange: &dyn Exchange,
) -> Result<()> {
	let browser = login::cookie(req, "aidash-session")?;
	let Answer {
		state,
		tenant,
		id,
		code,
	} = Answer::of(req)?;
	let redirect = redirect(store)?;
	let (provider, verifier, revision) = store
		.in_tenant(outside, tenant, async |tx| {
			access(tx, tenant, person, true).await?;
			let mut row = find_connection(tx, tenant, id).await?;
			if row.created_by != Some(person.get())
				|| row.state != "pending"
				|| row.revoked_at.is_some()
				|| !waits(&row)
				|| !is_only_for_the_provider(&row)?
			{
				return Err(Error::Unauthorized);
			}
			let sealed = read(store, tx, tenant, &credential_key(id)).await?;
			let attempt: Attempt =
				serde_json::from_str(sealed.expose_secret()).map_err(|_| missing())?;
			let verifier = attempt.verifier(state, &browser, &redirect)?;
			let provider = inference_provider(&row.provider).ok_or(Error::Unauthorized)?;
			// Spend before dispatch. A lost response cannot replay the code.
			row.settings = json!({});
			row.state = "needs_reconnection".into();
			row.revision += 1;
			row.updated_at = Utc::now();
			row.put(tx).await?;
			Ok((provider, verifier, row.revision))
		})
		.await?;
	let key = issue(outside, exchange, provider, code, &verifier).await?;
	Ok(store
		.in_tenant(outside, tenant, async |tx| {
			let row = find_connection(tx, tenant, id).await?;
			if row.revision != revision || row.state != "needs_reconnection" {
				return Err(missing());
			}
			let (_, row) = changed(tx, tenant, person, |state, now| {
				state.connect(person, id, None, now)?;
				Ok(id)
			})
			.await?;
			keep(store, tx, row, &key).await
		})
		.await?)
}

async fn issue(
	outside: &mut OutsideTx,
	exchange: &dyn Exchange,
	provider: Provider,
	code: &str,
	verifier: &SecretString,
) -> Result<SecretString> {
	Ok(outside
		.exclusive(async || exchange.exchange(provider, code, verifier).await)
		.await?)
}

#[cfg(test)]
mod tests;
