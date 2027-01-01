use super::*;
use aidash_application::{coordination::InferenceRoute, test_support::participants};
use aidash_domain::{
	RunAuthority,
	budgets::NewReservation,
	ids::AttemptId,
	provider::usage::{ProviderCost, ReportedUsage},
};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// What was recorded, as `name{label=value}`.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<BTreeMap<String, f64>>>);

struct Series(Seen, String);

impl Series {
	fn change(&self, change: impl FnOnce(&mut f64)) {
		change(self.0.0.lock().unwrap().entry(self.1.clone()).or_default());
	}
}

impl metrics::CounterFn for Series {
	fn increment(&self, value: u64) {
		self.change(|sum| *sum += value as f64);
	}
	fn absolute(&self, value: u64) {
		self.change(|sum| *sum = value as f64);
	}
}

impl metrics::GaugeFn for Series {
	fn increment(&self, value: f64) {
		self.change(|sum| *sum += value);
	}
	fn decrement(&self, value: f64) {
		self.change(|sum| *sum -= value);
	}
	fn set(&self, value: f64) {
		self.change(|sum| *sum = value);
	}
}

impl metrics::HistogramFn for Series {
	fn record(&self, value: f64) {
		self.change(|sum| *sum += value);
	}
}

impl Seen {
	fn series(&self, key: &Key) -> Arc<Series> {
		let mut labels: Vec<_> = key
			.labels()
			.map(|label| format!("{}={}", label.key(), label.value()))
			.collect();
		labels.sort();
		let name = format!("{}{{{}}}", key.name(), labels.join(","));
		Arc::new(Series(self.clone(), name))
	}

	fn all(&self) -> BTreeMap<String, f64> {
		self.0.lock().unwrap().clone()
	}
}

impl Recorder for Seen {
	fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
	fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
		Counter::from_arc(self.series(key))
	}
	fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
		Gauge::from_arc(self.series(key))
	}
	fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
		Histogram::from_arc(self.series(key))
	}
}

fn now() -> DateTime<Utc> {
	DateTime::from_timestamp(1_798_632_000, 0).unwrap()
}

fn calls_model(state: &mut WorkspaceState, authority: RunAuthority) -> AttemptId {
	let attempt_id = Uuid::new_v4().into();
	let new = NewReservation {
		attempt_id,
		tenant_id: state.tenant.id,
		authority,
		purpose: Purpose::Participant,
		request_digest: "b".repeat(64),
		payment: aidash_domain::budgets::Payment::Included,
	};
	let route = InferenceRoute {
		model: "primary".into(),
		connection_id: None,
	};
	state.reserve_inference(new, route, now()).unwrap();
	attempt_id
}

#[test]
fn a_change_counts_what_it_brought_to_an_end_and_nothing_twice() {
	let (mut state, runs) = participants(1, now());
	let start = state.clone();
	let answered = calls_model(&mut state, runs[0]);
	let lost = calls_model(&mut state, runs[0]);
	let asked = state.clone();
	let counted = |before: &WorkspaceState, state: &WorkspaceState| {
		Counted::between(before, state, now() + Duration::seconds(9)).unwrap()
	};
	assert_eq!(counted(&start, &asked), Counted::default());

	let report = ReportedUsage {
		input_tokens: Some(120),
		output_tokens: Some(8),
		cost: Some(ProviderCost {
			nanocredits: 70,
			upstream_nanocredits: None,
		}),
		..Default::default()
	};
	let later = now() + Duration::seconds(4);
	state.record_usage(answered, report, later).unwrap();
	state.mark_unknown(lost, later).unwrap();
	let recorder = Seen::default();
	metrics::with_local_recorder(&recorder, || counted(&asked, &state).record());
	let reply =
		|outcome: &str| format!("{REPLY_SECONDS}{{harness_kind=internal_model,outcome={outcome}}}");
	let tokens = |direction: &str| {
		format!("aidash_inference_tokens_total{{direction={direction},purpose=work}}")
	};
	assert_eq!(
		recorder.all(),
		BTreeMap::from([
			(reply("completed"), 4.0),
			(reply("unknown"), 9.0),
			(tokens("input"), 120.0),
			(tokens("output"), 8.0),
			(
				"aidash_inference_cost_nanocredits_total{purpose=work}".to_owned(),
				70.0
			),
		])
	);
	assert_eq!(counted(&state, &state), Counted::default());
}

/// A gauge that nobody sets again would tell of Runs that ended long ago.
#[test]
fn every_series_of_the_census_is_set_and_none_names_a_run() {
	let (state, runs) = participants(2, now());
	let recorder = Seen::default();
	let census = state.run_census(now() + Duration::hours(1)).unwrap();
	metrics::with_local_recorder(&recorder, || {
		record_census(&census);
		record_census(&state.run_census(now()).unwrap());
	});
	let seen = recorder.all();
	assert_eq!(
		seen.len(),
		RunCondition::ALL.len() * HarnessKind::ALL.len() + RunAlertKind::ALL.len()
	);
	assert_eq!(
		seen["aidash_runs_active{harness_kind=internal_model,phase=running}"],
		2.0
	);
	assert_eq!(
		seen["aidash_runs_active{harness_kind=internal_model,phase=stalled}"],
		0.0
	);
	assert_eq!(seen["aidash_run_alerts_active{kind=run_stalled}"], 0.0);
	let names: String = seen.keys().map(String::as_str).collect();
	for run in runs {
		assert!(!names.contains(&run.run_id.to_string()));
		assert!(!names.contains(&run.task_id.to_string()));
	}
}

#[test]
fn interrupt_then_present_records_one_interruption_and_one_delivery_in_seconds() {
	use aidash_domain::{NoticePriority, message::NewMessage, run_activity::NewActivity};
	let (mut state, runs) = participants(2, now());
	let (sender, recipient) = (runs[0], runs[1]);
	let task = recipient.task_id;
	let urgent = |body: &str| NewMessage {
		id: Uuid::new_v4().into(),
		recipient_run_ids: vec![recipient.run_id],
		priority: NoticePriority::Urgent,
		reason: Some("duplicate_work".into()),
		task_seq: 0,
		reply_to: None,
		board_kind: None,
		body: body.into(),
		artifact_refs: vec![],
	};
	state.post_run(sender, urgent("Check this"), now()).unwrap();
	let notice = state.next_urgent(recipient, now()).unwrap().unwrap();
	let activity = |shown: bool, ms: i64| {
		let at = now() + Duration::milliseconds(ms);
		NewActivity {
			kind: RunActivityKind::NoticeDelivered,
			label: "mention".into(),
			status: None,
			started_at: at,
			finished_at: Some(at),
			usage: Default::default(),
			payload: serde_json::json!({"notice_id":notice.id,"interrupted":true,
				"presented_at":shown.then_some(at),"latency_ms":ms})
			.as_object()
			.unwrap()
			.clone(),
		}
	};
	let before = state.clone();
	state
		.note_urgent_interruption(recipient, notice.id, now())
		.unwrap();
	state
		.record_activity(task, recipient.run_id, activity(false, 10))
		.unwrap();
	state
		.task_mut(task)
		.unwrap()
		.keep(
			recipient.run_id,
			"acp",
			&serde_json::json!({"open":{"deferred_urgent_count":2}}),
		)
		.unwrap();
	state
		.post_run(sender, urgent("Look elsewhere"), now())
		.unwrap();
	let interrupted = Counted::between(&before, &state, now()).unwrap();
	state.task_mut(task).unwrap().activities.clear();
	let before = state.clone();
	state
		.turn(recipient, now() + Duration::milliseconds(250))
		.unwrap();
	state
		.record_activity(task, recipient.run_id, activity(true, 250))
		.unwrap();
	let shown = Counted::between(&before, &state, now()).unwrap();
	let recorder = Seen::default();
	metrics::with_local_recorder(&recorder, || {
		interrupted.record();
		shown.record();
	});
	let seen = recorder.all();
	assert_eq!(seen["aidash_notice_interruptions_total{}"], 1.0);
	assert_eq!(seen["aidash_notice_downgrades_total{}"], 1.0);
	assert_eq!(seen["aidash_notice_deferrals_total{}"], 2.0);
	assert_eq!(seen["aidash_notice_delivery_duration_seconds{}"], 0.25);
}

#[test]
fn peer_wait_gauge_returns_to_zero_independently_of_other_waits() {
	let mut census = RunCensus::default();
	census
		.runs
		.insert((RunCondition::Waiting, HarnessKind::InternalModel), 2);
	let recorder = Seen::default();
	metrics::with_local_recorder(&recorder, || {
		record_census(&(census.clone(), 1));
		assert_eq!(recorder.all()["aidash_peer_waiting_runs{}"], 1.0);
		record_census(&(census, 0));
	});
	assert_eq!(recorder.all()["aidash_peer_waiting_runs{}"], 0.0);
}
