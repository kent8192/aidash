//! Observe the production publisher on this test's single-threaded runtime.
//! Do not install a process-global subscriber or sample another test's DB.
use std::sync::{Arc, Mutex};
use tracing::{
	Event, Subscriber,
	field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[derive(Clone, Default)]
pub(super) struct Publications(Arc<Mutex<Vec<Attempt>>>);

#[derive(Default, Debug)]
struct Attempt {
	wait_us: Option<u64>,
	hold_us: Option<u64>,
	end_known: bool,
	acquired: Option<bool>,
	outcome: String,
}

impl Visit for Attempt {
	fn record_u64(&mut self, field: &Field, value: u64) {
		match field.name() {
			"wait_us" => self.wait_us = Some(value),
			"hold_us" => self.hold_us = Some(value),
			_ => (),
		}
	}

	fn record_bool(&mut self, field: &Field, value: bool) {
		match field.name() {
			"end_known" => self.end_known = value,
			"acquired" => self.acquired = Some(value),
			_ => (),
		}
	}

	fn record_str(&mut self, field: &Field, value: &str) {
		if field.name() == "outcome" {
			value.clone_into(&mut self.outcome);
		}
	}

	fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl<S: Subscriber> Layer<S> for Publications {
	fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
		let metadata = event.metadata();
		// The same target also carries progress reports, which have no outcome.
		if metadata.target() == "aidash::event_publication"
			&& metadata.fields().field("outcome").is_some()
		{
			let mut attempt = Attempt::default();
			event.record(&mut attempt);
			self.0.lock().unwrap().push(attempt);
		}
	}
}

impl Publications {
	pub(super) fn observe(&self) -> tracing::subscriber::DefaultGuard {
		let subscriber = tracing_subscriber::registry().with(self.clone());
		tracing::subscriber::set_default(subscriber)
	}

	pub(super) fn assert_before_renewal(&self, lease_seconds: i32) {
		// Match the worker's integer heartbeat period, including short leases.
		let renewal_us = (lease_seconds / 3).max(1) as u64 * 1_000_000;
		let attempts = self.0.lock().unwrap();
		let mut committed = 0;
		let mut busy = 0;
		for attempt in attempts.iter() {
			assert!(attempt.end_known, "unknown release time: {attempt:?}");
			assert!(attempt.wait_us.is_some(), "missing wait: {attempt:?}");
			match attempt.outcome.as_str() {
				"committed" | "rolled_back" => {
					assert_eq!(attempt.acquired, Some(true));
					let hold = attempt.hold_us.expect("missing event lock hold");
					assert!(hold < renewal_us, "{attempt:?} exceeded {renewal_us} us");
					committed += usize::from(attempt.outcome == "committed");
				}
				"busy" => {
					assert_eq!(attempt.acquired, Some(false));
					assert!(attempt.hold_us.is_none());
					busy += 1;
				}
				_ => panic!("incomplete publication: {attempt:?}"),
			}
		}
		assert!(committed > 0, "no committed event publications observed");
		println!(
			"AIDASH_EVENT_PUBLICATION {}",
			serde_json::json!({
				"renewal_us": renewal_us,
				"committed": committed,
				"busy": busy,
				"rolled_back": attempts.len() - committed - busy,
				"max_wait_us": attempts.iter().filter_map(|a| a.wait_us).max(),
				"max_hold_us": attempts.iter().filter_map(|a| a.hold_us).max(),
			})
		);
	}
}
