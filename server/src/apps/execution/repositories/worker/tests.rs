use super::*;
use aidash_application::route_refusal::{RouteReason, RouteRefusal};
use serde_json::Value;

/// The refusal reasons reach both the Run outcome and the Reinhardt HTTP
/// response that reports the failure.
#[test]
fn pinned_failures_fail_and_media_failures_pause_with_their_reasons() {
	let refusal = RouteRefusal {
		tag: "fixture/us".into(),
		reasons: vec![RouteReason::EndpointMissing],
	};
	let names_reasons =
		|message: &str| message.contains("fixture/us") && message.contains("endpoint missing");
	let pinned = NativeError::from(Error::ProviderRouteUnavailable {
		model: "vendor/model".into(),
		refusal: refusal.clone(),
	});
	assert!(
		matches!(classify_failure(&pinned), ExecutionFailure::Other(message) if names_reasons(&message))
	);
	let media = NativeError::from(Error::MediaRouteUnavailable {
		model: "vendor/model".into(),
		candidates: vec![refusal],
	});
	assert!(
		matches!(classify_failure(&media), ExecutionFailure::MediaRoute(message) if names_reasons(&message))
	);
	for (error, status) in [(pinned, 400), (media, 503)] {
		let response = error.http_response();
		assert_eq!(response.status.as_u16(), status);
		let body: Value = serde_json::from_slice(&response.body).unwrap();
		assert!(body["error"].as_str().is_some_and(names_reasons), "{body}");
	}
}

/// A worker that only has the classification still settles the boundary (ADR 0253).
#[test]
fn placement_and_recipient_limits_keep_their_boundary() {
	for (error, boundary) in [
		(
			NativeError::StaleTaskPodRead,
			BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration),
		),
		(
			NativeError::RecipientInputLimit("no room".into()),
			BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit),
		),
	] {
		let failure = classify_failure(&error);
		assert_eq!(failure.message(), error.to_string());
		assert!(!failure.retryable() && failure.transient_error().is_none());
		assert_eq!(
			aidash_application::recovery::StepFailure::from(failure).boundary,
			boundary
		);
	}
}

#[test]
fn a_refused_authority_change_never_fails_a_run() {
	assert!(matches!(
		classify_failure(&NativeError::PolicyBusy { retry_after: 30 }),
		ExecutionFailure::Deferred
	));
}

#[test]
fn queue_full_is_a_short_command_admission_wait() {
	let error = NativeError::PodOutage(
		aidash_application::ports::capabilities::execution_pod::PodOutage {
			code: PodCode::QueueFull,
			message: "Scratch Space busy: 2/2 commands, memory 70%, threads 40%".into(),
			may_have_run: false,
		},
	);
	match classify_failure(&error) {
		ExecutionFailure::DependencyWait(wait) => {
			assert_eq!(wait.service, "Scratch Space");
			assert!(wait.reason.contains("Scratch Space busy"));
			assert_eq!(
				wait.next_try - wait.started_at,
				chrono::Duration::seconds(10)
			);
		}
		other => panic!("queue_full became {other:?}"),
	}
}

/// A code nobody has classified, or one only a person can fix, never joins the
/// 24 h service outage, whichever way the refusal left the Runner port (#2188).
#[test]
fn a_refusal_that_needs_a_person_never_joins_the_24_hour_outage() {
	use aidash_application::ports::capabilities::execution_pod::{PodOutage, RunnerRefusal};
	for code in ["brand_new_refusal", "image_missing", "crash_loop"] {
		let outage = NativeError::PodOutage(PodOutage {
			code: PodCode::from(code),
			message: "refused".into(),
			may_have_run: false,
		});
		let refusal = NativeError::Runner(Box::new(RunnerRefusal {
			code: PodCode::from(code),
			message: "refused".into(),
			call: None,
		}));
		for error in [outage, refusal] {
			let failure = classify_failure(&error);
			assert!(
				matches!(failure, ExecutionFailure::OperatorNeeded(_)),
				"{code}: {failure:?}"
			);
		}
	}
}
