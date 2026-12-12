//! Runner HTTP admits TLS, loopback, or an explicitly configured cluster Service,
//! with rotating credentials, no proxy and endpoint-appropriate timeouts.
use aidash_application::upstream::Service;
use aidash_application::{
	Error, Result,
	ports::{Credentials, capabilities::runner::RunnerTransport},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
pub struct BoundTaskPod {
	pub placement: aidash_application::scratch::space_base::TaskPlacement,
	pub tenant: String,
	pub blobs: Arc<dyn aidash_application::ports::blob_store::BlobStore>,
}
pub struct RunnerHttp {
	pub directory: Option<Arc<dyn aidash_application::scratch::space_base::TaskPodDirectory>>,
	pub placement: Option<BoundTaskPod>,
	pub endpoint: String,
	pub credential_env: String,
	pub credentials: Arc<dyn Credentials>,
}
const MAX_RUNNER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
impl RunnerHttp {
	async fn raw_request(
		&self,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<(reqwest::StatusCode, Value)> {
		let url = reqwest::Url::parse(&self.endpoint)
			.map_err(|_| Error::Invalid("invalid runner endpoint".into()))?;
		if url.scheme() != "https"
			&& !(url.scheme() == "http"
				&& url.host_str().is_some_and(|host| {
					matches!(host, "127.0.0.1" | "[::1]") || host.ends_with(".svc.cluster.local")
				})) {
			return Err(Error::Invalid(
				"runner transport requires TLS, loopback or a cluster Service".into(),
			));
		}
		let token = self
			.credentials
			.resolve(&self.credential_env)
			.map_err(|_| {
				Error::Conflict("RUNTIME_UNAVAILABLE: runner credential unavailable".into())
			})?;
		let client = reqwest::Client::builder()
			.no_proxy()
			.timeout(Duration::from_secs(if path.starts_with("/v2/pods/") {
				1900
			} else if path.starts_with("/v2/") {
				30
			} else {
				10
			}))
			.redirect(reqwest::redirect::Policy::none())
			.build()
			.map_err(crate::http_error)?;
		let method = reqwest::Method::from_bytes(method.as_bytes())
			.map_err(|_| Error::Invalid("invalid runner method".into()))?;
		let mut request = client
			.request(
				method,
				format!("{}{path}", self.endpoint.trim_end_matches('/')),
			)
			.bearer_auth(token);
		if let Some(body) = body {
			request = request.json(body);
		}
		let response = request.send().await.map_err(crate::http_error)?;
		let status = response.status();
		let value: Value = crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
		Ok((status, value))
	}
}
#[async_trait]
impl RunnerTransport for RunnerHttp {
	async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
		let (status, value) = self.raw_request(method, path, body).await?;
		if status == reqwest::StatusCode::NOT_FOUND
			&& (path.starts_with("/v1/operations/")
				|| method == "GET" && path.starts_with("/v3/external-agent-jobs/"))
		{
			return Ok(json!({"status":"absent"}));
		}
		if status == reqwest::StatusCode::CONFLICT
			&& method == "POST"
			&& path.starts_with("/v3/external-agent-jobs/")
			&& path.contains("/inputs/")
			&& value["error"] == "FILE_CHANGED"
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
mod space_base_staging;
#[cfg(test)]
mod tests;
