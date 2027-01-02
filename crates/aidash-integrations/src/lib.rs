//! External service adapters implementing application ports.
pub mod accept;
#[cfg(test)]
mod acp_contract;
#[cfg(feature = "cloud-adapters")]
mod broker;
#[cfg(feature = "cloud-adapters")]
pub mod inference;
#[cfg(feature = "cloud-adapters")]
pub mod keyless;

#[cfg(feature = "cloud-adapters")]
pub mod client_metadata;
#[cfg(feature = "cloud-adapters")]
pub mod kubernetes;
#[cfg(feature = "cloud-adapters")]
pub mod openrouter;
#[cfg(feature = "cloud-adapters")]
pub mod response;

/// Trace context sent to the Runner (#1428).
pub mod telemetry;

pub use aidash_application::{Error, Result};

/// What every request to a service outside the Deployment names itself:
/// some services, GitHub's API among them, refuse requests without one.
pub const USER_AGENT: &str = concat!("Aidash/", env!("CARGO_PKG_VERSION"));

/// Provider clients share a pool only for the lifetime of their runtime.
/// Redirects and transport retries cannot dispatch an unapproved second call.
#[cfg(feature = "cloud-adapters")]
pub fn clients() -> Result<keyless::Clients> {
	use std::time::Duration;
	let timeout = Duration::from_secs(20);
	let connect = Duration::from_secs(3);
	let direct = reqwest::Client::builder()
		.timeout(timeout)
		.connect_timeout(connect)
		.redirect(reqwest::redirect::Policy::none())
		.retry(reqwest::retry::never())
		.user_agent(USER_AGENT)
		.build()
		.map_err(http_error)?;
	keyless::Clients::new(direct, timeout, connect)
}

pub fn http_error(error: reqwest::Error) -> Error {
	upstream_http(
		aidash_application::upstream::Service::Web,
		"send HTTP request",
		error,
	)
}

/// A failed HTTP call to `service`, keeping the reqwest error without its URL.
pub fn upstream_http(
	service: aidash_application::upstream::Service,
	operation: &'static str,
	error: reqwest::Error,
) -> Error {
	// External URLs can contain credentials; never retain them in errors.
	Error::upstream(service, operation, error.without_url())
}

#[cfg(feature = "cloud-adapters")]
pub(crate) fn validate_endpoint(endpoint: &str) -> Result<()> {
	let url =
		reqwest::Url::parse(endpoint).map_err(|_| Error::Invalid("invalid endpoint URL".into()))?;
	if !matches!(url.scheme(), "http" | "https")
		|| url.host_str().is_none()
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.query().is_some()
		|| url.fragment().is_some()
	{
		return Err(Error::Invalid(
			"endpoint requires HTTP(S) without inline credentials, query or fragment".into(),
		));
	}
	Ok(())
}

#[cfg(feature = "cloud-adapters")]
pub mod nats;

#[cfg(feature = "cloud-adapters")]
pub mod workload_certificate;

#[cfg(feature = "cloud-adapters")]
pub mod tools;
#[cfg(feature = "cloud-adapters")]
pub mod web_request;

#[cfg(feature = "cloud-adapters")]
pub mod plugin_sessions;
#[cfg(feature = "cloud-adapters")]
pub mod plugin_trial;

#[cfg(feature = "cloud-adapters")]
pub mod skill_import;

#[cfg(feature = "cloud-adapters")]
pub mod script_packages;

#[cfg(feature = "cloud-adapters")]
pub mod agent_plugin_import;

#[cfg(feature = "cloud-adapters")]
pub mod image_registry;
#[cfg(feature = "cloud-adapters")]
pub mod inspection;
#[cfg(feature = "cloud-adapters")]
pub mod runner;
#[cfg(feature = "cloud-adapters")]
pub mod scratch;

#[cfg(feature = "cloud-adapters")]
pub mod outbound;

#[cfg(feature = "cloud-adapters")]
pub mod sandbox;

#[cfg(feature = "authentication")]
pub mod authentication;

pub mod oidc;

pub mod jwks;

#[cfg(feature = "cloud-adapters")]
pub mod chatgpt;
#[cfg(feature = "cloud-adapters")]
pub mod provider_authorization;

#[cfg(feature = "cloud-adapters")]
pub mod oauth;

#[cfg(feature = "cloud-adapters")]
pub mod provider_credentials;

#[cfg(feature = "cloud-adapters")]
pub mod research;

#[cfg(feature = "cloud-adapters")]
pub mod egress;

pub mod media;

pub mod preview;

#[cfg(feature = "cloud-adapters")]
pub mod marketplace;

pub mod blob_store;

#[cfg(feature = "cloud-adapters")]
pub mod data_protection;

#[cfg(all(test, feature = "cloud-adapters"))]
pub(crate) mod test_tracing {
	use std::sync::Once;

	struct AlwaysEnabled;

	impl tracing::Subscriber for AlwaysEnabled {
		fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
			true
		}
		fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
			tracing::span::Id::from_u64(1)
		}
		fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
		fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
		fn event(&self, _: &tracing::Event<'_>) {}
		fn enter(&self, _: &tracing::span::Id) {}
		fn exit(&self, _: &tracing::span::Id) {}
	}

	pub(crate) fn install() {
		static INSTALL: Once = Once::new();
		INSTALL.call_once(|| {
			let _ = tracing::subscriber::set_global_default(AlwaysEnabled);
		});
	}
}
