//! The API, probe and metrics listeners outlive a failed accept the way the
//! gateways do (#779): Reinhardt waits and accepts again, and this handler
//! counts and logs the failures as the gateways do. A client that resets its
//! connection before it is accepted is not a failure: the listener accepts the
//! next connection at once, as Reinhardt's default handler does.
//!
//! A probe listener that is out of descriptors does not answer `/live`, so a
//! shortage that lasts past the liveness probe's failure threshold still ends
//! in a restart, which also clears a descriptor leak. A shorter one does not.
use aidash_integrations::accept::{AcceptFailures, RETRY_AFTER, is_connection_error};
use reinhardt::server::{AcceptErrorAction, AcceptErrorHandler};
use std::{io, sync::Arc, sync::Mutex, time::Duration};

pub(crate) struct ListenerAcceptFailures(Mutex<AcceptFailures>);

impl ListenerAcceptFailures {
	/// `service` names the listener in the failure counter and the logs.
	pub(crate) fn new(service: &'static str) -> Arc<Self> {
		Arc::new(Self(Mutex::new(AcceptFailures::new(service))))
	}

	fn failures(&self) -> std::sync::MutexGuard<'_, AcceptFailures> {
		// The state only feeds logs and a counter, so a poisoned lock is still usable.
		self.0
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
	}
}

impl AcceptErrorHandler for ListenerAcceptFailures {
	fn on_error(&self, error: &io::Error) -> AcceptErrorAction {
		if is_connection_error(error) {
			// Waiting would let one client stall every other connection.
			tracing::debug!(%error, "accepting a connection failed; accepting the next one");
			return AcceptErrorAction::RetryAfter(Duration::ZERO);
		}
		self.failures().failed(error);
		AcceptErrorAction::RetryAfter(RETRY_AFTER)
	}

	fn on_accepted(&self) {
		self.failures().accepted();
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use metrics_exporter_prometheus::PrometheusBuilder;
	use rstest::rstest;

	#[test]
	fn each_failed_accept_is_counted_and_retried_after_one_second() {
		// Arrange
		let handler = ListenerAcceptFailures::new("api listener");
		let error = io::Error::from_raw_os_error(libc::EMFILE);
		let recorder = PrometheusBuilder::new().build_recorder();

		// Act
		let (first, second) = metrics::with_local_recorder(&recorder, || {
			let first = handler.on_error(&error);
			handler.on_accepted();
			(first, handler.on_error(&error))
		});

		// Assert
		let retry = AcceptErrorAction::RetryAfter(Duration::from_secs(1));
		assert_eq!((first, second), (retry, retry));
		assert!(recorder.handle().render().lines().any(|line| {
			line == "aidash_background_service_failures_total{service=\"api listener\"} 2"
		}));
	}

	#[rstest]
	#[case::aborted(io::ErrorKind::ConnectionAborted)]
	#[case::reset(io::ErrorKind::ConnectionReset)]
	#[case::refused(io::ErrorKind::ConnectionRefused)]
	#[case::interrupted(io::ErrorKind::Interrupted)]
	fn a_connection_error_is_retried_at_once_and_not_counted(#[case] kind: io::ErrorKind) {
		// Arrange
		let handler = ListenerAcceptFailures::new("probe listener");
		let recorder = PrometheusBuilder::new().build_recorder();

		// Act
		let action =
			metrics::with_local_recorder(&recorder, || handler.on_error(&io::Error::from(kind)));

		// Assert
		assert_eq!(action, AcceptErrorAction::RetryAfter(Duration::ZERO));
		assert!(!recorder.handle().render().contains("probe listener"));
	}
}
