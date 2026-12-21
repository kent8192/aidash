//! Runner HTTP uses the current Workload key, leaf chain and Deployment trust bundle.
#[cfg(any(test, feature = "test-support"))]
pub mod fixture;
mod tls;
use aidash_application::upstream::Service;
use aidash_application::{Error, Result, ports::capabilities::runner::RunnerTransport};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
pub use tls::RunnerTls;
pub struct BoundTaskPod {
	pub placement: aidash_application::scratch::space_base::TaskPlacement,
	pub tenant: String,
	pub blobs: Arc<dyn aidash_application::ports::blob_store::BlobStore>,
}
pub struct RunnerHttp {
	pub directory: Option<Arc<dyn aidash_application::scratch::space_base::TaskPodDirectory>>,
	pub placement: Option<BoundTaskPod>,
	pub endpoint: String,
	pub tls: RunnerTls,
}
const MAX_RUNNER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
fn request_timeout(path: &str) -> Duration {
	Duration::from_secs(if path.starts_with("/v2/pods/") {
		1900
	} else if path.starts_with("/v2/") {
		30
	} else if matches!(path, "/v3/task-pool/reconcile" | "/v3/task-pods/expand") {
		60
	} else {
		10
	})
}
impl RunnerHttp {
	async fn raw_request(
		&self,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<(reqwest::StatusCode, Value)> {
		let client = self.tls.client(&self.endpoint).await?;
		let timeout = request_timeout(path);
		let method = reqwest::Method::from_bytes(method.as_bytes())
			.map_err(|_| Error::Invalid("invalid runner method".into()))?;
		let mut request = client
			.request(
				method,
				format!("{}{path}", self.endpoint.trim_end_matches('/')),
			)
			.timeout(timeout);
		if let Some(body) = body {
			request = request.json(body);
		}
		let response = request.send().await.map_err(crate::http_error)?;
		let status = response.status();
		let value: Value = crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
		Ok((status, value))
	}
}
/// The text of a Runner rejection. `/v1` routes answer `{"error"}`; `/v2`
/// and `/v3` routes answer `{"code","message"}`.
fn rejection(value: &Value) -> Option<&str> {
	value["message"]
		.as_str()
		.or_else(|| value["error"].as_str())
}

#[async_trait]
impl RunnerTransport for RunnerHttp {
	async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
		// Rolling upgrades may drain old writers, but must never admit or
		// resume generic work, even if a caller still knows the legacy route.
		if method == "POST"
			&& matches!(path.split('/').nth(2), Some("operations" | "sessions"))
			&& path.starts_with("/v1/")
		{
			let parts = path.split('/').collect::<Vec<_>>();
			if !matches!(
				parts.as_slice(),
				["", "v1", "operations", _, "cancel" | "ack"] | ["", "v1", "sessions", _, "stop"]
			) {
				return Err(Error::Forbidden);
			}
		}
		let (status, value) = self.raw_request(method, path, body).await?;
		if status == reqwest::StatusCode::NOT_FOUND
			&& (path.starts_with("/v1/operations/")
				|| (path.starts_with("/v2/document-jobs/")
					&& rejection(&value) == Some("operation unavailable")
					&& (method == "GET" || path.ends_with("/cancel")))
				|| method == "GET" && path.starts_with("/v3/external-agent-jobs/"))
		{
			return Ok(json!({"status":"absent"}));
		}
		if status == reqwest::StatusCode::CONFLICT
			&& method == "POST"
			&& path.starts_with("/v3/external-agent-jobs/")
			&& path.contains("/inputs/")
			&& rejection(&value) == Some("FILE_CHANGED")
		{
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		if !status.is_success() {
			return Err(Error::upstream(
				Service::Runner,
				"call Runner",
				format!("runner {}: {}", status.as_u16(), value["error"]),
			));
		}
		Ok(value)
	}
}
mod execution_pod;
pub use execution_pod::{
	ThreadWipePrecondition, ThreadWipeProbe, ThreadWipeStatus, VolumePresence,
};

mod space_base_staging;
#[cfg(test)]
mod tests;
