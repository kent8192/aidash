//! `[preview]`: whether this Deployment serves Previews, and where (ADR 0068).
use reinhardt::conf::settings::{
	fragment::SettingsValidation,
	profile::Profile,
	validation::{ValidationError, ValidationResult},
};
use reinhardt::settings;
use std::net::SocketAddr;

/// The preview domain is optional; a local dashboard origin defaults to
/// localhost once `public_port` names the HTTPS endpoint previews are served on.
#[settings(fragment = true, section = "preview", validate = false)]
pub struct PreviewSettings {
	/// A registrable domain separate from the dashboard's; a local cluster uses
	/// `localhost` and previews under `*.localhost`.
	#[setting(default = "None")]
	pub domain: Option<String>,
	/// Where the gateway listens. A Self-hosted Deployment that runs the gateway
	/// in-process binds loopback; a separate Deployment binds its Pod address.
	#[setting(default = "None", leaf)]
	pub listen: Option<SocketAddr>,
	/// Whether the API process also runs the gateway. Helm turns this off when
	/// it deploys the gateway as its own workload.
	// A default here also lets a Deployment omit the whole `[preview]` section.
	#[setting(default = "true")]
	pub in_process: bool,
	/// The public port a ticket URL names; 443 when absent.
	#[setting(default = "None")]
	pub public_port: Option<u16>,
	/// The only Pod port the Preview NetworkPolicy admits; 3000 when absent.
	#[setting(optional)]
	pub pod_port: Option<u16>,
	/// The Pod port the gateway forwards Browser Handover screens to
	/// (ADR 0163); 6080 when absent.
	#[setting(optional)]
	pub handover_port: Option<u16>,
	/// How long H keeps a File version cited by a remote message when V's
	/// release notification is lost. This is H's File Retention Rule.
	#[setting(default = "30")]
	pub federation_hold_days: i64,
}

/// The resolved Preview configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewConfig {
	pub domain: String,
	pub listen: SocketAddr,
	pub in_process: bool,
	pub public_port: Option<u16>,
	pub pod_port: u16,
	pub handover_port: u16,
	pub federation_hold_days: i64,
}

/// The first non-privileged port a preview Web server usually listens on.
pub const DEFAULT_POD_PORT: u16 = 3000;

/// The gateway's loopback listener when the settings name none.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8960";

impl PreviewSettings {
	/// Resolve and validate the settings against the dashboard's public origin.
	/// A Deployment refuses to start when the two share a registrable domain.
	pub fn configured(&self, dashboard_origin: &str) -> crate::Result<Option<PreviewConfig>> {
		let local = reqwest::Url::parse(dashboard_origin)
			.ok()
			.and_then(|url| url.host_str().map(str::to_owned))
			.is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"));
		// A ticket names `https://<label>.<domain>` on `public_port`, 443 when
		// absent, while the gateway itself serves plain HTTP on `listen`. A
		// local default without a named endpoint would advertise previews whose
		// links never connect and hide the dashboard's PDF and HTML fallbacks.
		let default = (local && self.public_port.is_some()).then_some("localhost");
		let Some(domain) = self.domain.as_deref().or(default) else {
			return Ok(None);
		};
		let domain = aidash_domain::preview::preview_domain(domain).map_err(crate::Error::from)?;
		aidash_domain::preview::refuse_shared_registrable_domain(&domain, dashboard_origin)
			.map_err(crate::Error::from)?;
		let listen = self
			.listen
			.unwrap_or_else(|| DEFAULT_LISTEN.parse().expect("default preview listener"));
		if listen.port() == 0 {
			return Err(crate::Error::Invalid(
				"preview.listen must name a port".into(),
			));
		}
		if self.public_port == Some(0) {
			return Err(crate::Error::Invalid(
				"preview.public_port must not be zero".into(),
			));
		}
		let pod_port = self.pod_port.unwrap_or(DEFAULT_POD_PORT);
		if !(1..=3650).contains(&self.federation_hold_days) {
			return Err(crate::Error::Invalid(
				"preview.federation_hold_days must be between 1 and 3650".into(),
			));
		}
		if let Some(port) = self.pod_port
			&& port < aidash_domain::preview::live::MINIMUM_PORT
		{
			return Err(crate::Error::Invalid(
				"preview.pod_port must be non-privileged".into(),
			));
		}
		if let Some(port) = self.handover_port
			&& port < aidash_domain::preview::live::MINIMUM_PORT
		{
			return Err(crate::Error::Invalid(
				"preview.handover_port must be non-privileged".into(),
			));
		}
		Ok(Some(PreviewConfig {
			domain,
			listen,
			in_process: self.in_process,
			public_port: self.public_port,
			pod_port,
			handover_port: self
				.handover_port
				.unwrap_or(aidash_domain::browser::DEFAULT_HANDOVER_POD_PORT),
			federation_hold_days: self.federation_hold_days,
		}))
	}
}

impl SettingsValidation for PreviewSettings {
	fn validate(&self, _: &Profile) -> ValidationResult {
		if let Some(domain) = &self.domain {
			aidash_domain::preview::preview_domain(domain)
				.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		}
		if let Some(listen) = self.listen
			&& listen.port() == 0
		{
			return Err(ValidationError::Constraint(
				"preview.listen must name a port".into(),
			));
		}
		if self.public_port == Some(0) {
			return Err(ValidationError::Constraint(
				"preview.public_port must not be zero".into(),
			));
		}
		if let Some(port) = self.pod_port
			&& port < aidash_domain::preview::live::MINIMUM_PORT
		{
			return Err(ValidationError::Constraint(
				"preview.pod_port must be non-privileged".into(),
			));
		}
		if !(1..=3650).contains(&self.federation_hold_days) {
			return Err(ValidationError::Constraint(
				"preview.federation_hold_days must be between 1 and 3650".into(),
			));
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn settings(domain: Option<&str>) -> PreviewSettings {
		PreviewSettings {
			domain: domain.map(str::to_owned),
			listen: None,
			in_process: true,
			public_port: None,
			pod_port: None,
			handover_port: None,
			federation_hold_days: 30,
		}
	}

	#[test]
	fn no_domain_means_no_previews() {
		assert_eq!(
			settings(None)
				.configured("https://dashboard.example")
				.unwrap(),
			None
		);
	}

	#[test]
	fn a_preview_domain_must_be_registrable_and_separate() {
		let configured = settings(Some("aidashusercontent.app"))
			.configured("https://app.example.com")
			.unwrap()
			.unwrap();
		assert_eq!(configured.domain, "aidashusercontent.app");
		assert_eq!(configured.listen, DEFAULT_LISTEN.parse().unwrap());
		assert!(configured.in_process);
		assert!(
			settings(Some("preview.example.com"))
				.configured("https://app.example.com")
				.is_err()
		);
	}

	#[test]
	fn a_local_preview_domain_uses_localhost() {
		let configured = settings(Some("localhost"))
			.configured("http://localhost:8080")
			.unwrap()
			.unwrap();
		assert_eq!(configured.domain, "localhost");
	}

	#[test]
	fn the_handover_port_defaults_and_stays_non_privileged() {
		let configured = settings(Some("aidashusercontent.app"))
			.configured("https://app.example.com")
			.unwrap()
			.unwrap();
		assert_eq!(configured.handover_port, 6080);
		let privileged = PreviewSettings {
			handover_port: Some(80),
			..settings(Some("aidashusercontent.app"))
		};
		assert!(privileged.configured("https://app.example.com").is_err());
	}

	#[test]
	fn local_dashboard_defaults_to_localhost_preview() {
		let endpoint = PreviewSettings {
			public_port: Some(8960),
			..settings(None)
		};
		for origin in [
			"http://localhost:8080",
			"http://127.0.0.1:8080",
			"http://[::1]:8080",
		] {
			assert_eq!(
				endpoint.configured(origin).unwrap().unwrap().domain,
				"localhost"
			);
			// Without an endpoint no ticket URL would connect, so previews
			// stay unavailable and the dashboard falls back.
			assert!(settings(None).configured(origin).unwrap().is_none());
		}
		assert!(
			endpoint
				.configured("https://example.com")
				.unwrap()
				.is_none()
		);
		assert_eq!(
			settings(Some("example-preview.net"))
				.configured("http://localhost:8080")
				.unwrap()
				.unwrap()
				.domain,
			"example-preview.net"
		);
	}
}
