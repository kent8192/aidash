//! Resolve the service address separately from the permanent certificate DNS name.
use super::*;
use std::path::PathBuf;

#[derive(Clone)]
pub struct RunnerTls {
	pub directory: PathBuf,
	pub connect_host: Option<String>,
}
impl Default for RunnerTls {
	fn default() -> Self {
		Self {
			directory: std::env::var_os("AIDASH_WORKLOAD_DIR")
				.map(PathBuf::from)
				.unwrap_or_else(|| PathBuf::from("/run/aidash/workload")),
			connect_host: std::env::var("AIDASH_RUNNER_CONNECT_HOST").ok(),
		}
	}
}
impl RunnerTls {
	pub async fn client(&self, endpoint: &str) -> Result<reqwest::Client> {
		let invalid =
			|| Error::Invalid("Runner requires its Cell's HTTPS Workload endpoint".into());
		let url = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
		let host = url.host_str().ok_or_else(invalid)?;
		let cell = host
			.strip_prefix("runner.")
			.and_then(|s| s.strip_suffix(".workload.aidash.internal"))
			.ok_or_else(invalid)?;
		aidash_domain::workload::WorkloadIdentity::new(
			aidash_domain::workload::Workload::Runner,
			Some(cell.into()),
		)
		.map_err(|_| invalid())?;
		if url.scheme() != "https"
			|| !url.username().is_empty()
			|| url.password().is_some()
			|| url.query().is_some()
			|| url.fragment().is_some()
		{
			return Err(invalid());
		}
		let unavailable =
			|_| Error::Conflict("RUNTIME_UNAVAILABLE: Workload certificate unavailable".into());
		let trust = tokio::fs::read(self.directory.join("ca.pem"))
			.await
			.map_err(unavailable)?;
		let mut pem = tokio::fs::read(self.directory.join("tls.crt"))
			.await
			.map_err(unavailable)?;
		crate::workload_certificate::require_current(&pem)?;
		pem.extend(
			tokio::fs::read(self.directory.join("tls.key"))
				.await
				.map_err(unavailable)?,
		);
		let mut builder = reqwest::Client::builder()
			.no_proxy()
			.https_only(true)
			.redirect(reqwest::redirect::Policy::none())
			.tls_certs_only(
				reqwest::Certificate::from_pem_bundle(&trust).map_err(crate::http_error)?,
			)
			.identity(reqwest::Identity::from_pem(&pem).map_err(crate::http_error)?);
		if let Some(route) = &self.connect_host {
			let addresses = tokio::net::lookup_host((
				route.as_str(),
				url.port_or_known_default().unwrap_or(443),
			))
			.await
			.map_err(unavailable)?
			.collect::<Vec<_>>();
			if addresses.is_empty() {
				return Err(invalid());
			}
			builder = builder.resolve_to_addrs(host, &addresses);
		}
		builder.build().map_err(crate::http_error)
	}
}
