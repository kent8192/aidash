//! Rules for MCP clients that sign in to a Deployment's `/mcp` resource
//! (#1207, ADR 0166). A client identifies itself by the HTTPS URL of its Client
//! ID Metadata Document; nothing is registered in advance.
use crate::text::text_enum;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

text_enum! {
	/// How an MCP client delivered a decision or answer on a person's behalf (ADR 0297).
	pub enum McpAnswerSource {
		HumanDialog => "human_dialog",
		ModelTool => "model_tool",
	}
}

/// Which MCP client performed an action for the signed-in person (ADR 0297).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpClientProvenance {
	pub client_id: String,
	pub client_name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub answer_source: Option<McpAnswerSource>,
}

/// Prefix of an access token that only `/mcp` accepts.
pub const ACCESS_PREFIX: &str = "aidash_mcp_";
/// Prefix of an MCP client's refresh token.
pub const REFRESH_PREFIX: &str = "aidash_mcpr_";
/// The largest Client ID Metadata Document the Deployment reads.
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
/// The longest client name shown to the person.
pub const MAX_CLIENT_NAME: usize = 100;
/// The most redirect URIs a document may list.
pub const MAX_REDIRECT_URIS: usize = 20;
/// The longest `state` a client may pass through the authorization request.
pub const MAX_STATE: usize = 512;

/// Lifetimes of an MCP client's sign-in, in seconds (#1207: the Desktop values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetimes {
	pub access: i64,
	pub idle: i64,
	pub absolute: i64,
}

impl Default for Lifetimes {
	fn default() -> Self {
		Self {
			access: 300,
			idle: 2_592_000,
			absolute: 7_776_000,
		}
	}
}

impl Lifetimes {
	/// Lifetimes a Deployment configured; each must be at least a minute, the
	/// access token at most 15 minutes, and idle no longer than absolute.
	pub fn new(access: i64, idle: i64, absolute: i64) -> Result<Self> {
		if !(60..=900).contains(&access)
			|| !(60..=31_536_000).contains(&idle)
			|| !(60..=31_536_000).contains(&absolute)
			|| idle > absolute
		{
			return Err(Error::Invalid("invalid MCP client lifetimes".into()));
		}
		Ok(Self {
			access,
			idle,
			absolute,
		})
	}
}

/// Checks a `client_id`: an HTTPS URL with a path, no credentials, no
/// fragment and no dot segments, so that it names exactly one document.
pub fn client_id(value: &str) -> Result<url::Url> {
	let invalid =
		|| Error::Invalid("client_id must be the HTTPS URL of a client metadata document".into());
	if value.len() > 2048 {
		return Err(invalid());
	}
	let url = url::Url::parse(value).map_err(|_| invalid())?;
	// `Url` normalizes dot segments away, so compare with the original text.
	if url.scheme() != "https"
		|| url.host_str().is_none()
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.fragment().is_some()
		|| url.path() == "/"
		|| url.as_str() != value
		|| value
			.split('/')
			.any(|segment| segment == "." || segment == "..")
	{
		return Err(invalid());
	}
	Ok(url)
}

/// What a Client ID Metadata Document must say for Aidash to sign the client in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMetadata {
	pub client_id: String,
	pub client_name: String,
	pub redirect_uris: Vec<String>,
}

#[derive(Deserialize)]
struct Document {
	client_id: String,
	#[serde(default)]
	client_name: Option<String>,
	#[serde(default)]
	redirect_uris: Vec<String>,
	#[serde(default)]
	token_endpoint_auth_method: Option<String>,
	#[serde(default)]
	grant_types: Option<Vec<String>>,
	#[serde(default)]
	response_types: Option<Vec<String>>,
}

/// Reads a fetched document. It must name itself by the URL it was fetched
/// from, be a public client, and list usable redirect URIs.
pub fn metadata(fetched_from: &str, body: &[u8]) -> Result<ClientMetadata> {
	let invalid = |why: &str| Error::Invalid(format!("client metadata document: {why}"));
	if body.len() > MAX_DOCUMENT_BYTES {
		return Err(invalid("larger than 64 KiB"));
	}
	let document: Document = serde_json::from_slice(body)
		.map_err(|_| invalid("not a JSON object of the expected shape"))?;
	if document.client_id != fetched_from {
		return Err(invalid("client_id differs from the document URL"));
	}
	if document
		.token_endpoint_auth_method
		.as_deref()
		.is_some_and(|method| method != "none")
	{
		return Err(invalid(
			"only public clients (token_endpoint_auth_method none) are supported",
		));
	}
	if document
		.grant_types
		.as_ref()
		.is_some_and(|grants| !grants.iter().any(|grant| grant == "authorization_code"))
	{
		return Err(invalid("grant_types must include authorization_code"));
	}
	if document
		.response_types
		.as_ref()
		.is_some_and(|types| !types.iter().any(|kind| kind == "code"))
	{
		return Err(invalid("response_types must include code"));
	}
	if document.redirect_uris.is_empty() || document.redirect_uris.len() > MAX_REDIRECT_URIS {
		return Err(invalid("redirect_uris must list 1 to 20 URIs"));
	}
	for uri in &document.redirect_uris {
		redirect_uri(uri)?;
	}
	let host = url::Url::parse(fetched_from)
		.ok()
		.and_then(|url| url.host_str().map(str::to_owned))
		.unwrap_or_default();
	let client_name = document
		.client_name
		.map(|name| {
			name.trim()
				.chars()
				.filter(|c| !c.is_control())
				.collect::<String>()
		})
		.filter(|name| !name.is_empty())
		.unwrap_or(host);
	if client_name.chars().count() > MAX_CLIENT_NAME {
		return Err(invalid("client_name is longer than 100 characters"));
	}
	Ok(ClientMetadata {
		client_id: document.client_id,
		client_name,
		redirect_uris: document.redirect_uris,
	})
}

/// A redirect URI is HTTPS, or HTTP to a loopback address (RFC 8252), with no
/// fragment and no credentials.
pub fn redirect_uri(value: &str) -> Result<url::Url> {
	let invalid = || {
		Error::Invalid(format!(
			"redirect URI {value:?} must be HTTPS or HTTP loopback"
		))
	};
	let url = url::Url::parse(value).map_err(|_| invalid())?;
	let allowed = match url.scheme() {
		"https" => url.host_str().is_some(),
		"http" => loopback(&url),
		_ => false,
	};
	if !allowed
		|| url.fragment().is_some()
		|| !url.username().is_empty()
		|| url.password().is_some()
	{
		return Err(invalid());
	}
	Ok(url)
}

fn loopback(url: &url::Url) -> bool {
	match url.host() {
		Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
		Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
		Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
		None => false,
	}
}

/// Whether the presented redirect URI is one the document lists. A loopback
/// URI matches with any port, because native clients pick a free port at run
/// time (RFC 8252 section 7.3); everything else must match exactly.
pub fn redirect_registered(registered: &[String], presented: &str) -> bool {
	let Ok(presented_url) = redirect_uri(presented) else {
		return false;
	};
	registered.iter().any(|candidate| {
		if candidate == presented {
			return true;
		}
		let Ok(candidate) = url::Url::parse(candidate) else {
			return false;
		};
		candidate.scheme() == "http"
			&& loopback(&candidate)
			&& presented_url.scheme() == "http"
			&& candidate.host() == presented_url.host()
			&& candidate.path() == presented_url.path()
			&& candidate.query() == presented_url.query()
	})
}

/// How long after a successor is issued a client may still present its
/// predecessor to recover a lost refresh response. Past this window the
/// predecessor counts as replayed, so a stolen old token cannot keep
/// minting successors while the real client is idle.
pub const RECOVERY_SECONDS: i64 = 60;

/// What a refresh does with a presented refresh token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
	/// The token has no successor yet: issue one.
	Issue,
	/// Its successor was issued moments ago and never used, so the response
	/// was probably lost: replace the successor.
	Recover,
	/// Its successor was already used, or was left unused past the recovery
	/// window, so the token was replayed: end the sign-in.
	Revoke,
}

/// Decides a refresh from what the presented token's successor has done.
pub fn refresh(successor: Option<SuccessorState>) -> Refresh {
	match successor {
		None => Refresh::Issue,
		Some(SuccessorState::Unused) => Refresh::Recover,
		Some(SuccessorState::Stale | SuccessorState::Used) => Refresh::Revoke,
	}
}

/// Whether a refresh token's successor has itself been presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuccessorState {
	/// Not presented, and issued within [`RECOVERY_SECONDS`].
	Unused,
	/// Not presented, but issued more than [`RECOVERY_SECONDS`] ago.
	Stale,
	Used,
}

#[cfg(test)]
mod tests;
