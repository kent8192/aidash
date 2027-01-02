//! Runner HTTP uses the current Workload key, leaf chain and Deployment trust bundle.
mod execution_pod;
#[cfg(any(test, feature = "test-support"))]
pub mod fixture;
mod stdio;
mod tls;

use aidash_application::{Error, OutsideTx, Result, upstream::Service};
use aidash_domain::SaveFailureKind;
use aidash_runner_protocol::{ExecutionPodErrorCode, task::ScratchArchiveErrorDetail};
pub use execution_pod::{
	DownloadedArchive, ExecutionPod, PodLease, RunnerTimeout, ScratchArchiveReadOptions,
	SnapshotStream,
};
use serde_json::{Value, json};
use std::time::Duration;
pub use stdio::{PluginAccess, PluginAction, StdioHost};
pub use tls::RunnerTls;

pub struct RunnerHttp {
	pub endpoint: String,
	pub tls: RunnerTls,
}

#[derive(Debug, thiserror::Error)]
#[error("Runner {status} {code}: {message}")]
pub struct RunnerRefusal {
	pub route: String,
	pub status: u16,
	pub code: ExecutionPodErrorCode,
	pub message: String,
	pub detail: Option<Value>,
	pub trace_id: Option<String>,
}

impl RunnerRefusal {
	pub fn of(error: &Error) -> Option<&Self> {
		match error {
			Error::Port(source) => source.downcast_ref(),
			_ => None,
		}
	}
	/// An HTTP error alone cannot tell us whether a process has started.
	pub(crate) fn before_dispatch(error: &Error) -> Option<&Self> {
		use ExecutionPodErrorCode as Code;
		Self::of(error).filter(|refusal| {
			(400..500).contains(&refusal.status)
				&& refusal.status != 408
				&& matches!(
					refusal.code,
					Code::InvalidRequest
						| Code::RequestRejected
						| Code::CommandRefused
						| Code::RequestTooLarge
						| Code::SettingsMismatch
						| Code::AdmissionUnverified
						| Code::StaleGeneration
						| Code::PodSuspended
						| Code::PodDiscarded
						| Code::RuntimeUnavailable
						| Code::AcceleratorUnavailable
						| Code::McpBusy | Code::ScratchArchiveInvalidRules
						| Code::ScratchArchiveQuotaExceeded
						| Code::ScratchArchiveTooManyFiles
						| Code::ScratchArchiveUnsupportedFile
						| Code::ScratchArchiveUnstable
				)
		})
	}

	/// Map a typed Runner scratch-archive refusal into the domain's [`SaveFailureKind`].
	pub fn scratch_save_failure(&self) -> Option<SaveFailureKind> {
		use ExecutionPodErrorCode as Code;
		let detail = self
			.detail
			.clone()
			.and_then(|value| serde_json::from_value::<ScratchArchiveErrorDetail>(value).ok());
		match (&self.code, detail) {
			(
				Code::ScratchArchiveInvalidRules,
				Some(ScratchArchiveErrorDetail::InvalidRules { line }),
			) => Some(SaveFailureKind::InvalidRules { line }),
			(Code::ScratchArchiveInvalidRules, _) => {
				Some(SaveFailureKind::InvalidRules { line: None })
			}
			(
				Code::ScratchArchiveQuotaExceeded,
				Some(ScratchArchiveErrorDetail::QuotaExceeded {
					bytes,
					limit,
					largest,
				}),
			) => Some(SaveFailureKind::QuotaExceeded {
				bytes,
				limit,
				largest,
			}),
			(Code::ScratchArchiveQuotaExceeded, _) => Some(SaveFailureKind::QuotaExceeded {
				bytes: 0,
				limit: 0,
				largest: Vec::new(),
			}),
			(
				Code::ScratchArchiveTooManyFiles,
				Some(ScratchArchiveErrorDetail::TooManyFiles { limit }),
			) => Some(SaveFailureKind::TooManyFiles { limit }),
			(Code::ScratchArchiveTooManyFiles, _) => Some(SaveFailureKind::TooManyFiles {
				limit: aidash_scratch_archive::MAX_WORK_ENTRIES,
			}),
			(
				Code::ScratchArchiveUnsupportedFile,
				Some(ScratchArchiveErrorDetail::UnsupportedFile { path }),
			) => Some(SaveFailureKind::UnsupportedFile { path }),
			(Code::ScratchArchiveUnsupportedFile, _) => Some(SaveFailureKind::UnsupportedFile {
				path: self.message.clone(),
			}),
			(Code::ScratchArchiveUnstable, _) => Some(SaveFailureKind::Unstable),
			_ => None,
		}
	}
}

const MAX_RUNNER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
fn request_timeout(path: &str, body: Option<&Value>) -> Duration {
	use aidash_domain::capabilities::extraction::{BUDGET_MARGIN_SECONDS, DOCUMENT_START_SECONDS};

	// A submission can run the entire operation before replying. Match the
	// isolated Pod lifetime, including startup and output collection (#2198).
	if path == "/v2/document-jobs"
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
	} else {
		10
	})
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
	Error::Port(Box::new(RunnerRefusal {
		code: code.into(),
		message: value["message"].as_str().unwrap_or_default().into(),
		route: path.into(),
		status,
		detail: value.get("detail").filter(|d| !d.is_null()).cloned(),
		trace_id: trace.map(|trace| trace.trace_id),
	}))
}

impl RunnerHttp {
	/// Health, allocation, isolated job and script example requests.
	/// Pod commands use the typed, lease-bound ExecutionPod client.
	pub async fn request(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		// Task routes are only accessible through a lease-bound ExecutionPod.
		let route = path.split('?').next().unwrap_or_default();
		if route.contains(['%', '#', '\\'])
			|| route.split('/').any(|s| matches!(s, "." | ".."))
			|| !matches!(
				route.split('/').collect::<Vec<_>>().as_slice(),
				["", "v1", "health" | "activity" | "allocations", ..]
					| [
						"",
						"v2",
						"allocations"
							| "capacity-metrics" | "document-jobs"
							| "journal-eval" | "script-tests"
							| "storage-capacity",
						..
					] | ["", "v2", "pods", "health"]
					| [
						"",
						"v3",
						"external-agent-jobs" | "task-pods" | "task-pool",
						..
					]
			) {
			return Err(Error::Internal("unavailable Runner control route".into()));
		}
		self.transport(outside, method, path, body).await
	}

	async fn transport(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		let trace = crate::telemetry::traceparent();
		let method_wire = reqwest::Method::from_bytes(method.as_bytes())
			.map_err(|_| Error::Invalid("invalid runner method".into()))?;
		let (status, value) = outside
			.exclusive(async || {
				let client = self.tls.client(&self.endpoint).await?;
				let mut request = client
					.request(
						method_wire,
						format!("{}{path}", self.endpoint.trim_end_matches('/')),
					)
					.timeout(request_timeout(path, body));
				if let Some(trace) = &trace {
					request = request.header("traceparent", &trace.header);
				}
				if let Some(body) = body {
					request = request.json(body);
				}
				let response = request.send().await.map_err(crate::http_error)?;
				Ok::<_, Error>((
					response.status(),
					crate::response::json::<Value>(response, MAX_RUNNER_RESPONSE_BYTES).await?,
				))
			})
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
		if RunnerRefusal::of(&refused).map(|r| &r.code)
			== Some(&ExecutionPodErrorCode::OperationNotFound)
			&& observes_a_job(method, path)
		{
			return Ok(json!({"status":"absent"}));
		}
		Err(refused)
	}

	/// Poll the Runner's Task Pod observation stream (ADR 0217 / ADR 0295).
	pub async fn observations(
		&self,
		outside: &mut OutsideTx,
		boot: Option<uuid::Uuid>,
		after: u64,
	) -> Result<aidash_runner_protocol::task::ObservationPoll> {
		let path = match boot {
			Some(boot) => format!("/v3/task-pods/observations?boot={boot}&after={after}"),
			None => format!("/v3/task-pods/observations?after={after}"),
		};
		let value = self.request(outside, "GET", &path, None).await?;
		serde_json::from_value(value)
			.map_err(|error| Error::upstream(Service::Runner, "decode Runner observations", error))
	}
}
#[cfg(test)]
mod tests;
