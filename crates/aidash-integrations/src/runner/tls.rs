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
	pub fn for_inspector() -> Self {
		Self {
			directory: std::env::var_os("AIDASH_WORKLOAD_DIR")
				.map(PathBuf::from)
				.unwrap_or_else(|| PathBuf::from("/run/aidash/workload")),
			connect_host: std::env::var("AIDASH_INSPECTOR_CONNECT_HOST").ok(),
		}
	}

	pub async fn client(&self, endpoint: &str) -> Result<reqwest::Client> {
		self.client_for(aidash_domain::workload::Workload::Runner, endpoint)
			.await
	}

	pub async fn client_for(
		&self,
		workload: aidash_domain::workload::Workload,
		endpoint: &str,
	) -> Result<reqwest::Client> {
		let label = match workload {
			aidash_domain::workload::Workload::Runner => "Runner",
			aidash_domain::workload::Workload::Inspector => "Inspector",
			_ => workload.name(),
		};
		let invalid = || {
			Error::Invalid(format!(
				"{label} requires its Cell's HTTPS Workload endpoint"
			))
		};
		let url = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
		let host = url.host_str().ok_or_else(invalid)?;
		let prefix = format!("{}.", workload.name());
		let cell = host
			.strip_prefix(&prefix)
			.and_then(|s| s.strip_suffix(".workload.aidash.internal"))
			.ok_or_else(invalid)?;
		aidash_domain::workload::WorkloadIdentity::new(workload, Some(cell.into()))
			.map_err(|_| invalid())?;
		if url.scheme() != "https"
			|| !url.username().is_empty()
			|| url.password().is_some()
			|| url.query().is_some()
			|| url.fragment().is_some()
		{
			return Err(invalid());
		}
		crate::workload_certificate::http_client(
			&self.directory,
			host,
			url.port_or_known_default().unwrap_or(443),
			self.connect_host.as_deref(),
		)
		.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::workload::Workload;

	#[tokio::test]
	async fn client_for_validates_workload_role_and_scheme() {
		let tls = RunnerTls {
			directory: PathBuf::from("/nonexistent-workload-dir"),
			connect_host: None,
		};
		let wrong_role = tls
			.client_for(
				Workload::Inspector,
				"https://runner.default.workload.aidash.internal:8951",
			)
			.await;
		assert!(matches!(
			wrong_role,
			Err(Error::Invalid(message)) if message == "Inspector requires its Cell's HTTPS Workload endpoint"
		));

		let wrong_scheme = tls
			.client_for(
				Workload::Inspector,
				"http://inspector.default.workload.aidash.internal:8951",
			)
			.await;
		assert!(matches!(
			wrong_scheme,
			Err(Error::Invalid(message)) if message == "Inspector requires its Cell's HTTPS Workload endpoint"
		));

		// Valid inspector endpoint reaches workload certificate loading (missing cert -> Conflict).
		let missing_cert = tls
			.client_for(
				Workload::Inspector,
				"https://inspector.default.workload.aidash.internal:8951",
			)
			.await;
		assert!(matches!(
			missing_cert,
			Err(Error::Conflict(message)) if message.starts_with("RUNTIME_UNAVAILABLE:")
		));
	}
}
