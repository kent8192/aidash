//! Measurement only (#849): `GET /api/state` cost for a Tenant with
//! 665 Threads and 670 Runs. Not a regression test; run it on a release build:
//!
//! `cargo test --release --config 'profile.release.package.aidash-server.debug-assertions=true' \
//!   -p aidash-server --test state_latency -- --ignored --nocapture`
//!
//! The fixtures' direct database pool exists only with debug assertions, so the
//! server crate (alone) needs them; its dependencies stay plain release.
//! Set `AIDASH_STATE_MEASURE_FIELDS_ONLY` to stop after the first measured read.
//! Set `AIDASH_STATE_MEASURE_SQL` to print the recorded statements in order.
//! Statement counts come from the thread-local SQLx tracing recorder; field sizes
//! are compact JSON values after parsing and reserializing the response.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_server::database::fixture::PoolFixture as _;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[allow(unused_imports)]
use aidash_server_test_support::statements;
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	time::{Duration, Instant},
};
use uuid::Uuid;

const THREADS: i64 = 665;
const RUNS: i64 = 670;
const WARM_UP: usize = 5;
const TIMED: usize = 30;

// Group object keys across Runs (and, recursively, their array elements). The
// byte counts are value-only compact JSON, so children exclude keys and framing.
fn breakdown(path: &str, values: &[&Value], depth: usize) {
	if depth > 10 {
		return;
	}
	let mut groups: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
	let mut objects = Vec::new();
	for value in values {
		match value {
			Value::Object(_) => objects.push(*value),
			Value::Array(items) => {
				println!(
					"RUN_ARRAY {path} items={} bytes={}",
					items.len(),
					serde_json::to_vec(value).unwrap().len()
				);
				objects.extend(items.iter());
			}
			_ => {}
		}
	}
	for object in objects {
		if let Value::Object(fields) = object {
			for (key, value) in fields {
				groups.entry(key).or_default().push(value);
			}
		}
	}
	let mut totals: Vec<_> = groups
		.into_iter()
		.map(|(key, items)| {
			let bytes: usize = items
				.iter()
				.map(|value| serde_json::to_vec(value).unwrap().len())
				.sum();
			(key, bytes, items)
		})
		.collect();
	totals.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
	for (key, bytes, items) in &totals {
		println!(
			"RUN_FIELD {path}.{key} bytes={bytes} occurrences={}",
			items.len()
		);
	}
	for (key, bytes, items) in totals.into_iter().take(3) {
		if bytes >= 1_000 {
			breakdown(&format!("{path}.{key}"), &items, depth + 1);
		}
	}
}

fn report_runs(state: &Value) {
	let runs = state["runs"].as_array().expect("runs array");
	assert_eq!(runs.len(), 50);
	let mut sizes: Vec<_> = runs
		.iter()
		.map(|run| (serde_json::to_vec(run).unwrap().len(), run))
		.collect();
	sizes.sort_by_key(|(bytes, _)| *bytes);
	let median = (sizes[24].0 + sizes[25].0) as f64 / 2.0;
	println!(
		"RUN_SIZES n={} min={} median={median} max={}",
		sizes.len(),
		sizes[0].0,
		sizes[49].0
	);
	breakdown("runs", &runs.iter().collect::<Vec<_>>(), 0);
	breakdown("largest_run", &[sizes[49].1], 0);
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
	// Nearest-rank percentile.
	let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
	sorted[rank.clamp(1, sorted.len()) - 1]
}

fn summary(label: &str, mut samples: Vec<Duration>) {
	samples.sort();
	let ms = |d: Duration| d.as_secs_f64() * 1e3;
	println!(
		"LATENCY {label} n={} p50_ms={:.1} p95_ms={:.1} max_ms={:.1} min_ms={:.1} mean_ms={:.1}",
		samples.len(),
		ms(percentile(&samples, 50.0)),
		ms(percentile(&samples, 95.0)),
		ms(*samples.last().unwrap()),
		ms(samples[0]),
		samples.iter().map(|d| ms(*d)).sum::<f64>() / samples.len() as f64,
	);
}
