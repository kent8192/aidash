//! Bound the records retained for one exchange.

use std::sync::Mutex;

use crate::{ExternalAgentRecord, TurnEvent};

const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;
const MAX_REPORT_RECORDS: usize = 4096;
const REPORT_ENVELOPE_BYTES: usize = br#"{"records":[]}"#.len();

#[derive(Default)]
pub struct CapturedHistory {
	state: Mutex<Capture>,
}

#[derive(Default)]
struct Capture {
	records: Vec<ExternalAgentRecord>,
	bytes: usize,
	too_large: bool,
}

impl CapturedHistory {
	/// Use this as the exchange observer, forwarding the remaining lifecycle
	/// events to the caller's normal progress handler.
	pub fn observe(
		&self,
		event: TurnEvent,
		progress: impl FnOnce(TurnEvent),
		accepted: impl FnOnce(&ExternalAgentRecord),
	) {
		match event {
			TurnEvent::ExternalAgent(record) => self.capture(record, accepted),
			event => progress(event),
		}
	}

	/// Keep one record, or none from the first that does not fit.
	pub(crate) fn capture(
		&self,
		record: ExternalAgentRecord,
		accepted: impl FnOnce(&ExternalAgentRecord),
	) {
		let mut capture = self.state.lock().expect("ACP history capture");
		if capture.too_large {
			return;
		}
		let mut encoded = Vec::new();
		let size = record.write_json_line(&mut encoded).map(|()| encoded.len());
		match size {
			Ok(size)
				if capture.records.len() < MAX_REPORT_RECORDS
					&& capture.bytes.saturating_add(size)
						<= MAX_REPORT_BYTES - REPORT_ENVELOPE_BYTES =>
			{
				capture.bytes += size;
				accepted(&record);
				capture.records.push(record);
			}
			_ => capture.too_large = true,
		}
	}
}

impl CapturedHistory {
	#[cfg(feature = "history")]
	pub(crate) fn report<T>(
		&self,
		build: impl FnOnce(&[&ExternalAgentRecord]) -> T,
	) -> Result<T, crate::history::HistoryError> {
		use crate::history::HistoryError;

		let state = self.state.lock().expect("ACP history capture");
		if state.too_large {
			return Err(HistoryError::TooLarge);
		}
		if state.records.is_empty() {
			return Err(HistoryError::Empty);
		}
		let mut records: Vec<_> = state.records.iter().collect();
		records.sort_unstable_by_key(|record| record.sequence);
		Ok(build(&records))
	}

	#[cfg(feature = "process")]
	pub(crate) fn take(&self) -> (Vec<ExternalAgentRecord>, bool) {
		let mut state = self.state.lock().expect("ACP history capture");
		let mut records = std::mem::take(&mut state.records);
		records.sort_unstable_by_key(|record| record.sequence);
		(records, state.too_large)
	}
}
