//! Every refusal of the Runner carries a code (#2197). The fields stay private,
//! so a status cannot be changed while the code of another refusal remains.
use aidash_runner_protocol::{ExecutionPodErrorCode as Code, control::Refusal};
use axum::{
	Json,
	http::{Method, StatusCode},
	response::{IntoResponse, Response},
};

#[derive(Clone, Debug)]
pub struct Failure {
	status: StatusCode,
	body: Box<Refusal>,
}
impl Failure {
	pub fn new(status: StatusCode, code: Code, message: impl Into<String>) -> Self {
		let message = message.into();
		let body = Box::new(Refusal {
			code,
			message,
			detail: None,
		});
		Self { status, body }
	}
	pub(crate) fn scratch(detail: aidash_runner_protocol::task::ScratchArchiveErrorDetail) -> Self {
		use aidash_runner_protocol::task::ScratchArchiveErrorDetail as Detail;
		let code = match detail {
			Detail::InvalidRules { .. } => Code::ScratchArchiveInvalidRules,
			Detail::QuotaExceeded { .. } => Code::ScratchArchiveQuotaExceeded,
			Detail::TooManyFiles { .. } => Code::ScratchArchiveTooManyFiles,
			Detail::UnsupportedFile { .. } => Code::ScratchArchiveUnsupportedFile,
			Detail::Unstable => Code::ScratchArchiveUnstable,
		};
		let status = if code == Code::ScratchArchiveUnstable {
			StatusCode::CONFLICT
		} else {
			StatusCode::UNPROCESSABLE_ENTITY
		};
		let mut failure = Self::new(status, code, "Scratch archive refused");
		failure.body.detail = Some(serde_json::json!(detail));
		failure
	}
	pub fn code(&self) -> &Code {
		&self.body.code
	}
	pub fn message(&self) -> &str {
		&self.body.message
	}
}
impl std::fmt::Display for Failure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}: {}", self.code().as_str(), self.message())
	}
}
impl IntoResponse for Failure {
	fn into_response(self) -> Response {
		let code = Coded(self.body.code.as_str().to_owned());
		let mut response = (self.status, Json(self.body)).into_response();
		response.extensions_mut().insert(code);
		response
	}
}
/// The code of a refusal, for the access log. It also marks the response as one.
#[derive(Clone)]
pub(crate) struct Coded(pub(crate) String);
/// Marks the answers of the tus 1.0 transfer. That protocol defines its own
/// statuses, and its client reads no body.
#[derive(Clone)]
pub(crate) struct Tus;

/// Give a code to an error the HTTP framework answered itself, such as an
/// unknown path or a body over its limit.
pub(crate) fn code_framework_errors(method: &Method, response: Response) -> Response {
	let status = response.status();
	let known = response.extensions();
	if !(status.is_client_error() || status.is_server_error())
		|| known.get::<Coded>().is_some()
		|| known.get::<Tus>().is_some()
		|| method == Method::HEAD
	{
		return response;
	}
	let (code, message) = match status {
		StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
			(Code::RouteNotFound, "The Runner does not serve this route")
		}
		StatusCode::PAYLOAD_TOO_LARGE => (
			Code::RequestTooLarge,
			"The Runner request exceeds its size limit",
		),
		status if status.is_client_error() => (Code::InvalidRequest, "Invalid Runner request"),
		_ => (Code::RunnerInternalError, "The Runner failed to answer"),
	};
	let mut coded = Failure::new(status, code, message).into_response();
	// `Allow` of a 405 stays; the length and type describe the new body.
	for (name, value) in response.headers() {
		coded
			.headers_mut()
			.entry(name)
			.or_insert_with(|| value.clone());
	}
	coded
}

pub(crate) fn refusal(status: StatusCode, code: Code, message: &str) -> Failure {
	Failure::new(status, code, message)
}
pub(crate) fn bad() -> Failure {
	refusal(
		StatusCode::BAD_REQUEST,
		Code::InvalidRequest,
		"Invalid Runner request",
	)
}
pub(crate) fn unavailable() -> Failure {
	refusal(
		StatusCode::SERVICE_UNAVAILABLE,
		Code::PodUnavailable,
		"Runner evidence unavailable",
	)
}
/// A record on the Runner's state volume cannot be read. Only the log says why.
pub(crate) fn unreadable(cause: std::io::Error) -> Failure {
	tracing::error!(%cause, "a Runner record cannot be read");
	unavailable()
}
/// A write to the Runner's state volume failed. A full one is named, because an
/// operator has to free space there (#2189).
pub(crate) fn unwritten(error: std::io::Error) -> Failure {
	use std::io::ErrorKind::{QuotaExceeded, StorageFull};
	if !matches!(error.kind(), StorageFull | QuotaExceeded) {
		return unavailable();
	}
	refusal(
		StatusCode::INSUFFICIENT_STORAGE,
		Code::RunnerDiskFull,
		"the Runner state volume has no space left",
	)
}
/// The Runner holds no record under this ID. `what` names the kind of work.
pub(crate) fn absent(what: &str) -> Failure {
	refusal(StatusCode::NOT_FOUND, Code::OperationNotFound, what)
}
/// The ID is known, but its content or state does not allow the request.
pub(crate) fn conflict(message: &str) -> Failure {
	refusal(StatusCode::CONFLICT, Code::OperationConflict, message)
}
/// The request exceeds a limit that its message names.
pub(crate) fn too_large(message: &str) -> Failure {
	refusal(
		StatusCode::PAYLOAD_TOO_LARGE,
		Code::RequestTooLarge,
		message,
	)
}
/// A repeated transfer brought other bytes than the ones already stored.
pub(crate) fn changed() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		Code::InputChanged,
		"The input differs from the bytes already stored",
	)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::{Error, ErrorKind};

	#[test]
	fn a_write_names_only_a_full_volume_as_full() {
		for kind in [ErrorKind::StorageFull, ErrorKind::QuotaExceeded] {
			let full = unwritten(Error::from(kind));
			assert_eq!(full.status, StatusCode::INSUFFICIENT_STORAGE);
			assert_eq!(full.code(), &Code::RunnerDiskFull);
		}
		let denied = unwritten(Error::from(ErrorKind::PermissionDenied));
		assert_eq!(denied.status, StatusCode::SERVICE_UNAVAILABLE);
		assert_eq!(denied.code(), &Code::PodUnavailable);
	}
}
