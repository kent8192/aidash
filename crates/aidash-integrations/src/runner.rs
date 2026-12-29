//! Runner HTTP uses the current Workload key, leaf chain and Deployment trust bundle.
#[cfg(any(test, feature = "test-support"))]
pub mod fixture;
mod tls;
use aidash_application::upstream::Service;
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{ExecutionPodErrorCode, RunnerCall, RunnerRefusal},
		runner::RunnerTransport,
	},
};
use aidash_runner_protocol::app_pod;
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
fn request_timeout(path: &str, body: Option<&Value>) -> Duration {
	use aidash_domain::capabilities::extraction::{BUDGET_MARGIN_SECONDS, DOCUMENT_START_SECONDS};

	// A submission can run the entire operation before replying. Match the
	// isolated Pod lifetime, including startup and output collection (#2198).
	if (path == "/v2/document-jobs"
		|| (path.starts_with("/v2/journal-eval/sessions/") && path.ends_with("/query")))
		&& let Some(body) = body
		&& body["chunk"].is_object()
		&& let Some(seconds) = body["seconds"].as_u64().and_then(|s| u32::try_from(s).ok())
	{
		return Duration::from_secs(
			u64::from(seconds) + DOCUMENT_START_SECONDS + 4 * BUDGET_MARGIN_SECONDS,
		);
	}
	Duration::from_secs(if path.starts_with("/v2/pods/") {
		1900
	} else if path.starts_with("/v2/") {
		30
	} else if matches!(path, "/v3/task-pool/reconcile" | "/v3/task-pods/expand") {
		60
	} else if path == app_pod::TOOL_PATH
		|| (path.starts_with(app_pod::APP_PODS_PATH) && path.ends_with("/package"))
	{
		u64::from(app_pod::TOOL_SECONDS) + 20
	} else {
		10
	})
}
enum Body<'a> {
	Json(&'a Value),
	Archive(Arc<[u8]>),
}
impl RunnerHttp {
	async fn raw_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Body<'_>>,
		trace: Option<&crate::telemetry::TraceParent>,
	) -> Result<(reqwest::StatusCode, Value)> {
		let client = self.tls.client(&self.endpoint).await?;
		let json_body = match &body {
			Some(Body::Json(value)) => Some(*value),
			_ => None,
		};
		let timeout = request_timeout(path, json_body);
		let method = reqwest::Method::from_bytes(method.as_bytes())
			.map_err(|_| Error::Invalid("invalid runner method".into()))?;
		let mut request = client
			.request(
				method,
				format!("{}{path}", self.endpoint.trim_end_matches('/')),
			)
			.timeout(timeout);
		if let Some(trace) = trace {
			request = request.header("traceparent", &trace.header);
		}
		request = match body {
			Some(Body::Json(body)) => request.json(body),
			Some(Body::Archive(body)) => request.body(bytes::Bytes::from_owner(body)),
			None => request,
		};
		outside
			.exclusive(async || {
				let response = request.send().await.map_err(crate::http_error)?;
				let status = response.status();
				let value: Value =
					crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
				Ok((status, value))
			})
			.await
	}
}
/// Whether `operation_not_found` on this route is an observation the caller
/// settles, rather than an error of the call.
fn observes_a_job(method: &str, path: &str) -> bool {
	let Some(job) = ["/v2/document-jobs/", "/v3/external-agent-jobs/"]
		.iter()
		.find_map(|jobs| path.strip_prefix(jobs))
	else {
		return false;
	};
	match method {
		"GET" => !job.contains('/'),
		"POST" => job
			.split_once('/')
			.is_some_and(|(_, action)| action == "cancel"),
		_ => false,
	}
}
/// The typed error of a refusal. Only its code decides what it means: a reply
/// without one comes from another version or from a proxy, and is never taken
/// for lost work (#2197).
fn refusal(
	path: &str,
	status: u16,
	value: &Value,
	trace: Option<crate::telemetry::TraceParent>,
) -> Error {
	let Some(code) = value["code"].as_str() else {
		return Error::upstream(
			Service::Runner,
			"call Runner",
			format!("runner {status}: the reply has no refusal code"),
		);
	};
	Error::Runner(Box::new(RunnerRefusal {
		code: code.into(),
		message: value["message"].as_str().unwrap_or_default().into(),
		call: Some(Box::new(RunnerCall {
			route: path.into(),
			status,
			detail: value.get("detail").filter(|d| !d.is_null()).cloned(),
			trace_id: trace.map(|trace| trace.trace_id),
			..RunnerCall::default()
		})),
	}))
}

#[async_trait]
impl RunnerTransport for RunnerHttp {
	async fn request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		// Reject retired paths even when the peer still serves the old API.
		if path.starts_with("/v1/")
			&& matches!(
				path.split(['/', '?']).nth(2),
				Some("operations" | "sessions")
			) {
			return Err(Error::Internal(
				"a retired Runner API path was requested".into(),
			));
		}
		let trace = crate::telemetry::traceparent();
		let (status, value) = self
			.raw_request(outside, method, path, body.map(Body::Json), trace.as_ref())
			.await?;
		if status.is_success() {
			// "absent" is a local observation derived only from a typed refusal
			// (ADR 0237). A successful Document reply cannot prove loss.
			if value["status"] == "absent" && path.starts_with("/v2/document-jobs") {
				return Err(Error::upstream(
					Service::Runner,
					"call Runner",
					"Document reply claims absence without operation_not_found",
				));
			}
			return Ok(value);
		}
		let refused = refusal(path, status.as_u16(), &value, trace);
		if refused.runner_code() == Some(&ExecutionPodErrorCode::OperationNotFound)
			&& observes_a_job(method, path)
		{
			return Ok(json!({"status":"absent"}));
		}
		Err(refused)
	}
}
mod app_pods;
mod execution_pod;
pub use aidash_runner_protocol::task::{
	ThreadWipePrecondition, ThreadWipeProbe, ThreadWipeStatus, VolumePresence,
};
pub use execution_pod::SnapshotStream;

mod space_base_staging;
#[cfg(test)]
mod tests;
