//! Saved Site Sign-ins (ADR 0164): the pure model of a person's Playwright
//! storage state, how it is split per site and how concurrent copies merge.
//!
//! A storage state is `{"cookies": [...], "origins": [...]}`. Aidash keeps one
//! slice of it per site, so a person can delete one site's sign-in and an
//! administrator can delete sign-ins without seeing them.
//!
//! A site is the registrable domain of a cookie's `domain` or of a local
//! storage origin's host, taken from the Public Suffix List (`example.co.uk`
//! for `login.example.co.uk`). A host that has none, such as an IP address or
//! `localhost`, is its own site. Cookies and origins whose host is not a valid
//! host name are dropped when a state is split.
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
	collections::{BTreeMap, BTreeSet},
	fmt,
	net::IpAddr,
};
use uuid::Uuid;

/// The most bytes of storage state kept for one person in one Tenant: the
/// encoded size of all their sites together. A larger save is refused.
pub const MAX_STATE_BYTES: usize = 1024 * 1024;

/// Metadata of one Saved Site Sign-in. The value is in the Secret Store under
/// `secret_resource`, at the pinned version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteSignin {
	pub id: Uuid,
	pub tenant: String,
	pub subject: String,
	pub domain: String,
	pub secret_resource: String,
	pub pinned_version: String,
	/// Encoded size of the stored slice, for the per-person cap.
	pub size_bytes: i64,
	pub saved_at: DateTime<Utc>,
}

/// One browser cookie as Playwright reports it. Fields this build does not
/// know are kept, so a newer Playwright round-trips.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Cookie {
	pub name: String,
	pub value: String,
	pub domain: String,
	#[serde(default = "root_path")]
	pub path: String,
	/// Seconds since the epoch; -1 for a session cookie.
	#[serde(default = "session")]
	pub expires: f64,
	#[serde(default, rename = "httpOnly")]
	pub http_only: bool,
	#[serde(default)]
	pub secure: bool,
	#[serde(default, rename = "sameSite", skip_serializing_if = "Option::is_none")]
	pub same_site: Option<String>,
	#[serde(flatten)]
	pub extra: Map<String, Value>,
}
fn root_path() -> String {
	"/".into()
}
fn session() -> f64 {
	-1.0
}

/// One local storage entry.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
	pub name: String,
	pub value: String,
}

/// The local storage of one origin.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Origin {
	pub origin: String,
	#[serde(default, rename = "localStorage")]
	pub local_storage: Vec<Entry>,
	#[serde(flatten)]
	pub extra: Map<String, Value>,
}

/// A Playwright storage state, or the slice of one site.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageState {
	#[serde(default)]
	pub cookies: Vec<Cookie>,
	#[serde(default)]
	pub origins: Vec<Origin>,
	#[serde(flatten)]
	pub extra: Map<String, Value>,
}

// Values are credentials: a state never prints them.
impl fmt::Debug for StorageState {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("StorageState")
			.field("cookies", &self.cookies.len())
			.field("origins", &self.origins.len())
			.finish_non_exhaustive()
	}
}
impl fmt::Debug for Cookie {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Cookie").finish_non_exhaustive()
	}
}
impl fmt::Debug for Origin {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Origin").finish_non_exhaustive()
	}
}
impl fmt::Debug for Entry {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Entry").finish_non_exhaustive()
	}
}

/// Cookie identity: name, lowercase domain exactly as the cookie names it (a
/// leading dot makes a different cookie) and path.
type CookieKey = (String, String, String);
fn key(cookie: &Cookie) -> CookieKey {
	(
		cookie.name.clone(),
		cookie.domain.to_ascii_lowercase(),
		cookie.path.clone(),
	)
}

impl StorageState {
	/// Reads a state from the JSON the browser returned. Refuses anything
	/// that is not a storage state without echoing its content.
	pub fn from_value(value: &Value) -> Result<Self> {
		serde_json::from_value(value.clone())
			.map_err(|_| Error::Invalid("the value is not a browser storage state".into()))
	}
	pub fn to_value(&self) -> Value {
		serde_json::to_value(self).unwrap_or(Value::Null)
	}
	pub fn is_empty(&self) -> bool {
		self.cookies.is_empty() && self.origins.iter().all(|o| o.local_storage.is_empty())
	}
	/// The bytes of this state when stored.
	pub fn encoded_len(&self) -> usize {
		serde_json::to_vec(self).map_or(0, |bytes| bytes.len())
	}
	/// Drops cookies that expired at `now` (seconds since the epoch).
	pub fn without_expired(mut self, now: f64) -> Self {
		self.cookies.retain(|c| c.expires < 0.0 || c.expires > now);
		self
	}
	/// Splits the state per site. Entries with an unusable host are dropped.
	pub fn split(&self) -> BTreeMap<String, StorageState> {
		let mut sites = BTreeMap::<String, StorageState>::new();
		for cookie in &self.cookies {
			if let Some(site) = site_of(&cookie.domain) {
				sites.entry(site).or_default().cookies.push(cookie.clone());
			}
		}
		for origin in &self.origins {
			if let Some(site) = origin_host(&origin.origin).and_then(|h| site_of(&h)) {
				sites.entry(site).or_default().origins.push(origin.clone());
			}
		}
		sites
	}
	/// Joins slices of different sites into one state.
	pub fn join(slices: impl IntoIterator<Item = StorageState>) -> StorageState {
		let mut joined = StorageState::default();
		for slice in slices {
			joined.cookies.extend(slice.cookies);
			joined.origins.extend(slice.origins);
		}
		merge(&joined, None, &StorageState::default())
	}
}

/// Merges what a browser holds now (`current`) into what is saved (`saved`).
/// `loaded` is what the browser was given when it started:
/// - a cookie in `loaded` that `current` no longer has was removed by the
///   site or the page, so it leaves `saved`;
/// - a cookie in `current` replaces the saved one of the same name, domain and
///   path, the newest first;
/// - every other saved cookie stays, for it may belong to a concurrent Run;
/// - the local storage of an origin in `current` replaces the saved origin's.
///   An origin missing from `current` stays, because a browser reports no
///   origin whose local storage is empty.
///
/// The result is ordered, so merging twice changes nothing.
pub fn merge(
	saved: &StorageState,
	loaded: Option<&StorageState>,
	current: &StorageState,
) -> StorageState {
	let mut cookies: BTreeMap<CookieKey, Cookie> =
		saved.cookies.iter().map(|c| (key(c), c.clone())).collect();
	let present: BTreeSet<CookieKey> = current.cookies.iter().map(key).collect();
	if let Some(loaded) = loaded {
		for cookie in &loaded.cookies {
			let k = key(cookie);
			if !present.contains(&k) {
				cookies.remove(&k);
			}
		}
	}
	for cookie in &current.cookies {
		cookies.insert(key(cookie), cookie.clone());
	}
	let mut origins: BTreeMap<String, Origin> = saved
		.origins
		.iter()
		.map(|o| (o.origin.to_ascii_lowercase(), o.clone()))
		.collect();
	for origin in &current.origins {
		origins.insert(origin.origin.to_ascii_lowercase(), origin.clone());
	}
	StorageState {
		cookies: cookies.into_values().collect(),
		origins: origins
			.into_values()
			.filter(|o| !o.local_storage.is_empty())
			.collect(),
		extra: current.extra.clone(),
	}
}

/// The site of a host or cookie domain, or `None` for something that is not a
/// host name.
pub fn site_of(host: &str) -> Option<String> {
	let host = host.trim().trim_matches('.').to_ascii_lowercase();
	let host = host
		.strip_prefix('[')
		.and_then(|h| h.strip_suffix(']'))
		.unwrap_or(&host);
	if host.is_empty()
		|| host.len() > 253
		|| !host
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b':'))
	{
		return None;
	}
	if host.parse::<IpAddr>().is_ok() {
		return Some(host.to_owned());
	}
	Some(psl::domain_str(host).unwrap_or(host).to_owned())
}

/// The domain a person names when deleting one site's sign-in.
pub fn parse_domain(value: &str) -> Result<String> {
	site_of(value).ok_or_else(|| Error::Invalid("invalid domain".into()))
}

/// The host of an origin such as `https://user@login.example.com:8443`.
fn origin_host(origin: &str) -> Option<String> {
	let rest = origin.split_once("://").map_or(origin, |(_, rest)| rest);
	let authority = rest.split(['/', '?', '#']).next()?;
	let authority = authority.rsplit('@').next()?;
	let host = if let Some(bracketed) = authority.strip_prefix('[') {
		bracketed.split(']').next()?
	} else {
		authority.split(':').next()?
	};
	(!host.is_empty()).then(|| host.to_owned())
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn cookie(name: &str, domain: &str, value: &str) -> Cookie {
		serde_json::from_value(json!({
			"name": name, "value": value, "domain": domain, "path": "/",
			"expires": -1, "httpOnly": true, "secure": true, "sameSite": "Lax"
		}))
		.unwrap()
	}
	fn state(cookies: Vec<Cookie>) -> StorageState {
		StorageState {
			cookies,
			..Default::default()
		}
	}
	fn origin(origin: &str, name: &str, value: &str) -> Origin {
		Origin {
			origin: origin.into(),
			local_storage: vec![Entry {
				name: name.into(),
				value: value.into(),
			}],
			extra: Map::new(),
		}
	}
	fn values(s: &StorageState) -> Vec<(&str, &str)> {
		s.cookies
			.iter()
			.map(|c| (c.name.as_str(), c.value.as_str()))
			.collect()
	}

	#[test]
	fn a_playwright_state_round_trips_with_unknown_fields() {
		// Arrange
		let value = json!({
			"cookies": [{"name":"a","value":"1","domain":".example.com","path":"/",
				"expires":1.5,"httpOnly":false,"secure":true,"sameSite":"None","partitionKey":"k"}],
			"origins": [{"origin":"https://example.com","localStorage":[{"name":"t","value":"v"}]}]
		});
		// Act
		let state = StorageState::from_value(&value).unwrap();
		// Assert
		assert_eq!(state.to_value(), value);
	}

	#[test]
	fn debug_output_never_contains_values() {
		// Arrange
		let mut s = state(vec![cookie("sid", "example.com", "SECRET-COOKIE")]);
		s.origins
			.push(origin("https://example.com", "tok", "SECRET-STORAGE"));
		// Act
		let printed = format!("{s:?} {:?}", s.cookies[0]);
		// Assert
		assert!(!printed.contains("SECRET"), "{printed}");
	}

	#[test]
	fn sites_are_registrable_domains() {
		for (host, site) in [
			(".login.example.com", Some("example.com")),
			("accounts.google.com", Some("google.com")),
			("a.b.example.co.uk", Some("example.co.uk")),
			("localhost", Some("localhost")),
			("127.0.0.1", Some("127.0.0.1")),
			("bad host", None),
			("", None),
		] {
			assert_eq!(site_of(host).as_deref(), site, "{host}");
		}
	}

	#[test]
	fn origin_hosts_ignore_scheme_port_and_userinfo() {
		assert_eq!(
			origin_host("https://u:p@a.example.com:8443/x").unwrap(),
			"a.example.com"
		);
		assert_eq!(origin_host("http://[::1]:3000").unwrap(), "::1");
		assert_eq!(origin_host("").as_deref(), None);
	}

	#[test]
	fn a_state_splits_per_site_and_joins_back() {
		// Arrange
		let mut s = state(vec![
			cookie("a", ".example.com", "1"),
			cookie("b", "login.example.com", "2"),
			cookie("c", "other.org", "3"),
		]);
		s.origins.push(origin("https://app.example.com", "k", "v"));
		// Act
		let sites = s.split();
		let joined = StorageState::join(sites.values().cloned());
		// Assert
		assert_eq!(
			sites.keys().collect::<Vec<_>>(),
			["example.com", "other.org"]
		);
		assert_eq!(sites["example.com"].cookies.len(), 2);
		assert_eq!(sites["example.com"].origins.len(), 1);
		assert_eq!(joined.cookies.len(), 3);
		assert_eq!(joined.origins.len(), 1);
	}

	#[test]
	fn a_cookie_removed_since_loading_leaves_the_saved_state() {
		// Arrange
		let saved = state(vec![
			cookie("sid", "example.com", "old"),
			cookie("x", "example.com", "keep"),
		]);
		let loaded = state(vec![cookie("sid", "example.com", "old")]);
		let current = state(vec![]);
		// Act
		let merged = merge(&saved, Some(&loaded), &current);
		// Assert
		assert_eq!(values(&merged), [("x", "keep")]);
	}

	#[test]
	fn a_current_cookie_replaces_the_saved_one() {
		// Arrange
		let saved = state(vec![cookie("sid", "example.com", "old")]);
		let current = state(vec![
			cookie("sid", "example.com", "new"),
			cookie("n", "example.com", "1"),
		]);
		// Act
		let merged = merge(&saved, None, &current);
		// Assert
		assert_eq!(values(&merged), [("n", "1"), ("sid", "new")]);
	}

	#[test]
	fn a_cookie_another_run_saved_survives() {
		// Arrange
		let loaded = state(vec![cookie("a", "example.com", "1")]);
		let saved = state(vec![
			cookie("a", "example.com", "1"),
			cookie("b", "example.com", "from-other-run"),
		]);
		let current = state(vec![cookie("a", "example.com", "1")]);
		// Act
		let merged = merge(&saved, Some(&loaded), &current);
		// Assert
		assert_eq!(values(&merged), [("a", "1"), ("b", "from-other-run")]);
	}

	#[test]
	fn cookies_with_the_same_name_differ_by_domain_and_path() {
		// Arrange
		let mut other_path = cookie("sid", "example.com", "p");
		other_path.path = "/app".into();
		let saved = state(vec![cookie("sid", "example.com", "root"), other_path]);
		let current = state(vec![cookie("sid", ".example.com", "dotted")]);
		// Act
		let merged = merge(&saved, None, &current);
		// Assert
		assert_eq!(merged.cookies.len(), 3);
	}

	#[test]
	fn local_storage_of_an_origin_is_replaced_and_other_origins_stay() {
		// Arrange
		let mut saved = StorageState::default();
		saved
			.origins
			.push(origin("https://a.example.com", "t", "old"));
		saved
			.origins
			.push(origin("https://b.example.com", "t", "keep"));
		let mut current = StorageState::default();
		current
			.origins
			.push(origin("https://a.example.com", "u", "new"));
		// Act
		let merged = merge(&saved, None, &current);
		// Assert
		assert_eq!(merged.origins.len(), 2);
		assert_eq!(merged.origins[0].local_storage[0].name, "u");
		assert_eq!(merged.origins[1].local_storage[0].value, "keep");
	}

	#[test]
	fn merging_twice_changes_nothing() {
		// Arrange
		let saved = state(vec![
			cookie("b", "example.com", "2"),
			cookie("a", "example.com", "1"),
		]);
		let current = state(vec![cookie("c", "example.com", "3")]);
		// Act
		let once = merge(&saved, None, &current);
		let twice = merge(&once, None, &current);
		// Assert
		assert_eq!(once, twice);
	}

	#[test]
	fn expired_cookies_are_dropped_and_session_cookies_stay() {
		// Arrange
		let mut old = cookie("old", "example.com", "1");
		old.expires = 100.0;
		let mut fresh = cookie("fresh", "example.com", "1");
		fresh.expires = 10_000.0;
		let s = state(vec![old, fresh, cookie("session", "example.com", "1")]);
		// Act
		let kept = s.without_expired(5_000.0);
		// Assert
		assert_eq!(values(&kept), [("fresh", "1"), ("session", "1")]);
	}

	#[test]
	fn the_domain_a_person_names_is_normalized() {
		assert_eq!(parse_domain(" .Login.Example.COM ").unwrap(), "example.com");
		assert!(parse_domain("a/b").is_err());
	}
}
