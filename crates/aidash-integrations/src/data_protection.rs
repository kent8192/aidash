//! Per-send policy evaluation and the short-lived OpenRouter ZDR catalog.
use crate::{Error, Result};
use aidash_application::provider_access::{Context, ProviderAccess, Source};
use aidash_application::route_refusal::RouteReason;
use aidash_domain::data_protection::Requirement;
use secrecy::ExposeSecret;
use serde_json::Value;
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};

pub async fn context(
	outside: &mut aidash_application::OutsideTx,
	access: &dyn ProviderAccess,
	context: &Context,
) -> Result<Context> {
	let mut current = context.clone();
	current.data_protection = access.data_protection(outside, context).await?;
	Ok(current)
}

/// Resolve discovery independently from any other operation. A lease takeover
/// can occur between endpoint discovery and the ZDR lookup.
pub(crate) async fn zdr_catalog(
	outside: &mut aidash_application::OutsideTx,
	access: &dyn ProviderAccess,
	discovery: &Context,
	clients: &crate::keyless::Clients,
	endpoint: &str,
	source: &Source,
) -> Result<Vec<Value>> {
	let access = access.resolve(outside, discovery, endpoint, source).await?;
	let mut request = clients
		.select(&access)?
		.get(format!(
			"{}/endpoints/zdr",
			access.endpoint.trim_end_matches('/')
		))
		.timeout(Duration::from_secs(15));
	if !access.bearer.expose_secret().is_empty() {
		request = request.bearer_auth(access.bearer.expose_secret());
	}
	outside
		.exclusive(async || {
			let response = request.send().await.map_err(crate::keyless::send_error)?;
			if !response.status().is_success() {
				return Err(crate::response::provider_rejection(
					response,
					matches!(source, Source::Workspace { .. }),
				)
				.await);
			}
			let catalog: crate::openrouter::Zdr =
				crate::response::json(response, 8 * 1024 * 1024).await?;
			Ok(catalog.data)
		})
		.await
}

type CatalogScope = (String, aidash_domain::WorkspaceId, Option<uuid::Uuid>);
type Catalogs = BTreeMap<CatalogScope, (Instant, Arc<[Value]>)>;
/// A call is checked against the current catalog, cached for at most 30 seconds.
/// No bearer, client, request content or runtime handle enters this cache.
pub async fn zdr_routes(
	outside: &mut aidash_application::OutsideTx,
	access: &dyn ProviderAccess,
	context: &Context,
	clients: &crate::keyless::Clients,
	endpoint: &str,
	source: &Source,
	model: &str,
) -> Result<Vec<String>> {
	let requirement = context.data_protection.requirement();
	if !requirement.checks_routes() || !matches!(source, Source::Workspace { .. }) {
		return Ok(vec![]);
	}
	static CATALOGS: OnceLock<Mutex<Catalogs>> = OnceLock::new();
	let catalogs = CATALOGS.get_or_init(Mutex::default);
	let key = (
		endpoint.to_owned(),
		context.workspace_id,
		context.provider_credential_id,
	);
	let cached = catalogs
		.lock()
		.expect("ZDR catalog lock")
		.get(&key)
		.filter(|(at, _)| at.elapsed() < Duration::from_secs(30))
		.map(|(_, body)| body.clone());
	let catalog = if let Some(catalog) = cached {
		catalog
	} else {
		let discovery = crate::inference::discovery_context(context, model)?;
		let body = zdr_catalog(outside, access, &discovery, clients, endpoint, source).await?;
		let mut cache = catalogs.lock().expect("ZDR catalog lock");
		cache.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(30));
		if cache.len() >= 128 {
			cache.clear();
		}
		let body: Arc<[Value]> = body.into();
		cache.insert(key, (Instant::now(), body.clone()));
		body
	};
	aidash_domain::data_protection::admitted_routes(&catalog, model, requirement).map_err(
		|refusal| Error::DataProtectionRoute {
			model: model.into(),
			refusal,
		},
	)
}

/// Why a pinned route does not meet `requirement`, judged on the ZDR catalog.
pub fn pinned_route_refusal(
	catalog: &[Value],
	model: &str,
	tag: &str,
	requirement: Requirement,
) -> Option<RouteReason> {
	use aidash_domain::data_protection::PinnedRefusal;
	aidash_domain::data_protection::pinned_route_refusal(catalog, model, tag, requirement).map(
		|refusal| match refusal {
			PinnedRefusal::NotListed => RouteReason::NotZeroDataRetention,
			PinnedRefusal::SafetyRetentionOnly => RouteReason::SafetyRetentionOnly,
		},
	)
}

#[cfg(test)]
mod tests;
