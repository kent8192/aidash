//! Measure one exported Subnode history in a fresh process. Supply a JSON
//! array of event payloads in sequence order on stdin. Use the built binary
//! under /usr/bin/time -l on macOS for peak RSS without Cargo or the exporter.
//! Neither success nor error output includes any event payload or identifier.
use aidash_domain::topology::journal::{Event, fold};
use serde_json::json;
use std::{io, time::Instant};

fn main() -> Result<(), String> {
	let start = Instant::now();
	let events: Vec<Event> = serde_json::from_reader(io::stdin().lock()).map_err(|e| {
		format!(
			"Invalid Journal input at line {}, column {}",
			e.line(),
			e.column()
		)
	})?;
	if events.is_empty() {
		return Err("Expected an exported Subnode history".into());
	}
	let decoded = Instant::now();
	let state = fold(&events).map_err(|_| "Journal replay refused the history")?;
	let replayed = Instant::now();

	let occupied = state
		.queues
		.values()
		.map(|q| q.state.running_count())
		.sum::<usize>();
	println!(
		"{}",
		json!({
			"events": events.len(),
			"sequence": state.sequence,
			"queues": state.queues.len(),
			"occupied_slots": occupied,
			"finished": state.finished(),
			"stopped": state.stopped.is_some(),
			"stop_settled": state.is_stop_settled(),
			"unconfirmed_ends": state.unconfirmed_ends().len(),
			"read_decode_us": decoded.duration_since(start).as_micros(),
			"fold_us": replayed.duration_since(decoded).as_micros()
		})
	);
	Ok(())
}
