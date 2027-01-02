use super::*;
use crate::database::lock_order::{self, SortedIds};
use crate::models::{Identities, McpClientSessions};
use aidash_domain::identity::{dashboard::session_revoked, mcp_clients::ACCESS_PREFIX};
use app::tenants::token_hash;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedMcpClient {
	pub session_id: Uuid,
	pub identity_id: IdentityId,
	pub client_id: String,
	pub client_name: String,
	pub selected_tenants: BTreeSet<TenantId>,
}

pub fn resource_metadata_url(origin: &str) -> String {
	format!(
		"{}/.well-known/oauth-protected-resource/mcp",
		origin.trim_end_matches('/')
	)
}

pub fn www_authenticate_challenge(origin: &str) -> String {
	format!(
		"Bearer resource_metadata=\"{}\"",
		resource_metadata_url(origin)
	)
}

pub fn extract_bearer_mcp_token(headers: &http::HeaderMap) -> Option<SecretString> {
	let header = headers.get(http::header::AUTHORIZATION)?.to_str().ok()?;
	let token = header.strip_prefix("Bearer ")?;
	token
		.starts_with(ACCESS_PREFIX)
		.then(|| SecretString::from(token.to_owned()))
}

pub async fn authenticate_access_token(
	store: &Store,
	outside: &mut OutsideTx,
	headers: &http::HeaderMap,
) -> Result<Option<AuthenticatedMcpClient>> {
	let Some(token) = extract_bearer_mcp_token(headers) else {
		return Ok(None);
	};
	let hash = token_hash(&token);
	let candidate = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let Some(found) = McpClientSessions::objects()
				.filter(McpClientSessions::field_access_token_hash().eq(Some(hash.to_vec())))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			let Some(person_id) = found.identity_id else {
				return Ok(None);
			};
			Ok(Some((found.id, person_id)))
		})
		.await?;
	let Some((session_id, person_id)) = candidate else {
		return Ok(None);
	};
	if let Err(err) = check_identity_status(store, outside, person_id.into()).await {
		return match err {
			Error::Unauthorized => Ok(None),
			other => Err(other),
		};
	}
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::Identities, lock_order::Share>(
				tx,
				SortedIds::new([person_id]),
			)
			.await?;
			let Some(person) = Identities::objects()
				.filter(Identities::field_id().eq(person_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			let Some(mut row) = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			let now = Utc::now();
			let last_seen = row.last_used_at.unwrap_or(row.created_at);
			let idle =
				Duration::try_seconds(row.idle_seconds).unwrap_or_else(|| Duration::days(30));
			let Some(auth_time) = row.auth_time else {
				return Ok(None);
			};
			if person.disabled_at.is_some()
				|| row.identity_id != Some(person.id)
				|| row.issuer.as_deref() != Some(person.issuer.as_str())
				|| row.access_token_hash.as_deref() != Some(hash.as_slice())
				|| row.revoked_at.is_some()
				|| row.consumed_at.is_none()
				|| row.expires_at <= now
				|| row.access_expires_at.is_none_or(|exp| exp <= now)
				|| now - last_seen >= idle
				|| session_revoked(auth_time, person.valid_since)
			{
				return Ok(None);
			}
			let selected_tenants: Vec<TenantId> =
				serde_json::from_value(row.selected_tenants.clone()).unwrap_or_default();
			if row.successor_issued_at.is_some() && row.successor_used_at.is_none() {
				row.successor_used_at = Some(now);
			}
			row.last_used_at = Some(last_seen.max(now));
			row.put(tx).await?;
			Ok(Some(AuthenticatedMcpClient {
				session_id: row.id,
				identity_id: person.id.into(),
				client_id: row.client_id,
				client_name: row.client_name,
				selected_tenants: selected_tenants.into_iter().collect(),
			}))
		})
		.await
}
