impl Error {
	pub fn is_forbidden(&self) -> bool {
		matches!(self, Self::ForbiddenBecause(_))
			|| matches!(self,Self::Application(error) if error.is_forbidden())
	}
	pub fn has_database_code(&self, expected: &str) -> bool {
		match self {
			Self::Database(error) => error
				.as_database_error()
				.is_some_and(|error| error.code().as_deref() == Some(expected)),
			Self::Framework(error) => error
				.database_error()
				.is_some_and(|error| error.code() == Some(expected)),
			_ => false,
		}
	}
	pub(crate) fn is_database(&self) -> bool {
		match self {
			Self::Database(_) => true,
			Self::Framework(error) => error.database_error().is_some(),
			_ => false,
		}
	}

	pub(crate) fn is_transient_database(&self) -> bool {
		// Transaction resolution unknown is in the connection class, but
		// the application must reconcile the original receipt before retry.
		if self.has_database_code("08007") {
			return false;
		}
		fn retryable_code(code: &str) -> bool {
			code.starts_with("08")
				|| matches!(
					code,
					"40001"
						| "40P01" | "53300"
						| "55P03" | "57014"
						| "57P01" | "57P02"
						| "57P03" | "A3301"
				)
		}
		match self {
			Self::SweepBusy(_) => true,
			Self::Database(
				sqlx::Error::PoolTimedOut
				| sqlx::Error::Io(_)
				| sqlx::Error::Tls(_)
				| sqlx::Error::Protocol(_),
			) => true,
			Self::Database(sqlx::Error::Database(error)) => {
				error.code().is_some_and(|code| retryable_code(&code))
			}
			Self::Framework(error) => error.database_error().is_some_and(|error| {
				matches!(
					error.kind(),
					DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
				) || error.code().is_some_and(retryable_code)
					|| (error.code() == Some(crate::database::limits::UNCONFIRMED_ROLLBACK_CODE)
						&& std::error::Error::source(error).is_some_and(|source| {
							if let Some(crate_error) = source.downcast_ref::<Self>() {
								crate_error.is_transient_database()
							} else if let Some(framework) =
								source.downcast_ref::<reinhardt::core::exception::Error>()
							{
								framework.database_error().is_some_and(|db| {
									matches!(
										db.kind(),
										DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
									) || db.code().is_some_and(retryable_code)
								})
							} else {
								false
							}
						}))
			}),
			_ => false,
		}
	}

	/// Connection failures can start a hold on lease recoveries (ADR 0123).
	/// A pool acquisition timeout alone can also occur on a healthy database.
	pub fn is_database_unreachable(&self) -> bool {
		fn connection_code(code: &str) -> bool {
			code.len() == 5 && (code.starts_with("08") || code.starts_with("57P0"))
		}
		fn connection_error(error: &sqlx::Error) -> bool {
			match error {
				sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => true,
				sqlx::Error::Database(error) => {
					error.code().is_some_and(|code| connection_code(&code))
				}
				_ => false,
			}
		}
		/// A failed acquisition wraps the driver's error more than once.
		fn driver_error<'a>(
			error: &'a (dyn std::error::Error + 'static),
		) -> Option<&'a sqlx::Error> {
			std::iter::successors(error.source(), |source| source.source())
				.find_map(|source| source.downcast_ref())
		}
		match self {
			Self::Database(error) => connection_error(error),
			Self::Framework(framework) => framework.database_error().is_some_and(|error| {
				error.code().is_some_and(connection_code)
					|| driver_error(error)
						.or_else(|| driver_error(framework))
						.map_or_else(
							|| error.kind() == DatabaseErrorKind::Connection,
							connection_error,
						)
			}),
			_ => false,
		}
	}
}
use aidash_application::Error as App;
use aidash_domain::{agent_plugin::PluginRefusal, refusal::WorkRefusal, tool::ReceiptRefusal};
use reinhardt::core::exception::{DatabaseErrorKind, Error as FrameworkError};
use reinhardt::{Response as HttpResponse, StatusCode};
use serde_json::json;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error(transparent)]
	IncompatibleLegacyDatabase(#[from] crate::database::IncompatibleLegacyDatabase),
	#[error("database lock order violation")]
	LockOrderViolation,
	#[error("{0}")]
	Framework(FrameworkError),
	#[error("busy: {0}")]
	SweepBusy(&'static str),
	#[error("{0}")]
	Invalid(String),
	#[error("{0}")]
	Internal(String),
	#[error("{0}")]
	Unavailable(String),
	#[error("{0}")]
	NotFound(String),
	#[error("{0}")]
	Conflict(String),
	#[error("record version changed")]
	RecordChanged(i64),
	#[error("record violates collection rules")]
	RecordViolations(Vec<aidash_domain::collections::RuleViolation>),
	#[error("{0}")]
	Unprocessable(String),
	#[error("unauthorized")]
	Unauthorized,
	#[error("forbidden")]
	ForbiddenBecause(aidash_domain::ForbiddenReason),
	#[error(transparent)]
	Application(Box<App>),
	#[error(transparent)]
	Database(#[from] sqlx::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error(transparent)]
	Io(#[from] std::io::Error),
	#[error(transparent)]
	Transport(#[from] reqwest::Error),
}
impl From<reinhardt::db::backends::error::DatabaseError> for Error {
	fn from(err: reinhardt::db::backends::error::DatabaseError) -> Self {
		Self::from(FrameworkError::from(err))
	}
}
impl From<FrameworkError> for Error {
	fn from(err: FrameworkError) -> Self {
		if err
			.database_error()
			.is_some_and(|e| e.code() == Some(crate::database::lock_order::VIOLATION_CODE))
		{
			Self::LockOrderViolation
		} else {
			Self::Framework(err)
		}
	}
}
impl From<aidash_domain::Error> for Error {
	fn from(error: aidash_domain::Error) -> Self {
		Self::from(App::from(error))
	}
}
impl From<App> for Error {
	fn from(error: App) -> Self {
		match error {
			App::Domain(aidash_domain::Error::Invalid(reason)) | App::Invalid(reason) => {
				Self::Invalid(reason)
			}
			App::Domain(aidash_domain::Error::Conflict(reason)) | App::Conflict(reason) => {
				Self::Conflict(reason)
			}
			App::Json(error) => Self::Json(error),
			App::NotFound(reason) => Self::NotFound(reason),
			App::Unavailable(reason) => Self::Unavailable(reason),
			App::Unprocessable(reason) => Self::Unprocessable(reason),
			App::Unauthorized => Self::Unauthorized,
			App::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			App::Port(err) | App::TemporaryDatabase(err) => match err.downcast::<Self>() {
				Ok(err) => *err,
				Err(err) => Self::Application(Box::new(App::Port(err))),
			},
			e => Self::Application(Box::new(e)),
		}
	}
}
impl From<Error> for App {
	fn from(error: Error) -> Self {
		match error {
			Error::Application(err) => *err,
			Error::Invalid(reason) => Self::Invalid(reason),
			Error::NotFound(reason) => Self::NotFound(reason),
			Error::Unavailable(reason) => Self::Unavailable(reason),
			Error::Conflict(reason) => Self::Conflict(reason),
			Error::RecordChanged(version) => {
				Self::Conflict(format!("current record version is {version}"))
			}
			Error::RecordViolations(_) => {
				Self::Unprocessable("record violates collection rules".into())
			}
			Error::Unprocessable(reason) => Self::Unprocessable(reason),
			Error::Unauthorized => Self::Unauthorized,
			Error::ForbiddenBecause(reason) => Self::ForbiddenBecause(reason),
			err if err.is_transient_database() => Self::TemporaryDatabase(Box::new(err)),
			err => Self::Port(Box::new(err)),
		}
	}
}
impl Error {
	pub fn http_response(self) -> HttpResponse {
		use StatusCode as S;
		let (status, body) = match &self {
			Self::RecordChanged(version) => (
				S::CONFLICT,
				json!({"error":self.to_string(),"current_version":version}),
			),
			Self::RecordViolations(errors) => (
				S::UNPROCESSABLE_ENTITY,
				json!({"error":self.to_string(),"violations":errors}),
			),
			Self::Invalid(_) => (S::UNPROCESSABLE_ENTITY, json!({"error":self.to_string()})),
			Self::Json(_) => (S::BAD_REQUEST, json!({"error":self.to_string()})),
			Self::Conflict(_) => (S::CONFLICT, json!({"error":self.to_string()})),
			Self::NotFound(_) => (S::NOT_FOUND, json!({"error":self.to_string()})),
			Self::Unprocessable(_) => (S::UNPROCESSABLE_ENTITY, json!({"error":self.to_string()})),
			Self::Unauthorized => (S::UNAUTHORIZED, json!({"error":"unauthorized"})),
			Self::ForbiddenBecause(_) => (S::FORBIDDEN, json!({"error":"forbidden"})),
			Self::Application(e) if e.is_forbidden() => {
				(S::FORBIDDEN, json!({"error":"forbidden"}))
			}
			// The writer reads the saved data again, as after any other lost race.
			Self::Application(e)
				if let App::ToolRefused(refusal) = e.as_ref()
					&& let ReceiptRefusal::Work(WorkRefusal::Plugin(
						PluginRefusal::DataMoved { .. },
					)) = refusal.as_ref() =>
			{
				(S::CONFLICT, json!({"error":e.to_string()}))
			}
			Self::Application(e)
				if matches!(
					e.as_ref(),
					App::Refused(_)
						| App::ToolRefused(_)
						| App::Domain(aidash_domain::Error::ScratchSettings(_))
				) =>
			{
				(S::UNPROCESSABLE_ENTITY, json!({"error":e.to_string()}))
			}
			Self::Application(e)
				if let Some(refusal) = aidash_integrations::runner::RunnerRefusal::of(e) =>
			{
				if matches!(refusal.status, 408 | 429 | 503) {
					(
						S::SERVICE_UNAVAILABLE,
						json!({"error":"runner unavailable"}),
					)
				} else {
					(
						S::BAD_GATEWAY,
						json!({"error":"runner refused the request"}),
					)
				}
			}
			Self::Application(e) if matches!(e.as_ref(),App::Port(source) if source.is::<aidash_integrations::runner::RunnerTimeout>()) => {
				(
					S::SERVICE_UNAVAILABLE,
					json!({"error":"runner unavailable"}),
				)
			}
			Self::Application(e) if matches!(e.as_ref(), App::Upstream(_) | App::Connection(_)) => {
				(S::BAD_GATEWAY, json!({"error":"upstream failed"}))
			}
			Self::Application(e)
				if let App::StaleCandidate {
					current,
					goal_revision,
				} = e.as_ref() =>
			{
				(
					S::CONFLICT,
					json!({"error":"stale_candidate","current":current,"goal_revision":goal_revision}),
				)
			}
			_ if self.has_database_code("08007") => (
				S::SERVICE_UNAVAILABLE,
				json!({"error":"commit outcome unknown","code":"commit_outcome_unknown"}),
			),
			Self::Framework(e)
				if let Some(db) = e.database_error()
					&& db.code().is_some_and(|code| {
						[
							crate::database::fair_share::FAIR_SHARE_CODE,
							crate::database::fair_share::POOL_BUSY_CODE,
							crate::database::limits::CONNECTIONS_EXHAUSTED_CODE,
						]
						.contains(&code)
					}) =>
			{
				(
					S::SERVICE_UNAVAILABLE,
					json!({"error":db.message(),"code":db.code()}),
				)
			}
			_ if self.has_database_code("23503") || self.has_database_code("23514") => (
				S::UNPROCESSABLE_ENTITY,
				json!({"error":"invalid reference or state"}),
			),
			_ if self.has_database_code("23505") => {
				(S::CONFLICT, json!({"error":"already exists"}))
			}
			_ if self.is_transient_database() || matches!(self, Self::Unavailable(_)) => {
				let body = if self.is_database_unreachable() {
					json!({"error":"database connection failed","code":"database_connection_failed"})
				} else {
					json!({"error":"temporarily unavailable"})
				};
				(S::SERVICE_UNAVAILABLE, body)
			}
			// The client learns nothing of the cause, so only this line tells it.
			_ => {
				tracing::error!(error = %self, debug = ?self, "HTTP 500 internal request failure");
				(S::INTERNAL_SERVER_ERROR, json!({"error":"request failed"}))
			}
		};
		HttpResponse::new(status)
			.with_body(serde_json::to_vec(&body).expect("error envelope"))
			.with_header("Content-Type", "application/json")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unavailable_round_trips_between_server_and_application_errors() {
		let round_tripped = App::from(Error::from(App::Unavailable(
			"Agent has no active model".into(),
		)));
		assert!(
			matches!(round_tripped, App::Unavailable(ref msg) if msg == "Agent has no active model")
		);
	}

	#[derive(Clone, Default)]
	struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
	impl std::io::Write for Log {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().write(bytes)
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	/// The answer to `error` and what the server logged meanwhile.
	fn answered(error: Error) -> (HttpResponse, String) {
		let log = Log::default();
		let writer = log.clone();
		let subscriber = tracing_subscriber::fmt()
			.with_ansi(false)
			.with_writer(move || writer.clone())
			.finish();
		let response = tracing::subscriber::with_default(subscriber, || error.http_response());
		let bytes = log.0.lock().unwrap().clone();
		(response, String::from_utf8(bytes).unwrap())
	}

	#[test]
	fn a_runner_timeout_does_not_disclose_the_route_or_log_a_server_fault() {
		let timeout = aidash_integrations::runner::RunnerTimeout {
			route: "private-route".into(),
			seconds: 10,
		};
		let (response, log) = answered(Error::from(App::Port(Box::new(timeout))));
		assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
		assert!(!String::from_utf8_lossy(&response.body).contains("private-route"));
		assert!(log.is_empty(), "{log}");
	}

	/// Regression: 338 answers of this kind left no line in the log.
	#[test]
	fn an_internal_failure_is_told_to_the_log_and_not_to_the_client() {
		let (response, log) = answered(Error::Internal("the ledger row is missing".into()));
		assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
		assert_eq!(response.body.as_ref(), br#"{"error":"request failed"}"#);
		assert!(log.contains("ERROR"), "{log}");
		assert!(log.contains("HTTP 500 internal request failure"), "{log}");
		assert!(log.contains("the ledger row is missing"), "{log}");

		let (response, log) = answered(Error::NotFound("Run".into()));
		assert_eq!(response.status, StatusCode::NOT_FOUND);
		assert_eq!(log, "", "a refusal is no failure of the server");
	}
}
