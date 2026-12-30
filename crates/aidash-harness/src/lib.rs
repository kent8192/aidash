//! Durable agent execution and worker lifecycle over shared application ports.
//!
//! Native adapters supply persistence, authorization, inference and activation.
//! The harness owns agent steps, lease supervision, cancellation, recovery and
//! terminal delivery without depending on the server or process supervisor.
pub mod activation;
pub mod agent;
pub mod execution;
pub mod recovery;

#[cfg(test)]
pub(crate) mod test_tracing {
	use std::sync::{
		Mutex, Once,
		atomic::{AtomicBool, Ordering},
	};

	/// Global subscriber kept installed whenever a test inspects tracing events.
	///
	/// In `tracing-core` 0.1, a thread-local subscriber alone leaves the global
	/// default at `NoSubscriber` and `Dispatchers::has_just_one` true, so any
	/// sibling test thread that hits a call site first caches `Interest::never()`
	/// permanently for all threads. Installing one always-enabled global
	/// subscriber before any thread-local `set_default` / `with_subscriber`
	/// prevents that callsite-cache poison.
	static CAPTURING: AtomicBool = AtomicBool::new(false);
	static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

	struct LoggedEvents;

	impl tracing::Subscriber for LoggedEvents {
		fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
			true
		}
		fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
			tracing::span::Id::from_u64(1)
		}
		fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
		fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
		fn event(&self, event: &tracing::Event<'_>) {
			if !CAPTURING.load(Ordering::Acquire) {
				return;
			}
			struct Fields(String);
			impl tracing::field::Visit for Fields {
				fn record_debug(
					&mut self,
					field: &tracing::field::Field,
					value: &dyn std::fmt::Debug,
				) {
					use std::fmt::Write;
					let _ = write!(self.0, "{}={value:?} ", field.name());
				}
			}
			let mut fields = Fields(String::new());
			event.record(&mut fields);
			LOGGED.lock().unwrap().push(fields.0);
		}
		fn enter(&self, _: &tracing::span::Id) {}
		fn exit(&self, _: &tracing::span::Id) {}
	}

	pub(crate) fn install() {
		static INSTALL: Once = Once::new();
		INSTALL.call_once(|| {
			tracing::subscriber::set_global_default(LoggedEvents)
				.expect("no other test sets a global subscriber");
		});
	}

	pub(crate) fn capture_logs() {
		CAPTURING.store(true, Ordering::Release);
		install();
	}

	pub(crate) fn logged_events() -> Vec<String> {
		LOGGED.lock().unwrap().clone()
	}
}
