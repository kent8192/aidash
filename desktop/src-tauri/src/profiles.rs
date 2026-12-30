use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{io::Write, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
	pub id: String,
	pub name: String,
	pub origin: String,
}
impl Profile {
	/// Refresh credentials may leave the process only through authenticated TLS.
	pub fn protects_refresh_credentials(&self) -> bool {
		Url::parse(&self.origin).is_ok_and(|url| url.scheme() == "https")
	}
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Settings {
	pub profiles: Vec<Profile>,
	pub selected: Option<String>,
}
pub struct Profiles {
	pub settings: Settings,
	path: PathBuf,
}

pub fn origin(value: &str) -> Result<String, String> {
	let url = Url::parse(value).map_err(|_| "Enter a valid Aidash server URL.")?;
	// CSP host-sources cannot represent IPv6 literals; the renderer must be able
	// to contact every accepted HTTP origin without granting all HTTP traffic.
	if url.scheme() == "http" && url.host_str().is_some_and(|host| host.starts_with('[')) {
		return Err("HTTP IPv6 addresses aren't supported in the desktop WebView. Use http://localhost, http://127.0.0.1, or HTTPS.".into());
	}
	let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
	if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.path() != "/"
		|| url.query().is_some()
		|| url.fragment().is_some()
		|| url.host_str().is_none()
	{
		return Err("Use an HTTPS origin without paths or credentials (HTTP is permitted only for localhost or 127.0.0.1).".into());
	}
	Ok(url.origin().ascii_serialization())
}
impl Profiles {
	pub fn load(path: PathBuf) -> Result<Self, String> {
		let settings: Settings = match std::fs::read(&path) {
			Ok(bytes) => serde_json::from_slice(&bytes)
				.map_err(|_| "Unable to read saved servers; existing config file was preserved.")?,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Settings::default(),
			Err(_) => return Err("Unable to read saved server list.".into()),
		};
		for profile in &settings.profiles {
			if origin(&profile.origin)? != profile.origin
				|| uuid::Uuid::parse_str(&profile.id).is_err()
			{
				return Err(
					"Saved server configuration is invalid; original file was preserved.".into(),
				);
			}
		}
		Ok(Self { settings, path })
	}
	pub fn persist(&mut self, settings: Settings) -> Result<(), String> {
		let parent = self
			.path
			.parent()
			.ok_or("App configuration directory path is invalid.")?;
		std::fs::create_dir_all(parent)
			.map_err(|_| "Unable to create directory for saved server profiles.")?;
		let mut file = tempfile::NamedTempFile::new_in(parent)
			.map_err(|_| "Failed to write server profile configuration.")?;
		serde_json::to_writer(&mut file, &settings)
			.map_err(|_| "Failed to serialize server profile list.")?;
		file.flush()
			.and_then(|_| file.as_file().sync_all())
			.map_err(|_| "Failed to write server profile configuration.")?;
		file.persist(&self.path)
			.map_err(|_| "Failed to update saved server profiles file.")?;
		self.settings = settings;
		Ok(())
	}
	pub fn selected(&self) -> Result<Profile, String> {
		self.settings
			.profiles
			.iter()
			.find(|p| Some(&p.id) == self.settings.selected.as_ref())
			.cloned()
			.ok_or("Select an Aidash server to connect to.".into())
	}
}
/// Only bundled pages may inhabit a native-capable window.
pub fn local_navigation(url: &Url) -> bool {
	let allowed = matches!(
		url.origin().ascii_serialization().as_str(),
		"tauri://localhost" | "http://tauri.localhost"
	);
	// Custom protocols have an opaque origin in url::Url.
	let custom = url.scheme() == "tauri" && url.host_str() == Some("localhost");
	allowed
		|| custom
		|| cfg!(debug_assertions) && url.origin().ascii_serialization() == "http://127.0.0.1:1420"
}
#[cfg(test)]
mod tests {
	use super::*;
	#[rstest::rstest]
	#[case("http://example.com")]
	#[case("https://user:password@example.com")]
	#[case("https://example.com/path")]
	#[case("https://example.com/?secret=x")]
	#[case("file:///tmp/index.html")]
	#[case("http://localhost.evil.test")]
	#[case("http://[::1]:8080")]
	#[case("http://[::ffff:127.0.0.1]:8080")]
	fn refuses_unsafe_destinations(#[case] value: &str) {
		assert!(origin(value).is_err());
	}
	#[rstest::rstest]
	#[case("http://localhost:8080/", "http://localhost:8080")]
	#[case("http://127.0.0.1:8080/", "http://127.0.0.1:8080")]
	#[case("https://aidash.example/", "https://aidash.example")]
	#[case("https://[::1]:8080/", "https://[::1]:8080")]
	fn accepts_supported_origins(#[case] value: &str, #[case] expected: &str) {
		assert_eq!(origin(value).unwrap(), expected);
	}
	#[rstest::rstest]
	#[case("http://localhost:8080", false)]
	#[case("http://127.0.0.1:8080", false)]
	#[case("https://aidash.example", true)]
	#[case("not a URL", false)]
	fn only_https_protects_refresh_credentials(#[case] value: &str, #[case] expected: bool) {
		let profile = Profile {
			id: "test".into(),
			name: "test".into(),
			origin: value.into(),
		};
		assert_eq!(profile.protects_refresh_credentials(), expected);
	}
	#[test]
	fn unsupported_http_ipv6_has_actionable_guidance() {
		let error = origin("http://[::1]:8080").unwrap_err();
		assert!(error.contains("HTTP IPv6 addresses aren't supported"));
		assert!(error.contains("http://localhost"));
		assert!(error.contains("http://127.0.0.1"));
		assert!(error.contains("HTTPS"));
	}
	#[test]
	fn persists_metadata_without_changing_destination() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("connections.json");
		let mut profiles = Profiles::load(path.clone()).unwrap();
		let id = uuid::Uuid::new_v4().to_string();
		profiles
			.persist(Settings {
				profiles: vec![Profile {
					id: id.clone(),
					name: "Local".into(),
					origin: origin("http://127.0.0.1:8080/").unwrap(),
				}],
				selected: Some(id.clone()),
			})
			.unwrap();
		assert_eq!(Profiles::load(path).unwrap().selected().unwrap().id, id);
	}
	#[test]
	fn remote_pages_have_no_native_window() {
		assert!(!local_navigation(
			&Url::parse("https://aidash.example/").unwrap()
		));
		assert!(!local_navigation(
			&Url::parse("https://tauri.localhost/").unwrap()
		));
		assert!(local_navigation(
			&Url::parse("tauri://localhost/index.html").unwrap()
		));
	}
}
